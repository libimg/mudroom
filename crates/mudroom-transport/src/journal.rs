//! Minimal SQLite `WAL` transport checkpoint and watcher `seen` journal with a
//! single-writer batched micro-commit actor.
//!
//! Stores strictly transport state (`meta`, `source_cursors`, `seen_entries`,
//! and `transfers`) — no asset catalog, full-text index, or sidecar state.

use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, bounded};
use mudroom_core::{
    AssetId, EndpointUri, JournalSummary, SCHEMA_VERSION, SeenEntry, TransferError, TransferRecord,
    TransferStatus,
};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params};

const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS source_cursors (
    source_uri    TEXT PRIMARY KEY,
    listing_etag  TEXT,
    updated_at_ns INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS seen_entries (
    source_uri    TEXT NOT NULL,
    key           TEXT NOT NULL,
    size_bytes    INTEGER,
    mtime_ns      INTEGER,
    etag          TEXT,
    blake3        TEXT,
    updated_at_ns INTEGER NOT NULL,
    PRIMARY KEY (source_uri, key)
);

CREATE TABLE IF NOT EXISTS transfers (
    source_uri        TEXT NOT NULL,
    source_key        TEXT NOT NULL,
    dest_uri          TEXT NOT NULL,
    dest_key          TEXT NOT NULL,
    source_size_bytes INTEGER,
    source_mtime_ns   INTEGER,
    source_etag       TEXT,
    status            TEXT NOT NULL,
    bytes_written     INTEGER NOT NULL,
    blake3            TEXT,
    attempts          INTEGER NOT NULL,
    retryable         INTEGER NOT NULL,
    last_error        TEXT,
    updated_at_ns     INTEGER NOT NULL,
    PRIMARY KEY (source_uri, source_key, dest_uri)
);

CREATE INDEX IF NOT EXISTS idx_transfers_status
    ON transfers (status, retryable, updated_at_ns);
"#;

/// Current UTC wall-clock timestamp in Unix nanoseconds.
pub fn now_unix_ns() -> i64 {
    system_time_to_ns(SystemTime::now()).unwrap_or(0)
}

/// Convert a [`SystemTime`] to Unix nanoseconds, returning `None` on `i64` overflow.
pub fn system_time_to_ns(time: SystemTime) -> Option<i64> {
    match time.duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_nanos()).ok(),
        Err(e) => i64::try_from(e.duration().as_nanos())
            .ok()
            .and_then(i64::checked_neg),
    }
}

/// Compute the `blake3` [`AssetId`] of an in-memory byte slice.
pub fn hash_bytes(bytes: &[u8]) -> AssetId {
    AssetId::from_bytes(*blake3::hash(bytes).as_bytes())
}

/// Stream a file from disk and return its `(AssetId, byte_len)`.
pub fn hash_file(path: &Path) -> io::Result<(AssetId, u64)> {
    let mut file = File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut total = 0u64;
    loop {
        match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                hasher.update(&buf[..n]);
                total = total.saturating_add(n as u64);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok((AssetId::from_bytes(*hasher.finalize().as_bytes()), total))
}

fn sql_err(err: rusqlite::Error) -> TransferError {
    TransferError::Journal(format!("sqlite error: {err}"))
}

/// Durable SQLite `WAL` store for watcher `seen` cursors, remote listing
/// `ETag`s, and per-destination transfer checkpoints.
#[derive(Clone)]
pub struct SqliteJournal {
    path: Option<PathBuf>,
    conn: Arc<Mutex<Connection>>,
}

impl SqliteJournal {
    /// Open (or create) a file-backed SQLite journal configured for `WAL` mode,
    /// `synchronous = NORMAL`, and `foreign_keys = ON`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, TransferError> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent).map_err(|e| {
                TransferError::Journal(format!("create journal dir {}: {e}", parent.display()))
            })?;
        }
        let conn = open_configured_connection(&path)?;
        init_schema(&conn)?;
        Ok(Self {
            path: Some(path),
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// Open an ephemeral in-memory journal (useful for tests).
    pub fn open_in_memory() -> Result<Self, TransferError> {
        let conn = Connection::open_in_memory().map_err(sql_err)?;
        configure_pragmas(&conn, false)?;
        init_schema(&conn)?;
        Ok(Self {
            path: None,
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// Path to the backing SQLite file, if file-backed.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Spawn a dedicated single-writer [`BatchedJournal`] actor over this store.
    ///
    /// For file-backed journals, the writer opens its own SQLite connection so
    /// concurrent WAL readers never block behind queued writes.
    pub fn batched(&self, config: BatchConfig) -> Result<BatchedJournal, TransferError> {
        config.validate()?;
        let writer_conn = match &self.path {
            Some(path) => Arc::new(Mutex::new(open_configured_connection(path)?)),
            None => Arc::clone(&self.conn),
        };
        BatchedJournal::spawn(self.clone(), writer_conn, config)
    }

    fn with_conn<T>(
        &self,
        f: impl FnOnce(&mut Connection) -> Result<T, TransferError>,
    ) -> Result<T, TransferError> {
        let mut guard = self
            .conn
            .lock()
            .map_err(|_| TransferError::Journal("journal connection mutex poisoned".to_owned()))?;
        f(&mut guard)
    }

    /// Return the active SQLite `PRAGMA journal_mode` string (e.g. `"wal"`).
    pub fn journal_mode(&self) -> Result<String, TransferError> {
        self.with_conn(|conn| {
            let mode: String = conn
                .query_row("PRAGMA journal_mode;", [], |r| r.get(0))
                .map_err(sql_err)?;
            Ok(mode.to_ascii_lowercase())
        })
    }

    /// Fetch the persisted remote listing `ETag` cursor for `source_uri`.
    pub fn get_source_etag(
        &self,
        source_uri: &EndpointUri,
    ) -> Result<Option<String>, TransferError> {
        self.with_conn(|conn| {
            let row: Option<Option<String>> = conn
                .query_row(
                    "SELECT listing_etag FROM source_cursors WHERE source_uri = ?1",
                    params![source_uri.as_str()],
                    |r| r.get(0),
                )
                .optional()
                .map_err(sql_err)?;
            Ok(row.flatten())
        })
    }

    /// Persist a remote listing `ETag` cursor for `source_uri`.
    pub fn set_source_etag(
        &self,
        source_uri: &EndpointUri,
        etag: Option<&str>,
    ) -> Result<(), TransferError> {
        self.with_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sql_err)?;
            apply_set_source_etag(&tx, source_uri, etag, now_unix_ns())?;
            tx.commit().map_err(sql_err)
        })
    }

    /// Look up a single watcher `seen` entry.
    pub fn get_seen(
        &self,
        source_uri: &EndpointUri,
        key: &str,
    ) -> Result<Option<SeenEntry>, TransferError> {
        self.with_conn(|conn| {
            conn.query_row(
                "SELECT source_uri, key, size_bytes, mtime_ns, etag, blake3, updated_at_ns
                 FROM seen_entries WHERE source_uri = ?1 AND key = ?2",
                params![source_uri.as_str(), key],
                row_to_seen,
            )
            .optional()
            .map_err(sql_err)?
            .transpose()
        })
    }

    /// List all watcher `seen` entries for `source_uri`, ordered by key.
    pub fn list_seen(&self, source_uri: &EndpointUri) -> Result<Vec<SeenEntry>, TransferError> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT source_uri, key, size_bytes, mtime_ns, etag, blake3, updated_at_ns
                     FROM seen_entries WHERE source_uri = ?1 ORDER BY key ASC",
                )
                .map_err(sql_err)?;
            let rows = stmt
                .query_map(params![source_uri.as_str()], row_to_seen)
                .map_err(sql_err)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(sql_err)??);
            }
            Ok(out)
        })
    }

    /// Insert or update a watcher `seen` entry synchronously.
    pub fn upsert_seen(&self, entry: &SeenEntry) -> Result<(), TransferError> {
        self.with_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sql_err)?;
            apply_upsert_seen(&tx, entry)?;
            tx.commit().map_err(sql_err)
        })
    }

    /// Remove a watcher `seen` entry synchronously.
    pub fn remove_seen(&self, source_uri: &EndpointUri, key: &str) -> Result<(), TransferError> {
        self.with_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sql_err)?;
            apply_remove_seen(&tx, source_uri, key)?;
            tx.commit().map_err(sql_err)
        })
    }

    /// Look up a single `(source_uri, source_key, dest_uri)` transfer checkpoint.
    pub fn get_transfer(
        &self,
        source_uri: &EndpointUri,
        source_key: &str,
        dest_uri: &EndpointUri,
    ) -> Result<Option<TransferRecord>, TransferError> {
        self.with_conn(|conn| {
            conn.query_row(
                "SELECT source_uri, source_key, dest_uri, dest_key,
                        source_size_bytes, source_mtime_ns, source_etag,
                        status, bytes_written, blake3, attempts, retryable,
                        last_error, updated_at_ns
                 FROM transfers
                 WHERE source_uri = ?1 AND source_key = ?2 AND dest_uri = ?3",
                params![source_uri.as_str(), source_key, dest_uri.as_str()],
                row_to_transfer,
            )
            .optional()
            .map_err(sql_err)?
            .transpose()
        })
    }

    /// List transfer records (optionally filtered by status), newest first.
    pub fn list_transfers(
        &self,
        status: Option<TransferStatus>,
        limit: usize,
    ) -> Result<Vec<TransferRecord>, TransferError> {
        let limit_i64 = i64::try_from(limit).unwrap_or(i64::MAX);
        self.with_conn(|conn| {
            let mut out = Vec::new();
            match status {
                Some(st) => {
                    let mut stmt = conn
                        .prepare(
                            "SELECT source_uri, source_key, dest_uri, dest_key,
                                    source_size_bytes, source_mtime_ns, source_etag,
                                    status, bytes_written, blake3, attempts, retryable,
                                    last_error, updated_at_ns
                             FROM transfers
                             WHERE status = ?1
                             ORDER BY updated_at_ns DESC, source_key ASC, dest_uri ASC
                             LIMIT ?2",
                        )
                        .map_err(sql_err)?;
                    let rows = stmt
                        .query_map(params![st.as_str(), limit_i64], row_to_transfer)
                        .map_err(sql_err)?;
                    for row in rows {
                        out.push(row.map_err(sql_err)??);
                    }
                }
                None => {
                    let mut stmt = conn
                        .prepare(
                            "SELECT source_uri, source_key, dest_uri, dest_key,
                                    source_size_bytes, source_mtime_ns, source_etag,
                                    status, bytes_written, blake3, attempts, retryable,
                                    last_error, updated_at_ns
                             FROM transfers
                             ORDER BY updated_at_ns DESC, source_key ASC, dest_uri ASC
                             LIMIT ?1",
                        )
                        .map_err(sql_err)?;
                    let rows = stmt
                        .query_map(params![limit_i64], row_to_transfer)
                        .map_err(sql_err)?;
                    for row in rows {
                        out.push(row.map_err(sql_err)??);
                    }
                }
            }
            Ok(out)
        })
    }

    /// List all failed transfers marked retryable, ordered deterministically.
    pub fn list_retryable_transfers(&self) -> Result<Vec<TransferRecord>, TransferError> {
        self.with_conn(|conn| {
            let mut stmt = conn
                .prepare(
                    "SELECT source_uri, source_key, dest_uri, dest_key,
                            source_size_bytes, source_mtime_ns, source_etag,
                            status, bytes_written, blake3, attempts, retryable,
                            last_error, updated_at_ns
                     FROM transfers
                     WHERE status = ?1 AND retryable = 1
                     ORDER BY source_uri ASC, source_key ASC, dest_uri ASC",
                )
                .map_err(sql_err)?;
            let rows = stmt
                .query_map(params![TransferStatus::Failed.as_str()], row_to_transfer)
                .map_err(sql_err)?;
            let mut out = Vec::new();
            for row in rows {
                out.push(row.map_err(sql_err)??);
            }
            Ok(out)
        })
    }

    /// Insert or update a transfer checkpoint synchronously.
    pub fn upsert_transfer(&self, record: &TransferRecord) -> Result<(), TransferError> {
        self.with_conn(|conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sql_err)?;
            apply_upsert_transfer(&tx, record)?;
            tx.commit().map_err(sql_err)
        })
    }

    /// Compute aggregate counts across seen entries and transfer states.
    pub fn summary(&self) -> Result<JournalSummary, TransferError> {
        self.with_conn(|conn| {
            let seen: i64 = conn
                .query_row("SELECT COUNT(*) FROM seen_entries", [], |r| r.get(0))
                .map_err(sql_err)?;
            let mut summary = JournalSummary {
                seen_entries: u64::try_from(seen).unwrap_or(0),
                ..JournalSummary::default()
            };
            let mut stmt = conn
                .prepare(
                    "SELECT status, retryable, COUNT(*) FROM transfers GROUP BY status, retryable",
                )
                .map_err(sql_err)?;
            let rows = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                })
                .map_err(sql_err)?;
            for row in rows {
                let (status_str, retryable, count) = row.map_err(sql_err)?;
                let n = u64::try_from(count).unwrap_or(0);
                match TransferStatus::from_str(&status_str)? {
                    TransferStatus::Pending => summary.pending += n,
                    TransferStatus::InProgress => summary.in_progress += n,
                    TransferStatus::Committed => summary.committed += n,
                    TransferStatus::Skipped => summary.skipped += n,
                    TransferStatus::Failed => {
                        summary.failed += n;
                        if retryable != 0 {
                            summary.retryable_failed += n;
                        }
                    }
                }
            }
            Ok(summary)
        })
    }
}

/// Tuning parameters for [`BatchedJournal`] micro-commits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatchConfig {
    /// Maximum operations grouped into one SQLite `BEGIN IMMEDIATE` transaction.
    pub max_batch_size: usize,
    /// Maximum delay before flushing a non-empty partial batch.
    pub flush_interval: Duration,
    /// Bounded channel capacity providing backpressure to producers.
    pub queue_capacity: usize,
}

impl Default for BatchConfig {
    fn default() -> Self {
        Self {
            max_batch_size: 64,
            flush_interval: Duration::from_millis(25),
            queue_capacity: 1024,
        }
    }
}

impl BatchConfig {
    fn validate(&self) -> Result<(), TransferError> {
        if self.max_batch_size == 0 || self.queue_capacity == 0 {
            return Err(TransferError::InvalidConfig(
                "BatchConfig max_batch_size and queue_capacity must be > 0".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Mutation submitted to the single-writer [`BatchedJournal`] actor.
#[derive(Debug, Clone)]
pub enum JournalOp {
    UpsertSeen(SeenEntry),
    RemoveSeen {
        source_uri: EndpointUri,
        key: String,
    },
    SetSourceEtag {
        source_uri: EndpointUri,
        etag: Option<String>,
    },
    UpsertTransfer(TransferRecord),
}

enum JournalMsg {
    Op(Box<JournalOp>),
    Flush(Sender<Result<usize, String>>),
    Shutdown(Sender<Result<(), String>>),
}

/// Single-writer SQLite `WAL` actor coalescing concurrent journal mutations
/// into batched micro-commits.
pub struct BatchedJournal {
    store: SqliteJournal,
    tx: Sender<JournalMsg>,
    commits: Arc<AtomicU64>,
    ops_committed: Arc<AtomicU64>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl BatchedJournal {
    fn spawn(
        store: SqliteJournal,
        writer_conn: Arc<Mutex<Connection>>,
        config: BatchConfig,
    ) -> Result<Self, TransferError> {
        let (tx, rx) = bounded::<JournalMsg>(config.queue_capacity);
        let commits = Arc::new(AtomicU64::new(0));
        let ops_committed = Arc::new(AtomicU64::new(0));
        let commits_w = Arc::clone(&commits);
        let ops_w = Arc::clone(&ops_committed);

        let handle = thread::Builder::new()
            .name("mudroom-journal".to_owned())
            .spawn(move || run_writer_loop(rx, writer_conn, config, commits_w, ops_w))
            .map_err(|e| TransferError::Journal(format!("spawn mudroom-journal thread: {e}")))?;

        Ok(Self {
            store,
            tx,
            commits,
            ops_committed,
            handle: Mutex::new(Some(handle)),
        })
    }

    /// Borrow the underlying [`SqliteJournal`] for concurrent WAL reads.
    #[inline]
    pub const fn store(&self) -> &SqliteJournal {
        &self.store
    }

    /// Total SQLite transactions committed by this writer.
    pub fn commits_executed(&self) -> u64 {
        self.commits.load(Ordering::Acquire)
    }

    /// Total [`JournalOp`] mutations committed by this writer.
    pub fn ops_committed(&self) -> u64 {
        self.ops_committed.load(Ordering::Acquire)
    }

    /// Enqueue a mutation (blocks only when the bounded queue is full).
    pub fn submit(&self, op: JournalOp) -> Result<(), TransferError> {
        self.tx
            .send(JournalMsg::Op(Box::new(op)))
            .map_err(|_| TransferError::Journal("journal writer shut down".to_owned()))
    }

    /// Enqueue a `seen` cursor upsert.
    pub fn record_seen(&self, entry: SeenEntry) -> Result<(), TransferError> {
        self.submit(JournalOp::UpsertSeen(entry))
    }

    /// Enqueue a `seen` cursor deletion.
    pub fn remove_seen(&self, source_uri: EndpointUri, key: String) -> Result<(), TransferError> {
        self.submit(JournalOp::RemoveSeen { source_uri, key })
    }

    /// Enqueue a remote listing `ETag` cursor update.
    pub fn set_source_etag(
        &self,
        source_uri: EndpointUri,
        etag: Option<String>,
    ) -> Result<(), TransferError> {
        self.submit(JournalOp::SetSourceEtag { source_uri, etag })
    }

    /// Enqueue a transfer checkpoint upsert.
    pub fn record_transfer(&self, record: TransferRecord) -> Result<(), TransferError> {
        self.submit(JournalOp::UpsertTransfer(record))
    }

    /// Block until all previously enqueued mutations are committed to SQLite.
    pub fn flush(&self) -> Result<usize, TransferError> {
        let (ack_tx, ack_rx) = bounded(1);
        self.tx
            .send(JournalMsg::Flush(ack_tx))
            .map_err(|_| TransferError::Journal("journal writer shut down".to_owned()))?;
        ack_rx
            .recv()
            .map_err(|_| TransferError::Journal("journal writer exited during flush".to_owned()))?
            .map_err(TransferError::Journal)
    }
}

impl Drop for BatchedJournal {
    fn drop(&mut self) {
        let (ack_tx, ack_rx) = bounded(1);
        if self.tx.send(JournalMsg::Shutdown(ack_tx)).is_ok() {
            let _ = ack_rx.recv();
        }
        if let Ok(mut guard) = self.handle.lock()
            && let Some(h) = guard.take()
        {
            let _ = h.join();
        }
    }
}

fn run_writer_loop(
    rx: Receiver<JournalMsg>,
    conn: Arc<Mutex<Connection>>,
    config: BatchConfig,
    commits: Arc<AtomicU64>,
    ops_committed: Arc<AtomicU64>,
) {
    let mut batch: Vec<JournalOp> = Vec::with_capacity(config.max_batch_size);
    let mut last_err: Option<String> = None;

    loop {
        let first = match rx.recv() {
            Ok(msg) => msg,
            Err(_) => {
                if !batch.is_empty() {
                    let _ = commit_batch(&conn, &mut batch, &commits, &ops_committed);
                }
                return;
            }
        };

        let mut flush_waiters: Vec<Sender<Result<usize, String>>> = Vec::new();
        let mut shutdown_waiter: Option<Sender<Result<(), String>>> = None;

        match first {
            JournalMsg::Op(op) => batch.push(*op),
            JournalMsg::Flush(ack) => flush_waiters.push(ack),
            JournalMsg::Shutdown(ack) => shutdown_waiter = Some(ack),
        }

        if flush_waiters.is_empty() && shutdown_waiter.is_none() {
            let deadline = Instant::now() + config.flush_interval;
            while batch.len() < config.max_batch_size {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                match rx.recv_timeout(remaining) {
                    Ok(JournalMsg::Op(op)) => batch.push(*op),
                    Ok(JournalMsg::Flush(ack)) => {
                        flush_waiters.push(ack);
                        break;
                    }
                    Ok(JournalMsg::Shutdown(ack)) => {
                        shutdown_waiter = Some(ack);
                        break;
                    }
                    Err(RecvTimeoutError::Timeout) => break,
                    Err(RecvTimeoutError::Disconnected) => {
                        if !batch.is_empty() {
                            let _ = commit_batch(&conn, &mut batch, &commits, &ops_committed);
                        }
                        return;
                    }
                }
            }
        }

        while batch.len() < config.max_batch_size
            || !flush_waiters.is_empty()
            || shutdown_waiter.is_some()
        {
            match rx.try_recv() {
                Ok(JournalMsg::Op(op)) => batch.push(*op),
                Ok(JournalMsg::Flush(ack)) => flush_waiters.push(ack),
                Ok(JournalMsg::Shutdown(ack)) => shutdown_waiter = Some(ack),
                Err(_) => break,
            }
        }

        let res = if batch.is_empty() {
            Ok(0)
        } else {
            commit_batch(&conn, &mut batch, &commits, &ops_committed)
        };

        match &res {
            Err(e) => last_err = Some(e.clone()),
            // `commit_batch` retains failed ops until a retry commits them, so
            // once `batch` is empty and `res` succeeded, all prior ops are durable.
            Ok(_) if batch.is_empty() => last_err = None,
            Ok(_) => {}
        }

        if !flush_waiters.is_empty() {
            let reply = match (&res, &last_err) {
                (Err(e), _) => Err(e.clone()),
                (Ok(_), Some(prev)) => Err(prev.clone()),
                (Ok(n), None) => Ok(*n),
            };
            for ack in flush_waiters {
                let _ = ack.send(reply.clone());
            }
        }

        if let Some(ack) = shutdown_waiter {
            let reply = match (&res, &last_err) {
                (Err(e), _) => Err(e.clone()),
                (Ok(_), Some(prev)) => Err(prev.clone()),
                (Ok(_), None) => Ok(()),
            };
            let _ = ack.send(reply);
            return;
        }
    }
}

fn commit_batch(
    conn: &Arc<Mutex<Connection>>,
    batch: &mut Vec<JournalOp>,
    commits: &AtomicU64,
    ops_committed: &AtomicU64,
) -> Result<usize, String> {
    let count = batch.len();
    let mut guard = conn
        .lock()
        .map_err(|_| "journal writer connection mutex poisoned".to_owned())?;
    let tx = guard
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    let now = now_unix_ns();
    for op in batch.iter() {
        match op {
            JournalOp::UpsertSeen(entry) => apply_upsert_seen(&tx, entry),
            JournalOp::RemoveSeen { source_uri, key } => apply_remove_seen(&tx, source_uri, key),
            JournalOp::SetSourceEtag { source_uri, etag } => {
                apply_set_source_etag(&tx, source_uri, etag.as_deref(), now)
            }
            JournalOp::UpsertTransfer(rec) => apply_upsert_transfer(&tx, rec),
        }
        .map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    batch.clear();
    commits.fetch_add(1, Ordering::Release);
    ops_committed.fetch_add(count as u64, Ordering::Release);
    Ok(count)
}

fn open_configured_connection(path: &Path) -> Result<Connection, TransferError> {
    let conn = Connection::open(path).map_err(sql_err)?;
    configure_pragmas(&conn, true)?;
    Ok(conn)
}

fn configure_pragmas(conn: &Connection, enable_wal: bool) -> Result<(), TransferError> {
    conn.busy_timeout(Duration::from_secs(5)).map_err(sql_err)?;
    if enable_wal {
        let mode: String = conn
            .query_row("PRAGMA journal_mode = WAL;", [], |r| r.get(0))
            .map_err(sql_err)?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(TransferError::Journal(format!(
                "failed to enable SQLite WAL mode (got '{mode}')"
            )));
        }
    }
    conn.execute_batch("PRAGMA synchronous = NORMAL; PRAGMA foreign_keys = ON;")
        .map_err(sql_err)
}

fn init_schema(conn: &Connection) -> Result<(), TransferError> {
    conn.execute_batch(SCHEMA_SQL).map_err(sql_err)?;
    let existing: Option<String> = conn
        .query_row(
            "SELECT value FROM meta WHERE key = 'schema_version'",
            [],
            |r| r.get(0),
        )
        .optional()
        .map_err(sql_err)?;
    let expected = SCHEMA_VERSION.to_string();
    match existing {
        Some(v) if v != expected => Err(TransferError::InvalidConfig(format!(
            "unsupported journal schema_version '{v}' (expected '{expected}')"
        ))),
        Some(_) => Ok(()),
        None => {
            conn.execute(
                "INSERT INTO meta (key, value) VALUES ('schema_version', ?1)",
                params![expected],
            )
            .map_err(sql_err)?;
            Ok(())
        }
    }
}

fn u64_to_i64(v: u64, field: &str) -> Result<i64, TransferError> {
    i64::try_from(v)
        .map_err(|_| TransferError::Journal(format!("{field} exceeds SQLite i64::MAX: {v}")))
}

fn opt_u64_to_i64(v: Option<u64>, field: &str) -> Result<Option<i64>, TransferError> {
    v.map(|n| u64_to_i64(n, field)).transpose()
}

fn i64_to_u64(v: i64, field: &str) -> Result<u64, TransferError> {
    u64::try_from(v).map_err(|_| TransferError::Journal(format!("negative {field} in SQLite: {v}")))
}

fn apply_set_source_etag(
    tx: &Transaction<'_>,
    source_uri: &EndpointUri,
    etag: Option<&str>,
    now_ns: i64,
) -> Result<(), TransferError> {
    tx.execute(
        "INSERT INTO source_cursors (source_uri, listing_etag, updated_at_ns)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(source_uri) DO UPDATE SET
             listing_etag = excluded.listing_etag,
             updated_at_ns = excluded.updated_at_ns",
        params![source_uri.as_str(), etag, now_ns],
    )
    .map_err(sql_err)?;
    Ok(())
}

fn apply_upsert_seen(tx: &Transaction<'_>, entry: &SeenEntry) -> Result<(), TransferError> {
    let size = opt_u64_to_i64(entry.size_bytes, "seen.size_bytes")?;
    let hash = entry.blake3.map(|h| h.to_hex());
    tx.execute(
        "INSERT INTO seen_entries (source_uri, key, size_bytes, mtime_ns, etag, blake3, updated_at_ns)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(source_uri, key) DO UPDATE SET
             size_bytes = excluded.size_bytes,
             mtime_ns = excluded.mtime_ns,
             etag = excluded.etag,
             blake3 = excluded.blake3,
             updated_at_ns = excluded.updated_at_ns",
        params![
            entry.source_uri.as_str(),
            entry.key,
            size,
            entry.mtime_ns,
            entry.etag,
            hash,
            entry.updated_at_ns,
        ],
    )
    .map_err(sql_err)?;
    Ok(())
}

fn apply_remove_seen(
    tx: &Transaction<'_>,
    source_uri: &EndpointUri,
    key: &str,
) -> Result<(), TransferError> {
    tx.execute(
        "DELETE FROM seen_entries WHERE source_uri = ?1 AND key = ?2",
        params![source_uri.as_str(), key],
    )
    .map_err(sql_err)?;
    Ok(())
}

fn apply_upsert_transfer(tx: &Transaction<'_>, rec: &TransferRecord) -> Result<(), TransferError> {
    let src_size = opt_u64_to_i64(rec.source_size_bytes, "transfer.source_size_bytes")?;
    let written = u64_to_i64(rec.bytes_written, "transfer.bytes_written")?;
    let hash = rec.blake3.map(|h| h.to_hex());
    tx.execute(
        "INSERT INTO transfers (
             source_uri, source_key, dest_uri, dest_key,
             source_size_bytes, source_mtime_ns, source_etag,
             status, bytes_written, blake3, attempts, retryable,
             last_error, updated_at_ns
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
         ON CONFLICT(source_uri, source_key, dest_uri) DO UPDATE SET
             dest_key = excluded.dest_key,
             source_size_bytes = excluded.source_size_bytes,
             source_mtime_ns = excluded.source_mtime_ns,
             source_etag = excluded.source_etag,
             status = excluded.status,
             bytes_written = excluded.bytes_written,
             blake3 = excluded.blake3,
             attempts = excluded.attempts,
             retryable = excluded.retryable,
             last_error = excluded.last_error,
             updated_at_ns = excluded.updated_at_ns",
        params![
            rec.source_uri.as_str(),
            rec.source_key,
            rec.dest_uri.as_str(),
            rec.dest_key,
            src_size,
            rec.source_mtime_ns,
            rec.source_etag,
            rec.status.as_str(),
            written,
            hash,
            i64::from(rec.attempts),
            i64::from(rec.retryable),
            rec.last_error,
            rec.updated_at_ns,
        ],
    )
    .map_err(sql_err)?;
    Ok(())
}

fn row_to_seen(row: &Row<'_>) -> rusqlite::Result<Result<SeenEntry, TransferError>> {
    let source_uri: String = row.get(0)?;
    let key: String = row.get(1)?;
    let size_bytes: Option<i64> = row.get(2)?;
    let mtime_ns: Option<i64> = row.get(3)?;
    let etag: Option<String> = row.get(4)?;
    let blake3: Option<String> = row.get(5)?;
    let updated_at_ns: i64 = row.get(6)?;
    Ok((|| {
        Ok(SeenEntry {
            source_uri: EndpointUri::parse(&source_uri)?,
            key,
            size_bytes: size_bytes
                .map(|n| i64_to_u64(n, "seen.size_bytes"))
                .transpose()?,
            mtime_ns,
            etag,
            blake3: blake3.as_deref().map(AssetId::from_hex).transpose()?,
            updated_at_ns,
        })
    })())
}

fn row_to_transfer(row: &Row<'_>) -> rusqlite::Result<Result<TransferRecord, TransferError>> {
    let source_uri: String = row.get(0)?;
    let source_key: String = row.get(1)?;
    let dest_uri: String = row.get(2)?;
    let dest_key: String = row.get(3)?;
    let source_size_bytes: Option<i64> = row.get(4)?;
    let source_mtime_ns: Option<i64> = row.get(5)?;
    let source_etag: Option<String> = row.get(6)?;
    let status: String = row.get(7)?;
    let bytes_written: i64 = row.get(8)?;
    let blake3: Option<String> = row.get(9)?;
    let attempts: i64 = row.get(10)?;
    let retryable: i64 = row.get(11)?;
    let last_error: Option<String> = row.get(12)?;
    let updated_at_ns: i64 = row.get(13)?;
    Ok((|| {
        Ok(TransferRecord {
            source_uri: EndpointUri::parse(&source_uri)?,
            source_key,
            dest_uri: EndpointUri::parse(&dest_uri)?,
            dest_key,
            source_size_bytes: source_size_bytes
                .map(|n| i64_to_u64(n, "transfer.source_size_bytes"))
                .transpose()?,
            source_mtime_ns,
            source_etag,
            status: TransferStatus::from_str(&status)?,
            bytes_written: i64_to_u64(bytes_written, "transfer.bytes_written")?,
            blake3: blake3.as_deref().map(AssetId::from_hex).transpose()?,
            attempts: u32::try_from(attempts).map_err(|_| {
                TransferError::Journal(format!("invalid transfer.attempts: {attempts}"))
            })?,
            retryable: retryable != 0,
            last_error,
            updated_at_ns,
        })
    })())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn wal_mode_batched_commits_and_seen_cursor() {
        let dir = TempDir::new().unwrap();
        let store = SqliteJournal::open(dir.path().join("journal.db")).unwrap();
        assert_eq!(store.journal_mode().unwrap(), "wal");

        let journal = store
            .batched(BatchConfig {
                max_batch_size: 64,
                flush_interval: Duration::from_millis(200),
                queue_capacity: 256,
            })
            .unwrap();

        let src = EndpointUri::parse("file:///card").unwrap();
        let dst = EndpointUri::parse("file:///archive").unwrap();
        for i in 0..50u32 {
            journal
                .record_transfer(TransferRecord {
                    source_uri: src.clone(),
                    source_key: format!("IMG_{i:04}.DNG"),
                    dest_uri: dst.clone(),
                    dest_key: format!("2026/IMG_{i:04}.dng"),
                    source_size_bytes: Some(100),
                    source_mtime_ns: Some(1),
                    source_etag: None,
                    status: if i == 7 {
                        TransferStatus::Failed
                    } else {
                        TransferStatus::Committed
                    },
                    bytes_written: if i == 7 { 0 } else { 100 },
                    blake3: None,
                    attempts: 1,
                    retryable: i == 7,
                    last_error: (i == 7).then(|| "transient timeout".to_owned()),
                    updated_at_ns: now_unix_ns(),
                })
                .unwrap();
        }
        journal
            .record_seen(SeenEntry {
                source_uri: src.clone(),
                key: "IMG_0000.DNG".to_owned(),
                size_bytes: Some(100),
                mtime_ns: Some(1),
                etag: Some("\"v1\"".to_owned()),
                blake3: None,
                updated_at_ns: now_unix_ns(),
            })
            .unwrap();
        journal
            .set_source_etag(src.clone(), Some("\"list-v1\"".to_owned()))
            .unwrap();
        journal.flush().unwrap();

        assert_eq!(journal.ops_committed(), 52);
        assert!(
            journal.commits_executed() < 10,
            "expected batched micro-commits, got {}",
            journal.commits_executed()
        );

        let summary = store.summary().unwrap();
        assert_eq!(summary.seen_entries, 1);
        assert_eq!(summary.committed, 49);
        assert_eq!(summary.failed, 1);
        assert_eq!(summary.retryable_failed, 1);
        assert_eq!(store.list_retryable_transfers().unwrap().len(), 1);
        assert_eq!(
            store.get_source_etag(&src).unwrap().as_deref(),
            Some("\"list-v1\"")
        );
    }
}
