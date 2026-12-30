use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use libimg_core::ImgResult;
use libimg_io::{ByteSink, ByteSource, CancellationToken, SlabPoolStats};
use mudroom_catalog::{
    ActorId, Asset, CatalogCheckout, CatalogCheckoutStatus, CatalogFormat, CatalogPredicateQuery,
    CatalogSearchHit, CatalogState, CatalogStore, CheckoutMode, CollectionKind, ColorLabel,
    ConversionDirection, ConversionReport, ExportOptions, FidelityTier, Flag, ImportOptions,
    PostgresCatalogStore, PostgresHubConfig, Rating, SearchSort, SmartPredicate,
    SqliteCatalogStore, TagPath, TransportCatalogStore, convert_catalog as run_convert_catalog,
    import_with_format, redact_uri_credentials, sync_with_events,
};
use mudroom_core::{
    AssetId, CloudConfig, CollisionPolicy, EndpointScheme, EndpointUri, EntryMeta, NasConfig,
    PathTransform, RelPath, Result as MudroomResult, TransferError, TransferStatus, parse_query,
    validate_env_name,
};
use mudroom_io::{
    BatchTransferRequest, CommitOutcome, DestEndpoint, HttpConfig, ListingResult, OpenedRandom,
    OpenedStream, SeenStore, SourceEndpoint, StagedSink, TransportEngine, open_dest_with,
    open_source_with,
};

use crate::backend::{
    BackendEvent, DestLaneProgress, LaneStatus, MAX_RECENT_ERRORS, PROGRESS_COALESCE_INTERVAL_MS,
    PlanBackendRequest, PoolTelemetry, TransferBackendRequest, TransferErrorEntry,
    TransferRunState, TransferSnapshot, TransportUiBackend,
};
use crate::catalog::{
    CatalogAssetRow, CatalogCheckoutMode, CatalogCheckoutUiStatus, CatalogConversionSummary,
    CatalogConvertRequest, CatalogDiagnosticRow, CatalogFacetEntry, CatalogFacets,
    CatalogFidelityTier, CatalogFormatUi, CatalogJudgmentCallRow, CatalogLocationSummary,
    CatalogOpenRequest, CatalogOpenResponse, CatalogSearchRequest, CatalogSearchResponse,
    CatalogSyncRequest, CatalogSyncResponse, CatalogSyncSummary, CatalogVariantSummary,
};
use crate::doctor::{
    DoctorRequest, DoctorSummary, EnvVarPresence, check_endpoint_credential_isolation,
    evaluate_doctor_with_lookup,
};

const EVENT_CHANNEL_CAPACITY: usize = 256;

/// Pluggable source endpoint opener (defaults to [`mudroom_io::open_source_with`]).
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

/// Pluggable destination endpoint opener (defaults to [`mudroom_io::open_dest_with`]).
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

/// Cached opened catalog state + disposable SQLite FTS5 index for fast repeat searches.
struct CachedCatalog {
    key: String,
    state: CatalogState,
    store: SqliteCatalogStore,
    checkout_status: Option<CatalogCheckoutUiStatus>,
}

/// Thread-safe handle allowing HTTP handlers or background workers to execute catalog
/// open/search/convert/sync without holding the [`LocalBackend`] mutex.
#[derive(Clone)]
pub struct CatalogEngineHandle {
    cache: Arc<Mutex<Option<Arc<CachedCatalog>>>>,
    cloud: CloudConfig,
    nas: NasConfig,
}

type RepaintCallback = Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>>;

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
    catalog_cache: Arc<Mutex<Option<Arc<CachedCatalog>>>>,
    cloud: CloudConfig,
    nas: NasConfig,
    repaint_cb: RepaintCallback,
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
            catalog_cache: Arc::new(Mutex::new(None)),
            cloud: CloudConfig::default(),
            nas: NasConfig::default(),
            repaint_cb: Arc::new(Mutex::new(None)),
        }
    }

    pub fn with_configs(mut self, cloud: CloudConfig, nas: NasConfig) -> Self {
        self.cloud = cloud;
        self.nas = nas;
        self
    }

    /// Returns a cloneable catalog handle that runs without holding the backend lock.
    pub fn catalog_handle(&self) -> CatalogEngineHandle {
        CatalogEngineHandle {
            cache: Arc::clone(&self.catalog_cache),
            cloud: self.cloud.clone(),
            nas: self.nas.clone(),
        }
    }

    fn wake_ui(repaint_cb: &RepaintCallback) {
        let cb = repaint_cb.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if let Some(cb) = cb {
            cb();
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

    fn set_repaint_callback(&mut self, cb: Arc<dyn Fn() + Send + Sync>) {
        *self.repaint_cb.lock().unwrap_or_else(|p| p.into_inner()) = Some(cb);
    }

    fn load_catalog(&mut self, req: CatalogOpenRequest) -> Result<u64, String> {
        if let Some(env_name) = req
            .pg_password_env
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            validate_env_name(env_name).map_err(|e| e.to_string())?;
        }
        self.next_id += 1;
        let job_id = self.next_id;
        let tx = self.tx.clone();
        let handle = self.catalog_handle();
        let repaint = Arc::clone(&self.repaint_cb);
        thread::spawn(move || {
            let ev = match handle.open(&req) {
                Ok(resp) => BackendEvent::CatalogLoaded {
                    job_id,
                    catalog_id: resp.catalog_id,
                    backend: resp.backend,
                    hits: resp.hits,
                    facets: resp.facets,
                    checkout_status: resp.checkout_status,
                },
                Err(error) => BackendEvent::CatalogFailed {
                    job_id,
                    operation: "open".to_owned(),
                    error,
                },
            };
            let _ = tx.send(ev);
            Self::wake_ui(&repaint);
        });
        Ok(job_id)
    }

    fn search_catalog(&mut self, req: CatalogSearchRequest) -> Result<u64, String> {
        if let Some(env_name) = req
            .pg_password_env
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            validate_env_name(env_name).map_err(|e| e.to_string())?;
        }
        self.next_id += 1;
        let job_id = self.next_id;
        let tx = self.tx.clone();
        let handle = self.catalog_handle();
        let repaint = Arc::clone(&self.repaint_cb);
        thread::spawn(move || {
            let ev = match handle.search(&req) {
                Ok(resp) => BackendEvent::CatalogSearchResults {
                    job_id,
                    catalog_id: resp.catalog_id,
                    backend: resp.backend,
                    query: resp.query,
                    total: resp.total,
                    elapsed_us: resp.elapsed_us,
                    hits: resp.hits,
                    facets: resp.facets,
                },
                Err(error) => BackendEvent::CatalogFailed {
                    job_id,
                    operation: "search".to_owned(),
                    error,
                },
            };
            let _ = tx.send(ev);
            Self::wake_ui(&repaint);
        });
        Ok(job_id)
    }

    fn convert_catalog(&mut self, req: CatalogConvertRequest) -> Result<u64, String> {
        self.next_id += 1;
        let job_id = self.next_id;
        let tx = self.tx.clone();
        let handle = self.catalog_handle();
        let repaint = Arc::clone(&self.repaint_cb);
        thread::spawn(move || {
            let ev = match handle.convert(&req) {
                Ok(report) => BackendEvent::CatalogConverted { job_id, report },
                Err(error) => BackendEvent::CatalogFailed {
                    job_id,
                    operation: "convert".to_owned(),
                    error,
                },
            };
            let _ = tx.send(ev);
            Self::wake_ui(&repaint);
        });
        Ok(job_id)
    }

    fn sync_catalog(&mut self, req: CatalogSyncRequest) -> Result<u64, String> {
        if let Some(env_name) = req
            .pg_password_env
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            validate_env_name(env_name).map_err(|e| e.to_string())?;
        }
        self.next_id += 1;
        let job_id = self.next_id;
        let tx = self.tx.clone();
        let handle = self.catalog_handle();
        let repaint = Arc::clone(&self.repaint_cb);
        thread::spawn(move || {
            let ev = match handle.sync(&req) {
                Ok(resp) => BackendEvent::CatalogSynced {
                    job_id,
                    sync: resp.sync,
                    checkout_status: resp.checkout_status,
                    hits: resp.hits,
                    facets: resp.facets,
                },
                Err(error) => BackendEvent::CatalogFailed {
                    job_id,
                    operation: "sync".to_owned(),
                    error,
                },
            };
            let _ = tx.send(ev);
            Self::wake_ui(&repaint);
        });
        Ok(job_id)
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
    r1: &mudroom_io::RateLimiterStats,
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

fn cache_key_for(catalog_path: &str, hub_uri: Option<&str>, catalog_id: Option<&str>) -> String {
    let p = catalog_path.trim();
    if !p.is_empty() {
        format!("path:{p}")
    } else {
        use std::hash::{Hash, Hasher};
        let hub = hub_uri.map(str::trim).unwrap_or_default();
        let mut h = std::collections::hash_map::DefaultHasher::new();
        hub.hash(&mut h);
        let digest = h.finish();
        let cid = catalog_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("mudroom");
        format!("hub:{cid}:{digest:016x}")
    }
}

pub fn scrub_uri_query_secrets(input: &str) -> String {
    let base = redact_uri_credentials(input);
    let mut out = base;
    for key in [
        "sig=",
        "signature=",
        "x-amz-signature=",
        "x-amz-security-token=",
        "x-goog-signature=",
        "access_token=",
        "token=",
        "sas=",
        "secret=",
        "client_secret=",
    ] {
        let mut rebuilt = String::with_capacity(out.len());
        let mut rest = out.as_str();
        while !rest.is_empty() {
            let lower = rest.to_ascii_lowercase();
            if let Some(idx) = lower.find(key) {
                let prefix_ok = idx == 0
                    || matches!(rest.as_bytes()[idx - 1], b'?' | b'&' | b';' | b' ' | b',');
                let val_start = idx + key.len();
                if prefix_ok {
                    rebuilt.push_str(&rest[..val_start]);
                    rebuilt.push_str("[REDACTED]");
                    let after = &rest[val_start..];
                    let end = after
                        .find(|c: char| {
                            matches!(c, '&' | '#' | ' ' | '\t' | '\r' | '\n' | '"' | '\'' | ')')
                        })
                        .unwrap_or(after.len());
                    rest = &after[end..];
                } else {
                    rebuilt.push_str(&rest[..val_start]);
                    rest = &rest[val_start..];
                }
            } else {
                rebuilt.push_str(rest);
                break;
            }
        }
        out = rebuilt;
    }
    out
}

fn default_catalog_id(path: &Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s.trim_end_matches(".mudroom.cat").trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("mudroom")
        .to_owned()
}

fn infer_target_format(path: &Path) -> Result<CatalogFormat, String> {
    if !path.exists() && path.extension().is_none() {
        return Ok(CatalogFormat::Xmp);
    }
    CatalogFormat::infer_from_path(path).map_err(|e| scrub_uri_query_secrets(&e.to_string()))
}

fn to_catalog_format(fmt: CatalogFormatUi) -> CatalogFormat {
    match fmt {
        CatalogFormatUi::Canonical => CatalogFormat::Canonical,
        CatalogFormatUi::Lightroom => CatalogFormat::Lightroom,
        CatalogFormatUi::CaptureOne => CatalogFormat::CaptureOne,
        CatalogFormatUi::Darktable => CatalogFormat::Darktable,
        CatalogFormatUi::DigiKam => CatalogFormat::DigiKam,
        CatalogFormatUi::PhotoMechanic => CatalogFormat::PhotoMechanic,
        CatalogFormatUi::ApplePhotos => CatalogFormat::ApplePhotos,
        CatalogFormatUi::Xmp => CatalogFormat::Xmp,
    }
}

fn to_ui_format(fmt: CatalogFormat) -> CatalogFormatUi {
    match fmt {
        CatalogFormat::Canonical => CatalogFormatUi::Canonical,
        CatalogFormat::Lightroom => CatalogFormatUi::Lightroom,
        CatalogFormat::CaptureOne => CatalogFormatUi::CaptureOne,
        CatalogFormat::Darktable => CatalogFormatUi::Darktable,
        CatalogFormat::DigiKam => CatalogFormatUi::DigiKam,
        CatalogFormat::PhotoMechanic => CatalogFormatUi::PhotoMechanic,
        CatalogFormat::ApplePhotos => CatalogFormatUi::ApplePhotos,
        CatalogFormat::Xmp => CatalogFormatUi::Xmp,
    }
}

fn to_ui_fidelity(tier: FidelityTier) -> CatalogFidelityTier {
    match tier {
        FidelityTier::Lossless => CatalogFidelityTier::Lossless,
        FidelityTier::Approximate => CatalogFidelityTier::Approximate,
        FidelityTier::Passthrough => CatalogFidelityTier::Passthrough,
    }
}

fn to_ui_checkout_mode(mode: CheckoutMode) -> CatalogCheckoutMode {
    match mode {
        CheckoutMode::Online => CatalogCheckoutMode::Online,
        CheckoutMode::Offline => CatalogCheckoutMode::Offline,
    }
}

fn checkout_status_to_ui(
    st: &CatalogCheckoutStatus,
    pg_password_env: Option<&str>,
) -> CatalogCheckoutUiStatus {
    CatalogCheckoutUiStatus {
        catalog_id: st.catalog_id.clone(),
        source_kind: "checkout".to_owned(),
        mode: to_ui_checkout_mode(st.mode),
        actor_id: Some(st.actor_id.to_string()),
        hub_uri: st.hub_uri.as_deref().map(scrub_uri_query_secrets),
        pg_password_env: pg_password_env.map(ToOwned::to_owned),
        pending_local_events: st.pending_local_events,
        total_events: st.total_events,
        assets: st.assets,
        collections: st.collections,
        cache_present: st.cache_present,
    }
}

fn summarize_edit(
    delta: &mudroom_catalog::EditDelta,
    foreign: &BTreeMap<String, String>,
) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(ev) = delta.ev_delta {
        parts.push(format!("EV {ev:+.2}"));
    }
    if let Some(wb) = delta.wb_temp_k {
        parts.push(format!("WB {wb:.0}K"));
    }
    if let Some(c) = delta.contrast {
        parts.push(format!("Contrast {c:+.0}"));
    }
    if let Some(s) = delta.saturation {
        parts.push(format!("Sat {s:+.0}"));
    }
    if delta.crop.is_some() {
        parts.push("Crop".to_owned());
    }
    if !foreign.is_empty() {
        let keys: Vec<&str> = foreign.keys().map(String::as_str).collect();
        parts.push(format!("passthrough:[{}]", keys.join(",")));
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

fn collections_for_asset_map(state: &CatalogState) -> HashMap<AssetId, Vec<String>> {
    let assets = state.active_assets();
    let cols = state.active_collections();
    let mut map: HashMap<AssetId, Vec<String>> = HashMap::new();
    for col in cols {
        match &col.kind {
            CollectionKind::Static { items } => {
                let mut seen = HashSet::new();
                for item in items {
                    if seen.insert(item.asset_id) {
                        map.entry(item.asset_id).or_default().push(col.name.clone());
                    }
                }
            }
            CollectionKind::Smart { query } => {
                for asset in &assets {
                    if query.matches(asset) {
                        map.entry(asset.id).or_default().push(col.name.clone());
                    }
                }
            }
            CollectionKind::Container => {}
        }
    }
    map
}

fn asset_to_row(asset: &Asset, col_names: &[String], score: f64) -> CatalogAssetRow {
    let mut filenames = Vec::new();
    let mut seen_fn = BTreeSet::new();
    let mut locations = Vec::with_capacity(asset.locations.len());
    for loc in &asset.locations {
        let fname = loc.rel_path.file_name().to_owned();
        if !fname.is_empty() && seen_fn.insert(fname.clone()) {
            filenames.push(fname);
        }
        let endpoint = scrub_uri_query_secrets(loc.endpoint_uri.as_str());
        let rel_path = loc.rel_path.to_string();
        let rel_clean = rel_path.trim_start_matches('/');
        let raw = if let Some((base, query)) = endpoint.split_once('?') {
            format!("{}/{}?{}", base.trim_end_matches('/'), rel_clean, query)
        } else {
            format!("{}/{}", endpoint.trim_end_matches('/'), rel_clean)
        };
        locations.push(CatalogLocationSummary {
            endpoint,
            rel_path,
            present: loc.present,
            raw,
        });
    }
    let short_id = asset.id.short_hex_8();
    let primary_filename = filenames
        .first()
        .cloned()
        .unwrap_or_else(|| short_id.clone());

    let mut variants: Vec<CatalogVariantSummary> = asset
        .variants
        .values()
        .map(|v| CatalogVariantSummary {
            variant_id: v.id.to_string(),
            name: v.name.clone(),
            is_master: v.is_master,
            look_profile_id: v.look_profile_id.clone(),
            edit_summary: summarize_edit(&v.edit_delta, &v.foreign_passthrough),
        })
        .collect();
    if variants.is_empty() {
        variants.push(CatalogVariantSummary {
            variant_id: "master".to_owned(),
            name: Some("Master".to_owned()),
            is_master: true,
            look_profile_id: None,
            edit_summary: None,
        });
    }

    CatalogAssetRow {
        asset_id: asset.id.to_hex(),
        short_id,
        filenames,
        primary_filename,
        title: asset.metadata.title.clone(),
        description: asset.metadata.description.clone(),
        rating: asset.metadata.rating.as_i8(),
        flag: asset.metadata.flag.as_str().to_owned(),
        color_label: asset
            .metadata
            .color_label
            .as_ref()
            .map(|c| c.as_str().to_owned()),
        tags: asset
            .metadata
            .tags
            .iter()
            .map(|t| t.as_str().to_owned())
            .collect(),
        collections: col_names.to_vec(),
        locations,
        variants,
        camera_make: asset.metadata.camera_make.clone(),
        camera_model: asset.metadata.camera_model.clone(),
        lens: asset.metadata.lens.clone(),
        capture_time: asset.metadata.capture_time.clone(),
        format: asset.format.clone(),
        byte_len: asset.byte_len,
        score,
    }
}

fn hit_to_row(
    hit: &CatalogSearchHit,
    asset_map: Option<&HashMap<AssetId, &Asset>>,
    col_map: Option<&HashMap<AssetId, Vec<String>>>,
) -> CatalogAssetRow {
    if let Some(assets) = asset_map
        && let Some(asset) = assets.get(&hit.asset_id)
    {
        let cols = col_map
            .and_then(|m| m.get(&hit.asset_id))
            .map_or(&[][..], Vec::as_slice);
        return asset_to_row(asset, cols, hit.score);
    }

    let short_id = hit.asset_id.short_hex_8();
    let primary_filename = hit
        .filenames
        .first()
        .cloned()
        .unwrap_or_else(|| short_id.clone());
    let locations = hit
        .locations
        .iter()
        .map(|raw| {
            let clean = scrub_uri_query_secrets(raw);
            let (endpoint, rel_path) = if let Some((ep, rel)) = clean.rsplit_once('/') {
                (ep.to_owned(), rel.to_owned())
            } else {
                (clean.clone(), String::new())
            };
            CatalogLocationSummary {
                endpoint,
                rel_path,
                present: true,
                raw: clean,
            }
        })
        .collect();
    CatalogAssetRow {
        asset_id: hit.asset_id.to_hex(),
        short_id,
        filenames: hit.filenames.clone(),
        primary_filename,
        title: hit.title.clone(),
        description: hit.description.clone(),
        rating: hit.rating.as_i8(),
        flag: hit.flag.as_str().to_owned(),
        color_label: hit.color_label.as_ref().map(|c| c.as_str().to_owned()),
        tags: hit.tags.iter().map(|t| t.as_str().to_owned()).collect(),
        collections: hit.collections.clone(),
        locations,
        variants: vec![CatalogVariantSummary {
            variant_id: "master".to_owned(),
            name: Some("Master".to_owned()),
            is_master: true,
            look_profile_id: None,
            edit_summary: None,
        }],
        camera_make: hit.camera_make.clone(),
        camera_model: hit.camera_model.clone(),
        lens: hit.lens.clone(),
        capture_time: None,
        format: None,
        byte_len: None,
        score: hit.score,
    }
}

fn hits_from_state(state: &CatalogState, limit: usize) -> Vec<CatalogAssetRow> {
    let col_map = collections_for_asset_map(state);
    state
        .active_assets()
        .into_iter()
        .take(limit)
        .map(|asset| {
            let cols = col_map.get(&asset.id).map_or(&[][..], Vec::as_slice);
            asset_to_row(&asset, cols, 0.0)
        })
        .collect()
}

fn build_facets_from_state(state: &CatalogState) -> CatalogFacets {
    let assets = state.active_assets();
    let active_ids: HashSet<AssetId> = assets.iter().map(|a| a.id).collect();
    let cols = state.active_collections();

    let mut loc_counts: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    let mut tag_counts: BTreeMap<String, usize> = BTreeMap::new();
    for asset in &assets {
        let mut per_asset_loc: BTreeMap<String, bool> = BTreeMap::new();
        for loc in &asset.locations {
            let ep = scrub_uri_query_secrets(loc.endpoint_uri.as_str());
            let entry = per_asset_loc.entry(ep).or_insert(false);
            if loc.present {
                *entry = true;
            }
        }
        for (ep, any_present) in per_asset_loc {
            let entry = loc_counts.entry(ep).or_insert((0, 0));
            entry.0 += 1;
            if any_present {
                entry.1 += 1;
            }
        }
        for tag in &asset.metadata.tags {
            *tag_counts.entry(tag.as_str().to_owned()).or_insert(0) += 1;
        }
    }

    let mut locations: Vec<CatalogFacetEntry> = loc_counts
        .into_iter()
        .map(|(name, (count, online_count))| CatalogFacetEntry {
            name,
            count,
            online_count,
        })
        .collect();
    locations.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.name.cmp(&b.name)));

    let mut tags: Vec<CatalogFacetEntry> = tag_counts
        .into_iter()
        .map(|(name, count)| CatalogFacetEntry {
            name,
            count,
            online_count: count,
        })
        .collect();
    tags.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.name.cmp(&b.name)));

    let mut collections: Vec<CatalogFacetEntry> = cols
        .iter()
        .map(|col| {
            let count = match &col.kind {
                CollectionKind::Static { items } => items
                    .iter()
                    .filter(|i| active_ids.contains(&i.asset_id))
                    .map(|i| i.asset_id)
                    .collect::<HashSet<_>>()
                    .len(),
                CollectionKind::Smart { query } => {
                    assets.iter().filter(|a| query.matches(a)).count()
                }
                CollectionKind::Container => 0,
            };
            CatalogFacetEntry {
                name: col.name.clone(),
                count,
                online_count: count,
            }
        })
        .collect();
    collections.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.name.cmp(&b.name)));

    CatalogFacets {
        total_assets: assets.len(),
        total_collections: cols.len(),
        locations,
        tags,
        collections,
    }
}

fn is_postgres_uri(uri: &str) -> bool {
    let low = uri.trim().to_ascii_lowercase();
    low.starts_with("postgres://") || low.starts_with("postgresql://")
}

fn open_remote_hub(
    uri: &str,
    catalog_id: &str,
    pg_password_env: Option<&str>,
    cloud: &CloudConfig,
    nas: &NasConfig,
    readonly: bool,
) -> Result<(Box<dyn CatalogStore>, String), String> {
    let clean_pg_env = pg_password_env.map(str::trim).filter(|s| !s.is_empty());
    if let Some(env_name) = clean_pg_env {
        validate_env_name(env_name).map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
    }
    let redacted = scrub_uri_query_secrets(uri);
    if is_postgres_uri(uri) {
        let pg_cfg = PostgresHubConfig::parse(uri, catalog_id, clean_pg_env)
            .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
        let store = if readonly {
            PostgresCatalogStore::connect_readonly(pg_cfg)
        } else {
            PostgresCatalogStore::connect(pg_cfg)
        }
        .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
        Ok((Box::new(store), redacted))
    } else {
        let ep = EndpointUri::parse(uri).map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
        let store =
            TransportCatalogStore::open_with(&ep, catalog_id, &HttpConfig::default(), cloud, nas)
                .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
        Ok((Box::new(store), redacted))
    }
}

const MAX_DIAGNOSTICS_PER_CONVERSION: usize = 200;

fn collect_diagnostics(
    report: &ConversionReport,
    out: &mut Vec<CatalogDiagnosticRow>,
    lossless_kept: &mut usize,
) {
    let dir = match report.direction {
        ConversionDirection::Import => "import",
        ConversionDirection::Export => "export",
    };
    for non_lossless in [true, false] {
        for d in &report.diagnostics {
            if out.len() >= MAX_DIAGNOSTICS_PER_CONVERSION {
                return;
            }
            let is_lossless = d.tier == FidelityTier::Lossless;
            if non_lossless == is_lossless {
                continue;
            }
            if is_lossless {
                if *lossless_kept >= 100 {
                    continue;
                }
                *lossless_kept += 1;
            }
            out.push(CatalogDiagnosticRow {
                direction: dir.to_owned(),
                tier: to_ui_fidelity(d.tier),
                field: d.field.clone(),
                asset_id: d.asset_id.map(|id| id.short_hex_8()),
                path: d.path.as_deref().map(scrub_uri_query_secrets),
                message: scrub_uri_query_secrets(&d.message),
            });
        }
    }
}

fn summarize_star_conversion(
    rep: mudroom_catalog::StarConversionReport,
    dry_run: bool,
) -> CatalogConversionSummary {
    let mut diagnostics = Vec::new();
    let mut lossless_kept = 0usize;
    collect_diagnostics(&rep.import, &mut diagnostics, &mut lossless_kept);
    collect_diagnostics(&rep.export, &mut diagnostics, &mut lossless_kept);

    let lossless_count = rep.import.count_tier(FidelityTier::Lossless)
        + rep.export.count_tier(FidelityTier::Lossless);
    let approximate_count = rep.import.count_tier(FidelityTier::Approximate)
        + rep.export.count_tier(FidelityTier::Approximate);
    let passthrough_count = rep.import.count_tier(FidelityTier::Passthrough)
        + rep.export.count_tier(FidelityTier::Passthrough);

    let mut judgment_calls = Vec::new();
    let mut seen_jc = BTreeSet::new();
    for jc in rep
        .import
        .judgment_calls
        .iter()
        .chain(rep.export.judgment_calls.iter())
    {
        let key = format!("{}:{}", jc.topic, jc.decision);
        if seen_jc.insert(key) {
            judgment_calls.push(CatalogJudgmentCallRow {
                topic: jc.topic.clone(),
                policy_choice: jc.decision.clone(),
                fidelity: to_ui_fidelity(jc.tier),
                note: jc.rationale.clone(),
            });
        }
    }

    let mut conflicts = Vec::new();
    for c in rep
        .import
        .conflicts
        .iter()
        .chain(rep.export.conflicts.iter())
    {
        conflicts.push(format!(
            "{}: {}",
            scrub_uri_query_secrets(&c.target),
            scrub_uri_query_secrets(&c.message)
        ));
    }
    let mut warnings = Vec::new();
    for w in rep.import.warnings.iter().chain(rep.export.warnings.iter()) {
        warnings.push(scrub_uri_query_secrets(w));
    }

    CatalogConversionSummary {
        source_format: to_ui_format(rep.source_format).cli_name().to_owned(),
        target_format: to_ui_format(rep.target_format).cli_name().to_owned(),
        catalog_id: rep.catalog_id,
        dry_run,
        assets_processed: rep.import.assets_processed.max(rep.export.assets_processed),
        assets_created: rep.export.assets_created,
        assets_updated: rep.export.assets_updated,
        assets_skipped: rep.export.assets_skipped,
        collections_processed: rep
            .import
            .collections_processed
            .max(rep.export.collections_processed),
        sidecars_written: rep.export.sidecars_written,
        lossless_count,
        approximate_count,
        passthrough_count,
        diagnostics,
        judgment_calls,
        conflicts,
        warnings,
    }
}

impl CatalogEngineHandle {
    fn open_cached(
        &self,
        req: &CatalogOpenRequest,
    ) -> Result<
        (
            Arc<CachedCatalog>,
            String,
            Vec<CatalogAssetRow>,
            CatalogFacets,
        ),
        String,
    > {
        if let Some(env_name) = req
            .pg_password_env
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            validate_env_name(env_name).map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
        }
        let raw_path = req.catalog_path.trim();
        let hub_opt = req
            .hub_uri
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let (state, store, backend, checkout_status) = if !raw_path.is_empty() {
            let path = Path::new(raw_path);
            if path.is_dir() && path.join(mudroom_catalog::CATALOG_MANIFEST_NAME).is_file() {
                let checkout = CatalogCheckout::open(path, None)
                    .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
                if let Some(env_name) = checkout
                    .manifest()
                    .pg_password_env
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    validate_env_name(env_name)
                        .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
                }
                let store = if req.rebuild_cache {
                    checkout.rebuild_cache()
                } else {
                    checkout.open_or_rebuild_cache()
                }
                .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
                let (state, _) = checkout
                    .load_canonical_state()
                    .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
                let st = checkout
                    .status()
                    .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
                let ui_st = checkout_status_to_ui(
                    &st,
                    checkout
                        .manifest()
                        .pg_password_env
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty()),
                );
                (state, store, "sqlite_fts5".to_owned(), Some(ui_st))
            } else {
                let fmt = CatalogFormat::infer_from_path(path)
                    .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
                let actor = ActorId::parse("mudroom-ui").map_err(|e| e.to_string())?;
                let cat_id = req
                    .catalog_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .unwrap_or_else(|| default_catalog_id(path));
                let mut opts = ImportOptions::new(actor, cat_id);
                opts.ignore_locks = req.ignore_locks;
                let imported = import_with_format(fmt, path, &opts)
                    .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
                let store = SqliteCatalogStore::open_in_memory()
                    .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
                store
                    .rebuild_from_state(&imported.state)
                    .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
                (
                    imported.state,
                    store,
                    format!("{} (sqlite_fts5)", fmt.as_str()),
                    None,
                )
            }
        } else if let Some(hub_uri) = hub_opt {
            let hub_catalog_id = req
                .catalog_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("mudroom");
            let (remote, _) = open_remote_hub(
                hub_uri,
                hub_catalog_id,
                req.pg_password_env.as_deref(),
                &self.cloud,
                &self.nas,
                true,
            )?;
            let state = remote
                .load_state()
                .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
            let store = SqliteCatalogStore::open_in_memory()
                .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
            store
                .rebuild_from_state(&state)
                .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
            let backend_name = if is_postgres_uri(hub_uri) {
                "postgres (sqlite_fts5)"
            } else {
                "io (sqlite_fts5)"
            };
            (state, store, backend_name.to_owned(), None)
        } else {
            return Err("specify a catalog path or hub URI".to_owned());
        };

        let facets = build_facets_from_state(&state);
        let hits = hits_from_state(&state, 200);
        let key = cache_key_for(raw_path, hub_opt, req.catalog_id.as_deref());
        let entry = Arc::new(CachedCatalog {
            key,
            state,
            store,
            checkout_status,
        });
        {
            let mut guard = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            *guard = Some(Arc::clone(&entry));
        }

        Ok((entry, backend, hits, facets))
    }

    pub fn open(&self, req: &CatalogOpenRequest) -> Result<CatalogOpenResponse, String> {
        let (entry, backend, hits, facets) = self.open_cached(req)?;
        Ok(CatalogOpenResponse {
            catalog_id: entry.state.catalog_id.clone(),
            backend,
            hits,
            facets,
            checkout_status: entry.checkout_status.clone(),
        })
    }

    pub fn facets(&self, req: &CatalogOpenRequest) -> Result<CatalogFacets, String> {
        if let Some(env_name) = req
            .pg_password_env
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            validate_env_name(env_name).map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
        }
        let key = cache_key_for(
            &req.catalog_path,
            req.hub_uri.as_deref(),
            req.catalog_id.as_deref(),
        );
        if !req.rebuild_cache {
            let cached = {
                let guard = self.cache.lock().unwrap_or_else(|p| p.into_inner());
                guard.as_ref().filter(|c| c.key == key).cloned()
            };
            if let Some(entry) = cached {
                return Ok(build_facets_from_state(&entry.state));
            }
        }
        Ok(self.open(req)?.facets)
    }

    pub fn search(&self, req: &CatalogSearchRequest) -> Result<CatalogSearchResponse, String> {
        if let Some(env_name) = req
            .pg_password_env
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            validate_env_name(env_name).map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
        }
        let started = Instant::now();
        let raw_path = req.catalog_path.trim();
        let hub_opt = req
            .hub_uri
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let key = cache_key_for(raw_path, hub_opt, req.catalog_id.as_deref());

        let flag = req
            .flag
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(Flag::from_str)
            .transpose()
            .map_err(|e| e.to_string())?;
        let min_rating = req
            .min_rating
            .map(Rating::new)
            .transpose()
            .map_err(|e| e.to_string())?;
        let color_label = req
            .color_label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ColorLabel::parse)
            .transpose()
            .map_err(|e| e.to_string())?;
        let tag_filter = req
            .tag
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(TagPath::parse)
            .transpose()
            .map_err(|e| e.to_string())?;
        let parsed_dsl = parse_query(&req.query).map_err(|e| e.format_with_input(&req.query))?;
        let parsed_pred =
            SmartPredicate::from_parsed_query(&parsed_dsl).map_err(|e| e.to_string())?;
        let effective_limit = req.limit.clamp(1, 10_000);
        let col_filter = req
            .collection
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let loc_filter = req
            .location
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        let cached = {
            let guard = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            guard.as_ref().filter(|c| c.key == key).cloned()
        };
        let entry = match cached {
            Some(c) => c,
            None => {
                self.open_cached(&CatalogOpenRequest {
                    catalog_path: raw_path.to_owned(),
                    hub_uri: hub_opt.map(ToOwned::to_owned),
                    catalog_id: req.catalog_id.clone(),
                    pg_password_env: req.pg_password_env.clone(),
                    ignore_locks: req.ignore_locks,
                    rebuild_cache: false,
                })?
                .0
            }
        };

        let active = entry.state.active_assets();
        let active_cols = entry.state.active_collections();
        let mut smart_queries = Vec::new();
        let mut has_static_match = false;
        if let Some(col_name) = &col_filter {
            for c in &active_cols {
                if c.name.eq_ignore_ascii_case(col_name) {
                    match &c.kind {
                        CollectionKind::Smart { query } => smart_queries.push(query),
                        CollectionKind::Static { .. } => has_static_match = true,
                        CollectionKind::Container => {}
                    }
                }
            }
        }

        let mut clauses = Vec::new();
        if let Some(p) = parsed_pred {
            clauses.push(p);
        }
        if let Some(r) = min_rating {
            clauses.push(SmartPredicate::RatingGte(r));
        }
        if let Some(f) = flag {
            clauses.push(SmartPredicate::FlagIs(f));
        }
        if let Some(c) = color_label {
            clauses.push(SmartPredicate::ColorLabelIs(c));
        }
        if let Some(t) = tag_filter {
            clauses.push(SmartPredicate::TagSubtree(t));
        }
        if let Some(col_name) = &col_filter {
            if smart_queries.is_empty() {
                clauses.push(SmartPredicate::CollectionMatch(col_name.clone()));
            } else {
                let mut col_preds: Vec<SmartPredicate> =
                    smart_queries.into_iter().cloned().collect();
                if has_static_match {
                    col_preds.push(SmartPredicate::CollectionMatch(col_name.clone()));
                }
                if col_preds.len() == 1 {
                    if let Some(single) = col_preds.into_iter().next() {
                        clauses.push(single);
                    }
                } else {
                    clauses.push(SmartPredicate::Or(col_preds));
                }
            }
        }

        let predicate = match clauses.len() {
            0 => None,
            1 => clauses.into_iter().next(),
            _ => Some(SmartPredicate::And(clauses)),
        };
        // `CatalogPredicateQuery` caps at `MAX_SEARCH_LIMIT` (10_000) without a separate `COUNT(*)`
        // helper in `mudroom-catalog`; UI surfaces `10000+` when `total == 10_000` and the catalog
        // holds more active assets.
        let pred_query = CatalogPredicateQuery {
            predicate,
            sort: SearchSort::Relevance,
            desc: false,
            offset: 0,
            limit: 10_000,
        };

        let raw_hits = entry
            .store
            .search_with_predicate(&pred_query)
            .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
        let asset_map: HashMap<AssetId, &Asset> = active.iter().map(|a| (a.id, a)).collect();
        let col_map = collections_for_asset_map(&entry.state);

        let (total, rows) = if let Some(loc_needle) = &loc_filter {
            let clean_needle = scrub_uri_query_secrets(loc_needle);
            let mut filtered: Vec<CatalogAssetRow> = raw_hits
                .iter()
                .map(|h| hit_to_row(h, Some(&asset_map), Some(&col_map)))
                .filter(|row| {
                    row.locations
                        .iter()
                        .any(|l| l.endpoint == clean_needle || l.endpoint == *loc_needle)
                })
                .collect();
            let total = filtered.len();
            filtered.truncate(effective_limit);
            (total, filtered)
        } else {
            let total = raw_hits.len();
            let rows: Vec<CatalogAssetRow> = raw_hits
                .iter()
                .take(effective_limit)
                .map(|h| hit_to_row(h, Some(&asset_map), Some(&col_map)))
                .collect();
            (total, rows)
        };

        let backend_name = if entry.checkout_status.is_some() {
            "sqlite_fts5".to_owned()
        } else {
            "cached_sqlite_fts5".to_owned()
        };
        let facets = Some(build_facets_from_state(&entry.state));
        let catalog_id = entry.state.catalog_id.clone();

        let elapsed_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
        Ok(CatalogSearchResponse {
            catalog_id,
            backend: backend_name,
            query: req.query.clone(),
            total,
            elapsed_us,
            hits: rows,
            facets,
        })
    }

    pub fn convert(&self, req: &CatalogConvertRequest) -> Result<CatalogConversionSummary, String> {
        let src = Path::new(req.src_path.trim());
        let dst = Path::new(req.dst_path.trim());
        if req.src_path.trim().is_empty() {
            return Err("source catalog path is required".to_owned());
        }
        if req.dst_path.trim().is_empty() && !req.dry_run {
            return Err("destination catalog path is required".to_owned());
        }
        let src_fmt = match req.from_fmt {
            Some(f) => to_catalog_format(f),
            None => CatalogFormat::infer_from_path(src)
                .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?,
        };
        let dst_fmt = match req.to_fmt {
            Some(f) => to_catalog_format(f),
            None => infer_target_format(dst)?,
        };
        let actor = ActorId::parse("mudroom-ui").map_err(|e| e.to_string())?;
        let mut import_opts = ImportOptions::new(actor, default_catalog_id(src));
        import_opts.ignore_locks = req.ignore_locks;
        import_opts.include_lossless_diagnostics = true;

        let export_opts = ExportOptions {
            dry_run: req.dry_run,
            allow_db_copy_write: req.allow_db_copy_write,
            include_lossless_diagnostics: true,
            ..ExportOptions::default()
        };

        let (_, report) =
            run_convert_catalog(src_fmt, src, dst_fmt, dst, &import_opts, &export_opts)
                .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;

        Ok(summarize_star_conversion(report, req.dry_run))
    }

    pub fn sync(&self, req: &CatalogSyncRequest) -> Result<CatalogSyncResponse, String> {
        if let Some(env_name) = req
            .pg_password_env
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            validate_env_name(env_name).map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
        }
        let raw_path = req.catalog_path.trim();
        if raw_path.is_empty() {
            return Err("checkout directory path is required to sync".to_owned());
        }
        let mut checkout = CatalogCheckout::open(raw_path, None)
            .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
        let manifest_pg_env = checkout
            .manifest()
            .pg_password_env
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if let Some(env_name) = manifest_pg_env.as_deref() {
            validate_env_name(env_name).map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
        }

        let hub_uri = req
            .hub_uri
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(checkout.manifest().hub_uri.as_deref())
            .ok_or_else(|| "no hub URI configured in checkout manifest; pass hub_uri".to_owned())?
            .to_owned();
        let pg_env = req
            .pg_password_env
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| manifest_pg_env.clone());

        if is_postgres_uri(&hub_uri) && hub_uri.contains("[REDACTED]") && pg_env.is_none() {
            return Err(format!(
                "manifest hub URI '{}' has redacted credentials; specify pg_password_env or full hub_uri",
                scrub_uri_query_secrets(&hub_uri)
            ));
        }

        let cache = checkout
            .rebuild_cache()
            .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
        let (remote, redacted_hub) = open_remote_hub(
            &hub_uri,
            &checkout.manifest().catalog_id,
            pg_env.as_deref(),
            &self.cloud,
            &self.nas,
            false,
        )?;
        let detail = sync_with_events(&cache, remote.as_ref())
            .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
        checkout
            .record_synced(
                &detail.pushed_events,
                &detail.pulled_events,
                &detail.remote_watermarks,
            )
            .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;

        let status_after = checkout
            .status()
            .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
        let (state, _) = checkout
            .load_canonical_state()
            .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
        let ui_status = checkout_status_to_ui(&status_after, manifest_pg_env.as_deref());
        let facets = build_facets_from_state(&state);
        let hits = hits_from_state(&state, 200);
        let rep = detail.report;

        let sync_summary = CatalogSyncSummary {
            hub_uri: redacted_hub,
            mode: to_ui_checkout_mode(status_after.mode),
            catalog_id: rep.catalog_id,
            pushed_events: rep.pushed_events,
            pulled_events: rep.pulled_events,
            pending_local_events: status_after.pending_local_events,
            local_assets: rep.local_assets,
            remote_assets: rep.remote_assets,
            local_collections: rep.local_collections,
            remote_collections: rep.remote_collections,
            converged: rep.converged,
        };

        let key = cache_key_for(raw_path, None, Some(&sync_summary.catalog_id));
        {
            let mut guard = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            *guard = Some(Arc::new(CachedCatalog {
                key,
                state,
                store: cache,
                checkout_status: Some(ui_status.clone()),
            }));
        }

        Ok(CatalogSyncResponse {
            sync: sync_summary,
            checkout_status: Some(ui_status),
            hits,
            facets,
        })
    }
}
