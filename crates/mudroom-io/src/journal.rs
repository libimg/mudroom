use std::path::Path;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mudroom_core::{
    EndpointUri, EntryMeta, JournalSummary, Result, TransferError, TransferRecord, TransferStatus,
};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde::{Serialize, de::DeserializeOwned};

use crate::{lock, now_unix_ns};

const JOURNAL_VERSION: &str = "2";
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS source_cursors (
    source_uri TEXT PRIMARY KEY, listing_etag TEXT, updated_at_ns INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS seen_entries (
    source_uri TEXT NOT NULL, key TEXT NOT NULL, payload TEXT NOT NULL,
    PRIMARY KEY (source_uri, key));
CREATE TABLE IF NOT EXISTS transfers (
    source_uri TEXT NOT NULL, source_key TEXT NOT NULL, dest_uri TEXT NOT NULL,
    status TEXT NOT NULL, retryable INTEGER NOT NULL, updated_at_ns INTEGER NOT NULL,
    payload TEXT NOT NULL, PRIMARY KEY (source_uri, source_key, dest_uri));
CREATE INDEX IF NOT EXISTS idx_transfers_status ON transfers (status, retryable, updated_at_ns);";

fn jerr(e: impl std::fmt::Display) -> TransferError {
    TransferError::Journal(e.to_string())
}
fn enc(v: &impl Serialize) -> Result<String> {
    serde_json::to_string(v).map_err(jerr)
}
fn dec<T: DeserializeOwned>(s: String) -> Result<T> {
    serde_json::from_str(&s).map_err(jerr)
}

/// Minimal SQLite `WAL` store for watcher `seen` cursors, listing `ETag`s, and resume checkpoints.
#[derive(Clone)]
pub struct SeenStore(Arc<Mutex<Connection>>);

impl SeenStore {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let p = path.as_ref();
        if let Some(d) = p.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(d).map_err(jerr)?;
        }
        Self::init(Connection::open(p).map_err(jerr)?, true)
    }
    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory().map_err(jerr)?, false)
    }
    /// Wraps a shared SQLite connection (e.g. unified `library.sqlite`) and ensures `SeenStore` tables exist.
    pub fn from_shared_connection(conn: Arc<Mutex<Connection>>) -> Result<Self> {
        {
            let guard = lock(&conn);
            Self::init_schema_on(&guard)?;
        }
        Ok(Self(conn))
    }
    /// Ensures the `SeenStore` tables (`meta`, `source_cursors`, `seen_entries`, `transfers`) exist on `c`.
    pub fn init_schema_on(c: &Connection) -> Result<()> {
        c.execute_batch(SCHEMA).map_err(jerr)?;
        let q = "SELECT value FROM meta WHERE key = 'schema_version'";
        let cur: Option<String> = c.query_row(q, [], |r| r.get(0)).optional().map_err(jerr)?;
        match cur.as_deref() {
            None => {
                let ins = "INSERT INTO meta VALUES ('schema_version', ?1)";
                c.execute(ins, [JOURNAL_VERSION]).map_err(jerr)?;
            }
            Some(JOURNAL_VERSION) => {}
            Some(v) => return Err(jerr(format!("schema_version {v} != {JOURNAL_VERSION}"))),
        }
        Ok(())
    }
    fn init(c: Connection, wal: bool) -> Result<Self> {
        c.busy_timeout(Duration::from_secs(5)).map_err(jerr)?;
        if wal {
            let r = c.query_row("PRAGMA journal_mode = WAL;", [], |r| r.get(0));
            let mode: String = r.map_err(jerr)?;
            if !mode.eq_ignore_ascii_case("wal") {
                return Err(jerr(format!("expected WAL mode, got '{mode}'")));
            }
        }
        let prag = "PRAGMA synchronous = NORMAL; PRAGMA foreign_keys = ON;";
        c.execute_batch(prag).map_err(jerr)?;
        Self::init_schema_on(&c)?;
        Ok(Self(Arc::new(Mutex::new(c))))
    }
    fn get_one<T: DeserializeOwned>(&self, q: &str, p: &[&str]) -> Result<Option<T>> {
        let c = lock(&self.0);
        let r = c.query_row(q, rusqlite::params_from_iter(p), |r| r.get(0));
        r.optional().map_err(jerr)?.map(dec).transpose()
    }
    pub fn journal_mode(&self) -> Result<String> {
        let c = lock(&self.0);
        let r = c.query_row("PRAGMA journal_mode;", [], |r| r.get(0));
        r.map_err(jerr)
    }
    pub fn get_source_etag(&self, src: &EndpointUri) -> Result<Option<String>> {
        let c = lock(&self.0);
        let q = "SELECT listing_etag FROM source_cursors WHERE source_uri = ?1";
        let r = c.query_row(q, [src.as_str()], |r| r.get(0)).optional();
        Ok(r.map_err(jerr)?.flatten())
    }
    pub fn set_source_etag(&self, src: &EndpointUri, etag: Option<&str>) -> Result<()> {
        let q = "INSERT OR REPLACE INTO source_cursors VALUES (?1, ?2, ?3)";
        let p = params![src.as_str(), etag, now_unix_ns()];
        lock(&self.0).execute(q, p).map_err(jerr).map(|_| ())
    }
    pub fn get_seen(&self, src: &EndpointUri, key: &str) -> Result<Option<EntryMeta>> {
        let q = "SELECT payload FROM seen_entries WHERE source_uri=?1 AND key=?2";
        self.get_one(q, &[src.as_str(), key])
    }
    pub fn list_seen(&self, src: &EndpointUri) -> Result<Vec<EntryMeta>> {
        let c = lock(&self.0);
        let q = "SELECT payload FROM seen_entries WHERE source_uri=?1 ORDER BY key";
        let mut st = c.prepare(q).map_err(jerr)?;
        let rows = st.query_map([src.as_str()], |r| r.get(0)).map_err(jerr)?;
        rows.map(|r| dec(r.map_err(jerr)?)).collect()
    }
    pub fn upsert_seen(&self, src: &EndpointUri, e: &EntryMeta) -> Result<()> {
        let q = "INSERT OR REPLACE INTO seen_entries VALUES (?1, ?2, ?3)";
        let p = params![src.as_str(), e.key, enc(e)?];
        lock(&self.0).execute(q, p).map_err(jerr).map(|_| ())
    }
    pub fn remove_seen(&self, src: &EndpointUri, key: &str) -> Result<()> {
        let q = "DELETE FROM seen_entries WHERE source_uri=?1 AND key=?2";
        let p = [src.as_str(), key];
        lock(&self.0).execute(q, p).map_err(jerr).map(|_| ())
    }
    pub fn is_watcher_seeded(&self, watcher_id: &str, src: &EndpointUri) -> Result<bool> {
        let key = format!("watcher_seeded:{watcher_id}:{}", src.as_str());
        let c = lock(&self.0);
        let r: Option<String> = c
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
            .optional()
            .map_err(jerr)?;
        Ok(r.is_some())
    }
    pub fn mark_watcher_seeded(&self, watcher_id: &str, src: &EndpointUri) -> Result<()> {
        let key = format!("watcher_seeded:{watcher_id}:{}", src.as_str());
        let c = lock(&self.0);
        c.execute(
            "INSERT OR REPLACE INTO meta (key, value) VALUES (?1, '1')",
            [key],
        )
        .map_err(jerr)
        .map(|_| ())
    }
    pub fn get_transfer(
        &self,
        s: &EndpointUri,
        k: &str,
        d: &EndpointUri,
    ) -> Result<Option<TransferRecord>> {
        let q =
            "SELECT payload FROM transfers WHERE source_uri=?1 AND source_key=?2 AND dest_uri=?3";
        self.get_one(q, &[s.as_str(), k, d.as_str()])
    }
    pub fn list_transfers_for_source(
        &self,
        s: &EndpointUri,
        k: &str,
    ) -> Result<Vec<TransferRecord>> {
        let c = lock(&self.0);
        let q = "SELECT payload FROM transfers WHERE source_uri=?1 AND source_key=?2";
        let mut stmt = c.prepare(q).map_err(jerr)?;
        let rows = stmt
            .query_map([s.as_str(), k], |r| r.get(0))
            .map_err(jerr)?;
        rows.map(|r| dec(r.map_err(jerr)?)).collect()
    }
    pub fn list_transfers(
        &self,
        st: Option<TransferStatus>,
        retry: bool,
        lim: usize,
    ) -> Result<Vec<TransferRecord>> {
        let c = lock(&self.0);
        let q = "SELECT payload FROM transfers WHERE (?1 IS NULL OR status=?1) \
                 AND (?2=0 OR retryable=1) ORDER BY updated_at_ns DESC, source_key, dest_uri LIMIT ?3";
        let mut stmt = c.prepare(q).map_err(jerr)?;
        let lim = i64::try_from(lim).unwrap_or(i64::MAX);
        let p = params![st.map(TransferStatus::as_str), retry, lim];
        let rows = stmt.query_map(p, |r| r.get(0)).map_err(jerr)?;
        rows.map(|r| dec(r.map_err(jerr)?)).collect()
    }
    pub fn list_retryable_transfers(&self) -> Result<Vec<TransferRecord>> {
        self.list_transfers(Some(TransferStatus::Failed), true, i64::MAX as usize)
    }
    /// Upsert transfer records atomically inside a single `IMMEDIATE` transaction.
    pub fn upsert_transfers(&self, recs: &[TransferRecord]) -> Result<()> {
        if recs.is_empty() {
            return Ok(());
        }
        let mut c = lock(&self.0);
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate);
        let tx = tx.map_err(jerr)?;
        let q = "INSERT OR REPLACE INTO transfers VALUES (?1,?2,?3,?4,?5,?6,?7)";
        {
            let mut st = tx.prepare_cached(q).map_err(jerr)?;
            for r in recs {
                let (o, j) = (&r.outcome, enc(r)?);
                let (su, du) = (r.source_uri.as_str(), o.dest_uri.as_str());
                let p = params![
                    su,
                    r.source.key,
                    du,
                    o.status.as_str(),
                    o.retryable,
                    r.updated_at_ns,
                    j
                ];
                st.execute(p).map_err(jerr)?;
            }
        }
        tx.commit().map_err(jerr)
    }
    pub fn summary(&self) -> Result<JournalSummary> {
        let c = lock(&self.0);
        let seen: i64 = c
            .query_row("SELECT COUNT(*) FROM seen_entries", [], |r| r.get(0))
            .map_err(jerr)?;
        let mut s = JournalSummary {
            seen_entries: seen as u64,
            ..Default::default()
        };
        let q = "SELECT status, retryable, COUNT(*) FROM transfers GROUP BY status, retryable";
        let mut st = c.prepare(q).map_err(jerr)?;
        let map = |r: &Row<'_>| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?, r.get(2)?));
        for row in st.query_map([], map).map_err(jerr)? {
            let (status, retry, n): (String, bool, i64) = row.map_err(jerr)?;
            let n = n as u64;
            match TransferStatus::from_str(&status).map_err(jerr)? {
                TransferStatus::Committed => s.committed += n,
                TransferStatus::Skipped => s.skipped += n,
                TransferStatus::Failed => {
                    s.failed += n;
                    s.retryable_failed += if retry { n } else { 0 };
                }
            }
        }
        Ok(s)
    }
}

#[cfg(test)]
mod tests {
    use mudroom_core::{AssetId, DestTransferOutcome, RelPath};

    use super::*;

    #[test]
    fn wal_mode_batched_upsert_seen_cursor_and_schema_guard() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("seen.db");
        let store = SeenStore::open(&path).unwrap();
        assert_eq!(store.journal_mode().unwrap(), "wal");

        let src = EndpointUri::parse("https://example.com/src").unwrap();
        let dst = EndpointUri::parse("file:///dst").unwrap();
        assert_eq!(store.get_source_etag(&src).unwrap(), None);
        store.set_source_etag(&src, Some("\"v1\"")).unwrap();
        assert_eq!(
            store.get_source_etag(&src).unwrap().as_deref(),
            Some("\"v1\"")
        );

        let e = EntryMeta {
            key: "a.dng".into(),
            size_bytes: Some(123),
            etag: Some("\"e1\"".into()),
            blake3: Some(AssetId::from_bytes([7; 32])),
            ..Default::default()
        };
        store.upsert_seen(&src, &e).unwrap();
        assert_eq!(store.get_seen(&src, "a.dng").unwrap().as_ref(), Some(&e));
        assert_eq!(store.list_seen(&src).unwrap().len(), 1);

        let recs: Vec<TransferRecord> = (0..10)
            .map(|i| {
                let k = format!("f_{i}.dng");
                let failed = i == 9;
                TransferRecord {
                    source_uri: src.clone(),
                    source: EntryMeta::new(&k),
                    outcome: DestTransferOutcome {
                        dest_uri: dst.clone(),
                        dest_key: Some(RelPath::parse(&k).unwrap()),
                        status: if failed {
                            TransferStatus::Failed
                        } else {
                            TransferStatus::Committed
                        },
                        bytes_written: if failed { 0 } else { 10 },
                        retryable: failed,
                        error: failed.then(|| "boom".into()),
                    },
                    blake3: None,
                    attempts: 1,
                    updated_at_ns: i,
                }
            })
            .collect();
        store.upsert_transfers(&recs).unwrap();
        let sum = store.summary().unwrap();
        assert_eq!(
            (
                sum.seen_entries,
                sum.committed,
                sum.failed,
                sum.retryable_failed
            ),
            (1, 9, 1, 1)
        );
        assert_eq!(store.list_retryable_transfers().unwrap().len(), 1);

        store.remove_seen(&src, "a.dng").unwrap();
        assert_eq!(store.get_seen(&src, "a.dng").unwrap(), None);
        drop(store);

        // Older/mismatched schema_version fails loudly instead of silently reading bad columns.
        let old = dir.path().join("old.db");
        let c = Connection::open(&old).unwrap();
        c.execute_batch(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO meta VALUES ('schema_version', '1');",
        )
        .unwrap();
        drop(c);
        assert!(SeenStore::open(&old).is_err());
    }
}
