use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Read as _,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

pub use mudroom_core::redact_uri_credentials;
use mudroom_core::{
    AssetId, CloudConfig, CollisionPolicy, EndpointUri, NasConfig, RelPath, TransferError,
    parse_timestamp_utc_ms,
};
use mudroom_io::{
    DestEndpoint, HttpConfig, ListingResult, SourceEndpoint, open_dest_with, open_source_with,
};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, TransactionBehavior, functions::FunctionFlags,
    params, types::Value,
};
use serde::{Deserialize, Serialize};

pub use crate::model::tokenize_search_text;
use crate::{
    crdt::{
        AssetCrdt, CANONICAL_SCHEMA_VERSION, CanonicalCatalogSnapshot, CatalogEvent, CatalogOp,
        CatalogState, CollectionCrdt, DEFAULT_MAX_NDJSON_BYTES, DEFAULT_MAX_SNAPSHOT_BYTES,
        HlcTimestamp, LinkSuggestionCrdt, LwwRegister, PersonCrdt, PublishKey,
        append_actor_event_ndjson, decode_events_ndjson, encode_events_ndjson, read_actor_shards,
        write_actor_shard,
    },
    error::{CatalogError, Result, read_limited_string, write_atomic},
    model::{
        ActorId, Asset, AssetAlias, AssetFieldKind, AssetKey, BatchId, BatchMeta, ClusterId,
        CollectionId, CollectionKind, ColorLabel, DeleteTagMode, Flag, KeywordMatchMode, NumberOp,
        PersonId, ProvenanceKind, PublishRecord, Rating, SmartPredicate, TagCollisionPolicy,
        TagPath, TagTreeNode, TagValue, build_asset_search_haystack, haversine_meters,
        project_asset_typed_tags,
    },
};

const STORE_SCHEMA_VERSION: &str = "3";
const DEFAULT_SEARCH_LIMIT: usize = 200;
const MAX_SEARCH_LIMIT: usize = 10_000;

/// Manifest filename inside a local `.mudroom/catalog/` checkout directory.
pub const CATALOG_MANIFEST_NAME: &str = "manifest.json";
/// Materialized canonical snapshot filename inside a checkout directory.
pub const CATALOG_SNAPSHOT_NAME: &str = "snapshot.mudroom.cat.json";
/// Sharded NDJSON event stream subdirectory name inside a checkout directory.
pub const CATALOG_EVENTS_DIR: &str = "events";
/// Default disposable SQLite `WAL + FTS5` cache filename inside a checkout directory.
pub const CATALOG_CACHE_DB_NAME: &str = "cache.sqlite";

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
            Some(STORE_SCHEMA_VERSION) | Some("1") | Some("2") => {}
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
            Some("1") | Some("2") => {
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let has_cat_id: Option<String> = tx
                    .query_row(
                        "SELECT value FROM catalog_meta WHERE key = 'catalog_id'",
                        [],
                        |r| r.get(0),
                    )
                    .optional()?;
                if has_cat_id.is_some() {
                    let state = load_state_tx(&tx)?;
                    write_state_to_tx(&tx, &state)?;
                }
                tx.execute(
                    "INSERT OR REPLACE INTO catalog_meta (key, value) VALUES ('schema_version', ?1)",
                    [STORE_SCHEMA_VERSION],
                )?;
                tx.commit()?;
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
        insert_events_tx(&tx, events)?;
        write_state_to_tx(&tx, state)?;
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
        let newly_inserted = insert_events_tx(&tx, events)?;
        if newly_inserted.is_empty() {
            tx.commit()?;
            return Ok(0);
        }
        let mut state = load_state_tx(&tx)?;
        state.apply_events(&newly_inserted)?;
        write_state_to_tx(&tx, &state)?;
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
    }
}

fn insert_events_tx(conn: &Connection, events: &[CatalogEvent]) -> Result<Vec<CatalogEvent>> {
    let mut check_stmt = conn.prepare(
        "SELECT event_json FROM catalog_events WHERE actor_id = ?1 AND wall_ms = ?2 AND logical = ?3",
    )?;
    let mut stmt = conn.prepare(
        "INSERT INTO catalog_events (actor_id, wall_ms, logical, op_kind, event_json) VALUES (?1, ?2, ?3, ?4, ?5)",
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
            json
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
    conn.execute("DELETE FROM locations", [])?;
    conn.execute("DELETE FROM assets", [])?;
    conn.execute("DELETE FROM asset_aliases", [])?;
    conn.execute("DELETE FROM link_suggestions", [])?;
    conn.execute("DELETE FROM actor_watermarks", [])?;

    {
        let mut alias_stmt = conn.prepare(
            "INSERT INTO asset_aliases (from_id, to_id, reason, alias_crdt_json) VALUES (?1, ?2, ?3, ?4)",
        )?;
        for (from_key, reg) in &state.aliases {
            let json = serde_json::to_string(reg)?;
            alias_stmt.execute(params![
                from_key.as_asset_id().to_hex(),
                reg.value.to_id.to_hex(),
                reg.value.reason.as_deref(),
                json
            ])?;
        }
    }

    {
        let mut ls_stmt = conn.prepare(
            "INSERT INTO link_suggestions (suggestion_id, target_asset_id, incoming_asset_id, status, confidence, suggestion_crdt_json) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )?;
        for (sid, ls_crdt) in &state.link_suggestions {
            let (target_hex, inc_hex, status_str, conf) = if let Some(resolved) = ls_crdt.resolve()
            {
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
            ls_stmt.execute(params![sid, target_hex, inc_hex, status_str, conf, json])?;
        }
    }

    {
        let mut wm_stmt = conn.prepare(
            "INSERT INTO actor_watermarks (actor_id, wall_ms, logical) VALUES (?1, ?2, ?3)",
        )?;
        for (actor, ts) in &state.actor_watermarks {
            wm_stmt.execute(params![actor.as_str(), ts.wall_ms, i64::from(ts.logical)])?;
        }
    }

    let mut asset_collections: BTreeMap<AssetKey, BTreeSet<String>> = BTreeMap::new();
    {
        let mut col_stmt = conn.prepare(
            "INSERT INTO collections (collection_id, active, name, parent_id, role, sort_order, kind_json, collection_crdt_json) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )?;
        let mut item_stmt = conn.prepare(
            "INSERT OR IGNORE INTO collection_items (collection_id, asset_id, variant_id, position) VALUES (?1, ?2, ?3, ?4)",
        )?;
        for (cid, cc) in &state.collections {
            let crdt_json = serde_json::to_string(cc)?;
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
                    for (pos, vref) in items.iter().enumerate() {
                        item_stmt.execute(params![
                            col.id.as_str(),
                            vref.asset_id.to_hex(),
                            vref.variant_id.as_str(),
                            i64::try_from(pos).unwrap_or(i64::MAX),
                        ])?;
                        asset_collections
                            .entry(AssetKey(vref.asset_id))
                            .or_default()
                            .insert(col.name.clone());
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
        }
    }

    {
        let mut asset_stmt = conn.prepare(
            "INSERT INTO assets (asset_id, active, rating, flag, color_label, title, description, camera_make, camera_model, lens, capture_time, filenames_json, tags_json, collections_json, locations_json, asset_crdt_json) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
        )?;
        let mut loc_stmt = conn.prepare(
            "INSERT INTO locations (asset_id, endpoint_uri, rel_path, present, byte_len, mtime_ns, sidecar_path, sidecar_blake3) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )?;
        let mut tag_stmt = conn.prepare("INSERT INTO tags (asset_id, tag_path) VALUES (?1, ?2)")?;
        let mut typed_tag_stmt = conn.prepare(
            "INSERT INTO typed_tags (asset_id, key, namespace, kind, text_val, num_val, ts_ms, lat, lon, source, confidence) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        )?;
        let mut var_stmt = conn.prepare(
            "INSERT INTO variants (asset_id, variant_id, name, is_master, look_profile_id, variant_json) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )?;
        let mut fts_stmt = conn.prepare(
            "INSERT INTO catalog_fts (asset_id, asset_hex, filenames, title, description, tags, collections, locations, camera_lens) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )?;

        for (key, ac) in &state.assets {
            let aid = key.as_asset_id();
            let aid_hex = aid.to_hex();
            let crdt_json = serde_json::to_string(ac)?;
            if let Some(asset) = ac.resolve(aid) {
                let mut filenames = BTreeSet::new();
                let mut locs = Vec::new();
                for loc in &asset.locations {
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
                                && matches!(
                                    pt.key.namespace(),
                                    "kw" | "person" | "geo" | "semantic"
                                )
                            {
                                fts_extra_tags.push(value.replace('|', " "));
                            }
                            (Some(value.as_str()), None, None, None, None)
                        }
                        TagValue::Number { value, .. } => (None, Some(*value), None, None, None),
                        TagValue::Timestamp { utc_ms, .. } => {
                            (None, None, Some(*utc_ms), None, None)
                        }
                        TagValue::Geo { lat, lon, .. } => {
                            (None, None, None, Some(*lat), Some(*lon))
                        }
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
                let col_vec: Vec<String> = asset_collections
                    .get(&AssetKey(aid))
                    .map(|s| s.iter().cloned().collect())
                    .unwrap_or_default();

                let filenames_json = serde_json::to_string(&filename_vec)?;
                let tags_json = serde_json::to_string(&tag_vec)?;
                let collections_json = serde_json::to_string(&col_vec)?;
                let locations_json = serde_json::to_string(&locs)?;

                asset_stmt.execute(params![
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
                ])?;

                let fts_filenames = filename_vec.join(" ");
                let mut fts_tag_parts: Vec<String> =
                    tag_vec.iter().map(|t| t.replace('|', " ")).collect();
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
                asset_stmt.execute(params![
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
                ])?;
            }
        }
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
            if *want {
                Ok("EXISTS (SELECT 1 FROM locations l WHERE l.asset_id = a.asset_id AND l.present = 1)".to_owned())
            } else {
                Ok("NOT EXISTS (SELECT 1 FROM locations l WHERE l.asset_id = a.asset_id AND l.present = 1)".to_owned())
            }
        }
        SmartPredicate::CopiesCmp { op, count } => {
            let lhs = "(SELECT COUNT(*) FROM locations l WHERE l.asset_id = a.asset_id)";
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
                "EXISTS (SELECT 1 FROM locations l WHERE l.asset_id = a.asset_id)".to_owned()
            }
            AssetFieldKind::PresentLocation => {
                "EXISTS (SELECT 1 FROM locations l WHERE l.asset_id = a.asset_id AND l.present = 1)".to_owned()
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

    let mut matched = Vec::new();
    for asset in state.active_assets() {
        let rows = project_asset_typed_tags(&asset);
        let k = AssetKey(asset.id);
        let cols = asset_col_names.get(&k).cloned().unwrap_or_default();
        let col_ids = asset_col_ids.get(&k).cloned().unwrap_or_default();
        if let Some(ref pred) = query.predicate
            && !pred.matches_with_ctx(&asset, &rows, &cols, &col_ids)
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

/// Explicit online vs. offline field checkout mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckoutMode {
    /// Connected to a remote hub (`file://` SQLite or `mudroom-io` endpoint).
    Online,
    /// Disconnected field checkout queuing changes into `events/<actor>.ndjson`.
    Offline,
}

impl CheckoutMode {
    /// Canonical lowercase mode string.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Online => "online",
            Self::Offline => "offline",
        }
    }
}

/// Persisted checkout metadata (`manifest.json`) inside a `.mudroom/catalog/` directory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogCheckoutManifest {
    /// Manifest schema version (`1`).
    pub schema_version: u32,
    /// Logical catalog ID.
    pub catalog_id: String,
    /// Explicit online or offline mode.
    pub mode: CheckoutMode,
    /// Redacted hub URI (credentials are never persisted on disk).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_uri: Option<String>,
    /// Actor ID for this device/checkout.
    pub actor_id: ActorId,
    /// Highest HLC timestamp per actor confirmed synced with the hub.
    #[serde(default)]
    pub last_synced_watermarks: BTreeMap<ActorId, HlcTimestamp>,
}

/// Summary status returned for a [`CatalogCheckout`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogCheckoutStatus {
    /// Logical catalog ID.
    pub catalog_id: String,
    /// Online or offline mode.
    pub mode: CheckoutMode,
    /// Actor ID of this checkout.
    pub actor_id: ActorId,
    /// Redacted hub URI if bound.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_uri: Option<String>,
    /// Number of un-synced local events in `events/<actor>.ndjson`.
    pub pending_local_events: usize,
    /// Total events stored across local `events/*.ndjson` shards.
    pub total_events: usize,
    /// Active materialized asset count.
    pub assets: usize,
    /// Active materialized collection count.
    pub collections: usize,
    /// Disposable SQLite cache file path.
    pub cache_db_path: PathBuf,
    /// Whether the SQLite cache file currently exists on disk.
    pub cache_present: bool,
}

/// Local field/desktop catalog checkout managing `events/<actor>.ndjson`, `snapshot.mudroom.cat.json`,
/// `manifest.json`, and the disposable SQLite `WAL + FTS5` query cache.
#[derive(Debug, Clone)]
pub struct CatalogCheckout {
    root_dir: PathBuf,
    cache_db_path: PathBuf,
    manifest: CatalogCheckoutManifest,
}

/// Parameters for initializing a [`CatalogCheckout`] directory.
#[derive(Debug, Clone)]
pub struct CheckoutInitOptions {
    /// Optional explicit path for the disposable SQLite `WAL + FTS5` cache file.
    pub cache_db_path: Option<PathBuf>,
    /// Logical catalog ID.
    pub catalog_id: String,
    /// Actor ID for this device/checkout.
    pub actor_id: ActorId,
    /// Online vs. offline mode.
    pub mode: CheckoutMode,
    /// Optional remote hub URI (redacted before persisting).
    pub hub_uri: Option<String>,
    /// True when initial state/events came directly from a hub (marks initial watermarks synced).
    pub seeded_from_hub: bool,
    /// Overwrite an existing checkout manifest and clear stale event shards.
    pub force: bool,
}

impl CatalogCheckout {
    /// Initializes a new checkout directory with `manifest.json`, `snapshot.mudroom.cat.json`,
    /// `events/*.ndjson` shards, and a populated disposable SQLite `WAL + FTS5` cache.
    pub fn init(
        root_dir: impl AsRef<Path>,
        opts: CheckoutInitOptions,
        initial_state: &CatalogState,
        initial_events: &[CatalogEvent],
    ) -> Result<Self> {
        let root = root_dir.as_ref().to_path_buf();
        let manifest_path = root.join(CATALOG_MANIFEST_NAME);
        if manifest_path.exists() && !opts.force {
            return Err(CatalogError::Conflict(format!(
                "refusing to overwrite existing checkout '{}' (pass --force to replace)",
                root.display()
            )));
        }
        let events_dir = root.join(CATALOG_EVENTS_DIR);
        if opts.force && events_dir.is_dir() {
            for entry in fs::read_dir(&events_dir)? {
                let entry = entry?;
                let p = entry.path();
                if p.extension().and_then(|s| s.to_str()) == Some("ndjson") {
                    fs::remove_file(&p)?;
                }
            }
        }
        fs::create_dir_all(&events_dir)?;
        let cache_db_path = opts
            .cache_db_path
            .unwrap_or_else(|| root.join(CATALOG_CACHE_DB_NAME));

        let mut state = initial_state.clone();
        if state.catalog_id.is_empty() {
            state.catalog_id = opts.catalog_id.clone();
        }
        state.apply_events(initial_events)?;
        state.validate()?;

        let last_synced_watermarks = if opts.seeded_from_hub {
            state.actor_watermarks.clone()
        } else {
            BTreeMap::new()
        };

        let manifest = CatalogCheckoutManifest {
            schema_version: CANONICAL_SCHEMA_VERSION,
            catalog_id: state.catalog_id.clone(),
            mode: opts.mode,
            hub_uri: opts.hub_uri.as_deref().map(redact_uri_credentials),
            actor_id: opts.actor_id,
            last_synced_watermarks,
        };

        let mut checkout = Self {
            root_dir: root,
            cache_db_path,
            manifest,
        };
        checkout.write_manifest()?;
        checkout.write_snapshot(&state)?;
        checkout.write_event_shards(initial_events)?;
        let store = SqliteCatalogStore::open(&checkout.cache_db_path)?;
        store.rebuild_from_state_and_events(&state, initial_events)?;
        Ok(checkout)
    }

    /// Opens an existing checkout directory from `manifest.json`.
    pub fn open(root_dir: impl AsRef<Path>, cache_db_override: Option<PathBuf>) -> Result<Self> {
        let root = root_dir.as_ref().to_path_buf();
        let manifest_path = root.join(CATALOG_MANIFEST_NAME);
        if !manifest_path.is_file() {
            return Err(CatalogError::NotFound(format!(
                "missing checkout manifest '{}'",
                manifest_path.display()
            )));
        }
        let raw = read_limited_string(&manifest_path, "checkout manifest", 4 * 1024 * 1024)?;
        let manifest: CatalogCheckoutManifest = serde_json::from_str(&raw)?;
        if manifest.schema_version != CANONICAL_SCHEMA_VERSION {
            return Err(CatalogError::UnsupportedSchemaVersion(
                manifest.schema_version,
            ));
        }
        let cache_db_path = cache_db_override.unwrap_or_else(|| root.join(CATALOG_CACHE_DB_NAME));
        Ok(Self {
            root_dir: root,
            cache_db_path,
            manifest,
        })
    }

    /// Checkout root directory.
    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    /// Path to the disposable SQLite `WAL + FTS5` cache.
    pub fn cache_db_path(&self) -> &Path {
        &self.cache_db_path
    }

    /// Parsed checkout manifest.
    pub fn manifest(&self) -> &CatalogCheckoutManifest {
        &self.manifest
    }

    /// Path to the `events/` shard directory.
    pub fn events_dir(&self) -> PathBuf {
        self.root_dir.join(CATALOG_EVENTS_DIR)
    }

    /// Path to `snapshot.mudroom.cat.json`.
    pub fn snapshot_path(&self) -> PathBuf {
        self.root_dir.join(CATALOG_SNAPSHOT_NAME)
    }

    fn write_manifest(&mut self) -> Result<()> {
        if let Some(ref uri) = self.manifest.hub_uri {
            self.manifest.hub_uri = Some(redact_uri_credentials(uri));
        }
        let json = serde_json::to_string_pretty(&self.manifest)?;
        write_atomic(&self.root_dir.join(CATALOG_MANIFEST_NAME), json.as_bytes())
    }

    fn write_snapshot(&self, state: &CatalogState) -> Result<()> {
        let snap = CanonicalCatalogSnapshot::new(state.clone(), None)?;
        snap.write_to_file(&self.snapshot_path())
    }

    fn write_event_shards(&self, events: &[CatalogEvent]) -> Result<()> {
        let events_dir = self.events_dir();
        fs::create_dir_all(&events_dir)?;
        let mut by_actor: BTreeMap<ActorId, Vec<CatalogEvent>> = BTreeMap::new();
        for ev in events {
            by_actor
                .entry(ev.ts.actor_id.clone())
                .or_default()
                .push(ev.clone());
        }
        for (actor, mut list) in by_actor {
            list.sort_by(|a, b| a.ts.cmp(&b.ts));
            list.dedup_by(|a, b| a.ts == b.ts);
            write_actor_shard(&events_dir, &actor, &list)?;
        }
        Ok(())
    }

    /// Appends a single validated event to `events/<actor>.ndjson` and the local SQLite cache.
    pub fn record_local_event(&self, event: &CatalogEvent) -> Result<()> {
        self.record_local_events(std::slice::from_ref(event))
    }

    /// Appends a batch of local events to the actor's NDJSON shard and updates the SQLite cache.
    pub fn record_local_events(&self, events: &[CatalogEvent]) -> Result<()> {
        if events.is_empty() {
            return Ok(());
        }
        for event in events {
            event.validate()?;
        }
        for event in events {
            let _ = append_actor_event_ndjson(&self.events_dir(), event)?;
        }
        let cache = self.open_or_rebuild_cache()?;
        let _ = cache.append_events(events)?;
        Ok(())
    }

    /// Counts local events across `events/*.ndjson` that have not yet been synced to the hub.
    pub fn pending_local_events(&self) -> Result<usize> {
        let events = read_actor_shards(&self.events_dir())?;
        Ok(events
            .iter()
            .filter(|ev| is_event_newer_than(&ev.ts, &self.manifest.last_synced_watermarks))
            .count())
    }

    /// Reconstructs the canonical [`CatalogState`] and event list from `snapshot.mudroom.cat.json` + `events/*.ndjson`.
    pub fn load_canonical_state(&self) -> Result<(CatalogState, Vec<CatalogEvent>)> {
        let snap_path = self.snapshot_path();
        let mut state = if snap_path.is_file() {
            CanonicalCatalogSnapshot::read_from_file(&snap_path)?.state
        } else {
            CatalogState::new(&self.manifest.catalog_id)?
        };
        let mut events = read_actor_shards(&self.events_dir())?;
        events.sort_by(|a, b| a.ts.cmp(&b.ts));
        state.apply_events(&events)?;
        Ok((state, events))
    }

    /// Reads all HLC-sorted events from `events/*.ndjson`.
    pub fn load_all_events(&self) -> Result<Vec<CatalogEvent>> {
        let mut events = read_actor_shards(&self.events_dir())?;
        events.sort_by(|a, b| a.ts.cmp(&b.ts));
        Ok(events)
    }

    /// Computes deduplicated hierarchical tag-tree rollup counts for this checkout.
    pub fn tag_tree_rollups(&self) -> Result<Vec<TagTreeNode>> {
        let (state, _) = self.load_canonical_state()?;
        Ok(state.tag_tree_rollups())
    }

    /// Atomically renames a tag (and its subtree + matching Smart Collections) and persists events.
    pub fn rename_tag(
        &self,
        now_ms: i64,
        source: &TagPath,
        new_leaf: &str,
        on_collision: TagCollisionPolicy,
    ) -> Result<Vec<CatalogEvent>> {
        let (mut state, _) = self.load_canonical_state()?;
        let mut clock = crate::crdt::HlcClock::new(self.manifest.actor_id.clone(), now_ms);
        if let Some(wm) = state.actor_watermarks.get(&self.manifest.actor_id) {
            clock.receive(now_ms, wm);
        }
        let events = state.rename_tag(&mut clock, now_ms, source, new_leaf, on_collision)?;
        self.record_local_events(&events)?;
        Ok(events)
    }

    /// Atomically reparents a tag subtree under `new_parent` (rejecting cycles) and persists events.
    pub fn reparent_tag(
        &self,
        now_ms: i64,
        source: &TagPath,
        new_parent: Option<&TagPath>,
        on_collision: TagCollisionPolicy,
    ) -> Result<Vec<CatalogEvent>> {
        let (mut state, _) = self.load_canonical_state()?;
        let mut clock = crate::crdt::HlcClock::new(self.manifest.actor_id.clone(), now_ms);
        if let Some(wm) = state.actor_watermarks.get(&self.manifest.actor_id) {
            clock.receive(now_ms, wm);
        }
        let events = state.reparent_tag(&mut clock, now_ms, source, new_parent, on_collision)?;
        self.record_local_events(&events)?;
        Ok(events)
    }

    /// Atomically merges `source` into `target` and persists events.
    pub fn merge_tags(
        &self,
        now_ms: i64,
        source: &TagPath,
        target: &TagPath,
        include_subtree: bool,
    ) -> Result<Vec<CatalogEvent>> {
        let (mut state, _) = self.load_canonical_state()?;
        let mut clock = crate::crdt::HlcClock::new(self.manifest.actor_id.clone(), now_ms);
        if let Some(wm) = state.actor_watermarks.get(&self.manifest.actor_id) {
            clock.receive(now_ms, wm);
        }
        let events = state.merge_tags(&mut clock, now_ms, source, target, include_subtree)?;
        self.record_local_events(&events)?;
        Ok(events)
    }

    /// Atomically deletes a tag node (`ReparentChildren` or `DeleteSubtree`) and persists events.
    pub fn delete_tag(
        &self,
        now_ms: i64,
        target: &TagPath,
        mode: DeleteTagMode,
    ) -> Result<Vec<CatalogEvent>> {
        let (mut state, _) = self.load_canonical_state()?;
        let mut clock = crate::crdt::HlcClock::new(self.manifest.actor_id.clone(), now_ms);
        if let Some(wm) = state.actor_watermarks.get(&self.manifest.actor_id) {
            clock.receive(now_ms, wm);
        }
        let events = state.delete_tag(&mut clock, now_ms, target, mode)?;
        self.record_local_events(&events)?;
        Ok(events)
    }

    /// Opens the local SQLite `WAL + FTS5` cache, transparently rebuilding it if deleted or stale.
    pub fn open_or_rebuild_cache(&self) -> Result<SqliteCatalogStore> {
        if self.cache_db_path.is_file()
            && let Ok(store) = SqliteCatalogStore::open(&self.cache_db_path)
        {
            return Ok(store);
        }
        self.rebuild_cache()
    }

    /// Forces a full rebuild of the disposable SQLite `WAL + FTS5` cache from `snapshot` + `events/*.ndjson`.
    pub fn rebuild_cache(&self) -> Result<SqliteCatalogStore> {
        let (state, events) = self.load_canonical_state()?;
        let store = match SqliteCatalogStore::open(&self.cache_db_path) {
            Ok(s) => s,
            Err(_) => {
                for suffix in ["", "-wal", "-shm"] {
                    let p = PathBuf::from(format!("{}{suffix}", self.cache_db_path.display()));
                    if p.exists() {
                        let _ = fs::remove_file(&p);
                    }
                }
                SqliteCatalogStore::open(&self.cache_db_path)?
            }
        };
        store.rebuild_from_state_and_events(&state, &events)?;
        Ok(store)
    }

    /// Records pushed/pulled events after a successful sync and advances `last_synced_watermarks`
    /// only for events confirmed exchanged with the hub.
    pub fn record_synced(
        &mut self,
        pushed_events: &[CatalogEvent],
        pulled_events: &[CatalogEvent],
        remote_watermarks: &BTreeMap<ActorId, HlcTimestamp>,
    ) -> Result<()> {
        let (mut state, mut all_events) = self.load_canonical_state()?;
        all_events.extend_from_slice(pulled_events);
        all_events.sort_by(|a, b| a.ts.cmp(&b.ts));
        all_events.dedup_by(|a, b| a.ts == b.ts);
        state.apply_events(&all_events)?;

        self.write_event_shards(&all_events)?;
        self.write_snapshot(&state)?;

        let mut bump_watermark =
            |ts: &HlcTimestamp| match self.manifest.last_synced_watermarks.get_mut(&ts.actor_id) {
                Some(cur) if ts > cur => *cur = ts.clone(),
                Some(_) => {}
                None => {
                    self.manifest
                        .last_synced_watermarks
                        .insert(ts.actor_id.clone(), ts.clone());
                }
            };
        for ev in pushed_events {
            bump_watermark(&ev.ts);
        }
        for ev in pulled_events {
            bump_watermark(&ev.ts);
        }
        for ts in remote_watermarks.values() {
            bump_watermark(ts);
        }
        self.write_manifest()?;

        let cache = SqliteCatalogStore::open(&self.cache_db_path)?;
        cache.rebuild_from_state_and_events(&state, &all_events)?;
        Ok(())
    }

    /// Returns a structured status summary for this checkout.
    pub fn status(&self) -> Result<CatalogCheckoutStatus> {
        let (state, events) = self.load_canonical_state()?;
        let pending_local_events = events
            .iter()
            .filter(|ev| is_event_newer_than(&ev.ts, &self.manifest.last_synced_watermarks))
            .count();
        Ok(CatalogCheckoutStatus {
            catalog_id: self.manifest.catalog_id.clone(),
            mode: self.manifest.mode,
            actor_id: self.manifest.actor_id.clone(),
            hub_uri: self.manifest.hub_uri.clone(),
            pending_local_events,
            total_events: events.len(),
            assets: state.active_assets().len(),
            collections: state.active_collections().len(),
            cache_db_path: self.cache_db_path.clone(),
            cache_present: self.cache_db_path.is_file(),
        })
    }
}

/// Remote `.mudroom/catalog/` hub backed by any `mudroom-io` endpoint (`file://`, `smb://`,
/// `s3://`, `gs://`, `az://`, `sftp://`, `http(s)://`).
#[derive(Clone)]
pub struct TransportCatalogStore {
    uri: EndpointUri,
    catalog_id: String,
    source: Arc<dyn SourceEndpoint>,
    dest: Arc<dyn DestEndpoint>,
}

impl std::fmt::Debug for TransportCatalogStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransportCatalogStore")
            .field("uri", &redact_uri_credentials(self.uri.as_str()))
            .field("catalog_id", &self.catalog_id)
            .finish()
    }
}

impl TransportCatalogStore {
    /// Opens a transport-backed catalog hub at `uri` using default `HttpConfig`/`CloudConfig`/`NasConfig`.
    pub fn open(uri: &EndpointUri, catalog_id: impl Into<String>) -> Result<Self> {
        Self::open_with(
            uri,
            catalog_id,
            &HttpConfig::default(),
            &CloudConfig::default(),
            &NasConfig::default(),
        )
    }

    /// Opens a transport-backed catalog hub at `uri` with explicit transport configs.
    pub fn open_with(
        uri: &EndpointUri,
        catalog_id: impl Into<String>,
        http: &HttpConfig,
        cloud: &CloudConfig,
        nas: &NasConfig,
    ) -> Result<Self> {
        let catalog_id = catalog_id.into();
        if catalog_id.trim().is_empty() || catalog_id.chars().any(char::is_control) {
            return Err(CatalogError::invalid_field(
                "catalog_id",
                "must be non-empty without control characters",
            ));
        }
        let source = open_source_with(uri, http, cloud, nas)?;
        let dest = open_dest_with(uri, http, cloud, nas)?;
        Ok(Self {
            uri: uri.clone(),
            catalog_id,
            source,
            dest,
        })
    }

    /// Endpoint URI for this hub.
    pub fn uri(&self) -> &EndpointUri {
        &self.uri
    }

    fn list_entries_allow_empty(&self) -> Result<Vec<String>> {
        match self.source.list(None) {
            Ok(ListingResult::Entries { entries, .. }) => {
                Ok(entries.into_iter().map(|e| e.key).collect())
            }
            Ok(ListingResult::NotModified) => Ok(Vec::new()),
            Err(TransferError::NotFound(_)) => Ok(Vec::new()),
            Err(e) => Err(CatalogError::from(e)),
        }
    }

    fn read_limited_from_endpoint(
        &self,
        key: &RelPath,
        kind: &str,
        max_bytes: usize,
    ) -> Result<Option<String>> {
        let mut opened = match self.source.open_stream(key) {
            Ok(s) => s,
            Err(TransferError::NotFound(_)) => return Ok(None),
            Err(e) => return Err(CatalogError::from(e)),
        };
        let mut buf = Vec::new();
        let limit = u64::try_from(max_bytes)
            .unwrap_or(u64::MAX)
            .saturating_add(1);
        opened.reader.by_ref().take(limit).read_to_end(&mut buf)?;
        if buf.len() > max_bytes {
            return Err(CatalogError::PayloadTooLarge {
                kind: kind.to_owned(),
                bytes: buf.len(),
                max_bytes,
            });
        }
        let s = String::from_utf8(buf)
            .map_err(|e| CatalogError::Io(format!("invalid UTF-8 in {kind} '{key}': {e}")))?;
        Ok(Some(s))
    }

    fn write_bytes_to_endpoint(&self, key: &RelPath, bytes: &[u8]) -> Result<()> {
        let mut sink = self.dest.open_staged(key)?;
        sink.write_chunk(bytes)
            .map_err(|e| CatalogError::Io(format!("write staged '{key}': {e}")))?;
        sink.finish()
            .map_err(|e| CatalogError::Io(format!("finish staged '{key}': {e}")))?;
        let hash = mudroom_core::AssetId(blake3::hash(bytes));
        let _ = sink.commit(
            key,
            u64::try_from(bytes.len()).unwrap_or(u64::MAX),
            hash,
            CollisionPolicy::Overwrite,
        )?;
        Ok(())
    }

    fn read_all_events(&self) -> Result<Vec<CatalogEvent>> {
        let mut keys = self.list_entries_allow_empty()?;
        keys.sort();
        let prefix = format!("{CATALOG_EVENTS_DIR}/");
        let mut all = Vec::new();
        for key_str in keys {
            if !key_str.starts_with(&prefix) || !key_str.ends_with(".ndjson") {
                continue;
            }
            let rel = RelPath::parse(&key_str)?;
            if let Some(raw) =
                self.read_limited_from_endpoint(&rel, "NDJSON", DEFAULT_MAX_NDJSON_BYTES)?
            {
                let mut evs = decode_events_ndjson(&raw)?;
                all.append(&mut evs);
            }
        }
        all.sort_by(|a, b| a.ts.cmp(&b.ts));
        all.dedup_by(|a, b| a.ts == b.ts);
        Ok(all)
    }
}

impl CatalogStore for TransportCatalogStore {
    fn catalog_id(&self) -> Result<String> {
        let snap_key = RelPath::parse(CATALOG_SNAPSHOT_NAME)?;
        if let Some(raw) = self.read_limited_from_endpoint(
            &snap_key,
            "canonical catalog",
            DEFAULT_MAX_SNAPSHOT_BYTES,
        )? {
            let snap = CanonicalCatalogSnapshot::from_json(&raw)?;
            return Ok(snap.state.catalog_id);
        }
        Ok(self.catalog_id.clone())
    }

    fn append_events(&self, events: &[CatalogEvent]) -> Result<usize> {
        for ev in events {
            ev.validate()?;
        }
        if events.is_empty() {
            return Ok(0);
        }

        let mut by_actor: BTreeMap<ActorId, Vec<CatalogEvent>> = BTreeMap::new();
        for ev in events {
            by_actor
                .entry(ev.ts.actor_id.clone())
                .or_default()
                .push(ev.clone());
        }

        let mut newly_added = 0usize;
        for (actor, incoming) in by_actor {
            let key = RelPath::parse(&format!("{CATALOG_EVENTS_DIR}/{actor}.ndjson"))?;
            let mut existing =
                match self.read_limited_from_endpoint(&key, "NDJSON", DEFAULT_MAX_NDJSON_BYTES)? {
                    Some(raw) => decode_events_ndjson(&raw)?,
                    None => Vec::new(),
                };
            let mut existing_by_ts: BTreeMap<HlcTimestamp, CatalogEvent> =
                existing.iter().map(|e| (e.ts.clone(), e.clone())).collect();
            for ev in incoming {
                if let Some(prev) = existing_by_ts.get(&ev.ts) {
                    if prev != &ev {
                        return Err(CatalogError::Conflict(format!(
                            "conflicting catalog event at HLC {:?}",
                            ev.ts
                        )));
                    }
                } else {
                    newly_added += 1;
                    existing_by_ts.insert(ev.ts.clone(), ev.clone());
                    existing.push(ev);
                }
            }
            existing.sort_by(|a, b| a.ts.cmp(&b.ts));
            existing.dedup_by(|a, b| a.ts == b.ts);
            let encoded = encode_events_ndjson(&existing)?;
            self.write_bytes_to_endpoint(&key, encoded.as_bytes())?;
        }

        let mut state = self.load_state()?;
        state.apply_events(events)?;
        let snap = CanonicalCatalogSnapshot::new(state, None)?;
        let snap_key = RelPath::parse(CATALOG_SNAPSHOT_NAME)?;
        self.write_bytes_to_endpoint(&snap_key, snap.to_json_pretty()?.as_bytes())?;

        Ok(newly_added)
    }

    fn pull_events_since(
        &self,
        since_by_actor: &BTreeMap<ActorId, HlcTimestamp>,
    ) -> Result<Vec<CatalogEvent>> {
        let all = self.read_all_events()?;
        Ok(all
            .into_iter()
            .filter(|ev| is_event_newer_than(&ev.ts, since_by_actor))
            .collect())
    }

    fn load_state(&self) -> Result<CatalogState> {
        let snap_key = RelPath::parse(CATALOG_SNAPSHOT_NAME)?;
        let mut state = if let Some(raw) = self.read_limited_from_endpoint(
            &snap_key,
            "canonical catalog",
            DEFAULT_MAX_SNAPSHOT_BYTES,
        )? {
            CanonicalCatalogSnapshot::from_json(&raw)?.state
        } else {
            CatalogState::new(&self.catalog_id)?
        };
        let events = self.read_all_events()?;
        state.apply_events(&events)?;
        Ok(state)
    }

    fn search_with_query(&self, query: &CatalogSearchQuery) -> Result<Vec<CatalogSearchHit>> {
        let state = self.load_state()?;
        search_catalog_state(&state, query)
    }

    fn search_with_predicate(
        &self,
        query: &CatalogPredicateQuery,
    ) -> Result<Vec<CatalogSearchHit>> {
        let state = self.load_state()?;
        search_catalog_state_with_predicate(&state, query)
    }
}

/// Summary report emitted by bidirectional HLC/CRDT [`sync`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogSyncReport {
    /// Logical catalog ID.
    pub catalog_id: String,
    /// Number of new events pushed from local store to remote hub.
    pub pushed_events: usize,
    /// Number of new events pulled from remote hub to local store.
    pub pulled_events: usize,
    /// Active assets on local store after sync.
    pub local_assets: usize,
    /// Active assets on remote store after sync.
    pub remote_assets: usize,
    /// Active collections on local store after sync.
    pub local_collections: usize,
    /// Active collections on remote store after sync.
    pub remote_collections: usize,
    /// True when local and remote materialized states converged cleanly.
    pub converged: bool,
}

/// Detailed result emitted by [`sync_with_events`], avoiding post-sync re-reads.
#[derive(Debug, Clone)]
pub struct CatalogSyncDetail {
    /// Summary sync report.
    pub report: CatalogSyncReport,
    /// Events pushed from local store to remote hub.
    pub pushed_events: Vec<CatalogEvent>,
    /// Events pulled from remote hub to local store.
    pub pulled_events: Vec<CatalogEvent>,
    /// Remote actor watermarks observed before sync.
    pub remote_watermarks: BTreeMap<ActorId, HlcTimestamp>,
}

/// Performs idempotent, bidirectional HLC/CRDT event synchronization between `local_store`
/// and `remote_store` (`mudroom-io` hub or SQLite store).
pub fn sync(
    local_store: &dyn CatalogStore,
    remote_store: &dyn CatalogStore,
) -> Result<CatalogSyncReport> {
    Ok(sync_with_events(local_store, remote_store)?.report)
}

/// Performs bidirectional HLC/CRDT event synchronization and returns the exact pushed/pulled
/// event batches plus remote watermarks so callers can advance watermarks without a TOCTOU re-read.
pub fn sync_with_events(
    local_store: &dyn CatalogStore,
    remote_store: &dyn CatalogStore,
) -> Result<CatalogSyncDetail> {
    let local_before = local_store.load_state()?;
    let remote_before = remote_store.load_state()?;

    let to_push = local_store.pull_events_since(&remote_before.actor_watermarks)?;
    let to_pull = remote_store.pull_events_since(&local_before.actor_watermarks)?;

    let pushed_events = if to_push.is_empty() {
        0
    } else {
        remote_store.append_events(&to_push)?
    };
    let pulled_events = if to_pull.is_empty() {
        0
    } else {
        local_store.append_events(&to_pull)?
    };

    let local_after = local_store.load_state()?;
    let remote_after = remote_store.load_state()?;
    let converged = local_after.active_assets() == remote_after.active_assets()
        && local_after.active_collections() == remote_after.active_collections()
        && local_after.aliases == remote_after.aliases
        && local_after.link_suggestions == remote_after.link_suggestions;

    let catalog_id = if !remote_after.catalog_id.is_empty() {
        remote_after.catalog_id.clone()
    } else {
        local_after.catalog_id.clone()
    };

    Ok(CatalogSyncDetail {
        report: CatalogSyncReport {
            catalog_id,
            pushed_events,
            pulled_events,
            local_assets: local_after.active_assets().len(),
            remote_assets: remote_after.active_assets().len(),
            local_collections: local_after.active_collections().len(),
            remote_collections: remote_after.active_collections().len(),
            converged,
        },
        pushed_events: to_push,
        pulled_events: to_pull,
        remote_watermarks: remote_before.actor_watermarks,
    })
}
