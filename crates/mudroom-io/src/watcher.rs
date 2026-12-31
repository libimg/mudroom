use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{
    Receiver, RecvTimeoutError, SendTimeoutError, Sender, TrySendError, bounded,
};
use mudroom_core::{
    AssetId, EndpointScheme, EndpointUri, EntryFingerprint, EntryMeta, IngestFilterMode,
    LocationId, MultiSourceTransferReport, PathTransform, QueuedFilterCandidate, RelPath, Result,
    TransferError, TransferMode, WatchEvent, WatchEventKind, WatcherId, WatcherRunState,
    WatcherSpec, WatcherTriggerMode,
};
use notify::event::RemoveKind;
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher as _};
use serde::{Deserialize, Serialize};

use crate::{
    CancellationToken, DestEndpoint, FileEndpoint, ListingResult, MultiSourceInput,
    MultiSourceTransferRequest, SeenStore, SourceEndpoint, TransportEngine, io_err,
};

#[derive(Debug, Clone)]
pub struct PendingCandidate {
    pub entry: EntryMeta,
    pub fingerprint: EntryFingerprint,
    pub kind: WatchEventKind,
    pub last_changed: Instant,
}

/// Holds observed entries until `(size_bytes, mtime_ns, etag)` stays stable for `window`.
#[derive(Debug, Default)]
pub struct QuiescenceGate(BTreeMap<String, PendingCandidate>);
impl QuiescenceGate {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn observe(&mut self, entry: EntryMeta, kind: WatchEventKind, now: Instant) {
        let fp = entry.fingerprint();
        match self.0.get_mut(&entry.key) {
            Some(c) if c.fingerprint == fp => {}
            Some(c) => (c.entry, c.fingerprint, c.last_changed) = (entry, fp, now),
            None => {
                let k = entry.key.clone();
                let c = PendingCandidate {
                    entry,
                    fingerprint: fp,
                    kind,
                    last_changed: now,
                };
                self.0.insert(k, c);
            }
        }
    }
    pub fn drain_ready(&mut self, now: Instant, win: Duration) -> Vec<PendingCandidate> {
        let ready = |(_, c): &(&String, &PendingCandidate)| {
            now.saturating_duration_since(c.last_changed) >= win
        };
        let it = self.0.iter().filter(ready);
        let keys: Vec<_> = it.map(|(k, _)| k.clone()).collect();
        keys.into_iter().filter_map(|k| self.0.remove(&k)).collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WatchConfig {
    pub quiescence: Duration,
    pub poll_interval: Duration,
    pub check_interval: Duration,
    pub channel_capacity: usize,
    pub emit_initial: bool,
}
impl Default for WatchConfig {
    fn default() -> Self {
        Self {
            quiescence: Duration::from_millis(500),
            poll_interval: Duration::from_secs(2),
            check_interval: Duration::from_millis(50),
            channel_capacity: 256,
            emit_initial: true,
        }
    }
}

pub struct Watcher;
impl Watcher {
    pub fn start_local(
        src: Arc<FileEndpoint>,
        cfg: WatchConfig,
        st: SeenStore,
    ) -> Result<WatcherHandle> {
        let uri = SourceEndpoint::uri(&*src).clone();
        let (mut core, mut h, stop) = init_watch(uri, cfg, st)?;
        let (raw_tx, raw_rx) = bounded(1024);
        let rescan = Arc::new(AtomicBool::new(false));
        let rc = Arc::clone(&rescan);
        let cb = move |res| {
            if matches!(raw_tx.try_send(res), Err(TrySendError::Full(_))) {
                rc.store(true, Ordering::Release);
            }
        };
        let werr = |e| TransferError::Watcher(format!("notify: {e}"));
        let mut nw = RecommendedWatcher::new(cb, notify::Config::default()).map_err(werr)?;
        let mode = match src.root().is_dir() {
            true => RecursiveMode::Recursive,
            false => RecursiveMode::NonRecursive,
        };
        nw.watch(src.root(), mode).map_err(werr)?;
        if !cfg.emit_initial
            && let ListingResult::Entries { entries, .. } = src.list(None)?
        {
            core.seed(&entries);
        }
        let state = LocalState { core, src, rescan };
        let b = thread::Builder::new().name("mudroom-watch-local".into());
        let j = b.spawn(move || run_local(nw, raw_rx, state, cfg, stop));
        h.handle = Some(j.map_err(|e| io_err("spawn watcher", e))?);
        Ok(h)
    }
    pub fn start_remote(
        src: Arc<dyn SourceEndpoint>,
        cfg: WatchConfig,
        st: SeenStore,
    ) -> Result<WatcherHandle> {
        let (core, mut h, stop) = init_watch(src.uri().clone(), cfg, st)?;
        let b = thread::Builder::new().name("mudroom-watch-remote".into());
        let j = b.spawn(move || run_remote(src, cfg, core, stop));
        h.handle = Some(j.map_err(|e| io_err("spawn watcher", e))?);
        Ok(h)
    }
}

fn init_watch(
    uri: EndpointUri,
    cfg: WatchConfig,
    store: SeenStore,
) -> Result<(CoreState, WatcherHandle, CancellationToken)> {
    let bad = cfg.poll_interval.is_zero() || cfg.check_interval.is_zero();
    if bad || cfg.channel_capacity == 0 {
        return Err(TransferError::InvalidConfig("watch cfg must be > 0".into()));
    }
    let ((ev_tx, events), (err_tx, errors)) = (bounded(cfg.channel_capacity), bounded(32));
    let stop = CancellationToken::new();
    let core = CoreState {
        uri: uri.clone(),
        store: store.clone(),
        gate: QuiescenceGate::new(),
        emitted: HashMap::new(),
        ev_tx,
        err_tx,
    };
    let h = WatcherHandle {
        uri,
        store,
        events,
        errors,
        stop: stop.clone(),
        handle: None,
    };
    Ok((core, h, stop))
}

pub struct WatcherHandle {
    uri: EndpointUri,
    store: SeenStore,
    events: Receiver<WatchEvent>,
    errors: Receiver<TransferError>,
    stop: CancellationToken,
    handle: Option<JoinHandle<()>>,
}
impl WatcherHandle {
    pub const fn events(&self) -> &Receiver<WatchEvent> {
        &self.events
    }
    pub const fn errors(&self) -> &Receiver<TransferError> {
        &self.errors
    }
    pub fn mark_seen(&self, entry: &EntryMeta, blake3: Option<AssetId>) -> Result<()> {
        let mut e = entry.clone();
        e.blake3 = blake3.or(e.blake3);
        self.store.upsert_seen(&self.uri, &e)
    }
    pub fn mark_removed(&self, key: &str) -> Result<()> {
        self.store.remove_seen(&self.uri, key)
    }
    pub fn stop(self) {}
}
impl Drop for WatcherHandle {
    fn drop(&mut self) {
        self.stop.cancel();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

struct CoreState {
    uri: EndpointUri,
    store: SeenStore,
    gate: QuiescenceGate,
    emitted: HashMap<String, EntryFingerprint>,
    ev_tx: Sender<WatchEvent>,
    err_tx: Sender<TransferError>,
}
impl CoreState {
    fn err(&self, e: TransferError) {
        let _ = self.err_tx.try_send(e);
    }
    fn seed(&mut self, entries: &[EntryMeta]) {
        let it = entries.iter().map(|e| (e.key.clone(), e.fingerprint()));
        self.emitted.extend(it);
    }
    fn seen_matches(&self, e: &EntryMeta) -> bool {
        let s = self.store.get_seen(&self.uri, &e.key).ok().flatten();
        s.is_some_and(|s| s.fingerprint() == e.fingerprint())
    }
    fn observe(&mut self, e: EntryMeta, now: Instant) {
        let fp = e.fingerprint();
        if self.emitted.get(&e.key) == Some(&fp) {
            return drop(self.gate.0.remove(&e.key));
        }
        let kind = match self.store.get_seen(&self.uri, &e.key) {
            Ok(Some(s)) if s.fingerprint() == fp => return drop(self.gate.0.remove(&e.key)),
            Ok(Some(_)) => WatchEventKind::Modified,
            Ok(None) if self.emitted.contains_key(&e.key) => WatchEventKind::Modified,
            Ok(None) => WatchEventKind::Created,
            Err(e) => return self.err(e),
        };
        self.gate.observe(e, kind, now);
    }
    fn emit_removed(&self, key: String) {
        let _ = self.ev_tx.try_send(WatchEvent {
            source: self.uri.clone(),
            kind: WatchEventKind::Removed,
            entry: EntryMeta::new(key),
        });
    }
    fn remove_key(&mut self, key: &str) {
        self.gate.0.remove(key);
        let was_em = self.emitted.remove(key).is_some();
        let was_seen = self.store.get_seen(&self.uri, key).ok().flatten().is_some();
        if was_em || was_seen {
            self.emit_removed(key.to_owned());
        }
    }
    fn prune_absent(&mut self, present: &HashSet<String>, emit: bool) {
        self.gate.0.retain(|k, _| present.contains(k));
        if !emit {
            return;
        }
        let mut gone: HashSet<String> = self.emitted.keys().cloned().collect();
        if let Ok(seen) = self.store.list_seen(&self.uri) {
            gone.extend(seen.into_iter().map(|s| s.key));
        }
        for k in gone.into_iter().filter(|k| !present.contains(k)) {
            self.emitted.remove(&k);
            self.emit_removed(k);
        }
    }
    fn emit_ready(&mut self, now: Instant, win: Duration, stop: &CancellationToken) -> bool {
        for c in self.gate.drain_ready(now, win) {
            let key = c.entry.key.clone();
            let mut ev = WatchEvent {
                source: self.uri.clone(),
                kind: c.kind,
                entry: c.entry,
            };
            loop {
                if stop.is_cancelled() {
                    return false;
                }
                match self.ev_tx.send_timeout(ev, Duration::from_millis(50)) {
                    Ok(()) => break,
                    Err(SendTimeoutError::Timeout(r)) => ev = r,
                    Err(SendTimeoutError::Disconnected(_)) => return false,
                }
            }
            self.emitted.insert(key, c.fingerprint);
        }
        true
    }
}

struct LocalState {
    core: CoreState,
    src: Arc<FileEndpoint>,
    rescan: Arc<AtomicBool>,
}
impl LocalState {
    fn flag_rescan(&self) {
        self.rescan.store(true, Ordering::Release);
    }
    fn has_descendant(&self, key: &str) -> bool {
        if self.core.emitted.contains_key(key) {
            return false;
        }
        let p = format!("{key}/");
        let in_mem = self.core.gate.0.keys().any(|k| k.starts_with(&p))
            || self.core.emitted.keys().any(|k| k.starts_with(&p));
        if in_mem {
            return true;
        }
        let seen = self.core.store.list_seen(&self.core.uri);
        seen.is_ok_and(|v| v.iter().any(|e| e.key.starts_with(&p)))
    }
    fn on_raw(&mut self, res: notify::Result<notify::Event>) {
        match res {
            Ok(ev) => self.handle_event(ev),
            Err(e) => self.core.err(TransferError::Watcher(e.to_string())),
        }
    }
    fn handle_event(&mut self, ev: notify::Event) {
        if ev.need_rescan() || matches!(ev.kind, EventKind::Remove(RemoveKind::Folder)) {
            return self.flag_rescan();
        }
        if matches!(ev.kind, EventKind::Access(_)) {
            return;
        }
        let (now, rm) = (Instant::now(), matches!(ev.kind, EventKind::Remove(_)));
        let rm_file = matches!(ev.kind, EventKind::Remove(RemoveKind::File));
        for path in ev.paths {
            let Some(key) = self.src.rel_key_for_path(&path) else {
                if self.src.is_root(&path) {
                    self.flag_rescan();
                }
                continue;
            };
            match (!rm).then(|| std::fs::symlink_metadata(&path)) {
                Some(Ok(m)) if m.is_dir() => self.flag_rescan(),
                Some(Ok(m)) if m.is_file() => match SourceEndpoint::stat(&*self.src, &key) {
                    Ok(Some(e)) => self.core.observe(e, now),
                    Ok(None) => self.core.remove_key(key.as_str()),
                    Err(e) => self.core.err(e),
                },
                Some(Ok(_)) => {}
                Some(Err(e)) if e.kind() != std::io::ErrorKind::NotFound => {
                    self.core.err(io_err("stat watched", e));
                }
                None | Some(Err(_)) if !rm_file && self.has_descendant(key.as_str()) => {
                    self.flag_rescan();
                }
                None | Some(Err(_)) => self.core.remove_key(key.as_str()),
            }
        }
    }
    fn scan(&mut self, emit_removed: bool) {
        match self.src.list(None) {
            Ok(ListingResult::Entries { entries, .. }) => {
                let now = Instant::now();
                let present: HashSet<_> = entries.iter().map(|e| e.key.clone()).collect();
                for e in entries {
                    self.core.observe(e, now);
                }
                self.core.prune_absent(&present, emit_removed);
            }
            Ok(ListingResult::NotModified) => {}
            Err(e) => self.core.err(e),
        }
    }
}

fn run_local(
    _nw: RecommendedWatcher,
    rx: Receiver<notify::Result<notify::Event>>,
    mut st: LocalState,
    cfg: WatchConfig,
    stop: CancellationToken,
) {
    if cfg.emit_initial {
        st.scan(false);
    }
    while !stop.is_cancelled() {
        let wait = cfg.check_interval.max(if st.core.gate.is_empty() {
            Duration::from_millis(50)
        } else {
            Duration::ZERO
        });
        match rx.recv_timeout(wait) {
            Ok(r) => {
                st.on_raw(r);
                while let Ok(r) = rx.try_recv() {
                    st.on_raw(r);
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if st.rescan.swap(false, Ordering::AcqRel) {
            st.scan(true);
        }
        let now = Instant::now();
        let keys: Vec<_> = st.core.gate.0.keys().cloned().collect();
        for k in keys {
            if let Ok(rel) = RelPath::parse(&k) {
                match SourceEndpoint::stat(&*st.src, &rel) {
                    Ok(Some(e)) => st.core.observe(e, now),
                    Ok(None) => drop(st.core.gate.0.remove(&k)),
                    Err(e) => st.core.err(e),
                }
            }
        }
        if !st.core.emit_ready(now, cfg.quiescence, &stop) {
            break;
        }
    }
}

fn run_remote(
    src: Arc<dyn SourceEndpoint>,
    cfg: WatchConfig,
    mut core: CoreState,
    stop: CancellationToken,
) {
    let mut saved = core.store.get_source_etag(&core.uri).ok().flatten();
    let (mut cur_etag, mut snap, mut first) = (saved.clone(), Vec::new(), true);
    while !stop.is_cancelled() {
        let (res, now, mut ok) = (src.list(cur_etag.as_deref()), Instant::now(), false);
        match res {
            Ok(ListingResult::NotModified) => (ok, first) = (true, false),
            Ok(ListingResult::Entries { entries, etag }) => {
                (ok, cur_etag) = (true, etag);
                let present: HashSet<_> = entries.iter().map(|e| e.key.clone()).collect();
                if first && !cfg.emit_initial {
                    core.seed(&entries);
                } else {
                    for e in &entries {
                        core.observe(e.clone(), now);
                    }
                }
                core.prune_absent(&present, !first || cfg.emit_initial);
                (snap, first) = (entries, false);
            }
            Err(e) => core.err(e),
        }
        if ok && !core.emit_ready(now, cfg.quiescence, &stop) {
            return;
        }
        if core.gate.is_empty()
            && cur_etag != saved
            && !snap.is_empty()
            && snap.iter().all(|e| core.seen_matches(e))
            && core
                .store
                .set_source_etag(&core.uri, cur_etag.as_deref())
                .is_ok()
        {
            saved.clone_from(&cur_etag);
        }
        stop.wait_timeout(cfg.poll_interval);
    }
}

/// Resolved runtime source endpoint for executing a persisted [`WatcherSpec`].
#[derive(Clone)]
pub struct WatcherSourceInput {
    pub location_id: LocationId,
    pub subpath: Option<RelPath>,
    pub online: bool,
    pub endpoint: Option<Arc<dyn SourceEndpoint>>,
}

/// Resolved runtime destination endpoint for executing a persisted [`WatcherSpec`].
#[derive(Clone)]
pub struct WatcherDestInput {
    pub location_id: LocationId,
    pub uri: EndpointUri,
    pub online: bool,
    pub endpoint: Option<Arc<dyn DestEndpoint>>,
}

/// Returns `true` if `uri` is currently available as a destination path (`file://` checks
/// whether the root directory exists on disk without creating an unmounted stub directory;
/// non-file schemes return `true` here unless marked offline by a caller probe).
pub fn is_dest_path_available(uri: &EndpointUri) -> bool {
    if uri.scheme() == EndpointScheme::File {
        return uri
            .file_path_str()
            .is_ok_and(|p| std::path::Path::new(&p).is_dir());
    }
    true
}

/// Output of evaluating or running a persisted [`WatcherSpec`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatcherIngestResult {
    pub watcher_id: WatcherId,
    pub run_state: WatcherRunState,
    pub queued_for_filter: Vec<QueuedFilterCandidate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transfer_report: Option<MultiSourceTransferReport>,
    pub seen_skipped: usize,
    pub errors: Vec<String>,
}

/// Tracks mount-epoch state for `WatcherTriggerMode::OnMount` (both sources and destinations)
/// so an already-mounted card does not re-trigger in a loop, while a newly-mounted destination
/// triggers catch-up replication of pending/unreplicated files.
#[derive(Debug, Default, Clone)]
pub struct WatcherMountTracker {
    latched_online: HashSet<(WatcherId, LocationId)>,
    latched_dest_online: HashSet<(WatcherId, LocationId)>,
}

impl WatcherMountTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_latched(&self, watcher_id: &WatcherId, location_id: &LocationId) -> bool {
        self.latched_online
            .contains(&(watcher_id.clone(), location_id.clone()))
    }

    pub fn is_dest_latched(&self, watcher_id: &WatcherId, location_id: &LocationId) -> bool {
        self.latched_dest_online
            .contains(&(watcher_id.clone(), location_id.clone()))
    }

    /// Updates mount state for `(watcher_id, location_id)` and returns `true` only when
    /// transitioning into `online = true` for this mount epoch.
    pub fn observe_mount(
        &mut self,
        watcher_id: &WatcherId,
        location_id: &LocationId,
        online: bool,
    ) -> bool {
        let key = (watcher_id.clone(), location_id.clone());
        if online {
            self.latched_online.insert(key)
        } else {
            self.latched_online.remove(&key);
            false
        }
    }

    /// Updates destination mount state for `(watcher_id, location_id)` and returns `true` only
    /// when transitioning into `online = true` for this mount epoch.
    pub fn observe_dest_mount(
        &mut self,
        watcher_id: &WatcherId,
        location_id: &LocationId,
        online: bool,
    ) -> bool {
        let key = (watcher_id.clone(), location_id.clone());
        if online {
            self.latched_dest_online.insert(key)
        } else {
            self.latched_dest_online.remove(&key);
            false
        }
    }

    pub fn unlatch(&mut self, watcher_id: &WatcherId, location_id: &LocationId) {
        self.latched_online
            .remove(&(watcher_id.clone(), location_id.clone()));
    }

    pub fn unlatch_dest(&mut self, watcher_id: &WatcherId, location_id: &LocationId) {
        self.latched_dest_online
            .remove(&(watcher_id.clone(), location_id.clone()));
    }
}

fn entry_matches_subpath(key: &str, subpath: Option<&RelPath>) -> bool {
    let Some(sub) = subpath else {
        return true;
    };
    let sub_str = sub.as_str();
    key == sub_str || key.starts_with(&format!("{sub_str}/"))
}

fn send_cancellable<T>(tx: &crossbeam_channel::Sender<T>, mut val: T, stop: &CancellationToken) {
    while !stop.is_cancelled() {
        match tx.send_timeout(val, Duration::from_millis(25)) {
            Ok(()) | Err(crossbeam_channel::SendTimeoutError::Disconnected(_)) => break,
            Err(crossbeam_channel::SendTimeoutError::Timeout(v)) => val = v,
        }
    }
}

fn entry_needs_dest_catchup(
    seen: &SeenStore,
    src_uri: &EndpointUri,
    entry: &EntryMeta,
    online_dests: &[Arc<dyn DestEndpoint>],
) -> Result<bool> {
    if online_dests.is_empty() {
        return Ok(false);
    }
    let recs = seen.list_transfers_for_source(src_uri, &entry.key)?;
    if recs.is_empty() {
        // Never transferred to any destination (e.g. seeded under `emit_initial = false`).
        return Ok(false);
    }
    for d in online_dests {
        let ok = recs
            .iter()
            .any(|r| &r.outcome.dest_uri == d.uri() && r.is_completed_for(entry));
        if !ok {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Executes one evaluation sweep of a persisted [`WatcherSpec`] against its resolved sources
/// and destinations, returning either queued `I/O -> Cull` filter candidates (`QueueHumanFilter`)
/// or executing `M -> N` deduplicated ingest (`Immediate`).
pub fn run_watcher_spec_once(
    spec: &WatcherSpec,
    sources: &[WatcherSourceInput],
    destinations: &[Arc<dyn DestEndpoint>],
    engine: &TransportEngine,
    seen: &SeenStore,
    mount_tracker: Option<&mut WatcherMountTracker>,
) -> Result<WatcherIngestResult> {
    let dest_inputs: Vec<WatcherDestInput> = destinations
        .iter()
        .enumerate()
        .map(|(idx, d)| {
            let lid = spec
                .dest_location_ids
                .get(idx)
                .cloned()
                .unwrap_or_else(|| LocationId::from_uri(d.uri()));
            WatcherDestInput {
                location_id: lid,
                uri: d.uri().clone(),
                online: true,
                endpoint: Some(Arc::clone(d)),
            }
        })
        .collect();
    run_watcher_spec_with_dests(spec, sources, &dest_inputs, engine, seen, mount_tracker)
}

/// Executes one evaluation sweep of a persisted [`WatcherSpec`] with explicit destination
/// availability ([`WatcherDestInput`]), supporting destination-mount catch-up sync and preventing
/// `Move` source removal while any destination is offline.
pub fn run_watcher_spec_with_dests(
    spec: &WatcherSpec,
    sources: &[WatcherSourceInput],
    dest_inputs: &[WatcherDestInput],
    engine: &TransportEngine,
    seen: &SeenStore,
    mut mount_tracker: Option<&mut WatcherMountTracker>,
) -> Result<WatcherIngestResult> {
    if !spec.enabled {
        return Ok(WatcherIngestResult {
            watcher_id: spec.id.clone(),
            run_state: WatcherRunState::Paused,
            queued_for_filter: Vec::new(),
            transfer_report: None,
            seen_skipped: 0,
            errors: Vec::new(),
        });
    }

    let tx = Arc::new(PathTransform::compile(spec.path_transform.clone())?);
    let mut online_dests = Vec::new();
    let mut any_dest_offline = false;
    let mut dest_transitioned = false;
    for d in dest_inputs {
        let is_online = d.online && d.endpoint.is_some();
        if spec.trigger_mode == WatcherTriggerMode::OnMount
            && let Some(tr) = mount_tracker.as_deref_mut()
            && tr.observe_dest_mount(&spec.id, &d.location_id, is_online)
        {
            dest_transitioned = true;
        }
        if let Some(ref ep) = d.endpoint
            && d.online
        {
            online_dests.push(Arc::clone(ep));
        } else {
            any_dest_offline = true;
        }
    }

    let mut online_sources = Vec::new();
    let mut triggered_sources = Vec::new();
    let mut errors = Vec::new();

    for src in sources {
        let is_online = src.online && src.endpoint.is_some();
        if spec.trigger_mode == WatcherTriggerMode::OnMount {
            let transitioned = match mount_tracker.as_deref_mut() {
                Some(tr) => tr.observe_mount(&spec.id, &src.location_id, is_online),
                None => is_online,
            };
            if is_online {
                online_sources.push(src);
                if transitioned || dest_transitioned {
                    triggered_sources.push(src);
                }
            }
        } else if is_online {
            online_sources.push(src);
            triggered_sources.push(src);
        }
    }

    if online_sources.is_empty()
        || (spec.filter_mode == IngestFilterMode::Immediate && online_dests.is_empty())
    {
        return Ok(WatcherIngestResult {
            watcher_id: spec.id.clone(),
            run_state: WatcherRunState::WaitingForLocation,
            queued_for_filter: Vec::new(),
            transfer_report: None,
            seen_skipped: 0,
            errors,
        });
    }

    if triggered_sources.is_empty() {
        return Ok(WatcherIngestResult {
            watcher_id: spec.id.clone(),
            run_state: WatcherRunState::Active,
            queued_for_filter: Vec::new(),
            transfer_report: None,
            seen_skipped: 0,
            errors,
        });
    }

    let mut seen_skipped = 0usize;
    let mut queued_for_filter = Vec::new();
    let mut immediate_inputs = Vec::new();
    let mut triggered_uri_locs: Vec<(EndpointUri, LocationId)> = Vec::new();

    for src in triggered_sources {
        let Some(ref ep) = src.endpoint else {
            continue;
        };
        let uri = ep.uri();
        let entries = match ep.list(None) {
            Ok(ListingResult::Entries { entries, .. }) => entries,
            Ok(ListingResult::NotModified) => Vec::new(),
            Err(e) => {
                if spec.trigger_mode == WatcherTriggerMode::OnMount
                    && let Some(tr) = mount_tracker.as_deref_mut()
                {
                    tr.unlatch(&spec.id, &src.location_id);
                }
                errors.push(format!("{uri}: {e}"));
                continue;
            }
        };

        let existing_seen = seen.list_seen(uri)?;
        let seen_map: HashMap<String, EntryMeta> = existing_seen
            .into_iter()
            .map(|e| (e.key.clone(), e))
            .collect();
        let initial_unseeded =
            !spec.emit_initial && !seen.is_watcher_seeded(spec.id.as_str(), uri)?;
        let mut to_transfer = Vec::new();

        for entry in entries {
            if !entry_matches_subpath(&entry.key, src.subpath.as_ref()) {
                continue;
            }
            if let Ok(rel) = RelPath::parse(&entry.key)
                && tx.is_ignored(&rel)
            {
                continue;
            }
            if initial_unseeded {
                seen.upsert_seen(uri, &entry)?;
                seen_skipped += 1;
                continue;
            }
            if let Some(prev) = seen_map.get(&entry.key)
                && prev.fingerprint() == entry.fingerprint()
            {
                let catchup = spec.filter_mode == IngestFilterMode::Immediate
                    && entry_needs_dest_catchup(seen, uri, &entry, &online_dests)?;
                if !catchup {
                    seen_skipped += 1;
                    continue;
                }
            }
            match spec.filter_mode {
                IngestFilterMode::QueueHumanFilter => {
                    queued_for_filter.push(QueuedFilterCandidate {
                        location_id: Some(src.location_id.clone()),
                        source_uri: uri.clone(),
                        entry,
                        watcher_id: Some(spec.id.clone()),
                    });
                }
                IngestFilterMode::Immediate => {
                    to_transfer.push(entry);
                }
            }
        }
        if initial_unseeded {
            seen.mark_watcher_seeded(spec.id.as_str(), uri)?;
        }

        if !to_transfer.is_empty() {
            triggered_uri_locs.push((uri.clone(), src.location_id.clone()));
            immediate_inputs.push(MultiSourceInput {
                source: Arc::clone(ep),
                entries: Some(to_transfer),
            });
        }
    }

    match spec.filter_mode {
        IngestFilterMode::QueueHumanFilter => {
            let run_state = if !errors.is_empty() && queued_for_filter.is_empty() {
                WatcherRunState::Error {
                    message: errors.join("; "),
                }
            } else if queued_for_filter.is_empty() {
                WatcherRunState::Active
            } else {
                WatcherRunState::AwaitingFilter
            };
            Ok(WatcherIngestResult {
                watcher_id: spec.id.clone(),
                run_state,
                queued_for_filter,
                transfer_report: None,
                seen_skipped,
                errors,
            })
        }
        IngestFilterMode::Immediate => {
            if immediate_inputs.is_empty() {
                let run_state = if errors.is_empty() {
                    WatcherRunState::Active
                } else {
                    WatcherRunState::Error {
                        message: errors.join("; "),
                    }
                };
                return Ok(WatcherIngestResult {
                    watcher_id: spec.id.clone(),
                    run_state,
                    queued_for_filter: Vec::new(),
                    transfer_report: None,
                    seen_skipped,
                    errors,
                });
            }
            // Safety invariant: never delete source files in Move mode while any destination is offline.
            let effective_mode = if any_dest_offline && spec.mode == TransferMode::Move {
                TransferMode::Copy
            } else {
                spec.mode
            };
            let report = match engine.transfer_multi_source(MultiSourceTransferRequest {
                sources: immediate_inputs.clone(),
                destinations: online_dests,
                transform: tx,
                mode: effective_mode,
                resume: true,
            }) {
                Ok(rep) => rep,
                Err(e) => {
                    if spec.trigger_mode == WatcherTriggerMode::OnMount
                        && let Some(tr) = mount_tracker.as_deref_mut()
                    {
                        for (_, loc_id) in &triggered_uri_locs {
                            tr.unlatch(&spec.id, loc_id);
                        }
                    }
                    return Err(e);
                }
            };
            for f in &report.files {
                if f.is_ok()
                    && !f.ignored
                    && let Some(inp) = immediate_inputs
                        .iter()
                        .find(|i| i.source.uri() == &f.source_uri)
                    && let Some(entries) = &inp.entries
                    && let Some(orig) = entries.iter().find(|e| e.key == f.source_key)
                {
                    let mut rec = orig.clone();
                    rec.blake3 = f.blake3.or(rec.blake3);
                    seen.upsert_seen(&f.source_uri, &rec)?;
                } else if !f.is_ok()
                    && spec.trigger_mode == WatcherTriggerMode::OnMount
                    && let Some(tr) = mount_tracker.as_deref_mut()
                {
                    for (u, loc_id) in &triggered_uri_locs {
                        if u == &f.source_uri {
                            tr.unlatch(&spec.id, loc_id);
                        }
                    }
                }
            }
            let run_state = if report.files_failed > 0 || !errors.is_empty() {
                let mut msg = Vec::new();
                if report.files_failed > 0 {
                    msg.push(format!("{} transfer(s) failed", report.files_failed));
                }
                if !errors.is_empty() {
                    msg.push(errors.join("; "));
                }
                WatcherRunState::Error {
                    message: msg.join("; "),
                }
            } else {
                WatcherRunState::Active
            };
            Ok(WatcherIngestResult {
                watcher_id: spec.id.clone(),
                run_state,
                queued_for_filter: Vec::new(),
                transfer_report: Some(report),
                seen_skipped,
                errors,
            })
        }
    }
}

/// Live continuous runtime handle for a persisted [`WatcherSpec`], supporting `QueueHumanFilter`
/// handoff into `I/O -> Cull` as well as `Immediate` transfers.
pub struct PersistedWatcherHandle {
    watcher_id: WatcherId,
    queued_rx: Receiver<QueuedFilterCandidate>,
    results_rx: Receiver<WatcherIngestResult>,
    errors_rx: Receiver<TransferError>,
    stop: CancellationToken,
    joins: Vec<JoinHandle<()>>,
    inner_handles: Vec<WatcherHandle>,
}

impl PersistedWatcherHandle {
    pub const fn watcher_id(&self) -> &WatcherId {
        &self.watcher_id
    }

    pub const fn queued_candidates(&self) -> &Receiver<QueuedFilterCandidate> {
        &self.queued_rx
    }

    pub const fn results(&self) -> &Receiver<WatcherIngestResult> {
        &self.results_rx
    }

    pub const fn errors(&self) -> &Receiver<TransferError> {
        &self.errors_rx
    }

    pub fn stop(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.stop.cancel();
        self.inner_handles.clear();
        for j in self.joins.drain(..) {
            let _ = j.join();
        }
    }
}

impl Drop for PersistedWatcherHandle {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

fn dest_input_available(d: &WatcherDestInput) -> bool {
    if d.uri.scheme() == EndpointScheme::File {
        return is_dest_path_available(&d.uri);
    }
    d.online && d.endpoint.is_some()
}

fn resolve_live_dests(
    dest_inputs: &[WatcherDestInput],
) -> (Vec<WatcherDestInput>, Vec<Arc<dyn DestEndpoint>>, bool) {
    let mut resolved = Vec::with_capacity(dest_inputs.len());
    let mut active = Vec::new();
    let mut any_offline = false;
    for d in dest_inputs {
        let avail = dest_input_available(d);
        let ep = if avail {
            d.endpoint.clone().or_else(|| {
                (d.uri.scheme() == EndpointScheme::File)
                    .then(|| {
                        FileEndpoint::from_uri(&d.uri)
                            .ok()
                            .map(|f| Arc::new(f) as Arc<dyn DestEndpoint>)
                    })
                    .flatten()
            })
        } else {
            None
        };
        let online = avail && ep.is_some();
        if let Some(ref e) = ep {
            active.push(Arc::clone(e));
        } else {
            any_offline = true;
        }
        resolved.push(WatcherDestInput {
            location_id: d.location_id.clone(),
            uri: d.uri.clone(),
            online,
            endpoint: ep,
        });
    }
    (resolved, active, any_offline)
}

impl Watcher {
    /// Starts a live continuous runtime for a persisted [`WatcherSpec`].
    pub fn start_from_spec(
        spec: &WatcherSpec,
        sources: &[WatcherSourceInput],
        destinations: Vec<Arc<dyn DestEndpoint>>,
        engine: Arc<TransportEngine>,
        seen: SeenStore,
    ) -> Result<PersistedWatcherHandle> {
        let dest_inputs: Vec<WatcherDestInput> = destinations
            .into_iter()
            .enumerate()
            .map(|(idx, d)| {
                let lid = spec
                    .dest_location_ids
                    .get(idx)
                    .cloned()
                    .unwrap_or_else(|| LocationId::from_uri(d.uri()));
                let uri = d.uri().clone();
                let online = is_dest_path_available(&uri);
                WatcherDestInput {
                    location_id: lid,
                    uri,
                    online,
                    endpoint: Some(d),
                }
            })
            .collect();
        Self::start_from_spec_with_dests(spec, sources, &dest_inputs, engine, seen)
    }

    /// Starts a live continuous runtime for a persisted [`WatcherSpec`] with explicit
    /// destination inputs, automatically detecting offline-to-online destination path transitions
    /// and running catch-up syncs without creating stub directories on unmounted `file://` targets.
    pub fn start_from_spec_with_dests(
        spec: &WatcherSpec,
        sources: &[WatcherSourceInput],
        dest_inputs: &[WatcherDestInput],
        engine: Arc<TransportEngine>,
        seen: SeenStore,
    ) -> Result<PersistedWatcherHandle> {
        let tx = Arc::new(PathTransform::compile(spec.path_transform.clone())?);
        let wcfg = WatchConfig {
            quiescence: Duration::from_millis(spec.quiescence_ms.max(10)),
            poll_interval: Duration::from_millis(spec.poll_interval_ms.max(50)),
            check_interval: Duration::from_millis(25),
            channel_capacity: 256,
            emit_initial: spec.emit_initial,
        };
        let (queued_tx, queued_rx) = bounded(512);
        let (results_tx, results_rx) = bounded(128);
        let (errors_tx, errors_rx) = bounded(64);
        let stop = CancellationToken::new();
        let mut joins = Vec::new();
        let mut inner_handles = Vec::new();
        let dests_shared: Arc<[WatcherDestInput]> = Arc::from(dest_inputs.to_vec());

        if spec.enabled {
            for src in sources {
                if !src.online {
                    continue;
                }
                let Some(ref ep) = src.endpoint else {
                    continue;
                };
                if !spec.emit_initial && !seen.is_watcher_seeded(spec.id.as_str(), ep.uri())? {
                    match ep.list(None) {
                        Ok(ListingResult::Entries { entries, .. }) => {
                            for entry in entries {
                                if !entry_matches_subpath(&entry.key, src.subpath.as_ref()) {
                                    continue;
                                }
                                if let Ok(rel) = RelPath::parse(&entry.key)
                                    && tx.is_ignored(&rel)
                                {
                                    continue;
                                }
                                seen.upsert_seen(ep.uri(), &entry)?;
                            }
                            seen.mark_watcher_seeded(spec.id.as_str(), ep.uri())?;
                        }
                        Ok(ListingResult::NotModified) => {
                            seen.mark_watcher_seeded(spec.id.as_str(), ep.uri())?;
                        }
                        Err(e) => {
                            let _ = errors_tx.try_send(e);
                        }
                    }
                }
                let handle = if ep.uri().scheme() == EndpointScheme::File {
                    let fe = Arc::new(FileEndpoint::from_uri(ep.uri())?);
                    Watcher::start_local(fe, wcfg, seen.clone())?
                } else {
                    Watcher::start_remote(Arc::clone(ep), wcfg, seen.clone())?
                };
                let ev_rx = handle.events().clone();
                let err_rx = handle.errors().clone();
                inner_handles.push(handle);

                let stop_c = stop.clone();
                let spec_c = spec.clone();
                let loc_id = src.location_id.clone();
                let subpath = src.subpath.clone();
                let ep_c = Arc::clone(ep);
                let dests_c = Arc::clone(&dests_shared);
                let eng_c = Arc::clone(&engine);
                let seen_c = seen.clone();
                let tx_c = Arc::clone(&tx);
                let qtx = queued_tx.clone();
                let rtx = results_tx.clone();
                let etx = errors_tx.clone();

                let j = thread::Builder::new()
                    .name(format!("mudroom-spec-watch-{}", spec.id))
                    .spawn(move || {
                        while !stop_c.is_cancelled() {
                            while let Ok(e) = err_rx.try_recv() {
                                let _ = etx.try_send(e);
                            }
                            match ev_rx.recv_timeout(Duration::from_millis(50)) {
                                Ok(ev) => {
                                    if ev.kind == WatchEventKind::Removed {
                                        let _ = seen_c.remove_seen(&ev.source, &ev.entry.key);
                                        continue;
                                    }
                                    if !entry_matches_subpath(&ev.entry.key, subpath.as_ref()) {
                                        continue;
                                    }
                                    if let Ok(rel) = RelPath::parse(&ev.entry.key)
                                        && tx_c.is_ignored(&rel)
                                    {
                                        continue;
                                    }
                                    match spec_c.filter_mode {
                                        IngestFilterMode::QueueHumanFilter => {
                                            let cand = QueuedFilterCandidate {
                                                location_id: Some(loc_id.clone()),
                                                source_uri: ev.source,
                                                entry: ev.entry,
                                                watcher_id: Some(spec_c.id.clone()),
                                            };
                                            send_cancellable(&qtx, cand.clone(), &stop_c);
                                            let _ = rtx.try_send(WatcherIngestResult {
                                                watcher_id: spec_c.id.clone(),
                                                run_state: WatcherRunState::AwaitingFilter,
                                                queued_for_filter: vec![cand],
                                                transfer_report: None,
                                                seen_skipped: 0,
                                                errors: Vec::new(),
                                            });
                                        }
                                        IngestFilterMode::Immediate => {
                                            let (_, active_dests, any_offline) =
                                                resolve_live_dests(&dests_c);
                                            if active_dests.is_empty() {
                                                send_cancellable(
                                                    &rtx,
                                                    WatcherIngestResult {
                                                        watcher_id: spec_c.id.clone(),
                                                        run_state:
                                                            WatcherRunState::WaitingForLocation,
                                                        queued_for_filter: Vec::new(),
                                                        transfer_report: None,
                                                        seen_skipped: 0,
                                                        errors: Vec::new(),
                                                    },
                                                    &stop_c,
                                                );
                                                continue;
                                            }
                                            let eff_mode = if any_offline
                                                && spec_c.mode == TransferMode::Move
                                            {
                                                TransferMode::Copy
                                            } else {
                                                spec_c.mode
                                            };
                                            let res = eng_c.transfer_multi_source(
                                                MultiSourceTransferRequest {
                                                    sources: vec![MultiSourceInput {
                                                        source: Arc::clone(&ep_c),
                                                        entries: Some(vec![ev.entry.clone()]),
                                                    }],
                                                    destinations: active_dests,
                                                    transform: Arc::clone(&tx_c),
                                                    mode: eff_mode,
                                                    resume: true,
                                                },
                                            );
                                            match res {
                                                Ok(rep) => {
                                                    if rep.files_failed == 0 {
                                                        let mut e = ev.entry;
                                                        e.blake3 = rep
                                                            .files
                                                            .first()
                                                            .and_then(|f| f.blake3)
                                                            .or(e.blake3);
                                                        let _ = seen_c.upsert_seen(&ev.source, &e);
                                                    }
                                                    let run_state = if rep.files_failed > 0 {
                                                        WatcherRunState::Error {
                                                            message: format!(
                                                                "{} transfer(s) failed",
                                                                rep.files_failed
                                                            ),
                                                        }
                                                    } else {
                                                        WatcherRunState::Active
                                                    };
                                                    send_cancellable(
                                                        &rtx,
                                                        WatcherIngestResult {
                                                            watcher_id: spec_c.id.clone(),
                                                            run_state,
                                                            queued_for_filter: Vec::new(),
                                                            transfer_report: Some(rep),
                                                            seen_skipped: 0,
                                                            errors: Vec::new(),
                                                        },
                                                        &stop_c,
                                                    );
                                                }
                                                Err(err) => {
                                                    send_cancellable(&etx, err, &stop_c);
                                                }
                                            }
                                        }
                                    }
                                }
                                Err(RecvTimeoutError::Timeout) => {}
                                Err(RecvTimeoutError::Disconnected) => break,
                            }
                        }
                    })
                    .map_err(|e| io_err("spawn persisted watcher", e))?;
                joins.push(j);
            }

            if spec.filter_mode == IngestFilterMode::Immediate && !dests_shared.is_empty() {
                let stop_m = stop.clone();
                let spec_m = spec.clone();
                let srcs_m = sources.to_vec();
                let dests_m = Arc::clone(&dests_shared);
                let eng_m = Arc::clone(&engine);
                let seen_m = seen.clone();
                let rtx_m = results_tx.clone();
                let etx_m = errors_tx.clone();
                let poll = wcfg.poll_interval;
                let mut tracker = WatcherMountTracker::new();
                for s in &srcs_m {
                    tracker.observe_mount(
                        &spec_m.id,
                        &s.location_id,
                        s.online && s.endpoint.is_some(),
                    );
                }
                let (init_dests, _, _) = resolve_live_dests(&dests_m);
                for d in &init_dests {
                    tracker.observe_dest_mount(&spec_m.id, &d.location_id, d.online);
                }

                let mj = thread::Builder::new()
                    .name(format!("mudroom-dest-watch-{}", spec.id))
                    .spawn(move || {
                        while !stop_m.wait_timeout(poll) {
                            let (live_dests, _, _) = resolve_live_dests(&dests_m);
                            let dest_became_online = live_dests.iter().any(|d| {
                                d.online && !tracker.is_dest_latched(&spec_m.id, &d.location_id)
                            });
                            if !dest_became_online {
                                for d in &live_dests {
                                    tracker.observe_dest_mount(
                                        &spec_m.id,
                                        &d.location_id,
                                        d.online,
                                    );
                                }
                                continue;
                            }
                            match run_watcher_spec_with_dests(
                                &spec_m,
                                &srcs_m,
                                &live_dests,
                                &eng_m,
                                &seen_m,
                                Some(&mut tracker),
                            ) {
                                Ok(res) => {
                                    let failed = res
                                        .transfer_report
                                        .as_ref()
                                        .is_some_and(|r| r.files_failed > 0);
                                    if res.errors.is_empty() && !failed {
                                        for d in &live_dests {
                                            tracker.observe_dest_mount(
                                                &spec_m.id,
                                                &d.location_id,
                                                d.online,
                                            );
                                        }
                                    }
                                    if res.transfer_report.is_some() {
                                        send_cancellable(&rtx_m, res, &stop_m);
                                    }
                                }
                                Err(err) => {
                                    send_cancellable(&etx_m, err, &stop_m);
                                }
                            }
                        }
                    })
                    .map_err(|e| io_err("spawn dest availability watcher", e))?;
                joins.push(mj);
            }
        }

        Ok(PersistedWatcherHandle {
            watcher_id: spec.id.clone(),
            queued_rx,
            results_rx,
            errors_rx,
            stop,
            joins,
            inner_handles,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quiescence_gate_resets_on_growth() {
        let mut gate = QuiescenceGate::new();
        let (t0, win) = (Instant::now(), Duration::from_millis(200));
        let mut e = EntryMeta {
            key: "photo.dng".into(),
            size_bytes: Some(100_000),
            mtime_ns: Some(1),
            ..Default::default()
        };
        gate.observe(e.clone(), WatchEventKind::Created, t0);
        assert!(
            gate.drain_ready(t0 + Duration::from_millis(150), win)
                .is_empty()
        );

        e.size_bytes = Some(500_000);
        e.mtime_ns = Some(2);
        gate.observe(
            e.clone(),
            WatchEventKind::Created,
            t0 + Duration::from_millis(150),
        );
        assert!(
            gate.drain_ready(t0 + Duration::from_millis(300), win)
                .is_empty()
        );

        gate.observe(e, WatchEventKind::Created, t0 + Duration::from_millis(250));
        let ready = gate.drain_ready(t0 + Duration::from_millis(350), win);
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].entry.size_bytes, Some(500_000));
    }

    #[test]
    fn need_rescan_canonical_root_and_dir_removal_flag_rescan() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real");
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("a.jpg"), b"hello").unwrap();

        #[cfg(unix)]
        let watch_root = {
            let link = tmp.path().join("link");
            std::os::unix::fs::symlink(&real, &link).unwrap();
            link
        };
        #[cfg(not(unix))]
        let watch_root = real.clone();

        let src = Arc::new(FileEndpoint::from_path(&watch_root).unwrap());
        let canon_file = std::fs::canonicalize(&real).unwrap().join("a.jpg");
        assert_eq!(
            src.rel_key_for_path(&canon_file),
            Some(RelPath::parse("a.jpg").unwrap())
        );

        let store = SeenStore::open_in_memory().unwrap();
        let uri = SourceEndpoint::uri(&*src).clone();
        let (mut core, _h, _stop) = init_watch(uri, WatchConfig::default(), store).unwrap();
        core.emitted
            .insert("sub/nested.jpg".into(), (Some(5), None, None));
        let rescan = Arc::new(AtomicBool::new(false));
        let mut st = LocalState {
            core,
            src,
            rescan: Arc::clone(&rescan),
        };

        let ev = notify::Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan);
        st.handle_event(ev);
        assert!(rescan.swap(false, Ordering::AcqRel));

        // Explicit RemoveKind::Folder triggers rescan.
        st.handle_event(notify::Event::new(EventKind::Remove(RemoveKind::Folder)));
        assert!(rescan.swap(false, Ordering::AcqRel));

        // Generic Remove(Any) on a directory with a known descendant triggers rescan.
        let dir_rm =
            notify::Event::new(EventKind::Remove(RemoveKind::Any)).add_path(watch_root.join("sub"));
        st.handle_event(dir_rm);
        assert!(rescan.swap(false, Ordering::AcqRel));
    }
}
