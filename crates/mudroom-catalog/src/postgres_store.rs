use std::{
    collections::{BTreeMap, BTreeSet},
    error::Error as _,
    fmt,
    future::Future,
    io::Read as _,
    str::FromStr,
    sync::{Arc, OnceLock},
    thread,
    time::Duration,
};

use mudroom_core::{
    AssetId, CloudConfig, CollisionPolicy, EndpointUri, NasConfig, RelPath, TransferError,
};
use mudroom_io::{
    DestEndpoint, HttpConfig, ListingResult, SourceEndpoint, open_dest_with, open_source_with,
};
use percent_encoding::percent_decode_str;
use rustls::{ClientConfig, RootCertStore};
use serde::{Deserialize, Serialize};
use tokio::runtime::{Builder, Handle, Runtime};
use tokio_postgres::{
    Client, IsolationLevel, NoTls,
    types::{Json, ToSql},
};
use tokio_postgres_rustls::MakeRustlsConnect;
use url::Url;

use crate::{
    crdt::{
        AssetCrdt, CanonicalCatalogSnapshot, CatalogEvent, CatalogState, CollectionCrdt,
        DEFAULT_MAX_NDJSON_BYTES, DEFAULT_MAX_SNAPSHOT_BYTES, HlcTimestamp, LinkSuggestionCrdt,
        LwwRegister, decode_events_ndjson, encode_events_ndjson,
    },
    error::{CatalogError, Result},
    model::{
        ActorId, AssetAlias, AssetFieldKind, AssetKey, CollectionId, CollectionKind, ColorLabel,
        KeywordMatchMode, NumberOp, ProvenanceKind, Rating, SmartPredicate, TagPath, TagValue,
        project_asset_typed_tags,
    },
    store::{
        CATALOG_EVENTS_DIR, CATALOG_SNAPSHOT_NAME, CatalogPredicateQuery, CatalogSearchHit,
        CatalogSearchQuery, CatalogStateExt, CatalogStore, SearchSort, is_event_newer_than,
        op_kind_name, redact_uri_credentials, search_catalog_state,
        search_catalog_state_with_predicate, tokenize_search_text,
    },
};

const PG_SCHEMA_VERSION: i32 = 2;
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_OP_TIMEOUT: Duration = Duration::from_secs(30);

static PG_RUNTIME: OnceLock<std::result::Result<Runtime, String>> = OnceLock::new();
static RUSTLS_PROVIDER_INIT: OnceLock<()> = OnceLock::new();

fn pg_runtime() -> Result<&'static Runtime> {
    let res = PG_RUNTIME.get_or_init(|| {
        let workers = thread::available_parallelism()
            .map_or(2, |n| n.get())
            .clamp(2, 4);
        Builder::new_multi_thread()
            .worker_threads(workers)
            .thread_name("mudroom-pg")
            .enable_io()
            .enable_time()
            .build()
            .map_err(|e| format!("init Postgres async runtime: {e}"))
    });
    res.as_ref().map_err(|m| CatalogError::Storage(m.clone()))
}

fn block_on_pg<F, T>(fut: F) -> Result<T>
where
    F: Future<Output = Result<T>> + Send,
    T: Send,
{
    let rt = pg_runtime()?;
    if Handle::try_current().is_ok() {
        let h = rt.handle().clone();
        thread::scope(|s| s.spawn(move || h.block_on(fut)).join())
            .map_err(|_| CatalogError::Storage("Postgres runtime worker panicked".into()))?
    } else {
        rt.block_on(fut)
    }
}

/// Ordered idempotent PostgreSQL DDL statements creating the Mudroom canonical event log
/// (`catalog_events`) and materialized JSONB/GIN tables (`assets`, `locations`, `tags`,
/// `variants`, `collections`, `collection_items`, `actor_watermarks`).
pub const POSTGRES_SCHEMA_STATEMENTS: &[&str] = &[
    "CREATE TABLE IF NOT EXISTS catalog_meta (
        catalog_id TEXT PRIMARY KEY,
        schema_version INTEGER NOT NULL,
        updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
    )",
    "CREATE TABLE IF NOT EXISTS catalog_events (
        catalog_id TEXT NOT NULL,
        actor_id TEXT NOT NULL,
        wall_ms BIGINT NOT NULL,
        logical BIGINT NOT NULL,
        op_kind TEXT NOT NULL,
        payload JSONB NOT NULL,
        PRIMARY KEY (catalog_id, actor_id, wall_ms, logical)
    )",
    "CREATE INDEX IF NOT EXISTS idx_catalog_events_hlc
        ON catalog_events (catalog_id, wall_ms, logical, actor_id)",
    "CREATE TABLE IF NOT EXISTS assets (
        catalog_id TEXT NOT NULL,
        asset_id TEXT NOT NULL,
        active BOOLEAN NOT NULL,
        rating SMALLINT NOT NULL,
        flag TEXT NOT NULL,
        color_label TEXT,
        title TEXT,
        description TEXT,
        camera_make TEXT,
        camera_model TEXT,
        lens TEXT,
        capture_time TEXT,
        filenames JSONB NOT NULL DEFAULT '[]'::jsonb,
        tags_list JSONB NOT NULL DEFAULT '[]'::jsonb,
        collections_list JSONB NOT NULL DEFAULT '[]'::jsonb,
        locations_list JSONB NOT NULL DEFAULT '[]'::jsonb,
        crdt_state JSONB NOT NULL,
        search_doc TSVECTOR GENERATED ALWAYS AS (
            to_tsvector('simple',
                coalesce(asset_id, '') || ' ' ||
                coalesce(title, '') || ' ' ||
                coalesce(description, '') || ' ' ||
                coalesce(camera_make, '') || ' ' ||
                coalesce(camera_model, '') || ' ' ||
                coalesce(lens, '')
            )
        ) STORED,
        PRIMARY KEY (catalog_id, asset_id)
    )",
    "CREATE INDEX IF NOT EXISTS idx_assets_crdt_gin ON assets USING GIN (crdt_state)",
    "CREATE INDEX IF NOT EXISTS idx_assets_search_gin ON assets USING GIN (search_doc)",
    "CREATE TABLE IF NOT EXISTS locations (
        catalog_id TEXT NOT NULL,
        asset_id TEXT NOT NULL,
        endpoint_uri TEXT NOT NULL,
        rel_path TEXT NOT NULL,
        present BOOLEAN NOT NULL,
        byte_len BIGINT,
        mtime_ns BIGINT,
        sidecar_path TEXT,
        sidecar_blake3 TEXT,
        meta JSONB NOT NULL DEFAULT '{}'::jsonb,
        PRIMARY KEY (catalog_id, asset_id, endpoint_uri, rel_path)
    )",
    "CREATE INDEX IF NOT EXISTS idx_locations_meta_gin ON locations USING GIN (meta)",
    "CREATE TABLE IF NOT EXISTS tags (
        catalog_id TEXT NOT NULL,
        asset_id TEXT NOT NULL,
        tag_path TEXT NOT NULL,
        segments TEXT[] NOT NULL,
        PRIMARY KEY (catalog_id, asset_id, tag_path)
    )",
    "CREATE INDEX IF NOT EXISTS idx_tags_segments_gin ON tags USING GIN (segments)",
    "CREATE TABLE IF NOT EXISTS typed_tags (
        catalog_id TEXT NOT NULL,
        asset_id TEXT NOT NULL,
        key TEXT NOT NULL,
        namespace TEXT NOT NULL,
        kind TEXT NOT NULL,
        text_val TEXT,
        num_val DOUBLE PRECISION,
        ts_ms BIGINT,
        lat DOUBLE PRECISION,
        lon DOUBLE PRECISION,
        source TEXT NOT NULL,
        confidence REAL,
        PRIMARY KEY (catalog_id, asset_id, key)
    )",
    "CREATE INDEX IF NOT EXISTS idx_typed_tags_key_num ON typed_tags (catalog_id, key, num_val)",
    "CREATE INDEX IF NOT EXISTS idx_typed_tags_key_ts ON typed_tags (catalog_id, key, ts_ms)",
    "CREATE INDEX IF NOT EXISTS idx_typed_tags_key_text ON typed_tags (catalog_id, key, text_val)",
    "CREATE INDEX IF NOT EXISTS idx_typed_tags_source_conf ON typed_tags (catalog_id, source, confidence)",
    "CREATE TABLE IF NOT EXISTS variants (
        catalog_id TEXT NOT NULL,
        asset_id TEXT NOT NULL,
        variant_id TEXT NOT NULL,
        name TEXT,
        is_master BOOLEAN NOT NULL,
        look_profile_id TEXT,
        edit_delta JSONB NOT NULL,
        foreign_passthrough JSONB NOT NULL DEFAULT '{}'::jsonb,
        PRIMARY KEY (catalog_id, asset_id, variant_id)
    )",
    "CREATE INDEX IF NOT EXISTS idx_variants_edit_gin ON variants USING GIN (edit_delta)",
    "CREATE TABLE IF NOT EXISTS collections (
        catalog_id TEXT NOT NULL,
        collection_id TEXT NOT NULL,
        active BOOLEAN NOT NULL,
        name TEXT NOT NULL,
        parent_id TEXT,
        role TEXT NOT NULL,
        sort_order BIGINT NOT NULL,
        kind_payload JSONB NOT NULL,
        crdt_state JSONB NOT NULL,
        PRIMARY KEY (catalog_id, collection_id)
    )",
    "CREATE INDEX IF NOT EXISTS idx_collections_crdt_gin ON collections USING GIN (crdt_state)",
    "CREATE TABLE IF NOT EXISTS collection_items (
        catalog_id TEXT NOT NULL,
        collection_id TEXT NOT NULL,
        asset_id TEXT NOT NULL,
        variant_id TEXT NOT NULL,
        position INTEGER NOT NULL,
        PRIMARY KEY (catalog_id, collection_id, asset_id, variant_id)
    )",
    "CREATE TABLE IF NOT EXISTS actor_watermarks (
        catalog_id TEXT NOT NULL,
        actor_id TEXT NOT NULL,
        wall_ms BIGINT NOT NULL,
        logical BIGINT NOT NULL,
        PRIMARY KEY (catalog_id, actor_id)
    )",
    "CREATE TABLE IF NOT EXISTS asset_aliases (
        catalog_id TEXT NOT NULL,
        from_id TEXT NOT NULL,
        to_id TEXT NOT NULL,
        reason TEXT,
        crdt_state JSONB NOT NULL,
        PRIMARY KEY (catalog_id, from_id)
    )",
    "CREATE INDEX IF NOT EXISTS idx_pg_asset_aliases_to ON asset_aliases (catalog_id, to_id)",
    "CREATE TABLE IF NOT EXISTS link_suggestions (
        catalog_id TEXT NOT NULL,
        suggestion_id TEXT NOT NULL,
        target_asset_id TEXT NOT NULL,
        incoming_asset_id TEXT NOT NULL,
        status TEXT NOT NULL,
        confidence REAL NOT NULL,
        crdt_state JSONB NOT NULL,
        PRIMARY KEY (catalog_id, suggestion_id)
    )",
    "CREATE INDEX IF NOT EXISTS idx_pg_link_suggestions_status ON link_suggestions (catalog_id, status)",
    "CREATE TABLE IF NOT EXISTS library_meta (
        catalog_id TEXT NOT NULL,
        key TEXT NOT NULL,
        value TEXT NOT NULL,
        PRIMARY KEY (catalog_id, key)
    )",
    "CREATE TABLE IF NOT EXISTS location_registry (
        catalog_id TEXT NOT NULL,
        location_id TEXT NOT NULL,
        name TEXT NOT NULL,
        kind TEXT NOT NULL,
        redacted_uri TEXT NOT NULL,
        volume_identity TEXT,
        role TEXT NOT NULL,
        auth_binding TEXT,
        reachability JSONB NOT NULL,
        last_online_ms BIGINT,
        indexed_file_count BIGINT NOT NULL DEFAULT 0,
        indexed_total_bytes BIGINT NOT NULL DEFAULT 0,
        updated_at_ms BIGINT NOT NULL,
        PRIMARY KEY (catalog_id, location_id)
    )",
    "CREATE TABLE IF NOT EXISTS location_index (
        catalog_id TEXT NOT NULL,
        location_id TEXT NOT NULL,
        rel_path TEXT NOT NULL,
        byte_len BIGINT,
        mtime_ns BIGINT,
        etag TEXT,
        asset_id TEXT,
        sidecar_path TEXT,
        sidecar_blake3 TEXT,
        presence TEXT NOT NULL,
        last_seen_ms BIGINT NOT NULL,
        PRIMARY KEY (catalog_id, location_id, rel_path)
    )",
    "CREATE INDEX IF NOT EXISTS idx_pg_location_index_asset ON location_index (catalog_id, asset_id)",
    "CREATE TABLE IF NOT EXISTS watcher_specs (
        catalog_id TEXT NOT NULL,
        watcher_id TEXT NOT NULL,
        name TEXT NOT NULL,
        enabled BOOLEAN NOT NULL,
        spec_json JSONB NOT NULL,
        updated_at_ms BIGINT NOT NULL,
        PRIMARY KEY (catalog_id, watcher_id)
    )",
    "CREATE TABLE IF NOT EXISTS repo_remotes (
        catalog_id TEXT NOT NULL,
        name TEXT NOT NULL,
        remote_catalog_id TEXT NOT NULL,
        kind TEXT NOT NULL,
        redacted_uri TEXT NOT NULL,
        auth_env TEXT,
        role TEXT NOT NULL,
        auto_sync BOOLEAN NOT NULL,
        priority INTEGER NOT NULL,
        remote_watermarks JSONB NOT NULL DEFAULT '{}'::jsonb,
        last_synced_ms BIGINT,
        PRIMARY KEY (catalog_id, name)
    )",
];

/// Combined PostgreSQL schema script joining [`POSTGRES_SCHEMA_STATEMENTS`] with semicolons.
pub fn postgres_schema_sql() -> String {
    let mut sql = POSTGRES_SCHEMA_STATEMENTS.join(";\n");
    sql.push(';');
    sql
}

/// TLS verification mode for pure-Rust `tokio-postgres` + `rustls` connections.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PostgresTlsMode {
    /// Disable TLS (`sslmode=disable`).
    Disable,
    /// Attempt TLS via `rustls`, falling back to plaintext only if the server declines TLS (`sslmode=prefer|allow`).
    #[default]
    Prefer,
    /// Require TLS via `rustls` verifying CA & hostname (`sslmode=require|verify-ca|verify-full`).
    Require,
}

/// Parsed and validated Postgres hub connection parameters (never leaks credentials in `Debug`).
#[derive(Clone)]
pub struct PostgresHubConfig {
    raw_uri: String,
    redacted_uri: String,
    pg_password_env: Option<String>,
    resolved_password: Option<String>,
    catalog_id: String,
    tls_mode: PostgresTlsMode,
    connect_timeout: Duration,
}

impl fmt::Debug for PostgresHubConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PostgresHubConfig")
            .field("uri", &self.redacted_uri)
            .field("pg_password_env", &self.pg_password_env)
            .field("catalog_id", &self.catalog_id)
            .field("tls_mode", &self.tls_mode)
            .field("connect_timeout", &self.connect_timeout)
            .finish()
    }
}

impl PostgresHubConfig {
    /// Parses a `postgres://` or `postgresql://` URI and optionally reads password from `pg_password_env`.
    pub fn parse(
        uri: &str,
        catalog_id: impl Into<String>,
        pg_password_env: Option<&str>,
    ) -> Result<Self> {
        Self::parse_with_env(uri, catalog_id, pg_password_env, &|name| {
            std::env::var(name).ok()
        })
    }

    /// Parses a Postgres URI using a custom environment-lookup closure (useful for deterministic tests).
    pub fn parse_with_env(
        uri: &str,
        catalog_id: impl Into<String>,
        pg_password_env: Option<&str>,
        env_lookup: &dyn Fn(&str) -> Option<String>,
    ) -> Result<Self> {
        let catalog_id = catalog_id.into();
        if catalog_id.trim().is_empty() || catalog_id.chars().any(char::is_control) {
            return Err(CatalogError::invalid_field(
                "catalog_id",
                "must be non-empty without control characters",
            ));
        }

        let redacted_uri = redact_uri_credentials(uri);
        let parsed = Url::parse(uri).map_err(|e| {
            CatalogError::InvalidPath(format!(
                "invalid Postgres URI '{}': {}",
                redacted_uri,
                scrub_secret_text(&e.to_string(), None, uri)
            ))
        })?;
        let scheme = parsed.scheme().to_ascii_lowercase();
        if scheme != "postgres" && scheme != "postgresql" {
            return Err(CatalogError::InvalidPath(format!(
                "expected postgres:// or postgresql:// URI, got '{}'",
                redacted_uri
            )));
        }

        let has_redacted_placeholder = parsed
            .password()
            .is_some_and(|pw| pw == "[REDACTED]" || pw == "%5BREDACTED%5D")
            || parsed.query_pairs().any(|(k, v)| {
                (k.eq_ignore_ascii_case("password") || k.eq_ignore_ascii_case("pass"))
                    && v == "[REDACTED]"
            });
        if has_redacted_placeholder && pg_password_env.is_none() {
            return Err(CatalogError::invalid_field(
                "uri",
                "Postgres URI contains a redacted password placeholder; strip it and supply --auth-env / --pg-password-env",
            ));
        }

        let mut tls_mode = PostgresTlsMode::Prefer;
        for (k, v) in parsed.query_pairs() {
            if k.eq_ignore_ascii_case("sslmode") {
                tls_mode = match v.to_ascii_lowercase().as_str() {
                    "disable" => PostgresTlsMode::Disable,
                    "prefer" | "allow" => PostgresTlsMode::Prefer,
                    "require" | "verify-ca" | "verify-full" => PostgresTlsMode::Require,
                    other => {
                        return Err(CatalogError::invalid_field(
                            "sslmode",
                            format!("unsupported Postgres sslmode '{other}'"),
                        ));
                    }
                };
            }
        }

        let resolved_password = if let Some(env_name) = pg_password_env {
            let trimmed = env_name.trim();
            mudroom_core::validate_env_name(trimmed)?;
            let val = env_lookup(trimmed).ok_or_else(|| {
                CatalogError::invalid_field(
                    "pg_password_env",
                    format!("environment variable '{trimmed}' is not set"),
                )
            })?;
            if val.is_empty() {
                return Err(CatalogError::invalid_field(
                    "pg_password_env",
                    format!("environment variable '{trimmed}' is empty"),
                ));
            }
            Some(val)
        } else {
            None
        };

        let normalized_uri = normalize_pg_uri(&parsed, tls_mode)?;

        // Validate tokio-postgres Config parsing up front while scrubbing any credential echo.
        let _ =
            build_tokio_pg_config(&normalized_uri, resolved_password.as_deref(), &redacted_uri)?;

        Ok(Self {
            raw_uri: normalized_uri,
            redacted_uri,
            pg_password_env: pg_password_env.map(|s| s.trim().to_owned()),
            resolved_password,
            catalog_id,
            tls_mode,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
        })
    }

    /// Returns the redacted URI safe for logging, CLI output, and manifests.
    pub fn redacted_uri(&self) -> &str {
        &self.redacted_uri
    }

    /// Logical catalog ID.
    pub fn catalog_id(&self) -> &str {
        &self.catalog_id
    }

    /// Parsed TLS mode.
    pub const fn tls_mode(&self) -> PostgresTlsMode {
        self.tls_mode
    }

    /// Scrubs any embedded URI password or env-resolved password from an arbitrary diagnostic string.
    pub fn scrub(&self, text: &str) -> String {
        scrub_secret_text(text, self.resolved_password.as_deref(), &self.raw_uri)
    }
}

fn normalize_pg_uri(parsed: &Url, tls_mode: PostgresTlsMode) -> Result<String> {
    let mut norm = parsed.clone();
    let _ = norm.set_scheme(&parsed.scheme().to_ascii_lowercase());
    let ssl_str = match tls_mode {
        PostgresTlsMode::Disable => "disable",
        PostgresTlsMode::Prefer => "prefer",
        PostgresTlsMode::Require => "require",
    };
    let mut parts: Vec<String> = parsed
        .query()
        .map(|q| {
            q.split('&')
                .filter(|seg| !seg.is_empty())
                .filter(|seg| {
                    let key = seg.split_once('=').map_or(*seg, |(k, _)| k);
                    !key.eq_ignore_ascii_case("sslmode")
                })
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    parts.push(format!("sslmode={ssl_str}"));
    norm.set_query(Some(&parts.join("&")));
    Ok(norm.to_string())
}

fn format_pg_error(e: &tokio_postgres::Error) -> String {
    if let Some(db) = e.as_db_error() {
        let mut msg = format!(
            "{}: {} ({}): {}",
            e,
            db.severity(),
            db.code().code(),
            db.message()
        );
        if let Some(detail) = db.detail()
            && !detail.is_empty()
        {
            msg.push_str(&format!(" [{detail}]"));
        }
        return msg;
    }
    if let Some(src) = e.source() {
        return format!("{e}: {src}");
    }
    e.to_string()
}

fn scrub_secret_text(text: &str, password: Option<&str>, raw_uri: &str) -> String {
    let mut secrets: Vec<String> = Vec::new();
    if let Ok(u) = Url::parse(raw_uri) {
        if let Some(pw) = u.password()
            && !pw.is_empty()
        {
            secrets.push(pw.to_owned());
            let decoded = percent_decode_str(pw).decode_utf8_lossy().into_owned();
            if !decoded.is_empty() && decoded != pw {
                secrets.push(decoded);
            }
        }
        if let Some(q) = u.query() {
            for seg in q.split('&') {
                if let Some((k, v)) = seg.split_once('=')
                    && (k.eq_ignore_ascii_case("password") || k.eq_ignore_ascii_case("pass"))
                    && !v.is_empty()
                {
                    secrets.push(v.to_owned());
                    let decoded = percent_decode_str(v).decode_utf8_lossy().into_owned();
                    if !decoded.is_empty() && decoded != v {
                        secrets.push(decoded);
                    }
                }
            }
        }
    }
    if let Some(pw) = password
        && !pw.is_empty()
    {
        secrets.push(pw.to_owned());
    }
    secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
    let mut out = text.to_owned();
    for sec in secrets {
        if out.contains(&sec) {
            out = out.replace(&sec, "[REDACTED]");
        }
    }
    redact_uri_credentials(&out)
}

fn build_tokio_pg_config(
    raw_uri: &str,
    env_password: Option<&str>,
    redacted_uri: &str,
) -> Result<tokio_postgres::Config> {
    let mut cfg = tokio_postgres::Config::from_str(raw_uri).map_err(|e| {
        let msg = scrub_secret_text(&format_pg_error(&e), env_password, raw_uri);
        CatalogError::InvalidPath(format!("parse Postgres config '{}': {msg}", redacted_uri))
    })?;
    if let Some(pw) = env_password {
        cfg.password(pw);
    }
    cfg.connect_timeout(DEFAULT_CONNECT_TIMEOUT);
    Ok(cfg)
}

fn build_rustls_connector() -> Result<MakeRustlsConnect> {
    RUSTLS_PROVIDER_INIT.get_or_init(|| {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    });
    let mut root_store = RootCertStore::empty();
    root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let native = rustls_native_certs::load_native_certs();
    for cert in native.certs {
        let _ = root_store.add(cert);
    }
    let tls_cfg = ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(|e| CatalogError::Storage(format!("init rustls protocol versions: {e}")))?
    .with_root_certificates(root_store)
    .with_no_client_auth();
    Ok(MakeRustlsConnect::new(tls_cfg))
}

async fn connect_pg_client(cfg: &PostgresHubConfig) -> Result<Client> {
    let pg_cfg = build_tokio_pg_config(
        &cfg.raw_uri,
        cfg.resolved_password.as_deref(),
        &cfg.redacted_uri,
    )?;

    let connect_fut = async {
        match cfg.tls_mode {
            PostgresTlsMode::Disable => {
                let (client, conn) = pg_cfg.connect(NoTls).await.map_err(|e| {
                    CatalogError::Storage(format!(
                        "connect Postgres '{}': {}",
                        cfg.redacted_uri,
                        cfg.scrub(&format_pg_error(&e))
                    ))
                })?;
                tokio::spawn(async move {
                    let _ = conn.await;
                });
                Ok(client)
            }
            PostgresTlsMode::Prefer | PostgresTlsMode::Require => {
                let tls = build_rustls_connector()?;
                let (client, conn) = pg_cfg.connect(tls).await.map_err(|e| {
                    CatalogError::Storage(format!(
                        "connect Postgres TLS '{}': {}",
                        cfg.redacted_uri,
                        cfg.scrub(&format_pg_error(&e))
                    ))
                })?;
                tokio::spawn(async move {
                    let _ = conn.await;
                });
                Ok(client)
            }
        }
    };

    tokio::time::timeout(cfg.connect_timeout, connect_fut)
        .await
        .map_err(|_| {
            CatalogError::Storage(format!(
                "connect Postgres '{}' timed out after {:?}",
                cfg.redacted_uri, cfg.connect_timeout
            ))
        })?
}

/// Pure-Rust PostgreSQL (`tokio-postgres` + `rustls`, zero `libpq`) remote catalog hub.
#[derive(Clone)]
pub struct PostgresCatalogStore {
    config: PostgresHubConfig,
}

impl fmt::Debug for PostgresCatalogStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PostgresCatalogStore")
            .field("config", &self.config)
            .finish()
    }
}

impl PostgresCatalogStore {
    /// Connects to the PostgreSQL hub and runs idempotent schema migration.
    pub fn connect(config: PostgresHubConfig) -> Result<Self> {
        let store = Self { config };
        store.migrate()?;
        Ok(store)
    }

    /// Connects to the PostgreSQL hub read-only without running DDL migrations
    /// (verifies `catalog_meta.schema_version` if `catalog_meta` exists).
    pub fn connect_readonly(config: PostgresHubConfig) -> Result<Self> {
        let cfg = config.clone();
        block_on_pg(async move {
            let client = connect_pg_client(&cfg).await?;
            tokio::time::timeout(DEFAULT_OP_TIMEOUT, async {
                let row_opt = client
                    .query_opt(
                        "SELECT schema_version FROM catalog_meta WHERE catalog_id = $1",
                        &[&cfg.catalog_id],
                    )
                    .await
                    .map_err(|e| {
                        CatalogError::Storage(format!(
                            "query Postgres catalog_meta '{}': {}",
                            cfg.redacted_uri,
                            cfg.scrub(&format_pg_error(&e))
                        ))
                    })?;
                if let Some(row) = row_opt {
                    let ver: i32 = row
                        .try_get(0)
                        .map_err(|e| CatalogError::Storage(cfg.scrub(&format_pg_error(&e))))?;
                    if ver != PG_SCHEMA_VERSION {
                        return Err(CatalogError::Storage(format!(
                            "unsupported Postgres catalog schema_version {ver} (expected {PG_SCHEMA_VERSION})"
                        )));
                    }
                }
                Ok(())
            })
            .await
            .map_err(|_| CatalogError::Storage("Postgres connect_readonly timed out".into()))?
        })?;
        Ok(Self { config })
    }

    /// Returns the redacted Postgres hub URI (credentials never exposed).
    pub fn redacted_uri(&self) -> &str {
        self.config.redacted_uri()
    }

    /// Runs idempotent DDL schema creation and registers `catalog_id` in `catalog_meta`.
    pub fn migrate(&self) -> Result<()> {
        let cfg = self.config.clone();
        block_on_pg(async move {
            let client = connect_pg_client(&cfg).await?;
            tokio::time::timeout(DEFAULT_OP_TIMEOUT, async {
                for stmt in POSTGRES_SCHEMA_STATEMENTS {
                    client.batch_execute(stmt).await.map_err(|e| {
                        CatalogError::Storage(format!(
                            "Postgres migrate '{}': {}",
                            cfg.redacted_uri,
                            cfg.scrub(&format_pg_error(&e))
                        ))
                    })?;
                }
                let row = client
                    .query_one(
                        "INSERT INTO catalog_meta (catalog_id, schema_version) VALUES ($1, $2)
                         ON CONFLICT (catalog_id) DO UPDATE
                         SET schema_version = GREATEST(catalog_meta.schema_version, EXCLUDED.schema_version),
                             updated_at = NOW()
                         RETURNING schema_version",
                        &[&cfg.catalog_id, &PG_SCHEMA_VERSION],
                    )
                    .await
                    .map_err(|e| {
                        CatalogError::Storage(format!(
                            "upsert catalog_meta '{}': {}",
                            cfg.redacted_uri,
                            cfg.scrub(&format_pg_error(&e))
                        ))
                    })?;
                let ver: i32 = row
                    .try_get(0)
                    .map_err(|e| CatalogError::Storage(cfg.scrub(&format_pg_error(&e))))?;
                if ver != PG_SCHEMA_VERSION {
                    return Err(CatalogError::Storage(format!(
                        "unsupported Postgres catalog schema_version {ver} (expected {PG_SCHEMA_VERSION})"
                    )));
                }
                Ok(())
            })
            .await
            .map_err(|_| CatalogError::Storage("Postgres migrate timed out".into()))?
        })
    }
}

async fn load_state_pg_tx(
    tx: &tokio_postgres::Transaction<'_>,
    cfg: &PostgresHubConfig,
) -> Result<CatalogState> {
    let catalog_id = cfg.catalog_id.as_str();
    let mut state = CatalogState::new(catalog_id)?;
    let map_pg = |ctx: &str, e: tokio_postgres::Error| {
        CatalogError::Storage(format!("{ctx}: {}", cfg.scrub(&format_pg_error(&e))))
    };

    let asset_rows = tx
        .query(
            "SELECT asset_id, crdt_state FROM assets WHERE catalog_id = $1",
            &[&catalog_id],
        )
        .await
        .map_err(|e| map_pg("query Postgres assets", e))?;
    for row in asset_rows {
        let aid_hex: String = row.try_get(0).map_err(|e| map_pg("read asset_id", e))?;
        let crdt_val: Json<AssetCrdt> = row
            .try_get(1)
            .map_err(|e| map_pg("read asset crdt_state", e))?;
        state
            .assets
            .insert(AssetKey::from_hex(&aid_hex)?, crdt_val.0);
    }

    let col_rows = tx
        .query(
            "SELECT collection_id, crdt_state FROM collections WHERE catalog_id = $1",
            &[&catalog_id],
        )
        .await
        .map_err(|e| map_pg("query Postgres collections", e))?;
    for row in col_rows {
        let cid_str: String = row
            .try_get(0)
            .map_err(|e| map_pg("read collection_id", e))?;
        let crdt_val: Json<CollectionCrdt> = row
            .try_get(1)
            .map_err(|e| map_pg("read collection crdt_state", e))?;
        state
            .collections
            .insert(CollectionId::parse(&cid_str)?, crdt_val.0);
    }

    let wm_rows = tx
        .query(
            "SELECT actor_id, wall_ms, logical FROM actor_watermarks WHERE catalog_id = $1",
            &[&catalog_id],
        )
        .await
        .map_err(|e| map_pg("query Postgres watermarks", e))?;
    for row in wm_rows {
        let actor_str: String = row.try_get(0).map_err(|e| map_pg("read actor_id", e))?;
        let wall_ms: i64 = row.try_get(1).map_err(|e| map_pg("read wall_ms", e))?;
        let logical_i64: i64 = row.try_get(2).map_err(|e| map_pg("read logical", e))?;
        let actor_id = ActorId::parse(&actor_str)?;
        let logical = u32::try_from(logical_i64)
            .map_err(|_| CatalogError::Storage(format!("invalid HLC logical {logical_i64}")))?;
        state.actor_watermarks.insert(
            actor_id.clone(),
            HlcTimestamp::new(wall_ms, logical, actor_id),
        );
    }

    let alias_rows = tx
        .query(
            "SELECT from_id, crdt_state FROM asset_aliases WHERE catalog_id = $1",
            &[&catalog_id],
        )
        .await
        .map_err(|e| map_pg("query Postgres asset_aliases", e))?;
    for row in alias_rows {
        let from_hex: String = row
            .try_get(0)
            .map_err(|e| map_pg("read alias from_id", e))?;
        let reg_val: Json<LwwRegister<AssetAlias>> = row
            .try_get(1)
            .map_err(|e| map_pg("read alias crdt_state", e))?;
        state
            .aliases
            .insert(AssetKey::from_hex(&from_hex)?, reg_val.0);
    }

    let ls_rows = tx
        .query(
            "SELECT suggestion_id, crdt_state FROM link_suggestions WHERE catalog_id = $1",
            &[&catalog_id],
        )
        .await
        .map_err(|e| map_pg("query Postgres link_suggestions", e))?;
    for row in ls_rows {
        let sid: String = row
            .try_get(0)
            .map_err(|e| map_pg("read suggestion_id", e))?;
        let ls_val: Json<LinkSuggestionCrdt> = row
            .try_get(1)
            .map_err(|e| map_pg("read suggestion crdt_state", e))?;
        state.link_suggestions.insert(sid, ls_val.0);
    }

    if state.assets.is_empty()
        && state.collections.is_empty()
        && state.aliases.is_empty()
        && state.link_suggestions.is_empty()
    {
        let ev_rows = tx
            .query(
                "SELECT payload FROM catalog_events WHERE catalog_id = $1 ORDER BY wall_ms ASC, logical ASC, actor_id ASC",
                &[&catalog_id],
            )
            .await
            .map_err(|e| map_pg("query Postgres events", e))?;
        let mut events = Vec::with_capacity(ev_rows.len());
        for row in ev_rows {
            let ev_val: Json<CatalogEvent> = row
                .try_get(0)
                .map_err(|e| map_pg("read event payload", e))?;
            ev_val.0.validate()?;
            events.push(ev_val.0);
        }
        state.apply_events(&events)?;
    }

    if let Some(ext_row) = tx
        .query_opt(
            "SELECT value FROM library_meta WHERE catalog_id = $1 AND key = 'state_ext_v1'",
            &[&catalog_id],
        )
        .await
        .map_err(|e| map_pg("query Postgres library_meta state_ext_v1", e))?
    {
        let raw: String = ext_row
            .try_get(0)
            .map_err(|e| map_pg("read state_ext_v1", e))?;
        let ext: CatalogStateExt = serde_json::from_str(&raw)?;
        ext.apply_to(&mut state);
    }

    state.validate()?;
    Ok(state)
}

async fn write_state_pg_tx(
    tx: &tokio_postgres::Transaction<'_>,
    state: &CatalogState,
    cfg: &PostgresHubConfig,
) -> Result<()> {
    let cid = state.catalog_id.as_str();
    let map_pg = |ctx: &str, e: tokio_postgres::Error| {
        CatalogError::Storage(format!("{ctx}: {}", cfg.scrub(&format_pg_error(&e))))
    };

    for table in [
        "collection_items",
        "collections",
        "variants",
        "typed_tags",
        "tags",
        "locations",
        "assets",
        "asset_aliases",
        "link_suggestions",
        "actor_watermarks",
    ] {
        let sql = format!("DELETE FROM {table} WHERE catalog_id = $1");
        tx.execute(&sql, &[&cid])
            .await
            .map_err(|e| map_pg(&format!("clear Postgres {table}"), e))?;
    }

    for (from_key, reg) in &state.aliases {
        let from_hex = from_key.as_asset_id().to_hex();
        let to_hex = reg.value.to_id.to_hex();
        let reason = reg.value.reason.as_deref();
        let crdt_json = Json(reg);
        tx.execute(
            "INSERT INTO asset_aliases (catalog_id, from_id, to_id, reason, crdt_state)
             VALUES ($1, $2, $3, $4, $5)",
            &[&cid, &from_hex, &to_hex, &reason, &crdt_json],
        )
        .await
        .map_err(|e| map_pg("insert Postgres asset_alias", e))?;
    }

    for (sid, ls_crdt) in &state.link_suggestions {
        let (target_hex, inc_hex, status_str, conf) = if let Some(resolved) = ls_crdt.resolve() {
            (
                resolved.target_asset_id.to_hex(),
                resolved.incoming_asset_id.to_hex(),
                resolved.status.as_str(),
                resolved.confidence,
            )
        } else {
            let status_str = ls_crdt
                .resolution
                .as_ref()
                .map_or("pending", |r| r.value.as_str());
            (String::new(), String::new(), status_str, 0.0f32)
        };
        let crdt_json = Json(ls_crdt);
        tx.execute(
            "INSERT INTO link_suggestions (catalog_id, suggestion_id, target_asset_id, incoming_asset_id, status, confidence, crdt_state)
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
            &[
                &cid,
                &sid,
                &target_hex,
                &inc_hex,
                &status_str,
                &conf,
                &crdt_json,
            ],
        )
        .await
        .map_err(|e| map_pg("insert Postgres link_suggestion", e))?;
    }

    for (actor, ts) in &state.actor_watermarks {
        let logical_i64 = i64::from(ts.logical);
        tx.execute(
            "INSERT INTO actor_watermarks (catalog_id, actor_id, wall_ms, logical) VALUES ($1, $2, $3, $4)",
            &[&cid, &actor.as_str(), &ts.wall_ms, &logical_i64],
        )
        .await
        .map_err(|e| map_pg("insert Postgres watermark", e))?;
    }

    let mut asset_collections: BTreeMap<AssetKey, BTreeSet<String>> = BTreeMap::new();
    for (col_id, cc) in &state.collections {
        let crdt_json = Json(cc);
        if let Some(col) = cc.resolve(col_id.clone()) {
            let kind_json = Json(&col.kind);
            let role_val = serde_json::to_string(&col.role)?;
            let role_str = role_val.trim_matches('"');
            let parent = col.parent_id.as_ref().map(|p| p.as_str());
            tx.execute(
                "INSERT INTO collections (catalog_id, collection_id, active, name, parent_id, role, sort_order, kind_payload, crdt_state)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
                &[
                    &cid,
                    &col.id.as_str(),
                    &true,
                    &col.name,
                    &parent,
                    &role_str,
                    &col.sort_order,
                    &kind_json,
                    &crdt_json,
                ],
            )
            .await
            .map_err(|e| map_pg("insert Postgres collection", e))?;

            if let CollectionKind::Static { items } = &col.kind {
                for (pos, vref) in items.iter().enumerate() {
                    let pos_i32 = i32::try_from(pos).unwrap_or(i32::MAX);
                    let aid_hex = vref.asset_id.to_hex();
                    tx.execute(
                        "INSERT INTO collection_items (catalog_id, collection_id, asset_id, variant_id, position)
                         VALUES ($1, $2, $3, $4, $5)
                         ON CONFLICT DO NOTHING",
                        &[&cid, &col.id.as_str(), &aid_hex, &vref.variant_id.as_str(), &pos_i32],
                    )
                    .await
                    .map_err(|e| map_pg("insert Postgres collection_item", e))?;
                    asset_collections
                        .entry(AssetKey(vref.asset_id))
                        .or_default()
                        .insert(col.name.clone());
                }
            }
        } else {
            let name = cc
                .name
                .as_ref()
                .map_or_else(|| col_id.to_string(), |r| r.value.clone());
            let empty_kind = serde_json::json!({"kind": "container"});
            tx.execute(
                "INSERT INTO collections (catalog_id, collection_id, active, name, parent_id, role, sort_order, kind_payload, crdt_state)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)",
                &[
                    &cid,
                    &col_id.as_str(),
                    &false,
                    &name,
                    &Option::<&str>::None,
                    &"album",
                    &0i64,
                    &Json(&empty_kind),
                    &crdt_json,
                ],
            )
            .await
            .map_err(|e| map_pg("insert Postgres tombstoned collection", e))?;
        }
    }

    for (key, ac) in &state.assets {
        let aid = key.as_asset_id();
        let aid_hex = aid.to_hex();
        let crdt_json = Json(ac);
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
                let meta_json = serde_json::json!({
                    "present": loc.present,
                    "byte_len": loc.byte_len,
                    "mtime_ns": loc.mtime_ns,
                });
                let byte_len = loc.byte_len.map(|n| i64::try_from(n).unwrap_or(i64::MAX));
                let sidecar_path = loc.sidecar_path.as_ref().map(|p| p.as_str());
                let sidecar_b3 = loc.sidecar_blake3.map(|h| h.to_hex());
                tx.execute(
                    "INSERT INTO locations (catalog_id, asset_id, endpoint_uri, rel_path, present, byte_len, mtime_ns, sidecar_path, sidecar_blake3, meta)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
                    &[
                        &cid,
                        &aid_hex,
                        &loc.endpoint_uri.as_str(),
                        &rel,
                        &loc.present,
                        &byte_len,
                        &loc.mtime_ns,
                        &sidecar_path,
                        &sidecar_b3,
                        &Json(&meta_json),
                    ],
                )
                .await
                .map_err(|e| map_pg("insert Postgres location", e))?;
            }

            let filename_vec: Vec<String> = filenames.into_iter().collect();
            let tag_vec: Vec<String> = asset
                .metadata
                .tags
                .iter()
                .map(|t| t.as_str().to_owned())
                .collect();
            for tag in &asset.metadata.tags {
                let segments: Vec<String> = tag.segments().map(|s| s.to_owned()).collect();
                tx.execute(
                    "INSERT INTO tags (catalog_id, asset_id, tag_path, segments) VALUES ($1, $2, $3, $4)",
                    &[&cid, &aid_hex, &tag.as_str(), &segments],
                )
                .await
                .map_err(|e| map_pg("insert Postgres tag", e))?;
            }

            for pt in &project_asset_typed_tags(&asset) {
                let key_str = pt.key.canonical_key();
                let kind_str = pt.value.kind().as_str();
                let (text_val, num_val, ts_ms, lat, lon) = match &pt.value {
                    TagValue::Keyword { value } => (Some(value.clone()), None, None, None, None),
                    TagValue::Number { value, .. } => (None, Some(*value), None, None, None),
                    TagValue::Timestamp { utc_ms, .. } => (None, None, Some(*utc_ms), None, None),
                    TagValue::Geo { lat, lon, .. } => (None, None, None, Some(*lat), Some(*lon)),
                };
                tx.execute(
                    "INSERT INTO typed_tags (catalog_id, asset_id, key, namespace, kind, text_val, num_val, ts_ms, lat, lon, source, confidence)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
                    &[
                        &cid,
                        &aid_hex,
                        &key_str,
                        &pt.key.namespace(),
                        &kind_str,
                        &text_val,
                        &num_val,
                        &ts_ms,
                        &lat,
                        &lon,
                        &pt.source.as_str(),
                        &pt.confidence,
                    ],
                )
                .await
                .map_err(|e| map_pg("insert Postgres typed_tag", e))?;
            }

            for var in asset.variants.values() {
                let edit_json = Json(&var.edit_delta);
                let fp_json = Json(&var.foreign_passthrough);
                tx.execute(
                    "INSERT INTO variants (catalog_id, asset_id, variant_id, name, is_master, look_profile_id, edit_delta, foreign_passthrough)
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
                    &[
                        &cid,
                        &aid_hex,
                        &var.id.as_str(),
                        &var.name,
                        &var.is_master,
                        &var.look_profile_id,
                        &edit_json,
                        &fp_json,
                    ],
                )
                .await
                .map_err(|e| map_pg("insert Postgres variant", e))?;
            }

            let col_vec: Vec<String> = asset_collections
                .get(&AssetKey(aid))
                .map(|s| s.iter().cloned().collect())
                .unwrap_or_default();
            let rating_i16 = i16::from(asset.metadata.rating.as_i8());
            let color_str = asset.metadata.color_label.as_ref().map(|c| c.as_str());
            tx.execute(
                "INSERT INTO assets (catalog_id, asset_id, active, rating, flag, color_label, title, description, camera_make, camera_model, lens, capture_time, filenames, tags_list, collections_list, locations_list, crdt_state)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15, $16, $17)",
                &[
                    &cid,
                    &aid_hex,
                    &true,
                    &rating_i16,
                    &asset.metadata.flag.as_str(),
                    &color_str,
                    &asset.metadata.title,
                    &asset.metadata.description,
                    &asset.metadata.camera_make,
                    &asset.metadata.camera_model,
                    &asset.metadata.lens,
                    &asset.metadata.capture_time,
                    &Json(&filename_vec),
                    &Json(&tag_vec),
                    &Json(&col_vec),
                    &Json(&locs),
                    &crdt_json,
                ],
            )
            .await
            .map_err(|e| map_pg("insert Postgres asset", e))?;
        } else {
            let empty_arr: Vec<String> = Vec::new();
            tx.execute(
                "INSERT INTO assets (catalog_id, asset_id, active, rating, flag, filenames, tags_list, collections_list, locations_list, crdt_state)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)",
                &[
                    &cid,
                    &aid_hex,
                    &false,
                    &0i16,
                    &"none",
                    &Json(&empty_arr),
                    &Json(&empty_arr),
                    &Json(&empty_arr),
                    &Json(&empty_arr),
                    &crdt_json,
                ],
            )
            .await
            .map_err(|e| map_pg("insert Postgres tombstoned asset", e))?;
        }
    }

    let ext = CatalogStateExt::from_state(state);
    let ext_json = serde_json::to_string(&ext)?;
    tx.execute(
        "INSERT INTO library_meta (catalog_id, key, value) VALUES ($1, 'state_ext_v1', $2)
         ON CONFLICT (catalog_id, key) DO UPDATE SET value = EXCLUDED.value",
        &[&cid, &ext_json],
    )
    .await
    .map_err(|e| map_pg("upsert Postgres state_ext_v1", e))?;

    Ok(())
}

impl CatalogStore for PostgresCatalogStore {
    fn catalog_id(&self) -> Result<String> {
        Ok(self.config.catalog_id.clone())
    }

    fn append_events(&self, events: &[CatalogEvent]) -> Result<usize> {
        for ev in events {
            ev.validate()?;
        }
        if events.is_empty() {
            return Ok(0);
        }
        let cfg = self.config.clone();
        let events_owned = events.to_vec();
        block_on_pg(async move {
            let mut client = connect_pg_client(&cfg).await?;
            tokio::time::timeout(DEFAULT_OP_TIMEOUT, async {
                let tx = client
                    .build_transaction()
                    .isolation_level(IsolationLevel::ReadCommitted)
                    .start()
                    .await
                    .map_err(|e| {
                        CatalogError::Storage(format!(
                            "begin Postgres tx: {}",
                            cfg.scrub(&format_pg_error(&e))
                        ))
                    })?;

                // Serialize concurrent writers for the same catalog_id across transactions.
                tx.execute(
                    "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
                    &[&cfg.catalog_id],
                )
                .await
                .map_err(|e| {
                    CatalogError::Storage(format!(
                        "acquire Postgres catalog lock: {}",
                        cfg.scrub(&format_pg_error(&e))
                    ))
                })?;

                let mut newly_inserted = Vec::new();
                for ev in &events_owned {
                    let logical_i64 = i64::from(ev.ts.logical);
                    let row_opt = tx
                        .query_opt(
                            "INSERT INTO catalog_events (catalog_id, actor_id, wall_ms, logical, op_kind, payload)
                             VALUES ($1, $2, $3, $4, $5, $6)
                             ON CONFLICT (catalog_id, actor_id, wall_ms, logical) DO NOTHING
                             RETURNING 1",
                            &[
                                &cfg.catalog_id,
                                &ev.ts.actor_id.as_str(),
                                &ev.ts.wall_ms,
                                &logical_i64,
                                &op_kind_name(&ev.op),
                                &Json(ev),
                            ],
                        )
                        .await
                        .map_err(|e| {
                            CatalogError::Storage(format!(
                                "insert Postgres catalog_event: {}",
                                cfg.scrub(&format_pg_error(&e))
                            ))
                        })?;
                    if row_opt.is_some() {
                        newly_inserted.push(ev.clone());
                    } else {
                        // Verify existing event matches identically rather than silently dropping a
                        // conflicting operation under the same HLC key.
                        let existing_row = tx
                            .query_one(
                                "SELECT payload FROM catalog_events
                                 WHERE catalog_id = $1 AND actor_id = $2 AND wall_ms = $3 AND logical = $4",
                                &[
                                    &cfg.catalog_id,
                                    &ev.ts.actor_id.as_str(),
                                    &ev.ts.wall_ms,
                                    &logical_i64,
                                ],
                            )
                            .await
                            .map_err(|e| {
                                CatalogError::Storage(format!(
                                    "verify Postgres duplicate catalog_event: {}",
                                    cfg.scrub(&format_pg_error(&e))
                                ))
                            })?;
                        let existing_ev: Json<CatalogEvent> = existing_row
                            .try_get(0)
                            .map_err(|e| CatalogError::Storage(cfg.scrub(&format_pg_error(&e))))?;
                        if &existing_ev.0 != ev {
                            return Err(CatalogError::Conflict(format!(
                                "conflicting catalog event at HLC {:?}",
                                ev.ts
                            )));
                        }
                    }
                }

                if !newly_inserted.is_empty() {
                    let mut state = load_state_pg_tx(&tx, &cfg).await?;
                    state.apply_events(&newly_inserted)?;
                    write_state_pg_tx(&tx, &state, &cfg).await?;
                }
                tx.commit().await.map_err(|e| {
                    CatalogError::Storage(format!(
                        "commit Postgres tx: {}",
                        cfg.scrub(&format_pg_error(&e))
                    ))
                })?;
                Ok(newly_inserted.len())
            })
            .await
            .map_err(|_| CatalogError::Storage("Postgres append_events timed out".into()))?
        })
    }

    fn pull_events_since(
        &self,
        since_by_actor: &BTreeMap<ActorId, HlcTimestamp>,
    ) -> Result<Vec<CatalogEvent>> {
        let cfg = self.config.clone();
        let since = since_by_actor.clone();
        block_on_pg(async move {
            let client = connect_pg_client(&cfg).await?;
            tokio::time::timeout(DEFAULT_OP_TIMEOUT, async {
                let rows = client
                    .query(
                        "SELECT payload FROM catalog_events WHERE catalog_id = $1 ORDER BY wall_ms ASC, logical ASC, actor_id ASC",
                        &[&cfg.catalog_id],
                    )
                    .await
                    .map_err(|e| {
                        CatalogError::Storage(format!(
                            "pull Postgres events: {}",
                            cfg.scrub(&format_pg_error(&e))
                        ))
                    })?;
                let mut out = Vec::new();
                for row in rows {
                    let ev_val: Json<CatalogEvent> = row
                        .try_get(0)
                        .map_err(|e| CatalogError::Storage(cfg.scrub(&format_pg_error(&e))))?;
                    ev_val.0.validate()?;
                    if is_event_newer_than(&ev_val.0.ts, &since) {
                        out.push(ev_val.0);
                    }
                }
                Ok(out)
            })
            .await
            .map_err(|_| CatalogError::Storage("Postgres pull_events_since timed out".into()))?
        })
    }

    fn load_state(&self) -> Result<CatalogState> {
        let cfg = self.config.clone();
        block_on_pg(async move {
            let mut client = connect_pg_client(&cfg).await?;
            tokio::time::timeout(DEFAULT_OP_TIMEOUT, async {
                let tx = client
                    .build_transaction()
                    .isolation_level(IsolationLevel::RepeatableRead)
                    .read_only(true)
                    .start()
                    .await
                    .map_err(|e| {
                        CatalogError::Storage(format!(
                            "begin Postgres read tx: {}",
                            cfg.scrub(&format_pg_error(&e))
                        ))
                    })?;
                let state = load_state_pg_tx(&tx, &cfg).await?;
                tx.commit().await.map_err(|e| {
                    CatalogError::Storage(format!(
                        "commit Postgres read tx: {}",
                        cfg.scrub(&format_pg_error(&e))
                    ))
                })?;
                Ok(state)
            })
            .await
            .map_err(|_| CatalogError::Storage("Postgres load_state timed out".into()))?
        })
    }

    fn search_with_query(&self, query: &CatalogSearchQuery) -> Result<Vec<CatalogSearchHit>> {
        let cfg = self.config.clone();
        let query_owned = query.clone();
        block_on_pg(async move {
            let client = connect_pg_client(&cfg).await?;
            tokio::time::timeout(DEFAULT_OP_TIMEOUT, async {
                search_pg_client(&client, &cfg, &query_owned).await
            })
            .await
            .map_err(|_| CatalogError::Storage("Postgres search timed out".into()))?
        })
    }

    fn search_with_predicate(
        &self,
        query: &CatalogPredicateQuery,
    ) -> Result<Vec<CatalogSearchHit>> {
        let cfg = self.config.clone();
        let query_owned = query.clone();
        block_on_pg(async move {
            let client = connect_pg_client(&cfg).await?;
            tokio::time::timeout(DEFAULT_OP_TIMEOUT, async {
                search_pg_predicate_client(&client, &cfg, &query_owned).await
            })
            .await
            .map_err(|_| CatalogError::Storage("Postgres predicate search timed out".into()))?
        })
    }
}

/// Typed bound parameter for [`build_postgres_predicate_sql`].
#[derive(Debug, Clone, PartialEq)]
pub enum PgParam {
    /// `TEXT`
    Text(String),
    /// `SMALLINT`
    I16(i16),
    /// `BIGINT`
    I64(i64),
    /// `DOUBLE PRECISION`
    F64(f64),
    /// `REAL`
    F32(f32),
    /// `TEXT[]`
    TextArray(Vec<String>),
}

impl PgParam {
    fn as_tosql(&self) -> &(dyn ToSql + Sync) {
        match self {
            Self::Text(s) => s,
            Self::I16(v) => v,
            Self::I64(v) => v,
            Self::F64(v) => v,
            Self::F32(v) => v,
            Self::TextArray(v) => v,
        }
    }
}

struct PgSqlBuilder {
    params: Vec<PgParam>,
}

impl PgSqlBuilder {
    fn new(catalog_id: &str) -> Self {
        Self {
            params: vec![PgParam::Text(catalog_id.to_owned())],
        }
    }

    fn push(&mut self, param: PgParam) -> String {
        self.params.push(param);
        format!("${}", self.params.len())
    }

    fn prov_clause(&mut self, prov: Option<ProvenanceKind>, alias: &str) -> String {
        match prov {
            None => format!("{alias}.source != 'rejected'"),
            Some(p) => {
                let ph = self.push(PgParam::Text(p.as_str().to_owned()));
                format!("{alias}.source = {ph}")
            }
        }
    }

    fn num_cmp(&mut self, op: NumberOp, col: &str, val: f64) -> String {
        let ph = self.push(PgParam::F64(val));
        match op {
            NumberOp::Lt => format!("{col} < {ph}"),
            NumberOp::Lte => format!("{col} <= {ph}"),
            NumberOp::Eq => format!("ABS({col} - {ph}) <= 1e-9"),
            NumberOp::Neq => format!("ABS({col} - {ph}) > 1e-9"),
            NumberOp::Gte => format!("{col} >= {ph}"),
            NumberOp::Gt => format!("{col} > {ph}"),
        }
    }

    fn int_cmp(&mut self, op: NumberOp, col: &str, val: i64) -> String {
        let ph = self.push(PgParam::I64(val));
        let sym = match op {
            NumberOp::Lt => "<",
            NumberOp::Lte => "<=",
            NumberOp::Eq => "=",
            NumberOp::Neq => "!=",
            NumberOp::Gte => ">=",
            NumberOp::Gt => ">",
        };
        format!("{col} {sym} {ph}")
    }

    fn compile_pred(&mut self, pred: &SmartPredicate) -> Result<String> {
        match pred {
            SmartPredicate::And(items) => {
                if items.is_empty() {
                    return Ok("TRUE".to_owned());
                }
                let mut parts = Vec::with_capacity(items.len());
                for it in items {
                    parts.push(self.compile_pred(it)?);
                }
                Ok(format!("({})", parts.join(" AND ")))
            }
            SmartPredicate::Or(items) => {
                if items.is_empty() {
                    return Ok("FALSE".to_owned());
                }
                let mut parts = Vec::with_capacity(items.len());
                for it in items {
                    parts.push(self.compile_pred(it)?);
                }
                Ok(format!("({})", parts.join(" OR ")))
            }
            SmartPredicate::Not(inner) => {
                let sub = self.compile_pred(inner)?;
                Ok(format!("(NOT ({sub}))"))
            }
            SmartPredicate::RatingGte(r) => {
                let ph = self.push(PgParam::I16(i16::from(r.as_i8())));
                Ok(format!("assets.rating >= {ph}"))
            }
            SmartPredicate::RatingEq(r) => {
                let ph = self.push(PgParam::I16(i16::from(r.as_i8())));
                Ok(format!("assets.rating = {ph}"))
            }
            SmartPredicate::FlagIs(f) => {
                let ph = self.push(PgParam::Text(f.as_str().to_owned()));
                Ok(format!("assets.flag = {ph}"))
            }
            SmartPredicate::ColorLabelIs(c) => {
                let ph = self.push(PgParam::Text(c.canonical_key()));
                Ok(format!(
                    "(assets.color_label IS NOT NULL AND LOWER(assets.color_label) = LOWER({ph}))"
                ))
            }
            SmartPredicate::HasTag(tp) => {
                let ph = self.push(PgParam::Text(tp.as_str().to_owned()));
                Ok(format!(
                    "(EXISTS (SELECT 1 FROM tags t WHERE t.catalog_id = assets.catalog_id AND t.asset_id = assets.asset_id AND LOWER(t.tag_path) = LOWER({ph})) OR EXISTS (SELECT 1 FROM typed_tags tt WHERE tt.catalog_id = assets.catalog_id AND tt.asset_id = assets.asset_id AND tt.namespace = 'kw' AND tt.source != 'rejected' AND LOWER(tt.text_val) = LOWER({ph})))"
                ))
            }
            SmartPredicate::TagSubtree(root) => {
                let ph = self.push(PgParam::Text(root.as_str().to_owned()));
                Ok(format!(
                    "(EXISTS (SELECT 1 FROM tags t WHERE t.catalog_id = assets.catalog_id AND t.asset_id = assets.asset_id AND (LOWER(t.tag_path) = LOWER({ph}) OR starts_with(LOWER(t.tag_path), LOWER({ph}) || '|'))) OR EXISTS (SELECT 1 FROM typed_tags tt WHERE tt.catalog_id = assets.catalog_id AND tt.asset_id = assets.asset_id AND tt.namespace = 'kw' AND tt.source != 'rejected' AND (LOWER(tt.text_val) = LOWER({ph}) OR starts_with(LOWER(tt.text_val), LOWER({ph}) || '|'))))"
                ))
            }
            SmartPredicate::CameraContains(q) => {
                let ph = self.push(PgParam::Text(q.clone()));
                Ok(format!(
                    "(strpos(LOWER(coalesce(assets.camera_make, '')), LOWER({ph})) > 0 OR strpos(LOWER(coalesce(assets.camera_model, '')), LOWER({ph})) > 0)"
                ))
            }
            SmartPredicate::LensContains(q) => {
                let ph = self.push(PgParam::Text(q.clone()));
                Ok(format!(
                    "(assets.lens IS NOT NULL AND strpos(LOWER(assets.lens), LOWER({ph})) > 0)"
                ))
            }
            SmartPredicate::EndpointPrefix(prefix) => {
                let ph = self.push(PgParam::Text(prefix.clone()));
                Ok(format!(
                    "EXISTS (SELECT 1 FROM locations l WHERE l.catalog_id = assets.catalog_id AND l.asset_id = assets.asset_id AND starts_with(l.endpoint_uri, {ph}))"
                ))
            }
            SmartPredicate::LocationContains(needle) => {
                let ph = self.push(PgParam::Text(needle.clone()));
                Ok(format!(
                    "EXISTS (SELECT 1 FROM locations l WHERE l.catalog_id = assets.catalog_id AND l.asset_id = assets.asset_id AND strpos(LOWER(rtrim(l.endpoint_uri, '/') || '/' || l.rel_path), LOWER({ph})) > 0)"
                ))
            }
            SmartPredicate::HasPresentLocation(want) => {
                if *want {
                    Ok("EXISTS (SELECT 1 FROM locations l WHERE l.catalog_id = assets.catalog_id AND l.asset_id = assets.asset_id AND l.present = TRUE)".to_owned())
                } else {
                    Ok("NOT EXISTS (SELECT 1 FROM locations l WHERE l.catalog_id = assets.catalog_id AND l.asset_id = assets.asset_id AND l.present = TRUE)".to_owned())
                }
            }
            SmartPredicate::CopiesCmp { op, count } => {
                let lhs = "(SELECT COUNT(*) FROM locations l WHERE l.catalog_id = assets.catalog_id AND l.asset_id = assets.asset_id)";
                Ok(self.int_cmp(*op, lhs, i64::from(*count)))
            }
            SmartPredicate::TextQuery(raw) => match tokenize_search_text(raw) {
                None => Ok("TRUE".to_owned()),
                Some(toks) if toks.is_empty() => Ok("FALSE".to_owned()),
                Some(toks) => {
                    let ph = self.push(PgParam::TextArray(toks));
                    Ok(format!(
                        "NOT EXISTS (
                            SELECT 1 FROM unnest({ph}::TEXT[]) AS tok
                            WHERE strpos(
                                LOWER(concat_ws(
                                    ' ',
                                    assets.asset_id,
                                    assets.filenames::text,
                                    coalesce(assets.title, ''),
                                    coalesce(assets.description, ''),
                                    translate(assets.tags_list::text, '|', ' '),
                                    coalesce((SELECT string_agg(translate(tt.text_val, '|', ' '), ' ')
                                              FROM typed_tags tt
                                              WHERE tt.catalog_id = assets.catalog_id
                                                AND tt.asset_id = assets.asset_id
                                                AND tt.kind = 'keyword'
                                                AND tt.source != 'rejected'
                                                AND tt.namespace IN ('kw', 'person', 'geo', 'semantic')), ''),
                                    assets.collections_list::text,
                                    assets.locations_list::text,
                                    coalesce(assets.camera_make, ''),
                                    coalesce(assets.camera_model, ''),
                                    coalesce(assets.lens, '')
                                )),
                                tok
                            ) = 0
                        )"
                    ))
                }
            },
            SmartPredicate::NumberCmp {
                key,
                op,
                value,
                provenance,
            } => {
                let k_ph = self.push(PgParam::Text(key.canonical_key()));
                let prov_sql = self.prov_clause(*provenance, "tt");
                let cmp_sql = self.num_cmp(*op, "tt.num_val", *value);
                Ok(format!(
                    "EXISTS (SELECT 1 FROM typed_tags tt WHERE tt.catalog_id = assets.catalog_id AND tt.asset_id = assets.asset_id AND tt.key = {k_ph} AND tt.kind = 'number' AND {prov_sql} AND {cmp_sql})"
                ))
            }
            SmartPredicate::TimestampCmp {
                key,
                op,
                utc_ms,
                provenance,
            } => {
                let k_ph = self.push(PgParam::Text(key.canonical_key()));
                let prov_sql = self.prov_clause(*provenance, "tt");
                let cmp_sql = self.int_cmp(*op, "tt.ts_ms", *utc_ms);
                Ok(format!(
                    "EXISTS (SELECT 1 FROM typed_tags tt WHERE tt.catalog_id = assets.catalog_id AND tt.asset_id = assets.asset_id AND tt.key = {k_ph} AND tt.kind = 'timestamp' AND {prov_sql} AND {cmp_sql})"
                ))
            }
            SmartPredicate::TimestampRange {
                key,
                start_utc_ms,
                end_utc_ms,
                end_inclusive,
                provenance,
            } => {
                let k_ph = self.push(PgParam::Text(key.canonical_key()));
                let prov_sql = self.prov_clause(*provenance, "tt");
                let mut bounds = Vec::new();
                if let Some(s) = start_utc_ms {
                    let ph = self.push(PgParam::I64(*s));
                    bounds.push(format!("tt.ts_ms >= {ph}"));
                }
                if let Some(e) = end_utc_ms {
                    let ph = self.push(PgParam::I64(*e));
                    let sym = if *end_inclusive { "<=" } else { "<" };
                    bounds.push(format!("tt.ts_ms {sym} {ph}"));
                }
                let bound_sql = if bounds.is_empty() {
                    "TRUE".to_owned()
                } else {
                    bounds.join(" AND ")
                };
                Ok(format!(
                    "EXISTS (SELECT 1 FROM typed_tags tt WHERE tt.catalog_id = assets.catalog_id AND tt.asset_id = assets.asset_id AND tt.key = {k_ph} AND tt.kind = 'timestamp' AND {prov_sql} AND {bound_sql})"
                ))
            }
            SmartPredicate::KeywordMatch {
                key,
                mode,
                value,
                provenance,
            } => {
                let key_col_sql = if key.name() == "*" {
                    let ns_ph = self.push(PgParam::Text(key.namespace().to_owned()));
                    format!("tt.namespace = {ns_ph}")
                } else {
                    let k_ph = self.push(PgParam::Text(key.canonical_key()));
                    format!("tt.key = {k_ph}")
                };
                let prov_sql = self.prov_clause(*provenance, "tt");
                let v_ph = self.push(PgParam::Text(value.clone()));
                let val_sql = match mode {
                    KeywordMatchMode::Exact => format!("LOWER(tt.text_val) = LOWER({v_ph})"),
                    KeywordMatchMode::Subtree => format!(
                        "(LOWER(tt.text_val) = LOWER({v_ph}) OR starts_with(LOWER(tt.text_val), LOWER({v_ph}) || '|'))"
                    ),
                    KeywordMatchMode::Contains => {
                        format!("strpos(LOWER(tt.text_val), LOWER({v_ph})) > 0")
                    }
                };
                Ok(format!(
                    "EXISTS (SELECT 1 FROM typed_tags tt WHERE tt.catalog_id = assets.catalog_id AND tt.asset_id = assets.asset_id AND {key_col_sql} AND tt.kind = 'keyword' AND {prov_sql} AND {val_sql})"
                ))
            }
            SmartPredicate::GeoRadius {
                lat,
                lon,
                radius_meters,
            } => {
                let lat_ph = self.push(PgParam::F64(*lat));
                let lon_ph = self.push(PgParam::F64(*lon));
                let rad_ph = self.push(PgParam::F64(*radius_meters));
                Ok(format!(
                    "EXISTS (SELECT 1 FROM typed_tags tt WHERE tt.catalog_id = assets.catalog_id AND tt.asset_id = assets.asset_id AND tt.kind = 'geo' AND tt.source != 'rejected' AND (2.0 * 6371000.0 * asin(least(1.0, sqrt(power(sin(radians(tt.lat - {lat_ph}) / 2.0), 2) + cos(radians({lat_ph})) * cos(radians(tt.lat)) * power(sin(radians(tt.lon - {lon_ph}) / 2.0), 2))))) <= {rad_ph})"
                ))
            }
            SmartPredicate::PersonMatch { query, provenance } => {
                let q = query.trim();
                if q.eq_ignore_ascii_case("unassigned") {
                    let p1 = self.prov_clause(*provenance, "tt");
                    let p2 = self.prov_clause(*provenance, "tt2");
                    return Ok(format!(
                        "(EXISTS (SELECT 1 FROM typed_tags tt WHERE tt.catalog_id = assets.catalog_id AND tt.asset_id = assets.asset_id AND tt.key = 'pass|unnamed_faces' AND tt.kind = 'number' AND {p1} AND tt.num_val > 0.0) OR EXISTS (SELECT 1 FROM typed_tags tt2 WHERE tt2.catalog_id = assets.catalog_id AND tt2.asset_id = assets.asset_id AND tt2.namespace = 'person' AND {p2} AND starts_with(LOWER(substr(tt2.key, 8)), 'cluster:')))"
                    ));
                }
                let prov_sql = self.prov_clause(*provenance, "tt");
                if q == "*" {
                    return Ok(format!(
                        "EXISTS (SELECT 1 FROM typed_tags tt WHERE tt.catalog_id = assets.catalog_id AND tt.asset_id = assets.asset_id AND tt.namespace = 'person' AND {prov_sql} AND NOT starts_with(LOWER(substr(tt.key, 8)), 'cluster:'))"
                    ));
                }
                let q_ph = self.push(PgParam::Text(q.to_owned()));
                Ok(format!(
                    "EXISTS (SELECT 1 FROM typed_tags tt WHERE tt.catalog_id = assets.catalog_id AND tt.asset_id = assets.asset_id AND tt.namespace = 'person' AND {prov_sql} AND (LOWER(substr(tt.key, 8)) = LOWER({q_ph}) OR (tt.text_val IS NOT NULL AND LOWER(tt.text_val) = LOWER({q_ph}))))"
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
                let mut conds = vec![
                    "tt.catalog_id = assets.catalog_id".to_owned(),
                    "tt.asset_id = assets.asset_id".to_owned(),
                ];
                if let Some(ns) = namespace {
                    let ph = self.push(PgParam::Text(ns.clone()));
                    conds.push(format!("tt.namespace = {ph}"));
                }
                if let Some(src) = source {
                    let ph = self.push(PgParam::Text(src.as_str().to_owned()));
                    conds.push(format!("tt.source = {ph}"));
                } else if min_confidence.is_none() && max_confidence.is_none() {
                    conds.push("tt.source != 'rejected'".to_owned());
                }
                if let Some(min_c) = min_confidence {
                    let ph = self.push(PgParam::F32(*min_c));
                    let sym = if *min_inclusive { ">=" } else { ">" };
                    conds.push(format!(
                        "tt.confidence IS NOT NULL AND tt.confidence {sym} {ph}"
                    ));
                }
                if let Some(max_c) = max_confidence {
                    let ph = self.push(PgParam::F32(*max_c));
                    let sym = if *max_inclusive { "<=" } else { "<" };
                    conds.push(format!(
                        "tt.confidence IS NOT NULL AND tt.confidence {sym} {ph}"
                    ));
                }
                Ok(format!(
                    "EXISTS (SELECT 1 FROM typed_tags tt WHERE {})",
                    conds.join(" AND ")
                ))
            }
            SmartPredicate::CollectionMatch(needle) => {
                let ph = self.push(PgParam::Text(needle.trim().to_owned()));
                Ok(format!(
                    "EXISTS (SELECT 1 FROM collection_items ci JOIN collections c ON c.catalog_id = ci.catalog_id AND c.collection_id = ci.collection_id WHERE ci.catalog_id = assets.catalog_id AND ci.asset_id = assets.asset_id AND c.active = TRUE AND (LOWER(c.name) = LOWER({ph}) OR c.collection_id = {ph}))"
                ))
            }
            SmartPredicate::HasField(field) => Ok(match field {
                AssetFieldKind::Gps => {
                    "EXISTS (SELECT 1 FROM typed_tags tt WHERE tt.catalog_id = assets.catalog_id AND tt.asset_id = assets.asset_id AND tt.kind = 'geo' AND tt.source != 'rejected')".to_owned()
                }
                AssetFieldKind::Regions => {
                    "EXISTS (SELECT 1 FROM typed_tags tt WHERE tt.catalog_id = assets.catalog_id AND tt.asset_id = assets.asset_id AND tt.source != 'rejected' AND (tt.namespace IN ('region', 'person') OR (tt.key = 'pass|face_count' AND tt.num_val > 0.0)))".to_owned()
                }
                AssetFieldKind::Title => {
                    "(assets.title IS NOT NULL AND btrim(assets.title) != '')".to_owned()
                }
                AssetFieldKind::Description => {
                    "(assets.description IS NOT NULL AND btrim(assets.description) != '')".to_owned()
                }
                AssetFieldKind::Tags => {
                    "(EXISTS (SELECT 1 FROM tags t WHERE t.catalog_id = assets.catalog_id AND t.asset_id = assets.asset_id) OR EXISTS (SELECT 1 FROM typed_tags tt WHERE tt.catalog_id = assets.catalog_id AND tt.asset_id = assets.asset_id AND tt.source IN ('human', 'auto')))".to_owned()
                }
                AssetFieldKind::CaptureTime => {
                    "(assets.capture_time IS NOT NULL OR EXISTS (SELECT 1 FROM typed_tags tt WHERE tt.catalog_id = assets.catalog_id AND tt.asset_id = assets.asset_id AND tt.key = 'time|captured' AND tt.source != 'rejected'))".to_owned()
                }
                AssetFieldKind::Camera => {
                    "(assets.camera_make IS NOT NULL OR assets.camera_model IS NOT NULL)".to_owned()
                }
                AssetFieldKind::Lens => "assets.lens IS NOT NULL".to_owned(),
                AssetFieldKind::ColorLabel => "assets.color_label IS NOT NULL".to_owned(),
                AssetFieldKind::Location => {
                    "EXISTS (SELECT 1 FROM locations l WHERE l.catalog_id = assets.catalog_id AND l.asset_id = assets.asset_id)".to_owned()
                }
                AssetFieldKind::PresentLocation => {
                    "EXISTS (SELECT 1 FROM locations l WHERE l.catalog_id = assets.catalog_id AND l.asset_id = assets.asset_id AND l.present = TRUE)".to_owned()
                }
                AssetFieldKind::Named(k) => {
                    let ph = self.push(PgParam::Text(k.canonical_key()));
                    format!(
                        "EXISTS (SELECT 1 FROM typed_tags tt WHERE tt.catalog_id = assets.catalog_id AND tt.asset_id = assets.asset_id AND tt.key = {ph} AND tt.source != 'rejected')"
                    )
                }
            }),
        }
    }
}

/// Builds the parameterized PostgreSQL query and bound parameters for [`CatalogPredicateQuery`].
pub fn build_postgres_predicate_sql(
    catalog_id: &str,
    query: &CatalogPredicateQuery,
) -> Result<(String, Vec<PgParam>)> {
    if let Some(ref pred) = query.predicate {
        pred.validate()?;
    }
    let mut builder = PgSqlBuilder::new(catalog_id);
    let pred_sql = match &query.predicate {
        Some(pred) => builder.compile_pred(pred)?,
        None => "TRUE".to_owned(),
    };
    let cap_join = if query.sort == SearchSort::Captured {
        " LEFT JOIN typed_tags tc ON tc.catalog_id = assets.catalog_id AND tc.asset_id = assets.asset_id AND tc.key = 'time|captured' AND tc.kind = 'timestamp' AND tc.source != 'rejected'"
    } else {
        ""
    };
    let order_sql = match (query.sort, query.desc) {
        (SearchSort::Relevance | SearchSort::Id, false) => "assets.asset_id ASC",
        (SearchSort::Relevance | SearchSort::Id, true) => "assets.asset_id DESC",
        (SearchSort::Rating, false) => "assets.rating ASC, assets.asset_id ASC",
        (SearchSort::Rating, true) => "assets.rating DESC, assets.asset_id ASC",
        (SearchSort::Captured, false) => "tc.ts_ms ASC NULLS LAST, assets.asset_id ASC",
        (SearchSort::Captured, true) => "tc.ts_ms DESC NULLS LAST, assets.asset_id ASC",
    };
    let limit_i64 = i64::try_from(query.effective_limit()).unwrap_or(200);
    let offset_i64 = i64::try_from(query.offset).unwrap_or(i64::MAX);
    let limit_ph = builder.push(PgParam::I64(limit_i64));
    let offset_ph = builder.push(PgParam::I64(offset_i64));

    let sql = format!(
        "SELECT assets.asset_id, assets.filenames, assets.title, assets.description, assets.rating, assets.flag, assets.color_label, assets.tags_list, assets.collections_list, assets.locations_list, assets.camera_make, assets.camera_model, assets.lens, assets.capture_time, \
         COALESCE((SELECT jsonb_agg(rtrim(l.endpoint_uri, '/') || '/' || l.rel_path ORDER BY l.endpoint_uri ASC, l.rel_path ASC) FROM locations l WHERE l.catalog_id = assets.catalog_id AND l.asset_id = assets.asset_id AND l.present = TRUE), '[]'::jsonb) AS present_locations \
         FROM assets{cap_join} \
         WHERE assets.catalog_id = $1 AND assets.active = TRUE AND ({pred_sql}) \
         ORDER BY {order_sql} \
         LIMIT {limit_ph} OFFSET {offset_ph}"
    );
    Ok((sql, builder.params))
}

async fn search_pg_predicate_client(
    client: &Client,
    cfg: &PostgresHubConfig,
    query: &CatalogPredicateQuery,
) -> Result<Vec<CatalogSearchHit>> {
    let (sql, params) = build_postgres_predicate_sql(&cfg.catalog_id, query)?;
    let refs: Vec<&(dyn ToSql + Sync)> = params.iter().map(PgParam::as_tosql).collect();
    let rows = client.query(&sql, &refs).await.map_err(|e| {
        CatalogError::Storage(format!(
            "query Postgres predicate search: {}",
            cfg.scrub(&format_pg_error(&e))
        ))
    })?;
    decode_pg_hit_rows(rows, cfg)
}

fn decode_pg_hit_rows(
    rows: Vec<tokio_postgres::Row>,
    cfg: &PostgresHubConfig,
) -> Result<Vec<CatalogSearchHit>> {
    let mut hits = Vec::with_capacity(rows.len());
    for row in rows {
        let map_col = |col: &str, e: tokio_postgres::Error| {
            CatalogError::Storage(format!(
                "read Postgres column {col}: {}",
                cfg.scrub(&format_pg_error(&e))
            ))
        };
        let aid_hex: String = row.try_get(0).map_err(|e| map_col("asset_id", e))?;
        let filenames: Json<Vec<String>> = row.try_get(1).map_err(|e| map_col("filenames", e))?;
        let title: Option<String> = row.try_get(2).map_err(|e| map_col("title", e))?;
        let description: Option<String> = row.try_get(3).map_err(|e| map_col("description", e))?;
        let rating_i16: i16 = row.try_get(4).map_err(|e| map_col("rating", e))?;
        let flag_raw: String = row.try_get(5).map_err(|e| map_col("flag", e))?;
        let color_raw: Option<String> = row.try_get(6).map_err(|e| map_col("color_label", e))?;
        let raw_tags: Json<Vec<String>> = row.try_get(7).map_err(|e| map_col("tags_list", e))?;
        let collections: Json<Vec<String>> =
            row.try_get(8).map_err(|e| map_col("collections_list", e))?;
        let locations: Json<Vec<String>> =
            row.try_get(9).map_err(|e| map_col("locations_list", e))?;
        let camera_make: Option<String> = row.try_get(10).map_err(|e| map_col("camera_make", e))?;
        let camera_model: Option<String> =
            row.try_get(11).map_err(|e| map_col("camera_model", e))?;
        let lens: Option<String> = row.try_get(12).map_err(|e| map_col("lens", e))?;
        let capture_time: Option<String> =
            row.try_get(13).map_err(|e| map_col("capture_time", e))?;
        let present_locations: Json<Vec<String>> = row
            .try_get(14)
            .map_err(|e| map_col("present_locations", e))?;

        let rating_i8 = i8::try_from(rating_i16).map_err(|_| {
            CatalogError::Storage(format!("out-of-range Postgres rating {rating_i16}"))
        })?;

        let tags = raw_tags
            .0
            .into_iter()
            .map(|t| TagPath::parse(&t))
            .collect::<Result<Vec<_>>>()?;

        hits.push(CatalogSearchHit {
            asset_id: AssetId::from_hex(&aid_hex)?,
            filenames: filenames.0,
            title,
            description,
            rating: Rating::new(rating_i8)?,
            flag: flag_raw.parse()?,
            color_label: color_raw.as_deref().map(ColorLabel::parse).transpose()?,
            tags,
            collections: collections.0,
            locations: locations.0,
            camera_make,
            camera_model,
            lens,
            capture_time,
            present_locations: present_locations.0,
            score: 0.0,
        });
    }
    Ok(hits)
}

async fn search_pg_client(
    client: &Client,
    cfg: &PostgresHubConfig,
    query: &CatalogSearchQuery,
) -> Result<Vec<CatalogSearchHit>> {
    let tokens = match tokenize_search_text(&query.text) {
        None => Vec::new(),
        Some(v) if v.is_empty() => return Ok(Vec::new()),
        Some(v) => v,
    };

    let limit_i64 = i64::try_from(query.effective_limit()).unwrap_or(200);
    let min_rating_i16 = query.min_rating.map(i16::from);
    let flag_str = query.flag.map(|f| f.as_str().to_owned());
    let color_str = query.color_label.as_ref().map(|s| s.trim().to_owned());
    let tag_str = query.tag.as_ref().map(|s| s.trim().to_owned());
    let col_str = query.collection.as_ref().map(|s| s.trim().to_owned());
    let tokens_opt: Option<&[String]> = if tokens.is_empty() {
        None
    } else {
        Some(&tokens)
    };

    let rows = client
        .query(
            "SELECT asset_id, filenames, title, description, rating, flag, color_label, tags_list, collections_list, locations_list, camera_make, camera_model, lens, capture_time,
                    COALESCE((SELECT jsonb_agg(rtrim(l.endpoint_uri, '/') || '/' || l.rel_path ORDER BY l.endpoint_uri ASC, l.rel_path ASC) FROM locations l WHERE l.catalog_id = assets.catalog_id AND l.asset_id = assets.asset_id AND l.present = TRUE), '[]'::jsonb) AS present_locations
             FROM assets
             WHERE catalog_id = $1
               AND active = TRUE
               AND ($2::SMALLINT IS NULL OR rating >= $2)
               AND ($3::TEXT IS NULL OR flag = $3)
               AND ($4::TEXT IS NULL OR (color_label IS NOT NULL AND LOWER(color_label) = LOWER($4)))
               AND ($5::TEXT IS NULL OR EXISTS (
                    SELECT 1 FROM tags t
                    WHERE t.catalog_id = assets.catalog_id
                      AND t.asset_id = assets.asset_id
                      AND (LOWER(t.tag_path) = LOWER($5) OR starts_with(LOWER(t.tag_path), LOWER($5) || '|'))
               ))
               AND ($6::TEXT IS NULL OR EXISTS (
                    SELECT 1 FROM collection_items ci
                    JOIN collections c ON c.catalog_id = ci.catalog_id AND c.collection_id = ci.collection_id
                    WHERE ci.catalog_id = assets.catalog_id
                      AND ci.asset_id = assets.asset_id
                      AND c.active = TRUE
                      AND (LOWER(c.name) = LOWER($6) OR c.collection_id = $6)
               ))
               AND ($7::TEXT[] IS NULL OR NOT EXISTS (
                    SELECT 1 FROM unnest($7::TEXT[]) AS tok
                    WHERE strpos(
                        LOWER(concat_ws(
                            ' ',
                            asset_id,
                            filenames::text,
                            coalesce(title, ''),
                            coalesce(description, ''),
                            translate(tags_list::text, '|', ' '),
                            coalesce((SELECT string_agg(translate(tt.text_val, '|', ' '), ' ')
                                      FROM typed_tags tt
                                      WHERE tt.catalog_id = assets.catalog_id
                                        AND tt.asset_id = assets.asset_id
                                        AND tt.kind = 'keyword'
                                        AND tt.source != 'rejected'
                                        AND tt.namespace IN ('kw', 'person', 'geo', 'semantic')), ''),
                            collections_list::text,
                            locations_list::text,
                            coalesce(camera_make, ''),
                            coalesce(camera_model, ''),
                            coalesce(lens, '')
                        )),
                        tok
                    ) = 0
               ))
             ORDER BY asset_id ASC
             LIMIT $8",
            &[
                &cfg.catalog_id,
                &min_rating_i16,
                &flag_str,
                &color_str,
                &tag_str,
                &col_str,
                &tokens_opt,
                &limit_i64,
            ],
        )
        .await
        .map_err(|e| {
            CatalogError::Storage(format!(
                "query Postgres assets search: {}",
                cfg.scrub(&format_pg_error(&e))
            ))
        })?;

    decode_pg_hit_rows(rows, cfg)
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

impl fmt::Debug for TransportCatalogStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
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
/// and `remote_store` (Postgres or `mudroom-io` hub).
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
