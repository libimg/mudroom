use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{
    Receiver, RecvTimeoutError, SendTimeoutError, Sender, TrySendError, bounded,
};
use mudroom_core::{
    AssetId, EndpointUri, EntryFingerprint, EntryMeta, RelPath, Result, TransferError, WatchEvent,
    WatchEventKind,
};
use notify::event::RemoveKind;
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher as _};

use crate::{FileEndpoint, ListingResult, SeenStore, SourceEndpoint, io_err};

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
        let mut keys = Vec::new();
        for (k, c) in &self.0 {
            if now.saturating_duration_since(c.last_changed) >= win {
                keys.push(k.clone());
            }
        }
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
) -> Result<(CoreState, WatcherHandle, Arc<AtomicBool>)> {
    let bad = cfg.poll_interval.is_zero() || cfg.check_interval.is_zero();
    if bad || cfg.channel_capacity == 0 {
        return Err(TransferError::InvalidConfig("watch cfg must be > 0".into()));
    }
    let ((ev_tx, events), (err_tx, errors)) = (bounded(cfg.channel_capacity), bounded(32));
    let stop = Arc::new(AtomicBool::new(false));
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
        stop: Arc::clone(&stop),
        handle: None,
    };
    Ok((core, h, stop))
}

pub struct WatcherHandle {
    uri: EndpointUri,
    store: SeenStore,
    events: Receiver<WatchEvent>,
    errors: Receiver<TransferError>,
    stop: Arc<AtomicBool>,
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
        self.stop.store(true, Ordering::Release);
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
    fn emit_ready(&mut self, now: Instant, win: Duration, stop: &AtomicBool) -> bool {
        for c in self.gate.drain_ready(now, win) {
            let key = c.entry.key.clone();
            let mut ev = WatchEvent {
                source: self.uri.clone(),
                kind: c.kind,
                entry: c.entry,
            };
            loop {
                if stop.load(Ordering::Acquire) {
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
    stop: Arc<AtomicBool>,
) {
    if cfg.emit_initial {
        st.scan(false);
    }
    while !stop.load(Ordering::Acquire) {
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
    stop: Arc<AtomicBool>,
) {
    let mut saved = core.store.get_source_etag(&core.uri).ok().flatten();
    let (mut cur_etag, mut snap, mut first) = (saved.clone(), Vec::new(), true);
    while !stop.load(Ordering::Acquire) {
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
        let end = Instant::now() + cfg.poll_interval;
        while !stop.load(Ordering::Acquire) {
            let rem = end.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                break;
            }
            thread::sleep(rem.min(Duration::from_millis(25)));
        }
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
