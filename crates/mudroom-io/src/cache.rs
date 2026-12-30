use std::collections::BTreeSet;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mudroom_core::{
    AssetId, CacheResidency, CacheSlotState, CacheTier, CollisionPolicy, EndpointUri, LocationId,
    LocationKind, ReadThroughCacheStatus, RelPath, Result, TransferError, WalUploadRecord,
    WalUploadStatus, redact_uri_credentials,
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use tempfile::NamedTempFile;

use crate::{
    CommitOutcome, DestEndpoint, SourceEndpoint, TransportEngine, io_err, lock, now_unix_ns,
};

const CACHE_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS read_through_cache (
    asset_id TEXT NOT NULL,
    tier TEXT NOT NULL,
    byte_len INTEGER NOT NULL,
    cache_path TEXT NOT NULL,
    pinned INTEGER NOT NULL DEFAULT 0,
    cached_at_ms INTEGER NOT NULL,
    last_accessed_ms INTEGER NOT NULL,
    access_seq INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (asset_id, tier)
);
CREATE INDEX IF NOT EXISTS idx_cache_lru
    ON read_through_cache (pinned, access_seq ASC, last_accessed_ms ASC, cached_at_ms ASC);
CREATE TABLE IF NOT EXISTS wal_upload_queue (
    id TEXT PRIMARY KEY,
    source_path TEXT NOT NULL,
    asset_id TEXT,
    dest_uri TEXT NOT NULL,
    dest_key TEXT NOT NULL,
    collision TEXT NOT NULL,
    expected_bytes INTEGER,
    expected_blake3 TEXT,
    status TEXT NOT NULL,
    attempts INTEGER NOT NULL DEFAULT 0,
    last_error TEXT,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_wal_upload_status
    ON wal_upload_queue (status, created_at_ms ASC);";

fn ensure_cache_schema_on(conn: &Connection) -> Result<()> {
    conn.execute_batch(CACHE_SCHEMA).map_err(cerr)?;
    let has_seq: bool = {
        let mut stmt = conn
            .prepare("PRAGMA table_info(read_through_cache)")
            .map_err(cerr)?;
        let cols = stmt
            .query_map([], |r| r.get::<_, String>(1))
            .map_err(cerr)?;
        let mut found = false;
        for c in cols {
            if c.map_err(cerr)? == "access_seq" {
                found = true;
                break;
            }
        }
        found
    };
    if !has_seq {
        conn.execute(
            "ALTER TABLE read_through_cache ADD COLUMN access_seq INTEGER NOT NULL DEFAULT 0",
            [],
        )
        .map_err(cerr)?;
        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_cache_lru \
             ON read_through_cache (pinned, access_seq ASC, last_accessed_ms ASC, cached_at_ms ASC)",
            [],
        )
        .map_err(cerr)?;
    }
    Ok(())
}

fn cerr(e: impl std::fmt::Display) -> TransferError {
    TransferError::Journal(e.to_string())
}

fn now_ms() -> i64 {
    now_unix_ns() / 1_000_000
}

#[derive(Clone)]
pub struct CacheSourceCandidate {
    pub location_id: LocationId,
    pub location_name: String,
    pub kind: LocationKind,
    pub endpoint: Option<Arc<dyn SourceEndpoint>>,
    pub rel_path: RelPath,
    pub online: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum CacheFetchOutcome {
    Hit {
        path: PathBuf,
        bytes: u64,
    },
    Fetched {
        path: PathBuf,
        bytes: u64,
        from_location_id: LocationId,
        from_location_name: String,
    },
    OfflineMiss {
        known_locations: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheEntryInfo {
    pub asset_id: AssetId,
    pub tier: CacheTier,
    pub byte_len: u64,
    pub cache_path: PathBuf,
    pub pinned: bool,
    pub cached_at_ms: i64,
    pub last_accessed_ms: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachePruneReport {
    pub evicted_entries: usize,
    pub freed_bytes: u64,
    pub remaining_bytes: u64,
    pub pinned_bytes_retained: u64,
}

#[derive(Clone)]
pub struct ReadThroughMediaCache {
    cache_root: PathBuf,
    max_bytes: u64,
    conn: Arc<Mutex<Connection>>,
}

impl ReadThroughMediaCache {
    pub fn open(cache_root: impl AsRef<Path>, max_bytes: u64) -> Result<Self> {
        let root = cache_root.as_ref().to_path_buf();
        fs::create_dir_all(&root).map_err(|e| io_err("create cache root", e))?;
        let db_path = root.join("cache_index.sqlite");
        let conn = Connection::open(&db_path).map_err(cerr)?;
        conn.busy_timeout(Duration::from_secs(5)).map_err(cerr)?;
        let mode: String = conn
            .query_row("PRAGMA journal_mode = WAL;", [], |r| r.get(0))
            .map_err(cerr)?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(cerr(format!("expected WAL mode, got '{mode}'")));
        }
        conn.execute_batch("PRAGMA synchronous = NORMAL; PRAGMA foreign_keys = ON;")
            .map_err(cerr)?;
        Self::from_shared_connection(root, max_bytes, Arc::new(Mutex::new(conn)))
    }

    pub fn from_shared_connection(
        cache_root: impl AsRef<Path>,
        max_bytes: u64,
        conn: Arc<Mutex<Connection>>,
    ) -> Result<Self> {
        if max_bytes == 0 {
            return Err(TransferError::InvalidConfig(
                "read_through_cache max_bytes must be >= 1".into(),
            ));
        }
        let root = cache_root.as_ref().to_path_buf();
        fs::create_dir_all(&root).map_err(|e| io_err("create cache root", e))?;
        {
            let guard = lock(&conn);
            ensure_cache_schema_on(&guard)?;
        }
        Ok(Self {
            cache_root: root,
            max_bytes,
            conn,
        })
    }

    pub fn cache_root(&self) -> &Path {
        &self.cache_root
    }

    pub const fn max_bytes(&self) -> u64 {
        self.max_bytes
    }

    pub fn set_max_bytes(&mut self, max_bytes: u64) -> Result<()> {
        if max_bytes == 0 {
            return Err(TransferError::InvalidConfig(
                "read_through_cache max_bytes must be >= 1".into(),
            ));
        }
        self.max_bytes = max_bytes;
        Ok(())
    }

    fn slot_path(&self, asset_id: AssetId, tier: CacheTier) -> PathBuf {
        let hex = asset_id.to_hex();
        self.cache_root
            .join(&hex[..2])
            .join(format!("{hex}.{}", tier.ext()))
    }

    fn next_access_seq(conn: &Connection) -> Result<i64> {
        let cur: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(access_seq), 0) FROM read_through_cache",
                [],
                |r| r.get(0),
            )
            .map_err(cerr)?;
        Ok(cur.saturating_add(1))
    }

    fn pinned_bytes_for_insert(&self, exclude: (AssetId, CacheTier)) -> Result<u64> {
        let guard = lock(&self.conn);
        let mut stmt = guard
            .prepare("SELECT asset_id, tier, byte_len FROM read_through_cache WHERE pinned != 0")
            .map_err(cerr)?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })
            .map_err(cerr)?;
        let ex_hex = exclude.0.to_hex();
        let ex_tier = exclude.1.as_str();
        let mut sum = 0u64;
        for row in rows {
            let (aid, t, bl) = row.map_err(cerr)?;
            if aid == ex_hex && t == ex_tier {
                continue;
            }
            sum = sum.saturating_add(u64::try_from(bl).unwrap_or(0));
        }
        Ok(sum)
    }

    fn checked_slot_unlink_path(
        &self,
        asset_id: AssetId,
        tier: CacheTier,
        stored_path: &str,
    ) -> Option<PathBuf> {
        let expected = self.slot_path(asset_id, tier);
        if expected.starts_with(&self.cache_root) && Path::new(stored_path) == expected.as_path() {
            Some(expected)
        } else {
            None
        }
    }

    pub fn get(&self, asset_id: AssetId, tier: CacheTier) -> Result<Option<(PathBuf, u64)>> {
        let guard = lock(&self.conn);
        let row: Option<(String, i64)> = guard
            .query_row(
                "SELECT cache_path, byte_len FROM read_through_cache WHERE asset_id = ?1 AND tier = ?2",
                params![asset_id.to_hex(), tier.as_str()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(cerr)?;
        let Some((path_str, byte_len)) = row else {
            return Ok(None);
        };
        let path = PathBuf::from(&path_str);
        if !path.starts_with(&self.cache_root) || !path.is_file() {
            if !path.is_file() {
                let _ = guard.execute(
                    "DELETE FROM read_through_cache WHERE asset_id = ?1 AND tier = ?2",
                    params![asset_id.to_hex(), tier.as_str()],
                );
            }
            return Ok(None);
        }
        let ts = now_ms();
        let seq = Self::next_access_seq(&guard)?;
        guard
            .execute(
                "UPDATE read_through_cache SET last_accessed_ms = ?1, access_seq = ?2 \
                 WHERE asset_id = ?3 AND tier = ?4",
                params![ts, seq, asset_id.to_hex(), tier.as_str()],
            )
            .map_err(cerr)?;
        Ok(Some((path, u64::try_from(byte_len).unwrap_or(0))))
    }

    pub fn put_bytes(
        &self,
        asset_id: AssetId,
        tier: CacheTier,
        bytes: &[u8],
        pin: bool,
    ) -> Result<PathBuf> {
        if tier == CacheTier::FullOriginal {
            let got = AssetId(blake3::hash(bytes));
            if got != asset_id {
                return Err(TransferError::DigestMismatch(format!(
                    "cache put {asset_id}: got {got}"
                )));
            }
        }
        let len = bytes.len() as u64;
        if !pin {
            let pinned = self.pinned_bytes_for_insert((asset_id, tier))?;
            if pinned.saturating_add(len) > self.max_bytes {
                return Err(TransferError::InvalidConfig(format!(
                    "cache entry ({len}B) exceeds remaining unpinned budget ({}B)",
                    self.max_bytes.saturating_sub(pinned)
                )));
            }
        }
        let dest = self.slot_path(asset_id, tier);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(|e| io_err("create cache bucket dir", e))?;
        }
        let mut tmp = NamedTempFile::new_in(dest.parent().unwrap_or(&self.cache_root))
            .map_err(|e| io_err("cache temp file", e))?;
        tmp.write_all(bytes).map_err(|e| io_err("cache write", e))?;
        tmp.flush().map_err(|e| io_err("cache flush", e))?;
        tmp.persist(&dest)
            .map_err(|e| io_err("cache persist", e.error))?;

        let ts = now_ms();
        {
            let guard = lock(&self.conn);
            let seq = Self::next_access_seq(&guard)?;
            guard
                .execute(
                    "INSERT INTO read_through_cache \
                     (asset_id, tier, byte_len, cache_path, pinned, cached_at_ms, last_accessed_ms, access_seq) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) \
                     ON CONFLICT(asset_id, tier) DO UPDATE SET \
                       byte_len = excluded.byte_len, \
                       cache_path = excluded.cache_path, \
                       pinned = MAX(read_through_cache.pinned, excluded.pinned), \
                       last_accessed_ms = excluded.last_accessed_ms, \
                       access_seq = excluded.access_seq",
                    params![
                        asset_id.to_hex(),
                        tier.as_str(),
                        i64::try_from(len).unwrap_or(i64::MAX),
                        dest.to_string_lossy().as_ref(),
                        i64::from(pin),
                        ts,
                        ts,
                        seq,
                    ],
                )
                .map_err(cerr)?;
        }
        self.prune_excluding(self.max_bytes, Some((asset_id, tier)))?;
        Ok(dest)
    }

    pub fn fetch_or_get(
        &self,
        asset_id: AssetId,
        tier: CacheTier,
        sources: &[CacheSourceCandidate],
    ) -> Result<CacheFetchOutcome> {
        if let Some((path, bytes)) = self.get(asset_id, tier)? {
            return Ok(CacheFetchOutcome::Hit { path, bytes });
        }

        let mut ranked: Vec<&CacheSourceCandidate> = sources
            .iter()
            .filter(|s| s.online && s.endpoint.is_some())
            .collect();
        ranked.sort_by_key(|s| location_priority(s.kind));

        for cand in ranked {
            let Some(ref ep) = cand.endpoint else {
                continue;
            };
            let Ok(mut opened) = ep.open_stream(&cand.rel_path) else {
                continue;
            };
            let dest = self.slot_path(asset_id, tier);
            let Some(parent) = dest.parent() else {
                continue;
            };
            fs::create_dir_all(parent).map_err(|e| io_err("create cache bucket dir", e))?;
            let mut tmp = NamedTempFile::new_in(parent).map_err(|e| io_err("cache stage", e))?;
            let mut hasher = blake3::Hasher::new();
            let mut buf = [0u8; 64 * 1024];
            let mut total = 0u64;
            let mut read_err = false;
            loop {
                match opened.reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        hasher.update(&buf[..n]);
                        tmp.write_all(&buf[..n])
                            .map_err(|e| io_err("cache write", e))?;
                        total = total.saturating_add(n as u64);
                    }
                    Err(_) => {
                        read_err = true;
                        break;
                    }
                }
            }
            if read_err {
                continue;
            }
            tmp.flush().map_err(|e| io_err("cache flush", e))?;
            if tier == CacheTier::FullOriginal {
                let got = AssetId(hasher.finalize());
                if got != asset_id {
                    return Err(TransferError::DigestMismatch(format!(
                        "read-through cache {asset_id} from {}: got {got}",
                        cand.location_name
                    )));
                }
            }
            let pinned = self.pinned_bytes_for_insert((asset_id, tier))?;
            if pinned.saturating_add(total) > self.max_bytes {
                return Err(TransferError::InvalidConfig(format!(
                    "cache entry ({total}B) exceeds remaining unpinned budget ({}B)",
                    self.max_bytes.saturating_sub(pinned)
                )));
            }
            tmp.persist(&dest)
                .map_err(|e| io_err("cache persist", e.error))?;
            let ts = now_ms();
            {
                let guard = lock(&self.conn);
                let seq = Self::next_access_seq(&guard)?;
                guard
                    .execute(
                        "INSERT INTO read_through_cache \
                         (asset_id, tier, byte_len, cache_path, pinned, cached_at_ms, last_accessed_ms, access_seq) \
                         VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6, ?7) \
                         ON CONFLICT(asset_id, tier) DO UPDATE SET \
                           byte_len = excluded.byte_len, \
                           cache_path = excluded.cache_path, \
                           last_accessed_ms = excluded.last_accessed_ms, \
                           access_seq = excluded.access_seq",
                        params![
                            asset_id.to_hex(),
                            tier.as_str(),
                            i64::try_from(total).unwrap_or(i64::MAX),
                            dest.to_string_lossy().as_ref(),
                            ts,
                            ts,
                            seq,
                        ],
                    )
                    .map_err(cerr)?;
            }
            self.prune_excluding(self.max_bytes, Some((asset_id, tier)))?;
            return Ok(CacheFetchOutcome::Fetched {
                path: dest,
                bytes: total,
                from_location_id: cand.location_id.clone(),
                from_location_name: cand.location_name.clone(),
            });
        }

        let known_locations: Vec<String> = sources
            .iter()
            .map(|s| format!("{} ({})", s.location_name, s.rel_path))
            .collect();
        Ok(CacheFetchOutcome::OfflineMiss { known_locations })
    }

    pub fn pin(&self, asset_id: AssetId, tier: CacheTier) -> Result<bool> {
        self.set_pinned(asset_id, tier, true)
    }

    pub fn unpin(&self, asset_id: AssetId, tier: CacheTier) -> Result<bool> {
        self.set_pinned(asset_id, tier, false)
    }

    fn set_pinned(&self, asset_id: AssetId, tier: CacheTier, pinned: bool) -> Result<bool> {
        let guard = lock(&self.conn);
        let n = guard
            .execute(
                "UPDATE read_through_cache SET pinned = ?1 WHERE asset_id = ?2 AND tier = ?3",
                params![i64::from(pinned), asset_id.to_hex(), tier.as_str()],
            )
            .map_err(cerr)?;
        Ok(n > 0)
    }

    pub fn evict(&self, asset_id: AssetId, tier: Option<CacheTier>) -> Result<u64> {
        let mut guard = lock(&self.conn);
        let tx = guard
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(cerr)?;
        let rows: Vec<(String, i64, String)> = {
            let mut out = Vec::new();
            match tier {
                Some(t) => {
                    let mut stmt = tx
                        .prepare(
                            "SELECT tier, byte_len, cache_path FROM read_through_cache \
                             WHERE asset_id = ?1 AND tier = ?2",
                        )
                        .map_err(cerr)?;
                    let rs = stmt
                        .query_map(params![asset_id.to_hex(), t.as_str()], |r| {
                            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                        })
                        .map_err(cerr)?;
                    for r in rs {
                        out.push(r.map_err(cerr)?);
                    }
                }
                None => {
                    let mut stmt = tx
                        .prepare(
                            "SELECT tier, byte_len, cache_path FROM read_through_cache WHERE asset_id = ?1",
                        )
                        .map_err(cerr)?;
                    let rs = stmt
                        .query_map([asset_id.to_hex()], |r| {
                            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
                        })
                        .map_err(cerr)?;
                    for r in rs {
                        out.push(r.map_err(cerr)?);
                    }
                }
            }
            out
        };
        let mut freed = 0u64;
        let mut to_unlink = Vec::new();
        for (tier_str, bytes, path) in rows {
            let parsed_tier: CacheTier = tier_str.parse()?;
            let Some(safe_path) = self.checked_slot_unlink_path(asset_id, parsed_tier, &path)
            else {
                continue;
            };
            tx.execute(
                "DELETE FROM read_through_cache WHERE asset_id = ?1 AND tier = ?2",
                params![asset_id.to_hex(), tier_str],
            )
            .map_err(cerr)?;
            to_unlink.push(safe_path);
            freed = freed.saturating_add(u64::try_from(bytes).unwrap_or(0));
        }
        tx.commit().map_err(cerr)?;
        drop(guard);
        for p in to_unlink {
            let _ = fs::remove_file(p);
        }
        Ok(freed)
    }

    pub fn prune_to_budget(&self) -> Result<CachePruneReport> {
        self.prune(self.max_bytes)
    }

    pub fn prune(&self, target_max_bytes: u64) -> Result<CachePruneReport> {
        self.prune_excluding(target_max_bytes, None)
    }

    fn prune_excluding(
        &self,
        target_max_bytes: u64,
        exclude: Option<(AssetId, CacheTier)>,
    ) -> Result<CachePruneReport> {
        let mut guard = lock(&self.conn);
        let tx = guard
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(cerr)?;
        let rows: Vec<(String, String, i64, String, i64)> = {
            let mut stmt = tx
                .prepare(
                    "SELECT asset_id, tier, byte_len, cache_path, pinned \
                     FROM read_through_cache \
                     ORDER BY pinned ASC, access_seq ASC, last_accessed_ms ASC, cached_at_ms ASC, asset_id ASC",
                )
                .map_err(cerr)?;
            let rs = stmt
                .query_map([], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                })
                .map_err(cerr)?;
            let mut out = Vec::new();
            for r in rs {
                out.push(r.map_err(cerr)?);
            }
            out
        };

        let mut total_bytes: u64 = rows
            .iter()
            .map(|r| u64::try_from(r.2).unwrap_or(0))
            .fold(0u64, u64::saturating_add);
        let pinned_bytes_retained: u64 = rows
            .iter()
            .filter(|r| r.4 != 0)
            .map(|r| u64::try_from(r.2).unwrap_or(0))
            .fold(0u64, u64::saturating_add);

        let mut evicted_entries = 0usize;
        let mut freed_bytes = 0u64;
        let mut to_unlink = Vec::new();
        let ex_hex = exclude.as_ref().map(|(a, _)| a.to_hex());
        let ex_tier = exclude.as_ref().map(|(_, t)| t.as_str());

        for (aid, tier_str, byte_len, path, pinned) in rows {
            if total_bytes <= target_max_bytes {
                break;
            }
            if pinned != 0 {
                continue;
            }
            if ex_hex.as_deref() == Some(aid.as_str()) && ex_tier == Some(tier_str.as_str()) {
                continue;
            }
            let Ok(parsed_aid) = AssetId::from_hex(&aid) else {
                continue;
            };
            let Ok(parsed_tier) = tier_str.parse::<CacheTier>() else {
                continue;
            };
            let Some(safe_path) = self.checked_slot_unlink_path(parsed_aid, parsed_tier, &path)
            else {
                continue;
            };
            let b = u64::try_from(byte_len).unwrap_or(0);
            tx.execute(
                "DELETE FROM read_through_cache WHERE asset_id = ?1 AND tier = ?2",
                params![aid, tier_str],
            )
            .map_err(cerr)?;
            to_unlink.push(safe_path);
            total_bytes = total_bytes.saturating_sub(b);
            freed_bytes = freed_bytes.saturating_add(b);
            evicted_entries += 1;
        }
        tx.commit().map_err(cerr)?;
        drop(guard);
        for p in to_unlink {
            let _ = fs::remove_file(p);
        }
        Ok(CachePruneReport {
            evicted_entries,
            freed_bytes,
            remaining_bytes: total_bytes,
            pinned_bytes_retained,
        })
    }

    pub fn residency(&self, asset_id: AssetId) -> Result<CacheResidency> {
        let guard = lock(&self.conn);
        let mut stmt = guard
            .prepare(
                "SELECT tier, byte_len, cache_path, pinned, cached_at_ms \
                 FROM read_through_cache WHERE asset_id = ?1",
            )
            .map_err(cerr)?;
        let rows = stmt
            .query_map([asset_id.to_hex()], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            })
            .map_err(cerr)?;

        let mut res = CacheResidency::default();
        for row in rows {
            let (tier_str, byte_len, path, pinned, cached_at_ms) = row.map_err(cerr)?;
            if !Path::new(&path).is_file() {
                continue;
            }
            let slot = if pinned != 0 {
                CacheSlotState::Pinned {
                    bytes: u64::try_from(byte_len).unwrap_or(0),
                    path: Some(path),
                    cached_at_ms,
                }
            } else {
                CacheSlotState::Cached {
                    bytes: u64::try_from(byte_len).unwrap_or(0),
                    path: Some(path),
                    cached_at_ms,
                }
            };
            match tier_str.parse::<CacheTier>() {
                Ok(CacheTier::EmbeddedPreview) => res.embedded_preview = slot,
                Ok(CacheTier::SmartProxy512) => res.smart_proxy_512 = slot,
                Ok(CacheTier::SmartProxy2048) => res.smart_proxy_2048 = slot,
                Ok(CacheTier::FullOriginal) => res.full_original = slot,
                Err(_) => {}
            }
        }
        Ok(res)
    }

    pub fn list_entries(&self) -> Result<Vec<CacheEntryInfo>> {
        let guard = lock(&self.conn);
        let mut stmt = guard
            .prepare(
                "SELECT asset_id, tier, byte_len, cache_path, pinned, cached_at_ms, last_accessed_ms \
                 FROM read_through_cache ORDER BY last_accessed_ms DESC, asset_id ASC",
            )
            .map_err(cerr)?;
        let rows = stmt
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, i64>(6)?,
                ))
            })
            .map_err(cerr)?;
        let mut out = Vec::new();
        for row in rows {
            let (aid, tier, byte_len, path, pinned, cached_at_ms, last_accessed_ms) =
                row.map_err(cerr)?;
            out.push(CacheEntryInfo {
                asset_id: AssetId::from_hex(&aid)?,
                tier: tier.parse()?,
                byte_len: u64::try_from(byte_len).unwrap_or(0),
                cache_path: PathBuf::from(path),
                pinned: pinned != 0,
                cached_at_ms,
                last_accessed_ms,
            });
        }
        Ok(out)
    }

    pub fn status(&self, pending_uploads: usize) -> Result<ReadThroughCacheStatus> {
        let entries = self.list_entries()?;
        let mut used_bytes = 0u64;
        let mut pinned_bytes = 0u64;
        let mut pinned_count = 0usize;
        for e in &entries {
            used_bytes = used_bytes.saturating_add(e.byte_len);
            if e.pinned {
                pinned_bytes = pinned_bytes.saturating_add(e.byte_len);
                pinned_count += 1;
            }
        }
        Ok(ReadThroughCacheStatus {
            cache_root: self.cache_root.to_string_lossy().into_owned(),
            max_bytes: self.max_bytes,
            used_bytes,
            pinned_bytes,
            entry_count: entries.len(),
            pinned_count,
            pending_uploads,
        })
    }
}

const fn location_priority(kind: LocationKind) -> u8 {
    match kind {
        LocationKind::LocalDisk => 0,
        LocationKind::RemovableMedia => 1,
        LocationKind::Nas => 2,
        LocationKind::Http => 3,
        LocationKind::Cloud => 4,
    }
}

#[derive(Debug, Clone)]
pub struct EnqueueWalUpload {
    pub id: Option<String>,
    pub source_path: PathBuf,
    pub asset_id: Option<AssetId>,
    pub dest_uri: EndpointUri,
    pub dest_key: RelPath,
    pub collision: CollisionPolicy,
    pub expected_bytes: Option<u64>,
    pub expected_blake3: Option<AssetId>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WalFlushReport {
    pub attempted: usize,
    pub succeeded: usize,
    pub skipped_same_hash: usize,
    pub failed: usize,
    pub remaining_pending: usize,
    pub bytes_uploaded: u64,
    pub errors: Vec<String>,
}

#[derive(Clone)]
pub struct WalUploadQueue {
    conn: Arc<Mutex<Connection>>,
}

impl WalUploadQueue {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let p = path.as_ref();
        if let Some(d) = p.parent().filter(|d| !d.as_os_str().is_empty()) {
            fs::create_dir_all(d).map_err(cerr)?;
        }
        let c = Connection::open(p).map_err(cerr)?;
        c.busy_timeout(Duration::from_secs(5)).map_err(cerr)?;
        let mode: String = c
            .query_row("PRAGMA journal_mode = WAL;", [], |r| r.get(0))
            .map_err(cerr)?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(cerr(format!("expected WAL mode, got '{mode}'")));
        }
        c.execute_batch("PRAGMA synchronous = NORMAL; PRAGMA foreign_keys = ON;")
            .map_err(cerr)?;
        Self::from_shared_connection(Arc::new(Mutex::new(c)))
    }

    pub fn open_in_memory() -> Result<Self> {
        let c = Connection::open_in_memory().map_err(cerr)?;
        Self::from_shared_connection(Arc::new(Mutex::new(c)))
    }

    pub fn from_shared_connection(conn: Arc<Mutex<Connection>>) -> Result<Self> {
        {
            let guard = lock(&conn);
            Self::init_schema_on(&guard)?;
        }
        Ok(Self { conn })
    }

    pub fn init_schema_on(c: &Connection) -> Result<()> {
        ensure_cache_schema_on(c)
    }

    pub fn enqueue(&self, req: EnqueueWalUpload) -> Result<WalUploadRecord> {
        let ts = now_ms();
        let src_str = req.source_path.to_string_lossy().into_owned();
        let redacted_dest = redact_uri_credentials(req.dest_uri.as_str());
        let id = req.id.unwrap_or_else(|| {
            let h = blake3::hash(
                format!("{src_str}\0{redacted_dest}\0{}\0{ts}", req.dest_key).as_bytes(),
            );
            format!("wal-{}", &h.to_hex()[..16])
        });
        let rec = WalUploadRecord {
            id,
            source_path: src_str,
            asset_id: req.asset_id,
            dest_uri: EndpointUri::parse(&redacted_dest)?,
            dest_key: req.dest_key,
            collision: req.collision,
            expected_bytes: req.expected_bytes,
            expected_blake3: req.expected_blake3,
            status: WalUploadStatus::Pending,
            attempts: 0,
            last_error: None,
            created_at_ms: ts,
            updated_at_ms: ts,
        };
        let guard = lock(&self.conn);
        guard
            .execute(
                "INSERT OR REPLACE INTO wal_upload_queue \
                 (id, source_path, asset_id, dest_uri, dest_key, collision, expected_bytes, \
                  expected_blake3, status, attempts, last_error, created_at_ms, updated_at_ms) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                params![
                    rec.id,
                    rec.source_path,
                    rec.asset_id.map(|a| a.to_hex()),
                    rec.dest_uri.as_str(),
                    rec.dest_key.as_str(),
                    collision_str(rec.collision),
                    rec.expected_bytes
                        .map(|n| i64::try_from(n).unwrap_or(i64::MAX)),
                    rec.expected_blake3.map(|a| a.to_hex()),
                    rec.status.as_str(),
                    i64::from(rec.attempts),
                    rec.last_error,
                    rec.created_at_ms,
                    rec.updated_at_ms,
                ],
            )
            .map_err(cerr)?;
        Ok(rec)
    }

    pub fn get(&self, id: &str) -> Result<Option<WalUploadRecord>> {
        let guard = lock(&self.conn);
        let row = guard
            .query_row(
                "SELECT id, source_path, asset_id, dest_uri, dest_key, collision, expected_bytes, \
                 expected_blake3, status, attempts, last_error, created_at_ms, updated_at_ms \
                 FROM wal_upload_queue WHERE id = ?1",
                [id],
                decode_wal_row,
            )
            .optional()
            .map_err(cerr)?;
        row.transpose()
    }

    pub fn list_pending(&self) -> Result<Vec<WalUploadRecord>> {
        let guard = lock(&self.conn);
        let mut stmt = guard
            .prepare(
                "SELECT id, source_path, asset_id, dest_uri, dest_key, collision, expected_bytes, \
                 expected_blake3, status, attempts, last_error, created_at_ms, updated_at_ms \
                 FROM wal_upload_queue WHERE status != 'completed' \
                 ORDER BY created_at_ms ASC, id ASC",
            )
            .map_err(cerr)?;
        let rows = stmt.query_map([], decode_wal_row).map_err(cerr)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(cerr)??);
        }
        Ok(out)
    }

    pub fn list_all(&self, status: Option<WalUploadStatus>) -> Result<Vec<WalUploadRecord>> {
        let guard = lock(&self.conn);
        let mut stmt = guard
            .prepare(
                "SELECT id, source_path, asset_id, dest_uri, dest_key, collision, expected_bytes, \
                 expected_blake3, status, attempts, last_error, created_at_ms, updated_at_ms \
                 FROM wal_upload_queue WHERE (?1 IS NULL OR status = ?1) \
                 ORDER BY created_at_ms ASC, id ASC",
            )
            .map_err(cerr)?;
        let st_str = status.map(WalUploadStatus::as_str);
        let rows = stmt.query_map([st_str], decode_wal_row).map_err(cerr)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(cerr)??);
        }
        Ok(out)
    }

    pub fn pending_count(&self) -> Result<usize> {
        let guard = lock(&self.conn);
        let n: i64 = guard
            .query_row(
                "SELECT COUNT(*) FROM wal_upload_queue WHERE status != 'completed'",
                [],
                |r| r.get(0),
            )
            .map_err(cerr)?;
        Ok(usize::try_from(n).unwrap_or(0))
    }

    pub fn remove(&self, id: &str) -> Result<bool> {
        let guard = lock(&self.conn);
        let n = guard
            .execute("DELETE FROM wal_upload_queue WHERE id = ?1", [id])
            .map_err(cerr)?;
        Ok(n > 0)
    }

    pub fn flush_with(
        &self,
        engine: &TransportEngine,
        dest_opener: impl Fn(&EndpointUri) -> Result<Arc<dyn DestEndpoint>>,
    ) -> Result<WalFlushReport> {
        let pending = self.list_pending()?;
        let mut rep = WalFlushReport::default();
        let mut seen_ids = BTreeSet::new();
        for rec in pending {
            if !seen_ids.insert(rec.id.clone()) {
                continue;
            }
            rep.attempted += 1;
            self.mark_status(&rec.id, WalUploadStatus::InFlight, rec.attempts, None)?;
            match upload_one_wal(engine, &dest_opener, &rec) {
                Ok((bytes_written, skipped)) => {
                    self.mark_status(
                        &rec.id,
                        WalUploadStatus::Completed,
                        rec.attempts.saturating_add(1),
                        None,
                    )?;
                    rep.succeeded += 1;
                    if skipped {
                        rep.skipped_same_hash += 1;
                    }
                    rep.bytes_uploaded = rep.bytes_uploaded.saturating_add(bytes_written);
                }
                Err(err) => {
                    let msg = redact_uri_credentials(&err.to_string());
                    self.mark_status(
                        &rec.id,
                        WalUploadStatus::Failed,
                        rec.attempts.saturating_add(1),
                        Some(&msg),
                    )?;
                    rep.failed += 1;
                    rep.errors.push(format!("{}: {msg}", rec.id));
                }
            }
        }
        rep.remaining_pending = self.pending_count()?;
        Ok(rep)
    }

    fn mark_status(
        &self,
        id: &str,
        status: WalUploadStatus,
        attempts: u32,
        last_error: Option<&str>,
    ) -> Result<()> {
        let guard = lock(&self.conn);
        guard
            .execute(
                "UPDATE wal_upload_queue \
                 SET status = ?1, attempts = ?2, last_error = ?3, updated_at_ms = ?4 \
                 WHERE id = ?5",
                params![
                    status.as_str(),
                    i64::from(attempts),
                    last_error,
                    now_ms(),
                    id
                ],
            )
            .map_err(cerr)?;
        Ok(())
    }
}

fn upload_one_wal(
    engine: &TransportEngine,
    dest_opener: &impl Fn(&EndpointUri) -> Result<Arc<dyn DestEndpoint>>,
    rec: &WalUploadRecord,
) -> Result<(u64, bool)> {
    let src_path = Path::new(&rec.source_path);
    if !src_path.is_file() {
        return Err(TransferError::NotFound(format!(
            "wal source '{}' missing",
            rec.source_path
        )));
    }
    let dest = dest_opener(&rec.dest_uri)?;
    let cancel = engine.cancel_token();
    let mut sink = dest.open_staged_with(&rec.dest_key, true, Some(&cancel))?;
    let mut f = fs::File::open(src_path).map_err(|e| io_err("open wal source", e))?;
    let mut hasher = blake3::Hasher::new();
    let mut total = 0u64;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf).map_err(|e| io_err("read wal source", e))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
        sink.write_chunk(&buf[..n])
            .map_err(|e| crate::img_err("wal write chunk", e))?;
    }
    let digest = AssetId(hasher.finalize());
    if let Some(exp_len) = rec.expected_bytes
        && exp_len != total
    {
        sink.abort();
        return Err(TransferError::SizeMismatch(format!(
            "{}: expected {exp_len}, got {total}",
            rec.source_path
        )));
    }
    if let Some(exp_hash) = rec.expected_blake3
        && exp_hash != digest
    {
        sink.abort();
        return Err(TransferError::DigestMismatch(format!(
            "{}: expected {exp_hash}, got {digest}",
            rec.source_path
        )));
    }
    sink.finish()
        .map_err(|e| crate::img_err("wal finish sink", e))?;
    match sink.commit(&rec.dest_key, total, digest, rec.collision)? {
        CommitOutcome::Committed(committed_key, bytes) => {
            let meta = dest.stat(&committed_key)?.ok_or_else(|| {
                TransferError::NotFound(format!(
                    "wal dest verify {}: missing after commit",
                    committed_key
                ))
            })?;
            if let Some(sz) = meta.size_bytes
                && sz != total
            {
                return Err(TransferError::SizeMismatch(format!(
                    "wal dest verify {}: expected {total}, got {sz}",
                    committed_key
                )));
            }
            if let Some(got_b3) = meta.blake3
                && got_b3 != digest
            {
                return Err(TransferError::DigestMismatch(format!(
                    "wal dest verify {}: expected {digest}, got {got_b3}",
                    committed_key
                )));
            }
            Ok((bytes, false))
        }
        CommitOutcome::SkippedSameHash(_) => Ok((0, true)),
    }
}

const fn collision_str(c: CollisionPolicy) -> &'static str {
    match c {
        CollisionPolicy::SkipIfSameHash => "skip_if_same_hash",
        CollisionPolicy::AutoSuffix => "auto_suffix",
        CollisionPolicy::Overwrite => "overwrite",
        CollisionPolicy::Fail => "fail",
    }
}

fn decode_wal_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Result<WalUploadRecord>> {
    let id: String = r.get(0)?;
    let source_path: String = r.get(1)?;
    let asset_id_str: Option<String> = r.get(2)?;
    let dest_uri_str: String = r.get(3)?;
    let dest_key_str: String = r.get(4)?;
    let collision_str: String = r.get(5)?;
    let expected_bytes: Option<i64> = r.get(6)?;
    let expected_b3_str: Option<String> = r.get(7)?;
    let status_str: String = r.get(8)?;
    let attempts: i64 = r.get(9)?;
    let last_error: Option<String> = r.get(10)?;
    let created_at_ms: i64 = r.get(11)?;
    let updated_at_ms: i64 = r.get(12)?;

    Ok((|| {
        Ok(WalUploadRecord {
            id,
            source_path,
            asset_id: asset_id_str.as_deref().map(AssetId::from_hex).transpose()?,
            dest_uri: EndpointUri::parse(&dest_uri_str)?,
            dest_key: RelPath::parse(&dest_key_str)?,
            collision: collision_str.parse()?,
            expected_bytes: expected_bytes.and_then(|v| u64::try_from(v).ok()),
            expected_blake3: expected_b3_str
                .as_deref()
                .map(AssetId::from_hex)
                .transpose()?,
            status: status_str.parse()?,
            attempts: u32::try_from(attempts).unwrap_or(0),
            last_error,
            created_at_ms,
            updated_at_ms,
        })
    })())
}
