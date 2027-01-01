use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fs,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

pub use mudroom_core::redact_uri_credentials;
use mudroom_core::{AssetId, EndpointUri, LocationId, WorkspaceDocKey, parse_timestamp_utc_ms};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, TransactionBehavior, functions::FunctionFlags,
    params, types::Value,
};
use serde::{Deserialize, Serialize};

pub use crate::model::tokenize_search_text;
use crate::{
    crdt::{
        AssetCrdt, CatalogEvent, CatalogOp, CatalogState, CollectionCrdt, HlcTimestamp,
        LinkSuggestionCrdt, LocationDefCrdt, LwwRegister, PersonCrdt, PublishKey, WorkspaceDocCrdt,
    },
    error::{CatalogError, Result},
    model::{
        ActorId, Asset, AssetAlias, AssetFieldKind, AssetKey, BatchId, BatchMeta, ClusterId,
        CollectionId, CollectionKind, ColorLabel, Flag, KeywordMatchMode, LocationBinding,
        LocationDef, NumberOp, PersonId, ProvenanceKind, PublishRecord, Rating, SmartPredicate,
        TagPath, TagValue, build_asset_search_haystack, haversine_meters, project_asset_typed_tags,
    },
};

const STORE_SCHEMA_VERSION: &str = "6";
const DEFAULT_SEARCH_LIMIT: usize = 200;
const MAX_SEARCH_LIMIT: usize = 10_000;

const SQLITE_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS catalog_meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS catalog_events (
    actor_id TEXT NOT NULL,
    wall_ms INTEGER NOT NULL,
    logical INTEGER NOT NULL,
    op_kind TEXT NOT NULL,
    event_json TEXT NOT NULL,
    op_seq INTEGER,
    PRIMARY KEY (actor_id, wall_ms, logical)
);
CREATE INDEX IF NOT EXISTS idx_catalog_events_hlc
    ON catalog_events (wall_ms, logical, actor_id);
CREATE TABLE IF NOT EXISTS assets (
    asset_id TEXT PRIMARY KEY,
    active INTEGER NOT NULL,
    rating INTEGER NOT NULL,
    flag TEXT NOT NULL,
    color_label TEXT,
    title TEXT,
    description TEXT,
    camera_make TEXT,
    camera_model TEXT,
    lens TEXT,
    capture_time TEXT,
    filenames_json TEXT NOT NULL,
    tags_json TEXT NOT NULL,
    collections_json TEXT NOT NULL,
    locations_json TEXT NOT NULL,
    asset_crdt_json TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_assets_active_rating_flag
    ON assets (active, rating, flag);
CREATE TABLE IF NOT EXISTS locations (
    asset_id TEXT NOT NULL,
    endpoint_uri TEXT NOT NULL,
    rel_path TEXT NOT NULL,
    present INTEGER NOT NULL,
    byte_len INTEGER,
    mtime_ns INTEGER,
    sidecar_path TEXT,
    sidecar_blake3 TEXT,
    PRIMARY KEY (asset_id, endpoint_uri, rel_path)
);
CREATE TABLE IF NOT EXISTS location_defs (
    location_id TEXT PRIMARY KEY,
    active INTEGER NOT NULL,
    retired INTEGER NOT NULL DEFAULT 0,
    display_name TEXT,
    canonical_uri TEXT,
    trust TEXT NOT NULL,
    wanted TEXT NOT NULL,
    location_crdt_json TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS asset_replicas (
    asset_id TEXT NOT NULL,
    location_id TEXT NOT NULL,
    rel_path TEXT NOT NULL,
    role TEXT NOT NULL,
    presence TEXT NOT NULL,
    byte_len INTEGER,
    mtime_ns INTEGER,
    last_verified_ms INTEGER,
    sidecar_path TEXT,
    sidecar_blake3 TEXT,
    PRIMARY KEY (asset_id, location_id, rel_path)
);
CREATE INDEX IF NOT EXISTS idx_asset_replicas_loc_presence
    ON asset_replicas (location_id, presence);
CREATE TABLE IF NOT EXISTS tags (
    asset_id TEXT NOT NULL,
    tag_path TEXT NOT NULL,
    PRIMARY KEY (asset_id, tag_path)
);
CREATE INDEX IF NOT EXISTS idx_tags_tag_path ON tags (tag_path);
CREATE TABLE IF NOT EXISTS typed_tags (
    asset_id TEXT NOT NULL,
    key TEXT NOT NULL,
    namespace TEXT NOT NULL,
    kind TEXT NOT NULL,
    text_val TEXT,
    num_val REAL,
    ts_ms INTEGER,
    lat REAL,
    lon REAL,
    source TEXT NOT NULL,
    confidence REAL,
    PRIMARY KEY (asset_id, key)
);
CREATE INDEX IF NOT EXISTS idx_typed_tags_key_num ON typed_tags (key, num_val);
CREATE INDEX IF NOT EXISTS idx_typed_tags_key_ts ON typed_tags (key, ts_ms);
CREATE INDEX IF NOT EXISTS idx_typed_tags_key_text ON typed_tags (key, text_val);
CREATE INDEX IF NOT EXISTS idx_typed_tags_source_conf ON typed_tags (source, confidence);
CREATE TABLE IF NOT EXISTS variants (
    asset_id TEXT NOT NULL,
    variant_id TEXT NOT NULL,
    name TEXT,
    is_master INTEGER NOT NULL,
    look_profile_id TEXT,
    variant_json TEXT NOT NULL,
    PRIMARY KEY (asset_id, variant_id)
);
CREATE TABLE IF NOT EXISTS collections (
    collection_id TEXT PRIMARY KEY,
    active INTEGER NOT NULL,
    name TEXT NOT NULL,
    parent_id TEXT,
    role TEXT NOT NULL,
    sort_order INTEGER NOT NULL,
    kind_json TEXT NOT NULL,
    collection_crdt_json TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS collection_items (
    collection_id TEXT NOT NULL,
    asset_id TEXT NOT NULL,
    variant_id TEXT NOT NULL,
    position INTEGER NOT NULL,
    PRIMARY KEY (collection_id, asset_id, variant_id)
);
CREATE INDEX IF NOT EXISTS idx_collection_items_asset
    ON collection_items (asset_id);
CREATE TABLE IF NOT EXISTS actor_watermarks (
    actor_id TEXT PRIMARY KEY,
    wall_ms INTEGER NOT NULL,
    logical INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS asset_aliases (
    from_id TEXT PRIMARY KEY,
    to_id TEXT NOT NULL,
    reason TEXT,
    alias_crdt_json TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_asset_aliases_to_id ON asset_aliases (to_id);
CREATE TABLE IF NOT EXISTS link_suggestions (
    suggestion_id TEXT PRIMARY KEY,
    target_asset_id TEXT NOT NULL,
    incoming_asset_id TEXT NOT NULL,
    status TEXT NOT NULL,
    confidence REAL NOT NULL,
    suggestion_crdt_json TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_link_suggestions_status ON link_suggestions (status);
CREATE TABLE IF NOT EXISTS workspace_docs (
    namespace TEXT NOT NULL,
    doc_id TEXT NOT NULL,
    active INTEGER NOT NULL,
    schema_version INTEGER NOT NULL,
    payload_json TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    doc_crdt_json TEXT NOT NULL,
    PRIMARY KEY (namespace, doc_id)
);
CREATE INDEX IF NOT EXISTS idx_workspace_docs_ns ON workspace_docs (namespace, active);
CREATE VIRTUAL TABLE IF NOT EXISTS catalog_fts USING fts5(
    asset_id UNINDEXED,
    asset_hex,
    filenames,
    title,
    description,
    tags,
    collections,
    locations,
    camera_lens,
    tokenize='unicode61'
);";

/// Structured full-text and faceted search query against a [`CatalogStore`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogSearchQuery {
    /// Free-text search query (matches `asset_id`, filenames, title, caption, tags, collections, locations, and camera/lens).
    #[serde(default)]
    pub text: String,
    /// Minimum star rating filter (`-1..=5`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_rating: Option<i8>,
    /// Optional pick/reject flag filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flag: Option<Flag>,
    /// Optional case-insensitive color label filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color_label: Option<String>,
    /// Optional hierarchical tag prefix filter (e.g. `"Trip|Japan"` matches `"Trip|Japan|Kyoto"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    /// Optional collection name or ID filter.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collection: Option<String>,
    /// Maximum hits to return (`1..=10000`, default `200`).
    #[serde(default = "default_search_limit")]
    pub limit: usize,
}

const fn default_search_limit() -> usize {
    DEFAULT_SEARCH_LIMIT
}

impl Default for CatalogSearchQuery {
    fn default() -> Self {
        Self {
            text: String::new(),
            min_rating: None,
            flag: None,
            color_label: None,
            tag: None,
            collection: None,
            limit: DEFAULT_SEARCH_LIMIT,
        }
    }
}

impl CatalogSearchQuery {
    /// Creates a text query with default facets and `limit = 200`.
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            ..Self::default()
        }
    }

    /// Clamps `limit` to `1..=10000`.
    pub fn effective_limit(&self) -> usize {
        self.limit.clamp(1, MAX_SEARCH_LIMIT)
    }
}

/// Single asset match returned by [`CatalogStore::search`] / [`CatalogStore::search_with_query`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CatalogSearchHit {
    /// Content-addressed `blake3` asset digest.
    pub asset_id: AssetId,
    /// Filenames/relative paths across bound locations.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filenames: Vec<String>,
    /// Asset title (`dc:title`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Asset description/caption (`dc:description`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Star rating (`-1..=5`).
    pub rating: Rating,
    /// Pick/reject flag.
    pub flag: Flag,
    /// Color label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color_label: Option<ColorLabel>,
    /// Active hierarchical tags (`A|B|C`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<TagPath>,
    /// Active collection names containing this asset.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub collections: Vec<String>,
    /// Bound replica location strings (`endpoint/rel_path`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub locations: Vec<String>,
    /// Camera manufacturer (`tiff:Make`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera_make: Option<String>,
    /// Camera model (`tiff:Model`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera_model: Option<String>,
    /// Lens model (`aux:Lens`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lens: Option<String>,
    /// Capture timestamp (`exif:DateTimeOriginal` / ISO-8601) when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_time: Option<String>,
    /// Present physical replica location strings (`endpoint/rel_path` where `present == true`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub present_locations: Vec<String>,
    /// Relevance score (lower `bm25` or normalized rank; deterministic tie-break on `asset_id`).
    pub score: f64,
}

/// Sort order for [`CatalogPredicateQuery`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SearchSort {
    /// Relevance rank (`FTS5 bm25` when text query is present, else `asset_id`).
    #[default]
    Relevance,
    /// Star rating (`-1..=5`).
    Rating,
    /// Capture timestamp (`NULLS LAST`).
    Captured,
    /// Content-addressed `blake3` asset ID hex.
    Id,
}

impl SearchSort {
    /// Canonical lowercase label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Relevance => "relevance",
            Self::Rating => "rating",
            Self::Captured => "captured",
            Self::Id => "id",
        }
    }
}

/// Composable typed-tag / Query DSL search specification with sorting and pagination.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CatalogPredicateQuery {
    /// Optional compiled [`SmartPredicate`] (`None` matches all active assets).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub predicate: Option<SmartPredicate>,
    /// Sort key.
    #[serde(default)]
    pub sort: SearchSort,
    /// Sort descending when `true` (keeping `NULL` capture timestamps last).
    #[serde(default)]
    pub desc: bool,
    /// Zero-based pagination offset.
    #[serde(default)]
    pub offset: usize,
    /// Maximum hits to return (`1..=10000`, default `200`).
    #[serde(default = "default_search_limit")]
    pub limit: usize,
}

impl Default for CatalogPredicateQuery {
    fn default() -> Self {
        Self {
            predicate: None,
            sort: SearchSort::Relevance,
            desc: false,
            offset: 0,
            limit: DEFAULT_SEARCH_LIMIT,
        }
    }
}

impl CatalogPredicateQuery {
    /// Clamps `limit` to `1..=10000`.
    pub fn effective_limit(&self) -> usize {
        self.limit.clamp(1, MAX_SEARCH_LIMIT)
    }
}

/// Abstract canonical CRDT catalog store & query engine (SQLite store/cache or Transport hub).
pub trait CatalogStore: Send + Sync {
    /// Returns the logical catalog ID stored in this backend.
    fn catalog_id(&self) -> Result<String>;

    /// Appends validated HLC events idempotently and updates materialized projections.
    ///
    /// Returns the number of newly recorded events (duplicates are ignored idempotently).
    fn append_events(&self, events: &[CatalogEvent]) -> Result<usize>;

    /// Pulls all stored events strictly newer than `since_by_actor` in HLC order.
    fn pull_events_since(
        &self,
        since_by_actor: &BTreeMap<ActorId, HlcTimestamp>,
    ) -> Result<Vec<CatalogEvent>>;

    /// Loads the full materialized CRDT [`CatalogState`].
    fn load_state(&self) -> Result<CatalogState>;

    /// Searches indexed catalog metadata using a text query string.
    fn search(&self, query: &str) -> Result<Vec<CatalogSearchHit>> {
        self.search_with_query(&CatalogSearchQuery::new(query))
    }

    /// Searches indexed catalog metadata using full [`CatalogSearchQuery`] facets.
    fn search_with_query(&self, query: &CatalogSearchQuery) -> Result<Vec<CatalogSearchHit>>;

    /// Searches indexed catalog metadata using a compiled [`CatalogPredicateQuery`].
    fn search_with_predicate(
        &self,
        query: &CatalogPredicateQuery,
    ) -> Result<Vec<CatalogSearchHit>> {
        let state = self.load_state()?;
        search_catalog_state_with_predicate(&state, query)
    }
}

/// Disposable local SQLite (`WAL + FTS5`) query cache and materialized catalog store.
#[derive(Clone)]
pub struct SqliteCatalogStore {
    conn: Arc<Mutex<Connection>>,
}

impl SqliteCatalogStore {
    /// Opens or creates a WAL-mode SQLite `FTS5` cache at `path`.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let p = path.as_ref();
        if let Some(parent) = p.parent().filter(|d| !d.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        Self::init(Connection::open(p)?, true)
    }

    /// Opens an existing SQLite `FTS5` store strictly read-only without creating or writing.
    pub fn open_readonly(path: impl AsRef<Path>) -> Result<Self> {
        let p = path.as_ref();
        if !p.is_file() {
            return Err(CatalogError::NotFound(format!(
                "SQLite store does not exist at '{}'",
                p.display()
            )));
        }
        let conn = Connection::open_with_flags(
            p,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.execute_batch("PRAGMA query_only = ON;")?;
        conn.create_scalar_function(
            "mudroom_haversine_m",
            4,
            FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
            |ctx| {
                let lat1: f64 = ctx.get(0)?;
                let lon1: f64 = ctx.get(1)?;
                let lat2: f64 = ctx.get(2)?;
                let lon2: f64 = ctx.get(3)?;
                Ok(haversine_meters(lat1, lon1, lat2, lon2))
            },
        )?;
        let cur: Option<String> = conn
            .query_row(
                "SELECT value FROM catalog_meta WHERE key = 'schema_version'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        match cur.as_deref() {
            Some(STORE_SCHEMA_VERSION)
            | Some("1")
            | Some("2")
            | Some("3")
            | Some("4")
            | Some("5") => {}
            Some(other) => {
                return Err(CatalogError::Storage(format!(
                    "unsupported catalog cache schema_version '{other}' (expected {STORE_SCHEMA_VERSION})"
                )));
            }
            None => {
                return Err(CatalogError::Storage(format!(
                    "missing catalog_meta schema_version in read-only SQLite store '{}'",
                    p.display()
                )));
            }
        }
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// Opens an isolated in-memory SQLite `FTS5` store (useful for tests and ephemeral dry-runs).
    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?, false)
    }

    fn init(mut conn: Connection, wal: bool) -> Result<Self> {
        conn.busy_timeout(Duration::from_secs(5))?;
        if wal {
            let mode: String = conn.query_row("PRAGMA journal_mode = WAL;", [], |r| r.get(0))?;
            if !mode.eq_ignore_ascii_case("wal") {
                return Err(CatalogError::Storage(format!(
                    "expected SQLite WAL mode, got '{mode}'"
                )));
            }
        }
        conn.execute_batch("PRAGMA synchronous = NORMAL; PRAGMA foreign_keys = ON;")?;
        conn.create_scalar_function(
            "mudroom_haversine_m",
            4,
            FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
            |ctx| {
                let lat1: f64 = ctx.get(0)?;
                let lon1: f64 = ctx.get(1)?;
                let lat2: f64 = ctx.get(2)?;
                let lon2: f64 = ctx.get(3)?;
                Ok(haversine_meters(lat1, lon1, lat2, lon2))
            },
        )?;
        conn.execute_batch(SQLITE_SCHEMA)?;
        ensure_op_seq_column(&conn)?;
        let cur: Option<String> = conn
            .query_row(
                "SELECT value FROM catalog_meta WHERE key = 'schema_version'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        match cur.as_deref() {
            None => {
                conn.execute(
                    "INSERT INTO catalog_meta (key, value) VALUES ('schema_version', ?1)",
                    [STORE_SCHEMA_VERSION],
                )?;
            }
            Some("1") | Some("2") | Some("3") | Some("4") => {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let has_cat_id: Option<String> = tx
                    .query_row(
                        "SELECT value FROM catalog_meta WHERE key = 'catalog_id'",
                        [],
                        |r| r.get(0),
                    )
                    .optional()?;
                let has_assets: bool = tx
                    .query_row("SELECT 1 FROM assets LIMIT 1", [], |_| Ok(true))
                    .optional()?
                    .unwrap_or(false);
                if has_cat_id.is_some() || has_assets {
                    let state = load_state_tx(&tx)?;
                    write_state_to_tx(&tx, &state)?;
                }
                tx.execute(
                    "INSERT OR REPLACE INTO catalog_meta (key, value) VALUES ('schema_version', ?1)",
                    [STORE_SCHEMA_VERSION],
                )?;
                tx.commit()?;
            }
            Some("5") => {
                conn.execute(
                    "INSERT OR REPLACE INTO catalog_meta (key, value) VALUES ('schema_version', ?1)",
                    [STORE_SCHEMA_VERSION],
                )?;
            }
            Some(STORE_SCHEMA_VERSION) => {}
            Some(other) => {
                return Err(CatalogError::Storage(format!(
                    "unsupported catalog cache schema_version '{other}' (expected {STORE_SCHEMA_VERSION})"
                )));
            }
        }
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    /// Returns the active SQLite journal mode (e.g. `"wal"`).
    pub fn journal_mode(&self) -> Result<String> {
        let guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(guard.query_row("PRAGMA journal_mode;", [], |r| r.get(0))?)
    }

    /// Rebuilds all materialized SQL tables and the `FTS5` virtual table from `state`.
    pub fn rebuild_from_state(&self, state: &CatalogState) -> Result<()> {
        state.validate()?;
        let mut guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        write_state_to_tx(&tx, state)?;
        tx.commit()?;
        Ok(())
    }

    /// Rebuilds materialized SQL/`FTS5` tables from `state` and seeds `catalog_events` with `events`.
    pub fn rebuild_from_state_and_events(
        &self,
        state: &CatalogState,
        events: &[CatalogEvent],
    ) -> Result<()> {
        state.validate()?;
        for ev in events {
            ev.validate()?;
        }
        let mut guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("DELETE FROM catalog_events", [])?;
        insert_events_tx(&tx, events, None)?;
        write_state_to_tx(&tx, state)?;
        tx.commit()?;
        Ok(())
    }

    /// Rebuilds materialized tables from `state` and `events`, preserving any existing `op_seq`
    /// stamps on events already present in `catalog_events`.
    pub(crate) fn rebuild_preserving_flushed_events(
        &self,
        state: &CatalogState,
        events: &[CatalogEvent],
    ) -> Result<()> {
        state.validate()?;
        for ev in events {
            ev.validate()?;
        }
        let mut guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut existing_seqs: BTreeMap<(String, i64, u32), i64> = BTreeMap::new();
        {
            let mut stmt = tx.prepare(
                "SELECT actor_id, wall_ms, logical, op_seq FROM catalog_events WHERE op_seq IS NOT NULL",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                ))
            })?;
            for row in rows {
                let (actor, wall_ms, logical, seq) = row?;
                existing_seqs.insert((actor, wall_ms, u32::try_from(logical).unwrap_or(0)), seq);
            }
        }
        tx.execute("DELETE FROM catalog_events", [])?;
        let mut flushed = Vec::new();
        let mut unflushed = Vec::new();
        for ev in events {
            let key = (
                ev.ts.actor_id.as_str().to_owned(),
                ev.ts.wall_ms,
                ev.ts.logical,
            );
            if let Some(&seq) = existing_seqs.get(&key) {
                flushed.push((ev.clone(), seq));
            } else {
                unflushed.push(ev.clone());
            }
        }
        for (ev, seq) in flushed {
            insert_events_tx(&tx, &[ev], Some(seq))?;
        }
        if !unflushed.is_empty() {
            insert_events_tx(&tx, &unflushed, None)?;
        }
        write_state_to_tx(&tx, state)?;
        tx.commit()?;
        Ok(())
    }

    /// Resets materialized tables to `state`, clears all flushed (`op_seq IS NOT NULL`) events,
    /// and preserves/re-applies any local unflushed (`op_seq IS NULL`) events.
    pub(crate) fn reset_for_rebuild_preserving_unflushed(
        &self,
        base_state: &CatalogState,
    ) -> Result<Vec<CatalogEvent>> {
        base_state.validate()?;
        let mut guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut unflushed = Vec::new();
        {
            let mut stmt = tx.prepare(
                "SELECT event_json FROM catalog_events WHERE op_seq IS NULL \
                 ORDER BY wall_ms ASC, logical ASC, actor_id ASC",
            )?;
            for row in stmt.query_map([], |r| r.get::<_, String>(0))? {
                let ev: CatalogEvent = serde_json::from_str(&row?)?;
                ev.validate()?;
                unflushed.push(ev);
            }
        }
        tx.execute("DELETE FROM catalog_events WHERE op_seq IS NOT NULL", [])?;
        write_state_to_tx(&tx, base_state)?;
        tx.commit()?;
        Ok(unflushed)
    }

    /// Re-applies local unflushed events (already in `catalog_events` with `op_seq IS NULL`)
    /// onto materialized tables after a rebuild.
    pub(crate) fn apply_unflushed_materialized(&self, events: &[CatalogEvent]) -> Result<()> {
        if events.is_empty() {
            return Ok(());
        }
        let mut guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        apply_events_incremental_tx(&tx, events)?;
        tx.commit()?;
        Ok(())
    }

    /// Returns the compiled SQLite query plan string for [`CatalogPredicateQuery`] (`--explain`).
    pub fn explain_predicate_sql(&self, query: &CatalogPredicateQuery) -> Result<String> {
        let (sql, _) = build_sqlite_predicate_sql(query)?;
        Ok(sql)
    }

    pub(crate) fn shared_conn(&self) -> Arc<Mutex<Connection>> {
        Arc::clone(&self.conn)
    }

    /// Returns `O(1)` count of active assets in SQLite (`WHERE active = 1`).
    pub fn active_asset_count(&self) -> Result<usize> {
        let guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let n: i64 = guard.query_row("SELECT COUNT(*) FROM assets WHERE active = 1", [], |r| {
            r.get(0)
        })?;
        Ok(usize::try_from(n).unwrap_or(0))
    }

    /// Returns all unflushed (`op_seq IS NULL`) events across all actors in HLC order.
    pub(crate) fn unflushed_events(&self) -> Result<Vec<CatalogEvent>> {
        let guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stmt = guard.prepare(
            "SELECT event_json FROM catalog_events \
             WHERE op_seq IS NULL \
             ORDER BY wall_ms ASC, logical ASC, actor_id ASC",
        )?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            let ev: CatalogEvent = serde_json::from_str(&row?)?;
            ev.validate()?;
            out.push(ev);
        }
        Ok(out)
    }

    /// Returns unflushed (`op_seq IS NULL`) events emitted by `actor_id` in HLC order.
    pub(crate) fn unflushed_events_for_actor(
        &self,
        actor_id: &ActorId,
    ) -> Result<Vec<CatalogEvent>> {
        let guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stmt = guard.prepare(
            "SELECT event_json FROM catalog_events \
             WHERE actor_id = ?1 AND op_seq IS NULL \
             ORDER BY wall_ms ASC, logical ASC",
        )?;
        let rows = stmt.query_map([actor_id.as_str()], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            let ev: CatalogEvent = serde_json::from_str(&row?)?;
            ev.validate()?;
            out.push(ev);
        }
        Ok(out)
    }

    /// Marks the given `(actor_id, wall_ms, logical)` events as flushed under `op_seq`.
    pub(crate) fn mark_events_flushed(&self, events: &[CatalogEvent], seq: u64) -> Result<()> {
        if events.is_empty() {
            return Ok(());
        }
        let seq_i64 = i64::try_from(seq)
            .map_err(|_| CatalogError::Storage(format!("op_seq overflow: {seq}")))?;
        let mut guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut stmt = tx.prepare(
            "UPDATE catalog_events SET op_seq = ?1 \
             WHERE actor_id = ?2 AND wall_ms = ?3 AND logical = ?4",
        )?;
        for ev in events {
            stmt.execute(params![
                seq_i64,
                ev.ts.actor_id.as_str(),
                ev.ts.wall_ms,
                i64::from(ev.ts.logical),
            ])?;
        }
        drop(stmt);
        tx.commit()?;
        Ok(())
    }

    /// Applies pulled remote op-file events incrementally (`O(Δ)`) and stamps them with `op_seq`.
    pub(crate) fn apply_pulled_events_with_seq(
        &self,
        events: &[CatalogEvent],
        seq: u64,
    ) -> Result<usize> {
        for ev in events {
            ev.validate()?;
        }
        if events.is_empty() {
            return Ok(0);
        }
        let seq_i64 = i64::try_from(seq)
            .map_err(|_| CatalogError::Storage(format!("op_seq overflow: {seq}")))?;
        let mut guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let newly_inserted = insert_events_tx(&tx, events, Some(seq_i64))?;
        if newly_inserted.is_empty() {
            tx.commit()?;
            return Ok(0);
        }
        apply_events_incremental_tx(&tx, &newly_inserted)?;
        tx.commit()?;
        Ok(newly_inserted.len())
    }

    /// Appends `events` incrementally and returns `(inserted_events, sqlite_total_row_changes)`
    /// for `O(Δ)` complexity verification.
    pub fn append_events_with_change_count(&self, events: &[CatalogEvent]) -> Result<(usize, u64)> {
        for ev in events {
            ev.validate()?;
        }
        if events.is_empty() {
            return Ok((0, 0));
        }
        let mut guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let before = guard.total_changes();
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let newly_inserted = insert_events_tx(&tx, events, None)?;
        if !newly_inserted.is_empty() {
            apply_events_incremental_tx(&tx, &newly_inserted)?;
        }
        tx.commit()?;
        let after = guard.total_changes();
        Ok((newly_inserted.len(), after.saturating_sub(before)))
    }

    /// Incrementally merges a checkpoint [`CatalogState`] into this SQLite store (`O(|incoming|)`).
    pub(crate) fn merge_checkpoint_state(&self, incoming: &CatalogState) -> Result<()> {
        incoming.validate()?;
        let mut guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        merge_state_incremental_tx(&tx, incoming)?;
        tx.commit()?;
        Ok(())
    }

    /// Prunes local `catalog_events` rows that have already been flushed/checkpointed (`op_seq IS NOT NULL`).
    pub(crate) fn prune_flushed_events(&self) -> Result<usize> {
        let guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let removed = guard.execute("DELETE FROM catalog_events WHERE op_seq IS NOT NULL", [])?;
        Ok(removed)
    }

    /// Executes `f(&mut CatalogState)` inside a `library.sqlite` `BEGIN IMMEDIATE` transaction,
    /// atomically persisting and materializing any returned [`CatalogEvent`]s.
    pub(crate) fn run_immediate_with_state<F, R>(&self, f: F) -> Result<(R, Vec<CatalogEvent>)>
    where
        F: FnOnce(&mut CatalogState) -> Result<(R, Vec<CatalogEvent>)>,
    {
        let mut guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut state = load_state_tx(&tx)?;
        let (res, events) = f(&mut state)?;
        if !events.is_empty() {
            for ev in &events {
                ev.validate()?;
            }
            let newly_inserted = insert_events_tx(&tx, &events, None)?;
            if !newly_inserted.is_empty() {
                apply_events_incremental_tx(&tx, &newly_inserted)?;
            }
        }
        tx.commit()?;
        Ok((res, events))
    }

    /// Loads recorded [`BatchMeta`] entries from `state_ext_v1` in `library.sqlite`.
    pub(crate) fn load_batches_ext(&self) -> Result<BTreeMap<BatchId, LwwRegister<BatchMeta>>> {
        let guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let raw: Option<String> = guard
            .query_row(
                "SELECT value FROM catalog_meta WHERE key = 'state_ext_v1'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(json) = raw {
            let ext: CatalogStateExt = serde_json::from_str(&json)?;
            Ok(ext.batches)
        } else {
            Ok(BTreeMap::new())
        }
    }

    /// Returns counts of `(total_events, unflushed_events)` in `catalog_events`.
    pub fn event_counts(&self) -> Result<(usize, usize)> {
        let guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let total: i64 =
            guard.query_row("SELECT COUNT(*) FROM catalog_events", [], |r| r.get(0))?;
        let unflushed: i64 = guard.query_row(
            "SELECT COUNT(*) FROM catalog_events WHERE op_seq IS NULL",
            [],
            |r| r.get(0),
        )?;
        Ok((
            usize::try_from(total).unwrap_or(0),
            usize::try_from(unflushed).unwrap_or(0),
        ))
    }
}

impl CatalogStore for SqliteCatalogStore {
    fn catalog_id(&self) -> Result<String> {
        let guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let id: Option<String> = guard
            .query_row(
                "SELECT value FROM catalog_meta WHERE key = 'catalog_id'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        Ok(id.unwrap_or_else(|| "mudroom".to_owned()))
    }

    fn append_events(&self, events: &[CatalogEvent]) -> Result<usize> {
        for ev in events {
            ev.validate()?;
        }
        if events.is_empty() {
            return Ok(0);
        }
        let mut guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let newly_inserted = insert_events_tx(&tx, events, None)?;
        if newly_inserted.is_empty() {
            tx.commit()?;
            return Ok(0);
        }
        apply_events_incremental_tx(&tx, &newly_inserted)?;
        tx.commit()?;
        Ok(newly_inserted.len())
    }

    fn pull_events_since(
        &self,
        since_by_actor: &BTreeMap<ActorId, HlcTimestamp>,
    ) -> Result<Vec<CatalogEvent>> {
        let mut guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tx = guard.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let mut stmt = tx.prepare(
            "SELECT event_json FROM catalog_events ORDER BY wall_ms ASC, logical ASC, actor_id ASC",
        )?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for row in rows {
            let json = row?;
            let ev: CatalogEvent = serde_json::from_str(&json)?;
            ev.validate()?;
            if is_event_newer_than(&ev.ts, since_by_actor) {
                out.push(ev);
            }
        }
        Ok(out)
    }

    fn load_state(&self) -> Result<CatalogState> {
        let mut guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tx = guard.transaction_with_behavior(TransactionBehavior::Deferred)?;
        let state = load_state_tx(&tx)?;
        state.validate()?;
        Ok(state)
    }

    fn search_with_query(&self, query: &CatalogSearchQuery) -> Result<Vec<CatalogSearchHit>> {
        let guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        search_sqlite(&guard, query)
    }

    fn search_with_predicate(
        &self,
        query: &CatalogPredicateQuery,
    ) -> Result<Vec<CatalogSearchHit>> {
        let guard = self
            .conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        search_sqlite_predicate(&guard, query)
    }
}

pub(crate) fn is_event_newer_than(
    ts: &HlcTimestamp,
    since_by_actor: &BTreeMap<ActorId, HlcTimestamp>,
) -> bool {
    match since_by_actor.get(&ts.actor_id) {
        Some(wm) => ts > wm,
        None => true,
    }
}

pub(crate) fn op_kind_name(op: &CatalogOp) -> &'static str {
    match op {
        CatalogOp::UpsertAsset { .. } => "upsert_asset",
        CatalogOp::DeleteAsset { .. } => "delete_asset",
        CatalogOp::SetRating { .. } => "set_rating",
        CatalogOp::SetFlag { .. } => "set_flag",
        CatalogOp::SetColorLabel { .. } => "set_color_label",
        CatalogOp::SetTitle { .. } => "set_title",
        CatalogOp::SetDescription { .. } => "set_description",
        CatalogOp::SetCreator { .. } => "set_creator",
        CatalogOp::SetRights { .. } => "set_rights",
        CatalogOp::SetCaptureInfo { .. } => "set_capture_info",
        CatalogOp::SetIptc { .. } => "set_iptc",
        CatalogOp::AddTag { .. } => "add_tag",
        CatalogOp::RemoveTag { .. } => "remove_tag",
        CatalogOp::UpsertLocation { .. } => "upsert_location",
        CatalogOp::RemoveLocation { .. } => "remove_location",
        CatalogOp::UpsertLocationDef { .. } => "upsert_location_def",
        CatalogOp::RemoveLocationDef { .. } => "remove_location_def",
        CatalogOp::UpsertReplica { .. } => "upsert_replica",
        CatalogOp::RemoveReplica { .. } => "remove_replica",
        CatalogOp::UpsertVariant { .. } => "upsert_variant",
        CatalogOp::RemoveVariant { .. } => "remove_variant",
        CatalogOp::SetVariantForeignPassthrough { .. } => "set_variant_foreign_passthrough",
        CatalogOp::UpsertCollection { .. } => "upsert_collection",
        CatalogOp::RemoveCollection { .. } => "remove_collection",
        CatalogOp::AddCollectionItem { .. } => "add_collection_item",
        CatalogOp::RemoveCollectionItem { .. } => "remove_collection_item",
        CatalogOp::SetTypedTag { .. } => "set_typed_tag",
        CatalogOp::EditTypedTagProvenance { .. } => "edit_typed_tag_provenance",
        CatalogOp::SetAssetSurrogate { .. } => "set_asset_surrogate",
        CatalogOp::SetCaptureFingerprint { .. } => "set_capture_fingerprint",
        CatalogOp::PromoteAsset { .. } => "promote_asset",
        CatalogOp::ProposeLinkSuggestion { .. } => "propose_link_suggestion",
        CatalogOp::ResolveLinkSuggestion { .. } => "resolve_link_suggestion",
        CatalogOp::RecordBatchMeta { .. } => "record_batch_meta",
        CatalogOp::UpsertFaceRegion { .. } => "upsert_face_region",
        CatalogOp::AssignRegionPerson { .. } => "assign_region_person",
        CatalogOp::RejectRegion { .. } => "reject_region",
        CatalogOp::UpsertPerson { .. } => "upsert_person",
        CatalogOp::NameCluster { .. } => "name_cluster",
        CatalogOp::MergePersons { .. } => "merge_persons",
        CatalogOp::SplitFacesToPerson { .. } => "split_faces_to_person",
        CatalogOp::DismissCluster { .. } => "dismiss_cluster",
        CatalogOp::RecordPublish { .. } => "record_publish",
        CatalogOp::RetractPublish { .. } => "retract_publish",
        CatalogOp::UpsertWorkspaceDoc { .. } => "upsert_workspace_doc",
        CatalogOp::RemoveWorkspaceDoc { .. } => "remove_workspace_doc",
    }
}

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct CatalogStateExt {
    #[serde(default)]
    pub people: BTreeMap<PersonId, PersonCrdt>,
    #[serde(default)]
    pub cluster_bindings: BTreeMap<ClusterId, LwwRegister<Option<PersonId>>>,
    #[serde(default)]
    pub cluster_hidden: BTreeMap<ClusterId, LwwRegister<bool>>,
    #[serde(default)]
    pub batches: BTreeMap<BatchId, LwwRegister<BatchMeta>>,
    #[serde(default)]
    pub publish_records: Vec<(PublishKey, LwwRegister<PublishRecord>)>,
    #[serde(default)]
    pub publish_retracts: Vec<(PublishKey, LwwRegister<i64>)>,
    #[serde(default)]
    pub batch_max_ts: BTreeMap<BatchId, HlcTimestamp>,
    #[serde(default)]
    pub covered_watermarks: BTreeMap<ActorId, HlcTimestamp>,
}

impl CatalogStateExt {
    pub(crate) fn from_state(state: &CatalogState) -> Self {
        Self {
            people: state.people.clone(),
            cluster_bindings: state.cluster_bindings.clone(),
            cluster_hidden: state.cluster_hidden.clone(),
            batches: state.batches.clone(),
            publish_records: state
                .publish_records
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            publish_retracts: state
                .publish_retracts
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            batch_max_ts: state.batch_max_ts.clone(),
            covered_watermarks: state.covered_watermarks.clone(),
        }
    }

    pub(crate) fn apply_to(self, state: &mut CatalogState) {
        state.people = self.people;
        state.cluster_bindings = self.cluster_bindings;
        state.cluster_hidden = self.cluster_hidden;
        state.batches = self.batches;
        state.publish_records = self.publish_records.into_iter().collect();
        state.publish_retracts = self.publish_retracts.into_iter().collect();
        state.batch_max_ts = self.batch_max_ts;
        state.covered_watermarks = self.covered_watermarks;
    }
}

fn ensure_op_seq_column(conn: &Connection) -> Result<()> {
    let mut stmt = conn.prepare("PRAGMA table_info(catalog_events)")?;
    let cols = stmt.query_map([], |r| r.get::<_, String>(1))?;
    let mut has_op_seq = false;
    for col in cols {
        if col? == "op_seq" {
            has_op_seq = true;
            break;
        }
    }
    drop(stmt);
    if !has_op_seq {
        conn.execute("ALTER TABLE catalog_events ADD COLUMN op_seq INTEGER", [])?;
    }
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_catalog_events_unflushed \
         ON catalog_events (actor_id, wall_ms, logical) WHERE op_seq IS NULL;",
    )?;
    Ok(())
}

fn insert_events_tx(
    conn: &Connection,
    events: &[CatalogEvent],
    op_seq: Option<i64>,
) -> Result<Vec<CatalogEvent>> {
    let mut check_stmt = conn.prepare_cached(
        "SELECT event_json FROM catalog_events WHERE actor_id = ?1 AND wall_ms = ?2 AND logical = ?3",
    )?;
    let mut stmt = conn.prepare_cached(
        "INSERT INTO catalog_events (actor_id, wall_ms, logical, op_kind, event_json, op_seq) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?;
    let mut inserted = Vec::new();
    for ev in events {
        let json = serde_json::to_string(ev)?;
        let existing: Option<String> = check_stmt
            .query_row(
                params![
                    ev.ts.actor_id.as_str(),
                    ev.ts.wall_ms,
                    i64::from(ev.ts.logical)
                ],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(prev_json) = existing {
            let prev: CatalogEvent = serde_json::from_str(&prev_json)?;
            if prev != *ev {
                return Err(CatalogError::Conflict(format!(
                    "conflicting catalog event for HLC ({}, {}, {})",
                    ev.ts.wall_ms, ev.ts.logical, ev.ts.actor_id
                )));
            }
            continue;
        }
        stmt.execute(params![
            ev.ts.actor_id.as_str(),
            ev.ts.wall_ms,
            i64::from(ev.ts.logical),
            op_kind_name(&ev.op),
            json,
            op_seq,
        ])?;
        inserted.push(ev.clone());
    }
    Ok(inserted)
}

fn load_state_tx(conn: &Connection) -> Result<CatalogState> {
    let catalog_id: String = conn
        .query_row(
            "SELECT value FROM catalog_meta WHERE key = 'catalog_id'",
            [],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or_else(|| "mudroom".to_owned());

    let mut state = CatalogState::new(catalog_id)?;

    {
        let mut stmt = conn.prepare("SELECT asset_id, asset_crdt_json FROM assets")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (aid_str, json) = row?;
            let key = AssetKey::from_hex(&aid_str)?;
            let ac: AssetCrdt = serde_json::from_str(&json)?;
            state.assets.insert(key, ac);
        }
    }

    {
        let mut stmt =
            conn.prepare("SELECT collection_id, collection_crdt_json FROM collections")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (cid_str, json) = row?;
            let cid = CollectionId::parse(&cid_str)?;
            let cc: CollectionCrdt = serde_json::from_str(&json)?;
            state.collections.insert(cid, cc);
        }
    }

    {
        let mut stmt = conn.prepare("SELECT actor_id, wall_ms, logical FROM actor_watermarks")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?;
        for row in rows {
            let (actor_str, wall_ms, logical_i64) = row?;
            let actor_id = ActorId::parse(&actor_str)?;
            let logical = u32::try_from(logical_i64).map_err(|_| {
                CatalogError::Storage(format!("invalid HLC logical value {logical_i64}"))
            })?;
            state.actor_watermarks.insert(
                actor_id.clone(),
                HlcTimestamp::new(wall_ms, logical, actor_id),
            );
        }
    }

    {
        let mut stmt = conn.prepare("SELECT from_id, alias_crdt_json FROM asset_aliases")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (from_hex, json) = row?;
            let key = AssetKey::from_hex(&from_hex)?;
            let reg: LwwRegister<AssetAlias> = serde_json::from_str(&json)?;
            state.aliases.insert(key, reg);
        }
    }

    {
        let mut stmt =
            conn.prepare("SELECT suggestion_id, suggestion_crdt_json FROM link_suggestions")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (sid, json) = row?;
            let ls: LinkSuggestionCrdt = serde_json::from_str(&json)?;
            state.link_suggestions.insert(sid, ls);
        }
    }

    let has_location_defs: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'location_defs'",
            [],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);
    if has_location_defs {
        let mut stmt = conn.prepare("SELECT location_id, location_crdt_json FROM location_defs")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (lid_str, json) = row?;
            let lid = LocationId::parse(&lid_str)?;
            let crdt: LocationDefCrdt = serde_json::from_str(&json)?;
            state.locations.insert(lid, crdt);
        }
    }

    let has_workspace_docs: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'workspace_docs'",
            [],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);
    if has_workspace_docs {
        let mut stmt =
            conn.prepare("SELECT namespace, doc_id, doc_crdt_json FROM workspace_docs")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (ns, doc_id, json) = row?;
            let key = WorkspaceDocKey {
                namespace: ns,
                doc_id,
            };
            let crdt: WorkspaceDocCrdt = serde_json::from_str(&json)?;
            state.workspace_docs.insert(key, crdt);
        }
    }

    let ext_json: Option<String> = conn
        .query_row(
            "SELECT value FROM catalog_meta WHERE key = 'state_ext_v1'",
            [],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(raw) = ext_json {
        let ext: CatalogStateExt = serde_json::from_str(&raw)?;
        ext.apply_to(&mut state);
    }

    Ok(state)
}

fn load_asset_collections_sqlite(conn: &Connection, aid_hex: &str) -> Result<Vec<String>> {
    let mut stmt = conn.prepare_cached(
        "SELECT DISTINCT c.name \
         FROM collection_items ci \
         JOIN collections c ON c.collection_id = ci.collection_id \
         WHERE ci.asset_id = ?1 AND c.active = 1 \
         ORDER BY c.name ASC",
    )?;
    let rows = stmt.query_map([aid_hex], |r| r.get::<_, String>(0))?;
    let mut cols = Vec::new();
    for r in rows {
        cols.push(r?);
    }
    Ok(cols)
}

fn upsert_alias_tx(
    conn: &Connection,
    from_key: AssetKey,
    reg: &LwwRegister<AssetAlias>,
) -> Result<()> {
    let json = serde_json::to_string(reg)?;
    let mut stmt = conn.prepare_cached(
        "INSERT OR REPLACE INTO asset_aliases (from_id, to_id, reason, alias_crdt_json) VALUES (?1, ?2, ?3, ?4)",
    )?;
    stmt.execute(params![
        from_key.as_asset_id().to_hex(),
        reg.value.to_id.to_hex(),
        reg.value.reason.as_deref(),
        json
    ])?;
    Ok(())
}

fn upsert_link_suggestion_tx(
    conn: &Connection,
    sid: &str,
    ls_crdt: &LinkSuggestionCrdt,
) -> Result<()> {
    let (target_hex, inc_hex, status_str, conf) = if let Some(resolved) = ls_crdt.resolve() {
        (
            resolved.target_asset_id.to_hex(),
            resolved.incoming_asset_id.to_hex(),
            resolved.status.as_str(),
            f64::from(resolved.confidence),
        )
    } else {
        let status_str = ls_crdt
            .resolution
            .as_ref()
            .map_or("pending", |r| r.value.as_str());
        (String::new(), String::new(), status_str, 0.0)
    };
    let json = serde_json::to_string(ls_crdt)?;
    let mut stmt = conn.prepare_cached(
        "INSERT OR REPLACE INTO link_suggestions \
         (suggestion_id, target_asset_id, incoming_asset_id, status, confidence, suggestion_crdt_json) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
    )?;
    stmt.execute(params![sid, target_hex, inc_hex, status_str, conf, json])?;
    Ok(())
}

fn upsert_watermark_tx(conn: &Connection, actor: &ActorId, ts: &HlcTimestamp) -> Result<()> {
    let mut stmt = conn.prepare_cached(
        "INSERT INTO actor_watermarks (actor_id, wall_ms, logical) VALUES (?1, ?2, ?3) \
         ON CONFLICT(actor_id) DO UPDATE SET \
           wall_ms = CASE \
             WHEN excluded.wall_ms > actor_watermarks.wall_ms \
               OR (excluded.wall_ms = actor_watermarks.wall_ms AND excluded.logical > actor_watermarks.logical) \
             THEN excluded.wall_ms ELSE actor_watermarks.wall_ms END, \
           logical = CASE \
             WHEN excluded.wall_ms > actor_watermarks.wall_ms \
               OR (excluded.wall_ms = actor_watermarks.wall_ms AND excluded.logical > actor_watermarks.logical) \
             THEN excluded.logical ELSE actor_watermarks.logical END",
    )?;
    stmt.execute(params![actor.as_str(), ts.wall_ms, i64::from(ts.logical)])?;
    Ok(())
}

fn upsert_single_collection_tx(
    conn: &Connection,
    cid: &CollectionId,
    cc: &CollectionCrdt,
) -> Result<()> {
    let crdt_json = serde_json::to_string(cc)?;
    let mut col_stmt = conn.prepare_cached(
        "INSERT INTO collections \
         (collection_id, active, name, parent_id, role, sort_order, kind_json, collection_crdt_json) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) \
         ON CONFLICT(collection_id) DO UPDATE SET \
           active = excluded.active, \
           name = excluded.name, \
           parent_id = excluded.parent_id, \
           role = excluded.role, \
           sort_order = excluded.sort_order, \
           kind_json = excluded.kind_json, \
           collection_crdt_json = excluded.collection_crdt_json",
    )?;
    let mut del_items_stmt =
        conn.prepare_cached("DELETE FROM collection_items WHERE collection_id = ?1")?;
    del_items_stmt.execute([cid.as_str()])?;

    if let Some(col) = cc.resolve(cid.clone()) {
        let kind_json = serde_json::to_string(&col.kind)?;
        let role_str = serde_json::to_string(&col.role)?;
        let role_trimmed = role_str.trim_matches('"');
        col_stmt.execute(params![
            col.id.as_str(),
            1i64,
            col.name,
            col.parent_id.as_ref().map(|p| p.as_str()),
            role_trimmed,
            col.sort_order,
            kind_json,
            crdt_json,
        ])?;
        if let CollectionKind::Static { items } = &col.kind {
            let mut item_stmt = conn.prepare_cached(
                "INSERT OR IGNORE INTO collection_items (collection_id, asset_id, variant_id, position) VALUES (?1, ?2, ?3, ?4)",
            )?;
            for (pos, vref) in items.iter().enumerate() {
                item_stmt.execute(params![
                    col.id.as_str(),
                    vref.asset_id.to_hex(),
                    vref.variant_id.as_str(),
                    i64::try_from(pos).unwrap_or(i64::MAX),
                ])?;
            }
        }
    } else {
        let fallback_name = cc
            .name
            .as_ref()
            .map_or_else(|| cid.to_string(), |r| r.value.clone());
        col_stmt.execute(params![
            cid.as_str(),
            0i64,
            fallback_name,
            Option::<String>::None,
            "album",
            0i64,
            "{\"kind\":\"container\"}",
            crdt_json,
        ])?;
    }
    Ok(())
}

fn location_def_projection_sig(
    crdt: &LocationDefCrdt,
    id: &LocationId,
) -> Option<(bool, Option<String>)> {
    crdt.resolve(id.clone())
        .map(|d| (d.is_non_dead(), d.canonical_uri))
}

fn upsert_location_def_tx(
    conn: &Connection,
    id: &LocationId,
    crdt: &LocationDefCrdt,
) -> Result<()> {
    let json = serde_json::to_string(crdt)?;
    let mut stmt = conn.prepare_cached(
        "INSERT OR REPLACE INTO location_defs (location_id, active, retired, display_name, canonical_uri, trust, wanted, location_crdt_json) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
    )?;
    if let Some(def) = crdt.resolve(id.clone()) {
        let trust_str = serde_json::to_string(&def.trust)?;
        let wanted_str = serde_json::to_string(&def.wanted)?;
        stmt.execute(params![
            id.as_str(),
            1i64,
            i64::from(def.retired),
            def.label,
            def.canonical_uri,
            trust_str,
            wanted_str,
            json,
        ])?;
    } else {
        stmt.execute(params![
            id.as_str(),
            0i64,
            0i64,
            Option::<String>::None,
            Option::<String>::None,
            "\"dead\"",
            "{\"mode\":\"manual\"}",
            json,
        ])?;
    }
    Ok(())
}

fn load_location_defs_tx(conn: &Connection) -> Result<BTreeMap<LocationId, LocationDef>> {
    let mut defs = BTreeMap::new();
    let mut stmt = conn.prepare_cached(
        "SELECT location_id, location_crdt_json FROM location_defs WHERE active = 1",
    )?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    for row in rows {
        let (lid_str, json) = row?;
        let lid = LocationId::parse(&lid_str)?;
        let crdt: LocationDefCrdt = serde_json::from_str(&json)?;
        if let Some(def) = crdt.resolve(lid.clone()) {
            defs.insert(lid, def);
        }
    }
    Ok(defs)
}

fn upsert_workspace_doc_tx(
    conn: &Connection,
    key: &WorkspaceDocKey,
    crdt: &WorkspaceDocCrdt,
) -> Result<()> {
    let json = serde_json::to_string(crdt)?;
    let mut stmt = conn.prepare_cached(
        "INSERT OR REPLACE INTO workspace_docs \
         (namespace, doc_id, active, schema_version, payload_json, updated_at_ms, doc_crdt_json) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
    )?;
    if let Some((doc, updated_at_ms)) = crdt.resolve(key) {
        stmt.execute(params![
            doc.namespace,
            doc.doc_id,
            1i64,
            i64::from(doc.schema_version),
            doc.payload_json,
            updated_at_ms,
            json,
        ])?;
    } else {
        let updated_at_ms = crdt
            .active
            .as_ref()
            .map(|r| r.ts.wall_ms)
            .or_else(|| crdt.doc.as_ref().map(|r| r.ts.wall_ms))
            .unwrap_or(0);
        stmt.execute(params![
            key.namespace,
            key.doc_id,
            0i64,
            1i64,
            "{}",
            updated_at_ms,
            json,
        ])?;
    }
    Ok(())
}

fn collect_person_dirty_assets_tx(
    conn: &Connection,
    state: &CatalogState,
    dirty_person_ids: &BTreeSet<PersonId>,
    dirty_cluster_ids: &BTreeSet<ClusterId>,
    out_assets: &mut BTreeSet<AssetKey>,
) -> Result<()> {
    if dirty_person_ids.is_empty() && dirty_cluster_ids.is_empty() {
        return Ok(());
    }
    let dirty_canon: BTreeSet<PersonId> = dirty_person_ids
        .iter()
        .map(|pid| state.resolve_person_id(pid))
        .collect();
    let mut search_terms: BTreeSet<String> = dirty_person_ids
        .iter()
        .map(|p| p.as_str().to_owned())
        .collect();
    for pid in &dirty_canon {
        search_terms.insert(pid.as_str().to_owned());
    }
    for pid in state.people.keys() {
        if dirty_canon.contains(&state.resolve_person_id(pid)) {
            search_terms.insert(pid.as_str().to_owned());
        }
    }
    for (cid, binding) in &state.cluster_bindings {
        if dirty_cluster_ids.contains(cid)
            || binding
                .value
                .as_ref()
                .is_some_and(|pid| dirty_canon.contains(&state.resolve_person_id(pid)))
        {
            search_terms.insert(cid.as_str().to_owned());
        }
    }
    let mut p_asset_stmt = conn
        .prepare_cached("SELECT asset_id FROM assets WHERE asset_crdt_json LIKE ?1 ESCAPE '\\'")?;
    for term in &search_terms {
        let escaped = term
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        let pat = format!("%\"{escaped}\"%");
        for r in p_asset_stmt.query_map([pat.as_str()], |r| r.get::<_, String>(0))? {
            out_assets.insert(AssetKey::from_hex(&r?)?);
        }
    }
    Ok(())
}

fn upsert_single_asset_tx(
    conn: &Connection,
    state: &CatalogState,
    key: AssetKey,
    ac: &AssetCrdt,
    col_vec: &[String],
    location_defs: &BTreeMap<LocationId, LocationDef>,
) -> Result<()> {
    let aid = key.as_asset_id();
    let aid_hex = aid.to_hex();
    let crdt_json = serde_json::to_string(ac)?;

    let existing_rowid: Option<i64> = conn
        .prepare_cached("SELECT rowid FROM assets WHERE asset_id = ?1")?
        .query_row([&aid_hex], |r| r.get(0))
        .optional()?;
    if let Some(rid) = existing_rowid {
        conn.prepare_cached("DELETE FROM catalog_fts WHERE rowid = ?1")?
            .execute([rid])?;
    }
    conn.prepare_cached("DELETE FROM locations WHERE asset_id = ?1")?
        .execute([&aid_hex])?;
    conn.prepare_cached("DELETE FROM asset_replicas WHERE asset_id = ?1")?
        .execute([&aid_hex])?;
    conn.prepare_cached("DELETE FROM tags WHERE asset_id = ?1")?
        .execute([&aid_hex])?;
    conn.prepare_cached("DELETE FROM typed_tags WHERE asset_id = ?1")?
        .execute([&aid_hex])?;
    conn.prepare_cached("DELETE FROM variants WHERE asset_id = ?1")?
        .execute([&aid_hex])?;

    let mut asset_stmt = conn.prepare_cached(
        "INSERT INTO assets \
         (asset_id, active, rating, flag, color_label, title, description, camera_make, camera_model, lens, capture_time, filenames_json, tags_json, collections_json, locations_json, asset_crdt_json) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16) \
         ON CONFLICT(asset_id) DO UPDATE SET \
           active = excluded.active, \
           rating = excluded.rating, \
           flag = excluded.flag, \
           color_label = excluded.color_label, \
           title = excluded.title, \
           description = excluded.description, \
           camera_make = excluded.camera_make, \
           camera_model = excluded.camera_model, \
           lens = excluded.lens, \
           capture_time = excluded.capture_time, \
           filenames_json = excluded.filenames_json, \
           tags_json = excluded.tags_json, \
           collections_json = excluded.collections_json, \
           locations_json = excluded.locations_json, \
           asset_crdt_json = excluded.asset_crdt_json \
         RETURNING rowid",
    )?;

    if let Some(resolved) = ac.resolve(aid) {
        let asset = state.enrich_resolved_asset_with_crdt(resolved, Some(ac));
        let mut loc_stmt = conn.prepare_cached(
            "INSERT INTO locations (asset_id, endpoint_uri, rel_path, present, byte_len, mtime_ns, sidecar_path, sidecar_blake3) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )?;
        let mut rep_stmt = conn.prepare_cached(
            "INSERT INTO asset_replicas (asset_id, location_id, rel_path, role, presence, byte_len, mtime_ns, last_verified_ms, sidecar_path, sidecar_blake3) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )?;
        let mut tag_stmt =
            conn.prepare_cached("INSERT INTO tags (asset_id, tag_path) VALUES (?1, ?2)")?;
        let mut typed_tag_stmt = conn.prepare_cached(
            "INSERT INTO typed_tags (asset_id, key, namespace, kind, text_val, num_val, ts_ms, lat, lon, source, confidence) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        )?;
        let mut var_stmt = conn.prepare_cached(
            "INSERT INTO variants (asset_id, variant_id, name, is_master, look_profile_id, variant_json) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )?;
        let mut fts_stmt = conn.prepare_cached(
            "INSERT INTO catalog_fts (rowid, asset_id, asset_hex, filenames, title, description, tags, collections, locations, camera_lens) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )?;

        let mut filenames = BTreeSet::new();
        let mut effective_locations = asset.locations.clone();
        for rep in &asset.replicas {
            let role_str = rep.state.role.as_str();
            let pres_str = rep.state.presence.as_str();
            let rel = rep.rel_path.as_str();
            if let Some(fname) = rel.rsplit('/').next().filter(|s| !s.is_empty()) {
                filenames.insert(fname.to_owned());
            }
            filenames.insert(rel.to_owned());
            rep_stmt.execute(params![
                aid_hex,
                rep.location_id.as_str(),
                rel,
                role_str,
                pres_str,
                rep.state
                    .byte_len
                    .map(|n| i64::try_from(n).unwrap_or(i64::MAX)),
                rep.state.mtime_ns,
                rep.state.last_verified_ms,
                rep.state.sidecar_path.as_ref().map(|p| p.as_str()),
                rep.state.sidecar_blake3.map(|h| h.to_hex()),
            ])?;
            if rep.state.presence.is_alive()
                && let Some(def) = location_defs.get(&rep.location_id)
                && def.is_non_dead()
                && let Some(ref raw_uri) = def.canonical_uri
                && let Ok(ep) = EndpointUri::parse(raw_uri)
                && !effective_locations
                    .iter()
                    .any(|l| l.endpoint_uri == ep && l.rel_path == rep.rel_path)
            {
                effective_locations.push(LocationBinding {
                    endpoint_uri: ep,
                    rel_path: rep.rel_path.clone(),
                    role: rep.state.role,
                    present: rep.state.presence.is_available(),
                    byte_len: rep.state.byte_len,
                    mtime_ns: rep.state.mtime_ns,
                    sidecar_path: rep.state.sidecar_path.clone(),
                    sidecar_blake3: rep.state.sidecar_blake3,
                });
            }
        }

        let mut locs = Vec::new();
        for loc in &effective_locations {
            let rel = loc.rel_path.as_str();
            if let Some(fname) = rel.rsplit('/').next().filter(|s| !s.is_empty()) {
                filenames.insert(fname.to_owned());
            }
            filenames.insert(rel.to_owned());
            locs.push(format!(
                "{}/{}",
                loc.endpoint_uri.as_str().trim_end_matches('/'),
                rel
            ));
            loc_stmt.execute(params![
                aid_hex,
                loc.endpoint_uri.as_str(),
                rel,
                i64::from(loc.present),
                loc.byte_len.map(|n| i64::try_from(n).unwrap_or(i64::MAX)),
                loc.mtime_ns,
                loc.sidecar_path.as_ref().map(|p| p.as_str()),
                loc.sidecar_blake3.map(|h| h.to_hex()),
            ])?;
        }
        let filename_vec: Vec<String> = filenames.into_iter().collect();
        let tag_vec: Vec<String> = asset
            .metadata
            .tags
            .iter()
            .map(|t| t.as_str().to_owned())
            .collect();
        for tag in &tag_vec {
            tag_stmt.execute(params![aid_hex, tag])?;
        }
        let projected = project_asset_typed_tags(&asset);
        let mut fts_extra_tags = Vec::new();
        for pt in &projected {
            let key_str = pt.key.canonical_key();
            let kind_str = pt.value.kind().as_str();
            let (text_val, num_val, ts_ms, lat, lon) = match &pt.value {
                TagValue::Keyword { value } => {
                    if pt.source.is_active()
                        && matches!(pt.key.namespace(), "kw" | "person" | "geo" | "semantic")
                    {
                        fts_extra_tags.push(value.replace('|', " "));
                    }
                    (Some(value.as_str()), None, None, None, None)
                }
                TagValue::Number { value, .. } => (None, Some(*value), None, None, None),
                TagValue::Timestamp { utc_ms, .. } => (None, None, Some(*utc_ms), None, None),
                TagValue::Geo { lat, lon, .. } => (None, None, None, Some(*lat), Some(*lon)),
            };
            typed_tag_stmt.execute(params![
                aid_hex,
                key_str,
                pt.key.namespace(),
                kind_str,
                text_val,
                num_val,
                ts_ms,
                lat,
                lon,
                pt.source.as_str(),
                pt.confidence.map(f64::from),
            ])?;
        }
        for var in asset.variants.values() {
            let v_json = serde_json::to_string(var)?;
            var_stmt.execute(params![
                aid_hex,
                var.id.as_str(),
                var.name,
                i64::from(var.is_master),
                var.look_profile_id,
                v_json,
            ])?;
        }

        let filenames_json = serde_json::to_string(&filename_vec)?;
        let tags_json = serde_json::to_string(&tag_vec)?;
        let collections_json = serde_json::to_string(col_vec)?;
        let locations_json = serde_json::to_string(&locs)?;

        let rowid: i64 = asset_stmt.query_row(
            params![
                aid_hex,
                1i64,
                i64::from(asset.metadata.rating.as_i8()),
                asset.metadata.flag.as_str(),
                asset.metadata.color_label.as_ref().map(|c| c.as_str()),
                asset.metadata.title,
                asset.metadata.description,
                asset.metadata.camera_make,
                asset.metadata.camera_model,
                asset.metadata.lens,
                asset.metadata.capture_time,
                filenames_json,
                tags_json,
                collections_json,
                locations_json,
                crdt_json,
            ],
            |r| r.get(0),
        )?;

        let fts_filenames = filename_vec.join(" ");
        let mut fts_tag_parts: Vec<String> = tag_vec.iter().map(|t| t.replace('|', " ")).collect();
        fts_tag_parts.extend(fts_extra_tags);
        let fts_tags = fts_tag_parts.join(" ");
        let fts_cols = col_vec.join(" ");
        let fts_locs = locs.join(" ");
        let fts_cam = [
            asset.metadata.camera_make.as_deref(),
            asset.metadata.camera_model.as_deref(),
            asset.metadata.lens.as_deref(),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ");

        fts_stmt.execute(params![
            rowid,
            aid_hex,
            aid_hex,
            fts_filenames,
            asset.metadata.title.as_deref().unwrap_or(""),
            asset.metadata.description.as_deref().unwrap_or(""),
            fts_tags,
            fts_cols,
            fts_locs,
            fts_cam,
        ])?;
    } else {
        let _: i64 = asset_stmt.query_row(
            params![
                aid_hex,
                0i64,
                0i64,
                "none",
                Option::<String>::None,
                Option::<String>::None,
                Option::<String>::None,
                Option::<String>::None,
                Option::<String>::None,
                Option::<String>::None,
                Option::<String>::None,
                "[]",
                "[]",
                "[]",
                "[]",
                crdt_json,
            ],
            |r| r.get(0),
        )?;
    }
    Ok(())
}

fn load_sparse_alias_chain(
    conn: &Connection,
    start: AssetId,
    aliases: &mut BTreeMap<AssetKey, LwwRegister<AssetAlias>>,
) -> Result<bool> {
    let mut cur = start;
    let mut stmt =
        conn.prepare_cached("SELECT alias_crdt_json FROM asset_aliases WHERE from_id = ?1")?;
    for _ in 0..32 {
        let key = AssetKey(cur);
        if let Some(existing) = aliases.get(&key) {
            cur = existing.value.to_id;
            continue;
        }
        let json_opt: Option<String> = stmt.query_row([cur.to_hex()], |r| r.get(0)).optional()?;
        let Some(json) = json_opt else {
            return Ok(true);
        };
        let reg: LwwRegister<AssetAlias> = serde_json::from_str(&json)?;
        cur = reg.value.to_id;
        aliases.insert(key, reg);
    }
    Ok(false)
}

fn apply_events_incremental_tx(conn: &Connection, events: &[CatalogEvent]) -> Result<()> {
    if events.is_empty() {
        return Ok(());
    }
    let catalog_id: String = conn
        .query_row(
            "SELECT value FROM catalog_meta WHERE key = 'catalog_id'",
            [],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or_else(|| "mudroom".to_owned());
    let mut sparse = CatalogState::new(catalog_id)?;

    let mut raw_assets: HashSet<AssetId> = HashSet::new();
    let mut collection_ids: BTreeSet<CollectionId> = BTreeSet::new();
    let mut collection_meta_ops: BTreeSet<CollectionId> = BTreeSet::new();
    let mut collection_item_assets: HashSet<AssetId> = HashSet::new();
    let mut location_ids: BTreeSet<LocationId> = BTreeSet::new();
    let mut workspace_doc_keys: BTreeSet<WorkspaceDocKey> = BTreeSet::new();
    let mut suggestion_ids: BTreeSet<String> = BTreeSet::new();
    let mut actors: BTreeSet<ActorId> = BTreeSet::new();
    let mut promote_pairs: Vec<(AssetId, AssetId)> = Vec::new();
    let mut needs_ext = false;
    let mut has_upsert_variant = false;
    let mut dirty_person_ids: BTreeSet<PersonId> = BTreeSet::new();

    for ev in events {
        actors.insert(ev.ts.actor_id.clone());
        if ev.batch_id.is_some() {
            needs_ext = true;
        }
        if matches!(ev.op, CatalogOp::UpsertVariant { .. }) {
            has_upsert_variant = true;
        }
        match &ev.op {
            CatalogOp::UpsertAsset { asset_id, .. }
            | CatalogOp::DeleteAsset { asset_id }
            | CatalogOp::SetRating { asset_id, .. }
            | CatalogOp::SetFlag { asset_id, .. }
            | CatalogOp::SetColorLabel { asset_id, .. }
            | CatalogOp::SetTitle { asset_id, .. }
            | CatalogOp::SetDescription { asset_id, .. }
            | CatalogOp::SetCreator { asset_id, .. }
            | CatalogOp::SetRights { asset_id, .. }
            | CatalogOp::SetCaptureInfo { asset_id, .. }
            | CatalogOp::SetIptc { asset_id, .. }
            | CatalogOp::AddTag { asset_id, .. }
            | CatalogOp::RemoveTag { asset_id, .. }
            | CatalogOp::UpsertLocation { asset_id, .. }
            | CatalogOp::RemoveLocation { asset_id, .. }
            | CatalogOp::UpsertReplica { asset_id, .. }
            | CatalogOp::RemoveReplica { asset_id, .. }
            | CatalogOp::UpsertVariant { asset_id, .. }
            | CatalogOp::RemoveVariant { asset_id, .. }
            | CatalogOp::SetVariantForeignPassthrough { asset_id, .. }
            | CatalogOp::SetTypedTag { asset_id, .. }
            | CatalogOp::EditTypedTagProvenance { asset_id, .. }
            | CatalogOp::SetAssetSurrogate { asset_id, .. }
            | CatalogOp::SetCaptureFingerprint { asset_id, .. }
            | CatalogOp::UpsertFaceRegion { asset_id, .. }
            | CatalogOp::AssignRegionPerson { asset_id, .. }
            | CatalogOp::RejectRegion { asset_id, .. } => {
                raw_assets.insert(*asset_id);
            }
            CatalogOp::UpsertLocationDef { def } => {
                location_ids.insert(def.location_id.clone());
            }
            CatalogOp::RemoveLocationDef { location_id } => {
                location_ids.insert(location_id.clone());
            }
            CatalogOp::UpsertCollection { id, .. } | CatalogOp::RemoveCollection { id } => {
                collection_ids.insert(id.clone());
                collection_meta_ops.insert(id.clone());
            }
            CatalogOp::AddCollectionItem {
                collection_id,
                item,
                ..
            }
            | CatalogOp::RemoveCollectionItem {
                collection_id,
                item,
            } => {
                collection_ids.insert(collection_id.clone());
                collection_item_assets.insert(item.asset_id);
            }
            CatalogOp::PromoteAsset { from_id, to_id, .. } => {
                needs_ext = true;
                promote_pairs.push((*from_id, *to_id));
                raw_assets.insert(*from_id);
                raw_assets.insert(*to_id);
            }
            CatalogOp::ProposeLinkSuggestion { suggestion } => {
                suggestion_ids.insert(suggestion.id.clone());
                raw_assets.insert(suggestion.target_asset_id);
            }
            CatalogOp::ResolveLinkSuggestion { suggestion_id, .. } => {
                suggestion_ids.insert(suggestion_id.clone());
            }
            CatalogOp::RecordBatchMeta { meta, .. } => {
                needs_ext = true;
                for pv in &meta.prior_variants {
                    raw_assets.insert(pv.asset_id);
                }
                for pf in &meta.prior_asset_fields {
                    raw_assets.insert(pf.asset_id);
                }
                for pc in &meta.prior_collections {
                    collection_ids.insert(pc.collection_id.clone());
                }
                for pw in &meta.prior_workspace_docs {
                    workspace_doc_keys.insert(WorkspaceDocKey {
                        namespace: pw.namespace.clone(),
                        doc_id: pw.doc_id.clone(),
                    });
                }
            }
            CatalogOp::UpsertPerson {
                person_id,
                cover_region,
                ..
            } => {
                needs_ext = true;
                dirty_person_ids.insert(person_id.clone());
                if let Some(Some((aid, _))) = cover_region {
                    raw_assets.insert(*aid);
                }
            }
            CatalogOp::MergePersons {
                source_id,
                target_id,
            } => {
                needs_ext = true;
                dirty_person_ids.insert(source_id.clone());
                dirty_person_ids.insert(target_id.clone());
            }
            CatalogOp::DismissCluster { .. } => {
                needs_ext = true;
            }
            CatalogOp::NameCluster { region_refs, .. } => {
                needs_ext = true;
                for (aid, _) in region_refs {
                    raw_assets.insert(*aid);
                }
            }
            CatalogOp::SplitFacesToPerson { splits, .. } => {
                needs_ext = true;
                for sp in splits {
                    raw_assets.insert(sp.asset_id);
                }
            }
            CatalogOp::RecordPublish { record } => {
                needs_ext = true;
                raw_assets.insert(record.asset_id);
            }
            CatalogOp::RetractPublish { asset_id, .. } => {
                needs_ext = true;
                raw_assets.insert(*asset_id);
            }
            CatalogOp::UpsertWorkspaceDoc {
                namespace, doc_id, ..
            }
            | CatalogOp::RemoveWorkspaceDoc { namespace, doc_id } => {
                workspace_doc_keys.insert(WorkspaceDocKey {
                    namespace: namespace.clone(),
                    doc_id: doc_id.clone(),
                });
            }
        }
    }

    let has_promote = !promote_pairs.is_empty();
    let mut need_all_aliases = has_promote;
    if !need_all_aliases {
        for &aid in raw_assets.iter().chain(collection_item_assets.iter()) {
            if !load_sparse_alias_chain(conn, aid, &mut sparse.aliases)? {
                need_all_aliases = true;
                break;
            }
        }
    }
    if need_all_aliases {
        sparse.aliases.clear();
        let mut stmt = conn.prepare("SELECT from_id, alias_crdt_json FROM asset_aliases")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (from_hex, json) = row?;
            let key = AssetKey::from_hex(&from_hex)?;
            let reg: LwwRegister<AssetAlias> = serde_json::from_str(&json)?;
            sparse.aliases.insert(key, reg);
        }
    }

    if has_promote {
        let mut item_col_stmt = conn.prepare_cached(
            "SELECT DISTINCT collection_id FROM collection_items WHERE asset_id = ?1",
        )?;
        let mut crdt_col_stmt = conn.prepare_cached(
            "SELECT collection_id FROM collections WHERE collection_crdt_json LIKE ?1",
        )?;
        let mut ls_stmt = conn.prepare_cached(
            "SELECT suggestion_id FROM link_suggestions WHERE target_asset_id = ?1 OR incoming_asset_id = ?1",
        )?;
        for (from_id, _) in &promote_pairs {
            let from_hex = from_id.to_hex();
            for r in item_col_stmt.query_map([&from_hex], |r| r.get::<_, String>(0))? {
                collection_ids.insert(CollectionId::parse(&r?)?);
            }
            let pattern = format!("%{from_hex}%");
            for r in crdt_col_stmt.query_map([&pattern], |r| r.get::<_, String>(0))? {
                collection_ids.insert(CollectionId::parse(&r?)?);
            }
            for r in ls_stmt.query_map([&from_hex], |r| r.get::<_, String>(0))? {
                suggestion_ids.insert(r?);
            }
        }
    }

    // Load only touched actor watermarks.
    {
        let mut wm_stmt = conn
            .prepare_cached("SELECT wall_ms, logical FROM actor_watermarks WHERE actor_id = ?1")?;
        for actor in &actors {
            if let Some((wall_ms, logical_i64)) = wm_stmt
                .query_row([actor.as_str()], |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?))
                })
                .optional()?
            {
                let logical = u32::try_from(logical_i64).map_err(|_| {
                    CatalogError::Storage(format!("invalid HLC logical value {logical_i64}"))
                })?;
                sparse.actor_watermarks.insert(
                    actor.clone(),
                    HlcTimestamp::new(wall_ms, logical, actor.clone()),
                );
            }
        }
    }

    // Load only touched assets (resolved through aliases).
    let mut load_asset_ids: HashSet<AssetId> = HashSet::new();
    for &aid in &raw_assets {
        load_asset_ids.insert(aid);
        load_asset_ids.insert(sparse.resolve_alias_id(aid));
    }
    for (from_id, to_id) in &promote_pairs {
        load_asset_ids.insert(*from_id);
        load_asset_ids.insert(*to_id);
        load_asset_ids.insert(sparse.resolve_alias_id(*to_id));
    }
    {
        let mut asset_stmt =
            conn.prepare_cached("SELECT asset_crdt_json FROM assets WHERE asset_id = ?1")?;
        for aid in &load_asset_ids {
            if let Some(json) = asset_stmt
                .query_row([aid.to_hex()], |r| r.get::<_, String>(0))
                .optional()?
            {
                let ac: AssetCrdt = serde_json::from_str(&json)?;
                sparse.assets.insert(AssetKey(*aid), ac);
            }
        }
    }

    // Load only touched collections and remember pre-op (name, active) + members if metadata might change.
    let mut pre_col_meta: BTreeMap<CollectionId, (bool, String)> = BTreeMap::new();
    let mut dirty_member_assets: BTreeSet<AssetKey> = BTreeSet::new();
    {
        let mut col_stmt = conn.prepare_cached(
            "SELECT active, name, collection_crdt_json FROM collections WHERE collection_id = ?1",
        )?;
        let mut members_stmt = conn.prepare_cached(
            "SELECT DISTINCT asset_id FROM collection_items WHERE collection_id = ?1",
        )?;
        for cid in &collection_ids {
            if let Some((active_i64, name, json)) = col_stmt
                .query_row([cid.as_str()], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                })
                .optional()?
            {
                let cc: CollectionCrdt = serde_json::from_str(&json)?;
                pre_col_meta.insert(cid.clone(), (active_i64 != 0, name));
                if collection_meta_ops.contains(cid) {
                    for r in members_stmt.query_map([cid.as_str()], |r| r.get::<_, String>(0))? {
                        dirty_member_assets.insert(AssetKey::from_hex(&r?)?);
                    }
                }
                sparse.collections.insert(cid.clone(), cc);
            }
        }
    }

    // Load only touched link suggestions.
    {
        let mut ls_stmt = conn.prepare_cached(
            "SELECT suggestion_crdt_json FROM link_suggestions WHERE suggestion_id = ?1",
        )?;
        for sid in &suggestion_ids {
            if let Some(json) = ls_stmt
                .query_row([sid.as_str()], |r| r.get::<_, String>(0))
                .optional()?
            {
                let ls: LinkSuggestionCrdt = serde_json::from_str(&json)?;
                sparse.link_suggestions.insert(sid.clone(), ls);
            }
        }
    }

    // Load only touched location definitions.
    let mut prev_loc_sigs: BTreeMap<LocationId, Option<(bool, Option<String>)>> = BTreeMap::new();
    if !location_ids.is_empty() {
        let mut loc_stmt = conn.prepare_cached(
            "SELECT location_crdt_json FROM location_defs WHERE location_id = ?1",
        )?;
        for lid in &location_ids {
            if let Some(json) = loc_stmt
                .query_row([lid.as_str()], |r| r.get::<_, String>(0))
                .optional()?
            {
                let crdt: LocationDefCrdt = serde_json::from_str(&json)?;
                prev_loc_sigs.insert(lid.clone(), location_def_projection_sig(&crdt, lid));
                sparse.locations.insert(lid.clone(), crdt);
            }
        }
    }

    if !workspace_doc_keys.is_empty() {
        let mut wd_stmt = conn.prepare_cached(
            "SELECT doc_crdt_json FROM workspace_docs WHERE namespace = ?1 AND doc_id = ?2",
        )?;
        for wk in &workspace_doc_keys {
            if let Some(json) = wd_stmt
                .query_row(params![wk.namespace, wk.doc_id], |r| r.get::<_, String>(0))
                .optional()?
            {
                let crdt: WorkspaceDocCrdt = serde_json::from_str(&json)?;
                sparse.workspace_docs.insert(wk.clone(), crdt);
            }
        }
    }

    let mut ext_loaded = false;
    if (needs_ext || has_upsert_variant)
        && let Some(raw) = conn
            .query_row(
                "SELECT value FROM catalog_meta WHERE key = 'state_ext_v1'",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()?
    {
        let ext: CatalogStateExt = serde_json::from_str(&raw)?;
        ext.apply_to(&mut sparse);
        ext_loaded = true;
    }

    // Apply all events using the canonical CRDT engine.
    sparse.apply_events(events)?;

    // Persist dirty metadata / watermarks / aliases / suggestions / collections / assets.
    for (actor, ts) in &sparse.actor_watermarks {
        upsert_watermark_tx(conn, actor, ts)?;
    }
    if has_promote {
        for (from_key, reg) in &sparse.aliases {
            upsert_alias_tx(conn, *from_key, reg)?;
        }
    }
    if needs_ext {
        let ext = CatalogStateExt::from_state(&sparse);
        let ext_json = serde_json::to_string(&ext)?;
        conn.execute(
            "INSERT OR REPLACE INTO catalog_meta (key, value) VALUES ('state_ext_v1', ?1)",
            [ext_json.as_str()],
        )?;
    }
    for (sid, ls_crdt) in &sparse.link_suggestions {
        upsert_link_suggestion_tx(conn, sid, ls_crdt)?;
    }
    let mut changed_projection_lids: Vec<LocationId> = Vec::new();
    for (lid, loc_crdt) in &sparse.locations {
        upsert_location_def_tx(conn, lid, loc_crdt)?;
        let prev_sig = prev_loc_sigs.get(lid).cloned().flatten();
        let new_sig = location_def_projection_sig(loc_crdt, lid);
        if prev_sig != new_sig {
            changed_projection_lids.push(lid.clone());
        }
    }
    for (wk, wd_crdt) in &sparse.workspace_docs {
        upsert_workspace_doc_tx(conn, wk, wd_crdt)?;
    }
    if !changed_projection_lids.is_empty() {
        let mut rep_asset_stmt = conn.prepare_cached(
            "SELECT DISTINCT asset_id FROM asset_replicas WHERE location_id = ?1",
        )?;
        for lid in &changed_projection_lids {
            for r in rep_asset_stmt.query_map([lid.as_str()], |r| r.get::<_, String>(0))? {
                dirty_member_assets.insert(AssetKey::from_hex(&r?)?);
            }
        }
    }
    collect_person_dirty_assets_tx(
        conn,
        &sparse,
        &dirty_person_ids,
        &BTreeSet::new(),
        &mut dirty_member_assets,
    )?;

    for (cid, cc) in &sparse.collections {
        upsert_single_collection_tx(conn, cid, cc)?;
        let resolved_now = cc.resolve(cid.clone());
        let (now_active, now_name) = match &resolved_now {
            Some(c) => (true, c.name.as_str()),
            None => (false, ""),
        };
        let meta_changed = pre_col_meta
            .get(cid)
            .is_none_or(|(was_active, was_name)| *was_active != now_active || was_name != now_name);
        if (meta_changed || has_promote)
            && let Some(col) = resolved_now
            && let CollectionKind::Static { items } = col.kind
        {
            for vref in items {
                dirty_member_assets.insert(AssetKey(vref.asset_id));
            }
        }
    }
    for aid in collection_item_assets {
        dirty_member_assets.insert(AssetKey(sparse.resolve_alias_id(aid)));
    }

    // If PromoteAsset removed `from_id` from `sparse.assets`, remove its row/children if any existed.
    if has_promote {
        for (from_id, _) in &promote_pairs {
            let key = AssetKey(*from_id);
            if !sparse.assets.contains_key(&key) {
                let aid_hex = from_id.to_hex();
                if let Some(rid) = conn
                    .prepare_cached("SELECT rowid FROM assets WHERE asset_id = ?1")?
                    .query_row([&aid_hex], |r| r.get::<_, i64>(0))
                    .optional()?
                {
                    conn.prepare_cached("DELETE FROM catalog_fts WHERE rowid = ?1")?
                        .execute([rid])?;
                }
                conn.prepare_cached("DELETE FROM locations WHERE asset_id = ?1")?
                    .execute([&aid_hex])?;
                conn.prepare_cached("DELETE FROM asset_replicas WHERE asset_id = ?1")?
                    .execute([&aid_hex])?;
                conn.prepare_cached("DELETE FROM tags WHERE asset_id = ?1")?
                    .execute([&aid_hex])?;
                conn.prepare_cached("DELETE FROM typed_tags WHERE asset_id = ?1")?
                    .execute([&aid_hex])?;
                conn.prepare_cached("DELETE FROM variants WHERE asset_id = ?1")?
                    .execute([&aid_hex])?;
                conn.prepare_cached("DELETE FROM assets WHERE asset_id = ?1")?
                    .execute([&aid_hex])?;
            }
        }
    }

    // Refresh any collection-only dirty assets not already loaded into `sparse.assets`.
    {
        let mut asset_stmt =
            conn.prepare_cached("SELECT asset_crdt_json FROM assets WHERE asset_id = ?1")?;
        for key in dirty_member_assets {
            if sparse.assets.contains_key(&key) {
                continue;
            }
            if let Some(json) = asset_stmt
                .query_row([key.as_asset_id().to_hex()], |r| r.get::<_, String>(0))
                .optional()?
            {
                let ac: AssetCrdt = serde_json::from_str(&json)?;
                sparse.assets.insert(key, ac);
            }
        }
    }

    if !ext_loaded
        && !needs_ext
        && sparse.assets.values().any(|ac| !ac.face_regions.is_empty())
        && let Some(raw) = conn
            .query_row(
                "SELECT value FROM catalog_meta WHERE key = 'state_ext_v1'",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()?
    {
        let ext: CatalogStateExt = serde_json::from_str(&raw)?;
        ext.apply_to(&mut sparse);
    }

    let loc_defs = load_location_defs_tx(conn)?;
    for (key, ac) in &sparse.assets {
        let aid_hex = key.as_asset_id().to_hex();
        let cols = load_asset_collections_sqlite(conn, &aid_hex)?;
        upsert_single_asset_tx(conn, &sparse, *key, ac, &cols, &loc_defs)?;
    }

    Ok(())
}

fn merge_state_incremental_tx(conn: &Connection, incoming: &CatalogState) -> Result<()> {
    let cur_cat_id: String = conn
        .query_row(
            "SELECT value FROM catalog_meta WHERE key = 'catalog_id'",
            [],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or_default();
    if cur_cat_id.is_empty()
        || (!incoming.catalog_id.is_empty() && incoming.catalog_id < cur_cat_id)
    {
        conn.execute(
            "INSERT OR REPLACE INTO catalog_meta (key, value) VALUES ('catalog_id', ?1)",
            [incoming.catalog_id.as_str()],
        )?;
    }

    // Merge CatalogStateExt fields.
    let mut ext_state = CatalogState::new(&incoming.catalog_id)?;
    if let Some(raw) = conn
        .query_row(
            "SELECT value FROM catalog_meta WHERE key = 'state_ext_v1'",
            [],
            |r| r.get::<_, String>(0),
        )
        .optional()?
    {
        let ext: CatalogStateExt = serde_json::from_str(&raw)?;
        ext.apply_to(&mut ext_state);
    }
    let mut merge_dirty_person_ids: BTreeSet<PersonId> = BTreeSet::new();
    let mut merge_dirty_cluster_ids: BTreeSet<ClusterId> = BTreeSet::new();
    for (pid, op) in &incoming.people {
        match ext_state.people.get_mut(pid) {
            Some(cur) => {
                let prev = cur.clone();
                cur.merge(op);
                if *cur != prev {
                    merge_dirty_person_ids.insert(pid.clone());
                }
            }
            None => {
                ext_state.people.insert(pid.clone(), op.clone());
                merge_dirty_person_ids.insert(pid.clone());
            }
        }
    }
    for (cid, reg) in &incoming.cluster_bindings {
        match ext_state.cluster_bindings.get_mut(cid) {
            Some(cur) => {
                let prev = cur.clone();
                cur.merge(reg.clone());
                if *cur != prev {
                    merge_dirty_cluster_ids.insert(cid.clone());
                }
            }
            None => {
                ext_state.cluster_bindings.insert(cid.clone(), reg.clone());
                merge_dirty_cluster_ids.insert(cid.clone());
            }
        }
    }
    for (cid, reg) in &incoming.cluster_hidden {
        match ext_state.cluster_hidden.get_mut(cid) {
            Some(cur) => cur.merge(reg.clone()),
            None => {
                ext_state.cluster_hidden.insert(cid.clone(), reg.clone());
            }
        }
    }
    for (bid, reg) in &incoming.batches {
        match ext_state.batches.get_mut(bid) {
            Some(cur) => cur.merge(reg.clone()),
            None => {
                ext_state.batches.insert(bid.clone(), reg.clone());
            }
        }
    }
    for (pk, reg) in &incoming.publish_records {
        match ext_state.publish_records.get_mut(pk) {
            Some(cur) => cur.merge(reg.clone()),
            None => {
                ext_state.publish_records.insert(pk.clone(), reg.clone());
            }
        }
    }
    for (pk, reg) in &incoming.publish_retracts {
        match ext_state.publish_retracts.get_mut(pk) {
            Some(cur) => cur.merge(reg.clone()),
            None => {
                ext_state.publish_retracts.insert(pk.clone(), reg.clone());
            }
        }
    }
    for (bid, ts) in &incoming.batch_max_ts {
        match ext_state.batch_max_ts.get_mut(bid) {
            Some(cur) if ts > cur => *cur = ts.clone(),
            Some(_) => {}
            None => {
                ext_state.batch_max_ts.insert(bid.clone(), ts.clone());
            }
        }
    }
    let prev_local_covered = ext_state.covered_watermarks.clone();
    for (act, ts) in &incoming.covered_watermarks {
        match ext_state.covered_watermarks.get_mut(act) {
            Some(cur) if ts > cur => *cur = ts.clone(),
            Some(_) => {}
            None => {
                ext_state.covered_watermarks.insert(act.clone(), ts.clone());
            }
        }
    }
    let ext_json = serde_json::to_string(&CatalogStateExt::from_state(&ext_state))?;
    conn.execute(
        "INSERT OR REPLACE INTO catalog_meta (key, value) VALUES ('state_ext_v1', ?1)",
        [ext_json.as_str()],
    )?;

    for (actor, ts) in &incoming.actor_watermarks {
        upsert_watermark_tx(conn, actor, ts)?;
    }

    {
        let mut stmt =
            conn.prepare_cached("SELECT alias_crdt_json FROM asset_aliases WHERE from_id = ?1")?;
        for (from_key, other_reg) in &incoming.aliases {
            let mut merged = other_reg.clone();
            if let Some(json) = stmt
                .query_row([from_key.as_asset_id().to_hex()], |r| r.get::<_, String>(0))
                .optional()?
            {
                let mut cur: LwwRegister<AssetAlias> = serde_json::from_str(&json)?;
                cur.merge(other_reg.clone());
                merged = cur;
            }
            upsert_alias_tx(conn, *from_key, &merged)?;
        }
    }

    {
        let mut stmt = conn.prepare_cached(
            "SELECT suggestion_crdt_json FROM link_suggestions WHERE suggestion_id = ?1",
        )?;
        for (sid, other_ls) in &incoming.link_suggestions {
            let mut merged = other_ls.clone();
            if let Some(json) = stmt
                .query_row([sid.as_str()], |r| r.get::<_, String>(0))
                .optional()?
            {
                let mut cur: LinkSuggestionCrdt = serde_json::from_str(&json)?;
                cur.merge(other_ls);
                merged = cur;
            }
            upsert_link_suggestion_tx(conn, sid, &merged)?;
        }
    }

    let mut dirty_assets: BTreeSet<AssetKey> = incoming.assets.keys().copied().collect();
    collect_person_dirty_assets_tx(
        conn,
        &ext_state,
        &merge_dirty_person_ids,
        &merge_dirty_cluster_ids,
        &mut dirty_assets,
    )?;
    if !incoming.locations.is_empty() {
        let mut loc_stmt = conn.prepare_cached(
            "SELECT location_crdt_json FROM location_defs WHERE location_id = ?1",
        )?;
        let mut rep_asset_stmt = conn.prepare_cached(
            "SELECT DISTINCT asset_id FROM asset_replicas WHERE location_id = ?1",
        )?;
        for (lid, other_loc) in &incoming.locations {
            let mut prev_sig = None;
            let mut merged = other_loc.clone();
            if let Some(json) = loc_stmt
                .query_row([lid.as_str()], |r| r.get::<_, String>(0))
                .optional()?
            {
                let mut cur: LocationDefCrdt = serde_json::from_str(&json)?;
                prev_sig = location_def_projection_sig(&cur, lid);
                cur.merge(other_loc);
                merged = cur;
            }
            let new_sig = location_def_projection_sig(&merged, lid);
            upsert_location_def_tx(conn, lid, &merged)?;
            if prev_sig != new_sig {
                for r in rep_asset_stmt.query_map([lid.as_str()], |r| r.get::<_, String>(0))? {
                    dirty_assets.insert(AssetKey::from_hex(&r?)?);
                }
            }
        }
    }
    if !incoming.workspace_docs.is_empty() {
        let mut wd_stmt = conn.prepare_cached(
            "SELECT doc_crdt_json FROM workspace_docs WHERE namespace = ?1 AND doc_id = ?2",
        )?;
        for (wk, other_wd) in &incoming.workspace_docs {
            let mut merged = other_wd.clone();
            if let Some(json) = wd_stmt
                .query_row(params![wk.namespace, wk.doc_id], |r| r.get::<_, String>(0))
                .optional()?
            {
                let mut cur: WorkspaceDocCrdt = serde_json::from_str(&json)?;
                cur.merge(other_wd);
                merged = cur;
            }
            upsert_workspace_doc_tx(conn, wk, &merged)?;
        }
    }
    let loc_defs = load_location_defs_tx(conn)?;
    {
        let mut col_stmt = conn.prepare_cached(
            "SELECT collection_crdt_json FROM collections WHERE collection_id = ?1",
        )?;
        let mut members_stmt = conn.prepare_cached(
            "SELECT DISTINCT asset_id FROM collection_items WHERE collection_id = ?1",
        )?;
        for (cid, other_cc) in &incoming.collections {
            for r in members_stmt.query_map([cid.as_str()], |r| r.get::<_, String>(0))? {
                dirty_assets.insert(AssetKey::from_hex(&r?)?);
            }
            let mut merged = other_cc.clone();
            if let Some(json) = col_stmt
                .query_row([cid.as_str()], |r| r.get::<_, String>(0))
                .optional()?
            {
                let mut cur: CollectionCrdt = serde_json::from_str(&json)?;
                cur.merge(other_cc);
                merged = cur;
            }
            upsert_single_collection_tx(conn, cid, &merged)?;
            if let Some(col) = merged.resolve(cid.clone())
                && let CollectionKind::Static { items } = col.kind
            {
                for vref in items {
                    dirty_assets.insert(AssetKey(vref.asset_id));
                }
            }
        }
    }

    // Load merged aliases BEFORE merging assets so pre-promotion local assets align with
    // compacted post-promotion incoming assets without resurrecting pruned heads.
    let mut all_aliases: BTreeMap<AssetKey, LwwRegister<AssetAlias>> = BTreeMap::new();
    {
        let mut stmt = conn.prepare("SELECT from_id, alias_crdt_json FROM asset_aliases")?;
        for row in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
            let (from_hex, json) = row?;
            let key = AssetKey::from_hex(&from_hex)?;
            let reg: LwwRegister<AssetAlias> = serde_json::from_str(&json)?;
            all_aliases.insert(key, reg);
        }
    }
    let mut alias_state = CatalogState::new(&incoming.catalog_id)?;
    alias_state.aliases = all_aliases;
    if !alias_state.aliases.is_empty() {
        let mut affected_pairs: Vec<(AssetId, AssetId, HlcTimestamp)> = Vec::new();
        for reg in alias_state.aliases.values() {
            let from_id = reg.value.from_id;
            let to_id = alias_state.resolve_alias_id(reg.value.to_id);
            if from_id == to_id {
                continue;
            }
            let from_hex = from_id.to_hex();
            let has_asset: bool = conn
                .query_row(
                    "SELECT 1 FROM assets WHERE asset_id = ?1",
                    [&from_hex],
                    |_| Ok(true),
                )
                .optional()?
                .unwrap_or(false);
            let has_col_item: bool = conn
                .query_row(
                    "SELECT 1 FROM collection_items WHERE asset_id = ?1 LIMIT 1",
                    [&from_hex],
                    |_| Ok(true),
                )
                .optional()?
                .unwrap_or(false);
            let like_pat = format!("%{from_hex}%");
            let has_col_json: bool = conn
                .query_row(
                    "SELECT 1 FROM collections WHERE collection_crdt_json LIKE ?1 LIMIT 1",
                    [&like_pat],
                    |_| Ok(true),
                )
                .optional()?
                .unwrap_or(false);
            let has_ls: bool = conn
                .query_row(
                    "SELECT 1 FROM link_suggestions WHERE suggestion_crdt_json LIKE ?1 LIMIT 1",
                    [&like_pat],
                    |_| Ok(true),
                )
                .optional()?
                .unwrap_or(false);
            let has_pub = ext_state
                .publish_records
                .keys()
                .any(|k| k.asset_id == from_id)
                || ext_state
                    .publish_retracts
                    .keys()
                    .any(|k| k.asset_id == from_id);
            if has_asset
                || has_col_item
                || has_col_json
                || has_ls
                || has_pub
                || incoming.assets.contains_key(&AssetKey(from_id))
            {
                affected_pairs.push((from_id, to_id, reg.ts.clone()));
            }
        }
        if !affected_pairs.is_empty() {
            let mut touched_assets: HashSet<AssetId> = HashSet::new();
            let mut touched_cols: BTreeSet<CollectionId> = BTreeSet::new();
            let mut touched_ls: BTreeSet<String> = BTreeSet::new();
            for &(from_id, to_id, _) in &affected_pairs {
                touched_assets.insert(from_id);
                touched_assets.insert(to_id);
                let from_hex = from_id.to_hex();
                let like_pat = format!("%{from_hex}%");
                let mut s1 = conn.prepare_cached(
                    "SELECT DISTINCT collection_id FROM collection_items WHERE asset_id = ?1",
                )?;
                for r in s1.query_map([&from_hex], |r| r.get::<_, String>(0))? {
                    touched_cols.insert(CollectionId::parse(&r?)?);
                }
                let mut s2 = conn.prepare_cached(
                    "SELECT collection_id FROM collections WHERE collection_crdt_json LIKE ?1",
                )?;
                for r in s2.query_map([&like_pat], |r| r.get::<_, String>(0))? {
                    touched_cols.insert(CollectionId::parse(&r?)?);
                }
                let mut s3 = conn.prepare_cached(
                    "SELECT suggestion_id FROM link_suggestions WHERE suggestion_crdt_json LIKE ?1",
                )?;
                for r in s3.query_map([&like_pat], |r| r.get::<_, String>(0))? {
                    touched_ls.insert(r?);
                }
            }
            {
                let mut a_stmt =
                    conn.prepare_cached("SELECT asset_crdt_json FROM assets WHERE asset_id = ?1")?;
                for &aid in &touched_assets {
                    if let Some(json) = a_stmt
                        .query_row([aid.to_hex()], |r| r.get::<_, String>(0))
                        .optional()?
                    {
                        alias_state
                            .assets
                            .insert(AssetKey(aid), serde_json::from_str(&json)?);
                    }
                }
            }
            {
                let mut c_stmt = conn.prepare_cached(
                    "SELECT collection_crdt_json FROM collections WHERE collection_id = ?1",
                )?;
                for cid in &touched_cols {
                    if let Some(json) = c_stmt
                        .query_row([cid.as_str()], |r| r.get::<_, String>(0))
                        .optional()?
                    {
                        alias_state
                            .collections
                            .insert(cid.clone(), serde_json::from_str(&json)?);
                    }
                }
            }
            {
                let mut l_stmt = conn.prepare_cached(
                    "SELECT suggestion_crdt_json FROM link_suggestions WHERE suggestion_id = ?1",
                )?;
                for sid in &touched_ls {
                    if let Some(json) = l_stmt
                        .query_row([sid.as_str()], |r| r.get::<_, String>(0))
                        .optional()?
                    {
                        alias_state
                            .link_suggestions
                            .insert(sid.clone(), serde_json::from_str(&json)?);
                    }
                }
            }
            alias_state.publish_records = ext_state.publish_records.clone();
            alias_state.publish_retracts = ext_state.publish_retracts.clone();
            for (from_id, to_id, ts) in &affected_pairs {
                alias_state.migrate_alias_in_place(*from_id, *to_id, ts);
            }
            for (from_id, _, _) in &affected_pairs {
                let fh = from_id.to_hex();
                if let Some(rid) = conn
                    .prepare_cached("SELECT rowid FROM assets WHERE asset_id = ?1")?
                    .query_row([&fh], |r| r.get::<_, i64>(0))
                    .optional()?
                {
                    conn.prepare_cached("DELETE FROM catalog_fts WHERE rowid = ?1")?
                        .execute([rid])?;
                }
                conn.prepare_cached("DELETE FROM locations WHERE asset_id = ?1")?
                    .execute([&fh])?;
                conn.prepare_cached("DELETE FROM asset_replicas WHERE asset_id = ?1")?
                    .execute([&fh])?;
                conn.prepare_cached("DELETE FROM tags WHERE asset_id = ?1")?
                    .execute([&fh])?;
                conn.prepare_cached("DELETE FROM typed_tags WHERE asset_id = ?1")?
                    .execute([&fh])?;
                conn.prepare_cached("DELETE FROM variants WHERE asset_id = ?1")?
                    .execute([&fh])?;
                conn.prepare_cached("DELETE FROM assets WHERE asset_id = ?1")?
                    .execute([&fh])?;
            }
            for (cid, cc) in &alias_state.collections {
                upsert_single_collection_tx(conn, cid, cc)?;
            }
            for (sid, ls) in &alias_state.link_suggestions {
                upsert_link_suggestion_tx(conn, sid, ls)?;
            }
            for (&akey, ac) in &alias_state.assets {
                let cols = load_asset_collections_sqlite(conn, &akey.as_asset_id().to_hex())?;
                upsert_single_asset_tx(conn, &ext_state, akey, ac, &cols, &loc_defs)?;
            }
            ext_state.publish_records = std::mem::take(&mut alias_state.publish_records);
            ext_state.publish_retracts = std::mem::take(&mut alias_state.publish_retracts);
            let rewritten_ext = serde_json::to_string(&CatalogStateExt::from_state(&ext_state))?;
            conn.execute(
                "INSERT OR REPLACE INTO catalog_meta (key, value) VALUES ('state_ext_v1', ?1)",
                [rewritten_ext.as_str()],
            )?;
        }
    }

    {
        let mut incoming_by_canon: BTreeMap<AssetKey, AssetCrdt> = BTreeMap::new();
        let mut all_dirty: BTreeSet<AssetKey> = BTreeSet::new();
        for key in dirty_assets {
            let canon = AssetKey(alias_state.resolve_alias_id(key.as_asset_id()));
            all_dirty.insert(canon);
            if let Some(inc) = incoming.assets.get(&key) {
                match incoming_by_canon.get_mut(&canon) {
                    Some(cur) => cur.merge(inc),
                    None => {
                        incoming_by_canon.insert(canon, inc.clone());
                    }
                }
            }
        }
        let mut asset_stmt =
            conn.prepare_cached("SELECT asset_crdt_json FROM assets WHERE asset_id = ?1")?;
        for key in all_dirty {
            let aid_hex = key.as_asset_id().to_hex();
            let existing: Option<AssetCrdt> = asset_stmt
                .query_row([&aid_hex], |r| r.get::<_, String>(0))
                .optional()?
                .map(|j| serde_json::from_str(&j))
                .transpose()?;
            let merged = match (existing, incoming_by_canon.get(&key)) {
                (Some(mut cur), Some(inc)) => {
                    cur.merge_with_watermarks(
                        inc,
                        &prev_local_covered,
                        &incoming.covered_watermarks,
                    );
                    cur
                }
                (Some(mut cur), None) => {
                    if !incoming.covered_watermarks.is_empty() {
                        cur.merge_with_watermarks(
                            &AssetCrdt::default(),
                            &prev_local_covered,
                            &incoming.covered_watermarks,
                        );
                    }
                    cur
                }
                (None, Some(inc)) => {
                    let mut cur = AssetCrdt::default();
                    cur.merge_with_watermarks(
                        inc,
                        &prev_local_covered,
                        &incoming.covered_watermarks,
                    );
                    cur
                }
                (None, None) => continue,
            };
            let cols = load_asset_collections_sqlite(conn, &aid_hex)?;
            upsert_single_asset_tx(conn, &ext_state, key, &merged, &cols, &loc_defs)?;
        }
    }

    Ok(())
}

fn write_state_to_tx(conn: &Connection, state: &CatalogState) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO catalog_meta (key, value) VALUES ('catalog_id', ?1)",
        [state.catalog_id.as_str()],
    )?;
    let ext = CatalogStateExt::from_state(state);
    let ext_json = serde_json::to_string(&ext)?;
    conn.execute(
        "INSERT OR REPLACE INTO catalog_meta (key, value) VALUES ('state_ext_v1', ?1)",
        [ext_json.as_str()],
    )?;

    conn.execute("DELETE FROM catalog_fts", [])?;
    conn.execute("DELETE FROM collection_items", [])?;
    conn.execute("DELETE FROM collections", [])?;
    conn.execute("DELETE FROM variants", [])?;
    conn.execute("DELETE FROM typed_tags", [])?;
    conn.execute("DELETE FROM tags", [])?;
    conn.execute("DELETE FROM asset_replicas", [])?;
    conn.execute("DELETE FROM locations", [])?;
    conn.execute("DELETE FROM location_defs", [])?;
    conn.execute("DELETE FROM workspace_docs", [])?;
    conn.execute("DELETE FROM assets", [])?;
    conn.execute("DELETE FROM asset_aliases", [])?;
    conn.execute("DELETE FROM link_suggestions", [])?;
    conn.execute("DELETE FROM actor_watermarks", [])?;

    for (lid, loc_crdt) in &state.locations {
        upsert_location_def_tx(conn, lid, loc_crdt)?;
    }
    for (wk, wd_crdt) in &state.workspace_docs {
        upsert_workspace_doc_tx(conn, wk, wd_crdt)?;
    }
    let loc_defs = state.active_location_defs();

    for (from_key, reg) in &state.aliases {
        upsert_alias_tx(conn, *from_key, reg)?;
    }

    for (sid, ls_crdt) in &state.link_suggestions {
        upsert_link_suggestion_tx(conn, sid, ls_crdt)?;
    }

    for (actor, ts) in &state.actor_watermarks {
        upsert_watermark_tx(conn, actor, ts)?;
    }

    let mut asset_collections: BTreeMap<AssetKey, BTreeSet<String>> = BTreeMap::new();
    for (cid, cc) in &state.collections {
        upsert_single_collection_tx(conn, cid, cc)?;
        if let Some(col) = cc.resolve(cid.clone())
            && let CollectionKind::Static { items } = &col.kind
        {
            for vref in items {
                asset_collections
                    .entry(AssetKey(vref.asset_id))
                    .or_default()
                    .insert(col.name.clone());
            }
        }
    }

    for (key, ac) in &state.assets {
        let col_vec: Vec<String> = asset_collections
            .get(key)
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default();
        upsert_single_asset_tx(conn, state, *key, ac, &col_vec, &loc_defs)?;
    }

    Ok(())
}

/// Builds a safe FTS5 `MATCH` expression from arbitrary user input.
///
/// Returns `Ok(None)` when the input is whitespace-only (match all), or `Ok(Some(None))` when
/// input contains no searchable alphanumeric tokens (should yield empty results).
fn build_fts5_match_expr(raw: &str) -> Option<Option<String>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut terms = Vec::new();
    for part in trimmed.split_whitespace() {
        let stripped = part.trim_matches('"');
        if !stripped.chars().any(char::is_alphanumeric) {
            continue;
        }
        let escaped = stripped.replace('"', "\"\"");
        terms.push(format!("\"{escaped}\"*"));
    }
    if terms.is_empty() {
        Some(None)
    } else {
        Some(Some(terms.join(" ")))
    }
}

fn search_sqlite(conn: &Connection, query: &CatalogSearchQuery) -> Result<Vec<CatalogSearchHit>> {
    let limit = i64::try_from(query.effective_limit()).unwrap_or(200);
    let mut where_clauses = vec!["a.active = 1".to_owned()];
    let mut bind_params: Vec<Value> = Vec::new();

    let match_expr = match build_fts5_match_expr(&query.text) {
        None => None,
        Some(None) => return Ok(Vec::new()),
        Some(Some(expr)) => Some(expr),
    };

    if let Some(ref expr) = match_expr {
        where_clauses.push("catalog_fts MATCH ?".to_owned());
        bind_params.push(Value::Text(expr.clone()));
    }

    if let Some(min_r) = query.min_rating {
        where_clauses.push("a.rating >= ?".to_owned());
        bind_params.push(Value::Integer(i64::from(min_r)));
    }
    if let Some(flag) = query.flag {
        where_clauses.push("a.flag = ?".to_owned());
        bind_params.push(Value::Text(flag.as_str().to_owned()));
    }
    if let Some(ref color) = query.color_label {
        where_clauses
            .push("a.color_label IS NOT NULL AND LOWER(a.color_label) = LOWER(?)".to_owned());
        bind_params.push(Value::Text(color.trim().to_owned()));
    }
    if let Some(ref tag) = query.tag {
        let norm = tag.trim().to_owned();
        where_clauses.push(
            "EXISTS (SELECT 1 FROM tags t WHERE t.asset_id = a.asset_id AND (LOWER(t.tag_path) = LOWER(?) OR (LENGTH(t.tag_path) > LENGTH(?) AND SUBSTR(LOWER(t.tag_path), 1, LENGTH(?) + 1) = LOWER(?) || '|')))".to_owned(),
        );
        bind_params.push(Value::Text(norm.clone()));
        bind_params.push(Value::Text(norm.clone()));
        bind_params.push(Value::Text(norm.clone()));
        bind_params.push(Value::Text(norm));
    }
    if let Some(ref col) = query.collection {
        let norm = col.trim().to_owned();
        where_clauses.push(
            "EXISTS (SELECT 1 FROM collection_items ci JOIN collections c ON c.collection_id = ci.collection_id WHERE ci.asset_id = a.asset_id AND c.active = 1 AND (LOWER(c.name) = LOWER(?) OR c.collection_id = ?))".to_owned(),
        );
        bind_params.push(Value::Text(norm.clone()));
        bind_params.push(Value::Text(norm));
    }

    bind_params.push(Value::Integer(limit));

    let sql = if match_expr.is_some() {
        format!(
            "SELECT a.asset_id, a.filenames_json, a.title, a.description, a.rating, a.flag, a.color_label, a.tags_json, a.collections_json, a.locations_json, a.camera_make, a.camera_model, a.lens, a.capture_time, bm25(catalog_fts) AS rank \
             FROM catalog_fts \
             JOIN assets a ON a.asset_id = catalog_fts.asset_id \
             WHERE {} \
             ORDER BY rank ASC, a.asset_id ASC \
             LIMIT ?",
            where_clauses.join(" AND ")
        )
    } else {
        format!(
            "SELECT a.asset_id, a.filenames_json, a.title, a.description, a.rating, a.flag, a.color_label, a.tags_json, a.collections_json, a.locations_json, a.camera_make, a.camera_model, a.lens, a.capture_time, 0.0 AS rank \
             FROM assets a \
             WHERE {} \
             ORDER BY a.asset_id ASC \
             LIMIT ?",
            where_clauses.join(" AND ")
        )
    };

    read_sqlite_hits(conn, &sql, bind_params)
}

fn load_present_locations_sqlite(conn: &Connection, asset_hex: &str) -> Result<Vec<String>> {
    let mut stmt = conn.prepare_cached(
        "SELECT RTRIM(endpoint_uri, '/') || '/' || rel_path FROM locations WHERE asset_id = ?1 AND present = 1 ORDER BY endpoint_uri ASC, rel_path ASC",
    )?;
    let rows = stmt.query_map([asset_hex], |r| r.get::<_, String>(0))?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

fn read_sqlite_hits(
    conn: &Connection,
    sql: &str,
    bind_params: Vec<Value>,
) -> Result<Vec<CatalogSearchHit>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(rusqlite::params_from_iter(bind_params), |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, Option<String>>(3)?,
            r.get::<_, i64>(4)?,
            r.get::<_, String>(5)?,
            r.get::<_, Option<String>>(6)?,
            r.get::<_, String>(7)?,
            r.get::<_, String>(8)?,
            r.get::<_, String>(9)?,
            r.get::<_, Option<String>>(10)?,
            r.get::<_, Option<String>>(11)?,
            r.get::<_, Option<String>>(12)?,
            r.get::<_, Option<String>>(13)?,
            r.get::<_, f64>(14)?,
        ))
    })?;

    let mut hits = Vec::new();
    for row in rows {
        let (
            aid_hex,
            filenames_json,
            title,
            description,
            rating_i64,
            flag_str,
            color_str,
            tags_json,
            collections_json,
            locations_json,
            camera_make,
            camera_model,
            lens,
            capture_time,
            score,
        ) = row?;
        let asset_id = AssetId::from_hex(&aid_hex)?;
        let filenames: Vec<String> = serde_json::from_str(&filenames_json)?;
        let raw_tags: Vec<String> = serde_json::from_str(&tags_json)?;
        let tags = raw_tags
            .into_iter()
            .map(|t| TagPath::parse(&t))
            .collect::<Result<Vec<_>>>()?;
        let collections: Vec<String> = serde_json::from_str(&collections_json)?;
        let locations: Vec<String> = serde_json::from_str(&locations_json)?;
        let present_locations = load_present_locations_sqlite(conn, &aid_hex)?;
        let rating_i8 = i8::try_from(rating_i64).map_err(|_| {
            CatalogError::Storage(format!("out-of-range rating {rating_i64} in catalog cache"))
        })?;
        let rating = Rating::new(rating_i8)?;
        let flag: Flag = flag_str.parse()?;
        let color_label = color_str.as_deref().map(ColorLabel::parse).transpose()?;

        hits.push(CatalogSearchHit {
            asset_id,
            filenames,
            title,
            description,
            rating,
            flag,
            color_label,
            tags,
            collections,
            locations,
            camera_make,
            camera_model,
            lens,
            capture_time,
            present_locations,
            score,
        });
    }
    Ok(hits)
}

fn sqlite_prov_clause(
    prov: Option<ProvenanceKind>,
    alias: &str,
    params: &mut Vec<Value>,
) -> String {
    match prov {
        None => format!("{alias}.source != 'rejected'"),
        Some(p) => {
            params.push(Value::Text(p.as_str().to_owned()));
            format!("{alias}.source = ?")
        }
    }
}

fn sqlite_num_cmp_sql(op: NumberOp, col: &str, val: f64, params: &mut Vec<Value>) -> String {
    params.push(Value::Real(val));
    match op {
        NumberOp::Lt => format!("{col} < ?"),
        NumberOp::Lte => format!("{col} <= ?"),
        NumberOp::Eq => format!("ABS({col} - ?) <= 1e-9"),
        NumberOp::Neq => format!("ABS({col} - ?) > 1e-9"),
        NumberOp::Gte => format!("{col} >= ?"),
        NumberOp::Gt => format!("{col} > ?"),
    }
}

fn sqlite_int_cmp_sql(op: NumberOp, col: &str, val: i64, params: &mut Vec<Value>) -> String {
    params.push(Value::Integer(val));
    let sym = match op {
        NumberOp::Lt => "<",
        NumberOp::Lte => "<=",
        NumberOp::Eq => "=",
        NumberOp::Neq => "!=",
        NumberOp::Gte => ">=",
        NumberOp::Gt => ">",
    };
    format!("{col} {sym} ?")
}

fn compile_sqlite_pred(pred: &SmartPredicate, params: &mut Vec<Value>) -> Result<String> {
    match pred {
        SmartPredicate::And(items) => {
            if items.is_empty() {
                return Ok("1 = 1".to_owned());
            }
            let mut parts = Vec::with_capacity(items.len());
            for it in items {
                parts.push(compile_sqlite_pred(it, params)?);
            }
            Ok(format!("({})", parts.join(" AND ")))
        }
        SmartPredicate::Or(items) => {
            if items.is_empty() {
                return Ok("0 = 1".to_owned());
            }
            let mut parts = Vec::with_capacity(items.len());
            for it in items {
                parts.push(compile_sqlite_pred(it, params)?);
            }
            Ok(format!("({})", parts.join(" OR ")))
        }
        SmartPredicate::Not(inner) => {
            let sub = compile_sqlite_pred(inner, params)?;
            Ok(format!("(NOT ({sub}))"))
        }
        SmartPredicate::RatingGte(r) => {
            params.push(Value::Integer(i64::from(r.as_i8())));
            Ok("a.rating >= ?".to_owned())
        }
        SmartPredicate::RatingEq(r) => {
            params.push(Value::Integer(i64::from(r.as_i8())));
            Ok("a.rating = ?".to_owned())
        }
        SmartPredicate::FlagIs(f) => {
            params.push(Value::Text(f.as_str().to_owned()));
            Ok("a.flag = ?".to_owned())
        }
        SmartPredicate::ColorLabelIs(c) => {
            params.push(Value::Text(c.canonical_key()));
            Ok("(a.color_label IS NOT NULL AND LOWER(a.color_label) = LOWER(?))".to_owned())
        }
        SmartPredicate::HasTag(tp) => {
            params.push(Value::Text(tp.as_str().to_owned()));
            params.push(Value::Text(tp.as_str().to_owned()));
            Ok("(EXISTS (SELECT 1 FROM tags t WHERE t.asset_id = a.asset_id AND t.tag_path = ?) OR EXISTS (SELECT 1 FROM typed_tags tt WHERE tt.asset_id = a.asset_id AND tt.namespace = 'kw' AND tt.source != 'rejected' AND LOWER(tt.text_val) = LOWER(?)))".to_owned())
        }
        SmartPredicate::TagSubtree(root) => {
            let s = root.as_str().to_owned();
            for _ in 0..8 {
                params.push(Value::Text(s.clone()));
            }
            Ok("(EXISTS (SELECT 1 FROM tags t WHERE t.asset_id = a.asset_id AND (LOWER(t.tag_path) = LOWER(?) OR (LENGTH(t.tag_path) > LENGTH(?) AND SUBSTR(LOWER(t.tag_path), 1, LENGTH(?) + 1) = LOWER(?) || '|'))) OR EXISTS (SELECT 1 FROM typed_tags tt WHERE tt.asset_id = a.asset_id AND tt.namespace = 'kw' AND tt.source != 'rejected' AND (LOWER(tt.text_val) = LOWER(?) OR (LENGTH(tt.text_val) > LENGTH(?) AND SUBSTR(LOWER(tt.text_val), 1, LENGTH(?) + 1) = LOWER(?) || '|'))))".to_owned())
        }
        SmartPredicate::CameraContains(q) => {
            params.push(Value::Text(q.clone()));
            params.push(Value::Text(q.clone()));
            Ok("(INSTR(LOWER(COALESCE(a.camera_make, '')), LOWER(?)) > 0 OR INSTR(LOWER(COALESCE(a.camera_model, '')), LOWER(?)) > 0)".to_owned())
        }
        SmartPredicate::LensContains(q) => {
            params.push(Value::Text(q.clone()));
            Ok("(a.lens IS NOT NULL AND INSTR(LOWER(a.lens), LOWER(?)) > 0)".to_owned())
        }
        SmartPredicate::EndpointPrefix(prefix) => {
            params.push(Value::Text(prefix.clone()));
            Ok("EXISTS (SELECT 1 FROM locations l WHERE l.asset_id = a.asset_id AND INSTR(l.endpoint_uri, ?) = 1)".to_owned())
        }
        SmartPredicate::LocationContains(needle) => {
            params.push(Value::Text(needle.clone()));
            Ok("EXISTS (SELECT 1 FROM locations l WHERE l.asset_id = a.asset_id AND INSTR(LOWER(RTRIM(l.endpoint_uri, '/') || '/' || l.rel_path), LOWER(?)) > 0)".to_owned())
        }
        SmartPredicate::HasPresentLocation(want) => {
            let cond = "(EXISTS (SELECT 1 FROM locations l WHERE l.asset_id = a.asset_id AND l.present = 1) OR EXISTS (SELECT 1 FROM asset_replicas ar LEFT JOIN location_defs ld ON ld.location_id = ar.location_id WHERE ar.asset_id = a.asset_id AND ar.presence IN ('present', 'present_last_scan') AND (ld.location_id IS NULL OR ld.active = 0 OR (ld.trust != '\"dead\"' AND ld.retired = 0))))";
            if *want {
                Ok(cond.to_owned())
            } else {
                Ok(format!("NOT {cond}"))
            }
        }
        SmartPredicate::CopiesCmp { op, count } => {
            let lhs = "(SELECT COUNT(*) FROM (\
                SELECT DISTINCT ar.location_id AS lid \
                FROM asset_replicas ar \
                LEFT JOIN location_defs ld ON ld.location_id = ar.location_id \
                WHERE ar.asset_id = a.asset_id \
                  AND ar.role IN ('original', 'backup_copy') \
                  AND ar.presence IN ('present', 'present_last_scan') \
                  AND (ld.location_id IS NULL OR ld.active = 0 OR (ld.trust != '\"dead\"' AND ld.retired = 0)) \
                UNION \
                SELECT DISTINCT l.endpoint_uri AS lid \
                FROM locations l \
                WHERE l.asset_id = a.asset_id \
                  AND l.present = 1 \
                  AND NOT EXISTS (\
                    SELECT 1 FROM asset_replicas ar2 \
                    JOIN location_defs ld2 ON ld2.location_id = ar2.location_id \
                    WHERE ar2.asset_id = a.asset_id \
                      AND ar2.rel_path = l.rel_path \
                      AND ld2.canonical_uri = l.endpoint_uri\
                  )\
            ))";
            Ok(sqlite_int_cmp_sql(*op, lhs, i64::from(*count), params))
        }
        SmartPredicate::TextQuery(raw) => match build_fts5_match_expr(raw) {
            None => Ok("1 = 1".to_owned()),
            Some(None) => Ok("0 = 1".to_owned()),
            Some(Some(expr)) => {
                params.push(Value::Text(expr));
                Ok("a.asset_id IN (SELECT asset_id FROM catalog_fts WHERE catalog_fts MATCH ?)".to_owned())
            }
        },
        SmartPredicate::NumberCmp {
            key,
            op,
            value,
            provenance,
        } => {
            params.push(Value::Text(key.canonical_key()));
            let prov_sql = sqlite_prov_clause(*provenance, "tt", params);
            let cmp_sql = sqlite_num_cmp_sql(*op, "tt.num_val", *value, params);
            Ok(format!(
                "EXISTS (SELECT 1 FROM typed_tags tt WHERE tt.asset_id = a.asset_id AND tt.key = ? AND tt.kind = 'number' AND {prov_sql} AND {cmp_sql})"
            ))
        }
        SmartPredicate::TimestampCmp {
            key,
            op,
            utc_ms,
            provenance,
        } => {
            params.push(Value::Text(key.canonical_key()));
            let prov_sql = sqlite_prov_clause(*provenance, "tt", params);
            let cmp_sql = sqlite_int_cmp_sql(*op, "tt.ts_ms", *utc_ms, params);
            Ok(format!(
                "EXISTS (SELECT 1 FROM typed_tags tt WHERE tt.asset_id = a.asset_id AND tt.key = ? AND tt.kind = 'timestamp' AND {prov_sql} AND {cmp_sql})"
            ))
        }
        SmartPredicate::TimestampRange {
            key,
            start_utc_ms,
            end_utc_ms,
            end_inclusive,
            provenance,
        } => {
            params.push(Value::Text(key.canonical_key()));
            let prov_sql = sqlite_prov_clause(*provenance, "tt", params);
            let mut bounds = Vec::new();
            if let Some(s) = start_utc_ms {
                params.push(Value::Integer(*s));
                bounds.push("tt.ts_ms >= ?");
            }
            if let Some(e) = end_utc_ms {
                params.push(Value::Integer(*e));
                bounds.push(if *end_inclusive {
                    "tt.ts_ms <= ?"
                } else {
                    "tt.ts_ms < ?"
                });
            }
            let bound_sql = if bounds.is_empty() {
                "1 = 1".to_owned()
            } else {
                bounds.join(" AND ")
            };
            Ok(format!(
                "EXISTS (SELECT 1 FROM typed_tags tt WHERE tt.asset_id = a.asset_id AND tt.key = ? AND tt.kind = 'timestamp' AND {prov_sql} AND {bound_sql})"
            ))
        }
        SmartPredicate::KeywordMatch {
            key,
            mode,
            value,
            provenance,
        } => {
            let key_col_sql = if key.name() == "*" {
                params.push(Value::Text(key.namespace().to_owned()));
                "tt.namespace = ?"
            } else {
                params.push(Value::Text(key.canonical_key()));
                "tt.key = ?"
            };
            let prov_sql = sqlite_prov_clause(*provenance, "tt", params);
            let val_sql = match mode {
                KeywordMatchMode::Exact => {
                    params.push(Value::Text(value.clone()));
                    "LOWER(tt.text_val) = LOWER(?)"
                }
                KeywordMatchMode::Subtree => {
                    params.push(Value::Text(value.clone()));
                    params.push(Value::Text(value.clone()));
                    params.push(Value::Text(value.clone()));
                    params.push(Value::Text(value.clone()));
                    "(LOWER(tt.text_val) = LOWER(?) OR (LENGTH(tt.text_val) > LENGTH(?) AND SUBSTR(LOWER(tt.text_val), 1, LENGTH(?) + 1) = LOWER(?) || '|'))"
                }
                KeywordMatchMode::Contains => {
                    params.push(Value::Text(value.clone()));
                    "INSTR(LOWER(tt.text_val), LOWER(?)) > 0"
                }
            };
            Ok(format!(
                "EXISTS (SELECT 1 FROM typed_tags tt WHERE tt.asset_id = a.asset_id AND {key_col_sql} AND tt.kind = 'keyword' AND {prov_sql} AND {val_sql})"
            ))
        }
        SmartPredicate::GeoRadius {
            lat,
            lon,
            radius_meters,
        } => {
            params.push(Value::Real(*lat));
            params.push(Value::Real(*lon));
            params.push(Value::Real(*radius_meters));
            Ok("EXISTS (SELECT 1 FROM typed_tags tt WHERE tt.asset_id = a.asset_id AND tt.kind = 'geo' AND tt.source != 'rejected' AND mudroom_haversine_m(?, ?, tt.lat, tt.lon) <= ?)".to_owned())
        }
        SmartPredicate::PersonMatch { query, provenance } => {
            let q = query.trim();
            if q.eq_ignore_ascii_case("unassigned") {
                let p1 = sqlite_prov_clause(*provenance, "tt", params);
                let p2 = sqlite_prov_clause(*provenance, "tt2", params);
                return Ok(format!(
                    "(EXISTS (SELECT 1 FROM typed_tags tt WHERE tt.asset_id = a.asset_id AND tt.key = 'pass|unnamed_faces' AND tt.kind = 'number' AND {p1} AND tt.num_val > 0.0) OR EXISTS (SELECT 1 FROM typed_tags tt2 WHERE tt2.asset_id = a.asset_id AND tt2.namespace = 'person' AND {p2} AND INSTR(LOWER(SUBSTR(tt2.key, 8)), 'cluster:') = 1))"
                ));
            }
            let prov_sql = sqlite_prov_clause(*provenance, "tt", params);
            if q == "*" {
                return Ok(format!(
                    "EXISTS (SELECT 1 FROM typed_tags tt WHERE tt.asset_id = a.asset_id AND tt.namespace = 'person' AND {prov_sql} AND INSTR(LOWER(SUBSTR(tt.key, 8)), 'cluster:') != 1)"
                ));
            }
            params.push(Value::Text(q.to_owned()));
            params.push(Value::Text(q.to_owned()));
            Ok(format!(
                "EXISTS (SELECT 1 FROM typed_tags tt WHERE tt.asset_id = a.asset_id AND tt.namespace = 'person' AND {prov_sql} AND (LOWER(SUBSTR(tt.key, 8)) = LOWER(?) OR (tt.text_val IS NOT NULL AND LOWER(tt.text_val) = LOWER(?))))"
            ))
        }
        SmartPredicate::ProvenanceFilter {
            namespace,
            source,
            min_confidence,
            max_confidence,
            min_inclusive,
            max_inclusive,
        } => {
            let mut conds = vec!["tt.asset_id = a.asset_id".to_owned()];
            if let Some(ns) = namespace {
                params.push(Value::Text(ns.clone()));
                conds.push("tt.namespace = ?".to_owned());
            }
            if let Some(src) = source {
                params.push(Value::Text(src.as_str().to_owned()));
                conds.push("tt.source = ?".to_owned());
            } else if min_confidence.is_none() && max_confidence.is_none() {
                conds.push("tt.source != 'rejected'".to_owned());
            }
            if let Some(min_c) = min_confidence {
                params.push(Value::Real(f64::from(*min_c)));
                conds.push(if *min_inclusive {
                    "tt.confidence IS NOT NULL AND tt.confidence >= ?".to_owned()
                } else {
                    "tt.confidence IS NOT NULL AND tt.confidence > ?".to_owned()
                });
            }
            if let Some(max_c) = max_confidence {
                params.push(Value::Real(f64::from(*max_c)));
                conds.push(if *max_inclusive {
                    "tt.confidence IS NOT NULL AND tt.confidence <= ?".to_owned()
                } else {
                    "tt.confidence IS NOT NULL AND tt.confidence < ?".to_owned()
                });
            }
            Ok(format!(
                "EXISTS (SELECT 1 FROM typed_tags tt WHERE {})",
                conds.join(" AND ")
            ))
        }
        SmartPredicate::CollectionMatch(needle) => {
            let q = needle.trim().to_owned();
            params.push(Value::Text(q.clone()));
            params.push(Value::Text(q));
            Ok("EXISTS (SELECT 1 FROM collection_items ci JOIN collections c ON c.collection_id = ci.collection_id WHERE ci.asset_id = a.asset_id AND c.active = 1 AND (LOWER(c.name) = LOWER(?) OR c.collection_id = ?))".to_owned())
        }
        SmartPredicate::HasField(field) => Ok(match field {
            AssetFieldKind::Gps => {
                "EXISTS (SELECT 1 FROM typed_tags tt WHERE tt.asset_id = a.asset_id AND tt.kind = 'geo' AND tt.source != 'rejected')".to_owned()
            }
            AssetFieldKind::Regions => {
                "EXISTS (SELECT 1 FROM typed_tags tt WHERE tt.asset_id = a.asset_id AND tt.source != 'rejected' AND (tt.namespace IN ('region', 'person') OR (tt.key = 'pass|face_count' AND tt.num_val > 0.0)))".to_owned()
            }
            AssetFieldKind::Title => "(a.title IS NOT NULL AND TRIM(a.title) != '')".to_owned(),
            AssetFieldKind::Description => {
                "(a.description IS NOT NULL AND TRIM(a.description) != '')".to_owned()
            }
            AssetFieldKind::Tags => {
                "(EXISTS (SELECT 1 FROM tags t WHERE t.asset_id = a.asset_id) OR EXISTS (SELECT 1 FROM typed_tags tt WHERE tt.asset_id = a.asset_id AND tt.source IN ('human', 'auto')))".to_owned()
            }
            AssetFieldKind::CaptureTime => {
                "(a.capture_time IS NOT NULL OR EXISTS (SELECT 1 FROM typed_tags tt WHERE tt.asset_id = a.asset_id AND tt.key = 'time|captured' AND tt.source != 'rejected'))".to_owned()
            }
            AssetFieldKind::Camera => {
                "(a.camera_make IS NOT NULL OR a.camera_model IS NOT NULL)".to_owned()
            }
            AssetFieldKind::Lens => "a.lens IS NOT NULL".to_owned(),
            AssetFieldKind::ColorLabel => "a.color_label IS NOT NULL".to_owned(),
            AssetFieldKind::Location => {
                "(EXISTS (SELECT 1 FROM locations l WHERE l.asset_id = a.asset_id) OR EXISTS (SELECT 1 FROM asset_replicas ar WHERE ar.asset_id = a.asset_id AND ar.presence != 'dead'))".to_owned()
            }
            AssetFieldKind::PresentLocation => {
                "(EXISTS (SELECT 1 FROM locations l WHERE l.asset_id = a.asset_id AND l.present = 1) OR EXISTS (SELECT 1 FROM asset_replicas ar LEFT JOIN location_defs ld ON ld.location_id = ar.location_id WHERE ar.asset_id = a.asset_id AND ar.presence IN ('present', 'present_last_scan') AND (ld.location_id IS NULL OR ld.active = 0 OR (ld.trust != '\"dead\"' AND ld.retired = 0))))".to_owned()
            }
            AssetFieldKind::Named(k) => {
                params.push(Value::Text(k.canonical_key()));
                "EXISTS (SELECT 1 FROM typed_tags tt WHERE tt.asset_id = a.asset_id AND tt.key = ? AND tt.source != 'rejected')".to_owned()
            }
        }),
    }
}

fn collect_positive_fts_expr(pred: &SmartPredicate) -> Option<String> {
    match pred {
        SmartPredicate::TextQuery(raw) => match build_fts5_match_expr(raw) {
            Some(Some(expr)) => Some(expr),
            _ => None,
        },
        SmartPredicate::And(items) => {
            let parts: Vec<String> = items.iter().filter_map(collect_positive_fts_expr).collect();
            if parts.is_empty() {
                None
            } else {
                Some(parts.join(" "))
            }
        }
        _ => None,
    }
}

/// Builds the SQLite query string and bound values for [`CatalogPredicateQuery`].
pub fn build_sqlite_predicate_sql(query: &CatalogPredicateQuery) -> Result<(String, Vec<Value>)> {
    if let Some(ref pred) = query.predicate {
        pred.validate()?;
    }
    let mut params: Vec<Value> = Vec::new();
    let fts_join = if query.sort == SearchSort::Relevance
        && let Some(ref pred) = query.predicate
        && let Some(fts_expr) = collect_positive_fts_expr(pred)
    {
        params.push(Value::Text(fts_expr));
        Some(
            "LEFT JOIN (SELECT asset_id, bm25(catalog_fts) AS rank FROM catalog_fts WHERE catalog_fts MATCH ?) fts ON fts.asset_id = a.asset_id",
        )
    } else {
        None
    };

    let pred_sql = match &query.predicate {
        Some(pred) => compile_sqlite_pred(pred, &mut params)?,
        None => "1 = 1".to_owned(),
    };

    let cap_join = if query.sort == SearchSort::Captured {
        " LEFT JOIN typed_tags tc ON tc.asset_id = a.asset_id AND tc.key = 'time|captured' AND tc.kind = 'timestamp' AND tc.source != 'rejected'"
    } else {
        ""
    };
    let fts_join_sql = fts_join.map_or_else(String::new, |j| format!(" {j}"));
    let rank_col = if fts_join.is_some() {
        "COALESCE(fts.rank, 0.0)"
    } else {
        "0.0"
    };
    let order_sql = match (query.sort, query.desc) {
        (SearchSort::Relevance, false) => "rank ASC, a.asset_id ASC",
        (SearchSort::Relevance, true) => "rank DESC, a.asset_id DESC",
        (SearchSort::Rating, false) => "a.rating ASC, a.asset_id ASC",
        (SearchSort::Rating, true) => "a.rating DESC, a.asset_id ASC",
        (SearchSort::Captured, false) => "(tc.ts_ms IS NULL) ASC, tc.ts_ms ASC, a.asset_id ASC",
        (SearchSort::Captured, true) => "(tc.ts_ms IS NULL) ASC, tc.ts_ms DESC, a.asset_id ASC",
        (SearchSort::Id, false) => "a.asset_id ASC",
        (SearchSort::Id, true) => "a.asset_id DESC",
    };

    let limit = i64::try_from(query.effective_limit()).unwrap_or(200);
    let offset = i64::try_from(query.offset).unwrap_or(i64::MAX);
    params.push(Value::Integer(limit));
    params.push(Value::Integer(offset));

    let sql = format!(
        "SELECT a.asset_id, a.filenames_json, a.title, a.description, a.rating, a.flag, a.color_label, a.tags_json, a.collections_json, a.locations_json, a.camera_make, a.camera_model, a.lens, a.capture_time, {rank_col} AS rank \
         FROM assets a{fts_join_sql}{cap_join} \
         WHERE a.active = 1 AND ({pred_sql}) \
         ORDER BY {order_sql} \
         LIMIT ? OFFSET ?"
    );
    Ok((sql, params))
}

/// Builds the SQLite query string and human-readable parameter strings for `--explain`.
pub fn explain_sqlite_predicate_sql(
    query: &CatalogPredicateQuery,
) -> Result<(String, Vec<String>)> {
    let (sql, params) = build_sqlite_predicate_sql(query)?;
    let formatted = params
        .iter()
        .map(|v| match v {
            Value::Null => "NULL".to_owned(),
            Value::Integer(i) => i.to_string(),
            Value::Real(f) => f.to_string(),
            Value::Text(s) => format!("{s:?}"),
            Value::Blob(b) => format!("<blob {} bytes>", b.len()),
        })
        .collect();
    Ok((sql, formatted))
}

fn search_sqlite_predicate(
    conn: &Connection,
    query: &CatalogPredicateQuery,
) -> Result<Vec<CatalogSearchHit>> {
    let (sql, params) = build_sqlite_predicate_sql(query)?;
    read_sqlite_hits(conn, &sql, params)
}

/// Evaluates [`CatalogSearchQuery`] directly against an in-memory [`CatalogState`] (used by Transport hubs & parity verification).
pub fn search_catalog_state(
    state: &CatalogState,
    query: &CatalogSearchQuery,
) -> Result<Vec<CatalogSearchHit>> {
    let mut asset_cols: BTreeMap<AssetKey, Vec<String>> = BTreeMap::new();
    for col in state.active_collections() {
        if let CollectionKind::Static { items } = col.kind {
            for item in items {
                let entry = asset_cols.entry(AssetKey(item.asset_id)).or_default();
                if !entry.contains(&col.name) {
                    entry.push(col.name.clone());
                }
            }
        }
    }

    let tokens = match tokenize_search_text(&query.text) {
        None => Vec::new(),
        Some(v) if v.is_empty() => return Ok(Vec::new()),
        Some(v) => v,
    };

    let mut hits = Vec::new();
    for asset in state.active_assets() {
        if let Some(min_r) = query.min_rating
            && asset.metadata.rating.as_i8() < min_r
        {
            continue;
        }
        if let Some(flag) = query.flag
            && asset.metadata.flag != flag
        {
            continue;
        }
        if let Some(ref want_color) = query.color_label {
            let ok = asset
                .metadata
                .color_label
                .as_ref()
                .is_some_and(|c| c.as_str().eq_ignore_ascii_case(want_color.trim()));
            if !ok {
                continue;
            }
        }
        if let Some(ref want_tag) = query.tag {
            let needle = want_tag.trim().to_ascii_lowercase();
            let prefix = format!("{needle}|");
            let ok = asset.metadata.tags.iter().any(|t| {
                let low = t.as_str().to_ascii_lowercase();
                low == needle || low.starts_with(&prefix)
            });
            if !ok {
                continue;
            }
        }

        let cols = asset_cols
            .get(&AssetKey(asset.id))
            .cloned()
            .unwrap_or_default();
        if let Some(ref want_col) = query.collection {
            let needle = want_col.trim();
            let col_id_match = state
                .active_collections()
                .into_iter()
                .any(|c| {
                    (c.id.as_str() == needle || c.name.eq_ignore_ascii_case(needle))
                        && matches!(&c.kind, CollectionKind::Static { items } if items.iter().any(|it| it.asset_id == asset.id))
                });
            if !col_id_match && !cols.iter().any(|c| c.eq_ignore_ascii_case(needle)) {
                continue;
            }
        }

        let rows = project_asset_typed_tags(&asset);
        if !tokens.is_empty() {
            let haystack = build_asset_search_haystack(&asset, &rows, &cols);
            if !tokens.iter().all(|tok| haystack.contains(tok)) {
                continue;
            }
        }

        hits.push(build_state_hit(&asset, cols));
        if hits.len() >= query.effective_limit() {
            break;
        }
    }

    Ok(hits)
}

fn build_state_hit(asset: &Asset, collections: Vec<String>) -> CatalogSearchHit {
    let mut filenames_set = BTreeSet::new();
    let mut locations = Vec::new();
    let mut present_locations = Vec::new();
    for rep in &asset.replicas {
        let rel = rep.rel_path.as_str();
        if let Some(fname) = rel.rsplit('/').next().filter(|s| !s.is_empty()) {
            filenames_set.insert(fname.to_owned());
        }
        filenames_set.insert(rel.to_owned());
    }
    for loc in &asset.locations {
        let rel = loc.rel_path.as_str();
        if let Some(fname) = rel.rsplit('/').next().filter(|s| !s.is_empty()) {
            filenames_set.insert(fname.to_owned());
        }
        filenames_set.insert(rel.to_owned());
        let full = format!(
            "{}/{}",
            loc.endpoint_uri.as_str().trim_end_matches('/'),
            rel
        );
        if loc.present {
            present_locations.push(full.clone());
        }
        locations.push(full);
    }
    present_locations.sort();
    let filenames: Vec<String> = filenames_set.into_iter().collect();

    CatalogSearchHit {
        asset_id: asset.id,
        filenames,
        title: asset.metadata.title.clone(),
        description: asset.metadata.description.clone(),
        rating: asset.metadata.rating,
        flag: asset.metadata.flag,
        color_label: asset.metadata.color_label.clone(),
        tags: asset.metadata.tags.iter().cloned().collect(),
        collections,
        locations,
        camera_make: asset.metadata.camera_make.clone(),
        camera_model: asset.metadata.camera_model.clone(),
        lens: asset.metadata.lens.clone(),
        capture_time: asset.metadata.capture_time.clone(),
        present_locations,
        score: 0.0,
    }
}

fn asset_capture_ts_ms(asset: &Asset, rows: &[crate::model::ProjectedTypedTag]) -> Option<i64> {
    rows.iter()
        .find(|r| r.source.is_active() && r.key.canonical_key() == "time|captured")
        .and_then(|r| match r.value {
            TagValue::Timestamp { utc_ms, .. } => Some(utc_ms),
            _ => None,
        })
        .or_else(|| {
            asset
                .metadata
                .capture_time
                .as_deref()
                .and_then(parse_timestamp_utc_ms)
        })
}

/// Evaluates [`CatalogPredicateQuery`] directly against an in-memory [`CatalogState`]
/// with identical filtering, sorting, and pagination to SQLite.
pub fn search_catalog_state_with_predicate(
    state: &CatalogState,
    query: &CatalogPredicateQuery,
) -> Result<Vec<CatalogSearchHit>> {
    if let Some(ref pred) = query.predicate {
        pred.validate()?;
    }

    let mut asset_col_names: BTreeMap<AssetKey, Vec<String>> = BTreeMap::new();
    let mut asset_col_ids: BTreeMap<AssetKey, Vec<CollectionId>> = BTreeMap::new();
    for col in state.active_collections() {
        if let CollectionKind::Static { items } = col.kind {
            for item in items {
                let k = AssetKey(item.asset_id);
                let names = asset_col_names.entry(k).or_default();
                if !names.contains(&col.name) {
                    names.push(col.name.clone());
                }
                let ids = asset_col_ids.entry(k).or_default();
                if !ids.contains(&col.id) {
                    ids.push(col.id.clone());
                }
            }
        }
    }

    struct MatchedRow {
        asset: Asset,
        aid_hex: String,
        cap_ts: Option<i64>,
        cols: Vec<String>,
    }

    let loc_defs = state.active_location_defs();
    let mut matched = Vec::new();
    for asset in state.active_assets() {
        let rows = project_asset_typed_tags(&asset);
        let k = AssetKey(asset.id);
        let cols = asset_col_names.get(&k).cloned().unwrap_or_default();
        let col_ids = asset_col_ids.get(&k).cloned().unwrap_or_default();
        if let Some(ref pred) = query.predicate
            && !pred.matches_with_ctx_and_defs(&asset, &rows, &cols, &col_ids, &loc_defs)
        {
            continue;
        }
        let cap_ts = asset_capture_ts_ms(&asset, &rows);
        let aid_hex = asset.id.to_hex();
        matched.push(MatchedRow {
            asset,
            aid_hex,
            cap_ts,
            cols,
        });
    }

    matched.sort_by(|a, b| match (query.sort, query.desc) {
        (SearchSort::Relevance | SearchSort::Id, false) => a.aid_hex.cmp(&b.aid_hex),
        (SearchSort::Relevance | SearchSort::Id, true) => b.aid_hex.cmp(&a.aid_hex),
        (SearchSort::Rating, false) => a
            .asset
            .metadata
            .rating
            .as_i8()
            .cmp(&b.asset.metadata.rating.as_i8())
            .then_with(|| a.aid_hex.cmp(&b.aid_hex)),
        (SearchSort::Rating, true) => b
            .asset
            .metadata
            .rating
            .as_i8()
            .cmp(&a.asset.metadata.rating.as_i8())
            .then_with(|| a.aid_hex.cmp(&b.aid_hex)),
        (SearchSort::Captured, false) => match (a.cap_ts, b.cap_ts) {
            (Some(ta), Some(tb)) => ta.cmp(&tb).then_with(|| a.aid_hex.cmp(&b.aid_hex)),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => a.aid_hex.cmp(&b.aid_hex),
        },
        (SearchSort::Captured, true) => match (a.cap_ts, b.cap_ts) {
            (Some(ta), Some(tb)) => tb.cmp(&ta).then_with(|| a.aid_hex.cmp(&b.aid_hex)),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => a.aid_hex.cmp(&b.aid_hex),
        },
    });

    let hits = matched
        .into_iter()
        .skip(query.offset)
        .take(query.effective_limit())
        .map(|m| build_state_hit(&m.asset, m.cols))
        .collect();
    Ok(hits)
}
