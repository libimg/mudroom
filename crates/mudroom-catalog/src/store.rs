use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use mudroom_core::AssetId;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params, types::Value};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::{
    crdt::{
        AssetCrdt, CANONICAL_SCHEMA_VERSION, CanonicalCatalogSnapshot, CatalogEvent, CatalogOp,
        CatalogState, CollectionCrdt, HlcTimestamp, append_actor_event_ndjson, read_actor_shards,
        write_actor_shard,
    },
    error::{CatalogError, Result, read_limited_string, write_atomic},
    model::{ActorId, AssetKey, CollectionId, CollectionKind, ColorLabel, Flag, Rating, TagPath},
};

const STORE_SCHEMA_VERSION: &str = "1";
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
    /// Relevance score (lower `bm25` or normalized rank; deterministic tie-break on `asset_id`).
    pub score: f64,
}

/// Abstract canonical CRDT catalog store & query engine (SQLite cache, Postgres hub, or Transport hub).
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

    /// Opens an isolated in-memory SQLite `FTS5` store (useful for tests and ephemeral dry-runs).
    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?, false)
    }

    fn init(conn: Connection, wal: bool) -> Result<Self> {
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

    Ok(state)
}

fn write_state_to_tx(conn: &Connection, state: &CatalogState) -> Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO catalog_meta (key, value) VALUES ('catalog_id', ?1)",
        [state.catalog_id.as_str()],
    )?;

    conn.execute("DELETE FROM catalog_fts", [])?;
    conn.execute("DELETE FROM collection_items", [])?;
    conn.execute("DELETE FROM collections", [])?;
    conn.execute("DELETE FROM variants", [])?;
    conn.execute("DELETE FROM tags", [])?;
    conn.execute("DELETE FROM locations", [])?;
    conn.execute("DELETE FROM assets", [])?;
    conn.execute("DELETE FROM actor_watermarks", [])?;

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
                let fts_tags = tag_vec
                    .iter()
                    .map(|t| t.replace('|', " "))
                    .collect::<Vec<_>>()
                    .join(" ");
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
            "SELECT a.asset_id, a.filenames_json, a.title, a.description, a.rating, a.flag, a.color_label, a.tags_json, a.collections_json, a.locations_json, a.camera_make, a.camera_model, a.lens, bm25(catalog_fts) AS rank \
             FROM catalog_fts \
             JOIN assets a ON a.asset_id = catalog_fts.asset_id \
             WHERE {} \
             ORDER BY rank ASC, a.asset_id ASC \
             LIMIT ?",
            where_clauses.join(" AND ")
        )
    } else {
        format!(
            "SELECT a.asset_id, a.filenames_json, a.title, a.description, a.rating, a.flag, a.color_label, a.tags_json, a.collections_json, a.locations_json, a.camera_make, a.camera_model, a.lens, 0.0 AS rank \
             FROM assets a \
             WHERE {} \
             ORDER BY a.asset_id ASC \
             LIMIT ?",
            where_clauses.join(" AND ")
        )
    };

    let mut stmt = conn.prepare(&sql)?;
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
            r.get::<_, f64>(13)?,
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
            score,
        });
    }
    Ok(hits)
}

/// Splits search input on non-alphanumeric separators (matching SQLite FTS5 `unicode61`).
///
/// Returns `None` when input is whitespace-only, `Some(Vec::new())` when non-empty input
/// contains no alphanumeric tokens, or `Some(tokens)` otherwise.
pub fn tokenize_search_text(raw: &str) -> Option<Vec<String>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let tokens: Vec<String> = trimmed
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase)
        .collect();
    Some(tokens)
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

        let mut filenames_set = BTreeSet::new();
        let mut locations = Vec::new();
        for loc in &asset.locations {
            let rel = loc.rel_path.as_str();
            if let Some(fname) = rel.rsplit('/').next().filter(|s| !s.is_empty()) {
                filenames_set.insert(fname.to_owned());
            }
            filenames_set.insert(rel.to_owned());
            locations.push(format!(
                "{}/{}",
                loc.endpoint_uri.as_str().trim_end_matches('/'),
                rel
            ));
        }
        let filenames: Vec<String> = filenames_set.into_iter().collect();

        if !tokens.is_empty() {
            let haystack = [
                asset.id.to_hex(),
                filenames.join(" "),
                asset.metadata.title.clone().unwrap_or_default(),
                asset.metadata.description.clone().unwrap_or_default(),
                asset
                    .metadata
                    .tags
                    .iter()
                    .map(|t| t.as_str().replace('|', " "))
                    .collect::<Vec<_>>()
                    .join(" "),
                cols.join(" "),
                locations.join(" "),
                asset.metadata.camera_make.clone().unwrap_or_default(),
                asset.metadata.camera_model.clone().unwrap_or_default(),
                asset.metadata.lens.clone().unwrap_or_default(),
            ]
            .join(" ")
            .to_lowercase();

            if !tokens.iter().all(|tok| haystack.contains(tok)) {
                continue;
            }
        }

        hits.push(CatalogSearchHit {
            asset_id: asset.id,
            filenames,
            title: asset.metadata.title.clone(),
            description: asset.metadata.description.clone(),
            rating: asset.metadata.rating,
            flag: asset.metadata.flag,
            color_label: asset.metadata.color_label.clone(),
            tags: asset.metadata.tags.iter().cloned().collect(),
            collections: cols,
            locations,
            camera_make: asset.metadata.camera_make.clone(),
            camera_model: asset.metadata.camera_model.clone(),
            lens: asset.metadata.lens.clone(),
            score: 0.0,
        });
        if hits.len() >= query.effective_limit() {
            break;
        }
    }

    Ok(hits)
}

/// Redacts embedded userinfo passwords and password query parameters from a Postgres or endpoint URI.
pub fn redact_uri_credentials(raw: &str) -> String {
    if !raw.chars().any(char::is_whitespace)
        && let Ok(mut parsed) = Url::parse(raw)
        && !parsed.cannot_be_a_base()
    {
        if parsed.password().is_some() {
            let _ = parsed.set_password(Some("__MUDROOM_REDACTED__"));
        }
        let has_pw_query = parsed
            .query_pairs()
            .any(|(k, _)| k.eq_ignore_ascii_case("password") || k.eq_ignore_ascii_case("pass"));
        if has_pw_query {
            let pairs: Vec<(String, String)> = parsed
                .query_pairs()
                .map(|(k, v)| {
                    if k.eq_ignore_ascii_case("password") || k.eq_ignore_ascii_case("pass") {
                        (k.into_owned(), "__MUDROOM_REDACTED__".to_owned())
                    } else {
                        (k.into_owned(), v.into_owned())
                    }
                })
                .collect();
            let mut qp = parsed.query_pairs_mut();
            qp.clear();
            for (k, v) in pairs {
                qp.append_pair(&k, &v);
            }
        }
        return parsed
            .to_string()
            .replace("__MUDROOM_REDACTED__", "[REDACTED]");
    }
    scrub_uri_fallback(raw)
}

fn scrub_uri_fallback(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(scheme_end) = rest.find("://") {
        let auth_start = scheme_end + 3;
        out.push_str(&rest[..auth_start]);
        let after = &rest[auth_start..];
        if after.starts_with('/') {
            rest = after;
            continue;
        }
        let span_end = after
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '?' | '#' | ')' | ']'))
            .unwrap_or(after.len());
        let span = &after[..span_end];
        if let Some((userinfo, host_and_path)) = span.rsplit_once('@') {
            let looks_like_userinfo = userinfo.contains(':') || !userinfo.contains('/');
            if looks_like_userinfo {
                if let Some((user, _)) = userinfo.split_once(':') {
                    out.push_str(user);
                    out.push_str(":[REDACTED]@");
                } else {
                    out.push_str("[REDACTED]@");
                }
                out.push_str(host_and_path);
            } else {
                out.push_str(span);
            }
        } else {
            out.push_str(span);
        }
        rest = &after[span_end..];
    }
    out.push_str(rest);
    scrub_query_password_params(&out)
}

fn scrub_query_password_params(input: &str) -> String {
    let mut out = input.to_owned();
    for key in ["password=", "pass="] {
        let mut next = String::with_capacity(out.len());
        let mut rest = out.as_str();
        while let Some(idx) = find_ascii_ci_at_param(rest, key) {
            let split = idx + key.len();
            next.push_str(&rest[..split]);
            let after = &rest[split..];
            let end = after
                .find(|c: char| {
                    c.is_whitespace() || matches!(c, '&' | '"' | '\'' | '#' | ')' | ']')
                })
                .unwrap_or(after.len());
            if end > 0 {
                next.push_str("[REDACTED]");
            }
            rest = &after[end..];
        }
        next.push_str(rest);
        out = next;
    }
    out
}

fn find_ascii_ci_at_param(haystack: &str, key: &str) -> Option<usize> {
    let h = haystack.as_bytes();
    let n = key.as_bytes();
    if n.is_empty() || n.len() > h.len() {
        return None;
    }
    h.windows(n.len()).enumerate().position(|(i, w)| {
        w.eq_ignore_ascii_case(n)
            && haystack.is_char_boundary(i)
            && (i == 0 || matches!(h[i - 1], b'?' | b'&' | b';'))
    })
}

/// Explicit online vs. offline field checkout mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckoutMode {
    /// Connected to a remote hub (`postgres://` or `mudroom-transport` endpoint).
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
    /// Optional environment variable name holding the Postgres hub password.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pg_password_env: Option<String>,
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
    /// Optional environment variable name holding the Postgres hub password.
    pub pg_password_env: Option<String>,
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
        if let Some(ref env_name) = opts.pg_password_env {
            mudroom_core::validate_env_name(env_name.trim())?;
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
            pg_password_env: opts.pg_password_env.map(|s| s.trim().to_owned()),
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
        event.validate()?;
        let _ = append_actor_event_ndjson(&self.events_dir(), event)?;
        let cache = self.open_or_rebuild_cache()?;
        let _ = cache.append_events(std::slice::from_ref(event))?;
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

    /// Opens the local SQLite `WAL + FTS5` cache, transparently rebuilding it if deleted.
    pub fn open_or_rebuild_cache(&self) -> Result<SqliteCatalogStore> {
        if self.cache_db_path.is_file() {
            return SqliteCatalogStore::open(&self.cache_db_path);
        }
        self.rebuild_cache()
    }

    /// Forces a full rebuild of the disposable SQLite `WAL + FTS5` cache from `snapshot` + `events/*.ndjson`.
    pub fn rebuild_cache(&self) -> Result<SqliteCatalogStore> {
        let (state, events) = self.load_canonical_state()?;
        let store = SqliteCatalogStore::open(&self.cache_db_path)?;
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
