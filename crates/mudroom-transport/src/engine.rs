use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::Read;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};

use crossbeam_channel::{Receiver, bounded};
use libimg_core::ResourceBudget;
use libimg_io::{
    ByteSink, ByteSource, DEFAULT_HEADER_RING_BYTES, DEFAULT_TEE_CHUNK_BYTES, HeaderRing,
    MAX_TEE_IN_FLIGHT_CHUNKS, MultiSink, TeeErrorPolicy, TeeFanout, TeeOptions,
};
use mudroom_core::{
    AssetId, BatchTransferReport, CaptureMeta, ConcurrencyHint, DestTransferOutcome,
    EndpointScheme, EndpointUri, EntryMeta, FileTransferReport, PathTransform, RelPath,
    TransferError, TransferMode, TransferPhase, TransferPlan, TransferPriority, TransferProgress,
    TransferRecord, TransferStatus, TransformContext, TransformOutcome,
};
use rayon::{ThreadPool, ThreadPoolBuilder};
use serde::{Deserialize, Serialize};

use crate::endpoint::{
    CoalescedByteSource, CommitOutcome, DestEndpoint, ListingResult, RangedPrefetchReader,
    SourceEndpoint, StagedSink,
};
use crate::file::FileEndpoint;
use crate::journal::{BatchedJournal, hash_bytes, now_unix_ns};
use crate::{img_error_to_transfer, io_error, is_img_error_retryable, probe_header_bytes};

/// Minimum chunk size where `blake3::Hasher::update_rayon` beats single-threaded hashing.
const BLAKE3_RAYON_THRESHOLD: usize = 128 * 1024;

/// Optional callback invoked with [`TransferProgress`] snapshots.
pub type ProgressCallback = Arc<dyn Fn(TransferProgress) + Send + Sync>;

/// Configuration for the 4-pool [`TransportEngine`].
#[derive(Debug, Clone)]
pub struct EngineConfig {
    /// Bounded `HeaderRing` prefix size (`64–256 KiB` recommended, default `256 KiB`).
    pub header_ring_bytes: usize,
    /// Streaming chunk size for `MultiSink` fan-out.
    pub chunk_bytes: usize,
    /// Per-destination bounded `MultiSink` queue depth (`1..=16`).
    pub in_flight_chunks: usize,
    /// Dedicated `rayon` CPU pool thread count (`None` uses available parallelism).
    pub cpu_threads: Option<usize>,
    /// Shared read/dispatch worker threads serving foreground-first, then bulk.
    pub bulk_workers: usize,
    /// Dedicated worker threads reserved strictly for foreground (`transfer_one`/`open_random`).
    pub foreground_workers: usize,
    /// Bounded queue capacity for bulk batch submissions.
    pub bulk_queue_capacity: usize,
    /// Bounded queue capacity for foreground interactive submissions.
    pub foreground_queue_capacity: usize,
    /// Minimum known file size to enable intra-file parallel ranged chunk reads.
    pub ranged_read_threshold_bytes: u64,
    /// Chunk size for intra-file parallel ranged reads.
    pub ranged_chunk_bytes: usize,
    /// Maximum concurrent range workers per single file.
    pub max_ranged_concurrency: usize,
    /// Optional override for source endpoint concurrency hints.
    pub source_concurrency_override: Option<ConcurrencyHint>,
    /// `libimg` [`ResourceBudget`] enforced on `HeaderRing`, `MultiSink`, and probes.
    pub budget: ResourceBudget,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            header_ring_bytes: DEFAULT_HEADER_RING_BYTES,
            chunk_bytes: DEFAULT_TEE_CHUNK_BYTES,
            in_flight_chunks: 4,
            cpu_threads: None,
            bulk_workers: 8,
            foreground_workers: 2,
            bulk_queue_capacity: 64,
            foreground_queue_capacity: 64,
            ranged_read_threshold_bytes: 4 * 1024 * 1024,
            ranged_chunk_bytes: 1024 * 1024,
            max_ranged_concurrency: 4,
            source_concurrency_override: None,
            budget: ResourceBudget {
                // Allow streaming > 2 GiB files (e.g. 4K video, BigTIFF/PSB) up
                // to SQLite's signed 64-bit byte ceiling while keeping header
                // probe / metadata / allocation budgets at libimg defaults.
                max_bytes_read: i64::MAX as u64,
                ..ResourceBudget::default()
            },
        }
    }
}

impl EngineConfig {
    fn validate(&self) -> Result<(), TransferError> {
        if self.bulk_workers == 0 || self.foreground_workers == 0 {
            return Err(TransferError::InvalidConfig(
                "bulk_workers and foreground_workers must be > 0".to_owned(),
            ));
        }
        if self.bulk_queue_capacity == 0 || self.foreground_queue_capacity == 0 {
            return Err(TransferError::InvalidConfig(
                "queue capacities must be > 0".to_owned(),
            ));
        }
        if self.cpu_threads == Some(0) {
            return Err(TransferError::InvalidConfig(
                "cpu_threads must be > 0 when set".to_owned(),
            ));
        }
        if self.in_flight_chunks == 0 || self.in_flight_chunks > MAX_TEE_IN_FLIGHT_CHUNKS {
            return Err(TransferError::InvalidConfig(format!(
                "in_flight_chunks must be in 1..={MAX_TEE_IN_FLIGHT_CHUNKS}"
            )));
        }
        let tee = TeeOptions {
            chunk_bytes: self.chunk_bytes,
            fanout: TeeFanout::Parallel,
            in_flight_chunks: self.in_flight_chunks,
            error_policy: TeeErrorPolicy::BestEffort,
        };
        tee.validate(&self.budget)
            .map_err(|e| TransferError::InvalidConfig(e.to_string()))?;
        Ok(())
    }
}

/// Request to transfer a single source entry to `1..=N` destinations.
#[derive(Clone)]
pub struct TransferRequest {
    pub source: Arc<dyn SourceEndpoint>,
    pub destinations: Vec<Arc<dyn DestEndpoint>>,
    pub entry: EntryMeta,
    pub transform: Arc<PathTransform>,
    pub mode: TransferMode,
    pub sequence: u64,
    /// Skip destinations already recorded as `Committed`/`Skipped` for the same
    /// source fingerprint in the attached SQLite journal.
    pub resume: bool,
    pub progress: Option<ProgressCallback>,
}

/// Request to transfer a batch of entries (or the full source listing when `entries` is `None`).
#[derive(Clone)]
pub struct BatchTransferRequest {
    pub source: Arc<dyn SourceEndpoint>,
    pub destinations: Vec<Arc<dyn DestEndpoint>>,
    pub entries: Option<Vec<EntryMeta>>,
    pub transform: Arc<PathTransform>,
    pub mode: TransferMode,
    pub resume: bool,
    pub progress: Option<ProgressCallback>,
}

/// Summary returned by [`TransportEngine::preview_remote`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemotePreviewReport {
    pub source: EndpointUri,
    pub key: RelPath,
    pub size_bytes: Option<u64>,
    pub seekable: bool,
    pub probe_bytes_read: u64,
    pub range_requests: u64,
    pub coalesced_spans: u64,
    pub header_blake3_8: String,
    pub capture: CaptureMeta,
}

struct SemState {
    active_bulk: usize,
    active_fg: usize,
    waiting_fg: usize,
}

/// Per-endpoint adaptive concurrency gate prioritizing foreground callers over
/// bulk callers and keeping one reserved foreground slot so interactive requests
/// never deadlock behind saturated bulk transfers.
struct PrioritySemaphore {
    bulk_limit: usize,
    fg_limit: usize,
    state: Mutex<SemState>,
    cv: Condvar,
}

impl PrioritySemaphore {
    fn new(limit: usize) -> Self {
        let bulk_limit = limit.max(1);
        // Reserve 1 extra slot strictly for foreground preemption when bulk is full.
        let fg_limit = bulk_limit.saturating_add(1);
        Self {
            bulk_limit,
            fg_limit,
            state: Mutex::new(SemState {
                active_bulk: 0,
                active_fg: 0,
                waiting_fg: 0,
            }),
            cv: Condvar::new(),
        }
    }

    fn acquire(self: &Arc<Self>, priority: TransferPriority) -> Permit {
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match priority {
            TransferPriority::Foreground => {
                st.waiting_fg += 1;
                while st.active_bulk + st.active_fg >= self.fg_limit {
                    st = self
                        .cv
                        .wait(st)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                }
                st.waiting_fg -= 1;
                st.active_fg += 1;
            }
            TransferPriority::Bulk => {
                while st.waiting_fg > 0 || st.active_bulk + st.active_fg >= self.bulk_limit {
                    st = self
                        .cv
                        .wait(st)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                }
                st.active_bulk += 1;
            }
        }
        Permit {
            sem: Arc::clone(self),
            priority,
        }
    }
}

struct Permit {
    sem: Arc<PrioritySemaphore>,
    priority: TransferPriority,
}

impl Drop for Permit {
    fn drop(&mut self) {
        let mut st = self
            .sem
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match self.priority {
            TransferPriority::Foreground => st.active_fg = st.active_fg.saturating_sub(1),
            TransferPriority::Bulk => st.active_bulk = st.active_bulk.saturating_sub(1),
        }
        self.sem.cv.notify_all();
    }
}

type Job = Box<dyn FnOnce() + Send + 'static>;

struct QueueState {
    fg: VecDeque<Job>,
    bulk: VecDeque<Job>,
    closed: bool,
}

struct PriorityQueue {
    fg_cap: usize,
    bulk_cap: usize,
    state: Mutex<QueueState>,
    not_empty: Condvar,
    not_full: Condvar,
}

impl PriorityQueue {
    fn new(fg_cap: usize, bulk_cap: usize) -> Self {
        Self {
            fg_cap,
            bulk_cap,
            state: Mutex::new(QueueState {
                fg: VecDeque::new(),
                bulk: VecDeque::new(),
                closed: false,
            }),
            not_empty: Condvar::new(),
            not_full: Condvar::new(),
        }
    }

    fn push(&self, priority: TransferPriority, job: Job) -> Result<(), TransferError> {
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if st.closed {
                return Err(TransferError::Cancelled(
                    "transport engine is shutting down".to_owned(),
                ));
            }
            let full = match priority {
                TransferPriority::Foreground => st.fg.len() >= self.fg_cap,
                TransferPriority::Bulk => st.bulk.len() >= self.bulk_cap,
            };
            if !full {
                break;
            }
            st = self
                .not_full
                .wait(st)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        match priority {
            TransferPriority::Foreground => st.fg.push_back(job),
            TransferPriority::Bulk => st.bulk.push_back(job),
        }
        self.not_empty.notify_all();
        Ok(())
    }

    fn pop(&self, foreground_only: bool) -> Option<Job> {
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        loop {
            if let Some(job) = st.fg.pop_front() {
                self.not_full.notify_all();
                return Some(job);
            }
            if !foreground_only && let Some(job) = st.bulk.pop_front() {
                self.not_full.notify_all();
                return Some(job);
            }
            if st.closed {
                return None;
            }
            st = self
                .not_empty
                .wait(st)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }

    fn close(&self) {
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        st.closed = true;
        self.not_empty.notify_all();
        self.not_full.notify_all();
    }
}

struct EngineInner {
    config: EngineConfig,
    cpu_pool: ThreadPool,
    source_gates: Mutex<HashMap<EndpointUri, Arc<PrioritySemaphore>>>,
    dest_gates: Mutex<HashMap<EndpointUri, Arc<PrioritySemaphore>>>,
    journal: Option<Arc<BatchedJournal>>,
}

impl EngineInner {
    fn source_gate(&self, source: &dyn SourceEndpoint) -> Arc<PrioritySemaphore> {
        let hint = self
            .config
            .source_concurrency_override
            .unwrap_or_else(|| source.concurrency_hint());
        let mut map = self
            .source_gates
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(
            map.entry(source.uri().clone())
                .or_insert_with(|| Arc::new(PrioritySemaphore::new(hint.effective_limit()))),
        )
    }

    fn dest_gate(&self, dest: &dyn DestEndpoint) -> Arc<PrioritySemaphore> {
        let limit = dest.concurrency_hint().effective_limit();
        let mut map = self
            .dest_gates
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(
            map.entry(dest.uri().clone())
                .or_insert_with(|| Arc::new(PrioritySemaphore::new(limit))),
        )
    }
}

/// 4-pool bounded-backpressure transport engine:
/// 1. Priority-aware adaptive per-source read pool (foreground + bulk lanes,
///    plus intra-file [`RangedPrefetchReader`] on seekable parallel sources).
/// 2. Dedicated `rayon` CPU pool (header/EXIF probe, `PathTransform`, parallel `blake3`).
/// 3. Independent per-destination [`MultiSink`] write queues (`TeeFanout::Parallel`,
///    `TeeErrorPolicy::BestEffort`) with URI-ordered permit acquisition.
/// 4. Optional single-writer [`BatchedJournal`] SQLite `WAL` actor.
pub struct TransportEngine {
    inner: Arc<EngineInner>,
    queue: Arc<PriorityQueue>,
    workers: Mutex<Vec<JoinHandle<()>>>,
}

impl TransportEngine {
    /// Construct a new [`TransportEngine`] with an optional durable [`BatchedJournal`].
    pub fn new(
        config: EngineConfig,
        journal: Option<Arc<BatchedJournal>>,
    ) -> Result<Self, TransferError> {
        config.validate()?;
        let cpu_threads = config.cpu_threads.unwrap_or_else(|| {
            thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(4)
        });
        let cpu_pool = ThreadPoolBuilder::new()
            .num_threads(cpu_threads)
            .thread_name(|i| format!("mudroom-cpu-{i}"))
            .build()
            .map_err(|e| TransferError::InvalidConfig(format!("build rayon CPU pool: {e}")))?;

        let queue = Arc::new(PriorityQueue::new(
            config.foreground_queue_capacity,
            config.bulk_queue_capacity,
        ));

        let mut workers = Vec::with_capacity(config.foreground_workers + config.bulk_workers);
        for i in 0..config.foreground_workers {
            let q = Arc::clone(&queue);
            let h = thread::Builder::new()
                .name(format!("mudroom-fg-{i}"))
                .spawn(move || {
                    while let Some(job) = q.pop(true) {
                        job();
                    }
                })
                .map_err(|e| io_error("spawn foreground worker", e))?;
            workers.push(h);
        }
        for i in 0..config.bulk_workers {
            let q = Arc::clone(&queue);
            let h = thread::Builder::new()
                .name(format!("mudroom-io-{i}"))
                .spawn(move || {
                    while let Some(job) = q.pop(false) {
                        job();
                    }
                })
                .map_err(|e| io_error("spawn bulk worker", e))?;
            workers.push(h);
        }

        let inner = Arc::new(EngineInner {
            config,
            cpu_pool,
            source_gates: Mutex::new(HashMap::new()),
            dest_gates: Mutex::new(HashMap::new()),
            journal,
        });

        Ok(Self {
            inner,
            queue,
            workers: Mutex::new(workers),
        })
    }

    /// Borrow the attached [`BatchedJournal`], if any.
    pub fn journal(&self) -> Option<&Arc<BatchedJournal>> {
        self.inner.journal.as_ref()
    }

    fn submit<T, F>(&self, priority: TransferPriority, f: F) -> Result<Receiver<T>, TransferError>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        let (tx, rx) = bounded(1);
        self.queue.push(
            priority,
            Box::new(move || {
                let _ = tx.send(f());
            }),
        )?;
        Ok(rx)
    }

    /// Open a random-access [`ByteSource`] on the **foreground priority lane**.
    pub fn open_random(
        &self,
        source: Arc<dyn SourceEndpoint>,
        key: RelPath,
    ) -> Result<Arc<dyn ByteSource>, TransferError> {
        let inner = Arc::clone(&self.inner);
        let rx = self.submit(TransferPriority::Foreground, move || {
            let _permit = inner
                .source_gate(source.as_ref())
                .acquire(TransferPriority::Foreground);
            source.open_random(&key)
        })?;
        rx.recv()
            .map_err(|_| TransferError::Cancelled("foreground worker dropped".to_owned()))?
    }

    /// Probe a remote (or local) object's header and EXIF metadata via
    /// [`ByteSource`] range reads on the **foreground priority lane** without
    /// downloading the full object.
    pub fn preview_remote(
        &self,
        source: Arc<dyn SourceEndpoint>,
        key: RelPath,
        probe_bytes: usize,
    ) -> Result<RemotePreviewReport, TransferError> {
        let inner = Arc::clone(&self.inner);
        let rx = self.submit(TransferPriority::Foreground, move || {
            let _permit = inner
                .source_gate(source.as_ref())
                .acquire(TransferPriority::Foreground);
            let raw = source.open_random(&key)?;
            let metered = CoalescedByteSource::new(raw, source.range_coalescer(), 0);
            let size_bytes = metered.len();
            let seekable = metered.is_seekable();

            let cap = probe_bytes.clamp(1, libimg_io::MAX_HEADER_RING_BYTES);
            let mut probe_budget = inner.config.budget.clone();
            probe_budget.max_bytes_read = probe_budget.max_bytes_read.min(cap as u64);

            let want = match size_bytes {
                Some(total) => usize::try_from(total.min(cap as u64)).unwrap_or(cap),
                None => cap,
            };
            let mut header = vec![0u8; want];
            let mut filled = 0usize;
            while filled < want {
                let n = metered
                    .read_at(filled as u64, &mut header[filled..])
                    .map_err(|e| img_error_to_transfer(format!("preview {key}"), e))?;
                if n == 0 {
                    break;
                }
                filled += n;
            }
            header.truncate(filled);
            let header_blake3_8 = hash_bytes(&header).short_hex_8();

            let capture = inner
                .cpu_pool
                .install(|| probe_header_bytes(&header, &probe_budget));

            let snap = metered.snapshot();
            Ok(RemotePreviewReport {
                source: source.uri().clone(),
                key,
                size_bytes,
                seekable,
                probe_bytes_read: snap.bytes_read,
                range_requests: snap.range_requests,
                coalesced_spans: snap.coalesced_spans,
                header_blake3_8,
                capture,
            })
        })?;
        rx.recv()
            .map_err(|_| TransferError::Cancelled("foreground worker dropped".to_owned()))?
    }

    /// Build a deterministic dry-run [`TransferPlan`] without copying any files.
    pub fn plan(
        &self,
        source: &dyn SourceEndpoint,
        destinations: &[Arc<dyn DestEndpoint>],
        transform: &PathTransform,
        mode: TransferMode,
        probe_headers: bool,
    ) -> Result<TransferPlan, TransferError> {
        let entries = match source.list(None)? {
            ListingResult::Entries { entries, .. } => entries,
            ListingResult::NotModified => Vec::new(),
        };

        let mut with_meta = Vec::with_capacity(entries.len());
        for entry in entries {
            let capture = if probe_headers {
                let key = RelPath::parse(&entry.key)?;
                let mut ring = HeaderRing::with_budget(
                    self.inner.config.header_ring_bytes,
                    &self.inner.config.budget,
                )
                .map_err(|e| img_error_to_transfer("alloc HeaderRing", e))?;
                if source.supports_random_read()
                    && let Ok(src) = source.open_random(&key)
                {
                    let _ = ring.fill_from_source(src.as_ref(), &self.inner.config.budget);
                } else {
                    let mut opened = source.open_stream(&key)?;
                    let _ = ring.fill_from_reader(&mut opened.reader, &self.inner.config.budget);
                }
                let budget = &self.inner.config.budget;
                Some(
                    self.inner
                        .cpu_pool
                        .install(|| probe_header_bytes(ring.as_slice(), budget)),
                )
            } else {
                None
            };
            with_meta.push((entry, capture));
        }

        let dest_uris: Vec<EndpointUri> = destinations.iter().map(|d| d.uri().clone()).collect();
        let mut plan = transform.plan_batch(
            source.uri().clone(),
            &dest_uris,
            mode,
            &with_meta,
            &BTreeMap::new(),
        )?;

        if let Some(ref journal) = self.inner.journal {
            journal.flush()?;
            let store = journal.store();
            for item in &mut plan.items {
                for pd in &mut item.destinations {
                    if let Some(rec) =
                        store.get_transfer(source.uri(), &item.source_entry.key, &pd.endpoint)?
                        && rec.is_completed_for(&item.source_entry)
                    {
                        pd.already_committed = true;
                    }
                }
            }
        }
        Ok(plan)
    }

    /// Execute a single-file transfer on the **foreground priority lane**.
    pub fn transfer_one(&self, req: TransferRequest) -> Result<FileTransferReport, TransferError> {
        let inner = Arc::clone(&self.inner);
        let rx = self.submit(TransferPriority::Foreground, move || {
            execute_file(&inner, req, TransferPriority::Foreground)
        })?;
        let report = rx
            .recv()
            .map_err(|_| TransferError::Cancelled("foreground worker dropped".to_owned()))?;
        if let Some(ref journal) = self.inner.journal {
            journal.flush()?;
        }
        report
    }

    /// Execute a bulk batch transfer on the **bulk lane** with bounded
    /// backpressure, preserving foreground responsiveness for concurrent
    /// [`Self::transfer_one`] and [`Self::open_random`] calls.
    pub fn transfer_batch(
        &self,
        req: BatchTransferRequest,
    ) -> Result<BatchTransferReport, TransferError> {
        if req.destinations.is_empty() {
            return Err(TransferError::InvalidConfig(
                "transfer_batch requires at least one destination".to_owned(),
            ));
        }
        validate_unique_destinations(&req.destinations)?;
        let mut entries = match req.entries {
            Some(v) => v,
            None => match req.source.list(None)? {
                ListingResult::Entries { entries, .. } => entries,
                ListingResult::NotModified => Vec::new(),
            },
        };
        entries.sort_by(|a, b| a.key.cmp(&b.key));

        if let Some(ref journal) = self.inner.journal {
            journal.flush()?;
        }

        let seq_start = req.transform.config().seq_start;
        let mut receivers = Vec::with_capacity(entries.len());
        let mut seq = seq_start;
        for entry in entries {
            let is_ignored = RelPath::parse(&entry.key)
                .ok()
                .is_some_and(|k| req.transform.is_ignored(&k));
            let item_seq = seq;
            if !is_ignored {
                seq = seq.saturating_add(1);
            }
            let key = entry.key.clone();
            let file_req = TransferRequest {
                source: Arc::clone(&req.source),
                destinations: req.destinations.clone(),
                entry,
                transform: Arc::clone(&req.transform),
                mode: req.mode,
                sequence: item_seq,
                resume: req.resume,
                progress: req.progress.clone(),
            };
            let inner = Arc::clone(&self.inner);
            let rx = self.submit(TransferPriority::Bulk, move || {
                execute_file(&inner, file_req, TransferPriority::Bulk)
            })?;
            receivers.push((key, rx));
        }

        let mut reports = Vec::with_capacity(receivers.len());
        for (key, rx) in receivers {
            let res = rx
                .recv()
                .map_err(|_| TransferError::Cancelled("bulk worker dropped".to_owned()))?;
            match res {
                Ok(report) => reports.push(report),
                Err(err) => reports.push(FileTransferReport {
                    source_key: key,
                    bytes_read: 0,
                    blake3: None,
                    source_removed: false,
                    ignored: false,
                    destinations: Vec::new(),
                    error: Some(err.to_string()),
                }),
            }
        }

        if let Some(ref journal) = self.inner.journal {
            journal.flush()?;
        }
        Ok(BatchTransferReport::from_files(reports))
    }
}

impl Drop for TransportEngine {
    fn drop(&mut self) {
        self.queue.close();
        if let Ok(mut guard) = self.workers.lock() {
            for h in guard.drain(..) {
                let _ = h.join();
            }
        }
    }
}

fn validate_unique_destinations(
    destinations: &[Arc<dyn DestEndpoint>],
) -> Result<(), TransferError> {
    let mut seen = std::collections::HashSet::with_capacity(destinations.len());
    for dest in destinations {
        if !seen.insert(dest.uri()) {
            return Err(TransferError::InvalidConfig(format!(
                "duplicate destination endpoint URI: {}",
                dest.uri()
            )));
        }
    }
    Ok(())
}

fn emit_progress(cb: &Option<ProgressCallback>, snap: TransferProgress) {
    if let Some(f) = cb {
        f(snap);
    }
}

fn execute_file(
    inner: &EngineInner,
    req: TransferRequest,
    priority: TransferPriority,
) -> Result<FileTransferReport, TransferError> {
    if req.destinations.is_empty() {
        return Err(TransferError::InvalidConfig(
            "transfer requires at least one destination".to_owned(),
        ));
    }
    validate_unique_destinations(&req.destinations)?;

    // 1. Fail-closed traversal jail on the source key before touching any endpoint.
    let src_key = RelPath::parse(&req.entry.key)?;
    if req.transform.is_ignored(&src_key) {
        return Ok(FileTransferReport {
            source_key: req.entry.key,
            bytes_read: 0,
            blake3: None,
            source_removed: false,
            ignored: true,
            destinations: Vec::new(),
            error: None,
        });
    }

    let source_uri = req.source.uri().clone();
    let total_dests = req.destinations.len();
    let mut outcomes: Vec<Option<DestTransferOutcome>> = vec![None; total_dests];
    let mut prior_attempts: Vec<u32> = vec![0; total_dests];
    let mut active_indices: Vec<usize> = Vec::with_capacity(total_dests);

    // 2. Consult durable SQLite journal so resume retries ONLY incomplete destinations.
    for (idx, dest) in req.destinations.iter().enumerate() {
        if let Some(ref journal) = inner.journal
            && let Some(rec) =
                journal
                    .store()
                    .get_transfer(&source_uri, &req.entry.key, dest.uri())?
        {
            prior_attempts[idx] = rec.attempts;
            if req.resume && rec.is_completed_for(&req.entry) {
                let rec_dest_key = RelPath::parse(&rec.dest_key).ok();
                // For Move mode, verify the previously recorded destination
                // still exists before skipping so a deleted copy is
                // re-transferred instead of causing source removal data loss.
                let still_present = if req.mode == TransferMode::Move {
                    match rec_dest_key.as_ref() {
                        Some(dk) => dest.stat(dk)?.is_some(),
                        None => false,
                    }
                } else {
                    true
                };
                if still_present {
                    outcomes[idx] = Some(DestTransferOutcome {
                        dest_uri: dest.uri().clone(),
                        dest_key: rec_dest_key,
                        status: TransferStatus::Skipped,
                        bytes_written: 0,
                        retryable: false,
                        error: None,
                    });
                    continue;
                }
            }
        }
        active_indices.push(idx);
    }

    if active_indices.is_empty() {
        let final_outcomes: Vec<DestTransferOutcome> = outcomes.into_iter().flatten().collect();
        let mut source_removed = false;
        if req.mode == TransferMode::Move
            && !source_matches_any_dest(&source_uri, &src_key, &final_outcomes)
        {
            match req.source.remove(&src_key) {
                Ok(()) => source_removed = true,
                Err(TransferError::NotFound(_)) => {}
                Err(e) => return Err(e),
            }
        }
        return Ok(FileTransferReport {
            source_key: req.entry.key,
            bytes_read: 0,
            blake3: req.entry.blake3,
            source_removed,
            ignored: false,
            destinations: final_outcomes,
            error: None,
        });
    }

    // 3. Acquire adaptive per-source read permit (foreground preempts bulk).
    let src_permit = inner.source_gate(req.source.as_ref()).acquire(priority);
    emit_progress(
        &req.progress,
        TransferProgress {
            source_key: req.entry.key.clone(),
            phase: TransferPhase::Probing,
            priority,
            bytes_transferred: 0,
            total_bytes: req.entry.size_bytes,
            destinations_done: total_dests - active_indices.len(),
            destinations_total: total_dests,
            blake3: None,
        },
    );

    // 4. Open source (intra-file parallel ranged prefetch on large seekable parallel sources).
    let hint = inner
        .config
        .source_concurrency_override
        .unwrap_or_else(|| req.source.concurrency_hint());
    let (mut reader, effective_entry): (Box<dyn Read + Send>, EntryMeta) =
        open_source_reader(inner, req.source.as_ref(), &src_key, &req.entry, hint)?;

    // 5. Read bounded HeaderRing prefix once.
    let mut header = HeaderRing::with_budget(inner.config.header_ring_bytes, &inner.config.budget)
        .map_err(|e| img_error_to_transfer("alloc HeaderRing", e))?;
    header
        .fill_from_reader(&mut reader, &inner.config.budget)
        .map_err(|e| img_error_to_transfer(format!("read header {src_key}"), e))?;

    // 6. Probe EXIF + resolve PathTransform on the dedicated rayon CPU pool
    //    BEFORE opening any destination path (fail-closed on malicious EXIF).
    let (capture, initial_resolved) = inner.cpu_pool.install(|| {
        let cap = probe_header_bytes(header.as_slice(), &inner.config.budget);
        let ctx = TransformContext {
            capture: Some(&cap),
            sequence: req.sequence,
            blake3: effective_entry.blake3,
        };
        let resolved = req.transform.resolve(&effective_entry, &ctx)?;
        Ok::<_, TransferError>((cap, resolved))
    })?;

    let initial_resolved = match initial_resolved {
        TransformOutcome::Ignored => {
            return Ok(FileTransferReport {
                source_key: req.entry.key,
                bytes_read: header.len() as u64,
                blake3: None,
                source_removed: false,
                ignored: true,
                destinations: Vec::new(),
                error: None,
            });
        }
        TransformOutcome::Mapped(r) => r,
    };

    // 7. Acquire per-destination permits in canonical URI order (deadlock-free).
    let mut lock_order = active_indices.clone();
    lock_order.sort_by(|&a, &b| req.destinations[a].uri().cmp(req.destinations[b].uri()));
    let mut _dest_permits = Vec::with_capacity(lock_order.len());
    for &idx in &lock_order {
        _dest_permits.push(
            inner
                .dest_gate(req.destinations[idx].as_ref())
                .acquire(priority),
        );
    }

    // 8. Open staged sinks on each active destination (BestEffort isolation).
    //    Avoid creating a placeholder `00000000` directory when `{blake3_8}` is
    //    in a parent directory segment.
    let stage_hint = if initial_resolved.hash_pending
        && initial_resolved
            .path
            .parent_dir()
            .contains(mudroom_core::transform::PENDING_BLAKE3_8)
    {
        RelPath::parse(initial_resolved.path.file_name())?
    } else {
        initial_resolved.path.clone()
    };
    let mut staged_indices: Vec<usize> = Vec::with_capacity(active_indices.len());
    let mut staged_sinks: Vec<Box<dyn StagedSink>> = Vec::with_capacity(active_indices.len());
    for &idx in &active_indices {
        let dest = &req.destinations[idx];
        let attempt = prior_attempts[idx].saturating_add(1);
        match dest.open_staged(&stage_hint) {
            Ok(sink) => {
                record_checkpoint(
                    inner,
                    &source_uri,
                    &effective_entry,
                    dest.uri(),
                    initial_resolved.path.as_str(),
                    CheckpointState {
                        status: TransferStatus::InProgress,
                        bytes_written: 0,
                        blake3: None,
                        attempts: attempt,
                        retryable: true,
                        last_error: None,
                    },
                )?;
                staged_indices.push(idx);
                staged_sinks.push(sink);
            }
            Err(err) => {
                let retryable = err.is_retryable();
                let msg = err.to_string();
                record_checkpoint(
                    inner,
                    &source_uri,
                    &effective_entry,
                    dest.uri(),
                    initial_resolved.path.as_str(),
                    CheckpointState {
                        status: TransferStatus::Failed,
                        bytes_written: 0,
                        blake3: None,
                        attempts: attempt,
                        retryable,
                        last_error: Some(msg.clone()),
                    },
                )?;
                outcomes[idx] = Some(DestTransferOutcome {
                    dest_uri: dest.uri().clone(),
                    dest_key: Some(initial_resolved.path.clone()),
                    status: TransferStatus::Failed,
                    bytes_written: 0,
                    retryable,
                    error: Some(msg),
                });
            }
        }
    }

    if staged_sinks.is_empty() {
        return Ok(FileTransferReport {
            source_key: req.entry.key,
            bytes_read: header.len() as u64,
            blake3: None,
            source_removed: false,
            ignored: false,
            destinations: outcomes.into_iter().flatten().collect(),
            error: None,
        });
    }

    // 9. Single-read MultiSink fan-out (Parallel + BestEffort) with streaming blake3.
    let tee = MultiSink::new(TeeOptions {
        chunk_bytes: inner.config.chunk_bytes,
        fanout: TeeFanout::Parallel,
        in_flight_chunks: inner.config.in_flight_chunks,
        error_policy: TeeErrorPolicy::BestEffort,
    });
    let mut hasher = blake3::Hasher::new();
    let mut streamed = 0u64;
    let done_before = total_dests - active_indices.len();
    let pump_res = {
        let mut sink_refs: Vec<&mut dyn ByteSink> =
            staged_sinks.iter_mut().map(|s| s.as_byte_sink()).collect();
        let mut on_chunk = |chunk: &[u8]| {
            if chunk.len() >= BLAKE3_RAYON_THRESHOLD {
                inner.cpu_pool.install(|| {
                    hasher.update_rayon(chunk);
                });
            } else {
                hasher.update(chunk);
            }
            streamed = streamed.saturating_add(chunk.len() as u64);
            emit_progress(
                &req.progress,
                TransferProgress {
                    source_key: req.entry.key.clone(),
                    phase: TransferPhase::Streaming,
                    priority,
                    bytes_transferred: streamed,
                    total_bytes: effective_entry.size_bytes,
                    destinations_done: done_before,
                    destinations_total: total_dests,
                    blake3: None,
                },
            );
            Ok(())
        };
        tee.pump_reader(
            Some(&header),
            &mut reader,
            &mut sink_refs,
            &inner.config.budget,
            Some(&mut on_chunk),
        )
    };
    // Release the source stream and read permit before destination commits
    // (e.g. slow HTTP PUT/MOVE uploads) so other reads can proceed.
    drop(reader);
    drop(src_permit);

    let tee_report = match pump_res {
        Ok(r) => r,
        Err(img_err) => {
            let err = img_error_to_transfer(format!("stream {src_key}"), img_err);
            abort_staged_with_ctx(
                &AbortCtx {
                    inner,
                    req: &req,
                    source_uri: &source_uri,
                    entry: &effective_entry,
                    dest_key: &initial_resolved.path,
                    prior_attempts: &prior_attempts,
                    err: &err,
                },
                staged_indices,
                staged_sinks,
                &mut outcomes,
            )?;
            return Ok(FileTransferReport {
                source_key: req.entry.key,
                bytes_read: streamed,
                blake3: None,
                source_removed: false,
                ignored: false,
                destinations: outcomes.into_iter().flatten().collect(),
                error: Some(err.to_string()),
            });
        }
    };

    // 10. Verify exact byte count and optional expected blake3 digest before commit.
    let digest = AssetId::from_bytes(*hasher.finalize().as_bytes());
    let verify_err = if let Some(expected) = effective_entry.size_bytes
        && tee_report.total_bytes != expected
    {
        Some(TransferError::SizeMismatch {
            key: req.entry.key.clone(),
            expected,
            actual: tee_report.total_bytes,
        })
    } else if let Some(expected_hash) = effective_entry.blake3
        && expected_hash != digest
    {
        Some(TransferError::DigestMismatch {
            key: req.entry.key.clone(),
            expected: expected_hash,
            actual: digest,
        })
    } else {
        None
    };

    if let Some(err) = verify_err {
        abort_staged_with_ctx(
            &AbortCtx {
                inner,
                req: &req,
                source_uri: &source_uri,
                entry: &effective_entry,
                dest_key: &initial_resolved.path,
                prior_attempts: &prior_attempts,
                err: &err,
            },
            staged_indices,
            staged_sinks,
            &mut outcomes,
        )?;
        return Ok(FileTransferReport {
            source_key: req.entry.key,
            bytes_read: tee_report.total_bytes,
            blake3: Some(digest),
            source_removed: false,
            ignored: false,
            destinations: outcomes.into_iter().flatten().collect(),
            error: Some(err.to_string()),
        });
    }

    // 11. Resolve final destination path if `{blake3_8}` was pending.
    let final_key = if initial_resolved.hash_pending {
        let res = inner.cpu_pool.install(|| {
            let ctx = TransformContext {
                capture: Some(&capture),
                sequence: req.sequence,
                blake3: Some(digest),
            };
            req.transform.resolve(&effective_entry, &ctx)
        });
        match res {
            Ok(TransformOutcome::Mapped(r)) => r.path,
            Ok(TransformOutcome::Ignored) => initial_resolved.path.clone(),
            Err(err) => {
                abort_staged_with_ctx(
                    &AbortCtx {
                        inner,
                        req: &req,
                        source_uri: &source_uri,
                        entry: &effective_entry,
                        dest_key: &initial_resolved.path,
                        prior_attempts: &prior_attempts,
                        err: &err,
                    },
                    staged_indices,
                    staged_sinks,
                    &mut outcomes,
                )?;
                return Err(err);
            }
        }
    } else {
        initial_resolved.path.clone()
    };

    // 12. Commit or abort each destination independently in parallel so a slow
    //     or failing Dest B never blocks or corrupts Dest A's atomic commit.
    let mut sink_failures: HashMap<usize, libimg_core::ImgError> = HashMap::new();
    for f in tee_report.sink_errors {
        sink_failures.insert(f.index, f.error);
    }
    let collision = req.transform.collision_policy();
    let total_bytes = tee_report.total_bytes;

    let commit_results: Vec<(usize, DestTransferOutcome, u32)> = thread::scope(|scope| {
        let mut handles = Vec::with_capacity(staged_sinks.len());
        for (slot, (dest_idx, sink)) in staged_indices
            .into_iter()
            .zip(staged_sinks.into_iter())
            .enumerate()
        {
            let dest_uri = req.destinations[dest_idx].uri().clone();
            let dest_uri_for_panic = dest_uri.clone();
            let attempt = prior_attempts[dest_idx].saturating_add(1);
            let fail = sink_failures.remove(&slot);
            let fk = &final_key;
            let handle = scope.spawn(move || {
                let outcome = if let Some(img_err) = fail {
                    sink.abort();
                    DestTransferOutcome {
                        dest_uri,
                        dest_key: Some(fk.clone()),
                        status: TransferStatus::Failed,
                        bytes_written: 0,
                        retryable: is_img_error_retryable(&img_err),
                        error: Some(img_err.to_string()),
                    }
                } else {
                    match sink.commit(fk, total_bytes, digest, collision) {
                        Ok(CommitOutcome::Committed { key, bytes_written }) => {
                            DestTransferOutcome {
                                dest_uri,
                                dest_key: Some(key),
                                status: TransferStatus::Committed,
                                bytes_written,
                                retryable: false,
                                error: None,
                            }
                        }
                        Ok(CommitOutcome::SkippedSameHash { key }) => DestTransferOutcome {
                            dest_uri,
                            dest_key: Some(key),
                            status: TransferStatus::Skipped,
                            bytes_written: 0,
                            retryable: false,
                            error: None,
                        },
                        Err(err) => DestTransferOutcome {
                            dest_uri,
                            dest_key: Some(fk.clone()),
                            status: TransferStatus::Failed,
                            bytes_written: 0,
                            retryable: err.is_retryable(),
                            error: Some(err.to_string()),
                        },
                    }
                };
                (dest_idx, outcome, attempt)
            });
            handles.push((dest_idx, dest_uri_for_panic, attempt, handle));
        }
        handles
            .into_iter()
            .map(|(dest_idx, dest_uri, attempt, h)| {
                h.join().unwrap_or_else(|_| {
                    (
                        dest_idx,
                        DestTransferOutcome {
                            dest_uri,
                            dest_key: Some(final_key.clone()),
                            status: TransferStatus::Failed,
                            bytes_written: 0,
                            retryable: false,
                            error: Some("destination commit thread panicked".to_owned()),
                        },
                        attempt,
                    )
                })
            })
            .collect()
    });

    for (dest_idx, outcome, attempt) in commit_results {
        let dk = outcome
            .dest_key
            .as_ref()
            .map(RelPath::as_str)
            .unwrap_or_else(|| final_key.as_str());
        record_checkpoint(
            inner,
            &source_uri,
            &effective_entry,
            &outcome.dest_uri,
            dk,
            CheckpointState {
                status: outcome.status,
                bytes_written: outcome.bytes_written,
                blake3: Some(digest),
                attempts: attempt,
                retryable: outcome.retryable,
                last_error: outcome.error.clone(),
            },
        )?;
        outcomes[dest_idx] = Some(outcome);
    }

    let final_outcomes: Vec<DestTransferOutcome> = outcomes.into_iter().flatten().collect();
    let all_ok = final_outcomes.iter().all(|d| {
        matches!(
            d.status,
            TransferStatus::Committed | TransferStatus::Skipped
        )
    });

    // 13. For Move mode, remove the source ONLY after every destination succeeded,
    //     journal checkpoints are durably flushed, and the source does NOT resolve
    //     to the same object as any committed/skipped destination.
    let mut source_removed = false;
    let mut top_error = None;
    if req.mode == TransferMode::Move && all_ok {
        if let Some(ref journal) = inner.journal {
            journal.flush()?;
        }
        if !source_matches_any_dest(&source_uri, &src_key, &final_outcomes) {
            match req.source.remove(&src_key) {
                Ok(()) => source_removed = true,
                Err(e) => top_error = Some(e.to_string()),
            }
        }
    }

    emit_progress(
        &req.progress,
        TransferProgress {
            source_key: req.entry.key.clone(),
            phase: if all_ok && top_error.is_none() {
                TransferPhase::Completed
            } else {
                TransferPhase::Failed
            },
            priority,
            bytes_transferred: total_bytes,
            total_bytes: Some(total_bytes),
            destinations_done: final_outcomes
                .iter()
                .filter(|d| {
                    matches!(
                        d.status,
                        TransferStatus::Committed | TransferStatus::Skipped
                    )
                })
                .count(),
            destinations_total: total_dests,
            blake3: Some(digest),
        },
    );

    Ok(FileTransferReport {
        source_key: req.entry.key,
        bytes_read: total_bytes,
        blake3: Some(digest),
        source_removed,
        ignored: false,
        destinations: final_outcomes,
        error: top_error,
    })
}

fn open_source_reader(
    inner: &EngineInner,
    source: &dyn SourceEndpoint,
    key: &RelPath,
    entry: &EntryMeta,
    hint: ConcurrencyHint,
) -> Result<(Box<dyn Read + Send>, EntryMeta), TransferError> {
    if source.supports_random_read()
        && hint.is_parallel()
        && let Some(size) = entry.size_bytes
        && size >= inner.config.ranged_read_threshold_bytes
        && inner.config.max_ranged_concurrency > 1
    {
        match source.open_random(key) {
            Ok(rand_src) if rand_src.is_seekable() => {
                let actual_len = rand_src.len().unwrap_or(size);
                if actual_len != size {
                    return Err(TransferError::SizeMismatch {
                        key: key.to_string(),
                        expected: size,
                        actual: actual_len,
                    });
                }
                let conc = hint
                    .effective_limit()
                    .min(inner.config.max_ranged_concurrency);
                let reader = RangedPrefetchReader::new(
                    rand_src,
                    actual_len,
                    inner.config.ranged_chunk_bytes,
                    conc,
                )
                .map_err(|e| io_error(format!("spawn ranged reader for {key}"), e))?;
                return Ok((Box::new(reader), entry.clone()));
            }
            // If a server lacks Range support, fall back cleanly to sequential open_stream.
            Err(TransferError::RangeUnsupported(_)) | Ok(_) => {}
            Err(e) => return Err(e),
        }
    }

    let opened = source.open_stream(key)?;
    if let (Some(expected), Some(actual)) = (entry.etag.as_deref(), opened.meta.etag.as_deref())
        && expected != actual
    {
        return Err(TransferError::EtagChanged {
            key: key.to_string(),
            expected: expected.to_owned(),
            actual: actual.to_owned(),
        });
    }
    let merged = EntryMeta {
        key: entry.key.clone(),
        size_bytes: entry.size_bytes.or(opened.meta.size_bytes),
        mtime_ns: entry.mtime_ns.or(opened.meta.mtime_ns),
        etag: entry.etag.clone().or(opened.meta.etag),
        blake3: entry.blake3.or(opened.meta.blake3),
    };
    Ok((opened.reader, merged))
}

/// Returns `true` if `(source_uri, src_key)` resolves to the same object as any
/// committed or skipped destination (preventing `TransferMode::Move` from
/// deleting the only copy on in-place, single-file, overlapping-template,
/// symlinked-root, or same-URL moves). Fails closed if a completed outcome has
/// no parseable `dest_key`.
fn source_matches_any_dest(
    source_uri: &EndpointUri,
    src_key: &RelPath,
    outcomes: &[DestTransferOutcome],
) -> bool {
    let src_joined = source_uri.join_key(src_key).ok();
    let src_file_path = if source_uri.scheme() == EndpointScheme::File {
        FileEndpoint::from_uri(source_uri)
            .and_then(|ep| ep.resolve_jailed(src_key))
            .ok()
    } else {
        None
    };
    let src_canon = src_file_path
        .as_ref()
        .and_then(|p| std::fs::canonicalize(p).ok());

    for out in outcomes {
        if !matches!(
            out.status,
            TransferStatus::Committed | TransferStatus::Skipped
        ) {
            continue;
        }
        let Some(ref dest_key) = out.dest_key else {
            return true;
        };
        if let Ok(dst_joined) = out.dest_uri.join_key(dest_key)
            && (src_joined.as_deref() == Some(dst_joined.as_str())
                || source_uri.as_str() == dst_joined)
        {
            return true;
        }
        if let Some(ref src_path) = src_file_path
            && out.dest_uri.scheme() == EndpointScheme::File
            && let Ok(dst_path) =
                FileEndpoint::from_uri(&out.dest_uri).and_then(|ep| ep.resolve_jailed(dest_key))
        {
            if src_path == &dst_path {
                return true;
            }
            if let (Some(sc), Ok(dc)) = (src_canon.as_ref(), std::fs::canonicalize(&dst_path))
                && sc == &dc
            {
                return true;
            }
        }
    }
    false
}

struct CheckpointState {
    status: TransferStatus,
    bytes_written: u64,
    blake3: Option<AssetId>,
    attempts: u32,
    retryable: bool,
    last_error: Option<String>,
}

fn record_checkpoint(
    inner: &EngineInner,
    source_uri: &EndpointUri,
    entry: &EntryMeta,
    dest_uri: &EndpointUri,
    dest_key: &str,
    state: CheckpointState,
) -> Result<(), TransferError> {
    let Some(ref journal) = inner.journal else {
        return Ok(());
    };
    journal.record_transfer(TransferRecord {
        source_uri: source_uri.clone(),
        source_key: entry.key.clone(),
        dest_uri: dest_uri.clone(),
        dest_key: dest_key.to_owned(),
        source_size_bytes: entry.size_bytes,
        source_mtime_ns: entry.mtime_ns,
        source_etag: entry.etag.clone(),
        status: state.status,
        bytes_written: state.bytes_written,
        blake3: state.blake3,
        attempts: state.attempts,
        retryable: state.retryable,
        last_error: state.last_error,
        updated_at_ns: now_unix_ns(),
    })?;
    Ok(())
}

struct AbortCtx<'a> {
    inner: &'a EngineInner,
    req: &'a TransferRequest,
    source_uri: &'a EndpointUri,
    entry: &'a EntryMeta,
    dest_key: &'a RelPath,
    prior_attempts: &'a [u32],
    err: &'a TransferError,
}

fn abort_staged_with_ctx(
    ctx: &AbortCtx<'_>,
    staged_indices: Vec<usize>,
    staged_sinks: Vec<Box<dyn StagedSink>>,
    outcomes: &mut [Option<DestTransferOutcome>],
) -> Result<(), TransferError> {
    let retryable = ctx.err.is_retryable();
    let msg = ctx.err.to_string();
    for (idx, sink) in staged_indices.into_iter().zip(staged_sinks.into_iter()) {
        sink.abort();
        let dest_uri = ctx.req.destinations[idx].uri().clone();
        let attempt = ctx.prior_attempts[idx].saturating_add(1);
        record_checkpoint(
            ctx.inner,
            ctx.source_uri,
            ctx.entry,
            &dest_uri,
            ctx.dest_key.as_str(),
            CheckpointState {
                status: TransferStatus::Failed,
                bytes_written: 0,
                blake3: None,
                attempts: attempt,
                retryable,
                last_error: Some(msg.clone()),
            },
        )?;
        outcomes[idx] = Some(DestTransferOutcome {
            dest_uri,
            dest_key: Some(ctx.dest_key.clone()),
            status: TransferStatus::Failed,
            bytes_written: 0,
            retryable,
            error: Some(msg.clone()),
        });
    }
    Ok(())
}
