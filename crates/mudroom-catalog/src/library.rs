//! Unified local-first `Library` state (`I/O` + `Catalog` + `Edit`), zero-config SQLite
//! onboarding, Git-model `mirror`, `migrate`, `merge`, `split`, and the `io <-> catalog` bridge.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use mudroom_core::{
    AssetId, CommittedTransfer, EndpointScheme, EndpointUri, IndexedFileRecord, LocationDef,
    LocationId, LocationKind, LocationPresence, LocationRecord, LocationUsageRole, MudroomConfig,
    ReachabilityState, RelPath, RepoBackendKind, RepoRemote, RepoRole, RepoSyncStatus, SyncHealth,
    TransferError, TransferMode, WatcherId, WatcherSpec, WorkspaceDoc, WorkspaceDocKey,
    normalize_location_uri_prefix, normalize_volume_identity, parse_query, redact_uri_credentials,
    resolve_library_path_pure, upsert_location_alias_toml, uri_has_inline_password,
};
use mudroom_io::{
    HttpConfig, ListingResult, ReadThroughMediaCache, SeenStore, TransferCommitObserver,
    WalUploadQueue, open_source_with,
};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

pub use crate::crdt::deterministic_conflict_variant_id;
use crate::{
    adapter::{CatalogFormat, ImportOptions, import_with_format},
    common::{hash_file_blake3, make_event, now_unix_ms},
    crdt::{
        CatalogEvent, CatalogOp, CatalogState, HlcClock, HlcTimestamp,
        validate_workspace_doc_fields,
    },
    edit::ConflictPolicy,
    error::{CatalogError, Result, write_atomic},
    matching::{
        IngestActionKind, MatchOptions, MatchOutcome, ProbedMediaFile,
        match_fingerprint_against_state, probe_media_file,
    },
    model::{
        ActorId, AssetKey, BatchId, BatchMeta, CollectionId, CollectionKind, CollectionRole,
        ConflictResolutionChoice, LinkActionKind, LinkSuggestion, LinkSuggestionStatus,
        LocationBinding, LocationKey, LocationRole, ProposalId, ReplicaKey, ReplicaState,
        SmartPredicate, TagKey, TagProvenance, TagValue, VariantConflict, VariantId, VariantRef,
    },
    proposal::{
        AcceptProposalReport, ProposalConflictOverride, ProposalDiff, ProposalStatus, ProposedOp,
        StagedProposal, TargetRegisterKey, compute_proposal_diff, plan_accept_proposal,
    },
    store::{CatalogStore, SqliteCatalogStore},
    sync::{pull_from_remote, push_to_remote, remote_sync_status_opfile, sync_with_remote},
};

const LIBRARY_SCHEMA_VERSION: &str = "3";

const LIBRARY_SQLITE_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS library_meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS location_registry (
    location_id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    kind TEXT NOT NULL,
    redacted_uri TEXT NOT NULL,
    volume_identity TEXT,
    role TEXT NOT NULL,
    auth_binding TEXT,
    reachability_json TEXT NOT NULL,
    last_online_ms INTEGER,
    indexed_file_count INTEGER NOT NULL DEFAULT 0,
    indexed_total_bytes INTEGER NOT NULL DEFAULT 0,
    updated_at_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS location_index (
    location_id TEXT NOT NULL,
    rel_path TEXT NOT NULL,
    byte_len INTEGER,
    mtime_ns INTEGER,
    etag TEXT,
    asset_id TEXT,
    sidecar_path TEXT,
    sidecar_blake3 TEXT,
    presence TEXT NOT NULL,
    last_seen_ms INTEGER NOT NULL,
    PRIMARY KEY (location_id, rel_path)
);
CREATE INDEX IF NOT EXISTS idx_location_index_asset_id ON location_index (asset_id);
CREATE TABLE IF NOT EXISTS watcher_specs (
    watcher_id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    enabled INTEGER NOT NULL,
    spec_json TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS repo_remotes (
    name TEXT PRIMARY KEY,
    catalog_id TEXT NOT NULL,
    kind TEXT NOT NULL,
    redacted_uri TEXT NOT NULL,
    auth_env TEXT,
    role TEXT NOT NULL,
    auto_sync INTEGER NOT NULL,
    priority INTEGER NOT NULL,
    remote_watermarks_json TEXT NOT NULL DEFAULT '{}',
    last_synced_ms INTEGER
);
CREATE TABLE IF NOT EXISTS remote_sync_state (
    remote_name TEXT NOT NULL,
    actor_id TEXT NOT NULL,
    max_contiguous_seq INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (remote_name, actor_id)
);
CREATE TABLE IF NOT EXISTS applied_op_files (
    actor_id TEXT NOT NULL,
    seq INTEGER NOT NULL,
    hash TEXT NOT NULL,
    gz_bytes BLOB,
    applied_at_ms INTEGER NOT NULL,
    PRIMARY KEY (actor_id, seq)
);
CREATE TABLE IF NOT EXISTS staged_proposals (
    proposal_id TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    actor_id TEXT NOT NULL,
    created_wall_ms INTEGER NOT NULL,
    status_kind TEXT NOT NULL,
    status_json TEXT NOT NULL,
    source_json TEXT NOT NULL,
    base_revs_json TEXT NOT NULL,
    notes_json TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_staged_proposals_status_created
    ON staged_proposals (status_kind, created_wall_ms DESC);
CREATE TABLE IF NOT EXISTS staged_proposal_ops (
    proposal_id TEXT NOT NULL,
    op_index INTEGER NOT NULL,
    op_json TEXT NOT NULL,
    PRIMARY KEY (proposal_id, op_index),
    FOREIGN KEY (proposal_id) REFERENCES staged_proposals (proposal_id) ON DELETE CASCADE
);";

/// Cached op-file `(actor_id, seq, blake3_32, gzipped_ndjson_bytes)`.
pub(crate) type CachedOpFile = (ActorId, u64, String, Vec<u8>);

/// Resolves the sibling `local.sqlite` path for a given `library.sqlite` path.
pub fn local_sqlite_path_for(library_path: &Path) -> PathBuf {
    if library_path.file_name().and_then(|s| s.to_str()) == Some("library.sqlite") {
        library_path.with_file_name("local.sqlite")
    } else if let Some(stem) = library_path.file_stem().and_then(|s| s.to_str()) {
        library_path.with_file_name(format!("{stem}.local.sqlite"))
    } else {
        library_path.with_file_name("local.sqlite")
    }
}

/// Resolves the default `library.sqlite` path (`--library` -> `MUDROOM_LIBRARY` ->
/// `./.mudroom/library.sqlite` -> `[library].library_path` -> `$XDG_DATA_HOME/mudroom/library.sqlite` ->
/// `$HOME/.local/share/mudroom/library.sqlite`).
pub fn resolve_library_path(cli_override: Option<&Path>, cfg: Option<&MudroomConfig>) -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let has_dot =
        cwd.join(".mudroom").is_dir() || cwd.join(".mudroom").join("library.sqlite").is_file();
    let cfg_path = cfg.and_then(|c| c.library.library_path.as_deref());
    resolve_library_path_pure(cli_override, &cwd, has_dot, cfg_path, &|k| {
        std::env::var(k).ok()
    })
}

/// Resolves the default `library.sqlite` path with no CLI override or config file.
pub fn resolve_default_library_path() -> PathBuf {
    resolve_library_path(None, None)
}

fn default_actor_id() -> ActorId {
    let host = std::env::var("HOSTNAME")
        .ok()
        .or_else(|| std::env::var("HOST").ok())
        .or_else(|| std::env::var("USER").ok())
        .unwrap_or_else(|| "local".to_owned());
    let cleaned: String = host
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-');
    let candidate = if trimmed.is_empty() {
        "local".to_owned()
    } else {
        trimmed.chars().take(48).collect()
    };
    ActorId::parse(&candidate).unwrap_or_else(|_| ActorId::parse("local").expect("valid actor"))
}

fn generate_library_id(seed: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let h = blake3::hash(format!("{seed}:{nanos}").as_bytes());
    format!("lib-{}", &h.to_hex()[..16])
}

/// Options for initializing a new local SQLite `Library`.
#[derive(Debug, Clone, Default)]
pub struct LibraryInitOptions {
    pub catalog_id: Option<String>,
    pub library_id: Option<String>,
    pub actor_id: Option<ActorId>,
    pub force: bool,
}

/// Snapshot of unified `Library` state counts & metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryStatus {
    pub path: Option<PathBuf>,
    pub schema_version: String,
    pub library_id: String,
    pub catalog_id: String,
    pub actor_id: ActorId,
    pub split_parent_library_id: Option<String>,
    pub journal_mode: String,
    pub assets: usize,
    pub collections: usize,
    pub variants: usize,
    pub tags: usize,
    pub location_bindings: usize,
    pub locations_registered: usize,
    pub location_index_entries: usize,
    pub watchers: usize,
    pub repo_remotes: usize,
    pub events: usize,
    pub seen_entries: u64,
    pub transfers_committed: u64,
}

/// Unified `Store`: rebuildable CRDT query index (`library.sqlite`) paired with isolated
/// machine-local state (`local.sqlite`: watchers, mount aliases, upload queue, cache, sync watermarks).
#[derive(Clone)]
pub struct LibraryStore {
    path: Option<PathBuf>,
    local_path: Option<PathBuf>,
    catalog: SqliteCatalogStore,
    seen: SeenStore,
    conn: Arc<Mutex<Connection>>,
    reconcile_lock: Arc<Mutex<()>>,
    proposal_lock: Arc<Mutex<()>>,
}

fn open_local_sqlite(path: Option<&Path>) -> Result<Arc<Mutex<Connection>>> {
    let conn = if let Some(p) = path {
        if let Some(parent) = p.parent().filter(|d| !d.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        let c = Connection::open(p)?;
        c.busy_timeout(Duration::from_secs(5))?;
        let mode: String = c.query_row("PRAGMA journal_mode = WAL;", [], |r| r.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(CatalogError::Storage(format!(
                "expected SQLite WAL mode for local.sqlite, got '{mode}'"
            )));
        }
        c
    } else {
        let c = Connection::open_in_memory()?;
        c.busy_timeout(Duration::from_secs(5))?;
        c
    };
    conn.execute_batch("PRAGMA synchronous = NORMAL; PRAGMA foreign_keys = ON;")?;
    Ok(Arc::new(Mutex::new(conn)))
}

fn migrate_legacy_local_tables(
    src_conn: &Connection,
    dst_tx: &rusqlite::Transaction<'_>,
) -> Result<()> {
    let has_table = |name: &str| -> Result<bool> {
        Ok(src_conn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
                [name],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false))
    };

    if has_table("library_meta")? {
        let mut st = src_conn.prepare("SELECT key, value FROM library_meta")?;
        for r in st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
            let (k, v) = r?;
            if k != "schema_version" {
                dst_tx.execute(
                    "INSERT OR IGNORE INTO library_meta (key, value) VALUES (?1, ?2)",
                    params![k, v],
                )?;
            }
        }
    }
    if has_table("location_registry")? {
        let mut st = src_conn.prepare(
            "SELECT location_id, name, kind, redacted_uri, volume_identity, role, auth_binding, reachability_json, last_online_ms, indexed_file_count, indexed_total_bytes, updated_at_ms FROM location_registry",
        )?;
        for r in st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, String>(7)?,
                r.get::<_, Option<i64>>(8)?,
                r.get::<_, i64>(9)?,
                r.get::<_, i64>(10)?,
                r.get::<_, i64>(11)?,
            ))
        })? {
            let row = r?;
            dst_tx.execute(
                "INSERT OR IGNORE INTO location_registry VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
                params![row.0, row.1, row.2, row.3, row.4, row.5, row.6, row.7, row.8, row.9, row.10, row.11],
            )?;
        }
    }
    if has_table("location_index")? {
        let mut st = src_conn.prepare(
            "SELECT location_id, rel_path, byte_len, mtime_ns, etag, asset_id, sidecar_path, sidecar_blake3, presence, last_seen_ms FROM location_index",
        )?;
        for r in st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<i64>>(2)?,
                r.get::<_, Option<i64>>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, String>(8)?,
                r.get::<_, i64>(9)?,
            ))
        })? {
            let row = r?;
            dst_tx.execute(
                "INSERT OR IGNORE INTO location_index VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                params![
                    row.0, row.1, row.2, row.3, row.4, row.5, row.6, row.7, row.8, row.9
                ],
            )?;
        }
    }
    if has_table("watcher_specs")? {
        let mut st = src_conn.prepare(
            "SELECT watcher_id, name, enabled, spec_json, updated_at_ms FROM watcher_specs",
        )?;
        for r in st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
            ))
        })? {
            let row = r?;
            dst_tx.execute(
                "INSERT OR IGNORE INTO watcher_specs VALUES (?1,?2,?3,?4,?5)",
                params![row.0, row.1, row.2, row.3, row.4],
            )?;
        }
    }
    if has_table("repo_remotes")? {
        let mut st = src_conn.prepare(
            "SELECT name, catalog_id, kind, redacted_uri, auth_env, role, auto_sync, priority, remote_watermarks_json, last_synced_ms FROM repo_remotes",
        )?;
        for r in st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, i64>(6)?,
                r.get::<_, i64>(7)?,
                r.get::<_, String>(8)?,
                r.get::<_, Option<i64>>(9)?,
            ))
        })? {
            let row = r?;
            dst_tx.execute(
                "INSERT OR IGNORE INTO repo_remotes VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                params![
                    row.0, row.1, row.2, row.3, row.4, row.5, row.6, row.7, row.8, row.9
                ],
            )?;
        }
    }
    if has_table("wal_upload_queue")? {
        let mut st = src_conn.prepare(
            "SELECT id, source_path, asset_id, dest_uri, dest_key, collision, expected_bytes, expected_blake3, status, attempts, last_error, created_at_ms, updated_at_ms FROM wal_upload_queue",
        )?;
        for r in st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, Option<i64>>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, String>(8)?,
                r.get::<_, i64>(9)?,
                r.get::<_, Option<String>>(10)?,
                r.get::<_, i64>(11)?,
                r.get::<_, i64>(12)?,
            ))
        })? {
            let row = r?;
            dst_tx.execute(
                "INSERT OR IGNORE INTO wal_upload_queue VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13)",
                params![
                    row.0, row.1, row.2, row.3, row.4, row.5, row.6, row.7, row.8, row.9, row.10,
                    row.11, row.12
                ],
            )?;
        }
    }
    if has_table("read_through_cache")? {
        let mut st = src_conn.prepare(
            "SELECT asset_id, tier, byte_len, cache_path, pinned, cached_at_ms, last_accessed_ms, access_seq FROM read_through_cache",
        )?;
        for r in st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, i64>(6)?,
                r.get::<_, i64>(7)?,
            ))
        })? {
            let row = r?;
            dst_tx.execute(
                "INSERT OR IGNORE INTO read_through_cache VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
                params![row.0, row.1, row.2, row.3, row.4, row.5, row.6, row.7],
            )?;
        }
    }
    if has_table("source_cursors")? {
        let mut st = src_conn
            .prepare("SELECT source_uri, listing_etag, updated_at_ns FROM source_cursors")?;
        for r in st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })? {
            let row = r?;
            dst_tx.execute(
                "INSERT OR IGNORE INTO source_cursors VALUES (?1,?2,?3)",
                params![row.0, row.1, row.2],
            )?;
        }
    }
    if has_table("seen_entries")? {
        let mut st = src_conn.prepare("SELECT source_uri, key, payload FROM seen_entries")?;
        for r in st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })? {
            let row = r?;
            dst_tx.execute(
                "INSERT OR IGNORE INTO seen_entries VALUES (?1,?2,?3)",
                params![row.0, row.1, row.2],
            )?;
        }
    }
    if has_table("transfers")? {
        let mut st = src_conn.prepare(
            "SELECT source_uri, source_key, dest_uri, status, retryable, updated_at_ns, payload FROM transfers",
        )?;
        for r in st.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, String>(6)?,
            ))
        })? {
            let row = r?;
            dst_tx.execute(
                "INSERT OR IGNORE INTO transfers VALUES (?1,?2,?3,?4,?5,?6,?7)",
                params![row.0, row.1, row.2, row.3, row.4, row.5, row.6],
            )?;
        }
    }
    Ok(())
}

impl LibraryStore {
    /// Initializes a new local SQLite `Library` at `path` (with sibling `local.sqlite`).
    pub fn init(path: impl AsRef<Path>, opts: LibraryInitOptions) -> Result<Self> {
        let p = path.as_ref();
        let local_p = local_sqlite_path_for(p);
        if p.exists() && !opts.force {
            return Err(CatalogError::invalid_field(
                "path",
                format!(
                    "library already exists at '{}' (pass --force or open directly)",
                    p.display()
                ),
            ));
        }
        if opts.force {
            for db_p in [p, local_p.as_path()] {
                if db_p.exists() {
                    fs::remove_file(db_p)?;
                }
                for suffix in ["-wal", "-shm"] {
                    let side = PathBuf::from(format!("{}{}", db_p.display(), suffix));
                    if side.exists() {
                        let _ = fs::remove_file(&side);
                    }
                }
            }
        }
        let store = Self::open_internal(
            Some(p.to_path_buf()),
            Some(local_p),
            SqliteCatalogStore::open(p)?,
            &opts,
        )?;
        Ok(store)
    }

    /// Opens an existing local SQLite `Library`, or initializes a zero-config Day-1 SQLite
    /// `Library` if `path` does not yet exist.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let p = path.as_ref();
        Self::open_internal(
            Some(p.to_path_buf()),
            Some(local_sqlite_path_for(p)),
            SqliteCatalogStore::open(p)?,
            &LibraryInitOptions::default(),
        )
    }

    /// Opens an existing local SQLite `Library` without creating a missing file.
    pub fn open_existing(path: impl AsRef<Path>) -> Result<Self> {
        let p = path.as_ref();
        if !p.is_file() {
            return Err(CatalogError::NotFound(format!(
                "library does not exist at '{}'",
                p.display()
            )));
        }
        Self::open(p)
    }

    /// Reads configured `repo_remotes.auth_env` variable names strictly read-only without
    /// modifying journal mode, running DDL, or creating `-wal`/`-shm` sidecars on foreign DBs.
    pub fn read_repo_remote_auth_envs(path: impl AsRef<Path>) -> Result<Vec<String>> {
        let p = path.as_ref();
        let mut envs = BTreeSet::new();
        let read_from_conn = |conn: &Connection, out: &mut BTreeSet<String>| -> Result<()> {
            let has_repo_remotes: bool = conn
                .query_row(
                    "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'repo_remotes'",
                    [],
                    |_| Ok(true),
                )
                .optional()?
                .unwrap_or(false);
            if !has_repo_remotes {
                return Ok(());
            }
            let mut stmt = conn.prepare(
                "SELECT DISTINCT auth_env FROM repo_remotes WHERE auth_env IS NOT NULL AND auth_env != ''",
            )?;
            let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
            for row in rows {
                out.insert(row?);
            }
            Ok(())
        };

        if p.is_file() {
            let store = SqliteCatalogStore::open_readonly(p)?;
            let conn = store.shared_conn();
            let guard = conn
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            read_from_conn(&guard, &mut envs)?;
        }

        let local_p = local_sqlite_path_for(p);
        if local_p.is_file() {
            let local_conn = Connection::open_with_flags(
                &local_p,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )?;
            local_conn.busy_timeout(Duration::from_secs(5))?;
            local_conn.execute_batch("PRAGMA query_only = ON;")?;
            read_from_conn(&local_conn, &mut envs)?;
        }

        Ok(envs.into_iter().collect())
    }

    /// Opens an ephemeral in-memory unified `Library` (useful for tests & dry-run plans).
    pub fn open_in_memory() -> Result<Self> {
        Self::open_internal(
            None,
            None,
            SqliteCatalogStore::open_in_memory()?,
            &LibraryInitOptions::default(),
        )
    }

    fn open_internal(
        path: Option<PathBuf>,
        local_path: Option<PathBuf>,
        catalog: SqliteCatalogStore,
        opts: &LibraryInitOptions,
    ) -> Result<Self> {
        let local_conn = open_local_sqlite(local_path.as_deref())?;
        let seen = SeenStore::from_shared_connection(Arc::clone(&local_conn))?;
        {
            let cat_conn = catalog.shared_conn();
            let cat_guard = cat_conn
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut guard = local_conn
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            WalUploadQueue::init_schema_on(&guard)
                .map_err(|e| CatalogError::Storage(e.to_string()))?;
            let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute_batch(LIBRARY_SQLITE_SCHEMA)?;

            let cur_ver: Option<String> = tx
                .query_row(
                    "SELECT value FROM library_meta WHERE key = 'schema_version'",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            match cur_ver.as_deref() {
                None => {
                    migrate_legacy_local_tables(&cat_guard, &tx)?;
                    tx.execute(
                        "INSERT INTO library_meta (key, value) VALUES ('schema_version', ?1)",
                        [LIBRARY_SCHEMA_VERSION],
                    )?;
                }
                Some("1") | Some("2") => {
                    tx.execute(
                        "INSERT OR REPLACE INTO library_meta (key, value) VALUES ('schema_version', ?1)",
                        [LIBRARY_SCHEMA_VERSION],
                    )?;
                }
                Some(LIBRARY_SCHEMA_VERSION) => {}
                Some(other) => {
                    return Err(CatalogError::Storage(format!(
                        "unsupported library schema_version '{other}' (expected {LIBRARY_SCHEMA_VERSION})"
                    )));
                }
            }

            let existing_lib_id: Option<String> = tx
                .query_row(
                    "SELECT value FROM library_meta WHERE key = 'library_id'",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            if existing_lib_id.is_none() || opts.library_id.is_some() {
                let lib_id = opts.library_id.clone().unwrap_or_else(|| {
                    generate_library_id(
                        path.as_deref()
                            .and_then(|p| p.to_str())
                            .unwrap_or("in-memory"),
                    )
                });
                tx.execute(
                    "INSERT OR REPLACE INTO library_meta (key, value) VALUES ('library_id', ?1)",
                    [lib_id],
                )?;
            }

            let existing_actor: Option<String> = tx
                .query_row(
                    "SELECT value FROM library_meta WHERE key = 'actor_id'",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            if existing_actor.is_none() || opts.actor_id.is_some() {
                let actor = opts.actor_id.clone().unwrap_or_else(default_actor_id);
                tx.execute(
                    "INSERT OR REPLACE INTO library_meta (key, value) VALUES ('actor_id', ?1)",
                    [actor.as_str()],
                )?;
            }
            tx.commit()?;

            let existing_cat_id: Option<String> = cat_guard
                .query_row(
                    "SELECT value FROM catalog_meta WHERE key = 'catalog_id'",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            if existing_cat_id.is_none() || opts.catalog_id.is_some() {
                let cat_id = opts
                    .catalog_id
                    .clone()
                    .unwrap_or_else(|| "mudroom".to_owned());
                cat_guard.execute(
                    "INSERT OR REPLACE INTO catalog_meta (key, value) VALUES ('catalog_id', ?1)",
                    [cat_id],
                )?;
            }
        }

        let store = Self {
            path,
            local_path,
            catalog,
            seen,
            conn: local_conn,
            reconcile_lock: Arc::new(Mutex::new(())),
            proposal_lock: Arc::new(Mutex::new(())),
        };
        store.reconcile_staged_proposals()?;
        Ok(store)
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn local_path(&self) -> Option<&Path> {
        self.local_path.as_deref()
    }

    pub fn catalog_store(&self) -> &SqliteCatalogStore {
        &self.catalog
    }

    /// Returns the number of local unflushed events waiting to be pushed.
    pub fn pending_local_events_count(&self) -> Result<usize> {
        let is_slice = self.split_parent_library_id()?.is_some();
        if is_slice {
            let actor = self.actor_id()?;
            Ok(self.catalog.unflushed_events_for_actor(&actor)?.len())
        } else {
            Ok(self.catalog.unflushed_events()?.len())
        }
    }

    pub fn seen_store(&self) -> &SeenStore {
        &self.seen
    }

    /// Returns a [`WalUploadQueue`] sharing this `Library`'s SQLite WAL connection.
    pub fn wal_upload_queue(&self) -> Result<WalUploadQueue> {
        WalUploadQueue::from_shared_connection(Arc::clone(&self.conn))
            .map_err(|e| CatalogError::Storage(e.to_string()))
    }

    /// Returns a [`ReadThroughMediaCache`] sharing this `Library`'s SQLite WAL connection.
    pub fn read_through_cache(
        &self,
        cache_root: impl AsRef<Path>,
        max_bytes: u64,
    ) -> Result<ReadThroughMediaCache> {
        ReadThroughMediaCache::from_shared_connection(cache_root, max_bytes, Arc::clone(&self.conn))
            .map_err(|e| CatalogError::Storage(e.to_string()))
    }

    pub fn catalog_id(&self) -> Result<String> {
        self.catalog.catalog_id()
    }

    fn get_meta(&self, key: &str) -> Result<Option<String>> {
        let guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(guard
            .query_row(
                "SELECT value FROM library_meta WHERE key = ?1",
                [key],
                |r| r.get(0),
            )
            .optional()?)
    }

    fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        let guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.execute(
            "INSERT OR REPLACE INTO library_meta (key, value) VALUES (?1, ?2)",
            params![key, value],
        )?;
        Ok(())
    }

    fn delete_meta(&self, key: &str) -> Result<()> {
        let guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.execute("DELETE FROM library_meta WHERE key = ?1", [key])?;
        Ok(())
    }

    pub fn library_id(&self) -> Result<String> {
        Ok(self
            .get_meta("library_id")?
            .unwrap_or_else(|| "lib-default".to_owned()))
    }

    pub fn actor_id(&self) -> Result<ActorId> {
        let raw = self
            .get_meta("actor_id")?
            .unwrap_or_else(|| default_actor_id().as_str().to_owned());
        ActorId::parse(&raw)
    }

    pub fn set_actor_id(&self, actor_id: &ActorId) -> Result<()> {
        self.set_meta("actor_id", actor_id.as_str())
    }

    pub fn split_parent_library_id(&self) -> Result<Option<String>> {
        Ok(self
            .get_meta("split_parent_library_id")?
            .filter(|s| !s.trim().is_empty()))
    }

    pub fn split_base_max_hlc(&self) -> Result<Option<HlcTimestamp>> {
        self.get_meta("split_base_max_hlc")?
            .filter(|s| !s.trim().is_empty())
            .map(|s| {
                serde_json::from_str::<HlcTimestamp>(s.trim())
                    .map_err(|e| CatalogError::Storage(format!("invalid split_base_max_hlc: {e}")))
            })
            .transpose()
    }

    pub fn split_base_max_wall_ms(&self) -> Result<Option<i64>> {
        Ok(self.split_base_max_hlc()?.map(|t| t.wall_ms))
    }

    pub fn load_state(&self) -> Result<CatalogState> {
        use crate::store::CatalogStore;
        self.catalog.load_state()
    }

    pub fn append_events(&self, events: &[CatalogEvent]) -> Result<usize> {
        use crate::store::CatalogStore;
        self.catalog.append_events(events)
    }

    pub fn pull_events_since(
        &self,
        since_by_actor: &BTreeMap<ActorId, HlcTimestamp>,
    ) -> Result<Vec<CatalogEvent>> {
        use crate::store::CatalogStore;
        self.catalog.pull_events_since(since_by_actor)
    }

    pub fn next_clock(&self) -> Result<(HlcClock, i64)> {
        let actor_id = self.actor_id()?;
        let state = self.load_state()?;
        self.next_clock_with_state(&state, &actor_id)
    }

    fn next_clock_fast(&self, actor_id: &ActorId) -> Result<(HlcClock, i64)> {
        let mut watermarks = BTreeMap::new();
        {
            let conn = self.catalog.shared_conn();
            let guard = conn
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut stmt =
                guard.prepare("SELECT actor_id, wall_ms, logical FROM actor_watermarks")?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })?;
            for row in rows {
                let (raw_actor, wall_ms, logical) = row?;
                if let Ok(aid) = ActorId::parse(&raw_actor) {
                    watermarks.insert(
                        aid.clone(),
                        HlcTimestamp {
                            wall_ms,
                            logical: u32::try_from(logical).unwrap_or(0),
                            actor_id: aid,
                        },
                    );
                }
            }
        }
        let floor = self.split_base_max_hlc()?;
        Ok(next_clock_for_watermarks_with_floor(
            &watermarks,
            actor_id,
            floor.as_ref(),
        ))
    }

    fn next_clock_with_state(
        &self,
        state: &CatalogState,
        actor_id: &ActorId,
    ) -> Result<(HlcClock, i64)> {
        let floor = self.split_base_max_hlc()?;
        Ok(next_clock_for_state_with_floor(
            state,
            actor_id,
            floor.as_ref(),
        ))
    }

    /// Returns a comprehensive status summary across `Library` metadata, `I/O` tables, `Catalog`, and `Edit` variants.
    pub fn status(&self) -> Result<LibraryStatus> {
        let state = self.load_state()?;
        let active_assets = state.active_assets();
        let active_cols = state.active_collections();
        let variants: usize = active_assets.iter().map(|a| a.variants.len()).sum();
        let tags: usize = active_assets.iter().map(|a| a.metadata.tags.len()).sum();
        let location_bindings: usize = active_assets.iter().map(|a| a.locations.len()).sum();

        let seen_sum = self.seen.summary()?;
        let journal_mode = self.catalog.journal_mode()?;

        let (locations_registered, location_index_entries, watchers, repo_remotes) = {
            let guard = self
                .conn
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let cnt = |sql: &str| -> Result<usize> {
                let n: i64 = guard.query_row(sql, [], |r| r.get(0))?;
                Ok(usize::try_from(n).unwrap_or(0))
            };
            (
                cnt("SELECT COUNT(*) FROM location_registry")?,
                cnt("SELECT COUNT(*) FROM location_index")?,
                cnt("SELECT COUNT(*) FROM watcher_specs")?,
                cnt("SELECT COUNT(*) FROM repo_remotes")?,
            )
        };
        let (events, _) = self.catalog.event_counts()?;

        Ok(LibraryStatus {
            path: self.path.clone(),
            schema_version: self
                .get_meta("schema_version")?
                .unwrap_or_else(|| LIBRARY_SCHEMA_VERSION.to_owned()),
            library_id: self.library_id()?,
            catalog_id: self.catalog_id()?,
            actor_id: self.actor_id()?,
            split_parent_library_id: self.split_parent_library_id()?,
            journal_mode,
            assets: active_assets.len(),
            collections: active_cols.len(),
            variants,
            tags,
            location_bindings,
            locations_registered,
            location_index_entries,
            watchers,
            repo_remotes,
            events,
            seen_entries: seen_sum.seen_entries,
            transfers_committed: seen_sum.committed,
        })
    }

    // -------------------------------------------------------------------------
    // I/O State Tables CRUD (`location_registry`, `location_index`, `watcher_specs`, `repo_remotes`)
    // -------------------------------------------------------------------------

    pub fn upsert_location(&self, record: &LocationRecord) -> Result<()> {
        let mut clean = record.clone();
        clean.validate()?;
        let reach_json = serde_json::to_string(&clean.reachability)?;
        let guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.execute(
            "INSERT OR REPLACE INTO location_registry \
             (location_id, name, kind, redacted_uri, volume_identity, role, auth_binding, \
              reachability_json, last_online_ms, indexed_file_count, indexed_total_bytes, updated_at_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                clean.id.as_str(),
                clean.name,
                clean.kind.as_str(),
                clean.redacted_uri,
                clean.volume_identity,
                clean.role.as_str(),
                clean.auth_binding,
                reach_json,
                clean.last_online_ms,
                i64::try_from(clean.indexed_file_count).unwrap_or(i64::MAX),
                i64::try_from(clean.indexed_total_bytes).unwrap_or(i64::MAX),
                now_unix_ms(),
            ],
        )?;
        Ok(())
    }

    pub fn get_location(&self, id: &LocationId) -> Result<Option<LocationRecord>> {
        let guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let row = guard
            .query_row(
                "SELECT location_id, name, kind, redacted_uri, volume_identity, role, auth_binding, \
                 reachability_json, last_online_ms, indexed_file_count, indexed_total_bytes \
                 FROM location_registry WHERE location_id = ?1",
                [id.as_str()],
                decode_location_row,
            )
            .optional()?;
        row.transpose()
    }

    pub fn list_locations(&self) -> Result<Vec<LocationRecord>> {
        let guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stmt = guard.prepare(
            "SELECT location_id, name, kind, redacted_uri, volume_identity, role, auth_binding, \
             reachability_json, last_online_ms, indexed_file_count, indexed_total_bytes \
             FROM location_registry ORDER BY name, location_id",
        )?;
        let rows = stmt.query_map([], decode_location_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r??);
        }
        Ok(out)
    }

    pub fn remove_location(&self, id: &LocationId) -> Result<bool> {
        let mut guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM location_index WHERE location_id = ?1",
            [id.as_str()],
        )?;
        tx.execute(
            "DELETE FROM library_meta WHERE key = ?1",
            [format!("location_listing_etag:{}", id.as_str())],
        )?;
        let n = tx.execute(
            "DELETE FROM location_registry WHERE location_id = ?1",
            [id.as_str()],
        )?;
        tx.commit()?;
        Ok(n > 0)
    }

    /// Finds an existing `LocationRecord` matching `uri` (redacted), or registers one cleanly.
    pub fn ensure_location_for_uri(
        &self,
        uri: &EndpointUri,
        role: LocationUsageRole,
        seen_ms: i64,
    ) -> Result<LocationRecord> {
        let redacted = redact_uri_credentials(uri.as_str());
        let existing = self
            .list_locations()?
            .into_iter()
            .find(|l| l.redacted_uri == redacted);
        if let Some(loc) = existing {
            return Ok(loc);
        }
        let id = LocationId::from_uri(uri);
        let name = infer_location_name(uri);
        let rec = LocationRecord {
            id,
            name,
            kind: LocationKind::from_scheme(uri.scheme()),
            redacted_uri: redacted,
            volume_identity: None,
            role,
            auth_binding: None,
            reachability: ReachabilityState::Online {
                latency_ms: None,
                free_bytes: None,
                checked_at_ms: seen_ms,
            },
            last_online_ms: Some(seen_ms),
            indexed_file_count: 0,
            indexed_total_bytes: 0,
        };
        self.upsert_location(&rec)?;
        Ok(rec)
    }

    pub fn upsert_indexed_files(&self, entries: &[IndexedFileRecord]) -> Result<usize> {
        if entries.is_empty() {
            return Ok(0);
        }
        let mut touched_locs = BTreeSet::new();
        let mut guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut stmt = tx.prepare(
                "INSERT OR REPLACE INTO location_index \
                 (location_id, rel_path, byte_len, mtime_ns, etag, asset_id, sidecar_path, \
                  sidecar_blake3, presence, last_seen_ms) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            )?;
            for e in entries {
                touched_locs.insert(e.location_id.as_str().to_owned());
                stmt.execute(params![
                    e.location_id.as_str(),
                    e.rel_path.as_str(),
                    e.byte_len.map(|n| i64::try_from(n).unwrap_or(i64::MAX)),
                    e.mtime_ns,
                    e.etag.as_deref(),
                    e.asset_id.map(|id| id.to_hex()),
                    e.sidecar_path.as_ref().map(RelPath::as_str),
                    e.sidecar_blake3.map(|id| id.to_hex()),
                    e.presence.as_str(),
                    e.last_seen_ms,
                ])?;
            }
        }
        for loc_id in touched_locs {
            let (cnt, bytes): (i64, i64) = tx.query_row(
                "SELECT COUNT(*), COALESCE(SUM(COALESCE(byte_len, 0)), 0) \
                 FROM location_index WHERE location_id = ?1 AND presence != 'tombstoned'",
                [&loc_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            tx.execute(
                "UPDATE location_registry SET indexed_file_count = ?1, indexed_total_bytes = ?2 \
                 WHERE location_id = ?3",
                params![cnt, bytes, loc_id],
            )?;
        }
        tx.commit()?;
        Ok(entries.len())
    }

    pub fn list_indexed_files(&self, location_id: &LocationId) -> Result<Vec<IndexedFileRecord>> {
        let guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stmt = guard.prepare(
            "SELECT location_id, rel_path, byte_len, mtime_ns, etag, asset_id, sidecar_path, \
             sidecar_blake3, presence, last_seen_ms \
             FROM location_index WHERE location_id = ?1 ORDER BY rel_path",
        )?;
        let rows = stmt.query_map([location_id.as_str()], decode_indexed_file_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r??);
        }
        Ok(out)
    }

    pub fn list_all_indexed_files(&self) -> Result<Vec<IndexedFileRecord>> {
        let guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stmt = guard.prepare(
            "SELECT location_id, rel_path, byte_len, mtime_ns, etag, asset_id, sidecar_path, \
             sidecar_blake3, presence, last_seen_ms \
             FROM location_index ORDER BY location_id, rel_path",
        )?;
        let rows = stmt.query_map([], decode_indexed_file_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r??);
        }
        Ok(out)
    }

    fn remove_indexed_file_keys(&self, keys: &[(LocationId, RelPath)]) -> Result<()> {
        if keys.is_empty() {
            return Ok(());
        }
        let mut guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut touched_locs = BTreeSet::new();
        {
            let mut stmt =
                tx.prepare("DELETE FROM location_index WHERE location_id = ?1 AND rel_path = ?2")?;
            for (loc_id, rel) in keys {
                touched_locs.insert(loc_id.as_str().to_owned());
                stmt.execute(params![loc_id.as_str(), rel.as_str()])?;
            }
        }
        for loc_id in touched_locs {
            let (cnt, bytes): (i64, i64) = tx.query_row(
                "SELECT COUNT(*), COALESCE(SUM(COALESCE(byte_len, 0)), 0) \
                 FROM location_index WHERE location_id = ?1 AND presence != 'tombstoned'",
                [&loc_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            tx.execute(
                "UPDATE location_registry SET indexed_file_count = ?1, indexed_total_bytes = ?2 \
                 WHERE location_id = ?3",
                params![cnt, bytes, loc_id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn upsert_watcher(&self, spec: &WatcherSpec) -> Result<()> {
        let mut clean = spec.clone();
        clean.validate()?;
        let spec_json = serde_json::to_string(&clean)?;
        let guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.execute(
            "INSERT OR REPLACE INTO watcher_specs (watcher_id, name, enabled, spec_json, updated_at_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                clean.id.as_str(),
                clean.name,
                i64::from(clean.enabled),
                spec_json,
                now_unix_ms(),
            ],
        )?;
        Ok(())
    }

    pub fn upsert_watcher_spec(&self, spec: &WatcherSpec) -> Result<()> {
        self.upsert_watcher(spec)
    }

    pub fn list_watchers(&self) -> Result<Vec<WatcherSpec>> {
        let guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stmt =
            guard.prepare("SELECT spec_json FROM watcher_specs ORDER BY name, watcher_id")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            let json = row?;
            let spec: WatcherSpec = serde_json::from_str(&json)?;
            out.push(spec);
        }
        Ok(out)
    }

    pub fn list_watcher_specs(&self) -> Result<Vec<WatcherSpec>> {
        self.list_watchers()
    }

    pub fn get_watcher_spec(&self, id: &WatcherId) -> Result<Option<WatcherSpec>> {
        let guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let raw: Option<String> = guard
            .query_row(
                "SELECT spec_json FROM watcher_specs WHERE watcher_id = ?1",
                [id.as_str()],
                |r| r.get(0),
            )
            .optional()?;
        raw.map(|j| serde_json::from_str::<WatcherSpec>(&j).map_err(CatalogError::from))
            .transpose()
    }

    pub fn set_watcher_enabled(&self, id: &WatcherId, enabled: bool) -> Result<WatcherSpec> {
        let mut spec = self
            .get_watcher_spec(id)?
            .ok_or_else(|| CatalogError::NotFound(format!("watcher '{}'", id.as_str())))?;
        spec.enabled = enabled;
        self.upsert_watcher_spec(&spec)?;
        Ok(spec)
    }

    pub fn remove_watcher(&self, id: &WatcherId) -> Result<bool> {
        let guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let n = guard.execute(
            "DELETE FROM watcher_specs WHERE watcher_id = ?1",
            [id.as_str()],
        )?;
        Ok(n > 0)
    }

    pub fn delete_watcher_spec(&self, id: &WatcherId) -> Result<bool> {
        self.remove_watcher(id)
    }

    /// Probes a registered `LocationRecord` for reachability without wiping cached `location_index`
    /// entries when the drive/share/remote is `Offline`.
    pub fn probe_location_presence(
        &self,
        id: &LocationId,
        cfg: &MudroomConfig,
    ) -> Result<LocationRecord> {
        let mut loc = self
            .get_location(id)?
            .ok_or_else(|| CatalogError::NotFound(format!("location '{}'", id.as_str())))?;
        let checked_ms = now_unix_ms();

        let effective_uri = cfg
            .library
            .location_aliases
            .get(id)
            .map(String::as_str)
            .unwrap_or(&loc.redacted_uri);

        if effective_uri.contains("[REDACTED]") && loc.auth_binding.is_none() {
            loc.reachability = ReachabilityState::AuthNeeded {
                hint: "credentials redacted; configure auth_binding env var or keychain alias"
                    .to_owned(),
            };
            self.upsert_location(&loc)?;
            return Ok(loc);
        }

        let Ok(ep) = normalize_location_uri_prefix(effective_uri)
            .ok()
            .and_then(|norm| EndpointUri::parse(&norm).ok())
            .ok_or(())
        else {
            loc.reachability = ReachabilityState::Offline {
                last_seen_ms: loc.last_online_ms,
                reason: "invalid endpoint URI".to_owned(),
            };
            self.upsert_location(&loc)?;
            return Ok(loc);
        };

        let start = std::time::Instant::now();
        if ep.scheme() == EndpointScheme::File {
            let p_str = ep
                .file_path_str()
                .map_err(|e| CatalogError::Storage(e.to_string()))?;
            let path = Path::new(&p_str);
            if !path.exists() {
                loc.reachability = ReachabilityState::Offline {
                    last_seen_ms: loc.last_online_ms,
                    reason: format!("path not mounted: {p_str}"),
                };
                self.upsert_location(&loc)?;
                return Ok(loc);
            }
        }

        let res = open_source_with(&ep, &HttpConfig::default(), &cfg.cloud, &cfg.nas)
            .and_then(|src| src.probe());
        let latency_ms = u32::try_from(start.elapsed().as_millis()).unwrap_or(u32::MAX);

        match res {
            Ok(()) => {
                loc.reachability = ReachabilityState::Online {
                    latency_ms: Some(latency_ms),
                    free_bytes: None,
                    checked_at_ms: checked_ms,
                };
                loc.last_online_ms = Some(checked_ms);
            }
            Err(TransferError::Http(401 | 403, msg)) => {
                loc.reachability = ReachabilityState::AuthNeeded {
                    hint: redact_uri_credentials(&msg),
                };
            }
            Err(err) => {
                loc.reachability = ReachabilityState::Offline {
                    last_seen_ms: loc.last_online_ms,
                    reason: redact_uri_credentials(&err.to_string()),
                };
            }
        }
        self.upsert_location(&loc)?;
        Ok(loc)
    }

    /// Scans a `LocationRecord` via `SourceEndpoint::list`, updating `location_index` and
    /// `location_registry` counts while preserving existing cached entries if the drive is offline.
    pub fn scan_location_index(
        &self,
        id: &LocationId,
        opts: &ScanLocationOptions,
        cfg: &MudroomConfig,
    ) -> Result<ScanLocationReport> {
        let mut loc = self
            .get_location(id)?
            .ok_or_else(|| CatalogError::NotFound(format!("location '{}'", id.as_str())))?;
        let now_ms = now_unix_ms();

        let Ok(ep) = EndpointUri::parse(&loc.redacted_uri) else {
            loc.reachability = ReachabilityState::Offline {
                last_seen_ms: loc.last_online_ms,
                reason: "invalid endpoint URI".to_owned(),
            };
            self.upsert_location(&loc)?;
            return Ok(ScanLocationReport {
                location_id: id.clone(),
                reachability: loc.reachability,
                scanned_entries: 0,
                missing_marked: 0,
                not_modified: false,
                total_indexed: loc.indexed_file_count,
            });
        };

        if ep.scheme() == EndpointScheme::File {
            let p_str = ep
                .file_path_str()
                .map_err(|e| CatalogError::Storage(e.to_string()))?;
            if !Path::new(&p_str).exists() {
                loc.reachability = ReachabilityState::Offline {
                    last_seen_ms: loc.last_online_ms,
                    reason: format!("path not mounted: {p_str}"),
                };
                self.upsert_location(&loc)?;
                return Ok(ScanLocationReport {
                    location_id: id.clone(),
                    reachability: loc.reachability,
                    scanned_entries: 0,
                    missing_marked: 0,
                    not_modified: false,
                    total_indexed: loc.indexed_file_count,
                });
            }
        }

        let start = std::time::Instant::now();
        let src = match open_source_with(&ep, &HttpConfig::default(), &cfg.cloud, &cfg.nas) {
            Ok(s) => s,
            Err(err) => {
                loc.reachability = ReachabilityState::Offline {
                    last_seen_ms: loc.last_online_ms,
                    reason: redact_uri_credentials(&err.to_string()),
                };
                self.upsert_location(&loc)?;
                return Ok(ScanLocationReport {
                    location_id: id.clone(),
                    reachability: loc.reachability,
                    scanned_entries: 0,
                    missing_marked: 0,
                    not_modified: false,
                    total_indexed: loc.indexed_file_count,
                });
            }
        };

        let existing = self.list_indexed_files(id)?;
        let listing_etag_key = format!("location_listing_etag:{}", id.as_str());
        let prev_etag = if opts.use_etag {
            self.get_meta(&listing_etag_key)?
        } else {
            None
        };
        let listing = match src.list(prev_etag.as_deref()) {
            Ok(l) => l,
            Err(TransferError::Http(401 | 403, msg)) => {
                loc.reachability = ReachabilityState::AuthNeeded {
                    hint: redact_uri_credentials(&msg),
                };
                self.upsert_location(&loc)?;
                return Ok(ScanLocationReport {
                    location_id: id.clone(),
                    reachability: loc.reachability,
                    scanned_entries: 0,
                    missing_marked: 0,
                    not_modified: false,
                    total_indexed: loc.indexed_file_count,
                });
            }
            Err(err) => {
                loc.reachability = ReachabilityState::Offline {
                    last_seen_ms: loc.last_online_ms,
                    reason: redact_uri_credentials(&err.to_string()),
                };
                self.upsert_location(&loc)?;
                return Ok(ScanLocationReport {
                    location_id: id.clone(),
                    reachability: loc.reachability,
                    scanned_entries: 0,
                    missing_marked: 0,
                    not_modified: false,
                    total_indexed: loc.indexed_file_count,
                });
            }
        };
        let latency_ms = u32::try_from(start.elapsed().as_millis()).unwrap_or(u32::MAX);
        loc.reachability = ReachabilityState::Online {
            latency_ms: Some(latency_ms),
            free_bytes: None,
            checked_at_ms: now_ms,
        };
        loc.last_online_ms = Some(now_ms);

        match listing {
            ListingResult::NotModified => {
                self.upsert_location(&loc)?;
                Ok(ScanLocationReport {
                    location_id: id.clone(),
                    reachability: loc.reachability,
                    scanned_entries: 0,
                    missing_marked: 0,
                    not_modified: true,
                    total_indexed: loc.indexed_file_count,
                })
            }
            ListingResult::Entries { entries, etag } => {
                let mut existing_map: BTreeMap<String, IndexedFileRecord> = existing
                    .into_iter()
                    .map(|r| (r.rel_path.as_str().to_owned(), r))
                    .collect();
                let mut upserts = Vec::with_capacity(entries.len());
                let mut seen_keys = BTreeSet::new();

                for entry in entries {
                    let Ok(rel) = RelPath::parse(&entry.key) else {
                        continue;
                    };
                    seen_keys.insert(rel.as_str().to_owned());
                    let prev = existing_map.remove(rel.as_str());
                    let unchanged = prev.as_ref().is_some_and(|p| {
                        (entry.size_bytes.is_some()
                            && entry.mtime_ns.is_some()
                            && p.byte_len == entry.size_bytes
                            && p.mtime_ns == entry.mtime_ns)
                            || (entry.etag.is_some() && p.etag == entry.etag)
                    });
                    let mut asset_id = entry.blake3.or_else(|| {
                        if unchanged {
                            prev.as_ref().and_then(|p| p.asset_id)
                        } else {
                            None
                        }
                    });
                    if asset_id.is_none()
                        && opts.compute_blake3
                        && let Some(local) = src.local_path(&rel)
                        && let Ok((h, _)) = hash_file_blake3(&local)
                    {
                        asset_id = Some(h);
                    }
                    upserts.push(IndexedFileRecord {
                        location_id: id.clone(),
                        rel_path: rel,
                        byte_len: entry.size_bytes,
                        mtime_ns: entry.mtime_ns,
                        etag: entry.etag,
                        asset_id,
                        sidecar_path: prev.as_ref().and_then(|p| p.sidecar_path.clone()),
                        sidecar_blake3: prev.as_ref().and_then(|p| p.sidecar_blake3),
                        presence: LocationPresence::PresentLastScan,
                        last_seen_ms: now_ms,
                    });
                }

                let mut missing_marked = 0usize;
                for (_, mut old) in existing_map {
                    if !seen_keys.contains(old.rel_path.as_str()) {
                        if matches!(
                            old.presence,
                            LocationPresence::Tombstoned | LocationPresence::PendingUpload
                        ) {
                            continue;
                        }
                        old.presence = if opts.prune_missing {
                            LocationPresence::Tombstoned
                        } else {
                            LocationPresence::MissingOnLastScan
                        };
                        upserts.push(old);
                        missing_marked += 1;
                    }
                }

                let scanned_entries = upserts.len().saturating_sub(missing_marked);
                self.upsert_location(&loc)?;
                self.upsert_indexed_files(&upserts)?;
                if let Some(ref next_etag) = etag {
                    self.set_meta(&listing_etag_key, next_etag)?;
                } else {
                    self.delete_meta(&listing_etag_key)?;
                }
                let refreshed = self.get_location(id)?.unwrap_or(loc);
                Ok(ScanLocationReport {
                    location_id: id.clone(),
                    reachability: refreshed.reachability,
                    scanned_entries,
                    missing_marked,
                    not_modified: false,
                    total_indexed: refreshed.indexed_file_count,
                })
            }
        }
    }

    /// Paginated offline path browser over `location_index` (works even when the `Location` is `Offline`).
    pub fn list_location_index(&self, query: &LocationIndexQuery) -> Result<LocationIndexPage> {
        fn escape_like(s: &str) -> String {
            let mut out = String::with_capacity(s.len());
            for ch in s.chars() {
                if matches!(ch, '\\' | '%' | '_') {
                    out.push('\\');
                }
                out.push(ch);
            }
            out
        }
        let limit = query.limit.clamp(1, 1000);
        let prefix_norm = query
            .prefix
            .as_deref()
            .map(|p| p.trim().trim_matches('/').to_owned())
            .filter(|p| !p.is_empty());
        let search_norm = query
            .search
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty());

        let mut clauses = vec!["location_id = ?".to_owned()];
        let mut args: Vec<rusqlite::types::Value> =
            vec![query.location_id.as_str().to_owned().into()];
        if !query.include_tombstoned {
            clauses.push("presence != 'tombstoned'".to_owned());
        }
        if let Some(pres) = query.presence {
            clauses.push("presence = ?".to_owned());
            args.push(pres.as_str().to_owned().into());
        }
        if let Some(ref pfx) = prefix_norm {
            let pfx_slash = format!("{pfx}/");
            clauses.push("(rel_path = ? OR substr(rel_path, 1, ?) = ?)".to_owned());
            args.push(pfx.clone().into());
            args.push(
                i64::try_from(pfx_slash.chars().count())
                    .unwrap_or(i64::MAX)
                    .into(),
            );
            args.push(pfx_slash.into());
        }
        if let Some(ref q) = search_norm {
            clauses.push(
                "(LOWER(rel_path) LIKE ? ESCAPE '\\' OR LOWER(COALESCE(asset_id, '')) LIKE ? ESCAPE '\\')"
                    .to_owned(),
            );
            let pat = format!("%{}%", escape_like(q));
            args.push(pat.clone().into());
            args.push(pat.into());
        }
        let where_sql = clauses.join(" AND ");

        let guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let count_sql = format!("SELECT COUNT(*) FROM location_index WHERE {where_sql}");
        let total_i64: i64 =
            guard.query_row(&count_sql, rusqlite::params_from_iter(args.iter()), |r| {
                r.get(0)
            })?;
        let total = usize::try_from(total_i64).unwrap_or(0);

        let page_sql = format!(
            "SELECT location_id, rel_path, byte_len, mtime_ns, etag, asset_id, sidecar_path, \
             sidecar_blake3, presence, last_seen_ms \
             FROM location_index WHERE {where_sql} ORDER BY rel_path ASC LIMIT ? OFFSET ?"
        );
        let mut page_args = args;
        page_args.push(i64::try_from(limit).unwrap_or(i64::MAX).into());
        page_args.push(i64::try_from(query.offset).unwrap_or(i64::MAX).into());

        let mut stmt = guard.prepare(&page_sql)?;
        let rows = stmt.query_map(
            rusqlite::params_from_iter(page_args.iter()),
            decode_indexed_file_row,
        )?;
        let mut entries = Vec::new();
        for r in rows {
            entries.push(r??);
        }
        Ok(LocationIndexPage {
            location_id: query.location_id.clone(),
            total,
            offset: query.offset,
            limit,
            entries,
        })
    }

    /// Lists all active synced [`LocationDef`]s in this library.
    pub fn list_location_defs(&self) -> Result<Vec<LocationDef>> {
        let state = self.load_state()?;
        Ok(state.active_location_defs().into_values().collect())
    }

    /// Upserts a synced [`LocationDef`] CRDT entry (`UpsertLocationDef`).
    pub fn upsert_location_def(&self, mut def: LocationDef) -> Result<CatalogEvent> {
        def.validate()
            .map_err(|e| CatalogError::invalid_field("location_def", e.to_string()))?;
        let state = self.load_state()?;
        let actor_id = self.actor_id()?;
        let (mut clock, now_ms) = self.next_clock_with_state(&state, &actor_id)?;
        let ev = make_event(&mut clock, now_ms, CatalogOp::UpsertLocationDef { def })?;
        self.append_events(std::slice::from_ref(&ev))?;
        Ok(ev)
    }

    /// Removes (tombstones) a synced [`LocationDef`] CRDT entry (`RemoveLocationDef`).
    pub fn remove_location_def(&self, location_id: &LocationId) -> Result<CatalogEvent> {
        let state = self.load_state()?;
        let actor_id = self.actor_id()?;
        let (mut clock, now_ms) = self.next_clock_with_state(&state, &actor_id)?;
        let ev = make_event(
            &mut clock,
            now_ms,
            CatalogOp::RemoveLocationDef {
                location_id: location_id.clone(),
            },
        )?;
        self.append_events(std::slice::from_ref(&ev))?;
        Ok(ev)
    }

    /// Upserts a synced multi-path [`ReplicaState`] keyed by `(asset_id, location_id, rel_path)`.
    pub fn upsert_replica(
        &self,
        asset_id: AssetId,
        key: ReplicaKey,
        replica: ReplicaState,
    ) -> Result<CatalogEvent> {
        let state = self.load_state()?;
        let actor_id = self.actor_id()?;
        let (mut clock, now_ms) = self.next_clock_with_state(&state, &actor_id)?;
        let ev = make_event(
            &mut clock,
            now_ms,
            CatalogOp::UpsertReplica {
                asset_id,
                key,
                replica,
            },
        )?;
        self.append_events(std::slice::from_ref(&ev))?;
        Ok(ev)
    }

    /// Marks a synced [`ReplicaState`] as `Dead` (deleted or moved to `moved_to`).
    pub fn remove_replica(
        &self,
        asset_id: AssetId,
        key: ReplicaKey,
        moved_to: Option<RelPath>,
    ) -> Result<CatalogEvent> {
        let state = self.load_state()?;
        let actor_id = self.actor_id()?;
        let (mut clock, now_ms) = self.next_clock_with_state(&state, &actor_id)?;
        let ev = make_event(
            &mut clock,
            now_ms,
            CatalogOp::RemoveReplica {
                asset_id,
                key,
                moved_to,
            },
        )?;
        self.append_events(std::slice::from_ref(&ev))?;
        Ok(ev)
    }

    /// Lists all pending concurrent [`VariantConflict`] entries across active assets.
    pub fn list_variant_conflicts(&self) -> Result<Vec<VariantConflict>> {
        let state = self.load_state()?;
        Ok(state.variant_conflicts())
    }

    /// Resolves a concurrent [`VariantConflict`] using `KeepA`, `KeepB`, or `KeepBoth`.
    pub fn resolve_variant_conflict(
        &self,
        asset_id: AssetId,
        variant_id: &VariantId,
        conflict_rev: Option<&HlcTimestamp>,
        choice: ConflictResolutionChoice,
        copy_name: Option<String>,
    ) -> Result<Vec<CatalogEvent>> {
        let state = self.load_state()?;
        let actor_id = self.actor_id()?;
        let (mut clock, now_ms) = self.next_clock_with_state(&state, &actor_id)?;
        let events = state.resolve_variant_conflict_events(
            &VariantRef {
                asset_id,
                variant_id: variant_id.clone(),
            },
            conflict_rev,
            choice,
            copy_name,
            &mut clock,
            now_ms,
        )?;
        self.append_events(&events)?;
        Ok(events)
    }

    /// Lists all active synced schema-opaque [`WorkspaceDoc`]s (optionally filtered by `namespace`)
    /// along with each document's LWW `updated_at_ms` timestamp.
    pub fn list_workspace_docs(&self, namespace: Option<&str>) -> Result<Vec<(WorkspaceDoc, i64)>> {
        if let Some(ns) = namespace {
            let _ = mudroom_core::validate_workspace_doc_part("workspace_doc.namespace", ns, true)
                .map_err(|e| {
                    CatalogError::invalid_field("workspace_doc.namespace", e.to_string())
                })?;
        }
        let conn = self.catalog.shared_conn();
        let guard = conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let has_table: bool = guard
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'workspace_docs'",
                [],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if !has_table {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        if let Some(ns) = namespace {
            let mut stmt = guard.prepare(
                "SELECT namespace, doc_id, schema_version, payload_json, updated_at_ms \
                 FROM workspace_docs WHERE active = 1 AND namespace = ?1 ORDER BY doc_id ASC",
            )?;
            let rows = stmt.query_map([ns], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            })?;
            for row in rows {
                let (ns_v, doc_id, sv, payload_json, updated_at_ms) = row?;
                out.push((
                    WorkspaceDoc {
                        namespace: ns_v,
                        doc_id,
                        schema_version: u32::try_from(sv).unwrap_or(1),
                        payload_json,
                    },
                    updated_at_ms,
                ));
            }
        } else {
            let mut stmt = guard.prepare(
                "SELECT namespace, doc_id, schema_version, payload_json, updated_at_ms \
                 FROM workspace_docs WHERE active = 1 ORDER BY namespace ASC, doc_id ASC",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            })?;
            for row in rows {
                let (ns_v, doc_id, sv, payload_json, updated_at_ms) = row?;
                out.push((
                    WorkspaceDoc {
                        namespace: ns_v,
                        doc_id,
                        schema_version: u32::try_from(sv).unwrap_or(1),
                        payload_json,
                    },
                    updated_at_ms,
                ));
            }
        }
        Ok(out)
    }

    /// Reads a single active [`WorkspaceDoc`] by `(namespace, doc_id)`.
    pub fn get_workspace_doc(
        &self,
        namespace: &str,
        doc_id: &str,
    ) -> Result<Option<(WorkspaceDoc, i64)>> {
        WorkspaceDocKey::new(namespace, doc_id)
            .map_err(|e| CatalogError::invalid_field("workspace_doc", e.to_string()))?;
        let conn = self.catalog.shared_conn();
        let guard = conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let has_table: bool = guard
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'workspace_docs'",
                [],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if !has_table {
            return Ok(None);
        }
        let row = guard
            .query_row(
                "SELECT schema_version, payload_json, updated_at_ms \
                 FROM workspace_docs WHERE active = 1 AND namespace = ?1 AND doc_id = ?2",
                params![namespace, doc_id],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                },
            )
            .optional()?;
        Ok(row.map(|(sv, payload_json, updated_at_ms)| {
            (
                WorkspaceDoc {
                    namespace: namespace.to_owned(),
                    doc_id: doc_id.to_owned(),
                    schema_version: u32::try_from(sv).unwrap_or(1),
                    payload_json,
                },
                updated_at_ms,
            )
        }))
    }

    /// Upserts a synced schema-opaque [`WorkspaceDoc`] (`<= 256 KiB`, valid JSON, secret-free).
    pub fn upsert_workspace_doc(&self, doc: WorkspaceDoc) -> Result<CatalogEvent> {
        validate_workspace_doc_fields(
            &doc.namespace,
            &doc.doc_id,
            doc.schema_version,
            &doc.payload_json,
        )?;
        let actor_id = self.actor_id()?;
        let (mut clock, now_ms) = self.next_clock_fast(&actor_id)?;
        let ev = make_event(
            &mut clock,
            now_ms,
            CatalogOp::UpsertWorkspaceDoc {
                namespace: doc.namespace,
                doc_id: doc.doc_id,
                schema_version: doc.schema_version,
                payload_json: doc.payload_json,
            },
        )?;
        self.append_events(std::slice::from_ref(&ev))?;
        Ok(ev)
    }

    /// Tombstones a synced [`WorkspaceDoc`] by `(namespace, doc_id)`.
    pub fn remove_workspace_doc(&self, namespace: &str, doc_id: &str) -> Result<CatalogEvent> {
        WorkspaceDocKey::new(namespace, doc_id)
            .map_err(|e| CatalogError::invalid_field("workspace_doc", e.to_string()))?;
        let actor_id = self.actor_id()?;
        let (mut clock, now_ms) = self.next_clock_fast(&actor_id)?;
        let ev = make_event(
            &mut clock,
            now_ms,
            CatalogOp::RemoveWorkspaceDoc {
                namespace: namespace.to_owned(),
                doc_id: doc_id.to_owned(),
            },
        )?;
        self.append_events(std::slice::from_ref(&ev))?;
        Ok(ev)
    }

    // -------------------------------------------------------------------------
    // Staged Proposals (`local.sqlite` isolated until `accept_proposal`)
    // -------------------------------------------------------------------------

    /// Stages a [`StagedProposal`] strictly in `local.sqlite` without touching `library.sqlite`,
    /// `catalog_fts`, or CRDT sync logs. Snapshots missing [`crate::proposal::BaseRev`] entries from live state
    /// while preserving any `base_revs` already recorded at first read/query.
    pub fn stage_proposal(&self, mut proposal: StagedProposal) -> Result<StagedProposal> {
        proposal.validate()?;
        if !matches!(proposal.status, ProposalStatus::Staged) {
            return Err(CatalogError::invalid_field(
                "proposal.status",
                "newly staged proposal must have status Staged",
            ));
        }
        let state = self.load_state()?;
        proposal.snapshot_missing_base_revs(&state);

        let status_json = serde_json::to_string(&proposal.status)?;
        let source_json = serde_json::to_string(&proposal.source)?;
        let base_revs_json = serde_json::to_string(&proposal.base_revs)?;
        let notes_json = serde_json::to_string(&proposal.notes)?;

        let mut guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let exists: bool = tx
            .query_row(
                "SELECT 1 FROM staged_proposals WHERE proposal_id = ?1",
                [proposal.proposal_id.as_str()],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if exists {
            return Err(CatalogError::Conflict(format!(
                "proposal '{}' already exists",
                proposal.proposal_id
            )));
        }
        tx.execute(
            "INSERT INTO staged_proposals \
             (proposal_id, title, actor_id, created_wall_ms, status_kind, status_json, source_json, base_revs_json, notes_json) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                proposal.proposal_id.as_str(),
                &proposal.title,
                proposal.actor_id.as_str(),
                proposal.created_wall_ms,
                proposal.status.status_kind(),
                status_json,
                source_json,
                base_revs_json,
                notes_json,
            ],
        )?;
        {
            let mut op_stmt = tx.prepare(
                "INSERT INTO staged_proposal_ops (proposal_id, op_index, op_json) VALUES (?1, ?2, ?3)",
            )?;
            for (idx, op) in proposal.ops.iter().enumerate() {
                let op_json = serde_json::to_string(op)?;
                op_stmt.execute(params![
                    proposal.proposal_id.as_str(),
                    i64::try_from(idx).unwrap_or(i64::MAX),
                    op_json,
                ])?;
            }
        }
        tx.commit()?;
        Ok(proposal)
    }

    /// Lists proposals stored in `local.sqlite`, optionally filtered by status kind
    /// (`"staged"`, `"applied"`, `"discarded"`, `"reverted"`), ordered newest-first.
    pub fn list_proposals(&self, status_kind: Option<&str>) -> Result<Vec<StagedProposal>> {
        if let Some(kind) = status_kind
            && !matches!(kind, "staged" | "applied" | "discarded" | "reverted")
        {
            return Err(CatalogError::invalid_field(
                "proposal.status_kind",
                format!(
                    "unknown proposal status '{kind}' (expected staged|applied|discarded|reverted)"
                ),
            ));
        }
        let guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut proposals = Vec::new();
        if let Some(kind) = status_kind {
            let mut stmt = guard.prepare(
                "SELECT proposal_id, title, actor_id, created_wall_ms, status_json, source_json, base_revs_json, notes_json \
                 FROM staged_proposals WHERE status_kind = ?1 ORDER BY created_wall_ms DESC, proposal_id ASC",
            )?;
            let rows = stmt.query_map([kind], decode_staged_proposal_header)?;
            for r in rows {
                proposals.push(r??);
            }
        } else {
            let mut stmt = guard.prepare(
                "SELECT proposal_id, title, actor_id, created_wall_ms, status_json, source_json, base_revs_json, notes_json \
                 FROM staged_proposals ORDER BY created_wall_ms DESC, proposal_id ASC",
            )?;
            let rows = stmt.query_map([], decode_staged_proposal_header)?;
            for r in rows {
                proposals.push(r??);
            }
        }
        let mut op_stmt = guard.prepare(
            "SELECT op_json FROM staged_proposal_ops WHERE proposal_id = ?1 ORDER BY op_index ASC",
        )?;
        for prop in &mut proposals {
            let rows = op_stmt.query_map([prop.proposal_id.as_str()], |r| r.get::<_, String>(0))?;
            for r in rows {
                let op: ProposedOp = serde_json::from_str(&r?)?;
                prop.ops.push(op);
            }
        }
        Ok(proposals)
    }

    /// Fetches a single [`StagedProposal`] by ID from `local.sqlite`.
    pub fn get_proposal(&self, id: &ProposalId) -> Result<Option<StagedProposal>> {
        let guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let header = guard
            .query_row(
                "SELECT proposal_id, title, actor_id, created_wall_ms, status_json, source_json, base_revs_json, notes_json \
                 FROM staged_proposals WHERE proposal_id = ?1",
                [id.as_str()],
                decode_staged_proposal_header,
            )
            .optional()?
            .transpose()?;
        let Some(mut prop) = header else {
            return Ok(None);
        };
        let mut op_stmt = guard.prepare(
            "SELECT op_json FROM staged_proposal_ops WHERE proposal_id = ?1 ORDER BY op_index ASC",
        )?;
        let rows = op_stmt.query_map([id.as_str()], |r| r.get::<_, String>(0))?;
        for r in rows {
            prop.ops.push(serde_json::from_str(&r?)?);
        }
        Ok(Some(prop))
    }

    /// Computes live [`ProposalDiff`] against `library.sqlite`'s current [`CatalogState`].
    pub fn diff_proposal(&self, id: &ProposalId) -> Result<ProposalDiff> {
        let proposal = self
            .get_proposal(id)?
            .ok_or_else(|| CatalogError::NotFound(format!("proposal '{id}'")))?;
        let state = self.load_state()?;
        Ok(compute_proposal_diff(&state, &proposal))
    }

    /// Marks a `Staged` proposal as `Discarded` in `local.sqlite` without modifying `library.sqlite`.
    pub fn discard_proposal(&self, id: &ProposalId) -> Result<StagedProposal> {
        let _prop_guard = self
            .proposal_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let now_ms = now_unix_ms();
        let mut proposal = self
            .get_proposal(id)?
            .ok_or_else(|| CatalogError::NotFound(format!("proposal '{id}'")))?;
        match &proposal.status {
            ProposalStatus::Staged => {}
            ProposalStatus::Discarded { .. } => return Ok(proposal),
            ProposalStatus::Applied { batch_id, .. } => {
                return Err(CatalogError::Conflict(format!(
                    "proposal '{id}' already applied as batch '{batch_id}'"
                )));
            }
            ProposalStatus::Reverted { undo_batch_id, .. } => {
                return Err(CatalogError::Conflict(format!(
                    "proposal '{id}' already reverted by '{undo_batch_id}'"
                )));
            }
        }
        let next_status = ProposalStatus::Discarded {
            discarded_at_ms: now_ms,
        };
        let status_json = serde_json::to_string(&next_status)?;
        let changed = {
            let guard = self
                .conn
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.execute(
                "UPDATE staged_proposals SET status_kind = ?1, status_json = ?2 \
                 WHERE proposal_id = ?3 AND status_kind = 'staged'",
                params![next_status.status_kind(), status_json, id.as_str()],
            )?
        };
        if changed == 0 {
            return Err(CatalogError::Conflict(format!(
                "proposal '{id}' is no longer in 'staged' state"
            )));
        }
        proposal.status = next_status;
        Ok(proposal)
    }

    /// Crash-safely accepts a `Staged` proposal into `library.sqlite` inside a `BEGIN IMMEDIATE`
    /// transaction, then records `ProposalStatus::Applied { batch_id }` in `local.sqlite`.
    pub fn accept_proposal(
        &self,
        id: &ProposalId,
        policy: ConflictPolicy,
        overrides: &BTreeMap<TargetRegisterKey, ProposalConflictOverride>,
    ) -> Result<AcceptProposalReport> {
        let _prop_guard = self
            .proposal_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let proposal = self
            .get_proposal(id)?
            .ok_or_else(|| CatalogError::NotFound(format!("proposal '{id}'")))?;
        match &proposal.status {
            ProposalStatus::Staged => {}
            ProposalStatus::Applied { batch_id, .. } => {
                return Ok(AcceptProposalReport {
                    proposal_id: id.clone(),
                    batch_id: batch_id.clone(),
                    applied_ops: 0,
                    conflicts: Vec::new(),
                    skipped_conflicts: Vec::new(),
                    kept_mine: Vec::new(),
                    stale_targets: Vec::new(),
                    idempotent_replay: true,
                });
            }
            ProposalStatus::Discarded { .. } => {
                return Err(CatalogError::Conflict(format!(
                    "proposal '{id}' was discarded and cannot be accepted"
                )));
            }
            ProposalStatus::Reverted { undo_batch_id, .. } => {
                return Err(CatalogError::Conflict(format!(
                    "proposal '{id}' was already reverted by '{undo_batch_id}'"
                )));
            }
        }

        let actor_id = self.actor_id()?;
        let split_floor = self.split_base_max_hlc()?;
        let now_ms = now_unix_ms();

        enum AcceptOutcome {
            AlreadyCommitted(BatchMeta),
            Committed(AcceptProposalReport),
        }

        let (outcome, _) = self.catalog.run_immediate_with_state(|state| {
            if let Some(existing_meta) = find_batch_for_proposal(state, id) {
                return Ok((AcceptOutcome::AlreadyCommitted(existing_meta), Vec::new()));
            }
            let (mut clock, _) =
                next_clock_for_state_with_floor(state, &actor_id, split_floor.as_ref());
            let (events, report) = plan_accept_proposal(
                state, &mut clock, now_ms, &proposal, &actor_id, policy, overrides,
            )?;
            Ok((AcceptOutcome::Committed(report), events))
        })?;

        match outcome {
            AcceptOutcome::AlreadyCommitted(existing) => {
                let batches = self.catalog.load_batches_ext()?;
                if let Some(undo) = find_undo_batch_for(&batches, &existing.batch_id) {
                    let status = ProposalStatus::Reverted {
                        batch_id: existing.batch_id,
                        undo_batch_id: undo.batch_id.clone(),
                        reverted_at_ms: undo.created_wall_ms,
                    };
                    self.update_proposal_status(id, &status)?;
                    return Err(CatalogError::Conflict(format!(
                        "proposal '{id}' was already reverted by '{}'",
                        undo.batch_id
                    )));
                }
                let status = ProposalStatus::Applied {
                    batch_id: existing.batch_id.clone(),
                    applied_at_ms: existing.created_wall_ms,
                };
                self.update_proposal_status(id, &status)?;
                Ok(AcceptProposalReport {
                    proposal_id: id.clone(),
                    batch_id: existing.batch_id,
                    applied_ops: 0,
                    conflicts: Vec::new(),
                    skipped_conflicts: Vec::new(),
                    kept_mine: Vec::new(),
                    stale_targets: Vec::new(),
                    idempotent_replay: true,
                })
            }
            AcceptOutcome::Committed(report) => {
                let status = ProposalStatus::Applied {
                    batch_id: report.batch_id.clone(),
                    applied_at_ms: now_ms,
                };
                self.update_proposal_status(id, &status)?;
                Ok(report)
            }
        }
    }

    /// Marks an `Applied` proposal as `Reverted` in `local.sqlite` after `undo_batch` commits.
    pub fn mark_proposal_reverted(
        &self,
        id: &ProposalId,
        batch_id: &BatchId,
        undo_batch_id: &BatchId,
        reverted_at_ms: i64,
    ) -> Result<()> {
        let status = ProposalStatus::Reverted {
            batch_id: batch_id.clone(),
            undo_batch_id: undo_batch_id.clone(),
            reverted_at_ms,
        };
        self.update_proposal_status(id, &status)
    }

    fn update_proposal_status(&self, id: &ProposalId, status: &ProposalStatus) -> Result<()> {
        let status_json = serde_json::to_string(status)?;
        let guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.execute(
            "UPDATE staged_proposals SET status_kind = ?1, status_json = ?2 WHERE proposal_id = ?3",
            params![status.status_kind(), status_json, id.as_str()],
        )?;
        Ok(())
    }

    /// Reconciles `Staged` and `Applied` proposals in `local.sqlite` against `library.sqlite`
    /// `BatchMeta` (crash recovery after step 1 of `accept_proposal` or `undo_batch` before step 2).
    pub fn reconcile_staged_proposals(&self) -> Result<usize> {
        let candidate_ids: Vec<(ProposalId, String)> = {
            let guard = self
                .conn
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut stmt = guard.prepare(
                "SELECT proposal_id, status_kind FROM staged_proposals WHERE status_kind IN ('staged', 'applied')",
            )?;
            let rows =
                stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            let mut ids = Vec::new();
            for r in rows {
                let (raw_id, kind) = r?;
                if let Ok(pid) = ProposalId::parse(&raw_id) {
                    ids.push((pid, kind));
                }
            }
            ids
        };
        if candidate_ids.is_empty() {
            return Ok(0);
        }
        let batches = self.catalog.load_batches_ext()?;
        let mut reconciled = 0usize;
        for (pid, cur_kind) in candidate_ids {
            if let Some(applied_meta) = batches
                .values()
                .map(|reg| &reg.value)
                .find(|meta| meta.proposal_id.as_ref() == Some(&pid))
            {
                if let Some(undo_meta) = find_undo_batch_for(&batches, &applied_meta.batch_id) {
                    let next_status = ProposalStatus::Reverted {
                        batch_id: applied_meta.batch_id.clone(),
                        undo_batch_id: undo_meta.batch_id,
                        reverted_at_ms: undo_meta.created_wall_ms,
                    };
                    self.update_proposal_status(&pid, &next_status)?;
                    reconciled += 1;
                } else if cur_kind == "staged" {
                    let next_status = ProposalStatus::Applied {
                        batch_id: applied_meta.batch_id.clone(),
                        applied_at_ms: applied_meta.created_wall_ms,
                    };
                    self.update_proposal_status(&pid, &next_status)?;
                    reconciled += 1;
                }
            }
        }
        Ok(reconciled)
    }

    /// Updates the local device mount URI for `location_id` in `local.sqlite` (and optionally
    /// `[library.location_aliases]` in `config.toml`) while emitting **0 CRDT events**.
    pub fn bind_local_location_alias(
        &self,
        location_id: &LocationId,
        local_uri: &str,
        config_path: Option<&Path>,
    ) -> Result<LocationRecord> {
        if uri_has_inline_password(local_uri) {
            return Err(CatalogError::invalid_field(
                "local_uri",
                "location alias URI must not embed inline credentials",
            ));
        }
        let normalized_prefix = normalize_location_uri_prefix(local_uri)
            .map_err(|e| CatalogError::invalid_field("local_uri", e.to_string()))?;
        let ep = EndpointUri::parse(&normalized_prefix)
            .map_err(|e| CatalogError::invalid_field("local_uri", e.to_string()))?;
        let norm_uri = redact_uri_credentials(ep.as_str());
        if let Some(cfg_path) = config_path {
            let existing = if cfg_path.exists() {
                fs::read_to_string(cfg_path)
                    .map_err(|e| CatalogError::Io(format!("read {}: {e}", cfg_path.display())))?
            } else {
                String::new()
            };
            let serialized = upsert_location_alias_toml(&existing, location_id, &norm_uri)
                .map_err(|e| CatalogError::Storage(e.to_string()))?;
            if let Some(parent) = cfg_path.parent()
                && !parent.as_os_str().is_empty()
            {
                fs::create_dir_all(parent).map_err(|e| {
                    CatalogError::Io(format!("create dir {}: {e}", parent.display()))
                })?;
            }
            write_atomic(cfg_path, serialized.as_bytes())?;
        }
        let rec = if let Some(existing) = self.get_location(location_id)? {
            let mut updated = existing;
            updated.redacted_uri = norm_uri;
            if !(updated.kind == LocationKind::RemovableMedia
                && ep.scheme() == EndpointScheme::File)
            {
                updated.kind = LocationKind::from_scheme(ep.scheme());
            }
            updated
        } else {
            let state = self.load_state()?;
            let def = state.get_location_def(location_id);
            LocationRecord {
                id: location_id.clone(),
                name: def
                    .as_ref()
                    .map_or_else(|| location_id.as_str().to_owned(), |d| d.label.clone()),
                kind: def
                    .as_ref()
                    .map_or_else(|| LocationKind::from_scheme(ep.scheme()), |d| d.kind),
                redacted_uri: norm_uri,
                role: def
                    .as_ref()
                    .map_or_else(LocationUsageRole::default, |d| d.role),
                volume_identity: def.as_ref().and_then(|d| d.volume_identity.clone()),
                auth_binding: None,
                reachability: ReachabilityState::Offline {
                    last_seen_ms: None,
                    reason: "unprobed local alias".to_owned(),
                },
                last_online_ms: None,
                indexed_file_count: 0,
                indexed_total_bytes: 0,
            }
        };
        self.upsert_location(&rec)?;
        Ok(rec)
    }

    /// Resolves the best endpoint URI for `location_id` on this device (`config.toml` local
    /// alias -> `local.sqlite` registry -> synced `LocationDef.canonical_uri`).
    pub fn resolve_location_mount_uri(
        &self,
        location_id: &LocationId,
        cfg: &MudroomConfig,
    ) -> Result<Option<EndpointUri>> {
        if let Some(raw) = cfg.library.location_aliases.get(location_id) {
            let norm = normalize_location_uri_prefix(raw)
                .map_err(|e| CatalogError::invalid_field("location_aliases", e.to_string()))?;
            return EndpointUri::parse(&norm)
                .map(Some)
                .map_err(|e| CatalogError::invalid_field("location_aliases", e.to_string()));
        }
        if let Some(rec) = self.get_location(location_id)?
            && let Ok(ep) = EndpointUri::parse(&rec.redacted_uri)
        {
            return Ok(Some(ep));
        }
        let state = self.load_state()?;
        if let Some(def) = state.get_location_def(location_id)
            && let Some(ref raw) = def.canonical_uri
            && let Ok(ep) = EndpointUri::parse(raw)
        {
            return Ok(Some(ep));
        }
        Ok(None)
    }

    /// Rebinds a Location URI prefix and/or OS volume UUID (`volume_identity`) in place,
    /// preserving the `LocationId`, its cached `location_index` tree, and updating `CatalogState`
    /// `LocationBinding`s.
    pub fn rebind_location_prefix(
        &self,
        opts: &RebindLocationOptions,
    ) -> Result<RebindLocationReport> {
        let from_norm = normalize_location_uri_prefix(&opts.from_prefix)
            .map_err(|e| CatalogError::invalid_field("from_prefix", e.to_string()))?;
        let to_norm = normalize_location_uri_prefix(&opts.to_prefix)
            .map_err(|e| CatalogError::invalid_field("to_prefix", e.to_string()))?;
        let vol_norm = opts
            .volume_identity
            .as_deref()
            .and_then(normalize_volume_identity);

        let mut working_state = self.load_state()?;
        let actor_id = self.actor_id()?;
        let (mut clock, now_ms) = self.next_clock_with_state(&working_state, &actor_id)?;

        let mut matched_old_uris: Vec<(String, String)> =
            vec![(from_norm.clone(), to_norm.clone())];
        let mut updated_locs: Vec<LocationRecord> = Vec::new();
        for mut loc in self.list_locations()? {
            let vol_matches = vol_norm.is_some()
                && loc
                    .volume_identity
                    .as_deref()
                    .and_then(normalize_volume_identity)
                    == vol_norm;
            let prefix_new = rebind_uri_prefix(&loc.redacted_uri, &from_norm, &to_norm);
            if prefix_new.is_none() && !vol_matches {
                continue;
            }
            let old_uri = loc.redacted_uri.clone();
            let new_uri = prefix_new.unwrap_or_else(|| to_norm.clone());
            let new_ep = EndpointUri::parse(&new_uri)
                .map_err(|e| CatalogError::invalid_field("to_prefix", e.to_string()))?;
            loc.redacted_uri = redact_uri_credentials(new_ep.as_str());
            if !(loc.kind == LocationKind::RemovableMedia
                && new_ep.scheme() == EndpointScheme::File)
            {
                loc.kind = LocationKind::from_scheme(new_ep.scheme());
            }
            if let Some(ref v) = vol_norm {
                loc.volume_identity = Some(v.clone());
            } else if let Some(ref cur_v) = loc.volume_identity {
                loc.volume_identity = normalize_volume_identity(cur_v);
            }
            if old_uri != loc.redacted_uri {
                let old_key = if old_uri == "file:///" {
                    old_uri
                } else {
                    old_uri.trim_end_matches('/').to_owned()
                };
                matched_old_uris.push((old_key, loc.redacted_uri.clone()));
            }
            updated_locs.push(loc);
        }

        let mut rebind_events = Vec::new();
        let mut assets_rebound_set = BTreeSet::new();
        let mut bindings_rebound = 0usize;
        for asset in working_state.active_assets() {
            for binding in &asset.locations {
                let mut new_ep_rel: Option<(EndpointUri, RelPath)> = None;
                for (old_p, new_p) in &matched_old_uris {
                    if let Some(res) = rebind_endpoint_and_rel(
                        &binding.endpoint_uri,
                        &binding.rel_path,
                        old_p,
                        new_p,
                    )? {
                        new_ep_rel = Some(res);
                        break;
                    }
                }
                let Some((cur_ep, cur_rel)) = new_ep_rel else {
                    continue;
                };
                if cur_ep == binding.endpoint_uri && cur_rel == binding.rel_path {
                    continue;
                }
                if opts.verify && cur_ep.scheme() == EndpointScheme::File {
                    let base = PathBuf::from(cur_ep.file_path_str()?);
                    let target_file = join_rel_path(&base, &cur_rel);
                    if !target_file.is_file() {
                        return Err(CatalogError::NotFound(format!(
                            "verify failed: rebound target '{}' does not exist",
                            target_file.display()
                        )));
                    }
                    let (got_id, _) = hash_file_blake3(&target_file)?;
                    if got_id != asset.id {
                        return Err(CatalogError::invalid_field(
                            "verify",
                            format!(
                                "blake3 mismatch at '{}' (expected {}, got {})",
                                target_file.display(),
                                asset.id.short_hex_8(),
                                got_id.short_hex_8()
                            ),
                        ));
                    }
                }
                let mut new_binding = binding.clone();
                new_binding.endpoint_uri = cur_ep;
                new_binding.rel_path = cur_rel;
                if opts.verify && new_binding.endpoint_uri.scheme() == EndpointScheme::File {
                    new_binding.present = true;
                }

                let rem_ev = make_event(
                    &mut clock,
                    now_ms,
                    CatalogOp::RemoveLocation {
                        asset_id: asset.id,
                        key: binding.key(),
                    },
                )?;
                let up_ev = make_event(
                    &mut clock,
                    now_ms,
                    CatalogOp::UpsertLocation {
                        asset_id: asset.id,
                        binding: new_binding,
                    },
                )?;
                rebind_events.push(rem_ev);
                rebind_events.push(up_ev);
                assets_rebound_set.insert(AssetKey(asset.id));
                bindings_rebound += 1;
            }
        }
        if !rebind_events.is_empty() {
            for ev in &rebind_events {
                working_state.apply_event(ev)?;
            }
        }
        let locations_rebound = updated_locs.len();
        for loc in &updated_locs {
            self.upsert_location(loc)?;
            self.delete_meta(&format!("location_listing_etag:{}", loc.id.as_str()))?;
        }
        if !rebind_events.is_empty() {
            self.append_events(&rebind_events)?;
        }

        Ok(RebindLocationReport {
            locations_rebound,
            assets_rebound: assets_rebound_set.len(),
            bindings_rebound,
            events_emitted: rebind_events.len(),
            normalized_from: from_norm,
            normalized_to: to_norm,
            normalized_volume_identity: vol_norm,
        })
    }

    pub fn upsert_repo_remote(&self, remote: &RepoRemote) -> Result<()> {
        let mut clean = remote.clone();
        clean.validate()?;
        let guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.execute(
            "INSERT INTO repo_remotes \
             (name, catalog_id, kind, redacted_uri, auth_env, role, auto_sync, priority, remote_watermarks_json, last_synced_ms) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, '{}', NULL) \
             ON CONFLICT(name) DO UPDATE SET \
               catalog_id = excluded.catalog_id, \
               kind = excluded.kind, \
               redacted_uri = excluded.redacted_uri, \
               auth_env = excluded.auth_env, \
               role = excluded.role, \
               auto_sync = excluded.auto_sync, \
               priority = excluded.priority",
            params![
                clean.name,
                clean.catalog_id,
                clean.kind.as_str(),
                clean.redacted_uri,
                clean.auth_env,
                clean.role.as_str(),
                i64::from(clean.auto_sync),
                i64::from(clean.priority),
            ],
        )?;
        Ok(())
    }

    fn upsert_repo_remote_record(&self, rec: &RepoRemoteRecord) -> Result<()> {
        self.upsert_repo_remote(&rec.remote)?;
        let wm_json = serde_json::to_string(&rec.remote_watermarks)?;
        let guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.execute(
            "UPDATE repo_remotes SET remote_watermarks_json = ?1, last_synced_ms = ?2 WHERE name = ?3",
            params![wm_json, rec.last_synced_ms, rec.remote.name],
        )?;
        Ok(())
    }

    pub fn list_repo_remotes(&self) -> Result<Vec<RepoRemoteRecord>> {
        let guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stmt = guard.prepare(
            "SELECT name, catalog_id, kind, redacted_uri, auth_env, role, auto_sync, priority, \
             remote_watermarks_json, last_synced_ms \
             FROM repo_remotes ORDER BY priority ASC, name ASC",
        )?;
        let rows = stmt.query_map([], decode_repo_remote_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r??);
        }
        Ok(out)
    }

    pub fn remove_repo_remote(&self, name: &str) -> Result<bool> {
        let trimmed = name.trim();
        let mut guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let n = tx.execute("DELETE FROM repo_remotes WHERE name = ?1", [trimmed])?;
        tx.execute(
            "DELETE FROM remote_sync_state WHERE remote_name = ?1",
            [trimmed],
        )?;
        tx.commit()?;
        Ok(n > 0)
    }

    fn update_repo_remote_watermarks(
        &self,
        name: &str,
        watermarks: &BTreeMap<ActorId, HlcTimestamp>,
        synced_ms: i64,
    ) -> Result<()> {
        let json = serde_json::to_string(watermarks)?;
        let guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.execute(
            "UPDATE repo_remotes SET remote_watermarks_json = ?1, last_synced_ms = ?2 WHERE name = ?3",
            params![json, synced_ms, name],
        )?;
        Ok(())
    }

    // -------------------------------------------------------------------------
    // `local.sqlite` Sync State (`applied_op_files`, `remote_sync_state`)
    // -------------------------------------------------------------------------

    pub(crate) fn peek_next_local_op_seq(&self, actor: &ActorId) -> Result<u64> {
        let guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let max_applied: i64 = guard.query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM applied_op_files WHERE actor_id = ?1",
            [actor.as_str()],
            |r| r.get(0),
        )?;
        let meta_key = format!("local_op_seq:{}", actor.as_str());
        let meta_cur: i64 = guard
            .query_row(
                "SELECT value FROM library_meta WHERE key = ?1",
                [&meta_key],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        let ckpt_key = format!("ckpt_covered_seq:{}", actor.as_str());
        let ckpt_cur: i64 = guard
            .query_row(
                "SELECT value FROM library_meta WHERE key = ?1",
                [&ckpt_key],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        let next = max_applied.max(meta_cur).max(ckpt_cur).saturating_add(1);
        Ok(u64::try_from(next).unwrap_or(1))
    }

    pub(crate) fn commit_pushed_op_file(
        &self,
        actor: &ActorId,
        seq: u64,
        hash: &str,
        gz_bytes: &[u8],
        events: &[CatalogEvent],
    ) -> Result<()> {
        let seq_i64 = i64::try_from(seq)
            .map_err(|_| CatalogError::Storage(format!("op_seq overflow: {seq}")))?;
        {
            let mut guard = self
                .conn
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let existing: Option<String> = tx
                .query_row(
                    "SELECT hash FROM applied_op_files WHERE actor_id = ?1 AND seq = ?2",
                    params![actor.as_str(), seq_i64],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(prev) = existing {
                if prev != hash {
                    return Err(CatalogError::Conflict(format!(
                        "conflicting applied_op_files hash for ({actor}, seq {seq}): {prev} vs {hash}"
                    )));
                }
                tx.execute(
                    "UPDATE applied_op_files SET gz_bytes = COALESCE(gz_bytes, ?1) WHERE actor_id = ?2 AND seq = ?3",
                    params![gz_bytes, actor.as_str(), seq_i64],
                )?;
            } else {
                tx.execute(
                    "INSERT INTO applied_op_files (actor_id, seq, hash, gz_bytes, applied_at_ms) VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![actor.as_str(), seq_i64, hash, gz_bytes, now_unix_ms()],
                )?;
            }
            let meta_key = format!("local_op_seq:{}", actor.as_str());
            tx.execute(
                "INSERT OR REPLACE INTO library_meta (key, value) VALUES (?1, ?2)",
                params![meta_key, seq.to_string()],
            )?;
            tx.commit()?;
        }
        self.catalog.mark_events_flushed(events, seq)?;
        Ok(())
    }

    pub(crate) fn lookup_applied_op_hash(
        &self,
        actor: &ActorId,
        seq: u64,
    ) -> Result<Option<String>> {
        let seq_i64 = i64::try_from(seq).unwrap_or(i64::MAX);
        let guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(guard
            .query_row(
                "SELECT hash FROM applied_op_files WHERE actor_id = ?1 AND seq = ?2",
                params![actor.as_str(), seq_i64],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub(crate) fn record_applied_op_file(
        &self,
        actor: &ActorId,
        seq: u64,
        hash: &str,
        gz_bytes: Option<&[u8]>,
    ) -> Result<()> {
        let seq_i64 = i64::try_from(seq)
            .map_err(|_| CatalogError::Storage(format!("op_seq overflow: {seq}")))?;
        let guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let existing: Option<String> = guard
            .query_row(
                "SELECT hash FROM applied_op_files WHERE actor_id = ?1 AND seq = ?2",
                params![actor.as_str(), seq_i64],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(prev) = existing {
            if prev != hash {
                return Err(CatalogError::Conflict(format!(
                    "conflicting applied_op_files hash for ({actor}, seq {seq}): {prev} vs {hash}"
                )));
            }
            if gz_bytes.is_some() {
                guard.execute(
                    "UPDATE applied_op_files SET gz_bytes = COALESCE(gz_bytes, ?1) WHERE actor_id = ?2 AND seq = ?3",
                    params![gz_bytes, actor.as_str(), seq_i64],
                )?;
            }
            return Ok(());
        }
        guard.execute(
            "INSERT INTO applied_op_files (actor_id, seq, hash, gz_bytes, applied_at_ms) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![actor.as_str(), seq_i64, hash, gz_bytes, now_unix_ms()],
        )?;
        Ok(())
    }

    pub(crate) fn record_checkpoint_covered_seqs(
        &self,
        covered: &BTreeMap<ActorId, u64>,
    ) -> Result<()> {
        let mut guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for (actor, &seq) in covered {
            let key = format!("ckpt_covered_seq:{}", actor.as_str());
            let prev: u64 = tx
                .query_row(
                    "SELECT value FROM library_meta WHERE key = ?1",
                    [&key],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);
            if seq > prev {
                tx.execute(
                    "INSERT OR REPLACE INTO library_meta (key, value) VALUES (?1, ?2)",
                    params![key, seq.to_string()],
                )?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub(crate) fn applied_contiguous_seqs(&self) -> Result<BTreeMap<ActorId, u64>> {
        let guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut out: BTreeMap<ActorId, u64> = BTreeMap::new();
        {
            let mut stmt = guard.prepare(
                "SELECT key, value FROM library_meta WHERE key LIKE 'ckpt_covered_seq:%'",
            )?;
            for row in
                stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            {
                let (k, v) = row?;
                if let Some(a_str) = k.strip_prefix("ckpt_covered_seq:")
                    && let Ok(actor) = ActorId::parse(a_str)
                    && let Ok(seq) = v.parse::<u64>()
                {
                    out.insert(actor, seq);
                }
            }
        }
        {
            let mut stmt = guard.prepare(
                "SELECT actor_id, seq FROM applied_op_files ORDER BY actor_id ASC, seq ASC",
            )?;
            for row in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? {
                let (a_str, seq_i64) = row?;
                let actor = ActorId::parse(&a_str)?;
                let seq = u64::try_from(seq_i64).unwrap_or(0);
                let cur = out.entry(actor).or_insert(0);
                if seq == *cur + 1 {
                    *cur = seq;
                }
            }
        }
        Ok(out)
    }

    pub(crate) fn list_cached_op_files(&self) -> Result<Vec<CachedOpFile>> {
        let guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stmt = guard.prepare(
            "SELECT actor_id, seq, hash, gz_bytes FROM applied_op_files \
             WHERE gz_bytes IS NOT NULL ORDER BY actor_id ASC, seq ASC",
        )?;
        let mut out = Vec::new();
        for row in stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Vec<u8>>(3)?,
            ))
        })? {
            let (a_str, seq_i64, hash, gz) = row?;
            out.push((
                ActorId::parse(&a_str)?,
                u64::try_from(seq_i64).unwrap_or(0),
                hash,
                gz,
            ));
        }
        Ok(out)
    }

    pub(crate) fn prune_cached_op_bytes_up_to(
        &self,
        covered: &BTreeMap<ActorId, u64>,
    ) -> Result<usize> {
        let mut guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut cleared = 0usize;
        for (actor, &max_seq) in covered {
            let n = tx.execute(
                "UPDATE applied_op_files SET gz_bytes = NULL \
                 WHERE actor_id = ?1 AND seq <= ?2 AND gz_bytes IS NOT NULL",
                params![actor.as_str(), i64::try_from(max_seq).unwrap_or(i64::MAX)],
            )?;
            cleared += n;
        }
        tx.commit()?;
        Ok(cleared)
    }

    pub(crate) fn update_remote_sync_state(
        &self,
        remote_name: &str,
        seqs: &BTreeMap<ActorId, u64>,
        synced_ms: i64,
    ) -> Result<()> {
        let mut guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for (actor, &seq) in seqs {
            tx.execute(
                "INSERT INTO remote_sync_state (remote_name, actor_id, max_contiguous_seq, updated_at_ms) \
                 VALUES (?1, ?2, ?3, ?4) \
                 ON CONFLICT(remote_name, actor_id) DO UPDATE SET \
                   max_contiguous_seq = MAX(remote_sync_state.max_contiguous_seq, excluded.max_contiguous_seq), \
                   updated_at_ms = excluded.updated_at_ms",
                params![remote_name, actor.as_str(), i64::try_from(seq).unwrap_or(i64::MAX), synced_ms],
            )?;
        }
        tx.execute(
            "UPDATE repo_remotes SET last_synced_ms = ?1 WHERE name = ?2",
            params![synced_ms, remote_name],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Returns the minimum `max_contiguous_seq` across ALL configured writable non-SQLite remotes
    /// for every actor present locally, or `None` if no writable op-file remotes are configured.
    pub(crate) fn min_confirmed_remote_seqs(&self) -> Result<Option<BTreeMap<ActorId, u64>>> {
        let writable_remotes: Vec<String> = self
            .list_repo_remotes()?
            .into_iter()
            .filter(|r| {
                r.remote.role != RepoRole::ReadOnlyMirror
                    && r.remote.kind != RepoBackendKind::SqliteReplica
                    && !r.remote.redacted_uri.ends_with(".sqlite")
                    && !r.remote.redacted_uri.ends_with(".db")
            })
            .map(|r| r.remote.name)
            .collect();
        if writable_remotes.is_empty() {
            return Ok(None);
        }
        let guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut by_remote: BTreeMap<String, BTreeMap<ActorId, u64>> = BTreeMap::new();
        for rname in &writable_remotes {
            by_remote.insert(rname.clone(), BTreeMap::new());
        }
        let mut stmt = guard
            .prepare("SELECT remote_name, actor_id, max_contiguous_seq FROM remote_sync_state")?;
        for row in stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })? {
            let (rname, a_str, seq_i64) = row?;
            if let Some(m) = by_remote.get_mut(&rname)
                && let Ok(actor) = ActorId::parse(&a_str)
            {
                m.insert(actor, u64::try_from(seq_i64).unwrap_or(0));
            }
        }
        let mut all_actors: BTreeSet<ActorId> = BTreeSet::new();
        for m in by_remote.values() {
            all_actors.extend(m.keys().cloned());
        }
        let mut out = BTreeMap::new();
        for actor in all_actors {
            let min_seq = writable_remotes
                .iter()
                .map(|r| {
                    by_remote
                        .get(r)
                        .and_then(|m| m.get(&actor).copied())
                        .unwrap_or(0)
                })
                .min()
                .unwrap_or(0);
            if min_seq > 0 {
                out.insert(actor, min_seq);
            }
        }
        Ok(Some(out))
    }

    // -------------------------------------------------------------------------
    // `mud store` Sync (`push`/`pull`/`sync` across Option D & SQLite remotes)
    // -------------------------------------------------------------------------

    fn sqlite_events_cover(
        src: &CatalogState,
        dst: &CatalogState,
        transferred: &[CatalogEvent],
    ) -> bool {
        for (actor, src_wm) in &src.actor_watermarks {
            let dst_covers = dst.actor_watermarks.get(actor).is_some_and(|w| w >= src_wm);
            if dst_covers {
                continue;
            }
            let xfer_covers = transferred
                .iter()
                .any(|ev| &ev.ts.actor_id == actor && &ev.ts >= src_wm);
            if !xfer_covers {
                return false;
            }
        }
        true
    }

    fn sync_sqlite_replica(
        &self,
        remote_cfg: &RepoRemote,
        effective_dir: MirrorDirection,
    ) -> Result<MirrorSyncReport> {
        let ep = EndpointUri::parse(&remote_cfg.redacted_uri)?;
        let p = if ep.scheme() == EndpointScheme::File {
            PathBuf::from(ep.file_path_str()?)
        } else {
            return Err(CatalogError::invalid_field(
                "remote.uri",
                "SqliteReplica remote requires a file:// SQLite path",
            ));
        };
        let is_slice = self.split_parent_library_id()?.is_some();
        let local_actor = self.actor_id()?;
        if effective_dir == MirrorDirection::Pull && !p.is_file() {
            return Err(CatalogError::NotFound(format!(
                "remote SQLite store does not exist: {}",
                p.display()
            )));
        }
        let remote_store = if effective_dir == MirrorDirection::Pull {
            SqliteCatalogStore::open_readonly(&p)?
        } else {
            LibraryStore::open(&p)?.catalog
        };
        let local_before = self.load_state()?;
        let remote_before = remote_store.load_state()?;
        let mut to_push = if matches!(effective_dir, MirrorDirection::Sync | MirrorDirection::Push)
        {
            self.pull_events_since(&remote_before.actor_watermarks)?
        } else {
            Vec::new()
        };
        if is_slice {
            to_push.retain(|ev| ev.ts.actor_id == local_actor);
        }
        let to_pull = if matches!(effective_dir, MirrorDirection::Sync | MirrorDirection::Pull) {
            remote_store.pull_events_since(&local_before.actor_watermarks)?
        } else {
            Vec::new()
        };
        let pushed = if to_push.is_empty() {
            0
        } else {
            remote_store.append_events(&to_push)?
        };
        let mut pushed_ckpt = false;
        if matches!(effective_dir, MirrorDirection::Sync | MirrorDirection::Push)
            && !is_slice
            && !Self::sqlite_events_cover(&local_before, &remote_before, &to_push)
        {
            remote_store.merge_checkpoint_state(&local_before)?;
            pushed_ckpt = true;
        }
        let pulled = if to_pull.is_empty() {
            0
        } else {
            self.append_events(&to_pull)?
        };
        if matches!(effective_dir, MirrorDirection::Sync | MirrorDirection::Pull)
            && !Self::sqlite_events_cover(&remote_before, &local_before, &to_pull)
        {
            self.catalog.merge_checkpoint_state(&remote_before)?;
        }
        let local_after = self.load_state()?;
        let remote_after = if pushed > 0 || pushed_ckpt {
            remote_store.load_state()?
        } else {
            remote_before
        };
        let mut wm = remote_after.actor_watermarks.clone();
        for ev in &to_push {
            bump_watermark(&mut wm, &ev.ts);
        }
        for ev in &to_pull {
            bump_watermark(&mut wm, &ev.ts);
        }
        self.update_repo_remote_watermarks(&remote_cfg.name, &wm, now_unix_ms())?;
        Ok(MirrorSyncReport {
            remote_name: remote_cfg.name.clone(),
            redacted_uri: remote_cfg.redacted_uri.clone(),
            direction: effective_dir,
            catalog_id: remote_after.catalog_id.clone(),
            pushed_events: pushed,
            pulled_events: pulled,
            local_assets: local_after.active_assets().len(),
            remote_assets: remote_after.active_assets().len(),
            converged: local_after.active_assets() == remote_after.active_assets()
                && local_after.active_collections() == remote_after.active_collections(),
        })
    }

    /// Synchronizes this `Library` with one named `RepoRemote` (or all configured remotes).
    pub fn mirror(
        &self,
        remote_name: Option<&str>,
        direction: MirrorDirection,
        cfg: &MudroomConfig,
    ) -> Result<Vec<MirrorSyncReport>> {
        let remotes = self.list_repo_remotes()?;
        let selected: Vec<RepoRemoteRecord> = match remote_name {
            Some(name) => {
                let want = name.trim();
                let found = remotes.into_iter().find(|r| r.remote.name == want);
                match found {
                    Some(r) => vec![r],
                    None => {
                        return Err(CatalogError::NotFound(format!("library remote '{want}'")));
                    }
                }
            }
            None => {
                if remotes.is_empty() {
                    return Err(CatalogError::NotFound(
                        "no remotes configured in store (use `mud store remote add`)".to_owned(),
                    ));
                }
                remotes
            }
        };

        let mut reports = Vec::with_capacity(selected.len());
        for rec in selected {
            let remote_cfg = &rec.remote;
            if direction == MirrorDirection::Push && remote_cfg.role == RepoRole::ReadOnlyMirror {
                return Err(CatalogError::invalid_field(
                    "remote.role",
                    format!("refusing to push to read-only mirror '{}'", remote_cfg.name),
                ));
            }
            let effective_dir = if remote_cfg.role == RepoRole::ReadOnlyMirror
                && direction == MirrorDirection::Sync
            {
                MirrorDirection::Pull
            } else {
                direction
            };

            let is_sqlite_peer = remote_cfg.kind == RepoBackendKind::SqliteReplica
                || remote_cfg.redacted_uri.ends_with(".sqlite")
                || remote_cfg.redacted_uri.ends_with(".db");

            let rep = if is_sqlite_peer {
                self.sync_sqlite_replica(remote_cfg, effective_dir)?
            } else {
                let r = match effective_dir {
                    MirrorDirection::Sync => sync_with_remote(self, remote_cfg, cfg)?,
                    MirrorDirection::Pull => pull_from_remote(self, remote_cfg, cfg, false)?,
                    MirrorDirection::Push => push_to_remote(self, remote_cfg, cfg)?,
                };
                MirrorSyncReport {
                    remote_name: r.remote_name,
                    redacted_uri: r.redacted_uri,
                    direction: effective_dir,
                    catalog_id: r.catalog_id,
                    pushed_events: r.pushed_events,
                    pulled_events: r.pulled_events,
                    local_assets: r.local_assets,
                    remote_assets: r.local_assets,
                    converged: r.converged,
                }
            };
            reports.push(rep);
        }
        Ok(reports)
    }

    /// Computes Git-model ahead/behind counts and [`SyncHealth`] for configured
    /// [`RepoRemote`]s without mutating local or remote state.
    pub fn repo_sync_status(
        &self,
        remote_name: Option<&str>,
        cfg: &MudroomConfig,
    ) -> Result<Vec<RepoSyncStatus>> {
        let remotes = self.list_repo_remotes()?;
        let selected: Vec<RepoRemoteRecord> = match remote_name {
            Some(name) => {
                let want = name.trim();
                let found = remotes.into_iter().find(|r| r.remote.name == want);
                match found {
                    Some(r) => vec![r],
                    None => {
                        return Err(CatalogError::NotFound(format!("library remote '{want}'")));
                    }
                }
            }
            None => remotes,
        };

        let local_state = self.load_state()?;
        let is_slice = self.split_parent_library_id()?.is_some();
        let local_actor = self.actor_id()?;
        let mut out = Vec::with_capacity(selected.len());

        for rec in selected {
            let r = &rec.remote;
            let is_sqlite_peer = r.kind == RepoBackendKind::SqliteReplica
                || r.redacted_uri.ends_with(".sqlite")
                || r.redacted_uri.ends_with(".db");

            if !is_sqlite_peer {
                match remote_sync_status_opfile(self, r, rec.last_synced_ms, cfg) {
                    Ok(st) => out.push(st),
                    Err(err) => {
                        let msg = redact_uri_credentials(&err.to_string());
                        let ahead_events = if is_slice {
                            self.catalog_store()
                                .unflushed_events_for_actor(&local_actor)
                                .map(|v| usize::from(!v.is_empty()))
                                .unwrap_or(0)
                        } else {
                            self.catalog_store()
                                .unflushed_events()
                                .map(|v| usize::from(!v.is_empty()))
                                .unwrap_or(0)
                        };
                        out.push(RepoSyncStatus {
                            remote_name: r.name.clone(),
                            redacted_uri: r.redacted_uri.clone(),
                            role: r.role,
                            auto_sync: r.auto_sync,
                            ahead_events,
                            behind_events: 0,
                            health: classify_sync_error(&msg),
                            last_synced_ms: rec.last_synced_ms,
                            error: Some(msg),
                        });
                    }
                }
                continue;
            }

            let res = (|| -> Result<(usize, usize)> {
                let ep = EndpointUri::parse(&r.redacted_uri)?;
                let p = PathBuf::from(ep.file_path_str()?);
                let remote_store = SqliteCatalogStore::open_readonly(&p)?;
                let remote_state = remote_store.load_state()?;
                let ahead_events = self
                    .pull_events_since(&remote_state.actor_watermarks)?
                    .into_iter()
                    .filter(|ev| !is_slice || ev.ts.actor_id == local_actor)
                    .count();
                let behind_events = remote_store
                    .pull_events_since(&local_state.actor_watermarks)?
                    .len();
                Ok((ahead_events, behind_events))
            })();
            match res {
                Ok((ahead_events, behind_events)) => {
                    let health = match (ahead_events, behind_events) {
                        (0, 0) => SyncHealth::Synced,
                        (_, 0) => SyncHealth::Ahead,
                        (0, _) => SyncHealth::Behind,
                        (_, _) => SyncHealth::Diverged,
                    };
                    out.push(RepoSyncStatus {
                        remote_name: r.name.clone(),
                        redacted_uri: r.redacted_uri.clone(),
                        role: r.role,
                        auto_sync: r.auto_sync,
                        ahead_events,
                        behind_events,
                        health,
                        last_synced_ms: rec.last_synced_ms,
                        error: None,
                    });
                }
                Err(err) => {
                    let msg = redact_uri_credentials(&err.to_string());
                    let ahead_events = self
                        .pull_events_since(&rec.remote_watermarks)
                        .map(|evs| {
                            evs.into_iter()
                                .filter(|ev| !is_slice || ev.ts.actor_id == local_actor)
                                .count()
                        })
                        .unwrap_or(0);
                    out.push(RepoSyncStatus {
                        remote_name: r.name.clone(),
                        redacted_uri: r.redacted_uri.clone(),
                        role: r.role,
                        auto_sync: r.auto_sync,
                        ahead_events,
                        behind_events: 0,
                        health: classify_sync_error(&msg),
                        last_synced_ms: rec.last_synced_ms,
                        error: Some(msg),
                    });
                }
            }
        }
        Ok(out)
    }

    /// Opportunistically syncs all reachable `auto_sync = true` remotes in `priority` order,
    /// cleanly skipping offline/unreachable remotes without failing the batch.
    pub fn opportunistic_auto_sync(
        &self,
        cfg: &MudroomConfig,
    ) -> Result<Vec<OpportunisticSyncResult>> {
        let remotes = self.list_repo_remotes()?;
        let mut results = Vec::new();
        for rec in remotes {
            if !rec.remote.auto_sync {
                continue;
            }
            let name = rec.remote.name.clone();
            if let Ok(ep) = EndpointUri::parse(&rec.remote.redacted_uri)
                && ep.scheme() == EndpointScheme::File
                && let Ok(p) = ep.file_path_str()
                && !Path::new(&p).exists()
            {
                results.push(OpportunisticSyncResult {
                    remote_name: name,
                    health: SyncHealth::Offline,
                    report: None,
                    error: Some(format!("remote path not mounted: {p}")),
                });
                continue;
            }
            match self.mirror(Some(&name), MirrorDirection::Sync, cfg) {
                Ok(mut reps) => {
                    let report = reps.pop();
                    let health = match &report {
                        Some(r) if r.converged => SyncHealth::Synced,
                        _ => SyncHealth::Ahead,
                    };
                    results.push(OpportunisticSyncResult {
                        remote_name: name,
                        health,
                        report,
                        error: None,
                    });
                }
                Err(err) => {
                    let msg = redact_uri_credentials(&err.to_string());
                    results.push(OpportunisticSyncResult {
                        remote_name: name,
                        health: classify_sync_error(&msg),
                        report: None,
                        error: Some(msg),
                    });
                }
            }
        }
        Ok(results)
    }

    // -------------------------------------------------------------------------
    // `migrate` (`SQLite <-> Checkout`, `--rebind-prefix`)
    // -------------------------------------------------------------------------

    /// Migrates this `Library` across backends and/or rebinds storage URI prefixes.
    pub fn migrate(&self, opts: &LibraryMigrateOptions) -> Result<LibraryMigrateReport> {
        let mut working_state = self.load_state()?;
        let actor_id = self.actor_id()?;
        let (mut clock, now_ms) = self.next_clock_with_state(&working_state, &actor_id)?;

        if let MigrateTarget::Sqlite(dst_path) = &opts.target
            && let Some(src_path) = self.path()
        {
            let src_canon = fs::canonicalize(src_path).unwrap_or_else(|_| src_path.to_path_buf());
            let dst_canon = fs::canonicalize(dst_path).unwrap_or_else(|_| {
                dst_path
                    .parent()
                    .and_then(|p| fs::canonicalize(p).ok())
                    .map_or_else(
                        || dst_path.to_path_buf(),
                        |p| dst_path.file_name().map_or(p.clone(), |f| p.join(f)),
                    )
            });
            if src_canon == dst_canon {
                return Err(CatalogError::invalid_field(
                    "target",
                    "target SQLite path matches the open source library; omit --to / use --in-place",
                ));
            }
        }

        let mut rebind_events = Vec::new();
        let mut assets_rebound_set = BTreeSet::new();
        let mut locations_rebound = 0usize;

        if !opts.rebind_prefixes.is_empty() {
            for asset in working_state.active_assets() {
                for binding in &asset.locations {
                    let mut cur_ep = binding.endpoint_uri.clone();
                    let mut cur_rel = binding.rel_path.clone();
                    let mut changed = false;
                    for (from, to) in &opts.rebind_prefixes {
                        if let Some((new_ep, new_rel)) =
                            rebind_endpoint_and_rel(&cur_ep, &cur_rel, from, to)?
                        {
                            cur_ep = new_ep;
                            cur_rel = new_rel;
                            changed = true;
                        }
                    }
                    if !changed {
                        continue;
                    }
                    if opts.verify && cur_ep.scheme() == EndpointScheme::File {
                        let base = PathBuf::from(cur_ep.file_path_str()?);
                        let target_file = join_rel_path(&base, &cur_rel);
                        if !target_file.is_file() {
                            return Err(CatalogError::NotFound(format!(
                                "verify failed: rebound target '{}' does not exist",
                                target_file.display()
                            )));
                        }
                        let (got_id, got_len) = hash_file_blake3(&target_file)?;
                        if got_id != asset.id {
                            return Err(CatalogError::invalid_field(
                                "verify",
                                format!(
                                    "blake3 mismatch at '{}' (expected {}, got {})",
                                    target_file.display(),
                                    asset.id.short_hex_8(),
                                    got_id.short_hex_8()
                                ),
                            ));
                        }
                        if let Some(exp_len) = asset.byte_len
                            && got_len != exp_len
                        {
                            return Err(CatalogError::invalid_field(
                                "verify",
                                format!(
                                    "byte_len mismatch at '{}' (expected {exp_len}, got {got_len})",
                                    target_file.display()
                                ),
                            ));
                        }
                    }
                    let mut new_binding = binding.clone();
                    new_binding.endpoint_uri = cur_ep;
                    new_binding.rel_path = cur_rel;
                    new_binding.present = true;

                    let rem_ev = make_event(
                        &mut clock,
                        now_ms,
                        CatalogOp::RemoveLocation {
                            asset_id: asset.id,
                            key: binding.key(),
                        },
                    )?;
                    let up_ev = make_event(
                        &mut clock,
                        now_ms,
                        CatalogOp::UpsertLocation {
                            asset_id: asset.id,
                            binding: new_binding,
                        },
                    )?;
                    rebind_events.push(rem_ev);
                    rebind_events.push(up_ev);
                    assets_rebound_set.insert(AssetKey(asset.id));
                    locations_rebound += 1;
                }
            }
            for ev in &rebind_events {
                working_state.apply_event(ev)?;
            }
        }

        let mut updated_locations = Vec::new();
        let mut loc_by_id: BTreeMap<LocationId, LocationRecord> = BTreeMap::new();
        let mut registry_rebound = 0usize;
        for mut loc in self.list_locations()? {
            loc_by_id.insert(loc.id.clone(), loc.clone());
            let mut changed = false;
            for (from, to) in &opts.rebind_prefixes {
                if let Some(new_uri) = rebind_uri_prefix(&loc.redacted_uri, from, to) {
                    loc.redacted_uri = redact_uri_credentials(&new_uri);
                    changed = true;
                }
            }
            if changed {
                registry_rebound += 1;
                if let Ok(ep) = EndpointUri::parse(&loc.redacted_uri) {
                    loc.kind = LocationKind::from_scheme(ep.scheme());
                }
            }
            updated_locations.push(loc);
        }

        let mut rebound_indexed = Vec::new();
        let mut removed_indexed_keys = Vec::new();
        let mut newly_ensured_locations = Vec::new();
        if !opts.rebind_prefixes.is_empty() {
            for idx in self.list_all_indexed_files()? {
                let Some(old_loc) = loc_by_id.get(&idx.location_id) else {
                    rebound_indexed.push(idx);
                    continue;
                };
                let Ok(old_ep) = EndpointUri::parse(&old_loc.redacted_uri) else {
                    rebound_indexed.push(idx);
                    continue;
                };
                let mut cur_ep = old_ep.clone();
                let mut cur_rel = idx.rel_path.clone();
                let mut changed = false;
                for (from, to) in &opts.rebind_prefixes {
                    if let Some((new_ep, new_rel)) =
                        rebind_endpoint_and_rel(&cur_ep, &cur_rel, from, to)?
                    {
                        cur_ep = new_ep;
                        cur_rel = new_rel;
                        changed = true;
                    }
                }
                if !changed {
                    rebound_indexed.push(idx);
                    continue;
                }
                if cur_rel != idx.rel_path {
                    removed_indexed_keys.push((idx.location_id.clone(), idx.rel_path.clone()));
                }
                let target_uri = redact_uri_credentials(cur_ep.as_str());
                let target_loc_id = if let Some(found) = updated_locations
                    .iter()
                    .chain(newly_ensured_locations.iter())
                    .find(|l| l.redacted_uri == target_uri)
                {
                    found.id.clone()
                } else {
                    let new_id = LocationId::from_uri(&cur_ep);
                    let new_rec = LocationRecord {
                        id: new_id.clone(),
                        name: infer_location_name(&cur_ep),
                        kind: LocationKind::from_scheme(cur_ep.scheme()),
                        redacted_uri: target_uri,
                        volume_identity: old_loc.volume_identity.clone(),
                        role: old_loc.role,
                        auth_binding: old_loc.auth_binding.clone(),
                        reachability: old_loc.reachability.clone(),
                        last_online_ms: old_loc.last_online_ms,
                        indexed_file_count: 0,
                        indexed_total_bytes: 0,
                    };
                    newly_ensured_locations.push(new_rec);
                    new_id
                };
                if target_loc_id != idx.location_id {
                    removed_indexed_keys.push((idx.location_id.clone(), idx.rel_path.clone()));
                }
                let mut new_idx = idx;
                new_idx.location_id = target_loc_id;
                new_idx.rel_path = cur_rel;
                rebound_indexed.push(new_idx);
            }
        } else {
            rebound_indexed = self.list_all_indexed_files()?;
        }
        updated_locations.extend(newly_ensured_locations);

        let mut all_events = self.pull_events_since(&BTreeMap::new())?;
        all_events.extend(rebind_events.clone());

        let assets_migrated = working_state.active_assets().len();
        let collections_migrated = working_state.active_collections().len();
        let variants_migrated: usize = working_state
            .active_assets()
            .iter()
            .map(|a| a.variants.len())
            .sum();

        let target_label = match &opts.target {
            MigrateTarget::InPlace => "in_place".to_owned(),
            MigrateTarget::Sqlite(p) => format!("sqlite:{}", p.display()),
        };

        if opts.dry_run {
            return Ok(LibraryMigrateReport {
                target: target_label,
                dry_run: true,
                assets_migrated,
                collections_migrated,
                variants_migrated,
                assets_rebound: assets_rebound_set.len(),
                locations_rebound,
                registry_rebound,
                events_emitted: rebind_events.len(),
            });
        }

        match &opts.target {
            MigrateTarget::InPlace => {
                if !rebind_events.is_empty() {
                    self.append_events(&rebind_events)?;
                }
                if registry_rebound > 0 || !removed_indexed_keys.is_empty() {
                    for loc in &updated_locations {
                        self.upsert_location(loc)?;
                    }
                    self.remove_indexed_file_keys(&removed_indexed_keys)?;
                    self.upsert_indexed_files(&rebound_indexed)?;
                }
            }
            MigrateTarget::Sqlite(dst_path) => {
                let target_lib = Self::init(
                    dst_path,
                    LibraryInitOptions {
                        catalog_id: Some(working_state.catalog_id.clone()),
                        library_id: None,
                        actor_id: Some(actor_id),
                        force: opts.force,
                    },
                )?;
                let events_to_replay = if all_events.is_empty() && assets_migrated > 0 {
                    working_state.to_seed_events_now(&self.actor_id()?)?
                } else {
                    all_events
                };
                target_lib
                    .catalog_store()
                    .rebuild_from_state_and_events(&working_state, &events_to_replay)?;
                for loc in &updated_locations {
                    target_lib.upsert_location(loc)?;
                }
                target_lib.upsert_indexed_files(&rebound_indexed)?;
                for w in self.list_watchers()? {
                    target_lib.upsert_watcher(&w)?;
                }
                for rem in self.list_repo_remotes()? {
                    target_lib.upsert_repo_remote_record(&rem)?;
                }
            }
        }

        Ok(LibraryMigrateReport {
            target: target_label,
            dry_run: false,
            assets_migrated,
            collections_migrated,
            variants_migrated,
            assets_rebound: assets_rebound_set.len(),
            locations_rebound,
            registry_rebound,
            events_emitted: rebind_events.len(),
        })
    }

    // -------------------------------------------------------------------------
    // `merge` (Conflict-Free Combination with `PreserveAsVirtualCopy`)
    // -------------------------------------------------------------------------

    /// Merges one or more source `LibraryStore`s into `self`, preserving concurrent
    /// variant edit conflicts as deterministic idempotent virtual copies by default.
    pub fn merge_from(
        &self,
        others: &[&LibraryStore],
        opts: &LibraryMergeOptions,
    ) -> Result<LibraryMergeReport> {
        let _lock = self
            .reconcile_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut working = self.load_state()?;
        let assets_before = working.active_assets().len();
        let actor_id = self.actor_id()?;
        let (mut clock, now_ms) = self.next_clock_with_state(&working, &actor_id)?;

        let mut virtual_copies_preserved = 0usize;
        let mut locations_merged = 0usize;
        let mut collected_events: Vec<CatalogEvent> = self.pull_events_since(&BTreeMap::new())?;
        let mut seen_event_ts: BTreeSet<HlcTimestamp> =
            collected_events.iter().map(|e| e.ts.clone()).collect();

        let mut merged_registry = self.list_locations()?;
        let mut merged_watchers = self.list_watchers()?;

        for other in others {
            let other_state = other.load_state()?;
            let other_is_slice = other.split_parent_library_id()?.is_some();
            let other_actor = other.actor_id()?;

            let before_conflicts: BTreeSet<(AssetKey, VariantId, HlcTimestamp)> = working
                .variant_conflicts()
                .into_iter()
                .map(|c| (AssetKey(c.asset_id), c.variant_id, c.conflict_rev))
                .collect();

            let col_events = if opts.merge_collections_by_name {
                merge_collections_by_name_into(&mut working, &other_state, &mut clock, now_ms)?
            } else {
                Vec::new()
            };

            // Merge states via CRDT v2 registers (VariantRecipeMvr preserves concurrent branches
            // non-destructively without synthetic merge events or false positives on sequential edits).
            for wm in other_state.actor_watermarks.values() {
                clock.receive(now_ms, wm);
            }
            working.merge(&other_state);

            let newly_conflicted: Vec<VariantConflict> = working
                .variant_conflicts()
                .into_iter()
                .filter(|c| {
                    !before_conflicts.contains(&(
                        AssetKey(c.asset_id),
                        c.variant_id.clone(),
                        c.conflict_rev.clone(),
                    ))
                })
                .collect();

            let mut resolution_events = Vec::new();
            if opts.policy == EditConflictPolicy::HlcLww {
                for c in newly_conflicted {
                    let evs = working.resolve_variant_conflict_events(
                        &VariantRef {
                            asset_id: c.asset_id,
                            variant_id: c.variant_id.clone(),
                        },
                        Some(&c.conflict_rev),
                        ConflictResolutionChoice::KeepA,
                        None,
                        &mut clock,
                        now_ms,
                    )?;
                    working.apply_events(&evs)?;
                    resolution_events.extend(evs);
                }
            } else {
                virtual_copies_preserved += newly_conflicted.len();
            }

            let other_events = other.pull_events_since(&BTreeMap::new())?;
            for ev in other_events {
                if other_is_slice && ev.ts.actor_id != other_actor {
                    continue;
                }
                if seen_event_ts.insert(ev.ts.clone()) {
                    collected_events.push(ev);
                }
            }
            for ev in col_events.into_iter().chain(resolution_events) {
                if seen_event_ts.insert(ev.ts.clone()) {
                    collected_events.push(ev);
                }
            }

            // Merge I/O locations with display-name disambiguation ("Name (2)").
            for mut loc in other.list_locations()? {
                if let Some(existing) = merged_registry
                    .iter()
                    .find(|l| l.redacted_uri == loc.redacted_uri)
                {
                    let _ = existing;
                    continue;
                }
                let mut candidate_name = loc.name.clone();
                let mut suffix = 2u32;
                while merged_registry.iter().any(|l| l.name == candidate_name) {
                    candidate_name = format!("{} ({suffix})", loc.name);
                    suffix += 1;
                }
                loc.name = candidate_name;
                merged_registry.push(loc);
                locations_merged += 1;
            }
            for w in other.list_watchers()? {
                if !merged_watchers.iter().any(|cur| cur.id == w.id) {
                    merged_watchers.push(w);
                }
            }
        }

        collected_events.sort_by(|a, b| a.ts.cmp(&b.ts));
        let assets_after = working.active_assets().len();
        let collections_after = working.active_collections().len();
        let variants_after: usize = working
            .active_assets()
            .iter()
            .map(|a| a.variants.len())
            .sum();

        if !opts.dry_run {
            self.catalog_store()
                .rebuild_preserving_flushed_events(&working, &collected_events)?;
            for loc in &merged_registry {
                self.upsert_location(loc)?;
            }
            for w in &merged_watchers {
                self.upsert_watcher(w)?;
            }
            for other in others {
                let idx = other.list_all_indexed_files()?;
                self.upsert_indexed_files(&idx)?;
            }
        }

        Ok(LibraryMergeReport {
            assets_before,
            assets_after,
            collections_after,
            variants_after,
            virtual_copies_preserved,
            locations_merged,
            events_total: collected_events.len(),
            dry_run: opts.dry_run,
        })
    }

    /// Merges another `library.sqlite` or external catalog file (`.lrcat`, `.mudroom.cat.json`, etc.) into `self`.
    pub fn merge_from_path(
        &self,
        other_path: impl AsRef<Path>,
        opts: &LibraryMergeOptions,
    ) -> Result<LibraryMergeReport> {
        self.merge_from_paths(&[other_path.as_ref().to_path_buf()], opts)
    }

    /// Merges multiple `library.sqlite` or external catalog files into `self` in one pass.
    pub fn merge_from_paths(
        &self,
        other_paths: &[PathBuf],
        opts: &LibraryMergeOptions,
    ) -> Result<LibraryMergeReport> {
        if other_paths.is_empty() {
            return Err(CatalogError::invalid_field(
                "others",
                "no source libraries supplied",
            ));
        }
        let actor = self.actor_id()?;
        let cat_id = self.catalog_id()?;
        let mut loaded: Vec<LibraryStore> = Vec::with_capacity(other_paths.len());
        for p in other_paths {
            if is_sqlite_library_file(p)? {
                loaded.push(Self::open_existing(p)?);
            } else {
                let fmt = CatalogFormat::infer_from_path(p)?;
                let import_opts = ImportOptions::new(actor.clone(), cat_id.clone());
                let imported = import_with_format(fmt, p, &import_opts)?;
                let tmp_mem = Self::open_in_memory()?;
                let seed_events = imported.state.to_seed_events_now(&actor)?;
                tmp_mem
                    .catalog_store()
                    .rebuild_from_state_and_events(&imported.state, &seed_events)?;
                loaded.push(tmp_mem);
            }
        }
        let refs: Vec<&LibraryStore> = loaded.iter().collect();
        self.merge_from(&refs, opts)
    }

    // -------------------------------------------------------------------------
    // `split` (`CheckoutSlice` zero-clobber roundtrip & `ArchiveExtract`)
    // -------------------------------------------------------------------------

    /// Extracts a scoped sub-`Library` matching `opts.query` to `target_path`.
    pub fn split_to(
        &self,
        target_path: impl AsRef<Path>,
        opts: &LibrarySplitOptions,
    ) -> Result<LibrarySplitReport> {
        if opts.prune_source && opts.mode != SplitMode::ArchiveExtract {
            return Err(CatalogError::invalid_field(
                "prune_source",
                "--prune-source is only supported with --mode archive-extract",
            ));
        }
        let parent_state = self.load_state()?;
        let parent_lib_id = self.library_id()?;
        let parent_actor = self.actor_id()?;

        let predicate = if let Some(ref q) = opts.query
            && !q.trim().is_empty()
        {
            let parsed = parse_query(q)
                .map_err(|e| CatalogError::invalid_field("query", e.format_with_input(q)))?;
            SmartPredicate::from_parsed_query(&parsed)?
        } else {
            None
        };

        let mut asset_col_names: BTreeMap<AssetKey, Vec<String>> = BTreeMap::new();
        let mut asset_col_ids: BTreeMap<AssetKey, Vec<CollectionId>> = BTreeMap::new();
        for col in parent_state.active_collections() {
            if let CollectionKind::Static { items } = col.kind {
                for it in items {
                    let k = AssetKey(it.asset_id);
                    asset_col_names.entry(k).or_default().push(col.name.clone());
                    asset_col_ids.entry(k).or_default().push(col.id.clone());
                }
            }
        }

        let parent_loc_defs = parent_state.active_location_defs();
        let mut matched_keys = BTreeSet::new();
        for asset in parent_state.active_assets() {
            let ok = match predicate {
                Some(ref pred) => {
                    let rows = crate::model::project_asset_typed_tags(&asset);
                    let k = AssetKey(asset.id);
                    let cols = asset_col_names.get(&k).cloned().unwrap_or_default();
                    let col_ids = asset_col_ids.get(&k).cloned().unwrap_or_default();
                    pred.matches_with_ctx_and_defs(&asset, &rows, &cols, &col_ids, &parent_loc_defs)
                }
                None => true,
            };
            if ok {
                matched_keys.insert(AssetKey(asset.id));
            }
        }

        let target_actor = match &opts.new_actor_id {
            Some(a) => {
                if opts.mode == SplitMode::CheckoutSlice && a == &parent_actor {
                    return Err(CatalogError::invalid_field(
                        "new_actor_id",
                        "CheckoutSlice must assign a fresh ActorId distinct from parent",
                    ));
                }
                a.clone()
            }
            None => generate_fresh_slice_actor(&parent_actor),
        };

        let target_cat_id = match opts.mode {
            SplitMode::CheckoutSlice => parent_state.catalog_id.clone(),
            SplitMode::ArchiveExtract => format!("{}-extract", parent_state.catalog_id),
        };
        let mut slice_state = CatalogState::new(target_cat_id)?;

        let mut referenced_uris = BTreeSet::new();
        let mut referenced_loc_ids = BTreeSet::new();
        let mut variants_included = 0usize;
        for key in &matched_keys {
            if let Some(ac) = parent_state.assets.get(key) {
                let cloned_ac = ac.clone();
                if let Some(resolved) = cloned_ac.resolve(key.as_asset_id()) {
                    variants_included += resolved.variants.len();
                    for loc in &resolved.locations {
                        referenced_uris.insert(redact_uri_credentials(loc.endpoint_uri.as_str()));
                    }
                    for rep in &resolved.replicas {
                        referenced_loc_ids.insert(rep.location_id.clone());
                        if let Some(def) = parent_state.get_location_def(&rep.location_id)
                            && let Some(ref raw_uri) = def.canonical_uri
                        {
                            referenced_uris.insert(redact_uri_credentials(raw_uri));
                        }
                    }
                }
                slice_state.assets.insert(*key, cloned_ac);
            }
        }
        for lid in &referenced_loc_ids {
            if let Some(loc_crdt) = parent_state.locations.get(lid) {
                slice_state.locations.insert(lid.clone(), loc_crdt.clone());
            }
        }
        for (from_key, alias_reg) in &parent_state.aliases {
            if matched_keys.contains(&AssetKey(alias_reg.value.to_id)) {
                slice_state.aliases.insert(*from_key, alias_reg.clone());
            }
        }
        for (sid, ls_crdt) in &parent_state.link_suggestions {
            if let Some(resolved) = ls_crdt.resolve()
                && (matched_keys.contains(&AssetKey(resolved.target_asset_id))
                    || matched_keys.contains(&AssetKey(resolved.incoming_asset_id)))
            {
                slice_state
                    .link_suggestions
                    .insert(sid.clone(), ls_crdt.clone());
            }
        }

        // Prune collections to matched items WITHOUT emitting RemoveCollectionItem tombstones.
        let mut needed_cols = BTreeSet::new();
        for (cid, col_crdt) in &parent_state.collections {
            let Some(resolved) = col_crdt.resolve(cid.clone()) else {
                continue;
            };
            let include = match resolved.kind {
                CollectionKind::Static { items } => items
                    .iter()
                    .any(|it| matched_keys.contains(&AssetKey(it.asset_id))),
                CollectionKind::Smart { .. } => true,
                CollectionKind::Container => false,
            };
            if include {
                needed_cols.insert(cid.clone());
                let mut cur_parent = resolved.parent_id;
                while let Some(pid) = cur_parent {
                    if !needed_cols.insert(pid.clone()) {
                        break;
                    }
                    cur_parent = parent_state.get_collection(&pid).and_then(|p| p.parent_id);
                }
            }
        }

        for cid in needed_cols {
            if let Some(col_crdt) = parent_state.collections.get(&cid) {
                let mut scoped_col = col_crdt.clone();
                if matches!(
                    scoped_col.role.as_ref().map(|r| r.value),
                    Some(CollectionRole::Album) | None
                ) {
                    scoped_col
                        .items
                        .retain(|vref, _| matched_keys.contains(&AssetKey(vref.asset_id)));
                }
                slice_state.collections.insert(cid, scoped_col);
            }
        }

        // Record parent HLC floor before clearing actor_watermarks so slice edits win
        // under parent clock skew without marking omitted parent events as seen.
        let split_base_max_hlc = max_state_hlc(&parent_state)
            .into_iter()
            .chain(max_state_hlc(&slice_state))
            .max();

        // CRITICAL: Never advance slice actor_watermarks past omitted parent events.
        slice_state.actor_watermarks.clear();

        let scoped_locations: Vec<LocationRecord> = self
            .list_locations()?
            .into_iter()
            .filter(|l| {
                referenced_loc_ids.contains(&l.id) || referenced_uris.contains(&l.redacted_uri)
            })
            .collect();
        let scoped_indexed: Vec<IndexedFileRecord> = self
            .list_all_indexed_files()?
            .into_iter()
            .filter(|idx| {
                idx.asset_id
                    .is_some_and(|aid| matched_keys.contains(&AssetKey(aid)))
            })
            .collect();

        let target_lib_id = generate_library_id(&target_path.as_ref().display().to_string());
        let collections_included = slice_state.active_collections().len();

        if opts.dry_run {
            return Ok(LibrarySplitReport {
                mode: opts.mode,
                target_path: target_path.as_ref().to_path_buf(),
                source_library_id: parent_lib_id,
                target_library_id: target_lib_id,
                target_actor_id: target_actor,
                matched_assets: matched_keys.len(),
                collections_included,
                variants_included,
                locations_included: scoped_locations.len(),
                pruned_from_source: 0,
                dry_run: true,
            });
        }

        let target_lib = Self::init(
            target_path.as_ref(),
            LibraryInitOptions {
                catalog_id: Some(slice_state.catalog_id.clone()),
                library_id: Some(target_lib_id.clone()),
                actor_id: Some(target_actor.clone()),
                force: opts.force,
            },
        )?;

        match opts.mode {
            SplitMode::CheckoutSlice => {
                target_lib.set_meta("split_parent_library_id", &parent_lib_id)?;
                if let Some(ref q) = opts.query {
                    target_lib.set_meta("split_scope_query", q)?;
                }
                if let Some(ref floor_hlc) = split_base_max_hlc {
                    target_lib
                        .set_meta("split_base_max_hlc", &serde_json::to_string(floor_hlc)?)?;
                }
                // Scoped materialized state carries original HLCs; catalog_events starts clean for fresh-ActorId field ops.
                target_lib
                    .catalog_store()
                    .rebuild_from_state_and_events(&slice_state, &[])?;
            }
            SplitMode::ArchiveExtract => {
                let seed_events = slice_state.to_seed_events_now(&target_actor)?;
                target_lib
                    .catalog_store()
                    .rebuild_from_state_and_events(&slice_state, &seed_events)?;
            }
        }

        for loc in &scoped_locations {
            target_lib.upsert_location(loc)?;
        }
        target_lib.upsert_indexed_files(&scoped_indexed)?;

        let mut pruned_from_source = 0usize;
        if opts.mode == SplitMode::ArchiveExtract && opts.prune_source {
            // Verify target parity before pruning source assets.
            let verified = target_lib.load_state()?;
            if verified.active_assets().len() != matched_keys.len() {
                return Err(CatalogError::Storage(
                    "archive-extract target parity verification failed; aborting --prune-source"
                        .to_owned(),
                ));
            }
            let (mut clock, now_ms) = self.next_clock()?;
            let mut del_events = Vec::with_capacity(matched_keys.len());
            for k in &matched_keys {
                del_events.push(make_event(
                    &mut clock,
                    now_ms,
                    CatalogOp::DeleteAsset {
                        asset_id: k.as_asset_id(),
                    },
                )?);
            }
            self.append_events(&del_events)?;
            pruned_from_source = matched_keys.len();
        }

        Ok(LibrarySplitReport {
            mode: opts.mode,
            target_path: target_path.as_ref().to_path_buf(),
            source_library_id: parent_lib_id,
            target_library_id: target_lib_id,
            target_actor_id: target_actor,
            matched_assets: matched_keys.len(),
            collections_included,
            variants_included,
            locations_included: scoped_locations.len(),
            pruned_from_source,
            dry_run: false,
        })
    }

    // -------------------------------------------------------------------------
    // `io <-> catalog` Ingest Bridge (`reconcile_ingest`)
    // -------------------------------------------------------------------------

    /// Reconciles a committed `mudroom-io` transfer into this `Library` (`CatalogState` CRDT +
    /// `location_registry` + `location_index` + raw `ingest|*` KV provenance tags).
    pub fn reconcile_ingest(
        &self,
        commit: &CommittedTransfer,
        opts: &ReconcileIngestOptions,
    ) -> Result<ReconcileIngestReport> {
        let _lock = self
            .reconcile_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let state = self.load_state()?;
        let actor_id = self.actor_id()?;
        let floor_hlc = self.split_base_max_hlc()?;

        let done_dests: Vec<_> = commit
            .destinations
            .iter()
            .filter(|d| d.status.is_done())
            .collect();
        let dest_probed: Vec<Option<ProbedMediaFile>> = done_dests
            .iter()
            .map(|d| {
                if d.dest_uri.scheme() == EndpointScheme::File {
                    let root = PathBuf::from(d.dest_uri.file_path_str().ok()?);
                    let full = join_rel_path(&root, &d.dest_key);
                    probe_media_file(&full, Some(&root)).ok()
                } else {
                    None
                }
            })
            .collect();

        let mut working = state;
        let (events, rep) = reconcile_ingest_into_state_inner(
            &mut working,
            &actor_id,
            commit,
            &dest_probed,
            floor_hlc.as_ref(),
            opts,
        )?;
        if !events.is_empty() {
            self.append_events(&events)?;
        }

        let src_loc = self.ensure_location_for_uri(
            &commit.source_uri,
            LocationUsageRole::SourceOnly,
            commit.committed_at_ms,
        )?;
        let mut idx_updates = Vec::new();
        for (idx, d) in done_dests.iter().enumerate() {
            let dest_loc = self.ensure_location_for_uri(
                &d.dest_uri,
                LocationUsageRole::WorkingStore,
                commit.committed_at_ms,
            )?;
            let probe_for_dest = dest_probed.get(idx).and_then(|o| o.as_ref());
            idx_updates.push(IndexedFileRecord {
                location_id: dest_loc.id,
                rel_path: d.dest_key.clone(),
                byte_len: Some(commit.byte_len),
                mtime_ns: commit.mtime_ns,
                etag: None,
                asset_id: Some(rep.target_asset_id),
                sidecar_path: probe_for_dest.and_then(|p| p.sidecar_rel_path.clone()),
                sidecar_blake3: probe_for_dest.and_then(|p| p.sidecar_blake3),
                presence: LocationPresence::PresentLastScan,
                last_seen_ms: commit.committed_at_ms,
            });
        }
        if commit.mode == TransferMode::Move && commit.source_removed {
            idx_updates.push(IndexedFileRecord {
                location_id: src_loc.id,
                rel_path: commit.source_key.clone(),
                byte_len: Some(commit.byte_len),
                mtime_ns: commit.mtime_ns,
                etag: None,
                asset_id: Some(rep.target_asset_id),
                sidecar_path: None,
                sidecar_blake3: None,
                presence: LocationPresence::Tombstoned,
                last_seen_ms: commit.committed_at_ms,
            });
        } else if opts.bind_source {
            idx_updates.push(IndexedFileRecord {
                location_id: src_loc.id,
                rel_path: commit.source_key.clone(),
                byte_len: Some(commit.byte_len),
                mtime_ns: commit.mtime_ns,
                etag: None,
                asset_id: Some(rep.target_asset_id),
                sidecar_path: None,
                sidecar_blake3: None,
                presence: LocationPresence::PresentLastScan,
                last_seen_ms: commit.committed_at_ms,
            });
        }
        self.upsert_indexed_files(&idx_updates)?;
        Ok(rep)
    }

    /// Creates a [`LibraryIngestObserver`] implementing [`TransferCommitObserver`] for `mudroom-io`.
    pub fn ingest_bridge_observer(
        &self,
        opts: ReconcileIngestOptions,
    ) -> Arc<LibraryIngestObserver> {
        Arc::new(LibraryIngestObserver {
            library: self.clone(),
            opts,
            reports: Mutex::new(Vec::new()),
            errors: Mutex::new(Vec::new()),
        })
    }
}

/// Persisted `RepoRemote` paired with its last-known sync watermarks and timestamp.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepoRemoteRecord {
    pub remote: RepoRemote,
    pub remote_watermarks: BTreeMap<ActorId, HlcTimestamp>,
    pub last_synced_ms: Option<i64>,
}

#[derive(Debug, Clone, Default)]
pub struct ScanLocationOptions {
    pub compute_blake3: bool,
    pub use_etag: bool,
    pub prune_missing: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScanLocationReport {
    pub location_id: LocationId,
    pub reachability: ReachabilityState,
    pub scanned_entries: usize,
    pub missing_marked: usize,
    pub not_modified: bool,
    pub total_indexed: u64,
}

#[derive(Debug, Clone)]
pub struct LocationIndexQuery {
    pub location_id: LocationId,
    pub prefix: Option<String>,
    pub search: Option<String>,
    pub presence: Option<LocationPresence>,
    pub include_tombstoned: bool,
    pub offset: usize,
    pub limit: usize,
}

impl LocationIndexQuery {
    pub fn for_location(location_id: LocationId) -> Self {
        Self {
            location_id,
            prefix: None,
            search: None,
            presence: None,
            include_tombstoned: false,
            offset: 0,
            limit: 100,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LocationIndexPage {
    pub location_id: LocationId,
    pub total: usize,
    pub offset: usize,
    pub limit: usize,
    pub entries: Vec<IndexedFileRecord>,
}

#[derive(Debug, Clone, Default)]
pub struct RebindLocationOptions {
    pub from_prefix: String,
    pub to_prefix: String,
    pub volume_identity: Option<String>,
    pub verify: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RebindLocationReport {
    pub locations_rebound: usize,
    pub assets_rebound: usize,
    pub bindings_rebound: usize,
    pub events_emitted: usize,
    pub normalized_from: String,
    pub normalized_to: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub normalized_volume_identity: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpportunisticSyncResult {
    pub remote_name: String,
    pub health: SyncHealth,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<MirrorSyncReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

fn classify_sync_error(msg: &str) -> SyncHealth {
    let low = msg.to_ascii_lowercase();
    if low.contains("auth")
        || low.contains("password")
        || low.contains("401")
        || low.contains("403")
    {
        SyncHealth::AuthNeeded
    } else if low.contains("not found")
        || low.contains("no such file")
        || low.contains("connection")
        || low.contains("timed out")
        || low.contains("offline")
        || low.contains("unreachable")
        || low.contains("not mounted")
    {
        SyncHealth::Offline
    } else {
        SyncHealth::Error
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MirrorDirection {
    Sync,
    Pull,
    Push,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MirrorSyncReport {
    pub remote_name: String,
    pub redacted_uri: String,
    pub direction: MirrorDirection,
    pub catalog_id: String,
    pub pushed_events: usize,
    pub pulled_events: usize,
    pub local_assets: usize,
    pub remote_assets: usize,
    pub converged: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MigrateTarget {
    InPlace,
    Sqlite(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryMigrateOptions {
    pub target: MigrateTarget,
    pub rebind_prefixes: Vec<(String, String)>,
    pub verify: bool,
    pub force: bool,
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryMigrateReport {
    pub target: String,
    pub dry_run: bool,
    pub assets_migrated: usize,
    pub collections_migrated: usize,
    pub variants_migrated: usize,
    pub assets_rebound: usize,
    pub locations_rebound: usize,
    pub registry_rebound: usize,
    pub events_emitted: usize,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EditConflictPolicy {
    #[default]
    PreserveAsVirtualCopy,
    HlcLww,
}

#[derive(Debug, Clone, Default)]
pub struct LibraryMergeOptions {
    pub policy: EditConflictPolicy,
    pub merge_collections_by_name: bool,
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryMergeReport {
    pub assets_before: usize,
    pub assets_after: usize,
    pub collections_after: usize,
    pub variants_after: usize,
    pub virtual_copies_preserved: usize,
    pub locations_merged: usize,
    pub events_total: usize,
    pub dry_run: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SplitMode {
    #[default]
    CheckoutSlice,
    ArchiveExtract,
}

#[derive(Debug, Clone, Default)]
pub struct LibrarySplitOptions {
    pub query: Option<String>,
    pub mode: SplitMode,
    pub new_actor_id: Option<ActorId>,
    pub prune_source: bool,
    pub force: bool,
    pub dry_run: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibrarySplitReport {
    pub mode: SplitMode,
    pub target_path: PathBuf,
    pub source_library_id: String,
    pub target_library_id: String,
    pub target_actor_id: ActorId,
    pub matched_assets: usize,
    pub collections_included: usize,
    pub variants_included: usize,
    pub locations_included: usize,
    pub pruned_from_source: usize,
    pub dry_run: bool,
}

#[derive(Debug, Clone)]
pub struct ReconcileIngestOptions {
    pub batch_id: String,
    pub primary_role: LocationRole,
    pub backup_role: LocationRole,
    pub bind_source: bool,
    pub stamp_ingest_tags: bool,
    pub watcher_id: Option<String>,
    pub match_opts: MatchOptions,
}

impl Default for ReconcileIngestOptions {
    fn default() -> Self {
        Self {
            batch_id: format!("batch-{}", now_unix_ms()),
            primary_role: LocationRole::Original,
            backup_role: LocationRole::BackupCopy,
            bind_source: false,
            stamp_ingest_tags: true,
            watcher_id: None,
            match_opts: MatchOptions::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileIngestReport {
    pub target_asset_id: AssetId,
    pub action: IngestActionKind,
    pub locations_attached: usize,
    pub source_retired: bool,
    pub tags_stamped: usize,
}

/// Thread-safe `mudroom-io::TransferCommitObserver` bridging transfers directly into `LibraryStore`.
pub struct LibraryIngestObserver {
    library: LibraryStore,
    opts: ReconcileIngestOptions,
    reports: Mutex<Vec<ReconcileIngestReport>>,
    errors: Mutex<Vec<String>>,
}

impl LibraryIngestObserver {
    pub fn reports(&self) -> Vec<ReconcileIngestReport> {
        self.reports
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn errors(&self) -> Vec<String> {
        self.errors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl TransferCommitObserver for LibraryIngestObserver {
    fn on_transfer_committed(&self, commit: &CommittedTransfer) {
        match self.library.reconcile_ingest(commit, &self.opts) {
            Ok(rep) => {
                self.reports
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(rep);
            }
            Err(err) => {
                self.errors
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(redact_uri_credentials(&err.to_string()));
            }
        }
    }
}

/// Pure CRDT + `io <-> catalog` reconciliation over an in-memory [`CatalogState`].
pub fn reconcile_ingest_into_state(
    state: &mut CatalogState,
    actor_id: &ActorId,
    commit: &CommittedTransfer,
    probed: Option<&ProbedMediaFile>,
    opts: &ReconcileIngestOptions,
) -> Result<(Vec<CatalogEvent>, ReconcileIngestReport)> {
    let dest_count = commit
        .destinations
        .iter()
        .filter(|d| d.status.is_done())
        .count();
    let mut dest_probed = Vec::with_capacity(dest_count);
    for idx in 0..dest_count {
        if idx == 0 {
            dest_probed.push(probed.cloned());
        } else {
            dest_probed.push(None);
        }
    }
    reconcile_ingest_into_state_inner(state, actor_id, commit, &dest_probed, None, opts)
}

fn reconcile_ingest_into_state_inner(
    state: &mut CatalogState,
    actor_id: &ActorId,
    commit: &CommittedTransfer,
    dest_probed: &[Option<ProbedMediaFile>],
    floor_hlc: Option<&HlcTimestamp>,
    opts: &ReconcileIngestOptions,
) -> Result<(Vec<CatalogEvent>, ReconcileIngestReport)> {
    let mut working = state.clone();
    let (mut clock, now_ms) = next_clock_for_state_with_floor(&working, actor_id, floor_hlc);
    let mut events = Vec::new();
    let mut emit_op = |st: &mut CatalogState, op: CatalogOp| -> Result<()> {
        let ev = make_event(&mut clock, now_ms, op)?;
        st.apply_event(&ev)?;
        events.push(ev);
        Ok(())
    };

    let probed = dest_probed.iter().find_map(|o| o.as_ref());
    let resolved_exact = working.resolve_alias_id(commit.asset_id);
    let mut target_asset_id = resolved_exact;
    let mut pending_candidates = Vec::new();
    let action = if working.get_asset(resolved_exact).is_some() {
        IngestActionKind::AttachedExact
    } else if let Some(p) = probed {
        match match_fingerprint_against_state(
            &working,
            commit.asset_id,
            &p.fingerprint,
            opts.match_opts,
        ) {
            MatchOutcome::AutoMatch { candidate } if candidate.is_surrogate => {
                let target_id = working.resolve_alias_id(candidate.asset_id);
                emit_op(
                    &mut working,
                    CatalogOp::PromoteAsset {
                        from_id: target_id,
                        to_id: commit.asset_id,
                        reason: Some("io_ingest_surrogate_promotion".to_owned()),
                    },
                )?;
                emit_op(
                    &mut working,
                    CatalogOp::UpsertAsset {
                        asset_id: commit.asset_id,
                        byte_len: Some(commit.byte_len),
                        format: p.format.clone(),
                        pair_key: None,
                    },
                )?;
                emit_op(
                    &mut working,
                    CatalogOp::SetAssetSurrogate {
                        asset_id: commit.asset_id,
                        is_surrogate: false,
                    },
                )?;
                if !p.fingerprint.is_empty() {
                    emit_op(
                        &mut working,
                        CatalogOp::SetCaptureFingerprint {
                            asset_id: commit.asset_id,
                            fingerprint: p.fingerprint.clone(),
                        },
                    )?;
                }
                target_asset_id = commit.asset_id;
                IngestActionKind::PromotedSurrogate
            }
            MatchOutcome::AutoMatch { candidate } => {
                emit_op(
                    &mut working,
                    CatalogOp::UpsertAsset {
                        asset_id: commit.asset_id,
                        byte_len: Some(commit.byte_len),
                        format: p.format.clone(),
                        pair_key: None,
                    },
                )?;
                if !p.fingerprint.is_empty() {
                    emit_op(
                        &mut working,
                        CatalogOp::SetCaptureFingerprint {
                            asset_id: commit.asset_id,
                            fingerprint: p.fingerprint.clone(),
                        },
                    )?;
                }
                pending_candidates.push(candidate);
                IngestActionKind::SuggestedLink
            }
            MatchOutcome::Suggested { candidates } => {
                emit_op(
                    &mut working,
                    CatalogOp::UpsertAsset {
                        asset_id: commit.asset_id,
                        byte_len: Some(commit.byte_len),
                        format: p.format.clone(),
                        pair_key: None,
                    },
                )?;
                if !p.fingerprint.is_empty() {
                    emit_op(
                        &mut working,
                        CatalogOp::SetCaptureFingerprint {
                            asset_id: commit.asset_id,
                            fingerprint: p.fingerprint.clone(),
                        },
                    )?;
                }
                pending_candidates.extend(candidates);
                IngestActionKind::SuggestedLink
            }
            MatchOutcome::ExactBlake3 { .. } | MatchOutcome::NoMatch => {
                emit_op(
                    &mut working,
                    CatalogOp::UpsertAsset {
                        asset_id: commit.asset_id,
                        byte_len: Some(commit.byte_len),
                        format: p.format.clone(),
                        pair_key: None,
                    },
                )?;
                if !p.fingerprint.is_empty() {
                    emit_op(
                        &mut working,
                        CatalogOp::SetCaptureFingerprint {
                            asset_id: commit.asset_id,
                            fingerprint: p.fingerprint.clone(),
                        },
                    )?;
                }
                IngestActionKind::CreatedAsset
            }
        }
    } else {
        let ext = commit.source_key.stem_and_ext().1;
        let format = (!ext.is_empty()).then(|| ext.to_ascii_uppercase());
        emit_op(
            &mut working,
            CatalogOp::UpsertAsset {
                asset_id: commit.asset_id,
                byte_len: Some(commit.byte_len),
                format,
                pair_key: None,
            },
        )?;
        IngestActionKind::CreatedAsset
    };

    if let Some(ref cap) = commit.capture
        && (cap.capture_time.is_some() || cap.camera_make.is_some() || cap.camera_model.is_some())
        && working
            .get_asset(target_asset_id)
            .is_some_and(|a| a.metadata.capture_time.is_none() && a.metadata.camera_model.is_none())
    {
        emit_op(
            &mut working,
            CatalogOp::SetCaptureInfo {
                asset_id: target_asset_id,
                capture_time: cap.capture_time.clone(),
                camera_make: cap.camera_make.clone(),
                camera_model: cap.camera_model.clone(),
                lens: None,
                orientation: None,
                gps: None,
            },
        )?;
    }

    let mut locations_attached = 0usize;
    let mut primary_binding: Option<LocationBinding> = None;
    for (idx, dest) in commit
        .destinations
        .iter()
        .filter(|d| d.status.is_done())
        .enumerate()
    {
        let role = if idx == 0 {
            opts.primary_role
        } else {
            opts.backup_role
        };
        let probe_for_dest = dest_probed.get(idx).and_then(|o| o.as_ref());
        let binding = LocationBinding {
            endpoint_uri: dest.dest_uri.clone(),
            rel_path: dest.dest_key.clone(),
            role,
            present: true,
            byte_len: Some(commit.byte_len),
            mtime_ns: commit.mtime_ns,
            sidecar_path: probe_for_dest.and_then(|p| p.sidecar_rel_path.clone()),
            sidecar_blake3: probe_for_dest.and_then(|p| p.sidecar_blake3),
        };
        if primary_binding.is_none() {
            primary_binding = Some(binding.clone());
        }
        emit_op(
            &mut working,
            CatalogOp::UpsertLocation {
                asset_id: target_asset_id,
                binding,
            },
        )?;
        locations_attached += 1;
    }

    if !pending_candidates.is_empty()
        && let Some(incoming_loc) = primary_binding
        && let Some(p) = probed
    {
        for cand in pending_candidates {
            let action_kind = if cand.is_surrogate {
                LinkActionKind::PromoteSurrogate
            } else {
                LinkActionKind::AttachLocation
            };
            let sid = LinkSuggestion::deterministic_id(
                action_kind,
                cand.asset_id,
                commit.asset_id,
                &incoming_loc,
            );
            if working.get_link_suggestion(&sid).is_some() {
                continue;
            }
            let suggestion = LinkSuggestion {
                id: sid,
                action: action_kind,
                target_asset_id: cand.asset_id,
                incoming_asset_id: commit.asset_id,
                incoming_location: incoming_loc.clone(),
                incoming_fingerprint: p.fingerprint.clone(),
                confidence: cand.confidence,
                rationale: cand.reasons.join("; ").chars().take(1024).collect(),
                status: LinkSuggestionStatus::Pending,
            };
            emit_op(
                &mut working,
                CatalogOp::ProposeLinkSuggestion { suggestion },
            )?;
        }
    }

    let mut source_retired = false;
    let src_key = LocationKey {
        endpoint_uri: commit.source_uri.clone(),
        rel_path: commit.source_key.clone(),
    };
    if commit.mode == TransferMode::Move {
        // Safety invariant: ONLY retire source LocationBinding after all destinations commit.
        if commit.source_removed {
            let had_binding = working
                .get_asset(target_asset_id)
                .is_some_and(|a| a.locations.iter().any(|l| l.key() == src_key));
            if had_binding {
                emit_op(
                    &mut working,
                    CatalogOp::RemoveLocation {
                        asset_id: target_asset_id,
                        key: src_key,
                    },
                )?;
            }
            source_retired = true;
        }
    } else if opts.bind_source {
        let binding = LocationBinding {
            endpoint_uri: commit.source_uri.clone(),
            rel_path: commit.source_key.clone(),
            role: LocationRole::Original,
            present: true,
            byte_len: Some(commit.byte_len),
            mtime_ns: commit.mtime_ns,
            sidecar_path: None,
            sidecar_blake3: None,
        };
        emit_op(
            &mut working,
            CatalogOp::UpsertLocation {
                asset_id: target_asset_id,
                binding,
            },
        )?;
        locations_attached += 1;
    }

    let mut tags_stamped = 0usize;
    if opts.stamp_ingest_tags {
        let prov = TagProvenance::Human {
            actor_id: actor_id.clone(),
        };
        emit_op(
            &mut working,
            CatalogOp::SetTypedTag {
                asset_id: target_asset_id,
                key: TagKey::new("ingest", "batch")?,
                value: Some(TagValue::Keyword {
                    value: opts.batch_id.clone(),
                }),
                provenance: prov.clone(),
            },
        )?;
        emit_op(
            &mut working,
            CatalogOp::SetTypedTag {
                asset_id: target_asset_id,
                key: TagKey::new("ingest", "source")?,
                value: Some(TagValue::Keyword {
                    value: redact_uri_credentials(commit.source_uri.as_str()),
                }),
                provenance: prov.clone(),
            },
        )?;
        emit_op(
            &mut working,
            CatalogOp::SetTypedTag {
                asset_id: target_asset_id,
                key: TagKey::new("ingest", "at")?,
                value: Some(TagValue::Timestamp {
                    utc_ms: commit.committed_at_ms,
                    offset_minutes: Some(0),
                }),
                provenance: prov.clone(),
            },
        )?;
        tags_stamped += 3;
        if let Some(ref wid) = opts.watcher_id
            && !wid.trim().is_empty()
        {
            emit_op(
                &mut working,
                CatalogOp::SetTypedTag {
                    asset_id: target_asset_id,
                    key: TagKey::new("ingest", "watcher_id")?,
                    value: Some(TagValue::Keyword {
                        value: wid.trim().to_owned(),
                    }),
                    provenance: prov,
                },
            )?;
            tags_stamped += 1;
        }
    }

    *state = working;
    Ok((
        events,
        ReconcileIngestReport {
            target_asset_id,
            action,
            locations_attached,
            source_retired,
            tags_stamped,
        },
    ))
}

fn merge_collections_by_name_into(
    base: &mut CatalogState,
    other: &CatalogState,
    clock: &mut HlcClock,
    now_ms: i64,
) -> Result<Vec<CatalogEvent>> {
    let mut events = Vec::new();
    let base_cols = base.active_collections();
    for other_col in other.active_collections() {
        let Some(matching_base) = base_cols.iter().find(|bc| {
            bc.id != other_col.id
                && bc.parent_id == other_col.parent_id
                && bc.name.eq_ignore_ascii_case(&other_col.name)
                && bc.role == other_col.role
        }) else {
            continue;
        };
        if let CollectionKind::Static { items } = other_col.kind {
            for (idx, item) in items.into_iter().enumerate() {
                let ev = make_event(
                    clock,
                    now_ms,
                    CatalogOp::AddCollectionItem {
                        collection_id: matching_base.id.clone(),
                        item,
                        order_key: (idx + 1) as f64,
                    },
                )?;
                base.apply_event(&ev)?;
                events.push(ev);
            }
        }
    }
    Ok(events)
}

fn max_state_hlc(state: &CatalogState) -> Option<HlcTimestamp> {
    let mut best = state.actor_watermarks.values().cloned().max();
    let mut consider = |ts: Option<&HlcTimestamp>| {
        if let Some(t) = ts
            && best.as_ref().is_none_or(|b| t > b)
        {
            best = Some(t.clone());
        }
    };
    for ac in state.assets.values() {
        consider(ac.active.as_ref().map(|r| &r.ts));
        consider(ac.rating.as_ref().map(|r| &r.ts));
        consider(ac.flag.as_ref().map(|r| &r.ts));
        for vc in ac.variants.values() {
            if let Some(t) = vc.max_ts() {
                consider(Some(&t));
            }
        }
    }
    best
}

fn next_clock_for_state_with_floor(
    state: &CatalogState,
    actor_id: &ActorId,
    floor_hlc: Option<&HlcTimestamp>,
) -> (HlcClock, i64) {
    next_clock_for_watermarks_with_floor(&state.actor_watermarks, actor_id, floor_hlc)
}

fn next_clock_for_watermarks_with_floor(
    actor_watermarks: &BTreeMap<ActorId, HlcTimestamp>,
    actor_id: &ActorId,
    floor_hlc: Option<&HlcTimestamp>,
) -> (HlcClock, i64) {
    let now_ms = now_unix_ms();
    let max_wall = actor_watermarks
        .values()
        .map(|w| w.wall_ms)
        .max()
        .unwrap_or(now_ms)
        .max(now_ms)
        .max(floor_hlc.map_or(now_ms, |f| f.wall_ms));
    let mut clock = HlcClock::new(actor_id.clone(), max_wall);
    if let Some(floor_ts) = floor_hlc {
        clock.receive(max_wall, floor_ts);
    }
    if let Some(wm) = actor_watermarks.get(actor_id) {
        clock.receive(max_wall, wm);
    }
    (clock, max_wall)
}

fn bump_watermark(map: &mut BTreeMap<ActorId, HlcTimestamp>, ts: &HlcTimestamp) {
    match map.get_mut(&ts.actor_id) {
        Some(cur) if ts > cur => *cur = ts.clone(),
        Some(_) => {}
        None => {
            map.insert(ts.actor_id.clone(), ts.clone());
        }
    }
}

fn generate_fresh_slice_actor(parent_actor: &ActorId) -> ActorId {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let h = blake3::hash(format!("{}:{nanos}", parent_actor.as_str()).as_bytes());
    let candidate = format!("field-{}", &h.to_hex()[..10]);
    ActorId::parse(&candidate).expect("valid slice actor id")
}

fn join_rel_path(base: &Path, rel: &RelPath) -> PathBuf {
    let mut out = base.to_path_buf();
    for seg in rel.components() {
        out.push(seg);
    }
    out
}

fn rebind_uri_prefix(raw: &str, from: &str, to: &str) -> Option<String> {
    let from_norm = from.trim().trim_end_matches('/');
    let to_norm = to.trim().trim_end_matches('/');
    if from_norm.is_empty() {
        return None;
    }
    let raw_norm = raw.trim_end_matches('/');
    if raw_norm == from_norm {
        return Some(to_norm.to_owned());
    }
    let prefix_slash = format!("{from_norm}/");
    raw_norm
        .strip_prefix(&prefix_slash)
        .map(|tail| format!("{to_norm}/{tail}"))
}

fn rebind_endpoint_and_rel(
    ep: &EndpointUri,
    rel: &RelPath,
    from: &str,
    to: &str,
) -> Result<Option<(EndpointUri, RelPath)>> {
    if let Some(new_ep_str) = rebind_uri_prefix(ep.as_str(), from, to) {
        let new_ep = EndpointUri::parse(&new_ep_str)?;
        return Ok(Some((new_ep, rel.clone())));
    }
    let full = format!("{}/{}", ep.as_str().trim_end_matches('/'), rel.as_str());
    let from_norm = from.trim().trim_end_matches('/');
    let to_norm = to.trim().trim_end_matches('/');
    if full == from_norm || full.starts_with(&format!("{from_norm}/")) {
        let rest = full
            .strip_prefix(from_norm)
            .unwrap_or("")
            .trim_start_matches('/');
        let new_ep = EndpointUri::parse(to_norm)?;
        let new_rel = if rest.is_empty() {
            rel.clone()
        } else {
            RelPath::parse(rest)?
        };
        return Ok(Some((new_ep, new_rel)));
    }
    Ok(None)
}

fn infer_location_name(uri: &EndpointUri) -> String {
    match uri.scheme() {
        EndpointScheme::File => uri
            .file_path_str()
            .ok()
            .and_then(|p| {
                Path::new(&p)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .map(str::to_owned)
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Local Disk".to_owned()),
        _ => redact_uri_credentials(uri.as_str()),
    }
}

fn is_sqlite_library_file(path: &Path) -> Result<bool> {
    if !path.is_file() {
        return Ok(false);
    }
    if CatalogFormat::infer_from_path(path).is_ok() {
        return Ok(false);
    }
    use std::io::Read as _;
    let mut f = fs::File::open(path)?;
    let mut hdr = [0u8; 16];
    let n = f.read(&mut hdr)?;
    Ok(n >= 16 && &hdr == b"SQLite format 3\0")
}

fn decode_location_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Result<LocationRecord>> {
    let id_str: String = r.get(0)?;
    let name: String = r.get(1)?;
    let kind_str: String = r.get(2)?;
    let redacted_uri: String = r.get(3)?;
    let volume_identity: Option<String> = r.get(4)?;
    let role_str: String = r.get(5)?;
    let auth_binding: Option<String> = r.get(6)?;
    let reach_json: String = r.get(7)?;
    let last_online_ms: Option<i64> = r.get(8)?;
    let indexed_file_count: i64 = r.get(9)?;
    let indexed_total_bytes: i64 = r.get(10)?;

    Ok((|| {
        Ok(LocationRecord {
            id: LocationId::parse(&id_str)?,
            name,
            kind: kind_str.parse()?,
            redacted_uri,
            volume_identity,
            role: role_str.parse()?,
            auth_binding,
            reachability: serde_json::from_str(&reach_json)?,
            last_online_ms,
            indexed_file_count: u64::try_from(indexed_file_count).unwrap_or(0),
            indexed_total_bytes: u64::try_from(indexed_total_bytes).unwrap_or(0),
        })
    })())
}

fn decode_indexed_file_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Result<IndexedFileRecord>> {
    let loc_id_str: String = r.get(0)?;
    let rel_str: String = r.get(1)?;
    let byte_len: Option<i64> = r.get(2)?;
    let mtime_ns: Option<i64> = r.get(3)?;
    let etag: Option<String> = r.get(4)?;
    let asset_id_str: Option<String> = r.get(5)?;
    let sidecar_str: Option<String> = r.get(6)?;
    let sidecar_b3_str: Option<String> = r.get(7)?;
    let presence_str: String = r.get(8)?;
    let last_seen_ms: i64 = r.get(9)?;

    Ok((|| {
        Ok(IndexedFileRecord {
            location_id: LocationId::parse(&loc_id_str)?,
            rel_path: RelPath::parse(&rel_str)?,
            byte_len: byte_len.and_then(|v| u64::try_from(v).ok()),
            mtime_ns,
            etag,
            asset_id: asset_id_str.as_deref().map(AssetId::from_hex).transpose()?,
            sidecar_path: sidecar_str.as_deref().map(RelPath::parse).transpose()?,
            sidecar_blake3: sidecar_b3_str
                .as_deref()
                .map(AssetId::from_hex)
                .transpose()?,
            presence: presence_str.parse()?,
            last_seen_ms,
        })
    })())
}

fn decode_repo_remote_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Result<RepoRemoteRecord>> {
    let name: String = r.get(0)?;
    let catalog_id: String = r.get(1)?;
    let kind_str: String = r.get(2)?;
    let redacted_uri: String = r.get(3)?;
    let auth_env: Option<String> = r.get(4)?;
    let role_str: String = r.get(5)?;
    let auto_sync: i64 = r.get(6)?;
    let priority: i64 = r.get(7)?;
    let wm_json: String = r.get(8)?;
    let last_synced_ms: Option<i64> = r.get(9)?;

    Ok((|| {
        let mut remote = RepoRemote {
            name,
            catalog_id,
            kind: kind_str.parse()?,
            redacted_uri,
            auth_env,
            role: role_str.parse()?,
            auto_sync: auto_sync != 0,
            priority: u16::try_from(priority).unwrap_or(100),
        };
        remote.validate()?;
        let remote_watermarks: BTreeMap<ActorId, HlcTimestamp> = serde_json::from_str(&wm_json)?;
        Ok(RepoRemoteRecord {
            remote,
            remote_watermarks,
            last_synced_ms,
        })
    })())
}

fn find_batch_for_proposal(state: &CatalogState, id: &ProposalId) -> Option<BatchMeta> {
    state
        .batches
        .values()
        .map(|reg| &reg.value)
        .find(|meta| meta.proposal_id.as_ref() == Some(id))
        .cloned()
}

fn find_undo_batch_for(
    batches: &BTreeMap<BatchId, crate::crdt::LwwRegister<BatchMeta>>,
    batch_id: &BatchId,
) -> Option<BatchMeta> {
    batches
        .values()
        .map(|reg| &reg.value)
        .find(|meta| meta.reverted_batch_id.as_ref() == Some(batch_id))
        .cloned()
}

fn decode_staged_proposal_header(
    r: &rusqlite::Row<'_>,
) -> rusqlite::Result<Result<StagedProposal>> {
    let pid_str: String = r.get(0)?;
    let title: String = r.get(1)?;
    let actor_str: String = r.get(2)?;
    let created_wall_ms: i64 = r.get(3)?;
    let status_json: String = r.get(4)?;
    let source_json: String = r.get(5)?;
    let base_revs_json: String = r.get(6)?;
    let notes_json: String = r.get(7)?;

    Ok((|| {
        Ok(StagedProposal {
            proposal_id: ProposalId::parse(&pid_str)?,
            title,
            actor_id: ActorId::parse(&actor_str)?,
            created_wall_ms,
            status: serde_json::from_str(&status_json)?,
            source: serde_json::from_str(&source_json)?,
            base_revs: serde_json::from_str(&base_revs_json)?,
            ops: Vec::new(),
            notes: serde_json::from_str(&notes_json)?,
        })
    })())
}
