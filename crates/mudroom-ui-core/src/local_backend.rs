use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use libimg_core::ImgResult;
use libimg_io::{ByteSink, ByteSource, CancellationToken, SlabPoolStats};
use mudroom_core::{
    AssetId, CloudConfig, CollisionPolicy, EndpointScheme, EndpointUri, EntryMeta, NasConfig,
    PathTransform, RelPath, Result as MudroomResult, TransferError, TransferStatus,
};
use mudroom_transport::{
    BatchTransferRequest, CommitOutcome, DestEndpoint, HttpConfig, ListingResult, OpenedRandom,
    OpenedStream, SeenStore, SourceEndpoint, StagedSink, TransportEngine, open_dest_with,
    open_source_with,
};

use crate::backend::{
    BackendEvent, DestLaneProgress, LaneStatus, MAX_RECENT_ERRORS, PROGRESS_COALESCE_INTERVAL_MS,
    PlanBackendRequest, PoolTelemetry, TransferBackendRequest, TransferErrorEntry,
    TransferRunState, TransferSnapshot, TransportUiBackend,
};
use crate::doctor::{
    DoctorRequest, DoctorSummary, EnvVarPresence, check_endpoint_credential_isolation,
    evaluate_doctor_with_lookup,
};

const EVENT_CHANNEL_CAPACITY: usize = 256;

/// Pluggable source endpoint opener (defaults to [`mudroom_transport::open_source_with`]).
pub type SourceOpener = Arc<
    dyn Fn(
            &EndpointUri,
            &HttpConfig,
            &CloudConfig,
            &NasConfig,
        ) -> MudroomResult<Arc<dyn SourceEndpoint>>
        + Send
        + Sync,
>;

/// Pluggable destination endpoint opener (defaults to [`mudroom_transport::open_dest_with`]).
pub type DestOpener = Arc<
    dyn Fn(
            &EndpointUri,
            &HttpConfig,
            &CloudConfig,
            &NasConfig,
        ) -> MudroomResult<Arc<dyn DestEndpoint>>
        + Send
        + Sync,
>;

#[derive(Default)]
struct JobCancelHandle {
    cancelled: AtomicBool,
    token: Mutex<Option<CancellationToken>>,
}

impl JobCancelHandle {
    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        if let Some(tok) = self
            .token
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
        {
            tok.cancel();
        }
    }

    fn attach(&self, tok: CancellationToken) {
        let mut guard = self.token.lock().unwrap_or_else(|p| p.into_inner());
        if self.cancelled.load(Ordering::Acquire) {
            tok.cancel();
        }
        *guard = Some(tok);
    }

    fn is_cancelled(&self) -> bool {
        if self.cancelled.load(Ordering::Acquire) {
            return true;
        }
        self.token
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
    }
}

/// Non-blocking local backend running [`TransportEngine`] on background worker threads
/// and publishing coalesced 30 Hz progress snapshots without blocking the UI thread.
pub struct LocalBackend {
    next_id: u64,
    tx: SyncSender<BackendEvent>,
    rx: Receiver<BackendEvent>,
    latest_progress: Arc<Mutex<Option<TransferSnapshot>>>,
    cancellations: Arc<Mutex<HashMap<u64, Arc<JobCancelHandle>>>>,
    open_source: SourceOpener,
    open_dest: DestOpener,
}

impl Default for LocalBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl LocalBackend {
    pub fn new() -> Self {
        Self::with_openers(Arc::new(open_source_with), Arc::new(open_dest_with))
    }

    pub fn with_openers(open_source: SourceOpener, open_dest: DestOpener) -> Self {
        let (tx, rx) = mpsc::sync_channel(EVENT_CHANNEL_CAPACITY);
        Self {
            next_id: 0,
            tx,
            rx,
            latest_progress: Arc::new(Mutex::new(None)),
            cancellations: Arc::new(Mutex::new(HashMap::new())),
            open_source,
            open_dest,
        }
    }
}

impl TransportUiBackend for LocalBackend {
    fn plan(&mut self, req: PlanBackendRequest) -> Result<u64, String> {
        let transform =
            Arc::new(PathTransform::compile(req.transform.clone()).map_err(|e| e.to_string())?);
        req.transport.validate().map_err(|e| e.to_string())?;
        check_endpoint_credential_isolation(
            &req.source,
            &req.destinations,
            &req.cloud,
            &req.nas,
            req.bearer_token_env.as_deref(),
            env_is_set,
        )?;

        self.next_id += 1;
        let job_id = self.next_id;
        let tx = self.tx.clone();
        let open_source = Arc::clone(&self.open_source);
        let cancel_handle = Arc::new(JobCancelHandle::default());
        let cancellations = Arc::clone(&self.cancellations);
        cancellations
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(job_id, Arc::clone(&cancel_handle));

        thread::spawn(move || {
            let ev = run_plan_job(job_id, req, transform, &cancel_handle, &open_source);
            cancellations
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&job_id);
            let _ = tx.send(ev);
        });

        Ok(job_id)
    }

    fn start_transfer(&mut self, req: TransferBackendRequest) -> Result<u64, String> {
        let transform =
            Arc::new(PathTransform::compile(req.transform.clone()).map_err(|e| e.to_string())?);
        req.transport.validate().map_err(|e| e.to_string())?;
        check_endpoint_credential_isolation(
            &req.source,
            &req.destinations,
            &req.cloud,
            &req.nas,
            req.bearer_token_env.as_deref(),
            env_is_set,
        )?;

        self.next_id += 1;
        let job_id = self.next_id;
        let cancel_handle = Arc::new(JobCancelHandle::default());
        self.cancellations
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(job_id, Arc::clone(&cancel_handle));

        let ctx = TransferJobCtx {
            job_id,
            req,
            transform,
            cancel_handle,
            cancellations: Arc::clone(&self.cancellations),
            tx: self.tx.clone(),
            latest_progress: Arc::clone(&self.latest_progress),
            open_source: Arc::clone(&self.open_source),
            open_dest: Arc::clone(&self.open_dest),
        };

        thread::spawn(move || run_transfer_job(ctx));

        Ok(job_id)
    }

    fn cancel(&mut self, job_id: u64) {
        if let Some(handle) = self
            .cancellations
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&job_id)
            .cloned()
        {
            handle.cancel();
        }
    }

    fn poll_progress(&mut self) -> Vec<BackendEvent> {
        let mut out = Vec::new();
        if let Some(snap) = self
            .latest_progress
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            out.push(BackendEvent::Progress(snap));
        }
        while let Ok(ev) = self.rx.try_recv() {
            out.push(ev);
        }
        out
    }

    fn doctor_summary(&self, req: &DoctorRequest) -> DoctorSummary {
        evaluate_doctor_with_lookup(req, env_var_presence)
    }
}

fn env_is_set(name: &str) -> bool {
    env_var_presence(name).is_present()
}

fn env_var_presence(name: &str) -> EnvVarPresence {
    match std::env::var_os(name) {
        None => EnvVarPresence::Unset,
        Some(v) if v.to_string_lossy().trim().is_empty() => EnvVarPresence::Empty,
        Some(_) => EnvVarPresence::Set,
    }
}

fn open_seen_store(db_path: Option<&str>, create: bool) -> MudroomResult<Option<SeenStore>> {
    let Some(p) = db_path.map(Path::new) else {
        return Ok(None);
    };
    if create || p.exists() {
        Ok(Some(SeenStore::open(p)?))
    } else {
        Ok(None)
    }
}

struct RecordingSource {
    inner: Arc<dyn SourceEndpoint>,
    listed: Mutex<HashMap<String, EntryMeta>>,
}

impl SourceEndpoint for RecordingSource {
    fn uri(&self) -> &EndpointUri {
        self.inner.uri()
    }

    fn concurrency(&self) -> usize {
        self.inner.concurrency()
    }

    fn list(&self, if_none_match: Option<&str>) -> MudroomResult<ListingResult> {
        let res = self.inner.list(if_none_match)?;
        if let ListingResult::Entries { entries, .. } = &res {
            let mut map = self.listed.lock().unwrap_or_else(|p| p.into_inner());
            for entry in entries {
                map.insert(entry.key.clone(), entry.clone());
            }
        }
        Ok(res)
    }

    fn probe(&self) -> MudroomResult<()> {
        self.inner.probe()
    }

    fn stat(&self, key: &RelPath) -> MudroomResult<Option<EntryMeta>> {
        self.inner.stat(key)
    }

    fn open_stream(&self, key: &RelPath) -> MudroomResult<OpenedStream> {
        self.inner.open_stream(key)
    }

    fn open_random(&self, key: &RelPath) -> MudroomResult<Arc<dyn ByteSource>> {
        self.inner.open_random(key)
    }

    fn open_random_checked(&self, k: &RelPath, et: Option<&str>) -> MudroomResult<OpenedRandom> {
        self.inner.open_random_checked(k, et)
    }

    fn local_path(&self, key: &RelPath) -> Option<PathBuf> {
        self.inner.local_path(key)
    }

    fn remove(&self, key: &RelPath) -> MudroomResult<()> {
        self.inner.remove(key)
    }
}

fn run_plan_job(
    job_id: u64,
    req: PlanBackendRequest,
    transform: Arc<PathTransform>,
    cancel_handle: &JobCancelHandle,
    open_source: &SourceOpener,
) -> BackendEvent {
    if cancel_handle.is_cancelled() {
        return BackendEvent::PlanCancelled { job_id };
    }
    let store = match open_seen_store(req.db_path.as_deref(), false) {
        Ok(s) => s,
        Err(e) => {
            return BackendEvent::PlanFailed {
                job_id,
                error: e.to_string(),
            };
        }
    };
    let engine = match TransportEngine::new(req.transport.clone(), store) {
        Ok(e) => e,
        Err(e) => {
            return BackendEvent::PlanFailed {
                job_id,
                error: e.to_string(),
            };
        }
    };
    cancel_handle.attach(engine.cancel_token());
    if cancel_handle.is_cancelled() {
        return BackendEvent::PlanCancelled { job_id };
    }

    let http = HttpConfig {
        bearer_token_env: req.bearer_token_env,
        ..Default::default()
    };
    let src = match open_source(&req.source, &http, &req.cloud, &req.nas) {
        Ok(s) => s,
        Err(e) => {
            return BackendEvent::PlanFailed {
                job_id,
                error: e.to_string(),
            };
        }
    };
    if cancel_handle.is_cancelled() {
        return BackendEvent::PlanCancelled { job_id };
    }

    let recording_src = RecordingSource {
        inner: src,
        listed: Mutex::new(HashMap::new()),
    };
    let plan = match engine.plan(
        &recording_src,
        &req.destinations,
        &transform,
        req.mode,
        req.resume,
        req.probe_headers,
    ) {
        Ok(p) => p,
        Err(TransferError::Cancelled(_)) => return BackendEvent::PlanCancelled { job_id },
        Err(e) => {
            return BackendEvent::PlanFailed {
                job_id,
                error: e.to_string(),
            };
        }
    };
    if cancel_handle.is_cancelled() {
        return BackendEvent::PlanCancelled { job_id };
    }

    let listed = recording_src
        .listed
        .into_inner()
        .unwrap_or_else(|p| p.into_inner());
    let mut entries = Vec::with_capacity(plan.items.len() + plan.skipped.len());
    for item in &plan.items {
        entries.push((item.source_entry.clone(), None));
    }
    for skip in &plan.skipped {
        let meta = listed
            .get(&skip.key)
            .cloned()
            .unwrap_or_else(|| EntryMeta::new(skip.key.clone()));
        entries.push((meta, None));
    }

    BackendEvent::Planned {
        job_id,
        plan,
        entries,
        is_sample: false,
    }
}

struct TransferJobCtx {
    job_id: u64,
    req: TransferBackendRequest,
    transform: Arc<PathTransform>,
    cancel_handle: Arc<JobCancelHandle>,
    cancellations: Arc<Mutex<HashMap<u64, Arc<JobCancelHandle>>>>,
    tx: SyncSender<BackendEvent>,
    latest_progress: Arc<Mutex<Option<TransferSnapshot>>>,
    open_source: SourceOpener,
    open_dest: DestOpener,
}

struct SnapshotMeta {
    job_id: u64,
    max_ram: u64,
    total_files: usize,
    total_bytes: u64,
    s0: SlabPoolStats,
}

fn finish_job(ctx: &TransferJobCtx, snapshot: TransferSnapshot) {
    ctx.cancellations
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(&ctx.job_id);
    *ctx.latest_progress
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = None;
    let _ = ctx.tx.send(BackendEvent::Finished {
        job_id: ctx.job_id,
        snapshot,
    });
}

fn run_transfer_job(ctx: TransferJobCtx) {
    if ctx.cancel_handle.is_cancelled() {
        finish_job(
            &ctx,
            TransferSnapshot {
                job_id: ctx.job_id,
                state: TransferRunState::Cancelled,
                status_message: "Cancelled before start".to_owned(),
                ..Default::default()
            },
        );
        return;
    }
    let store = match open_seen_store(ctx.req.db_path.as_deref(), true) {
        Ok(s) => s,
        Err(e) => {
            finish_job(&ctx, failed_snapshot(ctx.job_id, e.to_string()));
            return;
        }
    };
    let engine = match TransportEngine::new(ctx.req.transport.clone(), store) {
        Ok(e) => Arc::new(e),
        Err(e) => {
            finish_job(&ctx, failed_snapshot(ctx.job_id, e.to_string()));
            return;
        }
    };
    let cancel = engine.cancel_token();
    ctx.cancel_handle.attach(cancel.clone());

    if ctx.cancel_handle.is_cancelled() {
        finish_job(
            &ctx,
            TransferSnapshot {
                job_id: ctx.job_id,
                state: TransferRunState::Cancelled,
                status_message: "Cancelled before start".to_owned(),
                ..Default::default()
            },
        );
        return;
    }

    let http = HttpConfig {
        bearer_token_env: ctx.req.bearer_token_env.clone(),
        ..Default::default()
    };
    let src = match (ctx.open_source)(&ctx.req.source, &http, &ctx.req.cloud, &ctx.req.nas) {
        Ok(s) => s,
        Err(e) => {
            finish_job(&ctx, failed_snapshot(ctx.job_id, e.to_string()));
            return;
        }
    };
    if ctx.cancel_handle.is_cancelled() {
        finish_job(
            &ctx,
            TransferSnapshot {
                job_id: ctx.job_id,
                state: TransferRunState::Cancelled,
                status_message: "Cancelled before start".to_owned(),
                ..Default::default()
            },
        );
        return;
    }

    let entries = match ctx.req.entries.clone() {
        Some(v) => v,
        None => match src.list(None) {
            Ok(ListingResult::Entries { entries, .. }) => entries,
            Ok(ListingResult::NotModified) => Vec::new(),
            Err(e) => {
                finish_job(&ctx, failed_snapshot(ctx.job_id, e.to_string()));
                return;
            }
        },
    };

    let total_files = entries.len();
    let total_bytes: u64 = entries.iter().filter_map(|e| e.size_bytes).sum();

    let mut raw_dests = Vec::with_capacity(ctx.req.destinations.len());
    let mut lane_states = Vec::with_capacity(ctx.req.destinations.len());
    for d in &ctx.req.destinations {
        match (ctx.open_dest)(d, &http, &ctx.req.cloud, &ctx.req.nas) {
            Ok(ep) => {
                let counters = Arc::new(LaneCounters::new(
                    d.to_string(),
                    Some(d.scheme()),
                    total_files,
                    total_bytes,
                ));
                raw_dests.push(Arc::new(ObservedDest {
                    inner: ep,
                    lane: Arc::clone(&counters),
                }) as Arc<dyn DestEndpoint>);
                lane_states.push(counters);
            }
            Err(e) => {
                finish_job(&ctx, failed_snapshot(ctx.job_id, e.to_string()));
                return;
            }
        }
    }

    let meta = SnapshotMeta {
        job_id: ctx.job_id,
        max_ram: ctx.req.transport.max_ram_bytes,
        total_files,
        total_bytes,
        s0: engine.slab_stats(),
    };

    let (done_tx, done_rx) = mpsc::channel();
    let batch_engine = Arc::clone(&engine);
    let batch_req = BatchTransferRequest {
        source: src,
        destinations: raw_dests,
        entries: Some(entries),
        transform: Arc::clone(&ctx.transform),
        mode: ctx.req.mode,
        resume: ctx.req.resume,
    };

    let worker = thread::spawn(move || {
        let res = batch_engine.transfer_batch(batch_req);
        let _ = done_tx.send(res);
    });

    let started = Instant::now();
    let cadence = Duration::from_millis(PROGRESS_COALESCE_INTERVAL_MS);

    let batch_res = loop {
        match done_rx.recv_timeout(cadence) {
            Ok(res) => break res,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let snap =
                    build_live_snapshot(&meta, &cancel, &engine, started.elapsed(), &lane_states);
                *ctx.latest_progress
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) = Some(snap);
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                break Err(TransferError::Io(
                    "transfer worker thread terminated unexpectedly".into(),
                    true,
                ));
            }
        }
    };

    let _ = worker.join();
    let final_snap = build_final_snapshot(
        &meta,
        &cancel,
        &engine,
        started.elapsed(),
        &lane_states,
        batch_res,
    );
    finish_job(&ctx, final_snap);
}

fn failed_snapshot(job_id: u64, msg: String) -> TransferSnapshot {
    TransferSnapshot {
        job_id,
        state: TransferRunState::Failed,
        status_message: msg,
        ..Default::default()
    }
}

fn build_live_snapshot(
    meta: &SnapshotMeta,
    cancel: &CancellationToken,
    engine: &TransportEngine,
    elapsed: Duration,
    lanes: &[Arc<LaneCounters>],
) -> TransferSnapshot {
    let secs = elapsed.as_secs_f64().max(0.001);
    let s1 = engine.slab_stats();
    let r1 = engine.rate_stats();
    let lane_snaps: Vec<DestLaneProgress> = lanes
        .iter()
        .map(|l| l.snapshot(secs, cancel.is_cancelled(), false, false))
        .collect();

    let files_succeeded = lane_snaps.iter().map(|l| l.files_done).min().unwrap_or(0);
    let files_failed = lane_snaps.iter().map(|l| l.files_failed).max().unwrap_or(0);
    let raw_bytes = lane_snaps
        .iter()
        .map(|l| l.bytes_written)
        .max()
        .unwrap_or(0);
    let bytes_read = if meta.total_bytes > 0 {
        raw_bytes.min(meta.total_bytes)
    } else {
        raw_bytes
    };

    let state = if cancel.is_cancelled() {
        TransferRunState::Cancelling
    } else {
        TransferRunState::Running
    };

    TransferSnapshot {
        job_id: meta.job_id,
        state,
        files_succeeded,
        files_failed,
        files_ignored: 0,
        files_total: meta.total_files,
        bytes_read,
        total_bytes: meta.total_bytes,
        throughput_mb_s: (bytes_read as f64 / 1_000_000.0) / secs,
        lanes: lane_snaps,
        telemetry: telemetry_from_stats(&meta.s0, &s1, meta.max_ram, &r1, None),
        recent_errors: Vec::new(),
        status_message: if cancel.is_cancelled() {
            "Cancelling...".to_owned()
        } else {
            format!("Transferring {} file(s)...", meta.total_files)
        },
    }
}

fn build_final_snapshot(
    meta: &SnapshotMeta,
    cancel: &CancellationToken,
    engine: &TransportEngine,
    elapsed: Duration,
    lanes: &[Arc<LaneCounters>],
    res: MudroomResult<mudroom_core::BatchTransferReport>,
) -> TransferSnapshot {
    let secs = elapsed.as_secs_f64().max(0.001);
    let s1 = engine.slab_stats();
    let r1 = engine.rate_stats();
    let cancelled = cancel.is_cancelled();

    match res {
        Ok(rep) => {
            let mut recent_errors = Vec::new();
            let mut file_level_errors = 0usize;
            for f in &rep.files {
                if let Some(err) = &f.error {
                    file_level_errors += 1;
                    if recent_errors.len() < MAX_RECENT_ERRORS {
                        recent_errors.push(TransferErrorEntry {
                            source_key: f.source_key.clone(),
                            dest_uri: String::new(),
                            message: err.clone(),
                            retryable: false,
                        });
                    }
                }
                for d in &f.destinations {
                    if let Some(err) = &d.error
                        && recent_errors.len() < MAX_RECENT_ERRORS
                    {
                        recent_errors.push(TransferErrorEntry {
                            source_key: f.source_key.clone(),
                            dest_uri: d.dest_uri.to_string(),
                            message: err.clone(),
                            retryable: d.retryable,
                        });
                    }
                }
            }
            let state = if cancelled {
                TransferRunState::Cancelled
            } else if rep.files_failed > 0 {
                TransferRunState::Failed
            } else {
                TransferRunState::Completed
            };

            let active_files = rep.files.len().saturating_sub(rep.files_ignored);
            let mut lane_snaps: Vec<DestLaneProgress> = lanes
                .iter()
                .map(|l| l.snapshot(secs, cancelled, true, rep.files_failed > 0))
                .collect();

            // Reconcile per-lane totals & errors directly from BatchTransferReport.
            for (idx, lane_snap) in lane_snaps.iter_mut().enumerate() {
                let mut done = 0usize;
                let mut failed = file_level_errors;
                let mut written = 0u64;
                let mut last_err: Option<(String, bool)> = None;
                for f in rep.files.iter().filter(|f| !f.ignored) {
                    if let Some(d) = f.destinations.get(idx) {
                        written = written.saturating_add(d.bytes_written);
                        match d.status {
                            TransferStatus::Committed | TransferStatus::Skipped => done += 1,
                            TransferStatus::Failed => {
                                failed += 1;
                                if let Some(msg) = &d.error {
                                    last_err = Some((msg.clone(), d.retryable));
                                }
                            }
                        }
                    } else if let Some(err) = &f.error {
                        last_err = Some((err.clone(), false));
                    }
                }
                lane_snap.files_total = active_files;
                lane_snap.files_done = done;
                lane_snap.files_failed = failed;
                if written > 0 {
                    lane_snap.bytes_written = written;
                }
                lane_snap.throughput_mb_s = (lane_snap.bytes_written as f64 / 1_000_000.0) / secs;
                if let Some((msg, retryable)) = last_err {
                    lane_snap.last_error = Some(msg);
                    lane_snap.retryable = retryable;
                }
                lane_snap.status = if cancelled {
                    LaneStatus::Cancelled
                } else if failed > 0 || (done < active_files && rep.files_failed > 0) {
                    LaneStatus::PartialError
                } else {
                    LaneStatus::Done
                };
            }

            let status_message = match state {
                TransferRunState::Cancelled => "Transfer cancelled cleanly".to_owned(),
                TransferRunState::Failed => format!(
                    "Finished with {} failure(s) ({} succeeded)",
                    rep.files_failed, rep.files_succeeded
                ),
                _ => format!(
                    "Completed {} file(s) ({} ignored)",
                    rep.files_succeeded, rep.files_ignored
                ),
            };
            TransferSnapshot {
                job_id: meta.job_id,
                state,
                files_succeeded: rep.files_succeeded,
                files_failed: rep.files_failed,
                files_ignored: rep.files_ignored,
                files_total: meta.total_files,
                bytes_read: rep.total_bytes_read,
                total_bytes: meta.total_bytes.max(rep.total_bytes_read),
                throughput_mb_s: (rep.total_bytes_read as f64 / 1_000_000.0) / secs,
                lanes: lane_snaps,
                telemetry: telemetry_from_stats(&meta.s0, &s1, meta.max_ram, &r1, Some(&rep.stats)),
                recent_errors,
                status_message,
            }
        }
        Err(TransferError::Cancelled(msg)) => {
            let lane_snaps: Vec<DestLaneProgress> = lanes
                .iter()
                .map(|l| l.snapshot(secs, true, true, false))
                .collect();
            let files_succeeded = lane_snaps.iter().map(|l| l.files_done).min().unwrap_or(0);
            let files_failed = lane_snaps.iter().map(|l| l.files_failed).max().unwrap_or(0);
            let bytes_read = lane_snaps
                .iter()
                .map(|l| l.bytes_written)
                .max()
                .unwrap_or(0);
            TransferSnapshot {
                job_id: meta.job_id,
                state: TransferRunState::Cancelled,
                files_succeeded,
                files_failed,
                files_ignored: 0,
                files_total: meta.total_files,
                bytes_read,
                total_bytes: meta.total_bytes.max(bytes_read),
                throughput_mb_s: (bytes_read as f64 / 1_000_000.0) / secs,
                lanes: lane_snaps,
                telemetry: telemetry_from_stats(&meta.s0, &s1, meta.max_ram, &r1, None),
                recent_errors: Vec::new(),
                status_message: format!("Cancelled: {msg}"),
            }
        }
        Err(e) => {
            let err_msg = e.to_string();
            let mut lane_snaps: Vec<DestLaneProgress> = lanes
                .iter()
                .map(|l| l.snapshot(secs, cancelled, true, !cancelled))
                .collect();
            for lane in &mut lane_snaps {
                if !cancelled && lane.last_error.is_none() {
                    lane.last_error = Some(err_msg.clone());
                }
            }
            let files_succeeded = lane_snaps.iter().map(|l| l.files_done).min().unwrap_or(0);
            let files_failed = lane_snaps
                .iter()
                .map(|l| l.files_failed)
                .max()
                .unwrap_or(0)
                .max(usize::from(!cancelled));
            let bytes_read = lane_snaps
                .iter()
                .map(|l| l.bytes_written)
                .max()
                .unwrap_or(0);
            TransferSnapshot {
                job_id: meta.job_id,
                state: if cancelled {
                    TransferRunState::Cancelled
                } else {
                    TransferRunState::Failed
                },
                files_succeeded,
                files_failed,
                files_ignored: 0,
                files_total: meta.total_files,
                bytes_read,
                total_bytes: meta.total_bytes.max(bytes_read),
                throughput_mb_s: (bytes_read as f64 / 1_000_000.0) / secs,
                lanes: lane_snaps,
                telemetry: telemetry_from_stats(&meta.s0, &s1, meta.max_ram, &r1, None),
                recent_errors: vec![TransferErrorEntry {
                    source_key: String::new(),
                    dest_uri: String::new(),
                    message: err_msg.clone(),
                    retryable: e.is_retryable(),
                }],
                status_message: err_msg,
            }
        }
    }
}

fn telemetry_from_stats(
    s0: &SlabPoolStats,
    s1: &SlabPoolStats,
    max_ram: u64,
    r1: &mudroom_transport::RateLimiterStats,
    final_stats: Option<&mudroom_core::TransportStats>,
) -> PoolTelemetry {
    let acq0 = s0.acquires_bulk.saturating_add(s0.acquires_priority);
    let acq1 = s1.acquires_bulk.saturating_add(s1.acquires_priority);
    let reuses = final_stats.map_or_else(
        || {
            acq1.saturating_sub(acq0)
                .saturating_sub(s1.peak_in_use as u64)
        },
        |st| st.slab_reuses,
    );
    let total_acq = acq1.saturating_sub(acq0);
    let reuse_pct = if total_acq > 0 {
        ((reuses as f64 / total_acq as f64) * 100.0).clamp(0.0, 100.0)
    } else {
        0.0
    };
    let in_use = s1.bulk_in_use.saturating_add(s1.priority_in_use);
    let peak_bytes = (s1.peak_in_use as u64).saturating_mul(s1.slab_bytes as u64);

    PoolTelemetry {
        slab_size_bytes: s1.slab_bytes,
        slab_total: s1.total_slabs,
        slab_in_use: in_use,
        slab_budget_bytes: max_ram,
        slab_peak_bytes: peak_bytes,
        slab_reuses: reuses,
        slab_reuse_pct: reuse_pct,
        kernel_copies: final_stats.map_or(0, |st| st.kernel_copies),
        striped_reads: final_stats.map_or(0, |st| st.striped_reads),
        streamed_reads: final_stats.map_or(0, |st| st.streamed_reads),
        buffered_fallbacks: final_stats.map_or(0, |st| st.buffered_fallbacks),
        bytes_granted: final_stats.map_or(r1.bytes_granted, |st| st.bytes_granted),
        ops_granted: final_stats.map_or(r1.ops_granted, |st| st.ops_granted),
        rate_waits: final_stats.map_or(r1.waits, |st| st.rate_waits),
    }
}

struct LaneCounters {
    dest_uri: String,
    scheme: Option<EndpointScheme>,
    files_total: usize,
    bytes_total: u64,
    files_done: AtomicUsize,
    files_failed: AtomicUsize,
    bytes_written: AtomicU64,
    active_workers: AtomicUsize,
    last_error: Mutex<Option<(String, bool)>>,
}

impl LaneCounters {
    fn new(
        dest_uri: String,
        scheme: Option<EndpointScheme>,
        files_total: usize,
        bytes_total: u64,
    ) -> Self {
        Self {
            dest_uri,
            scheme,
            files_total,
            bytes_total,
            files_done: AtomicUsize::new(0),
            files_failed: AtomicUsize::new(0),
            bytes_written: AtomicU64::new(0),
            active_workers: AtomicUsize::new(0),
            last_error: Mutex::new(None),
        }
    }

    fn record_error(&self, msg: String, retryable: bool) {
        *self.last_error.lock().unwrap_or_else(|p| p.into_inner()) = Some((msg, retryable));
    }

    fn snapshot(
        &self,
        secs: f64,
        cancelled: bool,
        finished: bool,
        batch_had_errors: bool,
    ) -> DestLaneProgress {
        let files_done = self.files_done.load(Ordering::Relaxed);
        let files_failed = self.files_failed.load(Ordering::Relaxed);
        let bytes_written = self.bytes_written.load(Ordering::Relaxed);
        let active_workers = self.active_workers.load(Ordering::Relaxed);
        let (last_error, retryable) = self
            .last_error
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
            .map_or((None, false), |(m, r)| (Some(m), r));

        let status = if cancelled && finished {
            LaneStatus::Cancelled
        } else if files_failed > 0 || (finished && batch_had_errors) {
            LaneStatus::PartialError
        } else if finished || (self.files_total > 0 && files_done >= self.files_total) {
            LaneStatus::Done
        } else if active_workers > 0 || bytes_written > 0 || files_done > 0 {
            LaneStatus::Active
        } else {
            LaneStatus::Pending
        };

        DestLaneProgress {
            dest_uri: self.dest_uri.clone(),
            scheme: self.scheme,
            files_done,
            files_failed,
            files_total: self.files_total,
            bytes_written,
            bytes_total: self.bytes_total,
            throughput_mb_s: (bytes_written as f64 / 1_000_000.0) / secs,
            active_workers,
            status,
            last_error,
            retryable,
        }
    }
}

struct ObservedDest {
    inner: Arc<dyn DestEndpoint>,
    lane: Arc<LaneCounters>,
}

impl DestEndpoint for ObservedDest {
    fn uri(&self) -> &EndpointUri {
        self.inner.uri()
    }

    fn concurrency(&self) -> usize {
        self.inner.concurrency()
    }

    fn stat(&self, key: &mudroom_core::RelPath) -> MudroomResult<Option<EntryMeta>> {
        self.inner.stat(key)
    }

    fn open_staged(&self, hint_key: &mudroom_core::RelPath) -> MudroomResult<Box<dyn StagedSink>> {
        match self.inner.open_staged(hint_key) {
            Ok(inner) => {
                self.lane.active_workers.fetch_add(1, Ordering::Relaxed);
                Ok(Box::new(ObservedSink {
                    inner: Some(inner),
                    lane: Arc::clone(&self.lane),
                    streamed_bytes: 0,
                    finished: false,
                }))
            }
            Err(e) => {
                self.lane.files_failed.fetch_add(1, Ordering::Relaxed);
                self.lane.record_error(e.to_string(), e.is_retryable());
                Err(e)
            }
        }
    }

    fn open_staged_with(
        &self,
        hint_key: &mudroom_core::RelPath,
        key_final: bool,
        cancel: Option<&CancellationToken>,
    ) -> MudroomResult<Box<dyn StagedSink>> {
        match self.inner.open_staged_with(hint_key, key_final, cancel) {
            Ok(inner) => {
                self.lane.active_workers.fetch_add(1, Ordering::Relaxed);
                Ok(Box::new(ObservedSink {
                    inner: Some(inner),
                    lane: Arc::clone(&self.lane),
                    streamed_bytes: 0,
                    finished: false,
                }))
            }
            Err(e) => {
                self.lane.files_failed.fetch_add(1, Ordering::Relaxed);
                self.lane.record_error(e.to_string(), e.is_retryable());
                Err(e)
            }
        }
    }
}

struct ObservedSink {
    inner: Option<Box<dyn StagedSink>>,
    lane: Arc<LaneCounters>,
    streamed_bytes: u64,
    finished: bool,
}

impl ObservedSink {
    fn mark_finished(&mut self) {
        if !self.finished {
            self.finished = true;
            self.lane.active_workers.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

impl Drop for ObservedSink {
    fn drop(&mut self) {
        self.mark_finished();
    }
}

impl ByteSink for ObservedSink {
    fn write_chunk(&mut self, chunk: &[u8]) -> ImgResult<()> {
        if let Some(inner) = self.inner.as_mut() {
            if let Err(e) = inner.write_chunk(chunk) {
                self.lane.record_error(e.to_string(), false);
                return Err(e);
            }
            let n = chunk.len() as u64;
            self.streamed_bytes = self.streamed_bytes.saturating_add(n);
            self.lane.bytes_written.fetch_add(n, Ordering::Relaxed);
        }
        Ok(())
    }

    fn finish(&mut self) -> ImgResult<()> {
        if let Some(inner) = self.inner.as_mut()
            && let Err(e) = inner.finish()
        {
            self.lane.record_error(e.to_string(), false);
            return Err(e);
        }
        Ok(())
    }
}

impl StagedSink for ObservedSink {
    fn bytes_written(&self) -> u64 {
        self.inner.as_ref().map_or(0, |s| s.bytes_written())
    }

    fn local_stage(&mut self) -> Option<(&Path, &mut u64)> {
        self.inner.as_mut().and_then(|s| s.local_stage())
    }

    fn commit(
        mut self: Box<Self>,
        key: &mudroom_core::RelPath,
        expected: u64,
        hash: AssetId,
        col: CollisionPolicy,
    ) -> MudroomResult<CommitOutcome> {
        let inner = self
            .inner
            .take()
            .expect("ObservedSink inner missing on commit");
        let res = inner.commit(key, expected, hash, col);
        self.mark_finished();
        match &res {
            Ok(CommitOutcome::Committed(_, written)) => {
                let extra = written.saturating_sub(self.streamed_bytes);
                if extra > 0 {
                    self.lane.bytes_written.fetch_add(extra, Ordering::Relaxed);
                }
                self.lane.files_done.fetch_add(1, Ordering::Relaxed);
            }
            Ok(CommitOutcome::SkippedSameHash(_)) => {
                self.lane.files_done.fetch_add(1, Ordering::Relaxed);
            }
            Err(e) => {
                self.lane.files_failed.fetch_add(1, Ordering::Relaxed);
                self.lane.record_error(e.to_string(), e.is_retryable());
            }
        }
        res
    }

    fn abort(mut self: Box<Self>) {
        if let Some(inner) = self.inner.take() {
            inner.abort();
        }
        self.mark_finished();
    }
}
