use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crossbeam_channel::{
    Receiver, RecvTimeoutError, SendTimeoutError, Sender, TrySendError, bounded,
};
use mudroom_core::{
    AssetId, EndpointScheme, EndpointUri, EntryFingerprint, EntryMeta, RelPath, SeenEntry,
    TransferError, WatchEvent, WatchEventKind,
};
use notify::{EventKind, RecursiveMode, Watcher as NotifyWatcher};

use crate::endpoint::{ListingResult, SourceEndpoint};
use crate::file::FileEndpoint;
use crate::io_error;
use crate::journal::{SqliteJournal, now_unix_ns};

/// Durable cursor tracking already-processed source entries and remote listing `ETag`s.
pub trait SeenCursor: Send + Sync {
    fn get_seen(&self, source: &EndpointUri, key: &str)
    -> Result<Option<SeenEntry>, TransferError>;
    fn list_seen(&self, source: &EndpointUri) -> Result<Vec<SeenEntry>, TransferError>;
    fn upsert_seen(&self, entry: &SeenEntry) -> Result<(), TransferError>;
    fn remove_seen(&self, source: &EndpointUri, key: &str) -> Result<(), TransferError>;
    fn get_source_etag(&self, source: &EndpointUri) -> Result<Option<String>, TransferError>;
    fn set_source_etag(
        &self,
        source: &EndpointUri,
        etag: Option<&str>,
    ) -> Result<(), TransferError>;
}

impl SeenCursor for SqliteJournal {
    fn get_seen(
        &self,
        source: &EndpointUri,
        key: &str,
    ) -> Result<Option<SeenEntry>, TransferError> {
        SqliteJournal::get_seen(self, source, key)
    }

    fn list_seen(&self, source: &EndpointUri) -> Result<Vec<SeenEntry>, TransferError> {
        SqliteJournal::list_seen(self, source)
    }

    fn upsert_seen(&self, entry: &SeenEntry) -> Result<(), TransferError> {
        SqliteJournal::upsert_seen(self, entry)
    }

    fn remove_seen(&self, source: &EndpointUri, key: &str) -> Result<(), TransferError> {
        SqliteJournal::remove_seen(self, source, key)
    }

    fn get_source_etag(&self, source: &EndpointUri) -> Result<Option<String>, TransferError> {
        SqliteJournal::get_source_etag(self, source)
    }

    fn set_source_etag(
        &self,
        source: &EndpointUri,
        etag: Option<&str>,
    ) -> Result<(), TransferError> {
        SqliteJournal::set_source_etag(self, source, etag)
    }
}

/// Ephemeral in-memory [`SeenCursor`] for non-persistent watching and tests.
#[derive(Default)]
pub struct InMemorySeenCursor {
    entries: Mutex<HashMap<(EndpointUri, String), SeenEntry>>,
    etags: Mutex<HashMap<EndpointUri, String>>,
}

impl SeenCursor for InMemorySeenCursor {
    fn get_seen(
        &self,
        source: &EndpointUri,
        key: &str,
    ) -> Result<Option<SeenEntry>, TransferError> {
        let g = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        Ok(g.get(&(source.clone(), key.to_owned())).cloned())
    }

    fn list_seen(&self, source: &EndpointUri) -> Result<Vec<SeenEntry>, TransferError> {
        let g = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        let mut out: Vec<SeenEntry> = g
            .iter()
            .filter(|((u, _), _)| u == source)
            .map(|(_, v)| v.clone())
            .collect();
        out.sort_by(|a, b| a.key.cmp(&b.key));
        Ok(out)
    }

    fn upsert_seen(&self, entry: &SeenEntry) -> Result<(), TransferError> {
        let mut g = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        g.insert((entry.source_uri.clone(), entry.key.clone()), entry.clone());
        Ok(())
    }

    fn remove_seen(&self, source: &EndpointUri, key: &str) -> Result<(), TransferError> {
        let mut g = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        g.remove(&(source.clone(), key.to_owned()));
        Ok(())
    }

    fn get_source_etag(&self, source: &EndpointUri) -> Result<Option<String>, TransferError> {
        let g = self.etags.lock().unwrap_or_else(|p| p.into_inner());
        Ok(g.get(source).cloned())
    }

    fn set_source_etag(
        &self,
        source: &EndpointUri,
        etag: Option<&str>,
    ) -> Result<(), TransferError> {
        let mut g = self.etags.lock().unwrap_or_else(|p| p.into_inner());
        match etag {
            Some(v) => {
                g.insert(source.clone(), v.to_owned());
            }
            None => {
                g.remove(source);
            }
        }
        Ok(())
    }
}

/// Candidate entry waiting inside [`QuiescenceGate`].
#[derive(Debug, Clone)]
pub struct PendingCandidate {
    pub entry: EntryMeta,
    pub fingerprint: EntryFingerprint,
    pub kind: WatchEventKind,
    pub last_changed: Instant,
}

/// Stability/debounce gate holding observed entries until `(size_bytes,
/// mtime_ns, etag)` remain unchanged across the full quiescence window.
#[derive(Debug, Default)]
pub struct QuiescenceGate {
    pending: BTreeMap<String, PendingCandidate>,
}

impl QuiescenceGate {
    /// Create an empty [`QuiescenceGate`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of entries currently held awaiting stability.
    pub fn len(&self) -> usize {
        self.pending.len()
    }

    /// Whether no entries are currently pending.
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// Record an observation at `now`. Resets the debounce timer whenever the
    /// `(size_bytes, mtime_ns, etag)` fingerprint changes.
    pub fn observe(&mut self, entry: EntryMeta, kind: WatchEventKind, now: Instant) {
        let fp = entry.fingerprint();
        match self.pending.get_mut(&entry.key) {
            Some(existing) => {
                if existing.fingerprint != fp {
                    existing.entry = entry;
                    existing.fingerprint = fp;
                    existing.last_changed = now;
                }
            }
            None => {
                let key = entry.key.clone();
                self.pending.insert(
                    key,
                    PendingCandidate {
                        entry,
                        fingerprint: fp,
                        kind,
                        last_changed: now,
                    },
                );
            }
        }
    }

    /// Remove a pending key (e.g. deleted before stabilizing).
    pub fn remove(&mut self, key: &str) -> Option<PendingCandidate> {
        self.pending.remove(key)
    }

    /// Drain all candidates whose fingerprint has been unchanged for at least `window`.
    pub fn drain_ready(&mut self, now: Instant, window: Duration) -> Vec<PendingCandidate> {
        let ready_keys: Vec<String> = self
            .pending
            .iter()
            .filter(|(_, c)| now.saturating_duration_since(c.last_changed) >= window)
            .map(|(k, _)| k.clone())
            .collect();
        let mut out = Vec::with_capacity(ready_keys.len());
        for k in ready_keys {
            if let Some(c) = self.pending.remove(&k) {
                out.push(c);
            }
        }
        out
    }
}

/// Configuration for [`Watcher`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WatchConfig {
    /// Minimum duration `(size_bytes, mtime_ns, etag)` must remain unchanged.
    pub quiescence: Duration,
    /// Remote polling interval (for HTTP `ETag`/`If-None-Match` listings).
    pub poll_interval: Duration,
    /// Local timer tick for re-statting pending quiescence candidates.
    pub check_interval: Duration,
    /// Emit unseen entries already present when the watcher starts.
    pub emit_initial: bool,
    /// Bounded output event channel capacity.
    pub channel_capacity: usize,
}

impl Default for WatchConfig {
    fn default() -> Self {
        Self {
            quiescence: Duration::from_millis(500),
            poll_interval: Duration::from_secs(2),
            check_interval: Duration::from_millis(50),
            emit_initial: true,
            channel_capacity: 256,
        }
    }
}

impl WatchConfig {
    fn validate(&self) -> Result<(), TransferError> {
        if self.poll_interval.is_zero() || self.check_interval.is_zero() {
            return Err(TransferError::InvalidConfig(
                "WatchConfig poll_interval and check_interval must be > 0".to_owned(),
            ));
        }
        if self.channel_capacity == 0 {
            return Err(TransferError::InvalidConfig(
                "WatchConfig channel_capacity must be > 0".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Unified watcher factory supporting local `notify` (`file://`) and remote
/// `ETag`/`If-None-Match` polling (`http(s)://` and future remote endpoints).
pub struct Watcher;

impl Watcher {
    /// Start a watcher appropriate for `source.uri().scheme()`.
    pub fn start(
        source: Arc<dyn SourceEndpoint>,
        config: WatchConfig,
        cursor: Arc<dyn SeenCursor>,
    ) -> Result<WatcherHandle, TransferError> {
        if source.uri().scheme() == EndpointScheme::File {
            let file_ep = Arc::new(FileEndpoint::from_uri(source.uri())?);
            Self::start_local(file_ep, config, cursor)
        } else {
            Self::start_remote(source, config, cursor)
        }
    }

    /// Start a local OS-backed (`notify` + recursive walk) watcher with a
    /// mandatory re-statting [`QuiescenceGate`].
    pub fn start_local(
        source: Arc<FileEndpoint>,
        config: WatchConfig,
        cursor: Arc<dyn SeenCursor>,
    ) -> Result<WatcherHandle, TransferError> {
        config.validate()?;
        if !source.root().exists() {
            return Err(TransferError::NotFound(source.root().display().to_string()));
        }

        let (raw_tx, raw_rx) = bounded::<notify::Result<notify::Event>>(1024);
        let needs_rescan = Arc::new(AtomicBool::new(false));
        let needs_rescan_cb = Arc::clone(&needs_rescan);
        let mut os_watcher = notify::recommended_watcher(move |res| {
            if let Err(TrySendError::Full(_)) = raw_tx.try_send(res) {
                needs_rescan_cb.store(true, Ordering::Release);
            }
        })
        .map_err(|e| TransferError::Watcher(format!("init notify watcher: {e}")))?;

        let mode = if source.root().is_dir() {
            RecursiveMode::Recursive
        } else {
            RecursiveMode::NonRecursive
        };
        os_watcher.watch(source.root(), mode).map_err(|e| {
            TransferError::Watcher(format!("watch {}: {e}", source.root().display()))
        })?;

        let (ev_tx, ev_rx) = bounded(config.channel_capacity);
        let (err_tx, err_rx) = bounded(32);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_w = Arc::clone(&stop);
        let source_uri = source.uri().clone();
        let cursor_w = Arc::clone(&cursor);

        let handle = thread::Builder::new()
            .name("mudroom-watch-local".to_owned())
            .spawn(move || {
                // Keep the OS watcher alive for the lifetime of the loop.
                let _watcher = os_watcher;
                let mut state = LocalWatchState {
                    source_uri: source.uri().clone(),
                    source,
                    cursor: cursor_w,
                    gate: QuiescenceGate::new(),
                    emitted: HashMap::new(),
                    ev_tx,
                    err_tx,
                    needs_rescan,
                };
                run_local_loop(&mut state, config, raw_rx, stop_w);
            })
            .map_err(|e| io_error("spawn local watcher thread", e))?;

        Ok(WatcherHandle {
            source_uri,
            cursor,
            events: ev_rx,
            errors: err_rx,
            stop,
            handle: Mutex::new(Some(handle)),
        })
    }

    /// Start a remote listing/`ETag` (`If-None-Match`) polling watcher with a
    /// mandatory [`QuiescenceGate`].
    pub fn start_remote(
        source: Arc<dyn SourceEndpoint>,
        config: WatchConfig,
        cursor: Arc<dyn SeenCursor>,
    ) -> Result<WatcherHandle, TransferError> {
        config.validate()?;
        let (ev_tx, ev_rx) = bounded(config.channel_capacity);
        let (err_tx, err_rx) = bounded(32);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_w = Arc::clone(&stop);
        let source_uri = source.uri().clone();
        let cursor_w = Arc::clone(&cursor);

        let handle = thread::Builder::new()
            .name("mudroom-watch-remote".to_owned())
            .spawn(move || {
                run_remote_loop(source, config, cursor_w, ev_tx, err_tx, stop_w);
            })
            .map_err(|e| io_error("spawn remote watcher thread", e))?;

        Ok(WatcherHandle {
            source_uri,
            cursor,
            events: ev_rx,
            errors: err_rx,
            stop,
            handle: Mutex::new(Some(handle)),
        })
    }
}

/// Handle to a running [`Watcher`]. Drops cleanly by signaling stop and joining.
pub struct WatcherHandle {
    source_uri: EndpointUri,
    cursor: Arc<dyn SeenCursor>,
    events: Receiver<WatchEvent>,
    errors: Receiver<TransferError>,
    stop: Arc<AtomicBool>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl WatcherHandle {
    /// Receiver of stabilized [`WatchEvent`]s.
    pub const fn events(&self) -> &Receiver<WatchEvent> {
        &self.events
    }

    /// Receiver of non-fatal watcher/polling errors.
    pub const fn errors(&self) -> &Receiver<TransferError> {
        &self.errors
    }

    /// Mark an entry as durably processed in the [`SeenCursor`] (call after a
    /// successful transfer so crashes/failures do not lose unprocessed files).
    pub fn mark_seen(
        &self,
        entry: &EntryMeta,
        blake3: Option<AssetId>,
    ) -> Result<(), TransferError> {
        self.cursor.upsert_seen(&SeenEntry {
            source_uri: self.source_uri.clone(),
            key: entry.key.clone(),
            size_bytes: entry.size_bytes,
            mtime_ns: entry.mtime_ns,
            etag: entry.etag.clone(),
            blake3: blake3.or(entry.blake3),
            updated_at_ns: now_unix_ns(),
        })
    }

    /// Remove an entry from the [`SeenCursor`] (e.g. after handling `Removed`).
    pub fn mark_removed(&self, key: &str) -> Result<(), TransferError> {
        self.cursor.remove_seen(&self.source_uri, key)
    }

    /// Stop the watcher thread and wait for it to exit.
    pub fn stop(self) {
        drop(self);
    }
}

impl Drop for WatcherHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Ok(mut g) = self.handle.lock()
            && let Some(h) = g.take()
        {
            let _ = h.join();
        }
    }
}

fn send_until_stopped(tx: &Sender<WatchEvent>, mut ev: WatchEvent, stop: &AtomicBool) -> bool {
    while !stop.load(Ordering::Acquire) {
        match tx.send_timeout(ev, Duration::from_millis(50)) {
            Ok(()) => return true,
            Err(SendTimeoutError::Timeout(returned)) => ev = returned,
            Err(SendTimeoutError::Disconnected(_)) => return false,
        }
    }
    false
}

fn classify_entry(
    source_uri: &EndpointUri,
    entry: &EntryMeta,
    cursor: &dyn SeenCursor,
    emitted: &HashMap<String, EntryFingerprint>,
) -> Result<Option<WatchEventKind>, TransferError> {
    let fp = entry.fingerprint();
    if emitted.get(&entry.key) == Some(&fp) {
        return Ok(None);
    }
    match cursor.get_seen(source_uri, &entry.key)? {
        Some(seen) if seen.matches_entry(entry) => Ok(None),
        Some(_) => Ok(Some(WatchEventKind::Modified)),
        None => {
            if emitted.contains_key(&entry.key) {
                Ok(Some(WatchEventKind::Modified))
            } else {
                Ok(Some(WatchEventKind::Created))
            }
        }
    }
}

struct LocalWatchState {
    source_uri: EndpointUri,
    source: Arc<FileEndpoint>,
    cursor: Arc<dyn SeenCursor>,
    gate: QuiescenceGate,
    emitted: HashMap<String, EntryFingerprint>,
    ev_tx: Sender<WatchEvent>,
    err_tx: Sender<TransferError>,
    needs_rescan: Arc<AtomicBool>,
}

impl LocalWatchState {
    fn emit_removed_if_known(&mut self, key: &str) {
        self.gate.remove(key);
        let was_known = self.emitted.remove(key).is_some()
            || self
                .cursor
                .get_seen(&self.source_uri, key)
                .ok()
                .flatten()
                .is_some();
        if was_known {
            let _ = self.ev_tx.try_send(WatchEvent {
                source: self.source_uri.clone(),
                kind: WatchEventKind::Removed,
                entry: EntryMeta::new(key.to_owned()),
            });
        }
    }

    fn scan(&mut self, emit_removed: bool) {
        match self.source.list(None) {
            Ok(ListingResult::Entries { entries, .. }) => {
                let now = Instant::now();
                let present: HashSet<String> = if emit_removed {
                    entries.iter().map(|e| e.key.clone()).collect()
                } else {
                    HashSet::new()
                };
                for entry in entries {
                    match classify_entry(
                        &self.source_uri,
                        &entry,
                        self.cursor.as_ref(),
                        &self.emitted,
                    ) {
                        Ok(Some(kind)) => self.gate.observe(entry, kind, now),
                        Ok(None) => {}
                        Err(e) => {
                            let _ = self.err_tx.try_send(e);
                        }
                    }
                }
                if emit_removed {
                    let mut candidates: HashSet<String> =
                        self.gate.pending.keys().cloned().collect();
                    candidates.extend(self.emitted.keys().cloned());
                    if let Ok(seen_list) = self.cursor.list_seen(&self.source_uri) {
                        candidates.extend(seen_list.into_iter().map(|s| s.key));
                    }
                    for key in candidates {
                        if !present.contains(&key) {
                            self.emit_removed_if_known(&key);
                        }
                    }
                }
            }
            Ok(ListingResult::NotModified) => {}
            Err(e) => {
                let _ = self.err_tx.try_send(e);
            }
        }
    }

    fn handle_notify_event(&mut self, ev: notify::Event) {
        if ev.need_rescan() {
            self.needs_rescan.store(true, Ordering::Release);
            return;
        }
        if matches!(ev.kind, EventKind::Access(_)) {
            return;
        }
        let now = Instant::now();
        for path in ev.paths {
            let Some(rel) = self.source.rel_key_for_path(&path) else {
                continue;
            };
            if matches!(ev.kind, EventKind::Remove(_)) {
                self.emit_removed_if_known(rel.as_str());
                continue;
            }
            match std::fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_dir() => {
                    // Moving a populated directory into the watched root emits
                    // only a directory event; schedule a full scan so nested
                    // files are discovered.
                    self.needs_rescan.store(true, Ordering::Release);
                    continue;
                }
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    // Handles `Modify(Name(_))` when a file is renamed away.
                    self.emit_removed_if_known(rel.as_str());
                    continue;
                }
                _ => {}
            }
            if let Ok(Some(meta)) = SourceEndpoint::stat(self.source.as_ref(), &rel)
                && let Ok(Some(kind)) =
                    classify_entry(&self.source_uri, &meta, self.cursor.as_ref(), &self.emitted)
            {
                self.gate.observe(meta, kind, now);
            }
        }
    }
}

fn run_local_loop(
    state: &mut LocalWatchState,
    config: WatchConfig,
    raw_rx: Receiver<notify::Result<notify::Event>>,
    stop: Arc<AtomicBool>,
) {
    if config.emit_initial {
        state.scan(false);
    }

    while !stop.load(Ordering::Acquire) {
        match raw_rx.recv_timeout(config.check_interval) {
            Ok(Ok(ev)) => {
                state.handle_notify_event(ev);
                while let Ok(next) = raw_rx.try_recv() {
                    match next {
                        Ok(ev) => state.handle_notify_event(ev),
                        Err(e) => {
                            let _ = state.err_tx.try_send(TransferError::Watcher(e.to_string()));
                        }
                    }
                }
            }
            Ok(Err(e)) => {
                let _ = state.err_tx.try_send(TransferError::Watcher(e.to_string()));
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }

        if state.needs_rescan.swap(false, Ordering::AcqRel) {
            state.scan(true);
        }

        // Re-stat every candidate whose debounce timer elapsed before emitting,
        // catching writes whose notify events were coalesced or delayed.
        let now = Instant::now();
        for cand in state.gate.drain_ready(now, config.quiescence) {
            let Ok(rel) = RelPath::parse(&cand.entry.key) else {
                continue;
            };
            match SourceEndpoint::stat(state.source.as_ref(), &rel) {
                Ok(Some(fresh)) => {
                    let fresh_fp = fresh.fingerprint();
                    if fresh_fp != cand.fingerprint {
                        state.gate.observe(fresh, cand.kind, now);
                        continue;
                    }
                    let key = fresh.key.clone();
                    let ev = WatchEvent {
                        source: state.source_uri.clone(),
                        kind: cand.kind,
                        entry: fresh,
                    };
                    if !send_until_stopped(&state.ev_tx, ev, &stop) {
                        return;
                    }
                    state.emitted.insert(key, fresh_fp);
                }
                Ok(None) => {
                    // File vanished before stabilizing.
                }
                Err(e) => {
                    let _ = state.err_tx.try_send(e);
                }
            }
        }
    }
}

fn run_remote_loop(
    source: Arc<dyn SourceEndpoint>,
    config: WatchConfig,
    cursor: Arc<dyn SeenCursor>,
    ev_tx: Sender<WatchEvent>,
    err_tx: Sender<TransferError>,
    stop: Arc<AtomicBool>,
) {
    let source_uri = source.uri().clone();
    let mut gate = QuiescenceGate::new();
    let mut emitted: HashMap<String, EntryFingerprint> = HashMap::new();
    let mut listing_etag = cursor.get_source_etag(&source_uri).ok().flatten();
    let mut persisted_etag = listing_etag.clone();
    let mut last_snapshot: Vec<EntryMeta> = Vec::new();
    let mut first_poll = true;

    while !stop.load(Ordering::Acquire) {
        let list_res = source.list(listing_etag.as_deref());
        // Capture a single timestamp *after* `list()` returns and reuse it for
        // both `observe` and `drain_ready` so a slow listing cannot bypass
        // quiescence on its very first observation.
        let now = Instant::now();
        let mut poll_ok = false;
        match list_res {
            Ok(ListingResult::NotModified) => {
                poll_ok = true;
                first_poll = false;
            }
            Ok(ListingResult::Entries { entries, etag }) => {
                poll_ok = true;
                listing_etag = etag;
                let present: HashSet<String> = entries.iter().map(|e| e.key.clone()).collect();

                if first_poll && !config.emit_initial {
                    for entry in &entries {
                        emitted.insert(entry.key.clone(), entry.fingerprint());
                    }
                } else {
                    for entry in &entries {
                        match classify_entry(&source_uri, entry, cursor.as_ref(), &emitted) {
                            Ok(Some(kind)) => gate.observe(entry.clone(), kind, now),
                            Ok(None) => {
                                gate.remove(&entry.key);
                            }
                            Err(e) => {
                                let _ = err_tx.try_send(e);
                            }
                        }
                    }
                }

                // Drop pending entries that vanished and emit Removed for seen entries.
                let pending_keys: Vec<String> = gate.pending.keys().cloned().collect();
                for k in pending_keys {
                    if !present.contains(&k) {
                        gate.remove(&k);
                    }
                }
                if let Ok(seen_list) = cursor.list_seen(&source_uri) {
                    for s in seen_list {
                        if !present.contains(&s.key) {
                            emitted.remove(&s.key);
                            let _ = ev_tx.try_send(WatchEvent {
                                source: source_uri.clone(),
                                kind: WatchEventKind::Removed,
                                entry: EntryMeta::new(s.key),
                            });
                        }
                    }
                }
                last_snapshot = entries;
                first_poll = false;
            }
            Err(e) => {
                let _ = err_tx.try_send(e);
            }
        }

        // Emit entries that stayed unchanged across the quiescence window only
        // after a successful poll confirmed no newer remote change.
        if poll_ok {
            for cand in gate.drain_ready(now, config.quiescence) {
                let key = cand.entry.key.clone();
                let ev = WatchEvent {
                    source: source_uri.clone(),
                    kind: cand.kind,
                    entry: cand.entry,
                };
                if !send_until_stopped(&ev_tx, ev, &stop) {
                    return;
                }
                emitted.insert(key, cand.fingerprint);
            }
        }

        // Persist the listing ETag only once every entry in the snapshot is
        // durably marked seen, so a restart never skips untransferred items on 304.
        if gate.is_empty() && listing_etag != persisted_etag && !last_snapshot.is_empty() {
            let all_seen = last_snapshot.iter().all(|e| {
                cursor
                    .get_seen(&source_uri, &e.key)
                    .ok()
                    .flatten()
                    .is_some_and(|s| s.matches_entry(e))
            });
            if all_seen
                && cursor
                    .set_source_etag(&source_uri, listing_etag.as_deref())
                    .is_ok()
            {
                persisted_etag.clone_from(&listing_etag);
            }
        }

        // Sleep in short slices so `stop()` returns promptly.
        let deadline = Instant::now() + config.poll_interval;
        while !stop.load(Ordering::Acquire) {
            let rem = deadline.saturating_duration_since(Instant::now());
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
        let t0 = Instant::now();
        let window = Duration::from_millis(200);

        let mut e = EntryMeta::new("photo.dng");
        e.size_bytes = Some(100_000);
        e.mtime_ns = Some(1);
        gate.observe(e.clone(), WatchEventKind::Created, t0);
        assert!(
            gate.drain_ready(t0 + Duration::from_millis(150), window)
                .is_empty()
        );

        // File grows at t0 + 150ms -> timer resets.
        e.size_bytes = Some(500_000);
        e.mtime_ns = Some(2);
        gate.observe(
            e.clone(),
            WatchEventKind::Created,
            t0 + Duration::from_millis(150),
        );
        assert!(
            gate.drain_ready(t0 + Duration::from_millis(300), window)
                .is_empty()
        );

        // Same fingerprint observed again at t0 + 250ms does not reset.
        gate.observe(e, WatchEventKind::Created, t0 + Duration::from_millis(250));
        let ready = gate.drain_ready(t0 + Duration::from_millis(350), window);
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].entry.size_bytes, Some(500_000));
    }

    #[test]
    fn need_rescan_flag_and_canonical_root_are_handled() {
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

        let source = Arc::new(FileEndpoint::from_path(&watch_root).unwrap());
        let canon_file = std::fs::canonicalize(&real).unwrap().join("a.jpg");
        assert_eq!(
            source.rel_key_for_path(&canon_file),
            Some(RelPath::parse("a.jpg").unwrap())
        );

        let (ev_tx, _ev_rx) = bounded(8);
        let (err_tx, _err_rx) = bounded(8);
        let needs_rescan = Arc::new(AtomicBool::new(false));
        let mut state = LocalWatchState {
            source_uri: source.uri().clone(),
            source,
            cursor: Arc::new(InMemorySeenCursor::default()),
            gate: QuiescenceGate::new(),
            emitted: HashMap::new(),
            ev_tx,
            err_tx,
            needs_rescan: Arc::clone(&needs_rescan),
        };
        let rescan_ev = notify::Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan);
        state.handle_notify_event(rescan_ev);
        assert!(needs_rescan.load(Ordering::Acquire));
    }
}
