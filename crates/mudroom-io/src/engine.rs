use std::sync::atomic::{AtomicUsize, Ordering};
use std::{
    collections::{HashMap, HashSet},
    fs,
    fs::File,
    io::Read,
    path::Path,
    thread,
};
use std::{panic::AssertUnwindSafe, panic::catch_unwind, sync::Arc, sync::Mutex};

use libimg_core::{ImgError, ImgResult, ResourceBudget};
use libimg_io::{
    ByteRange, ByteSink, ByteSource, CancellationToken, CopyMethod, HeaderRing, HeaderTeeAction,
    HeaderTeeConfig, HeaderTeeOutcome, IoBudget, MAX_SLAB_COUNT, MAX_TRANSPORT_WORKERS, MultiSink,
    RateLimiter, RateLimiterStats, SlabHandle, SlabPool, SlabPoolStats, SlabPriority,
    StripedOptions, StripedReader, TeeErrorPolicy, TeeFanout, TeeOptions, TransportContext,
    copy_file_fast, stream_header_then_tee,
};
use mudroom_core::*;
use serde::{Deserialize, Serialize};

use crate::{
    CommitOutcome, DestEndpoint, FileEndpoint, ListingResult, SeenStore, SourceEndpoint,
    StagedSink, hash_bytes, img_err, io_err, is_img_retryable, lock, now_unix_ns,
    probe_header_bytes,
};

const JOURNAL_BATCH: usize = 64;
const MAX_DEFAULT_SLABS: usize = 64;
type RecBuf = Mutex<Vec<TransferRecord>>;
type SinkErrs = HashMap<usize, ImgError>;
type PumpOut = (u64, SinkErrs, TransferMethod);
type Sink = Box<dyn StagedSink>;

pub struct TransferRequest {
    pub source: Arc<dyn SourceEndpoint>,
    pub destinations: Vec<Arc<dyn DestEndpoint>>,
    pub entry: EntryMeta,
    pub transform: Arc<PathTransform>,
    pub mode: TransferMode,
    pub sequence: u64,
    pub resume: bool,
}
pub struct BatchTransferRequest {
    pub source: Arc<dyn SourceEndpoint>,
    pub destinations: Vec<Arc<dyn DestEndpoint>>,
    pub entries: Option<Vec<EntryMeta>>,
    pub transform: Arc<PathTransform>,
    pub mode: TransferMode,
    pub resume: bool,
}
#[derive(Clone)]
pub struct MultiSourceInput {
    pub source: Arc<dyn SourceEndpoint>,
    pub entries: Option<Vec<EntryMeta>>,
}
pub struct MultiSourceTransferRequest {
    pub sources: Vec<MultiSourceInput>,
    pub destinations: Vec<Arc<dyn DestEndpoint>>,
    pub transform: Arc<PathTransform>,
    pub mode: TransferMode,
    pub resume: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemotePreviewReport {
    pub uri: EndpointUri,
    pub key: RelPath,
    pub size_bytes: Option<u64>,
    pub seekable: bool,
    pub probe_bytes_read: usize,
    pub range_requests: u64,
    pub header_blake3_8: String,
    pub capture: CaptureMeta,
}

enum OpenSrc {
    Local(std::path::PathBuf),
    Striped(Arc<dyn ByteSource>, u64),
    Stream(Box<dyn Read + Send>),
}

/// Observer notified synchronously after a file transfer commits and passes `blake3` verification.
pub trait TransferCommitObserver: Send + Sync {
    fn on_transfer_committed(&self, commit: &CommittedTransfer);
}

pub struct TransportEngine {
    cfg: TransportConfig,
    budget: ResourceBudget,
    threads: usize,
    pool: SlabPool,
    limiter: RateLimiter,
    cancel: CancellationToken,
    store: Option<SeenStore>,
    commit_observer: Option<Arc<dyn TransferCommitObserver>>,
    /// Per-endpoint 1-byte `SlabPool(limit + 1, 1)` reserving one foreground permit slot.
    gates: Mutex<HashMap<(bool, EndpointUri), SlabPool>>,
}

impl TransportEngine {
    pub fn new(cfg: TransportConfig, store: Option<SeenStore>) -> Result<Self> {
        cfg.validate()?;
        let budget = ResourceBudget {
            max_bytes_read: i64::MAX as u64,
            max_range_requests: i64::MAX as u64,
            ..Default::default()
        };
        let avail = thread::available_parallelism().map_or(4, |n| n.get());
        let threads = cfg
            .threads
            .unwrap_or_else(|| avail.min(MAX_DEFAULT_THREADS));
        let cap = (cfg.max_ram_bytes / cfg.chunk_size as u64).min(MAX_SLAB_COUNT as u64) as usize;
        let want = (threads.min(16) * (cfg.in_flight_chunks + 1) + 4).min(MAX_DEFAULT_SLABS);
        let total = cap.min(want).max(2);
        let reserved = (total / 4).clamp(1, 4).min(total - 1);
        let pb = ResourceBudget {
            max_live_bytes: cfg.max_ram_bytes,
            max_total_bytes: cfg.max_ram_bytes,
            ..budget
        };
        let pool = SlabPool::with_budget(cfg.chunk_size, total, reserved, &pb);
        let pool = pool.map_err(|e| img_err("slab pool", e))?;
        let bps = cfg.max_mbps.map(|m| m * BYTES_PER_MB);
        let burst = |r: u64| (r / 100).max(1);
        let io_budget = IoBudget {
            max_bytes_per_sec: bps,
            burst_bytes: bps.map(burst),
            max_iops: cfg.max_iops,
            burst_iops: cfg.max_iops.map(burst),
            max_workers: Some(threads.min(MAX_TRANSPORT_WORKERS)),
            max_in_flight: Some(cfg.in_flight_chunks),
        };
        let limiter = RateLimiter::new(io_budget).map_err(|e| img_err("limiter", e))?;
        Ok(Self {
            cfg,
            budget,
            threads,
            pool,
            limiter,
            cancel: CancellationToken::new(),
            store,
            commit_observer: None,
            gates: Mutex::new(HashMap::new()),
        })
    }
    pub fn with_commit_observer(mut self, observer: Arc<dyn TransferCommitObserver>) -> Self {
        self.commit_observer = Some(observer);
        self
    }
    pub fn set_commit_observer(&mut self, observer: Option<Arc<dyn TransferCommitObserver>>) {
        self.commit_observer = observer;
    }
    fn notify_committed(
        &self,
        req: &TransferRequest,
        src_uri: &EndpointUri,
        src_key: &RelPath,
        entry: &EntryMeta,
        capture: Option<&CaptureMeta>,
        report: &FileTransferReport,
    ) {
        let Some(ref obs) = self.commit_observer else {
            return;
        };
        if !report.is_ok() {
            return;
        }
        let Some(asset_id) = report.blake3 else {
            return;
        };
        let destinations: Vec<CommittedTransferDest> = report
            .destinations
            .iter()
            .filter(|d| d.status.is_done())
            .filter_map(|d| {
                d.dest_key.as_ref().map(|dk| CommittedTransferDest {
                    dest_uri: d.dest_uri.clone(),
                    dest_key: dk.clone(),
                    bytes_written: d.bytes_written,
                    status: d.status,
                })
            })
            .collect();
        if destinations.is_empty() {
            return;
        }
        let byte_len = entry.size_bytes.unwrap_or(report.bytes_read);
        obs.on_transfer_committed(&CommittedTransfer {
            source_uri: src_uri.clone(),
            source_key: src_key.clone(),
            mode: req.mode,
            asset_id,
            byte_len,
            mtime_ns: entry.mtime_ns,
            source_removed: report.source_removed,
            capture: capture.cloned(),
            destinations,
            committed_at_ms: now_unix_ns() / 1_000_000,
        });
    }
    pub const fn threads(&self) -> usize {
        self.threads
    }
    pub fn slab_stats(&self) -> SlabPoolStats {
        self.pool.stats()
    }
    pub fn rate_stats(&self) -> RateLimiterStats {
        self.limiter.stats()
    }
    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel.clone()
    }
    fn check_cancel(&self, ctx: &str) -> Result<()> {
        self.cancel.check(ctx).map_err(|e| img_err(ctx, e))
    }
    fn ctx(&self, priority: SlabPriority) -> TransportContext<'_> {
        TransportContext {
            pool: Some(&self.pool),
            priority,
            limiter: Some(&self.limiter),
            meter: None,
            cancel: Some(&self.cancel),
        }
    }
    fn tee_opts(&self) -> TeeOptions {
        TeeOptions {
            chunk_bytes: self.cfg.chunk_size,
            fanout: TeeFanout::Parallel,
            in_flight_chunks: self.cfg.in_flight_chunks,
            error_policy: TeeErrorPolicy::BestEffort,
        }
    }
    fn permit(&self, d: bool, u: &EndpointUri, l: usize, p: SlabPriority) -> Result<SlabHandle> {
        let g = {
            let mut m = lock(&self.gates);
            let n = l.clamp(1, MAX_CONCURRENCY);
            let mk = || SlabPool::new(1, n + 1, 1).expect("valid gate bounds");
            m.entry((d, u.clone())).or_insert_with(mk).clone()
        };
        g.acquire_cancellable(p, &self.cancel)
            .map_err(|e| img_err("gate", e))
    }
    fn src_limit(&self, src: &dyn SourceEndpoint) -> usize {
        let sc = self.cfg.source_concurrency;
        sc.unwrap_or_else(|| src.concurrency())
            .clamp(1, MAX_CONCURRENCY)
    }
    fn probe_reader(&self, r: &mut dyn Read) -> Result<CaptureMeta> {
        let (sz, b) = (self.cfg.header_probe_bytes, &self.budget);
        let mut ring = HeaderRing::with_budget(sz, b).map_err(|e| img_err("ring", e))?;
        ring.fill_from_reader(r, b).map_err(|e| img_err("hdr", e))?;
        Ok(probe_header_bytes(ring.as_slice(), b))
    }
    pub fn open_random(
        &self,
        src: Arc<dyn SourceEndpoint>,
        key: RelPath,
    ) -> Result<Arc<dyn ByteSource>> {
        let lim = self.src_limit(&*src);
        let _p = self.permit(false, src.uri(), lim, SlabPriority::Priority)?;
        src.open_random(&key)
    }
    pub fn preview_remote(
        &self,
        src: Arc<dyn SourceEndpoint>,
        key: RelPath,
        probe: usize,
    ) -> Result<RemotePreviewReport> {
        let raw = self.open_random(Arc::clone(&src), key.clone())?;
        let size_bytes = raw.len();
        let want = size_bytes.map_or(probe, |l| probe.min(l.min(usize::MAX as u64) as usize));
        let (mut buf, mut read, mut reqs) = (vec![0u8; want], 0usize, 0u64);
        while read < want {
            self.check_cancel("preview")?;
            let n = raw.read_at(read as u64, &mut buf[read..]);
            let n = n.map_err(|e| img_err("preview", e))?;
            reqs += 1;
            if n == 0 {
                break;
            }
            read += n;
        }
        buf.truncate(read);
        Ok(RemotePreviewReport {
            uri: src.uri().clone(),
            key,
            size_bytes,
            seekable: true,
            probe_bytes_read: read,
            range_requests: reqs,
            header_blake3_8: hash_bytes(&buf).short_hex_8(),
            capture: probe_header_bytes(&buf, &self.budget),
        })
    }
    pub fn plan(
        &self,
        src: &dyn SourceEndpoint,
        dests: &[EndpointUri],
        tx: &PathTransform,
        mode: TransferMode,
        resume: bool,
        probe: bool,
    ) -> Result<TransferPlan> {
        let mut todo = Vec::new();
        for e in list_entries(src)? {
            let mut cap = None;
            if probe
                && let Ok(k) = RelPath::parse(&e.key)
                && !tx.is_ignored(&k)
                && tx.needs_header_probe_for(&k)
            {
                cap = Some(self.probe_reader(&mut src.open_stream(&k)?.reader)?);
            }
            todo.push((e, cap));
        }
        let mut plan = tx.plan_batch(src.uri().clone(), dests, mode, &todo)?;
        if resume
            && !dests.is_empty()
            && let Some(st) = &self.store
        {
            for it in std::mem::take(&mut plan.items) {
                let (e, mut done) = (&it.source_entry, true);
                for d in dests {
                    let r = st.get_transfer(src.uri(), &e.key, d)?;
                    done &= r.is_some_and(|r| r.is_completed_for(e));
                }
                if done {
                    let sz = e.size_bytes.unwrap_or(0);
                    plan.total_known_bytes = plan.total_known_bytes.saturating_sub(sz);
                    let (key, reason) = (it.source_entry.key, SkipReason::AlreadyCompleted);
                    plan.skipped.push(PlannedSkip { key, reason });
                } else {
                    plan.items.push(it);
                }
            }
        }
        plan.skipped.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(plan)
    }
    pub fn transfer_one(&self, req: TransferRequest) -> Result<FileTransferReport> {
        self.run_one(req, SlabPriority::Priority, None, None)
    }
    pub fn transfer_batch(&self, req: BatchTransferRequest) -> Result<BatchTransferReport> {
        self.check_cancel("batch")?;
        require_dests(&req.destinations)?;
        let mut entries = req.entries.map_or_else(|| list_entries(&*req.source), Ok)?;
        entries.sort_by(|a, b| a.key.cmp(&b.key));
        if entries.is_empty() {
            return Ok(BatchTransferReport::default());
        }
        let (mut seq, mut items) = (req.transform.config().seq_start, Vec::new());
        for e in entries {
            let inc = RelPath::parse(&e.key).is_ok_and(|k| !req.transform.is_ignored(&k));
            items.push((e, seq));
            seq = seq.saturating_add(u64::from(inc));
        }
        let (s0, r0) = (self.pool.stats(), self.limiter.stats());
        let slim = self.src_limit(&*req.source);
        let workers = self.threads.min(items.len()).min(slim);
        let stripe_cap = (slim / workers).max(1);
        let (next, buf) = (AtomicUsize::new(0), Mutex::new(Vec::new()));
        let results = Mutex::new(vec![None; items.len()]);
        let bbuf = (req.mode == TransferMode::Copy).then_some(&buf);
        let work = || {
            while !self.cancel.is_cancelled() {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some((entry, sequence)) = items.get(i).cloned() else {
                    break;
                };
                let source_key = entry.key.clone();
                let one = TransferRequest {
                    source: Arc::clone(&req.source),
                    destinations: req.destinations.clone(),
                    entry,
                    transform: Arc::clone(&req.transform),
                    mode: req.mode,
                    sequence,
                    resume: req.resume,
                };
                let r = self.run_one(one, SlabPriority::Bulk, bbuf, Some(stripe_cap));
                let rep = r.unwrap_or_else(|e| FileTransferReport {
                    source_key,
                    error: Some(e.to_string()),
                    ..Default::default()
                });
                lock(&results)[i] = Some(rep);
            }
        };
        if workers <= 1 {
            work();
        } else {
            thread::scope(|sc| (0..workers).for_each(|_| drop(sc.spawn(work))));
        }
        if let Some(st) = &self.store {
            st.upsert_transfers(&std::mem::take(&mut *lock(&buf)))?;
        }
        self.check_cancel("batch")?;
        let files = results.into_inner().unwrap_or_else(|p| p.into_inner());
        let mut rep = BatchTransferReport::from_files(files.into_iter().flatten().collect());
        let (s1, r1, st) = (self.pool.stats(), self.limiter.stats(), &mut rep.stats);
        st.slab_reuses = slab_reuses(&s1).saturating_sub(slab_reuses(&s0));
        st.peak_in_use_bytes = (s1.peak_in_use as u64).saturating_mul(s1.slab_bytes as u64);
        st.total_allocated_bytes = s1.total_allocated_bytes;
        st.bytes_granted = r1.bytes_granted.saturating_sub(r0.bytes_granted);
        st.ops_granted = r1.ops_granted.saturating_sub(r0.ops_granted);
        st.rate_waits = r1.waits.saturating_sub(r0.waits);
        st.rate_wait_ns = r1.wait_ns.saturating_sub(r0.wait_ns);
        Ok(rep)
    }

    pub fn plan_multi_source(
        &self,
        sources: &[MultiSourceInput],
        dests: &[EndpointUri],
        tx: &PathTransform,
        mode: TransferMode,
        resume: bool,
        probe: bool,
    ) -> Result<MultiSourceTransferPlan> {
        if sources.is_empty() {
            return Err(TransferError::InvalidConfig("need >= 1 source".into()));
        }
        let mut src_uris = Vec::with_capacity(sources.len());
        let mut items = Vec::new();
        let mut skipped = Vec::new();
        let mut total_known_bytes = 0u64;
        let mut seen_hashes: HashMap<AssetId, (EndpointUri, String, Vec<PlannedDest>)> =
            HashMap::new();
        let mut seq = tx.config().seq_start;
        let mut taken = std::collections::BTreeSet::new();

        for inp in sources {
            let src_uri = inp.source.uri().clone();
            src_uris.push(src_uri.clone());
            let mut entries = match &inp.entries {
                Some(v) => v.clone(),
                None => list_entries(&*inp.source)?,
            };
            entries.sort_by(|a, b| a.key.cmp(&b.key));
            for e in entries {
                let mut cap = None;
                if probe
                    && let Ok(k) = RelPath::parse(&e.key)
                    && !tx.is_ignored(&k)
                    && tx.needs_header_probe_for(&k)
                {
                    cap = Some(self.probe_reader(&mut inp.source.open_stream(&k)?.reader)?);
                }
                let Some(res) = tx.resolve(&e, cap.as_ref(), seq, e.blake3)? else {
                    skipped.push(PlannedSkip {
                        key: e.key,
                        reason: SkipReason::IgnoredByGlob,
                    });
                    continue;
                };
                seq = seq.saturating_add(1);

                let dup_hit = e.blake3.and_then(|h| seen_hashes.get(&h).cloned());
                let (planned_dests, dedup_from) =
                    if let Some((canon_uri, canon_key, canon_dests)) = dup_hit {
                        (canon_dests, Some((canon_uri, canon_key)))
                    } else {
                        let p = res.path;
                        let dk = match (taken.contains(&p), tx.config().collision) {
                            (true, CollisionPolicy::AutoSuffix) => {
                                mudroom_core::next_suffix(&p, |c| taken.contains(c))?
                            }
                            (true, CollisionPolicy::Fail) => {
                                return Err(TransferError::Collision(p.into()));
                            }
                            _ => p,
                        };
                        taken.insert(dk.clone());
                        let pd: Vec<PlannedDest> = dests
                            .iter()
                            .map(|ep| PlannedDest {
                                endpoint: ep.clone(),
                                dest_key: dk.clone(),
                                hash_pending: res.hash_pending,
                            })
                            .collect();
                        if let Some(h) = e.blake3 {
                            seen_hashes.insert(h, (src_uri.clone(), e.key.clone(), pd.clone()));
                        }
                        (pd, None)
                    };

                if resume
                    && !dests.is_empty()
                    && let Some(st) = &self.store
                {
                    let mut done = true;
                    for d in dests {
                        let r = st.get_transfer(&src_uri, &e.key, d)?;
                        done &= r.is_some_and(|r| r.is_completed_for(&e));
                    }
                    if done {
                        skipped.push(PlannedSkip {
                            key: e.key,
                            reason: SkipReason::AlreadyCompleted,
                        });
                        continue;
                    }
                }
                if dedup_from.is_none() {
                    total_known_bytes = total_known_bytes.saturating_add(e.size_bytes.unwrap_or(0));
                }
                items.push(MultiSourcePlannedItem {
                    source_uri: src_uri.clone(),
                    source_entry: e,
                    destinations: planned_dests,
                    deduplicated_from: dedup_from,
                });
            }
        }
        skipped.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(MultiSourceTransferPlan {
            sources: src_uris,
            mode,
            items,
            skipped,
            total_known_bytes,
        })
    }

    pub fn transfer_multi_source(
        &self,
        req: MultiSourceTransferRequest,
    ) -> Result<MultiSourceTransferReport> {
        self.check_cancel("multi_source")?;
        if req.sources.is_empty() {
            return Err(TransferError::InvalidConfig("need >= 1 source".into()));
        }
        require_dests(&req.destinations)?;

        struct CanonicalTransfer {
            source_uri: EndpointUri,
            source_key: String,
            byte_len: u64,
            destinations: Vec<DestTransferOutcome>,
            all_dests_ok: bool,
        }

        let (s0, r0) = (self.pool.stats(), self.limiter.stats());
        let mut seq = req.transform.config().seq_start;
        let mut seen_sizes: HashSet<u64> = HashSet::new();
        let mut seen_blobs: HashMap<AssetId, CanonicalTransfer> = HashMap::new();
        let mut out_files = Vec::new();
        let sources_scanned = req.sources.len();

        for inp in &req.sources {
            self.check_cancel("multi_source")?;
            let mut entries = match &inp.entries {
                Some(v) => v.clone(),
                None => list_entries(&*inp.source)?,
            };
            entries.sort_by(|a, b| a.key.cmp(&b.key));

            for mut entry in entries {
                self.check_cancel("multi_source")?;
                let src_uri = inp.source.uri().clone();
                let Ok(src_key) = RelPath::parse(&entry.key) else {
                    out_files.push(MultiSourceFileReport {
                        source_uri: src_uri,
                        source_key: entry.key,
                        bytes_read: 0,
                        blake3: entry.blake3,
                        deduplicated_from: None,
                        source_removed: false,
                        ignored: false,
                        header_probed: false,
                        method: None,
                        destinations: Vec::new(),
                        error: Some("invalid source key".into()),
                    });
                    continue;
                };
                if req.transform.is_ignored(&src_key) {
                    out_files.push(MultiSourceFileReport {
                        source_uri: src_uri,
                        source_key: entry.key,
                        bytes_read: 0,
                        blake3: entry.blake3,
                        deduplicated_from: None,
                        source_removed: false,
                        ignored: true,
                        header_probed: false,
                        method: None,
                        destinations: Vec::new(),
                        error: None,
                    });
                    continue;
                }

                let cur_seq = seq;
                seq = seq.saturating_add(1);

                // Pre-bucket by byte_len: only hash ahead of transfer when we've seen the same
                // byte_len before (or size is unknown while prior blobs exist), or when entry.blake3
                // is already populated.
                let might_dup = entry.blake3.is_some_and(|h| seen_blobs.contains_key(&h))
                    || entry.size_bytes.is_some_and(|sz| seen_sizes.contains(&sz))
                    || (entry.size_bytes.is_none() && !seen_blobs.is_empty());

                let prehashed = if might_dup {
                    match hash_source_entry(&*inp.source, &src_key, &entry) {
                        Ok((digest, len)) => {
                            entry.blake3 = Some(digest);
                            entry.size_bytes = entry.size_bytes.or(Some(len));
                            Some((digest, len))
                        }
                        Err(err) => {
                            out_files.push(MultiSourceFileReport {
                                source_uri: src_uri,
                                source_key: entry.key,
                                bytes_read: 0,
                                blake3: entry.blake3,
                                deduplicated_from: None,
                                source_removed: false,
                                ignored: false,
                                header_probed: false,
                                method: None,
                                destinations: Vec::new(),
                                error: Some(err.to_string()),
                            });
                            continue;
                        }
                    }
                } else {
                    None
                };

                if let Some((digest, byte_len)) = prehashed
                    && let Some(canon) = seen_blobs.get(&digest)
                    && canon.all_dests_ok
                {
                    let dedup_dests_ok = if req.mode == TransferMode::Move {
                        if canon.destinations.len() != req.destinations.len()
                            || req.destinations.is_empty()
                        {
                            false
                        } else {
                            let mut ok = true;
                            for dest_ep in &req.destinations {
                                let Some(d_out) = canon
                                    .destinations
                                    .iter()
                                    .find(|d| &d.dest_uri == dest_ep.uri())
                                else {
                                    ok = false;
                                    break;
                                };
                                let Some(ref dk) = d_out.dest_key else {
                                    ok = false;
                                    break;
                                };
                                match dest_ep.stat(dk) {
                                    Ok(Some(meta))
                                        if meta
                                            .size_bytes
                                            .is_none_or(|sz| sz == canon.byte_len)
                                            && meta.blake3.is_none_or(|b3| b3 == digest) => {}
                                    _ => {
                                        ok = false;
                                        break;
                                    }
                                }
                            }
                            ok
                        }
                    } else {
                        true
                    };

                    if dedup_dests_ok {
                        // Cross-source blake3 deduplication hit: never write redundant dest bytes.
                        let dedup_dests: Vec<DestTransferOutcome> = canon
                            .destinations
                            .iter()
                            .map(|d| DestTransferOutcome {
                                dest_uri: d.dest_uri.clone(),
                                dest_key: d.dest_key.clone(),
                                status: TransferStatus::Skipped,
                                bytes_written: 0,
                                retryable: false,
                                error: None,
                            })
                            .collect();

                        let mut remove_err: Option<String> = None;
                        let source_removed = if req.mode == TransferMode::Move
                            && !matches_dest(&src_uri, &src_key, &dedup_dests)
                        {
                            match inp.source.remove(&src_key) {
                                Ok(()) => true,
                                Err(err) => {
                                    remove_err = Some(err.to_string());
                                    false
                                }
                            }
                        } else {
                            false
                        };

                        if let Some(err_msg) = remove_err {
                            out_files.push(MultiSourceFileReport {
                                source_uri: src_uri,
                                source_key: entry.key,
                                bytes_read: byte_len,
                                blake3: Some(digest),
                                deduplicated_from: Some((
                                    canon.source_uri.clone(),
                                    canon.source_key.clone(),
                                )),
                                source_removed: false,
                                ignored: false,
                                header_probed: false,
                                method: None,
                                destinations: dedup_dests,
                                error: Some(err_msg),
                            });
                            continue;
                        }

                        if let Some(st) = &self.store {
                            let mut recs = Vec::with_capacity(dedup_dests.len());
                            for d in &dedup_dests {
                                recs.push(mk_rec(&src_uri, &entry, d, Some(digest), 1));
                            }
                            st.upsert_transfers(&recs)?;
                        }

                        let dedup_rep = FileTransferReport {
                            source_key: entry.key.clone(),
                            bytes_read: byte_len,
                            blake3: Some(digest),
                            source_removed,
                            ignored: false,
                            header_probed: false,
                            method: None,
                            destinations: dedup_dests.clone(),
                            error: None,
                        };
                        self.notify_committed(
                            &TransferRequest {
                                source: Arc::clone(&inp.source),
                                destinations: req.destinations.clone(),
                                entry: entry.clone(),
                                transform: Arc::clone(&req.transform),
                                mode: req.mode,
                                sequence: cur_seq,
                                resume: req.resume,
                            },
                            &src_uri,
                            &src_key,
                            &entry,
                            None,
                            &dedup_rep,
                        );

                        out_files.push(MultiSourceFileReport {
                            source_uri: src_uri,
                            source_key: entry.key,
                            bytes_read: byte_len,
                            blake3: Some(digest),
                            deduplicated_from: Some((
                                canon.source_uri.clone(),
                                canon.source_key.clone(),
                            )),
                            source_removed,
                            ignored: false,
                            header_probed: false,
                            method: None,
                            destinations: dedup_dests,
                            error: None,
                        });
                        continue;
                    }
                }

                let one = TransferRequest {
                    source: Arc::clone(&inp.source),
                    destinations: req.destinations.clone(),
                    entry: entry.clone(),
                    transform: Arc::clone(&req.transform),
                    mode: req.mode,
                    sequence: cur_seq,
                    resume: req.resume,
                };
                match self.run_one(one, SlabPriority::Bulk, None, None) {
                    Ok(rep) => {
                        let ok = rep.is_ok();
                        let sz = entry.size_bytes.unwrap_or(rep.bytes_read);
                        if ok && !rep.ignored {
                            seen_sizes.insert(sz);
                            if let Some(digest) = rep.blake3 {
                                let all_dests_ok = !rep.destinations.is_empty()
                                    && rep.destinations.iter().all(|d| d.status.is_done());
                                seen_blobs
                                    .entry(digest)
                                    .or_insert_with(|| CanonicalTransfer {
                                        source_uri: src_uri.clone(),
                                        source_key: rep.source_key.clone(),
                                        byte_len: sz,
                                        destinations: rep.destinations.clone(),
                                        all_dests_ok,
                                    });
                            }
                        }
                        out_files.push(MultiSourceFileReport {
                            source_uri: src_uri,
                            source_key: rep.source_key,
                            bytes_read: rep.bytes_read,
                            blake3: rep.blake3,
                            deduplicated_from: None,
                            source_removed: rep.source_removed,
                            ignored: rep.ignored,
                            header_probed: rep.header_probed,
                            method: rep.method,
                            destinations: rep.destinations,
                            error: rep.error,
                        });
                    }
                    Err(e) => {
                        out_files.push(MultiSourceFileReport {
                            source_uri: src_uri,
                            source_key: entry.key,
                            bytes_read: 0,
                            blake3: entry.blake3,
                            deduplicated_from: None,
                            source_removed: false,
                            ignored: false,
                            header_probed: false,
                            method: None,
                            destinations: Vec::new(),
                            error: Some(e.to_string()),
                        });
                    }
                }
            }
        }

        let (s1, r1) = (self.pool.stats(), self.limiter.stats());
        let stats = TransportStats {
            slab_reuses: slab_reuses(&s1).saturating_sub(slab_reuses(&s0)),
            peak_in_use_bytes: (s1.peak_in_use as u64).saturating_mul(s1.slab_bytes as u64),
            total_allocated_bytes: s1.total_allocated_bytes,
            bytes_granted: r1.bytes_granted.saturating_sub(r0.bytes_granted),
            ops_granted: r1.ops_granted.saturating_sub(r0.ops_granted),
            rate_waits: r1.waits.saturating_sub(r0.waits),
            rate_wait_ns: r1.wait_ns.saturating_sub(r0.wait_ns),
            ..Default::default()
        };

        Ok(MultiSourceTransferReport::from_files(
            sources_scanned,
            out_files,
            stats,
        ))
    }
    fn save(&self, recs: Vec<TransferRecord>, buf: Option<&RecBuf>) -> Result<()> {
        let Some(st) = &self.store else { return Ok(()) };
        let Some(b) = buf else {
            return st.upsert_transfers(&recs);
        };
        let mut g = lock(b);
        g.extend(recs);
        let flush = (g.len() >= JOURNAL_BATCH).then(|| std::mem::take(&mut *g));
        drop(g);
        flush.map_or(Ok(()), |v| st.upsert_transfers(&v))
    }
    fn pump_reader(
        &self,
        r: &mut dyn Read,
        sinks: &mut [Sink],
        ctx: &TransportContext<'_>,
        h: &mut blake3::Hasher,
    ) -> Result<PumpOut> {
        let mut refs: Vec<_> = sinks.iter_mut().map(|s| s as &mut dyn ByteSink).collect();
        let mut on_c = |c: &[u8]| {
            h.update(c);
            Ok(())
        };
        let tee = MultiSink::new(self.tee_opts());
        let p =
            tee.pump_reader_with_transport(None, r, &mut refs, &self.budget, ctx, Some(&mut on_c));
        let rep = p.map_err(|e| img_err("stream", e))?;
        let errs = rep.sink_errors.into_iter().map(|f| (f.index, f.error));
        Ok((rep.total_bytes, errs.collect(), TransferMethod::Stream))
    }
    fn try_fast_copy(
        &self,
        src: &Path,
        sink: &mut dyn StagedSink,
        ctx: &TransportContext<'_>,
        h: &mut blake3::Hasher,
    ) -> Result<Option<PumpOut>> {
        let Some((dst, written)) = sink.local_stage() else {
            return Ok(None);
        };
        if !same_dev(src, dst) {
            return Ok(None);
        }
        let rep = copy_file_fast(src, dst, &self.budget, ctx).map_err(|e| img_err("copy", e))?;
        *written = rep.bytes_copied;
        let method = match (rep.method, self.cfg.fast_copy) {
            (CopyMethod::KernelCopy, _) => TransferMethod::KernelCopy,
            (CopyMethod::BufferedFallback, FastCopyMode::Always) => {
                return Err(TransferError::Unsupported("fast copy fell back".into()));
            }
            (CopyMethod::BufferedFallback, _) => TransferMethod::BufferedFallback,
        };
        let mut f = File::open(dst).map_err(|e| io_err("open staged", e))?;
        let mut hctx = *ctx;
        hctx.limiter = None;
        let hashed = self.pump_reader(&mut f, &mut [], &hctx, h)?.0;
        if hashed != rep.bytes_copied {
            let m = format!("{} != {hashed}", rep.bytes_copied);
            return Err(TransferError::SizeMismatch(m));
        }
        let errs = sink.finish().err().into_iter().map(|e| (0, e)).collect();
        Ok(Some((rep.bytes_copied, errs, method)))
    }
    fn pump_striped(
        &self,
        raw: &dyn ByteSource,
        (len, exp, workers): (u64, Option<u64>, usize),
        sinks: &mut [Sink],
        ctx: &TransportContext<'_>,
        h: &mut blake3::Hasher,
    ) -> Result<PumpOut> {
        if let Some(e) = exp.filter(|&x| x != len) {
            return Err(TransferError::SizeMismatch(format!("{e} != {len}")));
        }
        let opts = StripedOptions {
            stripe_bytes: self.cfg.chunk_size,
            workers: Some(workers.clamp(1, MAX_TRANSPORT_WORKERS)),
            ..StripedOptions::from_io_budget(&self.limiter.budget())
        };
        let range = ByteRange::new(0, len).map_err(|e| img_err("range", e))?;
        let mut errs = HashMap::new();
        let on_c = |_, c: &[u8]| {
            h.update(c);
            for_live(sinks, &mut errs, |s| s.write_chunk(c));
            Ok(())
        };
        let sr = StripedReader::new(opts).stream_range(raw, range, &self.budget, ctx, on_c);
        let sr = sr.map_err(|e| img_err("stripe", e))?;
        for_live(sinks, &mut errs, |s| s.finish());
        Ok((sr.bytes_read, errs, TransferMethod::Striped))
    }
    fn run_one(
        &self,
        req: TransferRequest,
        prio: SlabPriority,
        buf: Option<&RecBuf>,
        stripe_cap: Option<usize>,
    ) -> Result<FileTransferReport> {
        self.check_cancel("transfer")?;
        require_dests(&req.destinations)?;
        let src_key = RelPath::parse(&req.entry.key)?;
        if req.transform.is_ignored(&src_key) {
            return Ok(empty_rep(req.entry.key, true, false, Vec::new()));
        }
        let (src_uri, n) = (req.source.uri().clone(), req.destinations.len());
        let (mut outs, mut att, mut active) = (vec![None; n], vec![0u32; n], Vec::new());
        let mut rhash = None;
        for (i, d) in req.destinations.iter().enumerate() {
            if let Some(st) = &self.store
                && let Some(r) = st.get_transfer(&src_uri, &req.entry.key, d.uri())?
            {
                att[i] = r.attempts;
                let done = req.resume && r.is_completed_for(&req.entry);
                if done && resume_dest_ok(req.mode, &**d, &req.entry, &r)? {
                    rhash = rhash.or(r.blake3);
                    outs[i] = Some(ok_out(
                        d.uri(),
                        r.outcome.dest_key,
                        TransferStatus::Skipped,
                        0,
                    ));
                    continue;
                }
            }
            active.push(i);
        }
        if active.is_empty() {
            let destinations: Vec<_> = outs.into_iter().flatten().collect();
            let source_removed = maybe_remove(&req, &src_uri, &src_key, &destinations)?;
            let rep = FileTransferReport {
                source_key: req.entry.key.clone(),
                blake3: rhash,
                source_removed,
                destinations,
                ..Default::default()
            };
            self.notify_committed(&req, &src_uri, &src_key, &req.entry, None, &rep);
            return Ok(rep);
        }
        let always = self.cfg.fast_copy == FastCopyMode::Always;
        let throttled = self.limiter.is_rate_limited();
        let unsup = |m: &str| TransferError::Unsupported(m.into());
        if always && (active.len() != 1 || throttled) {
            return Err(unsup("fast copy requires unthrottled 1->1 transfer"));
        }

        let slim = self.src_limit(&*req.source);
        let sp = self.permit(false, &src_uri, slim, prio)?;
        let probed = req.transform.needs_header_probe_for(&src_key);
        let (ctx, mut hasher) = (self.ctx(prio), blake3::Hasher::new());
        let (mut recs, mut dp, mut sidx) = (Vec::new(), Vec::new(), Vec::new());
        let (mut init_opt, mut cap) = (None, None);
        let mut stage = |e: &EntryMeta, c: Option<&CaptureMeta>| -> Result<Vec<Sink>> {
            let Some(init) = req.transform.resolve(e, c, req.sequence, e.blake3)? else {
                return Ok(Vec::new());
            };
            let hint = if init.hash_pending && init.path.parent_dir().contains(PENDING_BLAKE3_8) {
                RelPath::parse(init.path.file_name())?
            } else {
                init.path.clone()
            };
            // Acquire destination permits in canonical URI order to prevent deadlock.
            let mut order = active.clone();
            order.sort_by(|&a, &b| req.destinations[a].uri().cmp(req.destinations[b].uri()));
            order.dedup_by(|&mut a, &mut b| req.destinations[a].uri() == req.destinations[b].uri());
            for i in order {
                let d = &req.destinations[i];
                dp.push(self.permit(true, d.uri(), d.concurrency(), prio)?);
            }
            let mut sinks = Vec::new();
            for &i in &active {
                let d = &req.destinations[i];
                match d.open_staged_with(&hint, !init.hash_pending, Some(&self.cancel)) {
                    Ok(s) => {
                        sidx.push(i);
                        sinks.push(s);
                    }
                    Err(err) => {
                        let o = fail_out(d.uri(), &init.path, err.is_retryable(), err.to_string());
                        recs.push(mk_rec(&src_uri, e, &o, None, att[i].saturating_add(1)));
                        outs[i] = Some(o);
                    }
                }
            }
            init_opt = Some(init);
            Ok(sinks)
        };

        let (entry, mut sinks, pumped) = if probed && !always {
            let (mut r, entry) = open_checked(&req, &src_key)?;
            let hcfg = HeaderTeeConfig {
                header_bytes: self.cfg.header_probe_bytes,
                tee: self.tee_opts(),
                transport: ctx,
            };
            let mut cb_err = None;
            let on_h = |pfx: &[u8]| {
                cap = Some(probe_header_bytes(pfx, &self.budget));
                match stage(&entry, cap.as_ref()) {
                    Ok(sinks) if !sinks.is_empty() => Ok(HeaderTeeAction::Tee {
                        sinks,
                        range_taps: Vec::new(),
                    }),
                    Ok(_) => Ok(HeaderTeeAction::Skip),
                    Err(e) => {
                        cb_err = Some(e);
                        Ok(HeaderTeeAction::Skip)
                    }
                }
            };
            let mut on_c = |c: &[u8]| {
                hasher.update(c);
                Ok(())
            };
            let out = stream_header_then_tee(&mut r, &hcfg, &self.budget, on_h, Some(&mut on_c));
            if let Some(e) = cb_err {
                return Err(e);
            }
            match out {
                Ok(HeaderTeeOutcome::Skipped { .. }) => {
                    let ig = init_opt.is_none();
                    self.save(recs, buf)?;
                    return Ok(empty_rep(entry.key, ig, !ig, outs));
                }
                Ok(HeaderTeeOutcome::Streamed { sinks, report }) => {
                    let errs = report.sink_errors.into_iter().map(|f| (f.index, f.error));
                    let p = Ok((report.total_bytes, errs.collect(), TransferMethod::Stream));
                    (entry, sinks, p)
                }
                Err(e) => (entry, Vec::new(), Err(img_err("stream", e))),
            }
        } else {
            let can_fast = self.cfg.fast_copy != FastCopyMode::Never && !throttled;
            let want_fast = can_fast && active.len() == 1;
            let can_stripe = src_uri.scheme().is_remote() || active.len() == 1;
            let do_stripe = |sz: Option<u64>| {
                can_stripe && sz.is_some_and(|s| s >= self.cfg.stripe_threshold_bytes)
            };
            let (entry, src) = if want_fast && let Some(p) = req.source.local_path(&src_key) {
                let nf = || TransferError::NotFound(src_key.to_string());
                let m = req.source.stat(&src_key)?.ok_or_else(nf)?;
                if probed {
                    let mut f = File::open(&p).map_err(|e| io_err("open", e))?;
                    cap = Some(self.probe_reader(&mut f)?);
                }
                (merge_meta(&req.entry, m), OpenSrc::Local(p))
            } else if always {
                if src_uri.scheme() == EndpointScheme::File {
                    req.source.stat(&src_key)?;
                }
                return Err(unsup("fast copy requires local file source"));
            } else {
                open_src(&req, &src_key, do_stripe(req.entry.size_bytes))?
            };
            let mut sinks = stage(&entry, cap.as_ref())?;
            if sinks.is_empty() {
                let ig = init_opt.is_none();
                self.save(recs, buf)?;
                return Ok(empty_rep(entry.key, ig, !ig && probed, outs));
            }
            let sw = stripe_cap.unwrap_or(slim).min(slim).min(self.threads);
            let exp = entry.size_bytes;
            let fast = match &src {
                OpenSrc::Local(lp) => self.try_fast_copy(lp, &mut *sinks[0], &ctx, &mut hasher),
                _ => Ok(None),
            };
            let p = match fast {
                Ok(Some(v)) => Ok(v),
                Err(e) => Err(e),
                Ok(None) if always => Err(unsup("fast copy requires same-FS local dest")),
                Ok(None) => {
                    let s = match src {
                        OpenSrc::Local(_) => {
                            open_src(&req, &src_key, do_stripe(exp)).map(|(_, s)| s)
                        }
                        other => Ok(other),
                    };
                    s.and_then(|s| match s {
                        OpenSrc::Striped(raw, l) => {
                            self.pump_striped(&*raw, (l, exp, sw), &mut sinks, &ctx, &mut hasher)
                        }
                        OpenSrc::Stream(mut r) => {
                            self.pump_reader(&mut r, &mut sinks, &ctx, &mut hasher)
                        }
                        OpenSrc::Local(_) => unreachable!(),
                    })
                }
            };
            (entry, sinks, p)
        };
        drop(sp);

        let Some(init) = init_opt else {
            return Err(pumped.unwrap_err());
        };
        let digest = AssetId(hasher.finalize());
        let verified = pumped.and_then(|(total, errs, method)| {
            self.check_cancel("commit")?;
            verify_stream(&src_key, &entry, total, digest)?;
            let fk = if init.hash_pending {
                let r = req
                    .transform
                    .resolve(&entry, cap.as_ref(), req.sequence, Some(digest))?;
                r.map_or_else(|| init.path.clone(), |r| r.path)
            } else {
                init.path.clone()
            };
            Ok((total, errs, method, fk))
        });
        let (total, errs, method, fk) = match verified {
            Ok(v) => v,
            Err(e) => {
                sinks.drain(..).for_each(StagedSink::abort);
                for i in sidx {
                    let u = req.destinations[i].uri();
                    let o = fail_out(u, &init.path, e.is_retryable(), e.to_string());
                    recs.push(mk_rec(&src_uri, &entry, &o, None, att[i].saturating_add(1)));
                }
                self.save(recs, buf)?;
                return Err(e);
            }
        };

        let col = req.transform.config().collision;
        let staged: Vec<_> = sidx.into_iter().zip(sinks).collect();
        let fin = |(slot, (i, s)): (usize, (usize, Sink))| {
            let u = req.destinations[i].uri();
            (
                i,
                commit_one(u, s, errs.get(&slot), &fk, total, digest, col),
            )
        };
        let done: Vec<_> = if staged.len() == 1 {
            staged.into_iter().enumerate().map(fin).collect()
        } else {
            thread::scope(|sc| {
                let it = staged.into_iter().enumerate();
                let hs: Vec<_> = it.map(|x| sc.spawn(move || fin(x))).collect();
                hs.into_iter().map(|h| h.join().unwrap()).collect()
            })
        };
        for (i, o) in done {
            let a = att[i].saturating_add(1);
            recs.push(mk_rec(&src_uri, &entry, &o, Some(digest), a));
            outs[i] = Some(o);
        }
        self.save(recs, buf)?;
        let destinations: Vec<_> = outs.into_iter().flatten().collect();
        let source_removed = maybe_remove(&req, &src_uri, &src_key, &destinations)?;
        let rep = FileTransferReport {
            source_key: entry.key.clone(),
            bytes_read: total,
            blake3: Some(digest),
            source_removed,
            ignored: false,
            header_probed: probed,
            method: Some(method),
            destinations,
            error: None,
        };
        self.notify_committed(&req, &src_uri, &src_key, &entry, cap.as_ref(), &rep);
        Ok(rep)
    }
}

fn slab_reuses(s: &SlabPoolStats) -> u64 {
    let acq = s.acquires_bulk.saturating_add(s.acquires_priority);
    acq.saturating_sub(s.peak_in_use as u64)
}
fn same_dev(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        matches!((fs::metadata(a), fs::metadata(b)), (Ok(x), Ok(y)) if x.dev() == y.dev())
    }
    #[cfg(not(unix))]
    {
        let _ = (a, b);
        true
    }
}
fn open_checked(req: &TransferRequest, key: &RelPath) -> Result<(Box<dyn Read + Send>, EntryMeta)> {
    let o = req.source.open_stream(key)?;
    if let (Some(exp), Some(got)) = (&req.entry.etag, &o.meta.etag)
        && exp != got
    {
        return Err(TransferError::EtagChanged(format!("{key}: {exp} -> {got}")));
    }
    Ok((o.reader, merge_meta(&req.entry, o.meta)))
}
fn for_live(sinks: &mut [Sink], errs: &mut SinkErrs, f: impl Fn(&mut Sink) -> ImgResult<()>) {
    for (i, s) in sinks.iter_mut().enumerate() {
        if !errs.contains_key(&i)
            && let Err(e) = f(s)
        {
            errs.insert(i, e);
        }
    }
}
fn open_src(r: &TransferRequest, key: &RelPath, stripe: bool) -> Result<(EntryMeta, OpenSrc)> {
    if stripe {
        let et = r.entry.etag.as_deref();
        match r.source.open_random_checked(key, et) {
            Ok(o) if o.source.is_seekable() && o.source.len().is_some() => {
                let (len, mut e) = (o.source.len().unwrap(), r.entry.clone());
                e.etag = e.etag.or(o.etag);
                if e.mtime_ns.is_none()
                    && r.source.local_path(key).is_some()
                    && let Some(m) = r.source.stat(key)?
                {
                    e = merge_meta(&e, m);
                }
                return Ok((e, OpenSrc::Striped(o.source, len)));
            }
            Ok(_)
            | Err(
                TransferError::RangeUnsupported(_)
                | TransferError::Unsupported(_)
                | TransferError::Http(405 | 501, _),
            ) => {}
            Err(e) => return Err(e),
        }
    }
    let (rd, e) = open_checked(r, key)?;
    Ok((e, OpenSrc::Stream(rd)))
}
fn require_dests(d: &[Arc<dyn DestEndpoint>]) -> Result<()> {
    if d.is_empty() {
        return Err(TransferError::InvalidConfig("need >= 1 destination".into()));
    }
    Ok(())
}
fn list_entries(src: &dyn SourceEndpoint) -> Result<Vec<EntryMeta>> {
    match src.list(None)? {
        ListingResult::Entries { entries, .. } => Ok(entries),
        ListingResult::NotModified => Ok(Vec::new()),
    }
}
fn hash_source_entry(
    src: &dyn SourceEndpoint,
    key: &RelPath,
    entry: &EntryMeta,
) -> Result<(AssetId, u64)> {
    let (digest, total) = if let Some(local) = src.local_path(key) {
        crate::hash_file(&local).map_err(|e| io_err("hash source file", e))?
    } else {
        let mut opened = src.open_stream(key)?;
        crate::hash_reader(&mut opened.reader).map_err(|e| io_err("hash source stream", e))?
    };
    verify_stream(key, entry, total, digest)?;
    Ok((digest, total))
}
fn merge_meta(req: &EntryMeta, open: EntryMeta) -> EntryMeta {
    EntryMeta {
        key: req.key.clone(),
        size_bytes: req.size_bytes.or(open.size_bytes),
        mtime_ns: req.mtime_ns.or(open.mtime_ns),
        etag: req.etag.clone().or(open.etag),
        blake3: req.blake3.or(open.blake3),
    }
}
fn verify_stream(key: &RelPath, e: &EntryMeta, total: u64, digest: AssetId) -> Result<()> {
    if let Some(exp) = e.size_bytes.filter(|&x| x != total) {
        let m = format!("{key}: {exp} != {total}");
        return Err(TransferError::SizeMismatch(m));
    }
    if let Some(exp) = e.blake3.filter(|&x| x != digest) {
        let m = format!("{key}: {exp} != {digest}");
        return Err(TransferError::DigestMismatch(m));
    }
    Ok(())
}
fn commit_one(
    uri: &EndpointUri,
    sink: Sink,
    err: Option<&ImgError>,
    key: &RelPath,
    total: u64,
    digest: AssetId,
    col: CollisionPolicy,
) -> DestTransferOutcome {
    if let Some(e) = err {
        let _ = catch_unwind(AssertUnwindSafe(|| sink.abort()));
        return fail_out(uri, key, is_img_retryable(e), e.to_string());
    }
    match catch_unwind(AssertUnwindSafe(|| sink.commit(key, total, digest, col))) {
        Ok(Ok(CommitOutcome::Committed(k, n))) => {
            ok_out(uri, Some(k), TransferStatus::Committed, n)
        }
        Ok(Ok(CommitOutcome::SkippedSameHash(k))) => {
            ok_out(uri, Some(k), TransferStatus::Skipped, 0)
        }
        Ok(Err(e)) => fail_out(uri, key, e.is_retryable(), e.to_string()),
        Err(_) => fail_out(uri, key, true, "sink commit panicked".into()),
    }
}
fn resume_dest_ok(
    m: TransferMode,
    d: &dyn DestEndpoint,
    e: &EntryMeta,
    r: &TransferRecord,
) -> Result<bool> {
    if m != TransferMode::Move {
        return Ok(true);
    }
    let dk = r.outcome.dest_key.as_ref();
    let Some(dm) = dk.map(|k| d.stat(k)).transpose()?.flatten() else {
        return Ok(false);
    };
    let sz_bad = matches!((e.size_bytes, dm.size_bytes), (Some(a), Some(b)) if a != b);
    let h_bad = matches!((r.blake3, dm.blake3), (Some(a), Some(b)) if a != b);
    Ok(!sz_bad && !h_bad)
}
fn maybe_remove(
    req: &TransferRequest,
    src_uri: &EndpointUri,
    src_key: &RelPath,
    outs: &[DestTransferOutcome],
) -> Result<bool> {
    let all_ok = !outs.is_empty() && outs.iter().all(|o| o.status.is_done());
    if req.mode != TransferMode::Move || !all_ok || matches_dest(src_uri, src_key, outs) {
        return Ok(false);
    }
    req.source.remove(src_key).map(|()| true)
}
type NasKey = (EndpointScheme, String, u16, Option<String>, String);

fn nas_of(u: &EndpointUri, k: Option<&RelPath>) -> Option<NasKey> {
    match u.scheme() {
        EndpointScheme::Sftp => {
            let l = u.sftp_location().ok()?;
            let path = match k {
                None => l.path,
                Some(k) if l.path == "/" => format!("/{k}"),
                Some(k) => format!("{}/{k}", l.path),
            };
            Some((
                EndpointScheme::Sftp,
                l.host.to_ascii_lowercase(),
                l.port,
                None,
                path,
            ))
        }
        EndpointScheme::Smb => {
            let l = u.smb_location().ok()?;
            let path = match k {
                None => l.path,
                Some(k) if l.path.is_empty() => k.to_string(),
                Some(k) => format!("{}/{k}", l.path),
            };
            Some((
                EndpointScheme::Smb,
                l.host.to_ascii_lowercase(),
                l.port,
                Some(l.share.to_ascii_lowercase()),
                path,
            ))
        }
        _ => None,
    }
}

fn matches_dest(src_uri: &EndpointUri, src_key: &RelPath, outs: &[DestTransferOutcome]) -> bool {
    let src_j = src_uri.join_key(src_key).ok();
    let file_of = |u: &EndpointUri, k: &RelPath| {
        (u.scheme() == EndpointScheme::File).then_some(())?;
        FileEndpoint::from_uri(u).ok()?.resolve_jailed(k).ok()
    };
    let cloud_of = |u: &EndpointUri, k: &RelPath| {
        let l = u.cloud_location().ok()?;
        let mut key = l.object_key(k);
        if l.scheme == EndpointScheme::Dropbox {
            key = key.to_lowercase();
        }
        Some((l.scheme, l.account, l.bucket, key))
    };
    let src_p = file_of(src_uri, src_key);
    let src_c = src_p.as_ref().and_then(|p| fs::canonicalize(p).ok());
    let (src_nj, src_nb) = (nas_of(src_uri, Some(src_key)), nas_of(src_uri, None));
    let src_cl = cloud_of(src_uri, src_key);
    for o in outs.iter().filter(|o| o.status.is_done()) {
        let Some(dk) = &o.dest_key else { return true };
        if let Ok(dj) = o.dest_uri.join_key(dk)
            && (src_j.as_deref() == Some(dj.as_str()) || src_uri.as_str() == dj)
        {
            return true;
        }
        if let Some(dn) = nas_of(&o.dest_uri, Some(dk))
            && (src_nj.as_ref() == Some(&dn) || src_nb.as_ref() == Some(&dn))
        {
            return true;
        }
        if src_cl.is_some() && src_cl == cloud_of(&o.dest_uri, dk) {
            return true;
        }
        if let (Some(sp), Some(dp)) = (&src_p, file_of(&o.dest_uri, dk)) {
            let dc = fs::canonicalize(&dp).ok();
            if sp == &dp || (src_c.is_some() && src_c == dc) {
                return true;
            }
        }
    }
    false
}
fn ok_out(u: &EndpointUri, k: Option<RelPath>, st: TransferStatus, n: u64) -> DestTransferOutcome {
    DestTransferOutcome {
        dest_uri: u.clone(),
        dest_key: k,
        status: st,
        bytes_written: n,
        retryable: false,
        error: None,
    }
}
fn fail_out(u: &EndpointUri, k: &RelPath, retryable: bool, msg: String) -> DestTransferOutcome {
    let mut o = ok_out(u, Some(k.clone()), TransferStatus::Failed, 0);
    (o.retryable, o.error) = (retryable, Some(msg));
    o
}
fn empty_rep(
    source_key: String,
    ignored: bool,
    header_probed: bool,
    outs: Vec<Option<DestTransferOutcome>>,
) -> FileTransferReport {
    FileTransferReport {
        source_key,
        ignored,
        header_probed,
        destinations: outs.into_iter().flatten().collect(),
        ..Default::default()
    }
}
fn mk_rec(
    src: &EndpointUri,
    e: &EntryMeta,
    o: &DestTransferOutcome,
    blake3: Option<AssetId>,
    attempts: u32,
) -> TransferRecord {
    TransferRecord {
        source_uri: src.clone(),
        source: e.clone(),
        outcome: o.clone(),
        blake3,
        attempts,
        updated_at_ns: now_unix_ns(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_dest_normalizes_equivalent_nas_uris() {
        let same = |su: &str, sk: &str, du: &str, dk: &str| {
            let s = EndpointUri::parse(su).unwrap();
            let d = EndpointUri::parse(du).unwrap();
            let out = ok_out(
                &d,
                Some(RelPath::parse(dk).unwrap()),
                TransferStatus::Committed,
                1,
            );
            matches_dest(&s, &RelPath::parse(sk).unwrap(), &[out])
        };
        assert!(same(
            "sftp://alice@nas/dir",
            "a.jpg",
            "sftp://nas/dir",
            "a.jpg"
        ));
        assert!(same(
            "sftp://nas:22/dir",
            "a.jpg",
            "sftp://nas/dir",
            "a.jpg"
        ));
        assert!(same(
            "sftp://NAS.local/dir",
            "a.jpg",
            "sftp://nas.local/dir",
            "a.jpg"
        ));
        assert!(same("sftp://nas/a%2Bb", "x.jpg", "sftp://nas/a+b", "x.jpg"));
        assert!(same(
            "sftp://nas/caf%c3%a9",
            "x.jpg",
            "sftp://nas/café",
            "x.jpg"
        ));
        assert!(same(
            "sftp://alice@nas/dir/a.jpg",
            "a.jpg",
            "sftp://nas/dir",
            "a.jpg"
        ));
        assert!(same("sftp://alice@nas/", "a.jpg", "sftp://nas:22", "a.jpg"));
        assert!(same(
            "smb://WORKGROUP;alice@NAS:445/Photos/dir",
            "a.jpg",
            "smb://alice@nas/photos/dir",
            "a.jpg"
        ));
        assert!(same(
            "smb://DOM;alice@nas/PHOTOS/a.jpg",
            "a.jpg",
            "smb://nas/photos",
            "a.jpg"
        ));
        assert!(same(
            "smb://nas/photos/a%2Bb",
            "x.jpg",
            "smb://nas/photos/a+b",
            "x.jpg"
        ));

        assert!(!same(
            "sftp://nas:2222/dir",
            "a.jpg",
            "sftp://nas/dir",
            "a.jpg"
        ));
        assert!(!same("sftp://nas/dir", "a.jpg", "sftp://nas/dir", "b.jpg"));
        assert!(!same(
            "sftp://nas/dir",
            "a.jpg",
            "sftp://nas/other",
            "a.jpg"
        ));
        assert!(!same("smb://nas/s1", "a.jpg", "smb://nas/s2", "a.jpg"));
        assert!(!same("smb://nas:4445/s1", "a.jpg", "smb://nas/s1", "a.jpg"));
        assert!(!same("sftp://nas/s1", "a.jpg", "smb://nas/s1", "a.jpg"));
    }
}
