use std::collections::HashMap;
use std::io::Read;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use libimg_core::{ImgError, ResourceBudget};
use libimg_io::{
    ByteSink, ByteSource, HeaderRing, MultiSink, TeeErrorPolicy, TeeFanout, TeeOptions,
};
use mudroom_core::*;
use serde::{Deserialize, Serialize};

use crate::{
    CommitOutcome, DestEndpoint, FileEndpoint, ListingResult, SeenStore, SourceEndpoint,
    StagedSink, hash_bytes, img_err, is_img_retryable, lock, now_unix_ns, probe_header_bytes,
};

const RAYON_MIN: usize = 128 * 1024;
const JOURNAL_BATCH: usize = 64;
type RecBuf = Mutex<Vec<TransferRecord>>;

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

/// Per-endpoint semaphore reserving one extra slot (`limit + 1`) so foreground ops preempt bulk.
struct Gate {
    limit: usize,
    state: Mutex<(usize, usize)>,
    cv: Condvar,
}
struct Permit(Arc<Gate>);
impl Drop for Permit {
    fn drop(&mut self) {
        lock(&self.0.state).0 -= 1;
        self.0.cv.notify_all();
    }
}
impl Gate {
    fn acquire(self: &Arc<Self>, fg: bool) -> Permit {
        let mut s = lock(&self.state);
        s.1 += usize::from(fg);
        while if fg {
            s.0 > self.limit
        } else {
            s.1 > 0 || s.0 >= self.limit
        } {
            s = self.cv.wait(s).unwrap_or_else(|p| p.into_inner());
        }
        s.1 -= usize::from(fg);
        s.0 += 1;
        Permit(Arc::clone(self))
    }
}

pub struct TransportEngine {
    cfg: TransportConfig,
    budget: ResourceBudget,
    threads: usize,
    cpu: rayon::ThreadPool,
    store: Option<SeenStore>,
    gates: Mutex<HashMap<(bool, EndpointUri), Arc<Gate>>>,
}

impl TransportEngine {
    pub fn new(cfg: TransportConfig, store: Option<SeenStore>) -> Result<Self> {
        cfg.validate()?;
        let budget = ResourceBudget {
            max_bytes_read: i64::MAX as u64,
            ..Default::default()
        };
        let avail = thread::available_parallelism().map_or(4, |n| n.get());
        let cap = avail.min(MAX_DEFAULT_THREADS);
        let threads = cfg.threads.unwrap_or(cap);
        let cpu = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(|i| format!("mudroom-cpu-{i}"))
            .build()
            .map_err(|e| TransferError::Io(format!("cpu pool: {e}"), false))?;
        let gates = Mutex::new(HashMap::new());
        Ok(Self {
            cfg,
            budget,
            threads,
            cpu,
            store,
            gates,
        })
    }
    pub const fn threads(&self) -> usize {
        self.threads
    }
    fn gate(&self, is_dest: bool, uri: &EndpointUri, lim: usize) -> Arc<Gate> {
        let mut m = lock(&self.gates);
        let mk = || {
            Arc::new(Gate {
                limit: lim.clamp(1, MAX_CONCURRENCY),
                state: Mutex::new((0, 0)),
                cv: Condvar::new(),
            })
        };
        Arc::clone(m.entry((is_dest, uri.clone())).or_insert_with(mk))
    }
    fn src_limit(&self, src: &dyn SourceEndpoint) -> usize {
        let sc = self.cfg.source_concurrency;
        let n = sc.unwrap_or_else(|| src.concurrency());
        n.clamp(1, MAX_CONCURRENCY)
    }
    fn read_header(&self, r: &mut dyn Read) -> Result<(HeaderRing, CaptureMeta)> {
        let (sz, b) = (self.cfg.header_probe_bytes, &self.budget);
        let mut ring = HeaderRing::with_budget(sz, b).map_err(|e| img_err("ring", e))?;
        ring.fill_from_reader(r, b).map_err(|e| img_err("hdr", e))?;
        let cap = self.cpu.install(|| probe_header_bytes(ring.as_slice(), b));
        Ok((ring, cap))
    }
    pub fn open_random(
        &self,
        src: Arc<dyn SourceEndpoint>,
        key: RelPath,
    ) -> Result<Arc<dyn ByteSource>> {
        let _p = self
            .gate(false, src.uri(), self.src_limit(&*src))
            .acquire(true);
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
            let r = raw.read_at(read as u64, &mut buf[read..]);
            let n = r.map_err(|e| img_err("preview", e))?;
            reqs += 1;
            if n == 0 {
                break;
            }
            read += n;
        }
        buf.truncate(read);
        let capture = self.cpu.install(|| probe_header_bytes(&buf, &self.budget));
        Ok(RemotePreviewReport {
            uri: src.uri().clone(),
            key,
            size_bytes,
            seekable: true,
            probe_bytes_read: read,
            range_requests: reqs,
            header_blake3_8: hash_bytes(&buf).short_hex_8(),
            capture,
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
                cap = Some(self.read_header(&mut src.open_stream(&k)?.reader)?.1);
            }
            todo.push((e, cap));
        }
        let mut plan = tx.plan_batch(src.uri().clone(), dests, mode, &todo)?;
        if resume
            && !dests.is_empty()
            && let Some(st) = &self.store
        {
            for it in std::mem::take(&mut plan.items) {
                let e = &it.source_entry;
                let mut done = true;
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
        self.run_one(req, true, None)
    }
    pub fn transfer_batch(&self, req: BatchTransferRequest) -> Result<BatchTransferReport> {
        require_dests(&req.destinations)?;
        let mut entries = match req.entries {
            Some(v) => v,
            None => list_entries(&*req.source)?,
        };
        entries.sort_by(|a, b| a.key.cmp(&b.key));
        if entries.is_empty() {
            return Ok(BatchTransferReport::default());
        }
        let mut seq = req.transform.config().seq_start;
        let mut items = Vec::with_capacity(entries.len());
        for e in entries {
            let s = seq;
            if RelPath::parse(&e.key).is_ok_and(|k| !req.transform.is_ignored(&k)) {
                seq = seq.saturating_add(1);
            }
            items.push((e, s));
        }
        let lim = self.src_limit(&*req.source);
        let workers = self.threads.min(items.len()).min(lim).max(1);
        let (next, buf) = (AtomicUsize::new(0), Mutex::new(Vec::new()));
        let results = Mutex::new(vec![None; items.len()]);
        let bbuf = (req.mode == TransferMode::Copy).then_some(&buf);
        let work = || {
            loop {
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some((entry, sequence)) = items.get(i).cloned() else {
                    break;
                };
                let key = entry.key.clone();
                let one = TransferRequest {
                    source: Arc::clone(&req.source),
                    destinations: req.destinations.clone(),
                    entry,
                    transform: Arc::clone(&req.transform),
                    mode: req.mode,
                    sequence,
                    resume: req.resume,
                };
                let rep = self
                    .run_one(one, false, bbuf)
                    .unwrap_or_else(|e| FileTransferReport {
                        source_key: key,
                        error: Some(e.to_string()),
                        ..Default::default()
                    });
                lock(&results)[i] = Some(rep);
            }
        };
        if workers == 1 {
            work();
        } else {
            thread::scope(|sc| (0..workers).for_each(|_| drop(sc.spawn(work))));
        }
        if let Some(st) = &self.store {
            st.upsert_transfers(&std::mem::take(&mut *lock(&buf)))?;
        }
        let files = results.into_inner().unwrap_or_else(|p| p.into_inner());
        Ok(BatchTransferReport::from_files(
            files.into_iter().flatten().collect(),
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
    fn run_one(
        &self,
        req: TransferRequest,
        fg: bool,
        buf: Option<&RecBuf>,
    ) -> Result<FileTransferReport> {
        require_dests(&req.destinations)?;
        let src_key = RelPath::parse(&req.entry.key)?;
        if req.transform.is_ignored(&src_key) {
            return Ok(ignored_report(req.entry.key));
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
                    let dk = r.outcome.dest_key.clone();
                    outs[i] = Some(ok_out(d.uri(), dk, TransferStatus::Skipped, 0));
                    continue;
                }
            }
            active.push(i);
        }
        if active.is_empty() {
            let destinations: Vec<_> = outs.into_iter().flatten().collect();
            let source_removed = maybe_remove(&req, &src_uri, &src_key, &destinations)?;
            return Ok(FileTransferReport {
                source_key: req.entry.key,
                blake3: rhash,
                source_removed,
                destinations,
                ..Default::default()
            });
        }

        let sp = self
            .gate(false, &src_uri, self.src_limit(&*req.source))
            .acquire(fg);
        let opened = req.source.open_stream(&src_key)?;
        if let (Some(exp), Some(got)) = (&req.entry.etag, &opened.meta.etag)
            && exp != got
        {
            return Err(TransferError::EtagChanged(format!(
                "{src_key}: {exp} -> {got}"
            )));
        }
        let (mut reader, entry) = (opened.reader, merge_meta(&req.entry, opened.meta));
        let header_probed = req.transform.needs_header_probe_for(&src_key);
        let (hdr, cap) = match header_probed {
            true => {
                let (r, c) = self.read_header(&mut reader)?;
                (Some(r), Some(c))
            }
            false => (None, None),
        };
        let res = req
            .transform
            .resolve(&entry, cap.as_ref(), req.sequence, entry.blake3)?;
        let Some(init) = res else {
            return Ok(ignored_report(entry.key));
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
        let acq = |&i: &usize| {
            let d = &req.destinations[i];
            self.gate(true, d.uri(), d.concurrency()).acquire(fg)
        };
        let _dp: Vec<_> = order.iter().map(acq).collect();

        let (mut staged, mut recs) = (Vec::new(), Vec::new());
        for i in active {
            let d = &req.destinations[i];
            match d.open_staged(&hint) {
                Ok(s) => staged.push((i, s)),
                Err(e) => {
                    let o = fail_out(d.uri(), &init.path, e.is_retryable(), e.to_string());
                    recs.push(mk_rec(&src_uri, &entry, &o, None, att[i].saturating_add(1)));
                    outs[i] = Some(o);
                }
            }
        }
        if staged.is_empty() {
            self.save(recs, buf)?;
            return Ok(FileTransferReport {
                source_key: entry.key,
                header_probed,
                destinations: outs.into_iter().flatten().collect(),
                ..Default::default()
            });
        }

        let tee = MultiSink::new(TeeOptions {
            chunk_bytes: self.cfg.chunk_size,
            fanout: TeeFanout::Parallel,
            in_flight_chunks: self.cfg.in_flight_chunks,
            error_policy: TeeErrorPolicy::BestEffort,
        });
        let mut hasher = blake3::Hasher::new();
        let pump = {
            let mut refs: Vec<&mut dyn ByteSink> = Vec::with_capacity(staged.len());
            for (_, s) in &mut staged {
                refs.push(s.as_byte_sink());
            }
            let mut on_c = |c: &[u8]| {
                if c.len() >= RAYON_MIN {
                    self.cpu.install(|| hasher.update_rayon(c));
                } else {
                    hasher.update(c);
                }
                Ok(())
            };
            tee.pump_reader(
                hdr.as_ref(),
                &mut reader,
                &mut refs,
                &self.budget,
                Some(&mut on_c),
            )
        };
        drop((reader, sp));

        let digest = AssetId(hasher.finalize());
        let verified = pump.map_err(|e| img_err("stream", e)).and_then(|rep| {
            verify_stream(&src_key, &entry, rep.total_bytes, digest)?;
            let fk = if init.hash_pending {
                let r = req
                    .transform
                    .resolve(&entry, cap.as_ref(), req.sequence, Some(digest))?;
                r.map_or_else(|| init.path.clone(), |r| r.path)
            } else {
                init.path.clone()
            };
            Ok((rep, fk))
        });
        let (rep, fk) = match verified {
            Ok(v) => v,
            Err(e) => {
                for (i, s) in staged {
                    s.abort();
                    let u = req.destinations[i].uri();
                    let o = fail_out(u, &init.path, e.is_retryable(), e.to_string());
                    recs.push(mk_rec(&src_uri, &entry, &o, None, att[i].saturating_add(1)));
                }
                self.save(recs, buf)?;
                return Err(e);
            }
        };

        let errs: HashMap<_, _> = rep
            .sink_errors
            .into_iter()
            .map(|f| (f.index, f.error))
            .collect();
        let (col, total) = (req.transform.config().collision, rep.total_bytes);
        let fin = |(slot, (i, s)): (usize, (usize, Box<dyn StagedSink>))| {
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
            recs.push(mk_rec(
                &src_uri,
                &entry,
                &o,
                Some(digest),
                att[i].saturating_add(1),
            ));
            outs[i] = Some(o);
        }
        self.save(recs, buf)?;
        let destinations: Vec<_> = outs.into_iter().flatten().collect();
        let source_removed = maybe_remove(&req, &src_uri, &src_key, &destinations)?;
        Ok(FileTransferReport {
            source_key: entry.key,
            bytes_read: total,
            blake3: Some(digest),
            source_removed,
            ignored: false,
            header_probed,
            destinations,
            error: None,
        })
    }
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
    sink: Box<dyn StagedSink>,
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
    mode: TransferMode,
    d: &dyn DestEndpoint,
    e: &EntryMeta,
    r: &TransferRecord,
) -> Result<bool> {
    if mode != TransferMode::Move {
        return Ok(true);
    }
    let Some(dk) = &r.outcome.dest_key else {
        return Ok(false);
    };
    let Some(dm) = d.stat(dk)? else {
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
    req.source.remove(src_key)?;
    Ok(true)
}
fn matches_dest(src_uri: &EndpointUri, src_key: &RelPath, outs: &[DestTransferOutcome]) -> bool {
    let src_j = src_uri.join_key(src_key).ok();
    let file_of = |u: &EndpointUri, k: &RelPath| {
        (u.scheme() == EndpointScheme::File).then_some(())?;
        FileEndpoint::from_uri(u).ok()?.resolve_jailed(k).ok()
    };
    let src_p = file_of(src_uri, src_key);
    let src_c = src_p.as_ref().and_then(|p| std::fs::canonicalize(p).ok());
    for o in outs.iter().filter(|o| o.status.is_done()) {
        let Some(dk) = &o.dest_key else { return true };
        if let Ok(dj) = o.dest_uri.join_key(dk)
            && (src_j.as_deref() == Some(dj.as_str()) || src_uri.as_str() == dj)
        {
            return true;
        }
        if let (Some(sp), Some(dp)) = (&src_p, file_of(&o.dest_uri, dk)) {
            let dc = std::fs::canonicalize(&dp).ok();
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
fn ignored_report(source_key: String) -> FileTransferReport {
    FileTransferReport {
        source_key,
        ignored: true,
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
