use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use mudroom_catalog::edit::{
    AutoOp, BatchExecOptions, ConflictPolicy, EditPatch, EditSelector, PatchValue, ScalarOp,
    commit_edit_plan, extract_look_profile_from_path, plan_edit_patch, plan_match_look, undo_batch,
};
use mudroom_catalog::library::{RebindLocationOptions, RebindLocationReport, ScanLocationOptions};
use mudroom_catalog::matching::resolve_link_suggestion;
use mudroom_catalog::people::{
    assign_region_person, dismiss_cluster, merge_persons, name_cluster, reject_region,
    split_faces_to_person, summarize_people_and_clusters, sync_asset_regions_to_xmp,
    upsert_face_region,
};
use mudroom_catalog::publish::{
    PublishOffline, PublishRenderPreset, PublishTargetConfig, PublishTargetKind,
    execute_publish_plan, open_builtin_publish_destination, plan_publish,
};
use mudroom_catalog::{
    ActorId, AssetKey, CatalogError, CatalogEvent, CatalogFormat, CatalogOp, CatalogState,
    CollectionId, CollectionKind, CollectionRole, ColorLabel, ConflictResolutionChoice, CropRect,
    DeleteTagMode, EditConflictPolicy, EditDelta, ExportImageFormat, FaceRegion, Flag, HlcClock,
    HlcTimestamp, ImportOptions, IngestOptions, LibraryInitOptions, LibraryMergeOptions,
    LibraryMigrateOptions, LibrarySplitOptions, LibraryStore, MigrateTarget, MirrorDirection,
    PersonId, Rating, RegionId, RegionKind, RegionRect, RegionSplit, RegionSubject, RejectReason,
    SidecarNaming, SmartPredicate, SplitMode, TagCollisionPolicy, TagPath, TagProvenance, Variant,
    VariantId, VariantRef, import_with_format, ingest_paths_into_state, is_ignored_media_filename,
    resolve_library_path, sanitize_publish_uri, sidecar_rel_path, validate_workspace_doc_fields,
};
use mudroom_core::{
    AssetId, EndpointUri, IngestFilterMode, LocationDef, LocationId, LocationKind, LocationRecord,
    LocationUsageRole, MudroomConfig, PathTransform, PathTransformConfig, ReachabilityState,
    RelPath, RepoBackendKind, RepoRemote, RepoRole, ResourcePreset, TransferMode, WatcherId,
    WatcherSpec, WatcherTriggerMode, WorkspaceDoc, normalize_location_uri_prefix, parse_query,
    redact_uri_credentials,
};
use mudroom_io::{
    BatchTransferRequest, HttpConfig, ListingResult, TransportEngine, WatcherDestInput,
    WatcherSourceInput, is_dest_path_available, open_dest_with, open_source_with,
    run_watcher_spec_with_dests,
};
use mudroom_ui_core::{
    BackendEvent, CatalogFormatUi, PlatformCapabilities, PreviewOutputFormat, RouteBuilderState,
    encode_base64,
};
use serde::{Deserialize, Serialize};
use tiny_http::{Header, Method, Request, Response, StatusCode};

use crate::catalog_target::{CatalogTarget, MudroomIoPublishDest};
use crate::redact::Redactor;
use crate::ui::{
    MAX_JSON_BODY_BYTES, ServerState, broadcast_raw_sse_json, broadcast_sse_event,
    build_catalog_redactor, decode_url_segment, error_json, header_value, json_response,
    parse_query_params, read_json_body, record_active_catalog_ctx, scrub_catalog_str,
    validate_no_inline_uri_secrets,
};

#[derive(Debug, Clone)]
struct ApiErr {
    status: u16,
    code: &'static str,
    message: String,
}

impl ApiErr {
    fn bad(msg: impl Into<String>) -> Self {
        Self {
            status: 400,
            code: "bad_request",
            message: msg.into(),
        }
    }

    fn forbidden(msg: impl Into<String>) -> Self {
        Self {
            status: 403,
            code: "forbidden",
            message: msg.into(),
        }
    }

    fn not_found(msg: impl Into<String>) -> Self {
        Self {
            status: 404,
            code: "not_found",
            message: msg.into(),
        }
    }

    fn conflict(code: &'static str, msg: impl Into<String>) -> Self {
        Self {
            status: 409,
            code,
            message: msg.into(),
        }
    }

    fn from_catalog(err: CatalogError) -> Self {
        match err {
            CatalogError::CycleDetected { .. } => Self::conflict("cycle_detected", err.to_string()),
            CatalogError::Conflict(msg) => Self::conflict("conflict", msg),
            CatalogError::NotFound(msg) => Self::not_found(msg),
            other => Self::bad(other.to_string()),
        }
    }
    fn from_anyhow(err: anyhow::Error) -> Self {
        match err.downcast::<CatalogError>() {
            Ok(cat_err) => Self::from_catalog(cat_err),
            Err(other) => Self::bad(other.to_string()),
        }
    }
}

impl From<CatalogError> for ApiErr {
    fn from(err: CatalogError) -> Self {
        Self::from_catalog(err)
    }
}

impl From<anyhow::Error> for ApiErr {
    fn from(err: anyhow::Error) -> Self {
        Self::from_anyhow(err)
    }
}

impl From<String> for ApiErr {
    fn from(message: String) -> Self {
        Self::bad(message)
    }
}

fn api_error_response(
    err: impl Into<ApiErr>,
    redactor: &Redactor,
) -> Response<std::io::Cursor<Vec<u8>>> {
    let err = err.into();
    let clean = scrub_catalog_str(redactor, &err.message);
    json_response(
        err.status,
        &serde_json::json!({
            "error": clean,
            "code": err.code,
        }),
    )
}

fn deserialize_double_option<'de, T, D>(
    deserializer: D,
) -> std::result::Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Ok(Some(Option::<T>::deserialize(deserializer)?))
}

fn read_optional_json_body<T: serde::de::DeserializeOwned + Default>(
    req: &mut Request,
    max_bytes: usize,
) -> std::result::Result<T, (u16, String)> {
    if req.body_length() == Some(0) {
        return Ok(T::default());
    }
    read_json_body::<T>(req, max_bytes)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CullItemDecision {
    pub key: String,
    #[serde(default)]
    pub asset_id: Option<String>,
    #[serde(default)]
    pub flag: Option<String>,
    #[serde(default)]
    pub rating: Option<i8>,
    #[serde(default)]
    pub color_label: Option<String>,
    #[serde(default = "default_true")]
    pub copy: bool,
    #[serde(default)]
    pub size_bytes: Option<u64>,
}

const fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CullSessionState {
    pub session_id: String,
    #[serde(default)]
    pub source_uri: Option<String>,
    #[serde(default)]
    pub destinations: Vec<String>,
    pub items: BTreeMap<String, CullItemDecision>,
    pub updated_at_ms: i64,
}

pub(crate) fn dispatch_extended_api(
    req: Request,
    state: &Arc<ServerState>,
    method: &Method,
    path: &str,
    raw_url: &str,
) -> Option<Request> {
    match (method, path) {
        (Method::Get, "/api/capabilities") => {
            handle_capabilities(req, state);
            None
        }
        (Method::Get, "/api/library/status") => {
            handle_library_status(req, state, raw_url);
            None
        }
        (Method::Post, "/api/library/init") => {
            handle_library_init(req, state);
            None
        }
        (Method::Post, "/api/library/open") => {
            handle_library_open(req, state);
            None
        }
        (Method::Post, "/api/library/migrate") => {
            handle_library_migrate(req, state);
            None
        }
        (Method::Post, "/api/library/merge") => {
            handle_library_merge(req, state);
            None
        }
        (Method::Post, "/api/library/split") => {
            handle_library_split(req, state);
            None
        }
        (Method::Post, "/api/library/import") => {
            handle_library_import(req, state);
            None
        }
        (Method::Post, "/api/library/import/upload") => {
            handle_library_import_upload(req, state, raw_url);
            None
        }
        (Method::Get, "/api/library/locations") => {
            handle_library_locations_list(req, state, raw_url);
            None
        }
        (Method::Get, "/api/library/locations/defs") => {
            handle_library_location_defs_list(req, state, raw_url);
            None
        }
        (Method::Post, "/api/library/locations/defs") => {
            handle_library_location_defs_upsert(req, state);
            None
        }
        (Method::Post, "/api/library/locations/alias") => {
            handle_library_locations_alias(req, state);
            None
        }
        (Method::Post, "/api/library/locations/register") => {
            handle_library_locations_register(req, state);
            None
        }
        (Method::Post, "/api/library/locations/probe") => {
            handle_library_locations_probe(req, state);
            None
        }
        (Method::Post, "/api/library/locations/rebind") => {
            handle_library_locations_rebind(req, state);
            None
        }
        (Method::Post, "/api/library/locations/scan") => {
            handle_library_locations_scan(req, state);
            None
        }
        (Method::Delete, p) if p.starts_with("/api/library/locations/") => {
            handle_library_locations_delete(req, state, p, raw_url);
            None
        }
        (Method::Get, "/api/workspace/docs") => {
            handle_workspace_docs_list(req, state, raw_url);
            None
        }
        (Method::Get, p) if p.starts_with("/api/workspace/docs/") => {
            handle_workspace_doc_get(req, state, p, raw_url);
            None
        }
        (Method::Put, p) if p.starts_with("/api/workspace/docs/") => {
            handle_workspace_doc_put(req, state, p);
            None
        }
        (Method::Delete, p) if p.starts_with("/api/workspace/docs/") => {
            handle_workspace_doc_delete(req, state, p, raw_url);
            None
        }
        (Method::Get, "/api/io/index") => {
            handle_io_index_list(req, state, raw_url);
            None
        }
        (Method::Get, "/api/library/link-suggestions") => {
            handle_link_suggestions_list(req, state, raw_url);
            None
        }
        (Method::Post, p)
            if p.starts_with("/api/library/link-suggestions/")
                && (p.ends_with("/confirm") || p.ends_with("/reject")) =>
        {
            handle_link_suggestion_resolve(req, state, p);
            None
        }
        (Method::Get, "/api/io/watchers") => {
            handle_watchers_list(req, state, raw_url);
            None
        }
        (Method::Post, "/api/io/watchers") => {
            handle_watchers_upsert(req, state);
            None
        }
        (Method::Post, p)
            if p.starts_with("/api/io/watchers/")
                && (p.ends_with("/enable")
                    || p.ends_with("/disable")
                    || p.ends_with("/run-once")) =>
        {
            handle_watcher_action(req, state, p);
            None
        }
        (Method::Delete, p) if p.starts_with("/api/io/watchers/") => {
            handle_watcher_delete(req, state, p, raw_url);
            None
        }
        (Method::Get, "/api/io/cull/sessions") => {
            handle_cull_sessions_list(req, state, raw_url);
            None
        }
        (Method::Post, "/api/io/cull/decide") => {
            handle_cull_decide(req, state);
            None
        }
        (Method::Post, "/api/io/cull/commit") => {
            handle_cull_commit(req, state);
            None
        }
        (Method::Get, "/api/io/cache/status") => {
            handle_cache_status(req, state, raw_url);
            None
        }
        (Method::Post, "/api/io/cache/prune") => {
            handle_cache_prune(req, state);
            None
        }
        (Method::Get, "/api/io/repo/status") => {
            handle_repo_status(req, state, raw_url);
            None
        }
        (Method::Post, "/api/io/repo/sync") => {
            handle_repo_sync(req, state);
            None
        }
        (Method::Post, "/api/io/repo/remotes") => {
            handle_repo_remote_upsert(req, state);
            None
        }
        (Method::Delete, p) if p.starts_with("/api/io/repo/remotes/") => {
            handle_repo_remote_delete(req, state, p, raw_url);
            None
        }
        (Method::Post, "/api/catalog/rate-flag-label") => {
            handle_catalog_rate_flag_label(req, state);
            None
        }
        (Method::Post, "/api/catalog/metadata") => {
            handle_catalog_metadata(req, state);
            None
        }
        (Method::Get, "/api/catalog/tag-tree") => {
            handle_catalog_tag_tree(req, state, raw_url);
            None
        }
        (Method::Post, "/api/catalog/tags") => {
            handle_catalog_tags_mutate(req, state);
            None
        }
        (Method::Get, "/api/catalog/collections") => {
            handle_catalog_collections_list(req, state, raw_url);
            None
        }
        (Method::Post, "/api/catalog/collections") => {
            handle_catalog_collections_mutate(req, state);
            None
        }
        (Method::Post, "/api/catalog/publish") => {
            handle_catalog_publish(req, state);
            None
        }
        (Method::Post, "/api/catalog/variants/fork") => {
            handle_catalog_variant_fork(req, state);
            None
        }
        (Method::Get, "/api/catalog/conflicts") => {
            handle_catalog_conflicts_list(req, state, raw_url);
            None
        }
        (Method::Post, "/api/catalog/conflicts/resolve") => {
            handle_catalog_conflicts_resolve(req, state);
            None
        }
        (Method::Delete, p) if p.starts_with("/api/catalog/variants/") => {
            handle_catalog_variant_delete(req, state, p, raw_url);
            None
        }
        (Method::Get, "/api/edit/batches") => {
            handle_edit_batches(req, state, raw_url);
            None
        }
        (Method::Post, "/api/edit/apply") => {
            handle_edit_apply(req, state);
            None
        }
        (Method::Post, "/api/edit/match-look") => {
            handle_edit_match_look(req, state);
            None
        }
        (Method::Post, "/api/edit/auto-level") => {
            handle_edit_auto_level(req, state);
            None
        }
        (Method::Post, "/api/edit/crop") => {
            handle_edit_crop(req, state);
            None
        }
        (Method::Post, "/api/edit/undo-batch") => {
            handle_edit_undo_batch(req, state);
            None
        }
        (Method::Post, "/api/edit/preview") => {
            handle_edit_preview(req, state);
            None
        }
        (Method::Post, "/api/rpc") => {
            handle_host_rpc(req, state);
            None
        }
        (Method::Get, "/api/proposals") => {
            handle_proposals_list(req, state, raw_url);
            None
        }
        (Method::Post, "/api/proposals") => {
            handle_proposals_stage(req, state);
            None
        }
        (Method::Get, p) if p.starts_with("/api/proposals/") && p.ends_with("/diff") => {
            handle_proposal_diff(req, state, p, raw_url);
            None
        }
        (Method::Post, p) if p.starts_with("/api/proposals/") && p.ends_with("/accept") => {
            handle_proposal_accept(req, state, p);
            None
        }
        (Method::Post, p) if p.starts_with("/api/proposals/") && p.ends_with("/discard") => {
            handle_proposal_discard(req, state, p);
            None
        }
        (Method::Get, p) if p.starts_with("/api/proposals/") && !p[15..].contains('/') => {
            handle_proposal_get(req, state, p, raw_url);
            None
        }
        (Method::Get, "/api/ai/workflows") => {
            handle_agent_workflows_list(req, state, raw_url);
            None
        }
        (Method::Post, "/api/ai/workflows/save") => {
            handle_agent_workflow_save(req, state);
            None
        }
        (Method::Post, "/api/ai/run") => {
            handle_agent_run(req, state);
            None
        }
        (Method::Post, p) if p.starts_with("/api/runs/") && p.contains("/oracle/") => {
            handle_agent_run_oracle(req, state, p);
            None
        }
        (Method::Post, p) if p.starts_with("/api/runs/") && p.ends_with("/cancel") => {
            handle_agent_run_cancel(req, state, p);
            None
        }
        (Method::Get, "/api/people") => {
            handle_people_list(req, state, raw_url);
            None
        }
        (Method::Post, "/api/people/regions") => {
            handle_people_upsert_region(req, state);
            None
        }
        (Method::Post, "/api/people/confirm") => {
            handle_people_confirm(req, state);
            None
        }
        (Method::Post, "/api/people/reject") => {
            handle_people_reject(req, state);
            None
        }
        (Method::Post, "/api/people/clusters/name") => {
            handle_people_name_cluster(req, state);
            None
        }
        (Method::Post, "/api/people/clusters/dismiss") => {
            handle_people_dismiss_cluster(req, state);
            None
        }
        (Method::Post, "/api/people/merge") => {
            handle_people_merge(req, state);
            None
        }
        (Method::Post, "/api/people/split") => {
            handle_people_split(req, state);
            None
        }
        (Method::Post, "/api/people/rename") => {
            handle_people_rename(req, state);
            None
        }
        (Method::Get, "/api/settings") | (Method::Get, "/api/settings/config") => {
            handle_settings_get(req, state);
            None
        }
        (Method::Put, "/api/settings")
        | (Method::Post, "/api/settings/config")
        | (Method::Put, "/api/settings/config") => {
            handle_settings_put(req, state);
            None
        }
        _ => Some(req),
    }
}

fn now_utc_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

fn active_config(state: &ServerState) -> MudroomConfig {
    state
        .mudroom_config
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
}

fn expand_tilde_path(s: &str) -> PathBuf {
    if s == "~" {
        if let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty()) {
            return PathBuf::from(home);
        }
    } else if let Some(rest) = s.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME").filter(|h| !h.is_empty())
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(s)
}

fn resolve_target_library_path(state: &ServerState, explicit: Option<&str>) -> PathBuf {
    if let Some(p) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return expand_tilde_path(p);
    }
    if let Some(p) = state
        .active_library_path
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
    {
        return p;
    }
    if let Some(p) = state
        .active_catalog_ctx
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
        && Path::new(&p).is_file()
    {
        return PathBuf::from(p);
    }
    if let Some(ref p) = state.default_catalog {
        let pb = expand_tilde_path(p.trim());
        if pb.extension().and_then(|e| e.to_str()).is_some_and(|e| {
            e.eq_ignore_ascii_case("sqlite")
                || e.eq_ignore_ascii_case("sqlite3")
                || e.eq_ignore_ascii_case("db")
        }) {
            return pb;
        }
    }
    let cfg = active_config(state);
    resolve_library_path(None, Some(&cfg))
}

fn open_active_library(
    state: &ServerState,
    explicit: Option<&str>,
) -> std::result::Result<(PathBuf, LibraryStore), String> {
    let path = resolve_target_library_path(state, explicit);
    let lib = LibraryStore::open_existing(&path).map_err(|e| e.to_string())?;
    *state
        .active_library_path
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = Some(path.clone());
    state
        .rpc_dispatcher
        .set_default_library_path(Some(path.clone()));
    Ok((path, lib))
}

fn refresh_catalog_from_library(state: &ServerState, path: &Path, lib: &LibraryStore) {
    let handle = {
        let backend = state.backend.lock().unwrap_or_else(|p| p.into_inner());
        backend.catalog_handle()
    };
    let _ = handle.refresh_from_library(path, lib);
    record_active_catalog_ctx(state, &path.to_string_lossy());
}

fn open_writable_catalog_target(
    state: &ServerState,
    explicit: Option<&str>,
) -> std::result::Result<(CatalogTarget, PathBuf, Option<PathBuf>), String> {
    let target_path = if let Some(p) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        PathBuf::from(p)
    } else if let Some(p) = state
        .active_library_path
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
    {
        p
    } else if let Some(p) = state
        .active_catalog_ctx
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
    {
        PathBuf::from(p)
    } else {
        let cfg = active_config(state);
        resolve_library_path(None, Some(&cfg))
    };

    let (cat, root) =
        CatalogTarget::open_existing(Some(&target_path)).map_err(|e| e.to_string())?;
    Ok((cat, target_path, root))
}

fn refresh_catalog_target(
    state: &ServerState,
    cat: &CatalogTarget,
    target_path: &Path,
    next_state: CatalogState,
) {
    let handle = {
        let backend = state.backend.lock().unwrap_or_else(|p| p.into_inner());
        backend.catalog_handle()
    };
    match cat {
        CatalogTarget::Library(lib) => {
            let _ = handle.refresh_from_library(target_path, lib);
        }
        CatalogTarget::CanonicalFile(_, _) => {
            let _ = handle.refresh_from_state(
                &target_path.to_string_lossy(),
                next_state,
                "canonical (sqlite_fts5)",
            );
        }
    }
    record_active_catalog_ctx(state, &target_path.to_string_lossy());
}

fn run_catalog_mutation<F, R>(
    state: &ServerState,
    explicit_path: Option<&str>,
    f: F,
) -> std::result::Result<(CatalogState, Vec<CatalogEvent>, R), ApiErr>
where
    F: FnOnce(
        &mut CatalogState,
        &mut HlcClock,
        i64,
    ) -> std::result::Result<(Vec<CatalogEvent>, R), ApiErr>,
{
    let _write_guard = state
        .catalog_write_lock
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let (mut cat, target_path, _) =
        open_writable_catalog_target(state, explicit_path).map_err(ApiErr::bad)?;
    let (mut cat_state, _) = cat.load_state_and_events().map_err(ApiErr::from_anyhow)?;
    let now_ms = now_utc_ms();
    let mut clock = cat
        .new_clock(&cat_state, now_ms)
        .map_err(ApiErr::from_anyhow)?;
    let (events, out) = f(&mut cat_state, &mut clock, now_ms)?;
    if !events.is_empty() {
        cat_state
            .apply_events(&events)
            .map_err(ApiErr::from_catalog)?;
        cat.commit_events(&events, &cat_state)
            .map_err(ApiErr::from_anyhow)?;
        refresh_catalog_target(state, &cat, &target_path, cat_state.clone());
    }
    Ok((cat_state, events, out))
}

fn resolve_asset_ids(
    state: &CatalogState,
    raw_ids: &[String],
) -> std::result::Result<Vec<AssetId>, String> {
    if raw_ids.is_empty() {
        return Err("asset_ids must contain at least one asset ID".to_owned());
    }
    let mut out = Vec::with_capacity(raw_ids.len());
    for raw in raw_ids {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("asset_id must not be empty".to_owned());
        }
        if trimmed.len() == 64 {
            let id = AssetId::from_hex(trimmed).map_err(|e| e.to_string())?;
            let canon = state.resolve_alias_id(id);
            if state.get_asset(canon).is_none() {
                return Err(format!("asset '{trimmed}' not found"));
            }
            out.push(canon);
        } else {
            let matches: Vec<AssetId> = state
                .active_assets()
                .into_iter()
                .filter(|a| a.id.to_hex().starts_with(trimmed))
                .map(|a| a.id)
                .collect();
            match matches.len() {
                0 => return Err(format!("asset '{trimmed}' not found")),
                1 => out.push(matches[0]),
                n => {
                    return Err(format!(
                        "ambiguous asset prefix '{trimmed}' matched {n} assets"
                    ));
                }
            }
        }
    }
    Ok(out)
}

fn resolve_one_asset_id(state: &CatalogState, raw: &str) -> std::result::Result<AssetId, String> {
    Ok(resolve_asset_ids(state, &[raw.to_owned()])?[0])
}

fn handle_capabilities(req: Request, state: &Arc<ServerState>) {
    let active_lib = state
        .active_library_path
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .map(|p| p.display().to_string());
    let active_cat = state
        .active_catalog_ctx
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
        .or_else(|| state.default_catalog.clone());
    let cfg_path = state
        .config_path
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .map(|p| p.display().to_string());
    let caps = PlatformCapabilities {
        touch_only: false,
        coarse_pointer: false,
        has_directory_picker: false,
        has_share_sheet: false,
        has_local_backend: true,
        supports_hdr_edr: false,
    };
    let _ = req.respond(json_response(
        200,
        &serde_json::json!({
            "platform": "web",
            "capabilities": caps,
            "active_library_path": active_lib,
            "active_catalog_path": active_cat,
            "active_config_path": cfg_path,
            "auth_required": state.auth_token.is_some(),
        }),
    ));
}

fn handle_library_status(req: Request, state: &Arc<ServerState>, raw_url: &str) {
    let params = parse_query_params(raw_url);
    let redactor = build_catalog_redactor(state, None, params.get("path").map(String::as_str));
    let target = resolve_target_library_path(state, params.get("path").map(String::as_str));
    if !target.is_file() {
        let _ = req.respond(json_response(
            200,
            &serde_json::json!({
                "exists": false,
                "library_path": target.display().to_string(),
            }),
        ));
        return;
    }
    let resp = match LibraryStore::open_existing(&target) {
        Ok(lib) => match lib.status() {
            Ok(status) => {
                let mut locations = lib.list_locations().unwrap_or_default();
                for l in &mut locations {
                    l.redacted_uri = scrub_catalog_str(&redactor, &l.redacted_uri);
                }
                let mut remotes = lib.list_repo_remotes().unwrap_or_default();
                for r in &mut remotes {
                    r.remote.redacted_uri = scrub_catalog_str(&redactor, &r.remote.redacted_uri);
                }
                let watchers = lib.list_watchers().unwrap_or_default();
                json_response(
                    200,
                    &serde_json::json!({
                        "exists": true,
                        "library_path": target.display().to_string(),
                        "status": status,
                        "locations": locations,
                        "remotes": remotes,
                        "watchers": watchers,
                    }),
                )
            }
            Err(e) => error_json(400, scrub_catalog_str(&redactor, &e.to_string())),
        },
        Err(e) => error_json(400, scrub_catalog_str(&redactor, &e.to_string())),
    };
    let _ = req.respond(resp);
}

#[derive(Deserialize)]
struct LibraryInitBody {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    catalog_id: Option<String>,
    #[serde(default)]
    library_id: Option<String>,
    #[serde(default)]
    actor_id: Option<String>,
    #[serde(default)]
    force: bool,
}

fn handle_library_init(mut req: Request, state: &Arc<ServerState>) {
    let redactor = build_catalog_redactor(state, None, None);
    let resp = match read_json_body::<LibraryInitBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(body) => {
            let target = resolve_target_library_path(state, body.path.as_deref());
            if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty())
                && let Err(e) = fs::create_dir_all(parent)
            {
                let _ = req.respond(error_json(
                    400,
                    scrub_catalog_str(&redactor, &e.to_string()),
                ));
                return;
            }
            let actor = match body
                .actor_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(a) => match ActorId::parse(a) {
                    Ok(v) => Some(v),
                    Err(e) => {
                        let _ = req.respond(error_json(
                            400,
                            scrub_catalog_str(&redactor, &e.to_string()),
                        ));
                        return;
                    }
                },
                None => None,
            };
            let opts = LibraryInitOptions {
                catalog_id: body.catalog_id,
                library_id: body.library_id,
                actor_id: actor,
                force: body.force,
            };
            match LibraryStore::init(&target, opts) {
                Ok(lib) => {
                    *state
                        .active_library_path
                        .lock()
                        .unwrap_or_else(|p| p.into_inner()) = Some(target.clone());
                    let status = match lib.status() {
                        Ok(s) => s,
                        Err(e) => {
                            let _ = req.respond(error_json(
                                400,
                                scrub_catalog_str(&redactor, &e.to_string()),
                            ));
                            return;
                        }
                    };
                    let handle = {
                        let backend = state.backend.lock().unwrap_or_else(|p| p.into_inner());
                        backend.catalog_handle()
                    };
                    let open = handle.refresh_from_library(&target, &lib);
                    record_active_catalog_ctx(state, &target.to_string_lossy());
                    broadcast_sse_event(
                        state,
                        BackendEvent::LibraryUpdated {
                            library_path: target.display().to_string(),
                        },
                        &redactor,
                    );
                    json_response(
                        200,
                        &serde_json::json!({
                            "library_path": target.display().to_string(),
                            "status": status,
                            "open": open.ok(),
                        }),
                    )
                }
                Err(e) => error_json(400, scrub_catalog_str(&redactor, &e.to_string())),
            }
        }
        Err((code, msg)) => error_json(code, scrub_catalog_str(&redactor, &msg)),
    };
    let _ = req.respond(resp);
}

#[derive(Deserialize)]
struct LibraryOpenBody {
    #[serde(default)]
    path: Option<String>,
}

fn handle_library_open(mut req: Request, state: &Arc<ServerState>) {
    let redactor = build_catalog_redactor(state, None, None);
    let resp = match read_json_body::<LibraryOpenBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(body) => match open_active_library(state, body.path.as_deref()) {
            Ok((target, lib)) => match lib.status() {
                Ok(status) => {
                    let handle = {
                        let backend = state.backend.lock().unwrap_or_else(|p| p.into_inner());
                        backend.catalog_handle()
                    };
                    let open = handle.refresh_from_library(&target, &lib);
                    record_active_catalog_ctx(state, &target.to_string_lossy());
                    broadcast_sse_event(
                        state,
                        BackendEvent::LibraryUpdated {
                            library_path: target.display().to_string(),
                        },
                        &redactor,
                    );
                    json_response(
                        200,
                        &serde_json::json!({
                            "library_path": target.display().to_string(),
                            "status": status,
                            "open": open.ok(),
                        }),
                    )
                }
                Err(e) => error_json(400, scrub_catalog_str(&redactor, &e.to_string())),
            },
            Err(e) => error_json(400, scrub_catalog_str(&redactor, &e)),
        },
        Err((code, msg)) => error_json(code, scrub_catalog_str(&redactor, &msg)),
    };
    let _ = req.respond(resp);
}

#[derive(Deserialize)]
struct LibraryMigrateBody {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    source_path: Option<String>,
    #[serde(default)]
    from_fmt: Option<CatalogFormatUi>,
    #[serde(default)]
    target_path: Option<String>,
    #[serde(default)]
    rebind_prefixes: Vec<(String, String)>,
    #[serde(default)]
    dry_run: bool,
    #[serde(default)]
    ignore_locks: bool,
    #[serde(default)]
    force: bool,
}

fn to_catalog_format(fmt: CatalogFormatUi) -> CatalogFormat {
    match fmt {
        CatalogFormatUi::Canonical => CatalogFormat::Canonical,
        CatalogFormatUi::Lightroom => CatalogFormat::Lightroom,
        CatalogFormatUi::CaptureOne => CatalogFormat::CaptureOne,
        CatalogFormatUi::Darktable => CatalogFormat::Darktable,
        CatalogFormatUi::DigiKam => CatalogFormat::DigiKam,
        CatalogFormatUi::ApplePhotos => CatalogFormat::ApplePhotos,
        CatalogFormatUi::PhotoMechanic => CatalogFormat::PhotoMechanic,
        CatalogFormatUi::Xmp => CatalogFormat::Xmp,
    }
}

fn handle_library_migrate(mut req: Request, state: &Arc<ServerState>) {
    let redactor = build_catalog_redactor(state, None, None);
    let resp = match read_json_body::<LibraryMigrateBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(body) => {
            let _write_guard = state
                .catalog_write_lock
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            match open_active_library(state, body.path.as_deref()) {
                Ok((target, lib)) => {
                    if let Some(src_raw) = body
                        .source_path
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        let src = Path::new(src_raw);
                        let fmt_res = match body.from_fmt {
                            Some(f) => Ok(to_catalog_format(f)),
                            None => CatalogFormat::infer_from_path(src),
                        };
                        match fmt_res {
                            Ok(source_format) => {
                                let actor = lib.actor_id().unwrap_or_else(|_| {
                                    ActorId::parse("mudroom-ui").expect("static actor")
                                });
                                let cat_id =
                                    lib.catalog_id().unwrap_or_else(|_| "mudroom".to_owned());
                                let mut opts = ImportOptions::new(actor.clone(), cat_id);
                                opts.ignore_locks = body.ignore_locks;
                                match import_with_format(source_format, src, &opts) {
                                    Ok(imported) => {
                                        let mut events_emitted = if body.dry_run {
                                            0
                                        } else {
                                            match imported
                                                .state
                                                .to_seed_events_now(&actor)
                                                .and_then(|evs| lib.append_events(&evs))
                                            {
                                                Ok(n) => n,
                                                Err(e) => {
                                                    let _ = req.respond(error_json(
                                                        400,
                                                        scrub_catalog_str(
                                                            &redactor,
                                                            &e.to_string(),
                                                        ),
                                                    ));
                                                    return;
                                                }
                                            }
                                        };
                                        if !body.dry_run && !body.rebind_prefixes.is_empty() {
                                            for (from_prefix, to_prefix) in &body.rebind_prefixes {
                                                match lib.rebind_location_prefix(
                                                    &RebindLocationOptions {
                                                        from_prefix: from_prefix.clone(),
                                                        to_prefix: to_prefix.clone(),
                                                        volume_identity: None,
                                                        verify: true,
                                                    },
                                                ) {
                                                    Ok(reb_rep) => {
                                                        events_emitted += reb_rep.events_emitted;
                                                    }
                                                    Err(e) => {
                                                        let _ = req.respond(error_json(
                                                            400,
                                                            scrub_catalog_str(
                                                                &redactor,
                                                                &e.to_string(),
                                                            ),
                                                        ));
                                                        return;
                                                    }
                                                }
                                            }
                                        }
                                        if !body.dry_run {
                                            refresh_catalog_from_library(state, &target, &lib);
                                            broadcast_sse_event(
                                                state,
                                                BackendEvent::LibraryUpdated {
                                                    library_path: target.display().to_string(),
                                                },
                                                &redactor,
                                            );
                                            if let Ok(cid) = lib.catalog_id() {
                                                broadcast_sse_event(
                                                    state,
                                                    BackendEvent::CatalogMutated {
                                                        catalog_id: cid,
                                                        batch_id: None,
                                                        events_emitted,
                                                    },
                                                    &redactor,
                                                );
                                            }
                                        }
                                        json_response(
                                            200,
                                            &serde_json::json!({
                                                "dry_run": body.dry_run,
                                                "source_format": source_format.as_str(),
                                                "assets_migrated": imported.state.active_assets().len(),
                                                "collections_migrated": imported.state.active_collections().len(),
                                                "events_emitted": events_emitted,
                                            }),
                                        )
                                    }
                                    Err(e) => error_json(
                                        400,
                                        scrub_catalog_str(&redactor, &e.to_string()),
                                    ),
                                }
                            }
                            Err(e) => error_json(400, scrub_catalog_str(&redactor, &e.to_string())),
                        }
                    } else {
                        let migrate_target = match body
                            .target_path
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            Some(p) => MigrateTarget::Sqlite(PathBuf::from(p)),
                            None => MigrateTarget::InPlace,
                        };
                        match lib.migrate(&LibraryMigrateOptions {
                            target: migrate_target,
                            rebind_prefixes: body.rebind_prefixes,
                            verify: !body.dry_run,
                            force: body.force,
                            dry_run: body.dry_run,
                        }) {
                            Ok(rep) => {
                                if !body.dry_run {
                                    refresh_catalog_from_library(state, &target, &lib);
                                    broadcast_sse_event(
                                        state,
                                        BackendEvent::LibraryUpdated {
                                            library_path: target.display().to_string(),
                                        },
                                        &redactor,
                                    );
                                }
                                json_response(200, &rep)
                            }
                            Err(e) => error_json(400, scrub_catalog_str(&redactor, &e.to_string())),
                        }
                    }
                }
                Err(e) => api_error_response(e, &redactor),
            }
        }
        Err((code, msg)) => error_json(code, scrub_catalog_str(&redactor, &msg)),
    };
    let _ = req.respond(resp);
}

#[derive(Deserialize)]
struct LibraryMergeBody {
    #[serde(default)]
    path: Option<String>,
    sources: Vec<String>,
    #[serde(default)]
    policy: Option<String>,
    #[serde(default = "default_true")]
    merge_collections_by_name: bool,
    #[serde(default)]
    dry_run: bool,
}

fn handle_library_merge(mut req: Request, state: &Arc<ServerState>) {
    let redactor = build_catalog_redactor(state, None, None);
    let resp = match read_json_body::<LibraryMergeBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(body) => {
            let _write_guard = state
                .catalog_write_lock
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let policy = match body
                .policy
                .as_deref()
                .map(str::trim)
                .unwrap_or("preserve_vc")
                .to_ascii_lowercase()
                .as_str()
            {
                "preserve_vc" | "preserve-vc" => Ok(EditConflictPolicy::PreserveAsVirtualCopy),
                "hlc_lww" | "hlc-lww" => Ok(EditConflictPolicy::HlcLww),
                other => Err(format!("unknown merge conflict policy '{other}'")),
            };
            let source_paths: Vec<PathBuf> = body
                .sources
                .iter()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .map(PathBuf::from)
                .collect();
            match (policy, open_active_library(state, body.path.as_deref())) {
                (Ok(policy), Ok((target, lib))) => {
                    let opts = LibraryMergeOptions {
                        policy,
                        merge_collections_by_name: body.merge_collections_by_name,
                        dry_run: body.dry_run,
                    };
                    match lib.merge_from_paths(&source_paths, &opts) {
                        Ok(rep) => {
                            if !body.dry_run {
                                refresh_catalog_from_library(state, &target, &lib);
                                broadcast_sse_event(
                                    state,
                                    BackendEvent::LibraryUpdated {
                                        library_path: target.display().to_string(),
                                    },
                                    &redactor,
                                );
                                if let Ok(cid) = lib.catalog_id() {
                                    broadcast_sse_event(
                                        state,
                                        BackendEvent::CatalogMutated {
                                            catalog_id: cid,
                                            batch_id: None,
                                            events_emitted: rep.events_total,
                                        },
                                        &redactor,
                                    );
                                }
                            }
                            json_response(200, &rep)
                        }
                        Err(e) => error_json(400, scrub_catalog_str(&redactor, &e.to_string())),
                    }
                }
                (Err(e), _) => error_json(400, scrub_catalog_str(&redactor, &e)),
                (_, Err(e)) => error_json(400, scrub_catalog_str(&redactor, &e)),
            }
        }
        Err((code, msg)) => error_json(code, scrub_catalog_str(&redactor, &msg)),
    };
    let _ = req.respond(resp);
}

#[derive(Deserialize)]
struct LibrarySplitBody {
    #[serde(default)]
    path: Option<String>,
    target_path: String,
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    new_actor_id: Option<String>,
    #[serde(default)]
    prune_source: bool,
    #[serde(default)]
    force: bool,
    #[serde(default)]
    dry_run: bool,
}

fn handle_library_split(mut req: Request, state: &Arc<ServerState>) {
    let redactor = build_catalog_redactor(state, None, None);
    let resp = match read_json_body::<LibrarySplitBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(body) => {
            let _write_guard = state
                .catalog_write_lock
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let mode_res = match body
                .mode
                .as_deref()
                .map(str::trim)
                .unwrap_or("checkout_slice")
                .to_ascii_lowercase()
                .as_str()
            {
                "checkout_slice" | "checkout-slice" => Ok(SplitMode::CheckoutSlice),
                "archive_extract" | "archive-extract" => Ok(SplitMode::ArchiveExtract),
                other => Err(format!("unknown split mode '{other}'")),
            };
            let actor_res = match body
                .new_actor_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(raw) => ActorId::parse(raw).map(Some).map_err(|e| e.to_string()),
                None => Ok(None),
            };
            let dest_trim = body.target_path.trim();
            if dest_trim.is_empty() {
                let _ = req.respond(error_json(400, "target_path is required"));
                return;
            }
            match (
                mode_res,
                actor_res,
                open_active_library(state, body.path.as_deref()),
            ) {
                (Ok(mode), Ok(new_actor_id), Ok((target, lib))) => {
                    let opts = LibrarySplitOptions {
                        query: body.query.filter(|s| !s.trim().is_empty()),
                        mode,
                        new_actor_id,
                        prune_source: body.prune_source,
                        force: body.force,
                        dry_run: body.dry_run,
                    };
                    match lib.split_to(Path::new(dest_trim), &opts) {
                        Ok(rep) => {
                            if !body.dry_run && body.prune_source {
                                refresh_catalog_from_library(state, &target, &lib);
                                broadcast_sse_event(
                                    state,
                                    BackendEvent::LibraryUpdated {
                                        library_path: target.display().to_string(),
                                    },
                                    &redactor,
                                );
                            }
                            json_response(200, &rep)
                        }
                        Err(e) => error_json(400, scrub_catalog_str(&redactor, &e.to_string())),
                    }
                }
                (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => {
                    error_json(400, scrub_catalog_str(&redactor, &e))
                }
            }
        }
        Err((code, msg)) => error_json(code, scrub_catalog_str(&redactor, &msg)),
    };
    let _ = req.respond(resp);
}

const MAX_IMPORT_UPLOAD_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Deserialize)]
struct LibraryImportBody {
    #[serde(default)]
    path: Option<String>,
    source_path: String,
    #[serde(default)]
    format: Option<String>,
    #[serde(default)]
    ignore_locks: bool,
    #[serde(default)]
    dry_run: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ImportFormatParam {
    Auto,
    Folder,
    Catalog(CatalogFormat),
}

fn parse_import_format_param(raw: Option<&str>) -> std::result::Result<ImportFormatParam, String> {
    let Some(val) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(ImportFormatParam::Auto);
    };
    let lower = val.to_ascii_lowercase();
    if lower == "auto" || lower == "auto-detect" {
        return Ok(ImportFormatParam::Auto);
    }
    if matches!(lower.as_str(), "folder" | "folder_scan" | "folder-scan") {
        return Ok(ImportFormatParam::Folder);
    }
    if let Ok(ui_fmt) = val.parse::<CatalogFormatUi>() {
        return Ok(ImportFormatParam::Catalog(to_catalog_format(ui_fmt)));
    }
    val.parse::<CatalogFormat>()
        .map(ImportFormatParam::Catalog)
        .map_err(|e| e.to_string())
}

fn normalize_import_source_path(raw: &str) -> std::result::Result<PathBuf, String> {
    let mut s = raw.trim();
    if ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
        && s.len() >= 2
    {
        s = s[1..s.len() - 1].trim();
    }
    if s.is_empty() {
        return Err("source_path is required".to_owned());
    }
    if s.starts_with("file://") {
        let u = url::Url::parse(s).map_err(|e| format!("invalid file:// URI '{s}': {e}"))?;
        return u
            .to_file_path()
            .map_err(|()| format!("cannot resolve local path from file:// URI '{s}'"));
    }
    Ok(expand_tilde_path(s))
}

fn ensure_active_library_for_import(
    state: &ServerState,
    explicit: Option<&str>,
    create_if_missing: bool,
) -> std::result::Result<(PathBuf, Option<LibraryStore>), ApiErr> {
    let target = resolve_target_library_path(state, explicit);
    if target.is_file() {
        return open_active_library(state, Some(&target.to_string_lossy()))
            .map(|(p, lib)| (p, Some(lib)))
            .map_err(ApiErr::bad);
    }
    if !create_if_missing {
        return Ok((target, None));
    }
    if let Some(parent) = target.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent).map_err(|e| ApiErr::bad(e.to_string()))?;
    }
    let lib = LibraryStore::open(&target).map_err(ApiErr::from_catalog)?;
    *state
        .active_library_path
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = Some(target.clone());
    state
        .rpc_dispatcher
        .set_default_library_path(Some(target.clone()));
    Ok((target, Some(lib)))
}

fn is_raw_camera_ext(ext: &str) -> bool {
    matches!(
        ext,
        "dng"
            | "arw"
            | "cr2"
            | "cr3"
            | "nef"
            | "nrw"
            | "raf"
            | "orf"
            | "rw2"
            | "pef"
            | "srw"
            | "rwl"
            | "3fr"
            | "fff"
            | "iiq"
            | "mrw"
            | "x3f"
            | "erf"
            | "mef"
            | "mos"
            | "kdc"
            | "dcr"
    )
}

fn has_ftyp_brand(head: &[u8], brands: &[&[u8; 4]]) -> bool {
    if head.len() < 12 || &head[4..8] != b"ftyp" {
        return false;
    }
    let major = &head[8..12];
    if brands.iter().any(|b| *b == major) {
        return true;
    }
    let box_len = u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize;
    let compat_end = head.len().min(box_len).min(64);
    if compat_end < 16 {
        return false;
    }
    head[16..compat_end]
        .as_chunks::<4>()
        .0
        .iter()
        .any(|chunk| brands.contains(&chunk))
}

fn validate_import_media_file(path: &Path) -> std::result::Result<(), String> {
    validate_import_media_file_as(path, path)
}

fn validate_import_media_file_as(
    disk_path: &Path,
    logical_path: &Path,
) -> std::result::Result<(), String> {
    let meta = fs::metadata(disk_path)
        .map_err(|e| format!("cannot read '{}': {e}", logical_path.display()))?;
    if !meta.is_file() {
        return Err(format!("'{}' is not a file", logical_path.display()));
    }
    if meta.len() == 0 {
        return Err(format!("'{}' is empty (0 bytes)", logical_path.display()));
    }
    let mut f = fs::File::open(disk_path)
        .map_err(|e| format!("cannot open '{}': {e}", logical_path.display()))?;
    let mut header = [0u8; 64];
    let n = f
        .read(&mut header)
        .map_err(|e| format!("cannot read '{}': {e}", logical_path.display()))?;
    let head = &header[..n];
    let sniffed = libimg_codec::sniff_container(head);
    let ext = logical_path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let valid = match ext.as_str() {
        "jpg" | "jpeg" => sniffed == libimg_codec::ContainerKind::Jpeg,
        "png" => sniffed == libimg_codec::ContainerKind::Png,
        "tif" | "tiff" => sniffed == libimg_codec::ContainerKind::Tiff,
        "webp" => sniffed == libimg_codec::ContainerKind::Webp,
        "jxl" => sniffed == libimg_codec::ContainerKind::Jxl,
        "avif" => {
            sniffed == libimg_codec::ContainerKind::Isobmff
                && has_ftyp_brand(head, &[b"avif", b"avis"])
        }
        "heic" | "heif" => {
            sniffed == libimg_codec::ContainerKind::Isobmff
                && has_ftyp_brand(
                    head,
                    &[
                        b"heic", b"heix", b"hevc", b"hevx", b"mif1", b"msf1", b"miaf",
                    ],
                )
        }
        other if is_raw_camera_ext(other) => {
            sniffed == libimg_codec::ContainerKind::Tiff
                || sniffed == libimg_codec::ContainerKind::Raw
                || libimg_raw::has_non_tiff_camera_raw_magic(head)
                || (other == "x3f" && head.starts_with(b"FOVb"))
        }
        _ => false,
    };
    if !valid {
        let fname = logical_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("unknown");
        return Err(format!("'{fname}' is not a valid supported photo file"));
    }
    Ok(())
}

fn collect_validated_media_files(
    dir: &Path,
) -> std::result::Result<(Vec<PathBuf>, Vec<String>), String> {
    let mut valid_files = Vec::new();
    let mut skipped_names = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let entries = fs::read_dir(&cur)
            .map_err(|e| format!("cannot read directory '{}': {e}", cur.display()))?;
        let mut children: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        children.sort();
        for p in children {
            let name = p
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_owned();
            if name.starts_with('.') {
                continue;
            }
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push(p);
                continue;
            }
            if !meta.is_file() {
                continue;
            }
            if is_ignored_media_filename(&name) {
                continue;
            }
            match validate_import_media_file(&p) {
                Ok(()) => valid_files.push(p),
                Err(_) => skipped_names.push(name),
            }
        }
    }
    valid_files.sort();
    Ok((valid_files, skipped_names))
}

struct FolderIngestRequest<'a> {
    target: &'a Path,
    lib: &'a LibraryStore,
    root_dir: &'a Path,
    media_files: &'a [PathBuf],
    scan_location: bool,
    mode_label: &'a str,
}

fn ingest_validated_folder_into_library(
    state: &Arc<ServerState>,
    ingest: FolderIngestRequest<'_>,
    redactor: &Redactor,
) -> Response<std::io::Cursor<Vec<u8>>> {
    let FolderIngestRequest {
        target,
        lib,
        root_dir,
        media_files,
        scan_location,
        mode_label,
    } = ingest;
    let canon_dir = fs::canonicalize(root_dir).unwrap_or_else(|_| root_dir.to_path_buf());
    let uri_res = url::Url::from_file_path(&canon_dir)
        .map_err(|()| {
            format!(
                "cannot convert directory to file URI: {}",
                canon_dir.display()
            )
        })
        .and_then(|u| EndpointUri::parse(u.as_str()).map_err(|e| e.to_string()));
    let uri = match uri_res {
        Ok(u) => u,
        Err(e) => return error_json(400, scrub_catalog_str(redactor, &e)),
    };
    let canon_files: Vec<PathBuf> = media_files
        .iter()
        .map(|p| fs::canonicalize(p).unwrap_or_else(|_| p.clone()))
        .collect();
    let cfg = active_config(state);
    match lib
        .ensure_location_for_uri(&uri, LocationUsageRole::WorkingStore, now_utc_ms())
        .and_then(|loc| {
            let scan = if scan_location {
                Some(lib.scan_location_index(&loc.id, &ScanLocationOptions::default(), &cfg)?)
            } else {
                None
            };
            let mut cat_state = lib.load_state()?;
            let actor = lib.actor_id()?;
            let ingest_opts = IngestOptions {
                root_dir: Some(canon_dir.clone()),
                ..Default::default()
            };
            let (evs, rep) =
                ingest_paths_into_state(&mut cat_state, &actor, &canon_files, &ingest_opts)?;
            let events_emitted = if evs.is_empty() {
                0
            } else {
                lib.append_events(&evs)?
            };
            Ok((loc, scan, rep, events_emitted))
        }) {
        Ok((mut loc, scan, rep, events_emitted)) => {
            loc.redacted_uri = scrub_catalog_str(redactor, &loc.redacted_uri);
            refresh_catalog_from_library(state, target, lib);
            broadcast_sse_event(
                state,
                BackendEvent::LibraryUpdated {
                    library_path: target.display().to_string(),
                },
                redactor,
            );
            if let Ok(cid) = lib.catalog_id() {
                broadcast_sse_event(
                    state,
                    BackendEvent::CatalogMutated {
                        catalog_id: cid,
                        batch_id: None,
                        events_emitted,
                    },
                    redactor,
                );
            }
            json_response(
                200,
                &serde_json::json!({
                    "dry_run": false,
                    "mode": mode_label,
                    "location": loc,
                    "scan_report": scan,
                    "ingest_report": rep,
                    "events_emitted": events_emitted,
                }),
            )
        }
        Err(e) => api_error_response(ApiErr::from_catalog(e), redactor),
    }
}

fn handle_library_import(mut req: Request, state: &Arc<ServerState>) {
    let redactor = build_catalog_redactor(state, None, None);
    let resp = match read_json_body::<LibraryImportBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(body) => {
            let _write_guard = state
                .catalog_write_lock
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let src_path = match normalize_import_source_path(&body.source_path) {
                Ok(p) => p,
                Err(msg) => {
                    let _ = req.respond(error_json(400, scrub_catalog_str(&redactor, &msg)));
                    return;
                }
            };
            if !src_path.exists() {
                let _ = req.respond(error_json(
                    400,
                    scrub_catalog_str(
                        &redactor,
                        &format!("source path '{}' does not exist", src_path.display()),
                    ),
                ));
                return;
            }
            let format_param = match parse_import_format_param(body.format.as_deref()) {
                Ok(f) => f,
                Err(msg) => {
                    let _ = req.respond(error_json(400, scrub_catalog_str(&redactor, &msg)));
                    return;
                }
            };

            let route_folder = match format_param {
                ImportFormatParam::Folder => true,
                ImportFormatParam::Catalog(_) => false,
                ImportFormatParam::Auto => {
                    if src_path.is_dir() {
                        matches!(
                            CatalogFormat::infer_from_path(&src_path),
                            Ok(CatalogFormat::Xmp) | Err(_)
                        )
                    } else {
                        CatalogFormat::infer_from_path(&src_path).is_err()
                    }
                }
            };

            if route_folder {
                let is_single_file = src_path.is_file();
                let (scan_root, valid_files, skipped) = if src_path.is_dir() {
                    match collect_validated_media_files(&src_path) {
                        Ok((valid, skipped)) => (src_path.clone(), valid, skipped),
                        Err(e) => {
                            let _ = req.respond(error_json(400, scrub_catalog_str(&redactor, &e)));
                            return;
                        }
                    }
                } else if is_single_file {
                    if let Err(e) = validate_import_media_file(&src_path) {
                        let _ = req.respond(error_json(400, scrub_catalog_str(&redactor, &e)));
                        return;
                    }
                    let canon_file =
                        fs::canonicalize(&src_path).unwrap_or_else(|_| src_path.clone());
                    let parent = canon_file
                        .parent()
                        .filter(|p| !p.as_os_str().is_empty())
                        .unwrap_or_else(|| Path::new("."))
                        .to_path_buf();
                    (parent, vec![canon_file], Vec::new())
                } else {
                    let _ = req.respond(error_json(
                        400,
                        scrub_catalog_str(
                            &redactor,
                            &format!(
                                "source path '{}' is neither a file nor a directory",
                                src_path.display()
                            ),
                        ),
                    ));
                    return;
                };

                if valid_files.is_empty() {
                    let extra = if skipped.is_empty() {
                        String::new()
                    } else {
                        let preview: Vec<&str> =
                            skipped.iter().take(3).map(String::as_str).collect();
                        format!(" (skipped invalid/unsupported: {})", preview.join(", "))
                    };
                    let _ = req.respond(error_json(
                        400,
                        scrub_catalog_str(
                            &redactor,
                            &format!(
                                "no supported photo files found in '{}'{}",
                                src_path.display(),
                                extra
                            ),
                        ),
                    ));
                    return;
                }

                match ensure_active_library_for_import(state, body.path.as_deref(), !body.dry_run) {
                    Ok((target, lib_opt)) => {
                        if body.dry_run {
                            let canon_dir = fs::canonicalize(&scan_root).unwrap_or(scan_root);
                            let src_uri = url::Url::from_file_path(&canon_dir)
                                .map(|u| scrub_catalog_str(&redactor, u.as_str()))
                                .unwrap_or_else(|()| {
                                    scrub_catalog_str(&redactor, &canon_dir.display().to_string())
                                });
                            let existing = lib_opt
                                .as_ref()
                                .and_then(|lib| lib.list_locations().ok())
                                .map_or(0, |v| v.len());
                            json_response(
                                200,
                                &serde_json::json!({
                                    "dry_run": true,
                                    "mode": "folder_scan",
                                    "source_uri": src_uri,
                                    "files_found": valid_files.len(),
                                    "skipped_files": skipped.len(),
                                    "existing_locations": existing,
                                    "events_emitted": 0,
                                }),
                            )
                        } else {
                            let lib = lib_opt.expect("non-dry-run ensures active library");
                            ingest_validated_folder_into_library(
                                state,
                                FolderIngestRequest {
                                    target: &target,
                                    lib: &lib,
                                    root_dir: &scan_root,
                                    media_files: &valid_files,
                                    scan_location: !is_single_file,
                                    mode_label: "folder_scan",
                                },
                                &redactor,
                            )
                        }
                    }
                    Err(e) => api_error_response(e, &redactor),
                }
            } else {
                let fmt_res = match format_param {
                    ImportFormatParam::Catalog(f) => Ok(f),
                    ImportFormatParam::Auto => CatalogFormat::infer_from_path(&src_path),
                    ImportFormatParam::Folder => unreachable!(),
                };
                match fmt_res {
                    Ok(source_format) => {
                        let preview_actor = ActorId::parse("mudroom-ui").expect("static actor");
                        let mut preview_opts =
                            ImportOptions::new(preview_actor, "mudroom".to_owned());
                        preview_opts.ignore_locks = body.ignore_locks;
                        if body.dry_run {
                            match import_with_format(source_format, &src_path, &preview_opts) {
                                Ok(imported) => json_response(
                                    200,
                                    &serde_json::json!({
                                        "dry_run": true,
                                        "mode": "catalog_import",
                                        "source_format": source_format.as_str(),
                                        "assets_imported": imported.state.active_assets().len(),
                                        "collections_imported": imported.state.active_collections().len(),
                                        "events_emitted": 0,
                                    }),
                                ),
                                Err(e) => {
                                    error_json(400, scrub_catalog_str(&redactor, &e.to_string()))
                                }
                            }
                        } else {
                            match ensure_active_library_for_import(
                                state,
                                body.path.as_deref(),
                                true,
                            ) {
                                Ok((target, Some(lib))) => {
                                    let actor = lib.actor_id().unwrap_or_else(|_| {
                                        ActorId::parse("mudroom-ui").expect("static actor")
                                    });
                                    let cat_id =
                                        lib.catalog_id().unwrap_or_else(|_| "mudroom".to_owned());
                                    let mut opts = ImportOptions::new(actor.clone(), cat_id);
                                    opts.ignore_locks = body.ignore_locks;
                                    match import_with_format(source_format, &src_path, &opts) {
                                        Ok(mut imported) => {
                                            if let Ok(cur) = lib.load_state() {
                                                for (aid, wm) in cur.actor_watermarks {
                                                    imported
                                                        .state
                                                        .actor_watermarks
                                                        .entry(aid)
                                                        .and_modify(|e| {
                                                            if wm > *e {
                                                                *e = wm.clone();
                                                            }
                                                        })
                                                        .or_insert(wm);
                                                }
                                            }
                                            let events_emitted = match imported
                                                .state
                                                .to_seed_events_now(&actor)
                                                .and_then(|evs| lib.append_events(&evs))
                                            {
                                                Ok(n) => n,
                                                Err(e) => {
                                                    let _ = req.respond(error_json(
                                                        400,
                                                        scrub_catalog_str(
                                                            &redactor,
                                                            &e.to_string(),
                                                        ),
                                                    ));
                                                    return;
                                                }
                                            };
                                            refresh_catalog_from_library(state, &target, &lib);
                                            broadcast_sse_event(
                                                state,
                                                BackendEvent::LibraryUpdated {
                                                    library_path: target.display().to_string(),
                                                },
                                                &redactor,
                                            );
                                            if let Ok(cid) = lib.catalog_id() {
                                                broadcast_sse_event(
                                                    state,
                                                    BackendEvent::CatalogMutated {
                                                        catalog_id: cid,
                                                        batch_id: None,
                                                        events_emitted,
                                                    },
                                                    &redactor,
                                                );
                                            }
                                            json_response(
                                                200,
                                                &serde_json::json!({
                                                    "dry_run": false,
                                                    "mode": "catalog_import",
                                                    "source_format": source_format.as_str(),
                                                    "assets_imported": imported.state.active_assets().len(),
                                                    "collections_imported": imported.state.active_collections().len(),
                                                    "events_emitted": events_emitted,
                                                }),
                                            )
                                        }
                                        Err(e) => error_json(
                                            400,
                                            scrub_catalog_str(&redactor, &e.to_string()),
                                        ),
                                    }
                                }
                                Ok((_, None)) => error_json(400, "failed to open library"),
                                Err(e) => api_error_response(e, &redactor),
                            }
                        }
                    }
                    Err(e) => error_json(400, scrub_catalog_str(&redactor, &e.to_string())),
                }
            }
        }
        Err((code, msg)) => error_json(code, scrub_catalog_str(&redactor, &msg)),
    };
    let _ = req.respond(resp);
}

fn validate_upload_batch_id(raw: &str) -> std::result::Result<&str, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.len() > 64
        || !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err("invalid batch_id (expected 1..=64 ASCII [A-Za-z0-9_-])".to_owned());
    }
    Ok(trimmed)
}

fn ensure_non_symlink_dir(path: &Path) -> std::result::Result<(), String> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return Err(format!("refusing symlink directory '{}'", path.display()));
        }
        if !meta.is_dir() {
            return Err(format!("'{}' is not a directory", path.display()));
        }
    }
    fs::create_dir_all(path).map_err(|e| e.to_string())
}

fn handle_library_import_upload(mut req: Request, state: &Arc<ServerState>, raw_url: &str) {
    let params = parse_query_params(raw_url);
    let lib_param = params.get("path").map(String::as_str);
    let redactor = build_catalog_redactor(state, None, lib_param);

    let batch_id = match params
        .get("batch_id")
        .map(String::as_str)
        .ok_or_else(|| "batch_id query parameter is required".to_owned())
        .and_then(validate_upload_batch_id)
    {
        Ok(b) => b.to_owned(),
        Err(e) => {
            let _ = req.respond(error_json(400, scrub_catalog_str(&redactor, &e)));
            return;
        }
    };

    let finalize = params.get("finalize").is_some_and(|v| {
        let t = v.trim();
        t == "1" || t.eq_ignore_ascii_case("true")
    });
    let ct = header_value(&req, "Content-Type")
        .and_then(|v| v.split(';').next())
        .map(str::trim)
        .unwrap_or("");
    if finalize && !ct.eq_ignore_ascii_case("application/json") {
        let _ = req.respond(error_json(
            415,
            "Content-Type must be application/json for finalize=1",
        ));
        return;
    }
    if !finalize && !ct.eq_ignore_ascii_case("application/octet-stream") {
        let _ = req.respond(error_json(
            415,
            "Content-Type must be application/octet-stream for file upload",
        ));
        return;
    }

    if finalize {
        let _write_guard = state
            .catalog_write_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let target = resolve_target_library_path(state, lib_param);
        let lib_dir = target
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let imports_dir = lib_dir.join("imports");
        let batch_dir = imports_dir.join(&batch_id);
        let is_symlink_dir =
            |p: &Path| fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink());
        let valid_files = if is_symlink_dir(&imports_dir) || is_symlink_dir(&batch_dir) {
            let _ = req.respond(error_json(400, "refusing symlink upload directory"));
            return;
        } else if !batch_dir.is_dir() {
            let _ = req.respond(error_json(400, "no uploaded files found for batch"));
            return;
        } else {
            match collect_validated_media_files(&batch_dir) {
                Ok((files, _)) if !files.is_empty() => files,
                Ok(_) => {
                    let _ = req.respond(error_json(
                        400,
                        "no valid supported photo files in upload batch",
                    ));
                    return;
                }
                Err(e) => {
                    let _ = req.respond(error_json(400, scrub_catalog_str(&redactor, &e)));
                    return;
                }
            }
        };
        let resp = match ensure_active_library_for_import(state, lib_param, true) {
            Ok((lib_target, Some(lib))) => ingest_validated_folder_into_library(
                state,
                FolderIngestRequest {
                    target: &lib_target,
                    lib: &lib,
                    root_dir: &batch_dir,
                    media_files: &valid_files,
                    scan_location: true,
                    mode_label: "browser_upload",
                },
                &redactor,
            ),
            Ok((_, None)) => error_json(400, "failed to open library"),
            Err(e) => api_error_response(e, &redactor),
        };
        let _ = req.respond(resp);
        return;
    }

    let raw_rel = params
        .get("rel_path")
        .map(String::as_str)
        .unwrap_or("")
        .trim()
        .replace('\\', "/");
    let rel_clean = raw_rel.trim_start_matches('/');
    let rel = match RelPath::parse(rel_clean) {
        Ok(r) => r,
        Err(e) => {
            let _ = req.respond(error_json(
                400,
                scrub_catalog_str(&redactor, &e.to_string()),
            ));
            return;
        }
    };
    if rel.components().any(|c| c.starts_with('.')) || is_ignored_media_filename(rel.file_name()) {
        let _ = req.respond(error_json(400, "unsupported or hidden filename in upload"));
        return;
    }

    let target = resolve_target_library_path(state, lib_param);
    let lib_dir = target
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let imports_dir = lib_dir.join("imports");
    let batch_dir = imports_dir.join(&batch_id);
    if let Err(e) = fs::create_dir_all(lib_dir)
        .map_err(|e| e.to_string())
        .and_then(|()| ensure_non_symlink_dir(&imports_dir))
        .and_then(|()| ensure_non_symlink_dir(&batch_dir))
    {
        let _ = req.respond(error_json(400, scrub_catalog_str(&redactor, &e)));
        return;
    }
    let canon_batch_dir = match fs::canonicalize(&batch_dir) {
        Ok(c) => c,
        Err(e) => {
            let _ = req.respond(error_json(
                400,
                scrub_catalog_str(&redactor, &e.to_string()),
            ));
            return;
        }
    };

    let mut cur_dir = batch_dir.clone();
    let comps: Vec<&str> = rel.components().collect();
    for dir_comp in &comps[..comps.len().saturating_sub(1)] {
        cur_dir = cur_dir.join(dir_comp);
        if let Err(e) = ensure_non_symlink_dir(&cur_dir) {
            let _ = req.respond(error_json(400, scrub_catalog_str(&redactor, &e)));
            return;
        }
    }
    let canon_parent = match fs::canonicalize(&cur_dir) {
        Ok(c) if c.starts_with(&canon_batch_dir) => c,
        Ok(_) => {
            let _ = req.respond(error_json(400, "upload path escapes batch directory"));
            return;
        }
        Err(e) => {
            let _ = req.respond(error_json(
                400,
                scrub_catalog_str(&redactor, &e.to_string()),
            ));
            return;
        }
    };
    let dest_path = canon_parent.join(rel.file_name());
    if let Ok(meta) = fs::symlink_metadata(&dest_path)
        && meta.file_type().is_symlink()
    {
        let _ = req.respond(error_json(400, "refusing symlink target path"));
        return;
    }

    let mut tmp_file = match tempfile::NamedTempFile::new_in(&canon_parent) {
        Ok(f) => f,
        Err(e) => {
            let _ = req.respond(error_json(
                400,
                scrub_catalog_str(&redactor, &e.to_string()),
            ));
            return;
        }
    };
    let copy_res = (|| -> std::result::Result<u64, (u16, String)> {
        let mut writer = BufWriter::new(tmp_file.as_file_mut());
        let mut limited = req.as_reader().take(MAX_IMPORT_UPLOAD_BYTES + 1);
        let written = std::io::copy(&mut limited, &mut writer).map_err(|e| (400, e.to_string()))?;
        writer.flush().map_err(|e| (400, e.to_string()))?;
        if written > MAX_IMPORT_UPLOAD_BYTES {
            return Err((413, "uploaded file exceeds 256 MiB limit".to_owned()));
        }
        if written == 0 {
            return Err((400, format!("'{}' is empty (0 bytes)", rel.file_name())));
        }
        Ok(written)
    })();

    let written = match copy_res {
        Ok(n) => n,
        Err((code, msg)) => {
            let _ = req.respond(error_json(code, scrub_catalog_str(&redactor, &msg)));
            return;
        }
    };

    if let Err(msg) = validate_import_media_file_as(tmp_file.path(), Path::new(rel.file_name())) {
        let _ = req.respond(error_json(400, scrub_catalog_str(&redactor, &msg)));
        return;
    }

    if let Err(e) = tmp_file.persist(&dest_path) {
        let _ = req.respond(error_json(
            400,
            scrub_catalog_str(&redactor, &e.error.to_string()),
        ));
        return;
    }

    let _ = req.respond(json_response(
        200,
        &serde_json::json!({
            "ok": true,
            "batch_id": batch_id,
            "rel_path": rel.as_str(),
            "byte_len": written,
        }),
    ));
}

fn handle_library_locations_list(req: Request, state: &Arc<ServerState>, raw_url: &str) {
    let params = parse_query_params(raw_url);
    let redactor = build_catalog_redactor(state, None, params.get("path").map(String::as_str));
    let resp = match open_active_library(state, params.get("path").map(String::as_str)) {
        Ok((target, lib)) => match lib.list_locations() {
            Ok(mut locs) => {
                for l in &mut locs {
                    l.redacted_uri = scrub_catalog_str(&redactor, &l.redacted_uri);
                }
                json_response(
                    200,
                    &serde_json::json!({
                        "library_path": target.display().to_string(),
                        "locations": locs,
                    }),
                )
            }
            Err(e) => error_json(400, scrub_catalog_str(&redactor, &e.to_string())),
        },
        Err(e) => error_json(400, scrub_catalog_str(&redactor, &e)),
    };
    let _ = req.respond(resp);
}

fn handle_library_location_defs_list(req: Request, state: &Arc<ServerState>, raw_url: &str) {
    let params = parse_query_params(raw_url);
    let redactor = build_catalog_redactor(state, None, params.get("path").map(String::as_str));
    let resp = match open_active_library(state, params.get("path").map(String::as_str)) {
        Ok((target, lib)) => match lib.list_location_defs() {
            Ok(defs) => json_response(
                200,
                &serde_json::json!({
                    "library_path": target.display().to_string(),
                    "location_defs": defs,
                }),
            ),
            Err(e) => error_json(400, scrub_catalog_str(&redactor, &e.to_string())),
        },
        Err(e) => error_json(400, scrub_catalog_str(&redactor, &e)),
    };
    let _ = req.respond(resp);
}

#[derive(Deserialize)]
struct LocationDefUpsertBody {
    #[serde(default)]
    path: Option<String>,
    def: LocationDef,
}

fn handle_library_location_defs_upsert(mut req: Request, state: &Arc<ServerState>) {
    let redactor = build_catalog_redactor(state, None, None);
    let resp = match read_json_body::<LocationDefUpsertBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(body) => {
            if let Some(ref uri) = body.def.canonical_uri
                && let Err(msg) = validate_no_inline_uri_secrets(uri.trim())
            {
                let _ = req.respond(error_json(400, scrub_catalog_str(&redactor, &msg)));
                return;
            }
            let _write_guard = state
                .catalog_write_lock
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            match open_active_library(state, body.path.as_deref()) {
                Ok((target, lib)) => match lib.upsert_location_def(body.def.clone()) {
                    Ok(_) => {
                        refresh_catalog_from_library(state, &target, &lib);
                        broadcast_sse_event(
                            state,
                            BackendEvent::IoStateUpdated {
                                scope: "locations".to_owned(),
                            },
                            &redactor,
                        );
                        if let Ok(cid) = lib.catalog_id() {
                            broadcast_sse_event(
                                state,
                                BackendEvent::CatalogMutated {
                                    catalog_id: cid,
                                    batch_id: None,
                                    events_emitted: 1,
                                },
                                &redactor,
                            );
                        }
                        json_response(
                            200,
                            &serde_json::json!({
                                "location_id": body.def.location_id,
                                "events_emitted": 1,
                            }),
                        )
                    }
                    Err(e) => error_json(400, scrub_catalog_str(&redactor, &e.to_string())),
                },
                Err(e) => error_json(400, scrub_catalog_str(&redactor, &e)),
            }
        }
        Err((code, e)) => error_json(code, e),
    };
    let _ = req.respond(resp);
}

#[derive(Deserialize)]
struct LocationAliasBody {
    #[serde(default)]
    path: Option<String>,
    location_id: String,
    uri: String,
}

fn handle_library_locations_alias(mut req: Request, state: &Arc<ServerState>) {
    let redactor = build_catalog_redactor(state, None, None);
    let _write_guard = state
        .catalog_write_lock
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let resp = match read_json_body::<LocationAliasBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(body) => {
            if let Err(msg) = validate_no_inline_uri_secrets(body.uri.trim()) {
                let _ = req.respond(error_json(400, scrub_catalog_str(&redactor, &msg)));
                return;
            }
            let cfg_path = state
                .config_path
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            match (
                LocationId::parse(body.location_id.trim()),
                open_active_library(state, body.path.as_deref()),
            ) {
                (Ok(loc_id), Ok((target, lib))) => {
                    match lib.bind_local_location_alias(
                        &loc_id,
                        body.uri.trim(),
                        cfg_path.as_deref(),
                    ) {
                        Ok(mut rec) => {
                            {
                                let mut cfg_guard = state
                                    .mudroom_config
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner());
                                cfg_guard
                                    .library
                                    .location_aliases
                                    .insert(loc_id.clone(), rec.redacted_uri.clone());
                            }
                            refresh_catalog_from_library(state, &target, &lib);
                            broadcast_sse_event(
                                state,
                                BackendEvent::IoStateUpdated {
                                    scope: "locations".to_owned(),
                                },
                                &redactor,
                            );
                            rec.redacted_uri = scrub_catalog_str(&redactor, &rec.redacted_uri);
                            json_response(
                                200,
                                &serde_json::json!({
                                    "location": rec,
                                    "events_emitted": 0,
                                }),
                            )
                        }
                        Err(e) => error_json(400, scrub_catalog_str(&redactor, &e.to_string())),
                    }
                }
                (Err(e), _) => error_json(400, scrub_catalog_str(&redactor, &e.to_string())),
                (_, Err(e)) => error_json(400, scrub_catalog_str(&redactor, &e)),
            }
        }
        Err((code, e)) => error_json(code, e),
    };
    let _ = req.respond(resp);
}

#[derive(Deserialize)]
struct LocationRegisterBody {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    location_id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    uri: String,
    #[serde(default)]
    role: Option<LocationUsageRole>,
    #[serde(default)]
    scan: bool,
}

fn handle_library_locations_register(mut req: Request, state: &Arc<ServerState>) {
    let redactor = build_catalog_redactor(state, None, None);
    let resp = match read_json_body::<LocationRegisterBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(body) => {
            if let Err(msg) = validate_no_inline_uri_secrets(body.uri.trim()) {
                let _ = req.respond(error_json(400, scrub_catalog_str(&redactor, &msg)));
                return;
            }
            let _write_guard = state
                .catalog_write_lock
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            match (
                EndpointUri::parse(body.uri.trim()),
                open_active_library(state, body.path.as_deref()),
            ) {
                (Ok(uri), Ok((target, lib))) => {
                    let loc_res = if let Some(raw_id) = body
                        .location_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        LocationId::parse(raw_id)
                            .map_err(|e| e.to_string())
                            .and_then(|id| {
                                let label = body
                                    .name
                                    .as_deref()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or(raw_id)
                                    .to_owned();
                                let mut rec = LocationRecord {
                                    id,
                                    name: label,
                                    kind: LocationKind::from_scheme(uri.scheme()),
                                    redacted_uri: redact_uri_credentials(uri.as_str()),
                                    volume_identity: None,
                                    role: body.role.unwrap_or_default(),
                                    auth_binding: None,
                                    reachability: ReachabilityState::Offline {
                                        last_seen_ms: None,
                                        reason: "registered".to_owned(),
                                    },
                                    last_online_ms: None,
                                    indexed_file_count: 0,
                                    indexed_total_bytes: 0,
                                };
                                lib.upsert_location(&rec).map_err(|e| e.to_string())?;
                                rec.redacted_uri = scrub_catalog_str(&redactor, &rec.redacted_uri);
                                Ok(rec)
                            })
                    } else {
                        let role = body.role.unwrap_or_default();
                        lib.ensure_location_for_uri(&uri, role, now_utc_ms())
                            .map_err(|e| e.to_string())
                            .and_then(|mut rec| {
                                if let Some(lbl) = body
                                    .name
                                    .as_deref()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                {
                                    rec.name = lbl.to_owned();
                                    lib.upsert_location(&rec).map_err(|e| e.to_string())?;
                                }
                                rec.redacted_uri = scrub_catalog_str(&redactor, &rec.redacted_uri);
                                Ok(rec)
                            })
                    };
                    match loc_res {
                        Ok(loc) => {
                            let scan_report = if body.scan {
                                let cfg = active_config(state);
                                match lib.scan_location_index(
                                    &loc.id,
                                    &ScanLocationOptions::default(),
                                    &cfg,
                                ) {
                                    Ok(r) => Some(r),
                                    Err(e) => {
                                        let _ = req.respond(error_json(
                                            400,
                                            scrub_catalog_str(&redactor, &e.to_string()),
                                        ));
                                        return;
                                    }
                                }
                            } else {
                                None
                            };
                            broadcast_sse_event(
                                state,
                                BackendEvent::LibraryUpdated {
                                    library_path: target.display().to_string(),
                                },
                                &redactor,
                            );
                            json_response(
                                200,
                                &serde_json::json!({
                                    "location": loc,
                                    "scan_report": scan_report,
                                }),
                            )
                        }
                        Err(e) => api_error_response(e, &redactor),
                    }
                }
                (Err(e), _) => error_json(400, scrub_catalog_str(&redactor, &e.to_string())),
                (_, Err(e)) => error_json(400, scrub_catalog_str(&redactor, &e)),
            }
        }
        Err((code, msg)) => error_json(code, scrub_catalog_str(&redactor, &msg)),
    };
    let _ = req.respond(resp);
}

#[derive(Deserialize)]
struct LocationProbeBody {
    #[serde(default)]
    path: Option<String>,
    location_id: String,
}

fn handle_library_locations_probe(mut req: Request, state: &Arc<ServerState>) {
    let redactor = build_catalog_redactor(state, None, None);
    let resp = match read_json_body::<LocationProbeBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(body) => {
            let _write_guard = state
                .catalog_write_lock
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            match (
                LocationId::parse(body.location_id.trim()),
                open_active_library(state, body.path.as_deref()),
            ) {
                (Ok(loc_id), Ok((target, lib))) => {
                    let cfg = active_config(state);
                    match lib.probe_location_presence(&loc_id, &cfg) {
                        Ok(mut loc) => {
                            loc.redacted_uri = scrub_catalog_str(&redactor, &loc.redacted_uri);
                            broadcast_sse_event(
                                state,
                                BackendEvent::LibraryUpdated {
                                    library_path: target.display().to_string(),
                                },
                                &redactor,
                            );
                            json_response(200, &serde_json::json!({ "location": loc }))
                        }
                        Err(e) => api_error_response(ApiErr::from_catalog(e), &redactor),
                    }
                }
                (Err(e), _) => error_json(400, scrub_catalog_str(&redactor, &e.to_string())),
                (_, Err(e)) => error_json(400, scrub_catalog_str(&redactor, &e)),
            }
        }
        Err((code, msg)) => error_json(code, scrub_catalog_str(&redactor, &msg)),
    };
    let _ = req.respond(resp);
}

fn handle_library_locations_delete(
    req: Request,
    state: &Arc<ServerState>,
    path: &str,
    raw_url: &str,
) {
    let params = parse_query_params(raw_url);
    let redactor = build_catalog_redactor(state, None, params.get("path").map(String::as_str));
    let raw_id = decode_url_segment(path.strip_prefix("/api/library/locations/").unwrap_or(""));
    let _write_guard = state
        .catalog_write_lock
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let resp = match (
        LocationId::parse(raw_id.trim()),
        open_active_library(state, params.get("path").map(String::as_str)),
    ) {
        (Ok(loc_id), Ok((target, lib))) => match lib.remove_location(&loc_id) {
            Ok(removed) => {
                broadcast_sse_event(
                    state,
                    BackendEvent::LibraryUpdated {
                        library_path: target.display().to_string(),
                    },
                    &redactor,
                );
                json_response(
                    200,
                    &serde_json::json!({
                        "location_id": loc_id,
                        "removed": removed,
                    }),
                )
            }
            Err(e) => error_json(400, scrub_catalog_str(&redactor, &e.to_string())),
        },
        (Err(e), _) => error_json(400, scrub_catalog_str(&redactor, &e.to_string())),
        (_, Err(e)) => error_json(400, scrub_catalog_str(&redactor, &e)),
    };
    let _ = req.respond(resp);
}

fn parse_workspace_doc_route(path: &str) -> std::result::Result<(String, String), ApiErr> {
    let rest = path.strip_prefix("/api/workspace/docs/").unwrap_or("");
    let Some((raw_ns, raw_id)) = rest.split_once('/') else {
        return Err(ApiErr::bad(
            "expected /api/workspace/docs/:namespace/:doc_id",
        ));
    };
    if raw_id.contains('/') {
        return Err(ApiErr::bad(
            "workspace doc path must have exactly two segments (:namespace/:doc_id)",
        ));
    }
    Ok((decode_url_segment(raw_ns), decode_url_segment(raw_id)))
}

fn workspace_doc_to_json(doc: &WorkspaceDoc, updated_at_ms: i64) -> serde_json::Value {
    let payload: serde_json::Value =
        serde_json::from_str(&doc.payload_json).unwrap_or(serde_json::Value::Null);
    serde_json::json!({
        "namespace": doc.namespace,
        "doc_id": doc.doc_id,
        "schema_version": doc.schema_version,
        "payload_json": doc.payload_json,
        "payload": payload,
        "updated_at_ms": updated_at_ms,
    })
}

fn handle_workspace_docs_list(req: Request, state: &Arc<ServerState>, raw_url: &str) {
    let params = parse_query_params(raw_url);
    let redactor = build_catalog_redactor(state, None, params.get("path").map(String::as_str));
    let ns_filter = params
        .get("namespace")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());
    let resp = match open_active_library(state, params.get("path").map(String::as_str)) {
        Ok((target, lib)) => match lib.list_workspace_docs(ns_filter) {
            Ok(docs) => {
                let rows: Vec<serde_json::Value> = docs
                    .iter()
                    .map(|(doc, ts)| workspace_doc_to_json(doc, *ts))
                    .collect();
                json_response(
                    200,
                    &serde_json::json!({
                        "library_path": scrub_catalog_str(&redactor, &target.display().to_string()),
                        "count": rows.len(),
                        "docs": rows,
                    }),
                )
            }
            Err(e) => api_error_response(e, &redactor),
        },
        Err(e) => error_json(400, scrub_catalog_str(&redactor, &e)),
    };
    let _ = req.respond(resp);
}

fn handle_workspace_doc_get(req: Request, state: &Arc<ServerState>, path: &str, raw_url: &str) {
    let params = parse_query_params(raw_url);
    let redactor = build_catalog_redactor(state, None, params.get("path").map(String::as_str));
    let (ns, doc_id) = match parse_workspace_doc_route(path) {
        Ok(pair) => pair,
        Err(e) => {
            let _ = req.respond(api_error_response(e, &redactor));
            return;
        }
    };
    let resp = match open_active_library(state, params.get("path").map(String::as_str)) {
        Ok((_, lib)) => match lib.get_workspace_doc(&ns, &doc_id) {
            Ok(Some((doc, ts))) => json_response(200, &workspace_doc_to_json(&doc, ts)),
            Ok(None) => api_error_response(
                ApiErr::not_found(format!("workspace doc '{ns}/{doc_id}' not found")),
                &redactor,
            ),
            Err(e) => api_error_response(e, &redactor),
        },
        Err(e) => error_json(400, scrub_catalog_str(&redactor, &e)),
    };
    let _ = req.respond(resp);
}

const fn default_workspace_doc_schema_version() -> u32 {
    1
}

#[derive(Deserialize)]
struct WorkspaceDocUpsertBody {
    #[serde(default)]
    path: Option<String>,
    #[serde(default = "default_workspace_doc_schema_version")]
    schema_version: u32,
    #[serde(default)]
    payload_json: Option<String>,
    #[serde(default)]
    payload: Option<serde_json::Value>,
}

fn handle_workspace_doc_put(mut req: Request, state: &Arc<ServerState>, path: &str) {
    let initial_redactor = build_catalog_redactor(state, None, None);
    let (ns, doc_id) = match parse_workspace_doc_route(path) {
        Ok(pair) => pair,
        Err(e) => {
            let _ = req.respond(api_error_response(e, &initial_redactor));
            return;
        }
    };
    let body = match read_json_body::<WorkspaceDocUpsertBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(b) => b,
        Err((code, e)) => {
            let _ = req.respond(error_json(code, scrub_catalog_str(&initial_redactor, &e)));
            return;
        }
    };
    let redactor = build_catalog_redactor(state, None, body.path.as_deref());
    let (payload_json, payload_val) = match (body.payload_json, body.payload) {
        (Some(_), Some(_)) => {
            let _ = req.respond(error_json(
                400,
                "provide either payload_json or payload, not both".to_owned(),
            ));
            return;
        }
        (Some(raw), None) => match serde_json::from_str::<serde_json::Value>(&raw) {
            Ok(v) => (raw, v),
            Err(e) => {
                let _ = req.respond(error_json(
                    400,
                    scrub_catalog_str(&redactor, &e.to_string()),
                ));
                return;
            }
        },
        (None, Some(val)) => match serde_json::to_string(&val) {
            Ok(s) => (s, val),
            Err(e) => {
                let _ = req.respond(error_json(
                    400,
                    scrub_catalog_str(&redactor, &e.to_string()),
                ));
                return;
            }
        },
        (None, None) => {
            let _ = req.respond(error_json(
                400,
                "payload_json or payload is required".to_owned(),
            ));
            return;
        }
    };
    if let Err(e) = validate_workspace_doc_fields(&ns, &doc_id, body.schema_version, &payload_json)
    {
        let _ = req.respond(api_error_response(e, &redactor));
        return;
    }

    let _write_guard = state
        .catalog_write_lock
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let resp = match open_active_library(state, body.path.as_deref()) {
        Ok((target, lib)) => match lib.upsert_workspace_doc(WorkspaceDoc {
            namespace: ns.clone(),
            doc_id: doc_id.clone(),
            schema_version: body.schema_version,
            payload_json: payload_json.clone(),
        }) {
            Ok(_) => {
                broadcast_sse_event(
                    state,
                    BackendEvent::LibraryUpdated {
                        library_path: target.display().to_string(),
                    },
                    &redactor,
                );
                json_response(
                    200,
                    &serde_json::json!({
                        "namespace": ns,
                        "doc_id": doc_id,
                        "schema_version": body.schema_version,
                        "payload": payload_val,
                        "payload_json": payload_json,
                        "events_emitted": 1,
                    }),
                )
            }
            Err(e) => api_error_response(e, &redactor),
        },
        Err(e) => error_json(400, scrub_catalog_str(&redactor, &e)),
    };
    let _ = req.respond(resp);
}

fn handle_workspace_doc_delete(req: Request, state: &Arc<ServerState>, path: &str, raw_url: &str) {
    let params = parse_query_params(raw_url);
    let redactor = build_catalog_redactor(state, None, params.get("path").map(String::as_str));
    let (ns, doc_id) = match parse_workspace_doc_route(path) {
        Ok(pair) => pair,
        Err(e) => {
            let _ = req.respond(api_error_response(e, &redactor));
            return;
        }
    };
    let _write_guard = state
        .catalog_write_lock
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let resp = match open_active_library(state, params.get("path").map(String::as_str)) {
        Ok((target, lib)) => match lib.remove_workspace_doc(&ns, &doc_id) {
            Ok(_) => {
                broadcast_sse_event(
                    state,
                    BackendEvent::LibraryUpdated {
                        library_path: target.display().to_string(),
                    },
                    &redactor,
                );
                json_response(
                    200,
                    &serde_json::json!({
                        "namespace": ns,
                        "doc_id": doc_id,
                        "removed": true,
                        "events_emitted": 1,
                    }),
                )
            }
            Err(e) => api_error_response(e, &redactor),
        },
        Err(e) => error_json(400, scrub_catalog_str(&redactor, &e)),
    };
    let _ = req.respond(resp);
}

fn preview_uri_prefix_matches(raw: &str, from_norm: &str) -> bool {
    let trimmed = raw.trim_end_matches('/');
    let from_trimmed = from_norm.trim_end_matches('/');
    trimmed == from_trimmed || trimmed.starts_with(&format!("{from_trimmed}/"))
}

fn preview_rebind_location_prefix(
    lib: &LibraryStore,
    from_raw: &str,
    to_raw: &str,
) -> std::result::Result<RebindLocationReport, CatalogError> {
    let from_norm = normalize_location_uri_prefix(from_raw)
        .map_err(|e| CatalogError::InvalidPath(e.to_string()))?;
    let to_norm = normalize_location_uri_prefix(to_raw)
        .map_err(|e| CatalogError::InvalidPath(e.to_string()))?;
    let locs = lib.list_locations()?;
    let mut locations_rebound = 0usize;
    let mut prefixes = vec![from_norm.clone()];
    for loc in &locs {
        if preview_uri_prefix_matches(&loc.redacted_uri, &from_norm) {
            locations_rebound += 1;
            prefixes.push(loc.redacted_uri.clone());
        }
    }
    let state = lib.load_state()?;
    let mut assets_rebound = std::collections::BTreeSet::new();
    let mut bindings_rebound = 0usize;
    for asset in state.active_assets() {
        for b in &asset.locations {
            if prefixes
                .iter()
                .any(|p| preview_uri_prefix_matches(b.endpoint_uri.as_str(), p))
            {
                assets_rebound.insert(AssetKey(asset.id));
                bindings_rebound += 1;
            }
        }
    }
    Ok(RebindLocationReport {
        locations_rebound,
        assets_rebound: assets_rebound.len(),
        bindings_rebound,
        events_emitted: 0,
        normalized_from: from_norm,
        normalized_to: to_norm,
        normalized_volume_identity: None,
    })
}

#[derive(Deserialize)]
struct LocationRebindBody {
    #[serde(default)]
    path: Option<String>,
    from_prefix: String,
    to_prefix: String,
    #[serde(default)]
    dry_run: bool,
}

fn handle_library_locations_rebind(mut req: Request, state: &Arc<ServerState>) {
    let redactor = build_catalog_redactor(state, None, None);
    let resp = match read_json_body::<LocationRebindBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(body) => {
            let from_trim = body.from_prefix.trim();
            let to_trim = body.to_prefix.trim();
            if let Err(msg) = validate_no_inline_uri_secrets(from_trim)
                .and_then(|()| validate_no_inline_uri_secrets(to_trim))
            {
                let _ = req.respond(error_json(400, scrub_catalog_str(&redactor, &msg)));
                return;
            }
            let _write_guard = state
                .catalog_write_lock
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            match open_active_library(state, body.path.as_deref()) {
                Ok((target, lib)) => {
                    let rep_res = if body.dry_run {
                        preview_rebind_location_prefix(&lib, from_trim, to_trim)
                    } else {
                        lib.rebind_location_prefix(&RebindLocationOptions {
                            from_prefix: from_trim.to_owned(),
                            to_prefix: to_trim.to_owned(),
                            volume_identity: None,
                            verify: true,
                        })
                    };
                    match rep_res {
                        Ok(mut rep) => {
                            rep.normalized_from =
                                scrub_catalog_str(&redactor, &rep.normalized_from);
                            rep.normalized_to = scrub_catalog_str(&redactor, &rep.normalized_to);
                            if !body.dry_run {
                                refresh_catalog_from_library(state, &target, &lib);
                                broadcast_sse_event(
                                    state,
                                    BackendEvent::LibraryUpdated {
                                        library_path: target.display().to_string(),
                                    },
                                    &redactor,
                                );
                            }
                            json_response(
                                200,
                                &serde_json::json!({
                                    "dry_run": body.dry_run,
                                    "locations_rebound": rep.locations_rebound,
                                    "assets_rebound": rep.assets_rebound,
                                    "bindings_rebound": rep.bindings_rebound,
                                    "events_emitted": rep.events_emitted,
                                    "normalized_from": rep.normalized_from,
                                    "normalized_to": rep.normalized_to,
                                    "normalized_volume_identity": rep.normalized_volume_identity,
                                }),
                            )
                        }
                        Err(e) => api_error_response(ApiErr::from_catalog(e), &redactor),
                    }
                }
                Err(e) => api_error_response(e, &redactor),
            }
        }
        Err((code, msg)) => error_json(code, scrub_catalog_str(&redactor, &msg)),
    };
    let _ = req.respond(resp);
}

#[derive(Deserialize)]
struct LocationScanBody {
    #[serde(default)]
    path: Option<String>,
    location_id: String,
}

fn handle_library_locations_scan(mut req: Request, state: &Arc<ServerState>) {
    let redactor = build_catalog_redactor(state, None, None);
    let resp = match read_json_body::<LocationScanBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(body) => {
            let _write_guard = state
                .catalog_write_lock
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            match (
                LocationId::parse(body.location_id.trim()),
                open_active_library(state, body.path.as_deref()),
            ) {
                (Ok(loc_id), Ok((target, lib))) => {
                    let cfg = active_config(state);
                    match lib.scan_location_index(&loc_id, &ScanLocationOptions::default(), &cfg) {
                        Ok(rep) => {
                            broadcast_sse_event(
                                state,
                                BackendEvent::LibraryUpdated {
                                    library_path: target.display().to_string(),
                                },
                                &redactor,
                            );
                            json_response(200, &rep)
                        }
                        Err(e) => api_error_response(ApiErr::from_catalog(e), &redactor),
                    }
                }
                (Err(e), _) => error_json(400, scrub_catalog_str(&redactor, &e.to_string())),
                (_, Err(e)) => error_json(400, scrub_catalog_str(&redactor, &e)),
            }
        }
        Err((code, msg)) => error_json(code, scrub_catalog_str(&redactor, &msg)),
    };
    let _ = req.respond(resp);
}

fn handle_io_index_list(req: Request, state: &Arc<ServerState>, raw_url: &str) {
    let params = parse_query_params(raw_url);
    let redactor = build_catalog_redactor(state, None, params.get("path").map(String::as_str));
    let resp = match open_active_library(state, params.get("path").map(String::as_str)) {
        Ok((target, lib)) => {
            let files_res = match params
                .get("location_id")
                .map(String::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(raw_loc) => LocationId::parse(raw_loc)
                    .map_err(|e| ApiErr::bad(e.to_string()))
                    .and_then(|loc_id| {
                        lib.list_indexed_files(&loc_id)
                            .map_err(ApiErr::from_catalog)
                    }),
                None => lib.list_all_indexed_files().map_err(ApiErr::from_catalog),
            };
            match files_res {
                Ok(mut files) => {
                    if let Some(q) = params
                        .get("q")
                        .map(String::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        let q_low = q.to_ascii_lowercase();
                        files.retain(|f| f.rel_path.as_str().to_ascii_lowercase().contains(&q_low));
                    }
                    let total = files.len();
                    if let Some(limit) = params
                        .get("limit")
                        .and_then(|v| v.parse::<usize>().ok())
                        .filter(|l| *l > 0)
                    {
                        files.truncate(limit);
                    }
                    json_response(
                        200,
                        &serde_json::json!({
                            "library_path": target.display().to_string(),
                            "total": total,
                            "files": files,
                        }),
                    )
                }
                Err(e) => api_error_response(e, &redactor),
            }
        }
        Err(e) => error_json(400, scrub_catalog_str(&redactor, &e)),
    };
    let _ = req.respond(resp);
}

fn handle_link_suggestions_list(req: Request, state: &Arc<ServerState>, raw_url: &str) {
    let params = parse_query_params(raw_url);
    let redactor = build_catalog_redactor(state, None, params.get("path").map(String::as_str));
    let resp = match open_writable_catalog_target(state, params.get("path").map(String::as_str)) {
        Ok((cat, _, _)) => match cat.load_state_and_events() {
            Ok((cat_state, _)) => {
                let mut suggestions = cat_state.link_suggestions();
                for s in &mut suggestions {
                    s.rationale = scrub_catalog_str(&redactor, &s.rationale);
                }
                let mut val = serde_json::json!({
                    "catalog_id": cat_state.catalog_id,
                    "suggestions": suggestions,
                });
                if let Some(arr) = val.get_mut("suggestions").and_then(|v| v.as_array_mut()) {
                    for item in arr {
                        if let Some(loc) = item
                            .get_mut("incoming_location")
                            .and_then(|v| v.as_object_mut())
                            && let Some(ep) = loc.get("endpoint_uri").and_then(|v| v.as_str())
                        {
                            let clean_ep = scrub_catalog_str(&redactor, ep);
                            loc.insert(
                                "endpoint_uri".to_owned(),
                                serde_json::Value::String(clean_ep),
                            );
                        }
                    }
                }
                json_response(200, &val)
            }
            Err(e) => error_json(400, scrub_catalog_str(&redactor, &e.to_string())),
        },
        Err(e) => error_json(400, scrub_catalog_str(&redactor, &e)),
    };
    let _ = req.respond(resp);
}

#[derive(Deserialize, Default)]
struct OptionalPathBody {
    #[serde(default)]
    path: Option<String>,
}

fn handle_link_suggestion_resolve(mut req: Request, state: &Arc<ServerState>, path: &str) {
    let redactor = build_catalog_redactor(state, None, None);
    let rest = path
        .strip_prefix("/api/library/link-suggestions/")
        .unwrap_or("");
    let (id, confirm) = if let Some(s) = rest.strip_suffix("/confirm") {
        (decode_url_segment(s).trim().to_owned(), true)
    } else if let Some(s) = rest.strip_suffix("/reject") {
        (decode_url_segment(s).trim().to_owned(), false)
    } else {
        let _ = req.respond(error_json(404, "unknown link-suggestion action"));
        return;
    };
    let body = match read_optional_json_body::<OptionalPathBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(b) => b,
        Err((code, msg)) => {
            let _ = req.respond(error_json(code, scrub_catalog_str(&redactor, &msg)));
            return;
        }
    };
    let resp = match run_catalog_mutation(state, body.path.as_deref(), |cat_state, clock, _| {
        let actor = clock.last().actor_id.clone();
        let evs = resolve_link_suggestion(cat_state, &actor, &id, confirm)
            .map_err(ApiErr::from_catalog)?;
        Ok((evs, ()))
    }) {
        Ok((cat_state, evs, ())) => {
            broadcast_sse_event(
                state,
                BackendEvent::CatalogMutated {
                    catalog_id: cat_state.catalog_id.clone(),
                    batch_id: None,
                    events_emitted: evs.len(),
                },
                &redactor,
            );
            json_response(
                200,
                &serde_json::json!({
                    "catalog_id": cat_state.catalog_id,
                    "suggestion_id": id,
                    "status": if confirm { "confirmed" } else { "rejected" },
                    "events_emitted": evs.len(),
                }),
            )
        }
        Err(e) => api_error_response(e, &redactor),
    };
    let _ = req.respond(resp);
}

fn handle_watchers_list(req: Request, state: &Arc<ServerState>, raw_url: &str) {
    let params = parse_query_params(raw_url);
    let redactor = build_catalog_redactor(state, None, params.get("path").map(String::as_str));
    let resp = match open_active_library(state, params.get("path").map(String::as_str)) {
        Ok((target, lib)) => match lib.list_watchers() {
            Ok(watchers) => json_response(
                200,
                &serde_json::json!({
                    "library_path": target.display().to_string(),
                    "watchers": watchers,
                }),
            ),
            Err(e) => error_json(400, scrub_catalog_str(&redactor, &e.to_string())),
        },
        Err(e) => error_json(400, scrub_catalog_str(&redactor, &e)),
    };
    let _ = req.respond(resp);
}

#[derive(Deserialize)]
struct WatcherUpsertBody {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    id: Option<String>,
    name: String,
    #[serde(default = "default_true")]
    enabled: bool,
    sources: Vec<mudroom_core::WatcherSource>,
    dest_location_ids: Vec<LocationId>,
    #[serde(default)]
    template: Option<String>,
    #[serde(default)]
    filter_mode: Option<String>,
    #[serde(default)]
    trigger_mode: WatcherTriggerMode,
    #[serde(default = "default_quiescence")]
    quiescence_ms: u64,
    #[serde(default = "default_poll_ms")]
    poll_interval_ms: u64,
    #[serde(default = "default_true")]
    emit_initial: bool,
    #[serde(default)]
    mode: TransferMode,
    #[serde(default = "default_true")]
    stamp_ingest_tags: bool,
    #[serde(default)]
    resource_preset: ResourcePreset,
}

const fn default_quiescence() -> u64 {
    2000
}
const fn default_poll_ms() -> u64 {
    2000
}

fn handle_watchers_upsert(mut req: Request, state: &Arc<ServerState>) {
    let redactor = build_catalog_redactor(state, None, None);
    let resp = match read_json_body::<WatcherUpsertBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(body) => {
            let _write_guard = state
                .catalog_write_lock
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            match open_active_library(state, body.path.as_deref()) {
                Ok((target, lib)) => {
                    let wid = match body.id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                        Some(raw) => match WatcherId::parse(raw) {
                            Ok(w) => w,
                            Err(e) => {
                                let _ = req.respond(error_json(
                                    400,
                                    scrub_catalog_str(&redactor, &e.to_string()),
                                ));
                                return;
                            }
                        },
                        None => {
                            let slug: String = body
                                .name
                                .chars()
                                .map(|c| {
                                    if c.is_ascii_alphanumeric() {
                                        c.to_ascii_lowercase()
                                    } else {
                                        '-'
                                    }
                                })
                                .collect();
                            let h = mudroom_io::hash_bytes(
                                format!("{}:{}", body.name, now_utc_ms()).as_bytes(),
                            );
                            let id_str = format!(
                                "w-{}-{}",
                                slug.trim_matches('-').chars().take(16).collect::<String>(),
                                h.short_hex_8()
                            );
                            match WatcherId::parse(&id_str) {
                                Ok(w) => w,
                                Err(e) => {
                                    let _ = req.respond(error_json(
                                        400,
                                        scrub_catalog_str(&redactor, &e.to_string()),
                                    ));
                                    return;
                                }
                            }
                        }
                    };
                    let mut transform = PathTransformConfig::default();
                    if let Some(tpl) = body
                        .template
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        transform.template = tpl.to_owned();
                    }
                    let filter_mode = match body
                        .filter_mode
                        .as_deref()
                        .map(str::trim)
                        .map(str::to_ascii_lowercase)
                        .as_deref()
                    {
                        None | Some("") | Some("queue_human_filter") | Some("cull_before_copy") => {
                            IngestFilterMode::QueueHumanFilter
                        }
                        Some("immediate") => IngestFilterMode::Immediate,
                        Some(other) => {
                            let _ = req.respond(error_json(
                                400,
                                scrub_catalog_str(
                                    &redactor,
                                    &format!("invalid filter_mode '{other}'"),
                                ),
                            ));
                            return;
                        }
                    };
                    let spec = WatcherSpec {
                        id: wid,
                        name: body.name,
                        enabled: body.enabled,
                        sources: body.sources,
                        trigger_mode: body.trigger_mode,
                        filter_mode,
                        quiescence_ms: body.quiescence_ms,
                        poll_interval_ms: body.poll_interval_ms,
                        emit_initial: body.emit_initial,
                        mode: body.mode,
                        dest_location_ids: body.dest_location_ids,
                        path_transform: transform,
                        stamp_ingest_tags: body.stamp_ingest_tags,
                        resource_preset: body.resource_preset,
                    };
                    match lib.upsert_watcher_spec(&spec) {
                        Ok(()) => {
                            broadcast_sse_event(
                                state,
                                BackendEvent::IoStateUpdated {
                                    scope: format!("watcher:{}", spec.id),
                                },
                                &redactor,
                            );
                            json_response(
                                200,
                                &serde_json::json!({
                                    "library_path": target.display().to_string(),
                                    "watcher": spec,
                                }),
                            )
                        }
                        Err(e) => error_json(400, scrub_catalog_str(&redactor, &e.to_string())),
                    }
                }
                Err(e) => error_json(400, scrub_catalog_str(&redactor, &e)),
            }
        }
        Err((code, msg)) => error_json(code, scrub_catalog_str(&redactor, &msg)),
    };
    let _ = req.respond(resp);
}

fn handle_watcher_action(mut req: Request, state: &Arc<ServerState>, path: &str) {
    let redactor = build_catalog_redactor(state, None, None);
    let rest = path.strip_prefix("/api/io/watchers/").unwrap_or("");
    let (raw_id, action) = if let Some(id) = rest.strip_suffix("/enable") {
        (decode_url_segment(id), "enable")
    } else if let Some(id) = rest.strip_suffix("/disable") {
        (decode_url_segment(id), "disable")
    } else if let Some(id) = rest.strip_suffix("/run-once") {
        (decode_url_segment(id), "run-once")
    } else {
        let _ = req.respond(error_json(404, "unknown watcher action"));
        return;
    };
    let body = match read_optional_json_body::<OptionalPathBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(b) => b,
        Err((code, msg)) => {
            let _ = req.respond(error_json(code, scrub_catalog_str(&redactor, &msg)));
            return;
        }
    };
    let _write_guard = state
        .catalog_write_lock
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let resp = match (
        WatcherId::parse(raw_id.trim()),
        open_active_library(state, body.path.as_deref()),
    ) {
        (Ok(wid), Ok((target, lib))) => match action {
            "enable" | "disable" => {
                let enabled = action == "enable";
                match lib.set_watcher_enabled(&wid, enabled) {
                    Ok(spec) => {
                        broadcast_sse_event(
                            state,
                            BackendEvent::IoStateUpdated {
                                scope: format!("watcher:{wid}"),
                            },
                            &redactor,
                        );
                        json_response(200, &spec)
                    }
                    Err(e) => error_json(400, scrub_catalog_str(&redactor, &e.to_string())),
                }
            }
            "run-once" => match run_watcher_once_inner(state, &target, &lib, &wid, &redactor) {
                Ok(res) => {
                    broadcast_sse_event(
                        state,
                        BackendEvent::IoStateUpdated {
                            scope: format!("watcher:{wid}"),
                        },
                        &redactor,
                    );
                    json_response(200, &res)
                }
                Err(e) => api_error_response(e, &redactor),
            },
            _ => error_json(404, "unknown watcher action"),
        },
        (Err(e), _) => error_json(400, scrub_catalog_str(&redactor, &e.to_string())),
        (_, Err(e)) => error_json(400, scrub_catalog_str(&redactor, &e)),
    };
    let _ = req.respond(resp);
}

fn run_watcher_once_inner(
    state: &ServerState,
    lib_path: &Path,
    lib: &LibraryStore,
    wid: &WatcherId,
    redactor: &Redactor,
) -> std::result::Result<mudroom_io::WatcherIngestResult, String> {
    let spec = lib
        .get_watcher_spec(wid)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("watcher '{wid}' not found"))?;
    let cfg = active_config(state);
    let mut src_inputs = Vec::with_capacity(spec.sources.len());
    let mut first_source_uri: Option<String> = None;
    for ws in &spec.sources {
        let probed = lib
            .probe_location_presence(&ws.location_id, &cfg)
            .map_err(|e| e.to_string())?;
        if first_source_uri.is_none() {
            first_source_uri = Some(scrub_catalog_str(redactor, &probed.redacted_uri));
        }
        let online = matches!(probed.reachability, ReachabilityState::Online { .. });
        let ep = if online {
            let uri = EndpointUri::parse(&probed.redacted_uri).map_err(|e| e.to_string())?;
            open_source_with(&uri, &HttpConfig::default(), &cfg.cloud, &cfg.nas).ok()
        } else {
            None
        };
        src_inputs.push(WatcherSourceInput {
            location_id: ws.location_id.clone(),
            subpath: ws.subpath.clone(),
            online,
            endpoint: ep,
        });
    }
    let mut dest_uris: Vec<String> = Vec::new();
    let mut dest_inputs: Vec<WatcherDestInput> = Vec::with_capacity(spec.dest_location_ids.len());
    for did in &spec.dest_location_ids {
        let loc = lib
            .get_location(did)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("destination location '{did}' not found"))?;
        dest_uris.push(scrub_catalog_str(redactor, &loc.redacted_uri));
        let uri = EndpointUri::parse(&loc.redacted_uri).map_err(|e| e.to_string())?;
        if spec.filter_mode == IngestFilterMode::Immediate {
            let path_avail = is_dest_path_available(&uri);
            let probed = lib
                .probe_location_presence(did, &cfg)
                .map_err(|e| e.to_string())?;
            let online =
                path_avail && matches!(probed.reachability, ReachabilityState::Online { .. });
            let ep = if online {
                open_dest_with(&uri, &HttpConfig::default(), &cfg.cloud, &cfg.nas).ok()
            } else {
                None
            };
            dest_inputs.push(WatcherDestInput {
                location_id: did.clone(),
                uri,
                online: online && ep.is_some(),
                endpoint: ep,
            });
        } else {
            dest_inputs.push(WatcherDestInput {
                location_id: did.clone(),
                uri,
                online: true,
                endpoint: None,
            });
        }
    }
    let mut tcfg = spec.resource_preset.config();
    tcfg.header_probe_bytes = cfg.transport.header_probe_bytes;
    tcfg.max_mbps = cfg.transport.max_mbps;
    tcfg.max_iops = cfg.transport.max_iops;
    tcfg.fast_copy = cfg.transport.fast_copy;
    let mut eng =
        TransportEngine::new(tcfg, Some(lib.seen_store().clone())).map_err(|e| e.to_string())?;
    let obs = lib.ingest_bridge_observer(mudroom_catalog::ReconcileIngestOptions {
        stamp_ingest_tags: spec.stamp_ingest_tags,
        watcher_id: Some(spec.id.as_str().to_owned()),
        ..Default::default()
    });
    eng.set_commit_observer(Some(obs.clone()));
    let res = run_watcher_spec_with_dests(
        &spec,
        &src_inputs,
        &dest_inputs,
        &eng,
        lib.seen_store(),
        None,
    )
    .map_err(|e| e.to_string())?;
    refresh_catalog_from_library(state, lib_path, lib);
    let emitted = obs
        .reports()
        .iter()
        .map(|r| r.locations_attached)
        .sum::<usize>();
    if emitted > 0
        && let Ok(cid) = lib.catalog_id()
    {
        broadcast_sse_event(
            state,
            BackendEvent::CatalogMutated {
                catalog_id: cid,
                batch_id: None,
                events_emitted: emitted,
            },
            redactor,
        );
    }
    if !res.queued_for_filter.is_empty() {
        let mut guard = state
            .cull_sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let sess_id = format!("watcher:{}", spec.id);
        let entry = guard
            .entry(sess_id.clone())
            .or_insert_with(|| CullSessionState {
                session_id: sess_id,
                source_uri: first_source_uri.clone(),
                destinations: dest_uris.clone(),
                items: BTreeMap::new(),
                updated_at_ms: now_utc_ms(),
            });
        if entry.source_uri.is_none() {
            entry.source_uri = first_source_uri;
        }
        if entry.destinations.is_empty() {
            entry.destinations = dest_uris;
        }
        for q in &res.queued_for_filter {
            entry
                .items
                .entry(q.entry.key.clone())
                .or_insert(CullItemDecision {
                    key: q.entry.key.clone(),
                    asset_id: q.entry.blake3.map(|h| h.to_hex()),
                    flag: None,
                    rating: None,
                    color_label: None,
                    copy: true,
                    size_bytes: q.entry.size_bytes,
                });
        }
        entry.updated_at_ms = now_utc_ms();
    }
    Ok(res)
}

fn handle_watcher_delete(req: Request, state: &Arc<ServerState>, path: &str, raw_url: &str) {
    let params = parse_query_params(raw_url);
    let redactor = build_catalog_redactor(state, None, params.get("path").map(String::as_str));
    let raw_id = decode_url_segment(path.strip_prefix("/api/io/watchers/").unwrap_or(""));
    let _write_guard = state
        .catalog_write_lock
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let resp = match (
        WatcherId::parse(raw_id.trim()),
        open_active_library(state, params.get("path").map(String::as_str)),
    ) {
        (Ok(wid), Ok((_, lib))) => match lib.delete_watcher_spec(&wid) {
            Ok(removed) => {
                broadcast_sse_event(
                    state,
                    BackendEvent::IoStateUpdated {
                        scope: format!("watcher:{wid}"),
                    },
                    &redactor,
                );
                json_response(
                    200,
                    &serde_json::json!({
                        "watcher_id": wid,
                        "removed": removed,
                    }),
                )
            }
            Err(e) => error_json(400, scrub_catalog_str(&redactor, &e.to_string())),
        },
        (Err(e), _) => error_json(400, scrub_catalog_str(&redactor, &e.to_string())),
        (_, Err(e)) => error_json(400, scrub_catalog_str(&redactor, &e)),
    };
    let _ = req.respond(resp);
}

fn handle_cull_sessions_list(req: Request, state: &Arc<ServerState>, raw_url: &str) {
    let params = parse_query_params(raw_url);
    let redactor = build_catalog_redactor(state, None, None);
    let mut sessions: Vec<CullSessionState> = state
        .cull_sessions
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .values()
        .cloned()
        .collect();
    if let Some(src_raw) = params
        .get("source")
        .map(String::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        if let Err(msg) = validate_no_inline_uri_secrets(src_raw) {
            let _ = req.respond(error_json(400, scrub_catalog_str(&redactor, &msg)));
            return;
        }
        let cfg = active_config(state);
        match EndpointUri::parse(src_raw)
            .map_err(|e| e.to_string())
            .and_then(|uri| {
                let ep = open_source_with(&uri, &HttpConfig::default(), &cfg.cloud, &cfg.nas)
                    .map_err(|e| e.to_string())?;
                match ep.list(None).map_err(|e| e.to_string())? {
                    ListingResult::Entries { entries, .. } => Ok((uri, entries)),
                    ListingResult::NotModified => Ok((uri, Vec::new())),
                }
            }) {
            Ok((uri, entries)) => {
                let clean_uri = scrub_catalog_str(&redactor, uri.as_str());
                let sess_id = format!("source:{clean_uri}");
                let mut items = BTreeMap::new();
                for e in entries {
                    items.insert(
                        e.key.clone(),
                        CullItemDecision {
                            key: e.key,
                            asset_id: e.blake3.map(|h| h.to_hex()),
                            flag: None,
                            rating: None,
                            color_label: None,
                            copy: true,
                            size_bytes: e.size_bytes,
                        },
                    );
                }
                if let Some(existing) = sessions.iter_mut().find(|s| s.session_id == sess_id) {
                    for (k, v) in items {
                        existing.items.entry(k).or_insert(v);
                    }
                } else {
                    sessions.push(CullSessionState {
                        session_id: sess_id,
                        source_uri: Some(clean_uri),
                        destinations: Vec::new(),
                        items,
                        updated_at_ms: now_utc_ms(),
                    });
                }
            }
            Err(e) => {
                let _ = req.respond(error_json(400, scrub_catalog_str(&redactor, &e)));
                return;
            }
        }
    }
    let _ = req.respond(json_response(
        200,
        &serde_json::json!({ "sessions": sessions }),
    ));
}

#[derive(Deserialize)]
struct CullDecideBody {
    #[serde(default = "default_cull_session_id")]
    session_id: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    source_uri: Option<String>,
    #[serde(default)]
    destinations: Vec<String>,
    decisions: Vec<CullItemDecision>,
    #[serde(default)]
    persist_to_catalog: bool,
}

fn default_cull_session_id() -> String {
    "default".to_owned()
}

fn handle_cull_decide(mut req: Request, state: &Arc<ServerState>) {
    let redactor = build_catalog_redactor(state, None, None);
    let resp = match read_json_body::<CullDecideBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(body) => {
            if let Err(msg) = validate_no_inline_uri_secrets(body.session_id.trim()) {
                let _ = req.respond(error_json(400, scrub_catalog_str(&redactor, &msg)));
                return;
            }
            let clean_session_id = scrub_catalog_str(&redactor, body.session_id.trim());
            let clean_source_uri = match body
                .source_uri
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(raw) => {
                    if let Err(msg) = validate_no_inline_uri_secrets(raw) {
                        let _ = req.respond(error_json(400, scrub_catalog_str(&redactor, &msg)));
                        return;
                    }
                    match EndpointUri::parse(raw) {
                        Ok(ep) => Some(scrub_catalog_str(&redactor, ep.as_str())),
                        Err(e) => {
                            let _ = req.respond(error_json(
                                400,
                                scrub_catalog_str(&redactor, &format!("invalid source_uri: {e}")),
                            ));
                            return;
                        }
                    }
                }
                None => None,
            };
            let mut clean_destinations = Vec::with_capacity(body.destinations.len());
            for raw in &body.destinations {
                let trimmed = raw.trim();
                if let Err(msg) = validate_no_inline_uri_secrets(trimmed) {
                    let _ = req.respond(error_json(400, scrub_catalog_str(&redactor, &msg)));
                    return;
                }
                match EndpointUri::parse(trimmed) {
                    Ok(ep) => clean_destinations.push(scrub_catalog_str(&redactor, ep.as_str())),
                    Err(e) => {
                        let _ = req.respond(error_json(
                            400,
                            scrub_catalog_str(&redactor, &format!("invalid destination URI: {e}")),
                        ));
                        return;
                    }
                }
            }
            if body.persist_to_catalog {
                match run_catalog_mutation(state, body.path.as_deref(), |cat_state, clock, ms| {
                    let mut evs = Vec::new();
                    for d in &body.decisions {
                        let Some(raw_aid) = d
                            .asset_id
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        else {
                            continue;
                        };
                        let aid = resolve_one_asset_id(cat_state, raw_aid).map_err(ApiErr::bad)?;
                        if let Some(f) = d.flag.as_deref() {
                            let flag = f.parse::<Flag>().map_err(|e| ApiErr::bad(e.to_string()))?;
                            evs.push(
                                CatalogEvent::new(
                                    clock.tick(ms),
                                    CatalogOp::SetFlag {
                                        asset_id: aid,
                                        flag,
                                    },
                                )
                                .map_err(ApiErr::from_catalog)?,
                            );
                        }
                        if let Some(r) = d.rating {
                            let rating = Rating::new(r).map_err(|e| ApiErr::bad(e.to_string()))?;
                            evs.push(
                                CatalogEvent::new(
                                    clock.tick(ms),
                                    CatalogOp::SetRating {
                                        asset_id: aid,
                                        rating,
                                    },
                                )
                                .map_err(ApiErr::from_catalog)?,
                            );
                        }
                        if let Some(c) = d.color_label.as_deref() {
                            let label = if c.trim().is_empty() || c.eq_ignore_ascii_case("none") {
                                None
                            } else {
                                Some(ColorLabel::parse(c).map_err(|e| ApiErr::bad(e.to_string()))?)
                            };
                            evs.push(
                                CatalogEvent::new(
                                    clock.tick(ms),
                                    CatalogOp::SetColorLabel {
                                        asset_id: aid,
                                        label,
                                    },
                                )
                                .map_err(ApiErr::from_catalog)?,
                            );
                        }
                    }
                    Ok((evs, ()))
                }) {
                    Ok((cat_state, evs, ())) => {
                        if !evs.is_empty() {
                            broadcast_sse_event(
                                state,
                                BackendEvent::CatalogMutated {
                                    catalog_id: cat_state.catalog_id,
                                    batch_id: None,
                                    events_emitted: evs.len(),
                                },
                                &redactor,
                            );
                        }
                    }
                    Err(e) => {
                        let _ = req.respond(api_error_response(e, &redactor));
                        return;
                    }
                }
            }
            let sess_snapshot = {
                let mut guard = state
                    .cull_sessions
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                let sess =
                    guard
                        .entry(clean_session_id.clone())
                        .or_insert_with(|| CullSessionState {
                            session_id: clean_session_id.clone(),
                            source_uri: clean_source_uri.clone(),
                            destinations: clean_destinations.clone(),
                            items: BTreeMap::new(),
                            updated_at_ms: now_utc_ms(),
                        });
                if clean_source_uri.is_some() {
                    sess.source_uri = clean_source_uri;
                }
                if !clean_destinations.is_empty() {
                    sess.destinations = clean_destinations;
                }
                for d in &body.decisions {
                    sess.items.insert(d.key.clone(), d.clone());
                }
                sess.updated_at_ms = now_utc_ms();
                sess.clone()
            };
            broadcast_sse_event(
                state,
                BackendEvent::IoStateUpdated {
                    scope: format!("cull:{}", sess_snapshot.session_id),
                },
                &redactor,
            );
            json_response(200, &serde_json::json!({ "session": sess_snapshot }))
        }
        Err((code, msg)) => error_json(code, scrub_catalog_str(&redactor, &msg)),
    };
    let _ = req.respond(resp);
}

#[derive(Deserialize)]
struct CullCommitBody {
    #[serde(default = "default_cull_session_id")]
    session_id: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    source_uri: Option<String>,
    #[serde(default)]
    destinations: Vec<String>,
    #[serde(default)]
    template: Option<String>,
    #[serde(default)]
    mode: TransferMode,
    #[serde(default = "default_true")]
    resume: bool,
}

fn handle_cull_commit(mut req: Request, state: &Arc<ServerState>) {
    let redactor = build_catalog_redactor(state, None, None);
    let resp = match read_json_body::<CullCommitBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(body) => {
            let clean_session_id = scrub_catalog_str(&redactor, body.session_id.trim());
            let sess = {
                state
                    .cull_sessions
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .get(&clean_session_id)
                    .cloned()
            };
            let Some(sess) = sess else {
                let _ = req.respond(error_json(
                    404,
                    scrub_catalog_str(
                        &redactor,
                        &format!("cull session '{clean_session_id}' not found"),
                    ),
                ));
                return;
            };
            let src_raw = body
                .source_uri
                .as_deref()
                .or(sess.source_uri.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let dest_raws: Vec<String> = if !body.destinations.is_empty() {
                body.destinations.clone()
            } else {
                sess.destinations.clone()
            };
            let Some(src_str) = src_raw else {
                let _ = req.respond(error_json(
                    400,
                    "source_uri is required to commit cull session",
                ));
                return;
            };
            if let Err(msg) = validate_no_inline_uri_secrets(src_str) {
                let _ = req.respond(error_json(400, scrub_catalog_str(&redactor, &msg)));
                return;
            }
            if dest_raws.is_empty() {
                let _ = req.respond(error_json(400, "at least one destination URI is required"));
                return;
            }
            for d in &dest_raws {
                if let Err(msg) = validate_no_inline_uri_secrets(d.trim()) {
                    let _ = req.respond(error_json(400, scrub_catalog_str(&redactor, &msg)));
                    return;
                }
            }
            let _write_guard = state
                .catalog_write_lock
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let cfg = active_config(state);
            let commit_res = (|| -> std::result::Result<(usize, usize, usize, usize), String> {
                let src_uri = EndpointUri::parse(src_str).map_err(|e| e.to_string())?;
                let src_ep =
                    open_source_with(&src_uri, &HttpConfig::default(), &cfg.cloud, &cfg.nas)
                        .map_err(|e| e.to_string())?;
                let listed = match src_ep.list(None).map_err(|e| e.to_string())? {
                    ListingResult::Entries { entries, .. } => entries,
                    ListingResult::NotModified => Vec::new(),
                };
                let mut by_key: HashMap<String, _> =
                    listed.into_iter().map(|e| (e.key.clone(), e)).collect();
                let mut selected_entries = Vec::new();
                let mut skipped_count = 0usize;
                let mut decisions_by_key: HashMap<String, CullItemDecision> = HashMap::new();
                for (k, dec) in &sess.items {
                    let is_reject = dec
                        .flag
                        .as_deref()
                        .is_some_and(|f| f.eq_ignore_ascii_case("reject"));
                    if dec.copy && !is_reject {
                        if let Some(entry) = by_key.remove(k) {
                            selected_entries.push(entry);
                            decisions_by_key.insert(k.clone(), dec.clone());
                        }
                    } else {
                        skipped_count += 1;
                    }
                }
                let mut dest_eps = Vec::with_capacity(dest_raws.len());
                for d in &dest_raws {
                    let du = EndpointUri::parse(d.trim()).map_err(|e| e.to_string())?;
                    dest_eps.push(
                        open_dest_with(&du, &HttpConfig::default(), &cfg.cloud, &cfg.nas)
                            .map_err(|e| e.to_string())?,
                    );
                }
                let mut tx_cfg = cfg.transform.clone();
                if let Some(tpl) = body
                    .template
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    tx_cfg.template = tpl.to_owned();
                }
                let transform =
                    Arc::new(PathTransform::compile(tx_cfg).map_err(|e| e.to_string())?);

                let lib_opt = open_active_library(state, body.path.as_deref()).ok();
                let seen = lib_opt.as_ref().map(|(_, l)| l.seen_store().clone());
                let mut eng =
                    TransportEngine::new(cfg.transport.clone(), seen).map_err(|e| e.to_string())?;
                let mut obs_opt = None;
                if let Some((_, ref lib)) = lib_opt {
                    let loc = lib
                        .ensure_location_for_uri(
                            &src_uri,
                            LocationUsageRole::SourceOnly,
                            now_utc_ms(),
                        )
                        .map_err(|e| e.to_string())?;
                    let obs = lib.ingest_bridge_observer(mudroom_catalog::ReconcileIngestOptions {
                        stamp_ingest_tags: true,
                        ..Default::default()
                    });
                    let _ = loc;
                    eng.set_commit_observer(Some(obs.clone()));
                    obs_opt = Some(obs);
                }
                let rep = eng
                    .transfer_batch(BatchTransferRequest {
                        source: src_ep,
                        destinations: dest_eps,
                        entries: Some(selected_entries),
                        transform,
                        mode: body.mode,
                        resume: body.resume,
                    })
                    .map_err(|e| e.to_string())?;

                let mut catalog_events = obs_opt.as_ref().map_or(0, |o| o.reports().len());
                if let Some((ref lib_path, ref lib)) = lib_opt {
                    // Stamp cull rating/flag/label onto ingested assets.
                    let cat_state = lib.load_state().map_err(|e| e.to_string())?;
                    let (mut clock, ms) = lib.next_clock().map_err(|e| e.to_string())?;
                    let mut extra_evs = Vec::new();
                    for f in &rep.files {
                        if let Some(dec) = decisions_by_key.get(&f.source_key) {
                            let target_aid = f
                                .blake3
                                .or_else(|| {
                                    dec.asset_id
                                        .as_deref()
                                        .and_then(|h| AssetId::from_hex(h).ok())
                                })
                                .map(|id| cat_state.resolve_alias_id(id));
                            if let Some(aid) =
                                target_aid.filter(|id| cat_state.get_asset(*id).is_some())
                            {
                                if let Some(fl) = dec.flag.as_deref() {
                                    let flag = fl.parse::<Flag>().map_err(|e| e.to_string())?;
                                    extra_evs.push(
                                        CatalogEvent::new(
                                            clock.tick(ms),
                                            CatalogOp::SetFlag {
                                                asset_id: aid,
                                                flag,
                                            },
                                        )
                                        .map_err(|e| e.to_string())?,
                                    );
                                }
                                if let Some(r) = dec.rating {
                                    let rating = Rating::new(r).map_err(|e| e.to_string())?;
                                    extra_evs.push(
                                        CatalogEvent::new(
                                            clock.tick(ms),
                                            CatalogOp::SetRating {
                                                asset_id: aid,
                                                rating,
                                            },
                                        )
                                        .map_err(|e| e.to_string())?,
                                    );
                                }
                                if let Some(c) = dec.color_label.as_deref() {
                                    let label =
                                        if c.trim().is_empty() || c.eq_ignore_ascii_case("none") {
                                            None
                                        } else {
                                            Some(ColorLabel::parse(c).map_err(|e| e.to_string())?)
                                        };
                                    extra_evs.push(
                                        CatalogEvent::new(
                                            clock.tick(ms),
                                            CatalogOp::SetColorLabel {
                                                asset_id: aid,
                                                label,
                                            },
                                        )
                                        .map_err(|e| e.to_string())?,
                                    );
                                }
                            }
                        }
                    }
                    if !extra_evs.is_empty() {
                        catalog_events +=
                            lib.append_events(&extra_evs).map_err(|e| e.to_string())?;
                    }
                    refresh_catalog_from_library(state, lib_path, lib);
                    if let Ok(cid) = lib.catalog_id() {
                        broadcast_sse_event(
                            state,
                            BackendEvent::CatalogMutated {
                                catalog_id: cid,
                                batch_id: None,
                                events_emitted: catalog_events,
                            },
                            &redactor,
                        );
                    }
                }
                Ok((
                    rep.files_succeeded,
                    skipped_count,
                    rep.files_failed,
                    catalog_events,
                ))
            })();
            match commit_res {
                Ok((committed_count, skipped_count, failed_count, catalog_events)) => {
                    broadcast_sse_event(
                        state,
                        BackendEvent::IoStateUpdated {
                            scope: format!("cull:{clean_session_id}"),
                        },
                        &redactor,
                    );
                    json_response(
                        200,
                        &serde_json::json!({
                            "session_id": clean_session_id,
                            "committed_count": committed_count,
                            "skipped_count": skipped_count,
                            "failed_count": failed_count,
                            "catalog_events": catalog_events,
                        }),
                    )
                }
                Err(e) => api_error_response(e, &redactor),
            }
        }
        Err((code, msg)) => error_json(code, scrub_catalog_str(&redactor, &msg)),
    };
    let _ = req.respond(resp);
}

fn resolve_cache_dir_for(lib_path: &Path, explicit: Option<&str>) -> PathBuf {
    if let Some(d) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        return PathBuf::from(d);
    }
    lib_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("cache")
}

fn handle_cache_status(req: Request, state: &Arc<ServerState>, raw_url: &str) {
    let params = parse_query_params(raw_url);
    let redactor = build_catalog_redactor(state, None, params.get("path").map(String::as_str));
    let resp = match open_active_library(state, params.get("path").map(String::as_str)) {
        Ok((target, lib)) => {
            let cfg = active_config(state);
            let cache_dir =
                resolve_cache_dir_for(&target, params.get("cache_dir").map(String::as_str));
            let max_bytes = cfg
                .library
                .read_through_cache_max_bytes
                .unwrap_or(4 * 1024 * 1024 * 1024);
            match (
                lib.read_through_cache(&cache_dir, max_bytes),
                lib.wal_upload_queue(),
            ) {
                (Ok(cache), Ok(wal)) => match (wal.list_pending(), cache.status(0)) {
                    (Ok(pending), Ok(_)) => match cache.status(pending.len()) {
                        Ok(status) => json_response(
                            200,
                            &serde_json::json!({
                                "cache": status,
                                "pending_uploads": pending,
                            }),
                        ),
                        Err(e) => error_json(400, scrub_catalog_str(&redactor, &e.to_string())),
                    },
                    (Err(e), _) => error_json(400, scrub_catalog_str(&redactor, &e.to_string())),
                    (_, Err(e)) => error_json(400, scrub_catalog_str(&redactor, &e.to_string())),
                },
                (Err(e), _) => error_json(400, scrub_catalog_str(&redactor, &e.to_string())),
                (_, Err(e)) => error_json(400, scrub_catalog_str(&redactor, &e.to_string())),
            }
        }
        Err(e) => error_json(400, scrub_catalog_str(&redactor, &e)),
    };
    let _ = req.respond(resp);
}

#[derive(Deserialize, Default)]
struct CachePruneBody {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    cache_dir: Option<String>,
    #[serde(default)]
    target_bytes: Option<u64>,
}

fn handle_cache_prune(mut req: Request, state: &Arc<ServerState>) {
    let redactor = build_catalog_redactor(state, None, None);
    let resp = match read_json_body::<CachePruneBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(body) => match open_active_library(state, body.path.as_deref()) {
            Ok((target, lib)) => {
                let cfg = active_config(state);
                let cache_dir = resolve_cache_dir_for(&target, body.cache_dir.as_deref());
                let max_bytes = cfg
                    .library
                    .read_through_cache_max_bytes
                    .unwrap_or(4 * 1024 * 1024 * 1024);
                match lib.read_through_cache(&cache_dir, max_bytes) {
                    Ok(cache) => match cache.prune(body.target_bytes.unwrap_or(max_bytes)) {
                        Ok(rep) => {
                            broadcast_sse_event(
                                state,
                                BackendEvent::IoStateUpdated {
                                    scope: "cache".to_owned(),
                                },
                                &redactor,
                            );
                            json_response(200, &rep)
                        }
                        Err(e) => error_json(400, scrub_catalog_str(&redactor, &e.to_string())),
                    },
                    Err(e) => error_json(400, scrub_catalog_str(&redactor, &e.to_string())),
                }
            }
            Err(e) => error_json(400, scrub_catalog_str(&redactor, &e)),
        },
        Err((code, msg)) => error_json(code, scrub_catalog_str(&redactor, &msg)),
    };
    let _ = req.respond(resp);
}

fn handle_repo_status(req: Request, state: &Arc<ServerState>, raw_url: &str) {
    let params = parse_query_params(raw_url);
    let redactor = build_catalog_redactor(state, None, params.get("path").map(String::as_str));
    let resp = match open_active_library(state, params.get("path").map(String::as_str)) {
        Ok((_, lib)) => {
            let cfg = active_config(state);
            match (
                lib.library_id(),
                lib.catalog_id(),
                lib.list_repo_remotes(),
                lib.repo_sync_status(None, &cfg),
            ) {
                (Ok(library_id), Ok(catalog_id), Ok(mut remotes), Ok(mut sync_statuses)) => {
                    for r in &mut remotes {
                        r.remote.redacted_uri =
                            scrub_catalog_str(&redactor, &r.remote.redacted_uri);
                    }
                    for st in &mut sync_statuses {
                        st.redacted_uri = scrub_catalog_str(&redactor, &st.redacted_uri);
                        if let Some(err) = &mut st.error {
                            *err = scrub_catalog_str(&redactor, err);
                        }
                    }
                    json_response(
                        200,
                        &serde_json::json!({
                            "library_id": library_id,
                            "catalog_id": catalog_id,
                            "remotes": remotes,
                            "sync_statuses": sync_statuses,
                        }),
                    )
                }
                (Err(e), _, _, _) | (_, Err(e), _, _) | (_, _, Err(e), _) | (_, _, _, Err(e)) => {
                    error_json(400, scrub_catalog_str(&redactor, &e.to_string()))
                }
            }
        }
        Err(e) => error_json(400, scrub_catalog_str(&redactor, &e)),
    };
    let _ = req.respond(resp);
}

#[derive(Deserialize)]
struct RepoSyncBody {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    remote_name: Option<String>,
    #[serde(default = "default_sync_dir")]
    direction: String,
    #[serde(default)]
    all: bool,
}

fn default_sync_dir() -> String {
    "sync".to_owned()
}

fn handle_repo_sync(mut req: Request, state: &Arc<ServerState>) {
    let base_redactor = build_catalog_redactor(state, None, None);
    let resp = match read_json_body::<RepoSyncBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(body) => {
            let _write_guard = state
                .catalog_write_lock
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let mut redactor = build_catalog_redactor(state, None, body.path.as_deref());
            match open_active_library(state, body.path.as_deref()) {
                Ok((target, lib)) => {
                    redactor = build_catalog_redactor(state, None, target.to_str());
                    let dir = match body.direction.trim().to_ascii_lowercase().as_str() {
                        "push" => MirrorDirection::Push,
                        "pull" => MirrorDirection::Pull,
                        "sync" | "" => MirrorDirection::Sync,
                        other => {
                            let _ = req.respond(error_json(
                                400,
                                scrub_catalog_str(
                                    &redactor,
                                    &format!("invalid direction '{other}'"),
                                ),
                            ));
                            return;
                        }
                    };
                    let cfg = active_config(state);
                    let remote_target = if body.all {
                        None
                    } else {
                        body.remote_name
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                    };
                    match lib.mirror(remote_target, dir, &cfg) {
                        Ok(mut reports) => {
                            for r in &mut reports {
                                r.redacted_uri = scrub_catalog_str(&redactor, &r.redacted_uri);
                            }
                            refresh_catalog_from_library(state, &target, &lib);
                            broadcast_sse_event(
                                state,
                                BackendEvent::IoStateUpdated {
                                    scope: "repo".to_owned(),
                                },
                                &redactor,
                            );
                            if let Ok(cid) = lib.catalog_id() {
                                let pulled: usize = reports.iter().map(|r| r.pulled_events).sum();
                                if pulled > 0 {
                                    broadcast_sse_event(
                                        state,
                                        BackendEvent::CatalogMutated {
                                            catalog_id: cid,
                                            batch_id: None,
                                            events_emitted: pulled,
                                        },
                                        &redactor,
                                    );
                                }
                            }
                            json_response(200, &serde_json::json!({ "reports": reports }))
                        }
                        Err(e) => error_json(400, scrub_catalog_str(&redactor, &e.to_string())),
                    }
                }
                Err(e) => error_json(400, scrub_catalog_str(&redactor, &e)),
            }
        }
        Err((code, msg)) => error_json(code, scrub_catalog_str(&base_redactor, &msg)),
    };
    let _ = req.respond(resp);
}

#[derive(Deserialize)]
struct RepoRemoteUpsertBody {
    #[serde(default)]
    path: Option<String>,
    name: String,
    kind: RepoBackendKind,
    uri: String,
    #[serde(default)]
    catalog_id: Option<String>,
    #[serde(default)]
    auth_env: Option<String>,
    #[serde(default)]
    role: RepoRole,
    #[serde(default)]
    auto_sync: bool,
    #[serde(default = "default_remote_priority")]
    priority: u16,
}

const fn default_remote_priority() -> u16 {
    100
}

fn handle_repo_remote_upsert(mut req: Request, state: &Arc<ServerState>) {
    let base_redactor = build_catalog_redactor(state, None, None);
    let resp = match read_json_body::<RepoRemoteUpsertBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(body) => {
            let mut redactor =
                build_catalog_redactor(state, body.auth_env.as_deref(), body.path.as_deref());
            if let Err(msg) = validate_no_inline_uri_secrets(body.uri.trim()) {
                let _ = req.respond(error_json(400, scrub_catalog_str(&redactor, &msg)));
                return;
            }
            let _write_guard = state
                .catalog_write_lock
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            match open_active_library(state, body.path.as_deref()) {
                Ok((target, lib)) => {
                    redactor =
                        build_catalog_redactor(state, body.auth_env.as_deref(), target.to_str());
                    let cid = match body.catalog_id {
                        Some(c) if !c.trim().is_empty() => Ok(c.trim().to_owned()),
                        _ => lib.catalog_id().map_err(|e| e.to_string()),
                    };
                    match cid {
                        Ok(catalog_id) => {
                            let mut remote = RepoRemote {
                                name: body.name,
                                catalog_id,
                                kind: body.kind,
                                redacted_uri: redact_uri_credentials(body.uri.trim()),
                                auth_env: body.auth_env,
                                role: body.role,
                                auto_sync: body.auto_sync,
                                priority: body.priority,
                            };
                            match remote.validate().map_err(|e| e.to_string()).and_then(|()| {
                                lib.upsert_repo_remote(&remote).map_err(|e| e.to_string())
                            }) {
                                Ok(()) => {
                                    remote.redacted_uri =
                                        scrub_catalog_str(&redactor, &remote.redacted_uri);
                                    broadcast_sse_event(
                                        state,
                                        BackendEvent::IoStateUpdated {
                                            scope: format!("repo:{}", remote.name),
                                        },
                                        &redactor,
                                    );
                                    json_response(200, &remote)
                                }
                                Err(e) => api_error_response(e, &redactor),
                            }
                        }
                        Err(e) => api_error_response(e, &redactor),
                    }
                }
                Err(e) => api_error_response(e, &redactor),
            }
        }
        Err((code, msg)) => error_json(code, scrub_catalog_str(&base_redactor, &msg)),
    };
    let _ = req.respond(resp);
}

fn handle_repo_remote_delete(req: Request, state: &Arc<ServerState>, path: &str, raw_url: &str) {
    let params = parse_query_params(raw_url);
    let redactor = build_catalog_redactor(state, None, params.get("path").map(String::as_str));
    let decoded = decode_url_segment(path.strip_prefix("/api/io/repo/remotes/").unwrap_or(""));
    let name = decoded.trim();
    let _write_guard = state
        .catalog_write_lock
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let resp = match open_active_library(state, params.get("path").map(String::as_str)) {
        Ok((_, lib)) => match lib.remove_repo_remote(name) {
            Ok(removed) => {
                broadcast_sse_event(
                    state,
                    BackendEvent::IoStateUpdated {
                        scope: format!("repo:{name}"),
                    },
                    &redactor,
                );
                json_response(
                    200,
                    &serde_json::json!({
                        "name": name,
                        "removed": removed,
                    }),
                )
            }
            Err(e) => error_json(400, scrub_catalog_str(&redactor, &e.to_string())),
        },
        Err(e) => error_json(400, scrub_catalog_str(&redactor, &e)),
    };
    let _ = req.respond(resp);
}

#[derive(Deserialize)]
struct RateFlagLabelBody {
    #[serde(default)]
    path: Option<String>,
    asset_ids: Vec<String>,
    #[serde(default)]
    rating: Option<i8>,
    #[serde(default)]
    flag: Option<String>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    color_label: Option<Option<String>>,
}

fn handle_catalog_rate_flag_label(mut req: Request, state: &Arc<ServerState>) {
    let redactor = build_catalog_redactor(state, None, None);
    let resp = match read_json_body::<RateFlagLabelBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(body) => {
            match run_catalog_mutation(state, body.path.as_deref(), |cat_state, clock, ms| {
                let ids = resolve_asset_ids(cat_state, &body.asset_ids).map_err(ApiErr::bad)?;
                let mut evs = Vec::new();
                for aid in &ids {
                    if let Some(r) = body.rating {
                        let rating = Rating::new(r).map_err(|e| ApiErr::bad(e.to_string()))?;
                        evs.push(
                            CatalogEvent::new(
                                clock.tick(ms),
                                CatalogOp::SetRating {
                                    asset_id: *aid,
                                    rating,
                                },
                            )
                            .map_err(ApiErr::from_catalog)?,
                        );
                    }
                    if let Some(ref f) = body.flag {
                        let flag = f.parse::<Flag>().map_err(|e| ApiErr::bad(e.to_string()))?;
                        evs.push(
                            CatalogEvent::new(
                                clock.tick(ms),
                                CatalogOp::SetFlag {
                                    asset_id: *aid,
                                    flag,
                                },
                            )
                            .map_err(ApiErr::from_catalog)?,
                        );
                    }
                    if let Some(ref opt_c) = body.color_label {
                        let label = match opt_c.as_deref().map(str::trim) {
                            None | Some("") | Some("none") => None,
                            Some(raw) => Some(
                                ColorLabel::parse(raw).map_err(|e| ApiErr::bad(e.to_string()))?,
                            ),
                        };
                        evs.push(
                            CatalogEvent::new(
                                clock.tick(ms),
                                CatalogOp::SetColorLabel {
                                    asset_id: *aid,
                                    label,
                                },
                            )
                            .map_err(ApiErr::from_catalog)?,
                        );
                    }
                }
                Ok((evs, ids.len()))
            }) {
                Ok((cat_state, evs, updated_assets)) => {
                    broadcast_sse_event(
                        state,
                        BackendEvent::CatalogMutated {
                            catalog_id: cat_state.catalog_id.clone(),
                            batch_id: None,
                            events_emitted: evs.len(),
                        },
                        &redactor,
                    );
                    json_response(
                        200,
                        &serde_json::json!({
                            "catalog_id": cat_state.catalog_id,
                            "events_emitted": evs.len(),
                            "updated_assets": updated_assets,
                        }),
                    )
                }
                Err(e) => api_error_response(e, &redactor),
            }
        }
        Err((code, msg)) => error_json(code, scrub_catalog_str(&redactor, &msg)),
    };
    let _ = req.respond(resp);
}

#[derive(Deserialize)]
struct CatalogMetadataBody {
    #[serde(default)]
    path: Option<String>,
    asset_ids: Vec<String>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    title: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    description: Option<Option<String>>,
    #[serde(default)]
    creator: Option<Vec<String>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    rights: Option<Option<String>>,
}

fn handle_catalog_metadata(mut req: Request, state: &Arc<ServerState>) {
    let redactor = build_catalog_redactor(state, None, None);
    let resp = match read_json_body::<CatalogMetadataBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(body) => {
            match run_catalog_mutation(state, body.path.as_deref(), |cat_state, clock, ms| {
                let ids = resolve_asset_ids(cat_state, &body.asset_ids).map_err(ApiErr::bad)?;
                let mut evs = Vec::new();
                for aid in &ids {
                    if let Some(ref title) = body.title {
                        let clean = title
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToOwned::to_owned);
                        evs.push(
                            CatalogEvent::new(
                                clock.tick(ms),
                                CatalogOp::SetTitle {
                                    asset_id: *aid,
                                    title: clean,
                                },
                            )
                            .map_err(ApiErr::from_catalog)?,
                        );
                    }
                    if let Some(ref desc) = body.description {
                        let clean = desc
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToOwned::to_owned);
                        evs.push(
                            CatalogEvent::new(
                                clock.tick(ms),
                                CatalogOp::SetDescription {
                                    asset_id: *aid,
                                    description: clean,
                                },
                            )
                            .map_err(ApiErr::from_catalog)?,
                        );
                    }
                    if let Some(ref creators) = body.creator {
                        evs.push(
                            CatalogEvent::new(
                                clock.tick(ms),
                                CatalogOp::SetCreator {
                                    asset_id: *aid,
                                    creator: creators.clone(),
                                },
                            )
                            .map_err(ApiErr::from_catalog)?,
                        );
                    }
                    if let Some(ref rights) = body.rights {
                        let clean = rights
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(ToOwned::to_owned);
                        evs.push(
                            CatalogEvent::new(
                                clock.tick(ms),
                                CatalogOp::SetRights {
                                    asset_id: *aid,
                                    rights: clean,
                                },
                            )
                            .map_err(ApiErr::from_catalog)?,
                        );
                    }
                }
                Ok((evs, ids.len()))
            }) {
                Ok((cat_state, evs, updated_assets)) => {
                    broadcast_sse_event(
                        state,
                        BackendEvent::CatalogMutated {
                            catalog_id: cat_state.catalog_id.clone(),
                            batch_id: None,
                            events_emitted: evs.len(),
                        },
                        &redactor,
                    );
                    json_response(
                        200,
                        &serde_json::json!({
                            "catalog_id": cat_state.catalog_id,
                            "events_emitted": evs.len(),
                            "updated_assets": updated_assets,
                        }),
                    )
                }
                Err(e) => api_error_response(e, &redactor),
            }
        }
        Err((code, msg)) => error_json(code, scrub_catalog_str(&redactor, &msg)),
    };
    let _ = req.respond(resp);
}

fn handle_catalog_tag_tree(req: Request, state: &Arc<ServerState>, raw_url: &str) {
    let params = parse_query_params(raw_url);
    let redactor = build_catalog_redactor(state, None, params.get("path").map(String::as_str));
    let resp = match open_writable_catalog_target(state, params.get("path").map(String::as_str)) {
        Ok((cat, _, _)) => match cat.load_state_and_events() {
            Ok((cat_state, _)) => json_response(
                200,
                &serde_json::json!({
                    "catalog_id": cat_state.catalog_id,
                    "nodes": cat_state.tag_tree_rollups(),
                }),
            ),
            Err(e) => error_json(400, scrub_catalog_str(&redactor, &e.to_string())),
        },
        Err(e) => error_json(400, scrub_catalog_str(&redactor, &e)),
    };
    let _ = req.respond(resp);
}

#[derive(Deserialize)]
struct CatalogTagsMutateBody {
    #[serde(default)]
    path: Option<String>,
    action: String,
    #[serde(default)]
    asset_ids: Vec<String>,
    #[serde(default)]
    tag: Option<String>,
    #[serde(default)]
    from_tag: Option<String>,
    #[serde(default)]
    to_tag: Option<String>,
    #[serde(default)]
    new_parent: Option<String>,
    #[serde(default)]
    on_collision: Option<String>,
    #[serde(default)]
    rename_leaf: Option<String>,
    #[serde(default)]
    recursive: bool,
}

fn parse_tag_collision_policy(
    raw: Option<&str>,
    rename_leaf: Option<&str>,
) -> std::result::Result<TagCollisionPolicy, ApiErr> {
    match raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("merge")
        .to_ascii_lowercase()
        .as_str()
    {
        "merge" => Ok(TagCollisionPolicy::Merge),
        "reject" | "error" | "abort" => Ok(TagCollisionPolicy::Reject),
        "rename" | "suffix" => {
            let leaf = rename_leaf
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| ApiErr::bad("rename_leaf is required when on_collision=rename"))?;
            Ok(TagCollisionPolicy::Rename(leaf.to_owned()))
        }
        other => Err(ApiErr::bad(format!(
            "unknown tag collision policy '{other}'"
        ))),
    }
}

fn handle_catalog_tags_mutate(mut req: Request, state: &Arc<ServerState>) {
    let redactor = build_catalog_redactor(state, None, None);
    let resp = match read_json_body::<CatalogTagsMutateBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(body) => {
            match run_catalog_mutation(state, body.path.as_deref(), |cat_state, clock, ms| {
                let mut evs = Vec::new();
                let action = body.action.trim().to_ascii_lowercase();
                let collision = parse_tag_collision_policy(
                    body.on_collision.as_deref(),
                    body.rename_leaf.as_deref(),
                )?;
                match action.as_str() {
                    "add" | "remove" => {
                        let is_add = action == "add";
                        let tag_raw = body
                            .tag
                            .as_deref()
                            .ok_or_else(|| ApiErr::bad("tag is required"))?;
                        let tag =
                            TagPath::parse(tag_raw).map_err(|e| ApiErr::bad(e.to_string()))?;
                        let ids =
                            resolve_asset_ids(cat_state, &body.asset_ids).map_err(ApiErr::bad)?;
                        for aid in ids {
                            let op = if is_add {
                                CatalogOp::AddTag {
                                    asset_id: aid,
                                    tag: tag.clone(),
                                }
                            } else {
                                CatalogOp::RemoveTag {
                                    asset_id: aid,
                                    tag: tag.clone(),
                                }
                            };
                            evs.push(
                                CatalogEvent::new(clock.tick(ms), op)
                                    .map_err(ApiErr::from_catalog)?,
                            );
                        }
                    }
                    "rename" => {
                        let from = TagPath::parse(
                            body.from_tag
                                .as_deref()
                                .or(body.tag.as_deref())
                                .ok_or_else(|| ApiErr::bad("from_tag is required"))?,
                        )
                        .map_err(|e| ApiErr::bad(e.to_string()))?;
                        let to_raw = body
                            .to_tag
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .ok_or_else(|| ApiErr::bad("to_tag is required"))?;
                        if to_raw.contains('|') {
                            return Err(ApiErr::bad(
                                "rename `to_tag` must be a single leaf segment without `|` (use `reparent` to move across parents)",
                            ));
                        }
                        evs = cat_state
                            .rename_tag(clock, ms, &from, to_raw, collision)
                            .map_err(ApiErr::from_catalog)?;
                    }
                    "reparent" => {
                        let from = TagPath::parse(
                            body.from_tag
                                .as_deref()
                                .or(body.tag.as_deref())
                                .ok_or_else(|| ApiErr::bad("from_tag is required"))?,
                        )
                        .map_err(|e| ApiErr::bad(e.to_string()))?;
                        let parent = body
                            .new_parent
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(TagPath::parse)
                            .transpose()
                            .map_err(|e| ApiErr::bad(e.to_string()))?;
                        evs = cat_state
                            .reparent_tag(clock, ms, &from, parent.as_ref(), collision)
                            .map_err(ApiErr::from_catalog)?;
                    }
                    "merge" => {
                        let from = TagPath::parse(
                            body.from_tag
                                .as_deref()
                                .ok_or_else(|| ApiErr::bad("from_tag is required"))?,
                        )
                        .map_err(|e| ApiErr::bad(e.to_string()))?;
                        let to = TagPath::parse(
                            body.to_tag
                                .as_deref()
                                .ok_or_else(|| ApiErr::bad("to_tag is required"))?,
                        )
                        .map_err(|e| ApiErr::bad(e.to_string()))?;
                        evs = cat_state
                            .merge_tags(clock, ms, &from, &to, true)
                            .map_err(ApiErr::from_catalog)?;
                    }
                    "delete" => {
                        let tag = TagPath::parse(
                            body.tag
                                .as_deref()
                                .or(body.from_tag.as_deref())
                                .ok_or_else(|| ApiErr::bad("tag is required"))?,
                        )
                        .map_err(|e| ApiErr::bad(e.to_string()))?;
                        let mode = if body.recursive {
                            DeleteTagMode::DeleteSubtree
                        } else {
                            DeleteTagMode::ReparentChildren
                        };
                        evs = cat_state
                            .delete_tag(clock, ms, &tag, mode)
                            .map_err(ApiErr::from_catalog)?;
                    }
                    other => return Err(ApiErr::bad(format!("unknown tag action '{other}'"))),
                }
                Ok((evs, ()))
            }) {
                Ok((cat_state, evs, ())) => {
                    broadcast_sse_event(
                        state,
                        BackendEvent::CatalogMutated {
                            catalog_id: cat_state.catalog_id.clone(),
                            batch_id: None,
                            events_emitted: evs.len(),
                        },
                        &redactor,
                    );
                    json_response(
                        200,
                        &serde_json::json!({
                            "catalog_id": cat_state.catalog_id,
                            "events_emitted": evs.len(),
                            "nodes": cat_state.tag_tree_rollups(),
                        }),
                    )
                }
                Err(e) => api_error_response(e, &redactor),
            }
        }
        Err((code, msg)) => error_json(code, scrub_catalog_str(&redactor, &msg)),
    };
    let _ = req.respond(resp);
}

#[derive(Serialize)]
struct CollectionSummaryRow {
    id: String,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    parent_id: Option<String>,
    role: CollectionRole,
    sort_order: i64,
    kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    smart_query: Option<String>,
    asset_count: usize,
}

fn summarize_collections(cat_state: &CatalogState) -> Vec<CollectionSummaryRow> {
    cat_state
        .active_collections()
        .into_iter()
        .map(|c| {
            let (kind, smart_query, asset_count) = match &c.kind {
                CollectionKind::Static { items } => ("static".to_owned(), None, items.len()),
                CollectionKind::Smart { query } => {
                    let count = cat_state
                        .evaluate_smart_collection(&c.id)
                        .map(|v| v.len())
                        .unwrap_or(0);
                    ("smart".to_owned(), serde_json::to_string(query).ok(), count)
                }
                CollectionKind::Container => ("folder".to_owned(), None, 0),
            };
            CollectionSummaryRow {
                id: c.id.to_string(),
                name: c.name,
                parent_id: c.parent_id.map(|p| p.to_string()),
                role: c.role,
                sort_order: c.sort_order,
                kind,
                smart_query,
                asset_count,
            }
        })
        .collect()
}

fn handle_catalog_collections_list(req: Request, state: &Arc<ServerState>, raw_url: &str) {
    let params = parse_query_params(raw_url);
    let redactor = build_catalog_redactor(state, None, params.get("path").map(String::as_str));
    let resp = match open_writable_catalog_target(state, params.get("path").map(String::as_str)) {
        Ok((cat, _, _)) => match cat.load_state_and_events() {
            Ok((cat_state, _)) => json_response(
                200,
                &serde_json::json!({
                    "catalog_id": cat_state.catalog_id,
                    "collections": summarize_collections(&cat_state),
                }),
            ),
            Err(e) => error_json(400, scrub_catalog_str(&redactor, &e.to_string())),
        },
        Err(e) => error_json(400, scrub_catalog_str(&redactor, &e)),
    };
    let _ = req.respond(resp);
}

#[derive(Deserialize)]
struct CollectionsMutateBody {
    #[serde(default)]
    path: Option<String>,
    action: String,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    parent_id: Option<String>,
    #[serde(default)]
    role: Option<CollectionRole>,
    #[serde(default)]
    sort_order: i64,
    #[serde(default)]
    smart_query: Option<String>,
    #[serde(default)]
    asset_ids: Vec<String>,
    #[serde(default)]
    variant_id: Option<String>,
}

fn handle_catalog_collections_mutate(mut req: Request, state: &Arc<ServerState>) {
    let redactor = build_catalog_redactor(state, None, None);
    let resp = match read_json_body::<CollectionsMutateBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(body) => {
            match run_catalog_mutation(state, body.path.as_deref(), |cat_state, clock, ms| {
                let mut evs = Vec::new();
                let mut affected_id = body.id.clone();
                let action = body.action.trim().to_ascii_lowercase();
                match action.as_str() {
                    "upsert" => {
                        let name = body
                            .name
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .ok_or_else(|| ApiErr::bad("collection name is required"))?
                            .to_owned();
                        let col_id =
                            match body.id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                                Some(raw) => CollectionId::parse(raw)
                                    .map_err(|e| ApiErr::bad(e.to_string()))?,
                                None => {
                                    let h =
                                        mudroom_io::hash_bytes(format!("{name}:{ms}").as_bytes());
                                    CollectionId::parse(&format!("col-{}", h.short_hex_8()))
                                        .map_err(|e| ApiErr::bad(e.to_string()))?
                                }
                            };
                        affected_id = Some(col_id.to_string());
                        let parent_id = body
                            .parent_id
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(CollectionId::parse)
                            .transpose()
                            .map_err(|e| ApiErr::bad(e.to_string()))?;
                        let smart_query = match body
                            .smart_query
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            Some(q) => {
                                let parsed = parse_query(q)
                                    .map_err(|e| ApiErr::bad(e.format_with_input(q)))?;
                                SmartPredicate::from_parsed_query(&parsed)
                                    .map_err(ApiErr::from_catalog)?
                            }
                            None => None,
                        };
                        let role = body.role.unwrap_or_else(|| {
                            if smart_query.is_some() {
                                CollectionRole::SmartAlbum
                            } else {
                                CollectionRole::Album
                            }
                        });
                        evs.push(
                            CatalogEvent::new(
                                clock.tick(ms),
                                CatalogOp::UpsertCollection {
                                    id: col_id,
                                    name,
                                    parent_id,
                                    role,
                                    sort_order: body.sort_order,
                                    smart_query,
                                },
                            )
                            .map_err(ApiErr::from_catalog)?,
                        );
                    }
                    "delete" => {
                        let raw = body
                            .id
                            .as_deref()
                            .ok_or_else(|| ApiErr::bad("collection id is required"))?;
                        let col_id = CollectionId::parse(raw.trim())
                            .map_err(|e| ApiErr::bad(e.to_string()))?;
                        evs.push(
                            CatalogEvent::new(
                                clock.tick(ms),
                                CatalogOp::RemoveCollection { id: col_id },
                            )
                            .map_err(ApiErr::from_catalog)?,
                        );
                    }
                    "add_items" | "remove_items" => {
                        let is_add = action == "add_items";
                        let raw = body
                            .id
                            .as_deref()
                            .ok_or_else(|| ApiErr::bad("collection id is required"))?;
                        let col_id = CollectionId::parse(raw.trim())
                            .map_err(|e| ApiErr::bad(e.to_string()))?;
                        let vid = match body
                            .variant_id
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            Some(v) => {
                                VariantId::parse(v).map_err(|e| ApiErr::bad(e.to_string()))?
                            }
                            None => VariantId::master(),
                        };
                        let ids =
                            resolve_asset_ids(cat_state, &body.asset_ids).map_err(ApiErr::bad)?;
                        for (idx, aid) in ids.into_iter().enumerate() {
                            let item = VariantRef {
                                asset_id: aid,
                                variant_id: vid.clone(),
                            };
                            let op = if is_add {
                                CatalogOp::AddCollectionItem {
                                    collection_id: col_id.clone(),
                                    item,
                                    order_key: (idx + 1) as f64,
                                }
                            } else {
                                CatalogOp::RemoveCollectionItem {
                                    collection_id: col_id.clone(),
                                    item,
                                }
                            };
                            evs.push(
                                CatalogEvent::new(clock.tick(ms), op)
                                    .map_err(ApiErr::from_catalog)?,
                            );
                        }
                    }
                    other => {
                        return Err(ApiErr::bad(format!("unknown collection action '{other}'")));
                    }
                }
                Ok((evs, affected_id))
            }) {
                Ok((cat_state, evs, affected_id)) => {
                    broadcast_sse_event(
                        state,
                        BackendEvent::CatalogMutated {
                            catalog_id: cat_state.catalog_id.clone(),
                            batch_id: None,
                            events_emitted: evs.len(),
                        },
                        &redactor,
                    );
                    json_response(
                        200,
                        &serde_json::json!({
                            "catalog_id": cat_state.catalog_id,
                            "collection_id": affected_id,
                            "events_emitted": evs.len(),
                            "collections": summarize_collections(&cat_state),
                        }),
                    )
                }
                Err(e) => api_error_response(e, &redactor),
            }
        }
        Err((code, msg)) => error_json(code, scrub_catalog_str(&redactor, &msg)),
    };
    let _ = req.respond(resp);
}

#[derive(Deserialize)]
struct CatalogPublishBody {
    #[serde(default)]
    path: Option<String>,
    destination_uri: String,
    #[serde(default)]
    target_id: Option<String>,
    #[serde(default)]
    scope_id: Option<String>,
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    collection: Option<String>,
    #[serde(default)]
    asset_ids: Vec<String>,
    #[serde(default = "default_master_variant")]
    variant: String,
    #[serde(default)]
    format: Option<String>,
    #[serde(default = "default_jpeg_quality")]
    quality: u8,
    #[serde(default)]
    max_edge_px: Option<u32>,
    #[serde(default)]
    metadata_policy: Option<String>,
    #[serde(default)]
    write_sidecar_xmp: bool,
    #[serde(default)]
    offline_policy: Option<String>,
    #[serde(default)]
    retract_removed: bool,
    #[serde(default)]
    force: bool,
    #[serde(default)]
    dry_run: bool,
    #[serde(default)]
    bundle_dir: Option<PathBuf>,
}

fn default_master_variant() -> String {
    "master".to_owned()
}
const fn default_jpeg_quality() -> u8 {
    90
}

fn handle_catalog_publish(mut req: Request, state: &Arc<ServerState>) {
    let redactor = build_catalog_redactor(state, None, None);
    let resp = match read_json_body::<CatalogPublishBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(body) => {
            let _write_guard = state
                .catalog_write_lock
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let cfg = active_config(state);
            let res = (|| -> std::result::Result<serde_json::Value, String> {
                let (mut cat, target_path, root) =
                    open_writable_catalog_target(state, body.path.as_deref())?;
                let (mut cat_state, _) = cat.load_state_and_events().map_err(|e| e.to_string())?;
                let raw_dest = body.destination_uri.trim().to_owned();
                let clean_dest = scrub_catalog_str(&redactor, &sanitize_publish_uri(&raw_dest));
                let target_id = scrub_catalog_str(
                    &redactor,
                    &sanitize_publish_uri(body.target_id.as_deref().unwrap_or(&clean_dest)),
                );
                let target_kind = PublishTargetKind::infer_from_uri(&raw_dest);
                let selector = if let Some(q) = body
                    .query
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    EditSelector::Query(q.to_owned())
                } else if let Some(col) = body
                    .collection
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    EditSelector::Collection(col.to_owned())
                } else if !body.asset_ids.is_empty() {
                    EditSelector::Assets(resolve_asset_ids(&cat_state, &body.asset_ids)?)
                } else {
                    EditSelector::All
                };
                let format = match body
                    .format
                    .as_deref()
                    .map(str::trim)
                    .unwrap_or("jpeg")
                    .to_ascii_lowercase()
                    .as_str()
                {
                    "jpeg" | "jpg" => ExportImageFormat::Jpeg {
                        quality: body.quality.clamp(1, 100),
                    },
                    "png" => ExportImageFormat::Png,
                    "tiff" | "tif" => ExportImageFormat::Tiff,
                    other => return Err(format!("unsupported publish format '{other}'")),
                };
                let metadata_policy = match body
                    .metadata_policy
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("web_safe")
                    .to_ascii_lowercase()
                    .as_str()
                {
                    "web_safe" | "web-safe" => libimg_core::MetadataPolicy::web_safe(),
                    "keep_all" | "keep-all" => libimg_core::MetadataPolicy::KeepAll,
                    "strip_all" | "strip-all" | "strip_all_except_color" => {
                        libimg_core::MetadataPolicy::StripAllExceptColor
                    }
                    other => {
                        return Err(format!("unsupported publish metadata_policy '{other}'"));
                    }
                };
                let offline_policy = match body
                    .offline_policy
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("skip")
                    .to_ascii_lowercase()
                    .as_str()
                {
                    "skip" | "skip_offline" | "skip-offline" => PublishOffline::SkipOffline,
                    "use_proxy" | "use-proxy" | "use_proxy_if_available" => {
                        PublishOffline::UseProxyIfAvailable
                    }
                    "fail" | "fail_if_any_offline" | "fail-if-any-offline" => {
                        PublishOffline::FailIfAnyOffline
                    }
                    other => return Err(format!("unsupported publish offline_policy '{other}'")),
                };
                let preset = PublishRenderPreset {
                    format,
                    max_edge_px: body.max_edge_px,
                    metadata_policy,
                    embed_xmp: metadata_policy != libimg_core::MetadataPolicy::StripAllExceptColor,
                    write_sidecar_xmp: body.write_sidecar_xmp,
                };
                let target_cfg = PublishTargetConfig {
                    target_id,
                    destination_uri: clean_dest.clone(),
                    target_kind,
                    scope_id: body.scope_id,
                    offline_policy,
                    retract_removed: body.retract_removed,
                    force: body.force,
                };
                let roots: Vec<PathBuf> = root.into_iter().collect();
                let mut plan = plan_publish(
                    &cat_state,
                    &selector,
                    &body.variant,
                    target_cfg,
                    preset,
                    &roots,
                )
                .map_err(|e| e.to_string())?;
                plan.target.destination_uri =
                    scrub_catalog_str(&redactor, &plan.target.destination_uri);
                plan.target.target_id = scrub_catalog_str(&redactor, &plan.target.target_id);
                if body.dry_run {
                    return Ok(serde_json::json!({
                        "dry_run": true,
                        "plan": plan,
                    }));
                }
                let mut dest_box: Box<dyn mudroom_catalog::PublishDestination> =
                    if raw_dest.starts_with("file://") || raw_dest.starts_with("applephotos://") {
                        open_builtin_publish_destination(&raw_dest, body.bundle_dir.as_deref())
                            .map_err(|e| e.to_string())?
                    } else {
                        let uri = EndpointUri::parse(&raw_dest).map_err(|e| e.to_string())?;
                        let dest =
                            open_dest_with(&uri, &HttpConfig::default(), &cfg.cloud, &cfg.nas)
                                .map_err(|e| e.to_string())?;
                        Box::new(MudroomIoPublishDest {
                            dest,
                            sanitized_base_uri: clean_dest,
                        })
                    };
                let ms = now_utc_ms();
                let mut clock = cat.new_clock(&cat_state, ms).map_err(|e| e.to_string())?;
                let (events, mut report) = execute_publish_plan(
                    &mut cat_state,
                    &mut clock,
                    ms,
                    &plan,
                    dest_box.as_mut(),
                    &libimg_core::ResourceBudget::default(),
                )
                .map_err(|e| e.to_string())?;
                report.target_id = scrub_catalog_str(&redactor, &report.target_id);
                for rec in &mut report.records {
                    rec.target_id = scrub_catalog_str(&redactor, &rec.target_id);
                    if let Some(ref mut url) = rec.remote_url {
                        *url = scrub_catalog_str(&redactor, url);
                    }
                }
                if !events.is_empty() {
                    cat.commit_events(&events, &cat_state)
                        .map_err(|e| e.to_string())?;
                    refresh_catalog_target(state, &cat, &target_path, cat_state.clone());
                    broadcast_sse_event(
                        state,
                        BackendEvent::CatalogMutated {
                            catalog_id: cat_state.catalog_id.clone(),
                            batch_id: None,
                            events_emitted: events.len(),
                        },
                        &redactor,
                    );
                }
                Ok(serde_json::json!({
                    "dry_run": false,
                    "report": report,
                }))
            })();
            match res {
                Ok(v) => json_response(200, &v),
                Err(e) => api_error_response(e, &redactor),
            }
        }
        Err((code, msg)) => error_json(code, scrub_catalog_str(&redactor, &msg)),
    };
    let _ = req.respond(resp);
}

#[derive(Deserialize)]
struct VariantForkBody {
    #[serde(default)]
    path: Option<String>,
    asset_id: String,
    #[serde(default)]
    variant_id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    fork_from: Option<String>,
}

fn handle_catalog_variant_fork(mut req: Request, state: &Arc<ServerState>) {
    let redactor = build_catalog_redactor(state, None, None);
    let resp = match read_json_body::<VariantForkBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(body) => {
            match run_catalog_mutation(state, body.path.as_deref(), |cat_state, clock, ms| {
                let aid = resolve_one_asset_id(cat_state, &body.asset_id).map_err(ApiErr::bad)?;
                let asset = cat_state.get_asset(aid).ok_or_else(|| {
                    ApiErr::not_found(format!("asset '{}' not found", body.asset_id))
                })?;
                let src_vid = match body
                    .fork_from
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(v) => VariantId::parse(v).map_err(|e| ApiErr::bad(e.to_string()))?,
                    None => VariantId::master(),
                };
                let base_var = match asset.variants.get(&src_vid) {
                    Some(v) => v.clone(),
                    None if src_vid == VariantId::master() => Variant::master(),
                    None => {
                        return Err(ApiErr::not_found(format!(
                            "source variant '{src_vid}' not found on asset '{}'",
                            aid.to_hex()
                        )));
                    }
                };
                let new_vid = match body
                    .variant_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    Some(v) => {
                        let parsed = VariantId::parse(v).map_err(|e| ApiErr::bad(e.to_string()))?;
                        if parsed == VariantId::master() {
                            return Err(ApiErr::bad("cannot fork into `master` variant"));
                        }
                        if asset.variants.contains_key(&parsed) {
                            return Err(ApiErr::conflict(
                                "variant_exists",
                                format!("variant '{parsed}' already exists on asset"),
                            ));
                        }
                        parsed
                    }
                    None => {
                        let mut idx = 1usize;
                        loop {
                            let cand = VariantId::parse(&format!("vc-{idx}"))
                                .map_err(|e| ApiErr::bad(e.to_string()))?;
                            if !asset.variants.contains_key(&cand) {
                                break cand;
                            }
                            idx += 1;
                        }
                    }
                };
                let variant = Variant {
                    id: new_vid.clone(),
                    name: body.name.or_else(|| Some(format!("Copy ({new_vid})"))),
                    is_master: false,
                    edit_delta: base_var.edit_delta,
                    look_profile_id: base_var.look_profile_id,
                    foreign_passthrough: base_var.foreign_passthrough,
                };
                let ev = CatalogEvent::new(
                    clock.tick(ms),
                    CatalogOp::UpsertVariant {
                        asset_id: aid,
                        variant,
                        base_revs: Vec::new(),
                    },
                )
                .map_err(ApiErr::from_catalog)?;
                Ok((vec![ev], (aid.to_hex(), new_vid.to_string())))
            }) {
                Ok((cat_state, evs, (asset_id, variant_id))) => {
                    broadcast_sse_event(
                        state,
                        BackendEvent::CatalogMutated {
                            catalog_id: cat_state.catalog_id.clone(),
                            batch_id: None,
                            events_emitted: evs.len(),
                        },
                        &redactor,
                    );
                    json_response(
                        200,
                        &serde_json::json!({
                            "catalog_id": cat_state.catalog_id,
                            "asset_id": asset_id,
                            "variant_id": variant_id,
                            "events_emitted": evs.len(),
                        }),
                    )
                }
                Err(e) => api_error_response(e, &redactor),
            }
        }
        Err((code, msg)) => error_json(code, scrub_catalog_str(&redactor, &msg)),
    };
    let _ = req.respond(resp);
}

fn handle_catalog_variant_delete(
    req: Request,
    state: &Arc<ServerState>,
    path: &str,
    raw_url: &str,
) {
    let params = parse_query_params(raw_url);
    let redactor = build_catalog_redactor(state, None, params.get("path").map(String::as_str));
    let rest = path.strip_prefix("/api/catalog/variants/").unwrap_or("");
    let Some((raw_aid, raw_vid)) = rest.split_once('/') else {
        let _ = req.respond(error_json(
            400,
            "expected /api/catalog/variants/{asset_id}/{variant_id}",
        ));
        return;
    };
    let aid_decoded = decode_url_segment(raw_aid);
    let vid_decoded = decode_url_segment(raw_vid);
    let resp = match run_catalog_mutation(
        state,
        params.get("path").map(String::as_str),
        |cat_state, clock, ms| {
            let aid = resolve_one_asset_id(cat_state, &aid_decoded).map_err(ApiErr::bad)?;
            let vid =
                VariantId::parse(vid_decoded.trim()).map_err(|e| ApiErr::bad(e.to_string()))?;
            if vid == VariantId::master() {
                return Err(ApiErr::bad("cannot delete master variant"));
            }
            let base_revs = cat_state.winning_variant_base_revs(aid, &vid);
            let ev = CatalogEvent::new(
                clock.tick(ms),
                CatalogOp::RemoveVariant {
                    asset_id: aid,
                    variant_id: vid.clone(),
                    base_revs,
                },
            )
            .map_err(ApiErr::from_catalog)?;
            Ok((vec![ev], (aid.to_hex(), vid.to_string())))
        },
    ) {
        Ok((cat_state, evs, (asset_id, variant_id))) => {
            broadcast_sse_event(
                state,
                BackendEvent::CatalogMutated {
                    catalog_id: cat_state.catalog_id.clone(),
                    batch_id: None,
                    events_emitted: evs.len(),
                },
                &redactor,
            );
            json_response(
                200,
                &serde_json::json!({
                    "catalog_id": cat_state.catalog_id,
                    "asset_id": asset_id,
                    "variant_id": variant_id,
                    "events_emitted": evs.len(),
                }),
            )
        }
        Err(e) => api_error_response(e, &redactor),
    };
    let _ = req.respond(resp);
}

fn handle_catalog_conflicts_list(req: Request, state: &Arc<ServerState>, raw_url: &str) {
    let params = parse_query_params(raw_url);
    let redactor = build_catalog_redactor(state, None, params.get("path").map(String::as_str));
    let resp = match open_writable_catalog_target(state, params.get("path").map(String::as_str)) {
        Ok((cat, _, _)) => match cat.load_state_and_events() {
            Ok((cat_state, _)) => {
                let conflicts = cat_state.variant_conflicts();
                json_response(
                    200,
                    &serde_json::json!({
                        "catalog_id": cat_state.catalog_id,
                        "count": conflicts.len(),
                        "conflicts": conflicts,
                    }),
                )
            }
            Err(e) => error_json(400, scrub_catalog_str(&redactor, &e.to_string())),
        },
        Err(e) => error_json(400, scrub_catalog_str(&redactor, &e)),
    };
    let _ = req.respond(resp);
}

#[derive(Deserialize)]
struct ResolveConflictBody {
    #[serde(default)]
    path: Option<String>,
    asset_id: String,
    #[serde(default)]
    variant_id: Option<String>,
    #[serde(default)]
    conflict_rev: Option<HlcTimestamp>,
    choice: ConflictResolutionChoice,
    #[serde(default)]
    copy_name: Option<String>,
}

fn handle_catalog_conflicts_resolve(mut req: Request, state: &Arc<ServerState>) {
    let redactor = build_catalog_redactor(state, None, None);
    let body = match read_json_body::<ResolveConflictBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(b) => b,
        Err((code, e)) => {
            let _ = req.respond(error_json(code, e));
            return;
        }
    };
    let resp = match run_catalog_mutation(state, body.path.as_deref(), |cat_state, clock, ms| {
        let aid = resolve_one_asset_id(cat_state, &body.asset_id).map_err(ApiErr::bad)?;
        let vid = match body.variant_id.as_deref() {
            Some(raw) if !raw.trim().is_empty() => {
                VariantId::parse(raw.trim()).map_err(|e| ApiErr::bad(e.to_string()))?
            }
            _ => VariantId::master(),
        };
        let evs = cat_state
            .resolve_variant_conflict_events(
                &VariantRef {
                    asset_id: aid,
                    variant_id: vid.clone(),
                },
                body.conflict_rev.as_ref(),
                body.choice,
                body.copy_name.clone(),
                clock,
                ms,
            )
            .map_err(ApiErr::from_catalog)?;
        Ok((evs, (aid.to_hex(), vid.to_string())))
    }) {
        Ok((cat_state, evs, (asset_id, variant_id))) => {
            broadcast_sse_event(
                state,
                BackendEvent::CatalogMutated {
                    catalog_id: cat_state.catalog_id.clone(),
                    batch_id: None,
                    events_emitted: evs.len(),
                },
                &redactor,
            );
            json_response(
                200,
                &serde_json::json!({
                    "catalog_id": cat_state.catalog_id,
                    "asset_id": asset_id,
                    "variant_id": variant_id,
                    "events_emitted": evs.len(),
                    "remaining_conflicts": cat_state.variant_conflicts().len(),
                }),
            )
        }
        Err(e) => api_error_response(e, &redactor),
    };
    let _ = req.respond(resp);
}

fn handle_edit_batches(req: Request, state: &Arc<ServerState>, raw_url: &str) {
    let params = parse_query_params(raw_url);
    let redactor = build_catalog_redactor(state, None, params.get("path").map(String::as_str));
    let resp = match open_writable_catalog_target(state, params.get("path").map(String::as_str)) {
        Ok((cat, _, _)) => match cat.load_state_and_events() {
            Ok((cat_state, _)) => {
                let mut batches = cat_state.list_batches();
                batches.sort_by_key(|b| std::cmp::Reverse(b.created_wall_ms));
                json_response(
                    200,
                    &serde_json::json!({
                        "catalog_id": cat_state.catalog_id,
                        "batches": batches,
                    }),
                )
            }
            Err(e) => error_json(400, scrub_catalog_str(&redactor, &e.to_string())),
        },
        Err(e) => error_json(400, scrub_catalog_str(&redactor, &e)),
    };
    let _ = req.respond(resp);
}

fn build_edit_selector(
    cat_state: &CatalogState,
    asset_ids: &[String],
    query: Option<&str>,
    collection: Option<&str>,
) -> std::result::Result<EditSelector, String> {
    if !asset_ids.is_empty() {
        Ok(EditSelector::Assets(resolve_asset_ids(
            cat_state, asset_ids,
        )?))
    } else if let Some(q) = query.map(str::trim).filter(|s| !s.is_empty()) {
        Ok(EditSelector::Query(q.to_owned()))
    } else if let Some(c) = collection.map(str::trim).filter(|s| !s.is_empty()) {
        Ok(EditSelector::Collection(c.to_owned()))
    } else {
        Err("specify asset_ids, query, or collection".to_owned())
    }
}

#[derive(Deserialize)]
struct EditApplyBody {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    asset_ids: Vec<String>,
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    collection: Option<String>,
    #[serde(default = "default_master_variant")]
    variant: String,
    #[serde(default)]
    fork_from: Option<String>,
    #[serde(default)]
    patch: EditPatch,
    #[serde(default)]
    dry_run: bool,
}

fn handle_edit_apply(mut req: Request, state: &Arc<ServerState>) {
    let redactor = build_catalog_redactor(state, None, None);
    let resp = match read_json_body::<EditApplyBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(body) => {
            let _write_guard = state
                .catalog_write_lock
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let res = (|| -> std::result::Result<serde_json::Value, ApiErr> {
                let (mut cat, target_path, root) =
                    open_writable_catalog_target(state, body.path.as_deref())
                        .map_err(ApiErr::bad)?;
                let (mut cat_state, _) =
                    cat.load_state_and_events().map_err(ApiErr::from_anyhow)?;
                let selector = build_edit_selector(
                    &cat_state,
                    &body.asset_ids,
                    body.query.as_deref(),
                    body.collection.as_deref(),
                )
                .map_err(ApiErr::bad)?;
                let fork_from = body
                    .fork_from
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(VariantId::parse)
                    .transpose()
                    .map_err(|e| ApiErr::bad(e.to_string()))?;
                let mut exec_opts = BatchExecOptions::default();
                if let Some(r) = root {
                    exec_opts.search_roots.push(r);
                }
                let plan = plan_edit_patch(
                    &cat_state,
                    &selector,
                    &body.variant,
                    fork_from.as_ref(),
                    &body.patch,
                    "api edit apply",
                    &exec_opts,
                )
                .map_err(ApiErr::from_catalog)?;
                if body.dry_run {
                    return Ok(serde_json::json!({
                        "dry_run": true,
                        "plan": plan,
                    }));
                }
                let ms = now_utc_ms();
                let mut clock = cat.new_clock(&cat_state, ms).map_err(ApiErr::from_anyhow)?;
                let (events, report) =
                    commit_edit_plan(&mut cat_state, &mut clock, ms, &plan, None)
                        .map_err(ApiErr::from_catalog)?;
                if !events.is_empty() {
                    cat.commit_events(&events, &cat_state)
                        .map_err(ApiErr::from_anyhow)?;
                    refresh_catalog_target(state, &cat, &target_path, cat_state.clone());
                }
                broadcast_sse_event(
                    state,
                    BackendEvent::EditApplied {
                        catalog_id: cat_state.catalog_id.clone(),
                        batch_id: Some(report.batch_id.to_string()),
                        dry_run: false,
                    },
                    &redactor,
                );
                Ok(serde_json::json!({
                    "dry_run": false,
                    "plan": plan,
                    "report": report,
                }))
            })();
            match res {
                Ok(v) => json_response(200, &v),
                Err(e) => api_error_response(e, &redactor),
            }
        }
        Err((code, msg)) => error_json(code, scrub_catalog_str(&redactor, &msg)),
    };
    let _ = req.respond(resp);
}

#[derive(Deserialize)]
struct EditMatchLookBody {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    hero_asset_id: Option<String>,
    #[serde(default)]
    hero_path: Option<String>,
    #[serde(default)]
    look_profile_id: Option<String>,
    #[serde(default)]
    asset_ids: Vec<String>,
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    collection: Option<String>,
    #[serde(default = "default_master_variant")]
    variant: String,
    #[serde(default)]
    fork_from: Option<String>,
    #[serde(default = "default_true")]
    smooth_bursts: bool,
    #[serde(default)]
    dry_run: bool,
}

fn handle_edit_match_look(mut req: Request, state: &Arc<ServerState>) {
    let redactor = build_catalog_redactor(state, None, None);
    let resp = match read_json_body::<EditMatchLookBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(body) => {
            let _write_guard = state
                .catalog_write_lock
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let res = (|| -> std::result::Result<serde_json::Value, ApiErr> {
                let (mut cat, target_path, root) =
                    open_writable_catalog_target(state, body.path.as_deref())
                        .map_err(ApiErr::bad)?;
                let (mut cat_state, _) =
                    cat.load_state_and_events().map_err(ApiErr::from_anyhow)?;
                let mut exec_opts = BatchExecOptions::default();
                if let Some(ref r) = root {
                    exec_opts.search_roots.push(r.clone());
                }
                let hero_file = if let Some(hp) = body
                    .hero_path
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    PathBuf::from(hp)
                } else if let Some(ha) = body
                    .hero_asset_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let aid = resolve_one_asset_id(&cat_state, ha).map_err(ApiErr::bad)?;
                    let asset = cat_state
                        .get_asset(aid)
                        .ok_or_else(|| ApiErr::not_found(format!("hero asset '{ha}' not found")))?;
                    mudroom_catalog::resolve_local_asset_path(&asset, &exec_opts.search_roots)
                        .ok_or_else(|| {
                            ApiErr::not_found(format!(
                                "no readable local file for hero asset '{ha}'"
                            ))
                        })?
                } else {
                    return Err(ApiErr::bad("hero_asset_id or hero_path is required"));
                };
                let profile = extract_look_profile_from_path(&hero_file, &exec_opts.budget)
                    .map_err(ApiErr::from_catalog)?;
                let selector = build_edit_selector(
                    &cat_state,
                    &body.asset_ids,
                    body.query.as_deref(),
                    body.collection.as_deref(),
                )
                .map_err(ApiErr::bad)?;
                let fork_from = body
                    .fork_from
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(VariantId::parse)
                    .transpose()
                    .map_err(|e| ApiErr::bad(e.to_string()))?;
                let match_opts = mudroom_catalog::MatchLookOptions {
                    profile,
                    look_profile_id: body
                        .look_profile_id
                        .unwrap_or_else(|| "matched-look".to_owned()),
                    creative_lut: None,
                    smooth_bursts: body.smooth_bursts,
                    smooth_options: Default::default(),
                };
                let plan = plan_match_look(
                    &cat_state,
                    &selector,
                    &body.variant,
                    fork_from.as_ref(),
                    &match_opts,
                    "api edit match-look",
                    &exec_opts,
                )
                .map_err(ApiErr::from_catalog)?;
                if body.dry_run {
                    return Ok(serde_json::json!({
                        "dry_run": true,
                        "plan": plan,
                    }));
                }
                let ms = now_utc_ms();
                let mut clock = cat.new_clock(&cat_state, ms).map_err(ApiErr::from_anyhow)?;
                let (events, report) =
                    commit_edit_plan(&mut cat_state, &mut clock, ms, &plan, None)
                        .map_err(ApiErr::from_catalog)?;
                if !events.is_empty() {
                    cat.commit_events(&events, &cat_state)
                        .map_err(ApiErr::from_anyhow)?;
                    refresh_catalog_target(state, &cat, &target_path, cat_state.clone());
                }
                broadcast_sse_event(
                    state,
                    BackendEvent::EditApplied {
                        catalog_id: cat_state.catalog_id.clone(),
                        batch_id: Some(report.batch_id.to_string()),
                        dry_run: false,
                    },
                    &redactor,
                );
                Ok(serde_json::json!({
                    "dry_run": false,
                    "plan": plan,
                    "report": report,
                }))
            })();
            match res {
                Ok(v) => json_response(200, &v),
                Err(e) => api_error_response(e, &redactor),
            }
        }
        Err((code, msg)) => error_json(code, scrub_catalog_str(&redactor, &msg)),
    };
    let _ = req.respond(resp);
}

#[derive(Deserialize)]
struct EditAutoLevelBody {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    asset_ids: Vec<String>,
    #[serde(default)]
    query: Option<String>,
    #[serde(default)]
    collection: Option<String>,
    #[serde(default = "default_master_variant")]
    variant: String,
    #[serde(default)]
    target_clip_pct: Option<f64>,
    #[serde(default)]
    auto_wb: bool,
    #[serde(default)]
    auto_horizon: bool,
    #[serde(default)]
    dry_run: bool,
}

fn handle_edit_auto_level(mut req: Request, state: &Arc<ServerState>) {
    let redactor = build_catalog_redactor(state, None, None);
    let resp = match read_json_body::<EditAutoLevelBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(body) => {
            let _write_guard = state
                .catalog_write_lock
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let mut auto_ops = vec![AutoOp::AutoLevel {
                target_clip_pct: body.target_clip_pct,
            }];
            if body.auto_wb {
                auto_ops.push(AutoOp::AutoWb);
            }
            if body.auto_horizon {
                auto_ops.push(AutoOp::AutoHorizon { max_deg: None });
            }
            let patch = EditPatch {
                auto_ops,
                ..Default::default()
            };
            let res = (|| -> std::result::Result<serde_json::Value, ApiErr> {
                let (mut cat, target_path, root) =
                    open_writable_catalog_target(state, body.path.as_deref())
                        .map_err(ApiErr::bad)?;
                let (mut cat_state, _) =
                    cat.load_state_and_events().map_err(ApiErr::from_anyhow)?;
                let selector = build_edit_selector(
                    &cat_state,
                    &body.asset_ids,
                    body.query.as_deref(),
                    body.collection.as_deref(),
                )
                .map_err(ApiErr::bad)?;
                let mut exec_opts = BatchExecOptions::default();
                if let Some(r) = root {
                    exec_opts.search_roots.push(r);
                }
                let plan = plan_edit_patch(
                    &cat_state,
                    &selector,
                    &body.variant,
                    None,
                    &patch,
                    "api edit auto-level",
                    &exec_opts,
                )
                .map_err(ApiErr::from_catalog)?;
                if body.dry_run {
                    return Ok(serde_json::json!({
                        "dry_run": true,
                        "plan": plan,
                    }));
                }
                let ms = now_utc_ms();
                let mut clock = cat.new_clock(&cat_state, ms).map_err(ApiErr::from_anyhow)?;
                let (events, report) =
                    commit_edit_plan(&mut cat_state, &mut clock, ms, &plan, None)
                        .map_err(ApiErr::from_catalog)?;
                if !events.is_empty() {
                    cat.commit_events(&events, &cat_state)
                        .map_err(ApiErr::from_anyhow)?;
                    refresh_catalog_target(state, &cat, &target_path, cat_state.clone());
                }
                broadcast_sse_event(
                    state,
                    BackendEvent::EditApplied {
                        catalog_id: cat_state.catalog_id.clone(),
                        batch_id: Some(report.batch_id.to_string()),
                        dry_run: false,
                    },
                    &redactor,
                );
                Ok(serde_json::json!({
                    "dry_run": false,
                    "plan": plan,
                    "report": report,
                }))
            })();
            match res {
                Ok(v) => json_response(200, &v),
                Err(e) => api_error_response(e, &redactor),
            }
        }
        Err((code, msg)) => error_json(code, scrub_catalog_str(&redactor, &msg)),
    };
    let _ = req.respond(resp);
}

#[derive(Deserialize)]
struct EditCropBody {
    #[serde(default)]
    path: Option<String>,
    asset_id: String,
    #[serde(default = "default_master_variant")]
    variant: String,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    crop: Option<Option<CropRect>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    rotation_deg: Option<Option<f64>>,
    #[serde(default)]
    auto_crop: bool,
    #[serde(default)]
    aspect: Option<(u32, u32)>,
    #[serde(default)]
    dry_run: bool,
}

fn handle_edit_crop(mut req: Request, state: &Arc<ServerState>) {
    let redactor = build_catalog_redactor(state, None, None);
    let resp = match read_json_body::<EditCropBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(body) => {
            let _write_guard = state
                .catalog_write_lock
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let mut patch = EditPatch::default();
            if body.auto_crop {
                patch.auto_ops.push(AutoOp::AutoCrop {
                    aspect: body.aspect,
                });
            }
            if let Some(c) = body.crop {
                patch.crop = Some(match c {
                    Some(rect) => PatchValue::Set(rect),
                    None => PatchValue::Clear,
                });
            }
            if let Some(rot) = body.rotation_deg {
                patch.rotation_deg = Some(match rot {
                    Some(deg) => ScalarOp::Set(deg),
                    None => ScalarOp::Clear,
                });
            }
            let res = (|| -> std::result::Result<serde_json::Value, ApiErr> {
                let (mut cat, target_path, root) =
                    open_writable_catalog_target(state, body.path.as_deref())
                        .map_err(ApiErr::bad)?;
                let (mut cat_state, _) =
                    cat.load_state_and_events().map_err(ApiErr::from_anyhow)?;
                let aid = resolve_one_asset_id(&cat_state, &body.asset_id).map_err(ApiErr::bad)?;
                let mut exec_opts = BatchExecOptions::default();
                if let Some(r) = root {
                    exec_opts.search_roots.push(r);
                }
                let plan = plan_edit_patch(
                    &cat_state,
                    &EditSelector::Assets(vec![aid]),
                    &body.variant,
                    None,
                    &patch,
                    "api edit crop",
                    &exec_opts,
                )
                .map_err(ApiErr::from_catalog)?;
                if body.dry_run {
                    return Ok(serde_json::json!({
                        "dry_run": true,
                        "plan": plan,
                    }));
                }
                let ms = now_utc_ms();
                let mut clock = cat.new_clock(&cat_state, ms).map_err(ApiErr::from_anyhow)?;
                let (events, report) =
                    commit_edit_plan(&mut cat_state, &mut clock, ms, &plan, None)
                        .map_err(ApiErr::from_catalog)?;
                if !events.is_empty() {
                    cat.commit_events(&events, &cat_state)
                        .map_err(ApiErr::from_anyhow)?;
                    refresh_catalog_target(state, &cat, &target_path, cat_state.clone());
                }
                broadcast_sse_event(
                    state,
                    BackendEvent::EditApplied {
                        catalog_id: cat_state.catalog_id.clone(),
                        batch_id: Some(report.batch_id.to_string()),
                        dry_run: false,
                    },
                    &redactor,
                );
                Ok(serde_json::json!({
                    "dry_run": false,
                    "plan": plan,
                    "report": report,
                }))
            })();
            match res {
                Ok(v) => json_response(200, &v),
                Err(e) => api_error_response(e, &redactor),
            }
        }
        Err((code, msg)) => error_json(code, scrub_catalog_str(&redactor, &msg)),
    };
    let _ = req.respond(resp);
}

#[derive(Deserialize)]
struct EditUndoBatchBody {
    #[serde(default)]
    path: Option<String>,
    batch_id: String,
    #[serde(default)]
    conflict_policy: Option<String>,
}

fn handle_edit_undo_batch(mut req: Request, state: &Arc<ServerState>) {
    let redactor = build_catalog_redactor(state, None, None);
    let resp = match read_json_body::<EditUndoBatchBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(body) => {
            let _write_guard = state
                .catalog_write_lock
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let res = (|| -> std::result::Result<mudroom_catalog::UndoBatchReport, ApiErr> {
                let policy = match body
                    .conflict_policy
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("abort")
                    .to_ascii_lowercase()
                    .as_str()
                {
                    "abort" => ConflictPolicy::Abort,
                    "skip" => ConflictPolicy::Skip,
                    "force" => ConflictPolicy::Force,
                    other => {
                        return Err(ApiErr::bad(format!(
                            "unknown undo conflict_policy '{other}'"
                        )));
                    }
                };
                let (mut cat, target_path, _) =
                    open_writable_catalog_target(state, body.path.as_deref())
                        .map_err(ApiErr::bad)?;
                let batch_id = mudroom_catalog::BatchId::parse(body.batch_id.trim())
                    .map_err(|e| ApiErr::bad(e.to_string()))?;
                let ms = now_utc_ms();
                let (catalog_id, report) = match &mut cat {
                    CatalogTarget::Library(lib) => {
                        let rep = lib
                            .undo_edit_batch(ms, &batch_id, policy)
                            .map_err(ApiErr::from_catalog)?;
                        let next_state = lib.load_state().map_err(ApiErr::from_catalog)?;
                        let cid = next_state.catalog_id.clone();
                        refresh_catalog_target(state, &cat, &target_path, next_state);
                        (cid, rep)
                    }
                    CatalogTarget::CanonicalFile(_, _) => {
                        let (mut cat_state, events_log) =
                            cat.load_state_and_events().map_err(ApiErr::from_anyhow)?;
                        let mut clock =
                            cat.new_clock(&cat_state, ms).map_err(ApiErr::from_anyhow)?;
                        let (events, rep) = undo_batch(
                            &mut cat_state,
                            &events_log,
                            &mut clock,
                            ms,
                            &batch_id,
                            policy,
                        )
                        .map_err(ApiErr::from_catalog)?;
                        if !events.is_empty() {
                            cat.commit_events(&events, &cat_state)
                                .map_err(ApiErr::from_anyhow)?;
                            refresh_catalog_target(state, &cat, &target_path, cat_state.clone());
                        }
                        (cat_state.catalog_id, rep)
                    }
                };
                if let Some(ref pid) = report.reverted_proposal_id {
                    broadcast_raw_sse_json(
                        state,
                        &serde_json::json!({
                            "ProposalReverted": {
                                "proposal_id": pid.as_str(),
                                "batch_id": report.reverted_batch_id.as_str(),
                                "undo_batch_id": report.undo_batch_id.as_str(),
                            }
                        }),
                        &redactor,
                    );
                }
                broadcast_sse_event(
                    state,
                    BackendEvent::EditApplied {
                        catalog_id,
                        batch_id: Some(batch_id.to_string()),
                        dry_run: false,
                    },
                    &redactor,
                );
                Ok(report)
            })();
            match res {
                Ok(rep) => json_response(200, &rep),
                Err(e) => api_error_response(e, &redactor),
            }
        }
        Err((code, msg)) => error_json(code, scrub_catalog_str(&redactor, &msg)),
    };
    let _ = req.respond(resp);
}

#[derive(Deserialize)]
struct EditPreviewBody {
    asset_id: String,
    #[serde(default)]
    variant_id: Option<String>,
    #[serde(default)]
    edit_delta: Option<EditDelta>,
    #[serde(default)]
    format: Option<String>,
    #[serde(default)]
    max_edge_px: Option<u32>,
    #[serde(default = "default_true")]
    proxy_only: bool,
}

fn handle_edit_preview(mut req: Request, state: &Arc<ServerState>) {
    let redactor = build_catalog_redactor(state, None, None);
    match read_json_body::<EditPreviewBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(body) => {
            let raw_fmt = body.format.as_deref().map(str::trim).unwrap_or("jpeg");
            let want_json = raw_fmt.eq_ignore_ascii_case("json");
            let fmt = if want_json {
                PreviewOutputFormat::Jpeg
            } else {
                match PreviewOutputFormat::from_query_param(raw_fmt) {
                    Some(f) => f,
                    None => {
                        let _ = req.respond(error_json(
                            400,
                            scrub_catalog_str(
                                &redactor,
                                &format!("invalid preview format '{raw_fmt}'"),
                            ),
                        ));
                        return;
                    }
                }
            };
            let handle = {
                let backend = state.backend.lock().unwrap_or_else(|p| p.into_inner());
                backend.catalog_handle()
            };
            match handle.render_edited_preview(
                &body.asset_id,
                body.variant_id.as_deref(),
                body.edit_delta.as_ref(),
                fmt,
                body.max_edge_px.or(Some(1280)),
                body.proxy_only,
            ) {
                Ok(rendered) => {
                    if want_json {
                        let _ = req.respond(json_response(
                            200,
                            &serde_json::json!({
                                "asset_id": rendered.asset_id,
                                "variant_id": rendered.variant_id,
                                "width": rendered.width,
                                "height": rendered.height,
                                "color_space": rendered.color_space,
                                "content_type": rendered.content_type,
                                "data_b64": encode_base64(&rendered.bytes),
                                "histogram": rendered.histogram,
                            }),
                        ));
                    } else {
                        let mut resp =
                            Response::from_data(rendered.bytes).with_status_code(StatusCode(200));
                        if let Ok(h) = Header::from_bytes("Content-Type", rendered.content_type) {
                            resp.add_header(h);
                        }
                        if let Ok(h) = Header::from_bytes("Cache-Control", "no-store") {
                            resp.add_header(h);
                        }
                        if let Ok(h) = Header::from_bytes("X-Content-Type-Options", "nosniff") {
                            resp.add_header(h);
                        }
                        if let Ok(h) =
                            Header::from_bytes("X-Mudroom-Color-Space", rendered.color_space)
                        {
                            resp.add_header(h);
                        }
                        if let Ok(h) =
                            Header::from_bytes("X-Mudroom-Width", rendered.width.to_string())
                        {
                            resp.add_header(h);
                        }
                        if let Ok(h) =
                            Header::from_bytes("X-Mudroom-Height", rendered.height.to_string())
                        {
                            resp.add_header(h);
                        }
                        if let Ok(hist_json) = serde_json::to_string(&rendered.histogram)
                            && let Ok(h) = Header::from_bytes("X-Mudroom-Histogram", hist_json)
                        {
                            resp.add_header(h);
                        }
                        let _ = req.respond(resp);
                    }
                }
                Err(err) => {
                    let status = if err.contains("not found") || err.contains("no catalog") {
                        404
                    } else {
                        400
                    };
                    let _ = req.respond(error_json(status, scrub_catalog_str(&redactor, &err)));
                }
            }
        }
        Err((code, msg)) => {
            let _ = req.respond(error_json(code, scrub_catalog_str(&redactor, &msg)));
        }
    }
}

fn people_overview_json(cat_state: &mudroom_catalog::CatalogState) -> serde_json::Value {
    let overview = summarize_people_and_clusters(cat_state);
    let mut asset_regions: BTreeMap<String, Vec<mudroom_catalog::FaceRegion>> = BTreeMap::new();
    for asset in cat_state.active_assets() {
        let active_regs: Vec<mudroom_catalog::FaceRegion> = asset
            .metadata
            .face_regions
            .iter()
            .filter(|r| {
                !matches!(
                    r.provenance,
                    mudroom_catalog::TagProvenance::Rejected { .. }
                )
            })
            .cloned()
            .collect();
        if !active_regs.is_empty() {
            asset_regions.insert(asset.id.to_hex(), active_regs);
        }
    }
    serde_json::json!({
        "people": overview.people,
        "clusters": overview.clusters,
        "asset_regions": asset_regions,
    })
}

fn handle_people_list(req: Request, state: &Arc<ServerState>, raw_url: &str) {
    let params = parse_query_params(raw_url);
    let redactor = build_catalog_redactor(state, None, params.get("path").map(String::as_str));
    let resp = match open_writable_catalog_target(state, params.get("path").map(String::as_str)) {
        Ok((cat, _, _)) => match cat.load_state_and_events() {
            Ok((cat_state, _)) => {
                let overview = people_overview_json(&cat_state);
                json_response(200, &overview)
            }
            Err(e) => error_json(400, scrub_catalog_str(&redactor, &e.to_string())),
        },
        Err(e) => error_json(400, scrub_catalog_str(&redactor, &e)),
    };
    let _ = req.respond(resp);
}

#[derive(Deserialize)]
struct PeopleUpsertRegionBody {
    #[serde(default)]
    path: Option<String>,
    asset_id: String,
    region_id: String,
    rect: RegionRect,
    #[serde(default)]
    person_id: Option<String>,
    #[serde(default)]
    cluster_id: Option<String>,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    sync_xmp: bool,
}

fn handle_people_upsert_region(mut req: Request, state: &Arc<ServerState>) {
    let redactor = build_catalog_redactor(state, None, None);
    let resp = match read_json_body::<PeopleUpsertRegionBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(body) => {
            match run_catalog_mutation(state, body.path.as_deref(), |cat_state, clock, ms| {
                let aid = resolve_one_asset_id(cat_state, &body.asset_id).map_err(ApiErr::bad)?;
                let rid = RegionId::parse(body.region_id.trim())
                    .map_err(|e| ApiErr::bad(e.to_string()))?;
                let pid = body
                    .person_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(PersonId::parse)
                    .transpose()
                    .map_err(|e| ApiErr::bad(e.to_string()))?;
                let cid = body
                    .cluster_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(mudroom_catalog::ClusterId::parse)
                    .transpose()
                    .map_err(|e| ApiErr::bad(e.to_string()))?;
                let subject = match (pid, cid) {
                    (Some(p), _) => RegionSubject::Named(p),
                    (None, Some(c)) => RegionSubject::Cluster(c),
                    (None, None) => RegionSubject::Unassigned,
                };
                let region = FaceRegion {
                    id: rid,
                    rect: body.rect,
                    kind: RegionKind::Face,
                    subject,
                    display_name: body.display_name,
                    provenance: TagProvenance::Human {
                        actor_id: clock.last().actor_id.clone(),
                    },
                    detector_landmarks: None,
                };
                let ev = upsert_face_region(cat_state, clock, ms, aid, region)
                    .map_err(ApiErr::from_catalog)?;
                let mut xmp_written: Option<String> = None;
                if body.sync_xmp {
                    let asset = cat_state.get_asset(aid).ok_or_else(|| {
                        ApiErr::not_found(format!("asset '{}' not found", aid.to_hex()))
                    })?;
                    let mut xmp =
                        sync_asset_regions_to_xmp(cat_state, aid, None).ok_or_else(|| {
                            ApiErr::not_found(format!("asset '{}' not found", aid.to_hex()))
                        })?;
                    let mut updated_state = cat_state.clone();
                    updated_state
                        .apply_event(&ev)
                        .map_err(ApiErr::from_catalog)?;
                    if let Some(updated_xmp) = sync_asset_regions_to_xmp(&updated_state, aid, None)
                    {
                        xmp = updated_xmp;
                    }
                    let (local_file, rel) = asset
                        .locations
                        .iter()
                        .find_map(|b| {
                            if b.endpoint_uri.scheme() == mudroom_core::EndpointScheme::File {
                                b.endpoint_uri
                                    .file_path_str()
                                    .ok()
                                    .map(|base| PathBuf::from(base).join(b.rel_path.as_str()))
                                    .filter(|p| p.exists())
                                    .map(|p| (p, b.rel_path.clone()))
                            } else {
                                None
                            }
                        })
                        .ok_or_else(|| {
                            ApiErr::bad(
                                "sync_xmp=true requires a readable local file location for this asset",
                            )
                        })?;
                    let xmp_rel = sidecar_rel_path(&rel, SidecarNaming::FileWithExt)
                        .map_err(ApiErr::from_catalog)?;
                    let xmp_path = local_file.parent().unwrap_or_else(|| Path::new(".")).join(
                        Path::new(xmp_rel.as_str())
                            .file_name()
                            .unwrap_or_else(|| std::ffi::OsStr::new("sidecar.xmp")),
                    );
                    xmp.write_file(&xmp_path)
                        .map_err(|e| ApiErr::bad(format!("write XMP sidecar failed: {e}")))?;
                    xmp_written = Some(xmp_path.display().to_string());
                }
                Ok((vec![ev], xmp_written))
            }) {
                Ok((cat_state, evs, xmp_path)) => {
                    let overview = people_overview_json(&cat_state);
                    broadcast_sse_event(
                        state,
                        BackendEvent::PeopleUpdated {
                            catalog_id: cat_state.catalog_id.clone(),
                            events_emitted: evs.len(),
                        },
                        &redactor,
                    );
                    json_response(
                        200,
                        &serde_json::json!({
                            "catalog_id": cat_state.catalog_id,
                            "events_emitted": evs.len(),
                            "xmp_path": xmp_path,
                            "overview": overview,
                        }),
                    )
                }
                Err(e) => api_error_response(e, &redactor),
            }
        }
        Err((code, msg)) => error_json(code, scrub_catalog_str(&redactor, &msg)),
    };
    let _ = req.respond(resp);
}

#[derive(Deserialize)]
struct PeopleConfirmBody {
    #[serde(default)]
    path: Option<String>,
    asset_id: String,
    region_id: String,
    person_id: String,
}

fn handle_people_confirm(mut req: Request, state: &Arc<ServerState>) {
    let redactor = build_catalog_redactor(state, None, None);
    let resp = match read_json_body::<PeopleConfirmBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(body) => {
            match run_catalog_mutation(state, body.path.as_deref(), |cat_state, clock, ms| {
                let aid = resolve_one_asset_id(cat_state, &body.asset_id)?;
                let rid = RegionId::parse(body.region_id.trim()).map_err(|e| e.to_string())?;
                let pid = PersonId::parse(body.person_id.trim()).map_err(|e| e.to_string())?;
                let ev = assign_region_person(cat_state, clock, ms, aid, rid, pid)
                    .map_err(|e| e.to_string())?;
                Ok((vec![ev], ()))
            }) {
                Ok((cat_state, evs, ())) => {
                    let overview = people_overview_json(&cat_state);
                    broadcast_sse_event(
                        state,
                        BackendEvent::PeopleUpdated {
                            catalog_id: cat_state.catalog_id.clone(),
                            events_emitted: evs.len(),
                        },
                        &redactor,
                    );
                    json_response(
                        200,
                        &serde_json::json!({
                            "catalog_id": cat_state.catalog_id,
                            "events_emitted": evs.len(),
                            "overview": overview,
                        }),
                    )
                }
                Err(e) => api_error_response(e, &redactor),
            }
        }
        Err((code, msg)) => error_json(code, scrub_catalog_str(&redactor, &msg)),
    };
    let _ = req.respond(resp);
}

#[derive(Deserialize)]
struct PeopleRejectBody {
    #[serde(default)]
    path: Option<String>,
    asset_id: String,
    region_id: String,
    #[serde(default)]
    reason: Option<String>,
}

fn handle_people_reject(mut req: Request, state: &Arc<ServerState>) {
    let redactor = build_catalog_redactor(state, None, None);
    let resp = match read_json_body::<PeopleRejectBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(body) => {
            match run_catalog_mutation(state, body.path.as_deref(), |cat_state, clock, ms| {
                let aid = resolve_one_asset_id(cat_state, &body.asset_id)?;
                let rid = RegionId::parse(body.region_id.trim()).map_err(|e| e.to_string())?;
                let reason = match body
                    .reason
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("not-a-face")
                {
                    "not-a-face" | "not_a_face" => RejectReason::NotAFace,
                    "dismissed-auto" | "dismissed_auto" => RejectReason::DismissedAutoTag,
                    "ignored-cluster" | "ignored_cluster" => RejectReason::IgnoredCluster,
                    raw if raw.starts_with("wrong-person:") => {
                        let pid_str = raw.trim_start_matches("wrong-person:").trim();
                        let pid =
                            PersonId::parse(pid_str).map_err(|e| ApiErr::bad(e.to_string()))?;
                        RejectReason::WrongPerson(pid.as_str().to_owned())
                    }
                    other => {
                        return Err(ApiErr::bad(format!("unknown reject reason '{other}'")));
                    }
                };
                let ev = reject_region(cat_state, clock, ms, aid, rid, reason)
                    .map_err(ApiErr::from_catalog)?;
                Ok((vec![ev], ()))
            }) {
                Ok((cat_state, evs, ())) => {
                    let overview = people_overview_json(&cat_state);
                    broadcast_sse_event(
                        state,
                        BackendEvent::PeopleUpdated {
                            catalog_id: cat_state.catalog_id.clone(),
                            events_emitted: evs.len(),
                        },
                        &redactor,
                    );
                    json_response(
                        200,
                        &serde_json::json!({
                            "catalog_id": cat_state.catalog_id,
                            "events_emitted": evs.len(),
                            "overview": overview,
                        }),
                    )
                }
                Err(e) => api_error_response(e, &redactor),
            }
        }
        Err((code, msg)) => error_json(code, scrub_catalog_str(&redactor, &msg)),
    };
    let _ = req.respond(resp);
}

#[derive(Deserialize)]
struct PeopleNameClusterBody {
    #[serde(default)]
    path: Option<String>,
    cluster_id: String,
    person_id: String,
    display_name: String,
}

fn handle_people_name_cluster(mut req: Request, state: &Arc<ServerState>) {
    let redactor = build_catalog_redactor(state, None, None);
    let resp = match read_json_body::<PeopleNameClusterBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(body) => {
            match run_catalog_mutation(state, body.path.as_deref(), |cat_state, clock, ms| {
                let cid = mudroom_catalog::ClusterId::parse(body.cluster_id.trim())
                    .map_err(|e| e.to_string())?;
                let pid = PersonId::parse(body.person_id.trim()).map_err(|e| e.to_string())?;
                let ev = name_cluster(cat_state, clock, ms, cid, body.display_name, Some(pid))
                    .map_err(|e| e.to_string())?;
                Ok((vec![ev], ()))
            }) {
                Ok((cat_state, evs, ())) => {
                    let overview = people_overview_json(&cat_state);
                    broadcast_sse_event(
                        state,
                        BackendEvent::PeopleUpdated {
                            catalog_id: cat_state.catalog_id.clone(),
                            events_emitted: evs.len(),
                        },
                        &redactor,
                    );
                    json_response(
                        200,
                        &serde_json::json!({
                            "catalog_id": cat_state.catalog_id,
                            "events_emitted": evs.len(),
                            "overview": overview,
                        }),
                    )
                }
                Err(e) => api_error_response(e, &redactor),
            }
        }
        Err((code, msg)) => error_json(code, scrub_catalog_str(&redactor, &msg)),
    };
    let _ = req.respond(resp);
}

#[derive(Deserialize)]
struct PeopleDismissClusterBody {
    #[serde(default)]
    path: Option<String>,
    cluster_id: String,
}

fn handle_people_dismiss_cluster(mut req: Request, state: &Arc<ServerState>) {
    let redactor = build_catalog_redactor(state, None, None);
    let resp = match read_json_body::<PeopleDismissClusterBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(body) => {
            match run_catalog_mutation(state, body.path.as_deref(), |cat_state, clock, ms| {
                let cid = mudroom_catalog::ClusterId::parse(body.cluster_id.trim())
                    .map_err(|e| e.to_string())?;
                let ev =
                    dismiss_cluster(cat_state, clock, ms, cid, true).map_err(|e| e.to_string())?;
                Ok((vec![ev], ()))
            }) {
                Ok((cat_state, evs, ())) => {
                    let overview = people_overview_json(&cat_state);
                    broadcast_sse_event(
                        state,
                        BackendEvent::PeopleUpdated {
                            catalog_id: cat_state.catalog_id.clone(),
                            events_emitted: evs.len(),
                        },
                        &redactor,
                    );
                    json_response(
                        200,
                        &serde_json::json!({
                            "catalog_id": cat_state.catalog_id,
                            "events_emitted": evs.len(),
                            "overview": overview,
                        }),
                    )
                }
                Err(e) => api_error_response(e, &redactor),
            }
        }
        Err((code, msg)) => error_json(code, scrub_catalog_str(&redactor, &msg)),
    };
    let _ = req.respond(resp);
}

#[derive(Deserialize)]
struct PeopleMergeBody {
    #[serde(default)]
    path: Option<String>,
    source_person_id: String,
    target_person_id: String,
}

fn handle_people_merge(mut req: Request, state: &Arc<ServerState>) {
    let redactor = build_catalog_redactor(state, None, None);
    let resp = match read_json_body::<PeopleMergeBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(body) => {
            match run_catalog_mutation(state, body.path.as_deref(), |cat_state, clock, ms| {
                let src =
                    PersonId::parse(body.source_person_id.trim()).map_err(|e| e.to_string())?;
                let dst =
                    PersonId::parse(body.target_person_id.trim()).map_err(|e| e.to_string())?;
                let ev =
                    merge_persons(cat_state, clock, ms, src, dst).map_err(|e| e.to_string())?;
                Ok((vec![ev], ()))
            }) {
                Ok((cat_state, evs, ())) => {
                    let overview = people_overview_json(&cat_state);
                    broadcast_sse_event(
                        state,
                        BackendEvent::PeopleUpdated {
                            catalog_id: cat_state.catalog_id.clone(),
                            events_emitted: evs.len(),
                        },
                        &redactor,
                    );
                    json_response(
                        200,
                        &serde_json::json!({
                            "catalog_id": cat_state.catalog_id,
                            "events_emitted": evs.len(),
                            "overview": overview,
                        }),
                    )
                }
                Err(e) => api_error_response(e, &redactor),
            }
        }
        Err((code, msg)) => error_json(code, scrub_catalog_str(&redactor, &msg)),
    };
    let _ = req.respond(resp);
}

#[derive(Deserialize)]
struct PeopleRenameBody {
    #[serde(default)]
    path: Option<String>,
    person_id: String,
    display_name: String,
}

fn handle_people_rename(mut req: Request, state: &Arc<ServerState>) {
    let redactor = build_catalog_redactor(state, None, None);
    let resp = match read_json_body::<PeopleRenameBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(body) => {
            match run_catalog_mutation(state, body.path.as_deref(), |cat_state, clock, ms| {
                let display_name = body.display_name.trim();
                if display_name.is_empty() {
                    return Err(ApiErr::bad("display_name must not be empty"));
                }
                let pid = PersonId::parse(body.person_id.trim()).map_err(|e| e.to_string())?;
                let exists_in_catalog = cat_state.active_people().iter().any(|p| p.id == pid)
                    || summarize_people_and_clusters(cat_state)
                        .people
                        .iter()
                        .any(|p| p.person.id == pid);
                if !exists_in_catalog {
                    return Err(ApiErr::bad(format!("person '{}' not found", pid.as_str())));
                }
                let ev = mudroom_catalog::CatalogEvent::new(
                    clock.tick(ms),
                    mudroom_catalog::CatalogOp::UpsertPerson {
                        person_id: pid,
                        display_name: Some(display_name.to_owned()),
                        cover_region: None,
                        hidden: None,
                    },
                )
                .map_err(|e| e.to_string())?;
                cat_state.apply_event(&ev).map_err(|e| e.to_string())?;
                Ok((vec![ev], ()))
            }) {
                Ok((cat_state, evs, ())) => {
                    let overview = people_overview_json(&cat_state);
                    broadcast_sse_event(
                        state,
                        BackendEvent::PeopleUpdated {
                            catalog_id: cat_state.catalog_id.clone(),
                            events_emitted: evs.len(),
                        },
                        &redactor,
                    );
                    json_response(
                        200,
                        &serde_json::json!({
                            "catalog_id": cat_state.catalog_id,
                            "events_emitted": evs.len(),
                            "overview": overview,
                        }),
                    )
                }
                Err(e) => api_error_response(e, &redactor),
            }
        }
        Err((code, msg)) => error_json(code, scrub_catalog_str(&redactor, &msg)),
    };
    let _ = req.respond(resp);
}

#[derive(Deserialize)]
struct SplitRegionRef {
    asset_id: String,
    region_id: String,
}

#[derive(Deserialize)]
struct PeopleSplitBody {
    #[serde(default)]
    path: Option<String>,
    source_person_id: String,
    target_person_id: String,
    target_display_name: String,
    regions: Vec<SplitRegionRef>,
}

fn handle_people_split(mut req: Request, state: &Arc<ServerState>) {
    let redactor = build_catalog_redactor(state, None, None);
    let resp = match read_json_body::<PeopleSplitBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(body) => {
            match run_catalog_mutation(state, body.path.as_deref(), |cat_state, clock, ms| {
                let src =
                    PersonId::parse(body.source_person_id.trim()).map_err(|e| e.to_string())?;
                let dst =
                    PersonId::parse(body.target_person_id.trim()).map_err(|e| e.to_string())?;
                let mut splits = Vec::with_capacity(body.regions.len());
                for r in &body.regions {
                    let aid = resolve_one_asset_id(cat_state, &r.asset_id)?;
                    let rid = RegionId::parse(r.region_id.trim()).map_err(|e| e.to_string())?;
                    splits.push(RegionSplit {
                        asset_id: aid,
                        region_id: rid,
                        from_person_id: Some(src.clone()),
                    });
                }
                let ev = split_faces_to_person(
                    cat_state,
                    clock,
                    ms,
                    splits,
                    body.target_display_name,
                    Some(dst),
                )
                .map_err(|e| e.to_string())?;
                Ok((vec![ev], ()))
            }) {
                Ok((cat_state, evs, ())) => {
                    let overview = people_overview_json(&cat_state);
                    broadcast_sse_event(
                        state,
                        BackendEvent::PeopleUpdated {
                            catalog_id: cat_state.catalog_id.clone(),
                            events_emitted: evs.len(),
                        },
                        &redactor,
                    );
                    json_response(
                        200,
                        &serde_json::json!({
                            "catalog_id": cat_state.catalog_id,
                            "events_emitted": evs.len(),
                            "overview": overview,
                        }),
                    )
                }
                Err(e) => api_error_response(e, &redactor),
            }
        }
        Err((code, msg)) => error_json(code, scrub_catalog_str(&redactor, &msg)),
    };
    let _ = req.respond(resp);
}

fn handle_host_rpc(mut req: Request, state: &Arc<ServerState>) {
    let redactor = build_catalog_redactor(state, None, None);
    let resp = match read_json_body::<serde_json::Value>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(val) => {
            let is_mutating = matches!(
                val.get("method").and_then(serde_json::Value::as_str),
                Some(
                    "proposals.stage"
                        | "proposals.accept"
                        | "proposals.discard"
                        | "edit.undo_batch"
                        | "mud.workspace_docs_upsert"
                )
            );
            let _write_guard = is_mutating.then(|| {
                state
                    .catalog_write_lock
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
            });
            match crate::host_rpc::handle_json_rpc_value(&state.rpc_dispatcher, val) {
                Some(mut out) => {
                    if let Some(msg) = out
                        .get("error")
                        .and_then(|e| e.get("message"))
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned)
                    {
                        out["error"]["message"] =
                            serde_json::Value::String(scrub_catalog_str(&redactor, &msg));
                    }
                    json_response(200, &out)
                }
                None => Response::from_data(Vec::<u8>::new()).with_status_code(StatusCode(204)),
            }
        }
        Err((code, msg)) => json_response(
            code,
            &serde_json::json!({
                "jsonrpc": "2.0",
                "id": serde_json::Value::Null,
                "error": {
                    "code": -32700,
                    "message": scrub_catalog_str(&redactor, &msg),
                    "data": { "code": "INVALID_ARGUMENT" }
                }
            }),
        ),
    };
    let _ = req.respond(resp);
}

fn extract_proposal_id_segment(path: &str, suffix: &str) -> Option<String> {
    let rest = path.strip_prefix("/api/proposals/")?.strip_suffix(suffix)?;
    if rest.is_empty() || rest.contains('/') {
        return None;
    }
    Some(decode_url_segment(rest))
}

fn handle_proposals_list(req: Request, state: &Arc<ServerState>, raw_url: &str) {
    let params = parse_query_params(raw_url);
    let redactor = build_catalog_redactor(state, None, params.get("path").map(String::as_str));
    let resp = match open_active_library(state, params.get("path").map(String::as_str)) {
        Ok((_, lib)) => {
            let status_filter = params
                .get("status")
                .map(String::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            match lib.list_proposals(status_filter) {
                Ok(props) => {
                    let needs_diff = props
                        .iter()
                        .any(|p| matches!(p.status, mudroom_catalog::ProposalStatus::Staged));
                    let cat_state = if needs_diff {
                        match lib.load_state() {
                            Ok(s) => Some(s),
                            Err(e) => {
                                let _ = req.respond(api_error_response(
                                    ApiErr::from_catalog(e),
                                    &redactor,
                                ));
                                return;
                            }
                        }
                    } else {
                        None
                    };
                    let items: Vec<serde_json::Value> = props
                        .iter()
                        .map(|p| {
                            let counts = cat_state.as_ref().and_then(|st| {
                                if matches!(p.status, mudroom_catalog::ProposalStatus::Staged) {
                                    Some(mudroom_catalog::compute_proposal_diff(st, p).counts)
                                } else {
                                    None
                                }
                            });
                            serde_json::json!({
                                "proposal_id": p.proposal_id.as_str(),
                                "title": p.title,
                                "status": p.status.status_kind(),
                                "status_detail": p.status,
                                "op_count": p.ops.len(),
                                "created_at_ms": p.created_wall_ms,
                                "source": p.source,
                                "notes": p.notes,
                                "counts": counts,
                            })
                        })
                        .collect();
                    json_response(200, &serde_json::json!({ "proposals": items }))
                }
                Err(e) => api_error_response(ApiErr::from_catalog(e), &redactor),
            }
        }
        Err(e) => error_json(400, scrub_catalog_str(&redactor, &e)),
    };
    let _ = req.respond(resp);
}

#[derive(Deserialize)]
struct StageProposalHttpBody {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    proposal_id: Option<String>,
    title: String,
    ops: Vec<serde_json::Value>,
    #[serde(default)]
    source_workflow: Option<String>,
    #[serde(default)]
    source: Option<mudroom_catalog::ProposalSource>,
    #[serde(default)]
    notes: Vec<String>,
}

fn handle_proposals_stage(mut req: Request, state: &Arc<ServerState>) {
    let redactor = build_catalog_redactor(state, None, None);
    let resp = match read_json_body::<StageProposalHttpBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(body) => {
            if body.title.trim().is_empty() || body.ops.is_empty() {
                error_json(400, "proposal title and ops must not be empty")
            } else {
                let res = (|| -> std::result::Result<serde_json::Value, ApiErr> {
                    let (_, lib) =
                        open_active_library(state, body.path.as_deref()).map_err(ApiErr::bad)?;
                    let ops = crate::host_rpc::parse_proposal_ops_json(&body.ops)
                        .map_err(|e| ApiErr::bad(e.message))?;
                    let actor_id = lib
                        .actor_id()
                        .unwrap_or_else(|_| ActorId::parse("web-api").expect("static actor"));
                    let now_ms = now_utc_ms();
                    let pid = match body
                        .proposal_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        Some(raw) => {
                            mudroom_catalog::ProposalId::parse(raw).map_err(ApiErr::from_catalog)?
                        }
                        None => {
                            static PROPOSAL_STAGE_SEQ: std::sync::atomic::AtomicU64 =
                                std::sync::atomic::AtomicU64::new(1);
                            let seq = PROPOSAL_STAGE_SEQ
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            mudroom_catalog::ProposalId::generate(
                                &actor_id,
                                now_ms,
                                &format!("{}:{}:{}", body.title, now_ms, seq),
                            )
                        }
                    };
                    let digest = mudroom_catalog::hash_blake3_hex(
                        serde_json::to_string(&body.ops)
                            .unwrap_or_default()
                            .as_bytes(),
                    );
                    let source = if let Some(s) = body.source {
                        s
                    } else if let Some(wf) = body
                        .source_workflow
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        mudroom_catalog::ProposalSource::SavedWorkflow {
                            workflow_id: wf.to_owned(),
                            params_json: "{}".to_owned(),
                            script_blake3: digest,
                        }
                    } else {
                        mudroom_catalog::ProposalSource::CliScript {
                            path_hint: "http_api".to_owned(),
                            script_blake3: digest,
                        }
                    };
                    let staged = mudroom_catalog::StagedProposal {
                        proposal_id: pid,
                        title: body.title,
                        actor_id,
                        created_wall_ms: now_ms,
                        status: mudroom_catalog::ProposalStatus::Staged,
                        source,
                        ops,
                        base_revs: BTreeMap::new(),
                        notes: body.notes,
                    };
                    let saved = lib.stage_proposal(staged).map_err(ApiErr::from_catalog)?;
                    let cat_state = lib.load_state().map_err(ApiErr::from_catalog)?;
                    let diff = mudroom_catalog::compute_proposal_diff(&cat_state, &saved);
                    let summary = crate::host_rpc::proposal_summary_from_staged(&saved);
                    broadcast_raw_sse_json(
                        state,
                        &serde_json::json!({
                            "ProposalStaged": {
                                "proposal_id": saved.proposal_id.as_str(),
                                "title": saved.title,
                                "op_count": saved.ops.len(),
                            }
                        }),
                        &redactor,
                    );
                    Ok(serde_json::json!({
                        "proposal": saved,
                        "summary": summary,
                        "counts": diff.counts,
                    }))
                })();
                match res {
                    Ok(v) => json_response(200, &v),
                    Err(e) => api_error_response(e, &redactor),
                }
            }
        }
        Err((code, msg)) => error_json(code, scrub_catalog_str(&redactor, &msg)),
    };
    let _ = req.respond(resp);
}

fn resolve_proposal_workflow_meta(
    lib_path: &Path,
    lib: &LibraryStore,
    source: &mudroom_catalog::ProposalSource,
) -> serde_json::Value {
    let trust = crate::ai_workflows::load_trust_store(Some(lib_path)).ok();
    match source {
        mudroom_catalog::ProposalSource::SavedWorkflow {
            workflow_id,
            params_json,
            script_blake3,
        } => {
            if let Ok((bundle, saved, is_builtin)) =
                crate::ai_workflows::resolve_workflow_by_id(workflow_id, Some(lib))
            {
                serde_json::json!({
                    "id": bundle.id,
                    "title": bundle.title,
                    "description": bundle.description,
                    "source": bundle.source,
                    "source_blake3": bundle.source_blake3,
                    "params_json": params_json,
                    "script_blake3": script_blake3,
                    "trusted": trust.as_ref().is_some_and(|t| t.is_trusted(&bundle)),
                    "saved": saved,
                    "is_builtin": is_builtin,
                })
            } else {
                serde_json::json!({
                    "id": workflow_id,
                    "params_json": params_json,
                    "script_blake3": script_blake3,
                })
            }
        }
        mudroom_catalog::ProposalSource::AdHocPrompt {
            prompt,
            model,
            script_blake3,
        } => serde_json::json!({
            "kind": "ad_hoc_prompt",
            "prompt": prompt,
            "model": model,
            "script_blake3": script_blake3,
        }),
        mudroom_catalog::ProposalSource::CliScript {
            path_hint,
            script_blake3,
        } => {
            if let Some(ref trust_store) = trust
                && let Ok(list) =
                    crate::ai_workflows::list_workflows_with_library(Some(lib), trust_store)
                && let Some(matched) = list
                    .into_iter()
                    .find(|w| w.source_blake3 == *script_blake3 || w.id == *path_hint)
            {
                serde_json::json!({
                    "id": matched.id,
                    "title": matched.title,
                    "description": matched.description,
                    "source": matched.source,
                    "source_blake3": matched.source_blake3,
                    "trusted": matched.trusted,
                    "saved": matched.saved,
                    "is_builtin": matched.is_builtin,
                })
            } else {
                serde_json::json!({
                    "kind": "cli_script",
                    "path_hint": path_hint,
                    "script_blake3": script_blake3,
                })
            }
        }
    }
}

fn handle_proposal_get(req: Request, state: &Arc<ServerState>, path: &str, raw_url: &str) {
    let params = parse_query_params(raw_url);
    let redactor = build_catalog_redactor(state, None, params.get("path").map(String::as_str));
    let Some(raw_id) = extract_proposal_id_segment(path, "") else {
        let _ = req.respond(error_json(400, "invalid proposal id path"));
        return;
    };
    let resp = match (
        mudroom_catalog::ProposalId::parse(raw_id.trim()),
        open_active_library(state, params.get("path").map(String::as_str)),
    ) {
        (Ok(pid), Ok((lib_path, lib))) => match (lib.get_proposal(&pid), lib.diff_proposal(&pid)) {
            (Ok(Some(prop)), Ok(diff)) => {
                let workflow = resolve_proposal_workflow_meta(&lib_path, &lib, &prop.source);
                json_response(
                    200,
                    &serde_json::json!({
                        "proposal": prop,
                        "diff": diff,
                        "source": prop.source,
                        "workflow": workflow,
                    }),
                )
            }
            (Ok(None), _) => error_json(404, format!("proposal '{pid}' not found")),
            (Err(e), _) | (_, Err(e)) => api_error_response(ApiErr::from_catalog(e), &redactor),
        },
        (Err(e), _) => error_json(400, scrub_catalog_str(&redactor, &e.to_string())),
        (_, Err(e)) => error_json(400, scrub_catalog_str(&redactor, &e)),
    };
    let _ = req.respond(resp);
}

fn handle_proposal_diff(req: Request, state: &Arc<ServerState>, path: &str, raw_url: &str) {
    let params = parse_query_params(raw_url);
    let redactor = build_catalog_redactor(state, None, params.get("path").map(String::as_str));
    let Some(raw_id) = extract_proposal_id_segment(path, "/diff") else {
        let _ = req.respond(error_json(400, "invalid proposal id path"));
        return;
    };
    let resp = match (
        mudroom_catalog::ProposalId::parse(raw_id.trim()),
        open_active_library(state, params.get("path").map(String::as_str)),
    ) {
        (Ok(pid), Ok((lib_path, lib))) => match (lib.get_proposal(&pid), lib.diff_proposal(&pid)) {
            (Ok(Some(prop)), Ok(diff)) => match serde_json::to_value(&diff) {
                Ok(mut out) => {
                    if let Some(obj) = out.as_object_mut() {
                        obj.insert(
                            "source".to_string(),
                            serde_json::to_value(&prop.source).unwrap_or(serde_json::Value::Null),
                        );
                        obj.insert(
                            "workflow".to_string(),
                            resolve_proposal_workflow_meta(&lib_path, &lib, &prop.source),
                        );
                    }
                    json_response(200, &out)
                }
                Err(e) => error_json(500, format!("serialize proposal diff: {e}")),
            },
            (Ok(None), _) => error_json(404, format!("proposal '{pid}' not found")),
            (Err(e), _) | (_, Err(e)) => api_error_response(ApiErr::from_catalog(e), &redactor),
        },
        (Err(e), _) => error_json(400, scrub_catalog_str(&redactor, &e.to_string())),
        (_, Err(e)) => error_json(400, scrub_catalog_str(&redactor, &e)),
    };
    let _ = req.respond(resp);
}

#[derive(Deserialize, Default)]
struct AcceptProposalHttpBody {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    conflict_policy: Option<String>,
    #[serde(default)]
    overrides: Option<BTreeMap<String, String>>,
}

fn handle_proposal_accept(mut req: Request, state: &Arc<ServerState>, path: &str) {
    let redactor = build_catalog_redactor(state, None, None);
    let Some(raw_id) = extract_proposal_id_segment(path, "/accept") else {
        let _ = req.respond(error_json(400, "invalid proposal accept path"));
        return;
    };
    let resp = match read_optional_json_body::<AcceptProposalHttpBody>(
        &mut req,
        MAX_JSON_BODY_BYTES,
    ) {
        Ok(body) => {
            let _write_guard = state
                .catalog_write_lock
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            struct AcceptProposalParsed {
                pid: mudroom_catalog::ProposalId,
                policy: ConflictPolicy,
                overrides: BTreeMap<
                    mudroom_catalog::TargetRegisterKey,
                    mudroom_catalog::ProposalConflictOverride,
                >,
                lib_path: PathBuf,
                lib: LibraryStore,
            }
            let parsed = (|| -> std::result::Result<AcceptProposalParsed, ApiErr> {
                let pid = mudroom_catalog::ProposalId::parse(raw_id.trim())
                    .map_err(ApiErr::from_catalog)?;
                let policy = match body
                    .conflict_policy
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("abort")
                    .to_ascii_lowercase()
                    .as_str()
                {
                    "abort" => ConflictPolicy::Abort,
                    "skip" => ConflictPolicy::Skip,
                    "force" => ConflictPolicy::Force,
                    other => {
                        return Err(ApiErr::bad(format!(
                            "unknown conflict_policy '{other}' (expected abort|skip|force)"
                        )));
                    }
                };
                let mut overrides = BTreeMap::new();
                if let Some(raw_map) = body.overrides {
                    for (raw_k, raw_v) in raw_map {
                        let tk = mudroom_catalog::TargetRegisterKey::parse(&raw_k)
                            .map_err(ApiErr::from_catalog)?;
                        let ov = match raw_v.trim().to_ascii_lowercase().as_str() {
                            "keep_mine" | "keep-mine" => {
                                mudroom_catalog::ProposalConflictOverride::KeepMine
                            }
                            "take_proposal" | "take-proposal" => {
                                mudroom_catalog::ProposalConflictOverride::TakeProposal
                            }
                            other => {
                                return Err(ApiErr::bad(format!(
                                    "unknown override action '{other}' (expected keep_mine|take_proposal)"
                                )));
                            }
                        };
                        overrides.insert(tk, ov);
                    }
                }
                let (lib_path, lib) =
                    open_active_library(state, body.path.as_deref()).map_err(ApiErr::bad)?;
                Ok(AcceptProposalParsed {
                    pid,
                    policy,
                    overrides,
                    lib_path,
                    lib,
                })
            })();
            match parsed {
                Ok(AcceptProposalParsed {
                    pid,
                    policy,
                    overrides,
                    lib_path,
                    lib,
                }) => match lib.accept_proposal(&pid, policy, &overrides) {
                    Ok(rep) => {
                        refresh_catalog_from_library(state, &lib_path, &lib);
                        let catalog_id = lib.catalog_id().unwrap_or_default();
                        broadcast_raw_sse_json(
                            state,
                            &serde_json::json!({
                                "ProposalApplied": {
                                    "proposal_id": rep.proposal_id.as_str(),
                                    "batch_id": rep.batch_id.as_str(),
                                    "catalog_id": catalog_id,
                                    "applied_ops": rep.applied_ops,
                                }
                            }),
                            &redactor,
                        );
                        broadcast_sse_event(
                            state,
                            BackendEvent::CatalogMutated {
                                catalog_id,
                                batch_id: Some(rep.batch_id.to_string()),
                                events_emitted: rep.applied_ops,
                            },
                            &redactor,
                        );
                        json_response(200, &rep)
                    }
                    Err(CatalogError::Conflict(msg)) => {
                        let diff_opt = lib.diff_proposal(&pid).ok();
                        let conflicting_keys: Vec<String> = diff_opt
                            .as_ref()
                            .map(|d| {
                                d.entries
                                    .iter()
                                    .filter(|e| e.conflict.is_some())
                                    .map(|e| e.target_key.canonical_string())
                                    .collect()
                            })
                            .unwrap_or_default();
                        let clean = scrub_catalog_str(&redactor, &msg);
                        json_response(
                            409,
                            &serde_json::json!({
                                "error": clean,
                                "code": "conflict",
                                "conflicting_keys": conflicting_keys,
                                "diff": diff_opt,
                            }),
                        )
                    }
                    Err(e) => api_error_response(ApiErr::from_catalog(e), &redactor),
                },
                Err(e) => api_error_response(e, &redactor),
            }
        }
        Err((code, msg)) => error_json(code, scrub_catalog_str(&redactor, &msg)),
    };
    let _ = req.respond(resp);
}

#[derive(Deserialize, Default)]
struct DiscardProposalHttpBody {
    #[serde(default)]
    path: Option<String>,
}

fn handle_proposal_discard(mut req: Request, state: &Arc<ServerState>, path: &str) {
    let redactor = build_catalog_redactor(state, None, None);
    let Some(raw_id) = extract_proposal_id_segment(path, "/discard") else {
        let _ = req.respond(error_json(400, "invalid proposal discard path"));
        return;
    };
    let resp =
        match read_optional_json_body::<DiscardProposalHttpBody>(&mut req, MAX_JSON_BODY_BYTES) {
            Ok(body) => {
                let _write_guard = state
                    .catalog_write_lock
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                match (
                    mudroom_catalog::ProposalId::parse(raw_id.trim()),
                    open_active_library(state, body.path.as_deref()),
                ) {
                    (Ok(pid), Ok((_, lib))) => match lib.discard_proposal(&pid) {
                        Ok(prop) => {
                            let summary = crate::host_rpc::proposal_summary_from_staged(&prop);
                            broadcast_raw_sse_json(
                                state,
                                &serde_json::json!({
                                    "ProposalDiscarded": {
                                        "proposal_id": prop.proposal_id.as_str(),
                                    }
                                }),
                                &redactor,
                            );
                            json_response(
                                200,
                                &serde_json::json!({
                                    "proposal": prop,
                                    "summary": summary,
                                }),
                            )
                        }
                        Err(e) => api_error_response(ApiErr::from_catalog(e), &redactor),
                    },
                    (Err(e), _) => error_json(400, scrub_catalog_str(&redactor, &e.to_string())),
                    (_, Err(e)) => error_json(400, scrub_catalog_str(&redactor, &e)),
                }
            }
            Err((code, msg)) => error_json(code, scrub_catalog_str(&redactor, &msg)),
        };
    let _ = req.respond(resp);
}

#[derive(Debug)]
struct PendingOracleState {
    call_id: String,
    output_schema: serde_json::Value,
    response: Option<mudroom_ai::HumanEscalationResponse>,
}

pub(crate) struct AgentRunHandle {
    pub(crate) cancel: Arc<std::sync::atomic::AtomicBool>,
    oracle_wait: std::sync::Mutex<Option<PendingOracleState>>,
    oracle_cv: std::sync::Condvar,
}

impl AgentRunHandle {
    fn new() -> Self {
        Self {
            cancel: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            oracle_wait: std::sync::Mutex::new(None),
            oracle_cv: std::sync::Condvar::new(),
        }
    }
}

struct WebUiOracleHandler {
    run_id: String,
    handle: Arc<AgentRunHandle>,
    state: Arc<ServerState>,
    redactor: Redactor,
    next_call_seq: std::sync::atomic::AtomicU64,
}

impl mudroom_ai::HumanPromptHandler for WebUiOracleHandler {
    fn prompt_human(
        &self,
        request: mudroom_ai::HumanEscalationRequest,
    ) -> std::result::Result<mudroom_ai::HumanEscalationResponse, mudroom_ai::AskError> {
        if self
            .handle
            .cancel
            .load(std::sync::atomic::Ordering::Relaxed)
            || self
                .state
                .shutdown
                .load(std::sync::atomic::Ordering::Acquire)
        {
            return Err(mudroom_ai::AskError::Cancelled(
                "agent run cancelled".to_string(),
            ));
        }
        let seq = self
            .next_call_seq
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let call_id = format!("call_{seq:04}");
        {
            let mut guard = self
                .handle
                .oracle_wait
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *guard = Some(PendingOracleState {
                call_id: call_id.clone(),
                output_schema: request.output_schema.clone(),
                response: None,
            });
        }
        broadcast_raw_sse_json(
            &self.state,
            &serde_json::json!({
                "OracleEscalation": {
                    "run_id": self.run_id,
                    "call_id": call_id,
                    "prompt": request.prompt,
                    "output_schema": request.output_schema,
                    "media_blake3s": request.media_blake3s,
                }
            }),
            &self.redactor,
        );

        let mut guard = self
            .handle
            .oracle_wait
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            if self
                .handle
                .cancel
                .load(std::sync::atomic::Ordering::Relaxed)
                || self
                    .state
                    .shutdown
                    .load(std::sync::atomic::Ordering::Acquire)
            {
                *guard = None;
                return Ok(mudroom_ai::HumanEscalationResponse::Cancelled);
            }
            if let Some(ref st) = *guard
                && let Some(resp) = st.response.clone()
            {
                *guard = None;
                return Ok(resp);
            }
            let (next_guard, _) = self
                .handle
                .oracle_cv
                .wait_timeout(guard, std::time::Duration::from_millis(200))
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard = next_guard;
        }
    }
}

fn parse_capability_level_str(
    raw: Option<&str>,
) -> std::result::Result<mudroom_api::generated::CapabilityLevel, ApiErr> {
    match raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("stage_only")
        .to_ascii_lowercase()
        .as_str()
    {
        "read_only" | "read-only" => Ok(mudroom_api::generated::CapabilityLevel::ReadOnly),
        "stage_only" | "stage-only" => Ok(mudroom_api::generated::CapabilityLevel::StageOnly),
        "commit_with_undo" | "commit-with-undo" | "commit" => {
            Ok(mudroom_api::generated::CapabilityLevel::CommitWithUndo)
        }
        other => Err(ApiErr::bad(format!("unknown capability '{other}'"))),
    }
}

fn handle_agent_workflows_list(req: Request, state: &Arc<ServerState>, raw_url: &str) {
    let params = parse_query_params(raw_url);
    let redactor = build_catalog_redactor(state, None, params.get("path").map(String::as_str));
    let opened = open_active_library(state, params.get("path").map(String::as_str)).ok();
    let lib_path_opt = opened.as_ref().map(|(p, _)| p.as_path());
    let lib_opt = opened.as_ref().map(|(_, l)| l);
    let trust = match crate::ai_workflows::load_trust_store(lib_path_opt) {
        Ok(t) => t,
        Err(e) => {
            let _ = req.respond(api_error_response(ApiErr::from_anyhow(e), &redactor));
            return;
        }
    };
    match crate::ai_workflows::list_workflows_with_library(lib_opt, &trust) {
        Ok(workflows) => {
            let _ = req.respond(json_response(
                200,
                &serde_json::json!({ "workflows": workflows }),
            ));
        }
        Err(e) => {
            let _ = req.respond(api_error_response(ApiErr::from_anyhow(e), &redactor));
        }
    }
}

#[derive(Deserialize)]
struct SaveWorkflowHttpBody {
    #[serde(default)]
    path: Option<String>,
    id: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    description: Option<String>,
    source: String,
    #[serde(default)]
    capability: Option<String>,
    #[serde(default)]
    trust: Option<bool>,
}

fn handle_agent_workflow_save(mut req: Request, state: &Arc<ServerState>) {
    let redactor = build_catalog_redactor(state, None, None);
    let resp = match read_json_body::<SaveWorkflowHttpBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(body) => {
            let _write_guard = state
                .catalog_write_lock
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let res = (|| -> std::result::Result<serde_json::Value, ApiErr> {
                let (lib_path, _lib) =
                    open_active_library(state, body.path.as_deref()).map_err(ApiErr::bad)?;
                state
                    .rpc_dispatcher
                    .set_default_library_path(Some(lib_path.clone()));
                let cap = parse_capability_level_str(body.capability.as_deref())?;
                let host = mudroom_ai::AgentHostClient::new(
                    Arc::new(crate::host_rpc::ArcHostTransport(Arc::clone(
                        &state.rpc_dispatcher,
                    ))),
                    mudroom_api::generated::CapabilityLevel::StageOnly,
                );
                let pin_trust = body.trust.unwrap_or(false);
                let trimmed_id = body.id.trim();
                let resolved_title = body
                    .title
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(trimmed_id);
                let resolved_desc = body.description.as_deref().map(str::trim).unwrap_or("");
                let bundle_in = mudroom_ai::WorkflowBundle::new(
                    trimmed_id,
                    resolved_title,
                    resolved_desc,
                    &body.source,
                )
                .with_capability(cap);
                let is_builtin = mudroom_ai::builtin_workflows()
                    .iter()
                    .any(|b| b.id == trimmed_id);
                let (bundle, trust) = crate::ai_workflows::save_workflow_doc_and_trust(
                    Some(&lib_path),
                    &host,
                    bundle_in,
                    pin_trust,
                )
                .map_err(ApiErr::from_anyhow)?;
                let info = crate::ai_workflows::bundle_to_info(&bundle, &trust, true, is_builtin);
                Ok(serde_json::json!({ "workflow": info }))
            })();
            match res {
                Ok(v) => json_response(200, &v),
                Err(e) => api_error_response(e, &redactor),
            }
        }
        Err((code, msg)) => error_json(code, scrub_catalog_str(&redactor, &msg)),
    };
    let _ = req.respond(resp);
}

#[derive(Deserialize, Default)]
struct AgentRunHttpBody {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    workflow_id: Option<String>,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    params: Option<serde_json::Value>,
    #[serde(default)]
    capability: Option<String>,
    #[serde(default)]
    max_oracle_calls: Option<usize>,
    #[serde(default)]
    oracle: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    replay: Option<serde_json::Value>,
}

struct LockedAgentHostTransport {
    dispatcher: Arc<crate::host_rpc::MudHostDispatcher>,
    state: Arc<ServerState>,
}

impl mudroom_api::generated::HostTransport for LockedAgentHostTransport {
    fn call(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> std::result::Result<serde_json::Value, mudroom_api::generated::HostRpcError> {
        let is_mutating = matches!(
            method,
            "proposals.stage"
                | "proposals.accept"
                | "proposals.discard"
                | "edit.undo_batch"
                | "mud.workspace_docs_upsert"
        );
        let _write_guard = is_mutating.then(|| {
            self.state
                .catalog_write_lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        });
        mudroom_api::generated::dispatch_host_rpc(&*self.dispatcher, method, params)
    }
}

struct AgentRunCleanupGuard {
    state: Arc<ServerState>,
    run_id: String,
}

impl Drop for AgentRunCleanupGuard {
    fn drop(&mut self) {
        let mut runs = self
            .state
            .agent_runs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        runs.remove(&self.run_id);
    }
}

fn handle_agent_run(mut req: Request, state: &Arc<ServerState>) {
    let redactor = build_catalog_redactor(state, None, None);
    let resp = match read_json_body::<AgentRunHttpBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(body) => {
            let res = (|| -> std::result::Result<serde_json::Value, ApiErr> {
                let (lib_path, lib) =
                    open_active_library(state, body.path.as_deref()).map_err(ApiErr::bad)?;
                state
                    .rpc_dispatcher
                    .set_default_library_path(Some(lib_path.clone()));
                let requested_cap = parse_capability_level_str(body.capability.as_deref())?;
                let trust = crate::ai_workflows::load_trust_store(Some(&lib_path))
                    .map_err(ApiErr::from_anyhow)?;
                let max_oracle_calls = body.max_oracle_calls.unwrap_or(16).clamp(1, 128);

                enum RunTarget {
                    Bundle(
                        Box<mudroom_ai::WorkflowBundle>,
                        mudroom_api::generated::CapabilityLevel,
                    ),
                    Inline(String),
                }

                let (workflow_id, target, effective_cap) = if let Some(wf_id) = body
                    .workflow_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let (mut bundle, _, _) =
                        crate::ai_workflows::resolve_workflow_by_id(wf_id, Some(&lib))
                            .map_err(ApiErr::from_anyhow)?;
                    if let Some(inline_src) = body
                        .source
                        .as_deref()
                        .filter(|s| !s.trim().is_empty() && *s != bundle.source)
                    {
                        if requested_cap == mudroom_api::generated::CapabilityLevel::CommitWithUndo
                        {
                            return Err(ApiErr::forbidden(
                                "unsaved inline source edits cannot use commit_with_undo; Save & Re-Run first",
                            ));
                        }
                        bundle = mudroom_ai::WorkflowBundle::new(
                            &bundle.id,
                            &bundle.title,
                            &bundle.description,
                            inline_src,
                        );
                    }
                    let eff = trust
                        .resolve_effective_capability(
                            &bundle,
                            Some(requested_cap),
                            requested_cap
                                == mudroom_api::generated::CapabilityLevel::CommitWithUndo,
                        )
                        .map_err(|e| match e {
                            mudroom_ai::WorkflowError::UntrustedWorkflow { .. } => {
                                ApiErr::forbidden(e.to_string())
                            }
                            other => ApiErr::bad(other.to_string()),
                        })?;
                    (
                        bundle.id.clone(),
                        RunTarget::Bundle(Box::new(bundle), eff),
                        eff,
                    )
                } else if let Some(src) = body.source.as_deref().filter(|s| !s.trim().is_empty()) {
                    if requested_cap == mudroom_api::generated::CapabilityLevel::CommitWithUndo {
                        return Err(ApiErr::forbidden(
                            "ad-hoc inline source cannot use commit_with_undo",
                        ));
                    }
                    let cap = if requested_cap == mudroom_api::generated::CapabilityLevel::ReadOnly
                    {
                        mudroom_api::generated::CapabilityLevel::ReadOnly
                    } else {
                        mudroom_api::generated::CapabilityLevel::StageOnly
                    };
                    (
                        "ad-hoc".to_string(),
                        RunTarget::Inline(src.to_string()),
                        cap,
                    )
                } else {
                    return Err(ApiErr::bad("workflow_id or source is required"));
                };

                let mut per_run_dispatcher = crate::host_rpc::MudHostDispatcher::new(
                    Some(lib_path.clone()),
                    state.rpc_dispatcher.config_snapshot(),
                    effective_cap,
                );
                if let Some(cb) = state.rpc_dispatcher.event_callback_clone() {
                    per_run_dispatcher = per_run_dispatcher.with_event_callback(cb);
                }
                let per_run_dispatcher = Arc::new(per_run_dispatcher);
                let media_resolver: Arc<dyn mudroom_ai::MediaResolver> =
                    Arc::clone(&per_run_dispatcher) as Arc<dyn mudroom_ai::MediaResolver>;

                // Validate oracle/replay configuration BEFORE inserting into state.agent_runs.
                enum OracleSelection {
                    Replay(Arc<dyn mudroom_ai::AskBackend>),
                    Vlm(Arc<dyn mudroom_ai::AskBackend>),
                    Human,
                }
                let oracle_sel = if let Some(ref replay_json) = body.replay {
                    let rb = mudroom_ai::ReplayMockBackend::from_replay_json(replay_json)
                        .map_err(|e| ApiErr::bad(e.to_string()))?;
                    OracleSelection::Replay(Arc::new(rb))
                } else {
                    match body
                        .oracle
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        None | Some("auto") => {
                            let vb = crate::ai_workflows::impromptu_backend_from_env(
                                body.model.as_deref(),
                                Some(media_resolver),
                            )
                            .map_err(ApiErr::from_anyhow)?;
                            if vb.is_configured() {
                                OracleSelection::Vlm(Arc::new(vb))
                            } else {
                                OracleSelection::Human
                            }
                        }
                        Some("human") => OracleSelection::Human,
                        Some("vlm") => {
                            let vb = crate::ai_workflows::impromptu_backend_from_env(
                                body.model.as_deref(),
                                Some(media_resolver),
                            )
                            .map_err(ApiErr::from_anyhow)?;
                            OracleSelection::Vlm(Arc::new(vb))
                        }
                        Some(other) => {
                            return Err(ApiErr::bad(format!(
                                "unknown oracle backend '{other}' (expected 'auto', 'vlm', or 'human')"
                            )));
                        }
                    }
                };

                static AGENT_RUN_SEQ: std::sync::atomic::AtomicU64 =
                    std::sync::atomic::AtomicU64::new(1);
                let seq = AGENT_RUN_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let run_id = format!("run_{seq:04}");
                let handle = Arc::new(AgentRunHandle::new());
                {
                    let mut runs = state
                        .agent_runs
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if runs.len() >= 64 {
                        return Err(ApiErr {
                            status: 429,
                            code: "too_many_runs",
                            message: "too many active agent runs (limit 64)".to_string(),
                        });
                    }
                    runs.insert(run_id.clone(), Arc::clone(&handle));
                }

                let host = mudroom_ai::AgentHostClient::new(
                    Arc::new(LockedAgentHostTransport {
                        dispatcher: per_run_dispatcher,
                        state: Arc::clone(state),
                    }),
                    effective_cap,
                );

                let backend: Arc<dyn mudroom_ai::AskBackend> = match oracle_sel {
                    OracleSelection::Replay(b) | OracleSelection::Vlm(b) => b,
                    OracleSelection::Human => Arc::new(mudroom_ai::HumanUiBackend::new(Arc::new(
                        WebUiOracleHandler {
                            run_id: run_id.clone(),
                            handle: Arc::clone(&handle),
                            state: Arc::clone(state),
                            redactor: redactor.clone(),
                            next_call_seq: std::sync::atomic::AtomicU64::new(1),
                        },
                    ))),
                };
                let ask_rt = Arc::new(mudroom_ai::AskRuntime::new(
                    backend,
                    mudroom_ai::AskConfig {
                        max_oracle_calls,
                        ..mudroom_ai::AskConfig::default()
                    },
                ));

                broadcast_raw_sse_json(
                    state,
                    &serde_json::json!({
                        "AgentRunStarted": {
                            "run_id": run_id,
                            "workflow_id": workflow_id,
                            "capability": effective_cap,
                            "max_oracle_calls": max_oracle_calls,
                        }
                    }),
                    &redactor,
                );

                let bg_state = Arc::clone(state);
                let bg_redactor = redactor.clone();
                let bg_run_id = run_id.clone();
                let bg_wf_id = workflow_id.clone();
                let bg_params = body.params;
                let bg_handle = Arc::clone(&handle);
                std::thread::spawn(move || {
                    let _cleanup = AgentRunCleanupGuard {
                        state: Arc::clone(&bg_state),
                        run_id: bg_run_id.clone(),
                    };
                    broadcast_raw_sse_json(
                        &bg_state,
                        &serde_json::json!({
                            "AgentProgress": {
                                "run_id": bg_run_id,
                                "workflow_id": bg_wf_id,
                                "stage": "running",
                            }
                        }),
                        &bg_redactor,
                    );
                    let js_cfg = mudroom_ai::JsRunConfig {
                        input: bg_params,
                        cancel: Some(Arc::clone(&bg_handle.cancel)),
                        ..mudroom_ai::JsRunConfig::default()
                    };
                    let exec_res = match target {
                        RunTarget::Bundle(bundle, eff) => mudroom_ai::run_workflow(
                            &host,
                            Some(ask_rt),
                            &trust,
                            bundle.as_ref(),
                            mudroom_ai::WorkflowRunConfig {
                                requested_capability: Some(eff),
                                require_commit_trust: eff
                                    == mudroom_api::generated::CapabilityLevel::CommitWithUndo,
                                js_config: js_cfg,
                            },
                        )
                        .map(|r| r.output)
                        .map_err(|e| e.to_string()),
                        RunTarget::Inline(src) => mudroom_ai::JsRunner::new(host, Some(ask_rt))
                            .run(&src, js_cfg)
                            .map_err(|e| e.to_string()),
                    };
                    match exec_res {
                        Ok(output) => {
                            let proposal_id = output
                                .value
                                .get("proposal")
                                .and_then(|p| p.get("proposal_id"))
                                .and_then(serde_json::Value::as_str)
                                .map(str::to_owned);
                            broadcast_raw_sse_json(
                                &bg_state,
                                &serde_json::json!({
                                    "AgentRunFinished": {
                                        "run_id": bg_run_id,
                                        "workflow_id": bg_wf_id,
                                        "ok": true,
                                        "proposal_id": proposal_id,
                                        "oracle_calls_used": output.oracle_calls_used,
                                        "active_ms": output.active_elapsed.as_millis(),
                                        "result": output.value,
                                    }
                                }),
                                &bg_redactor,
                            );
                        }
                        Err(err_msg) => {
                            broadcast_raw_sse_json(
                                &bg_state,
                                &serde_json::json!({
                                    "AgentRunFinished": {
                                        "run_id": bg_run_id,
                                        "workflow_id": bg_wf_id,
                                        "ok": false,
                                        "error": scrub_catalog_str(&bg_redactor, &err_msg),
                                    }
                                }),
                                &bg_redactor,
                            );
                        }
                    }
                });

                Ok(serde_json::json!({
                    "run_id": run_id,
                    "workflow_id": workflow_id,
                    "capability": effective_cap,
                    "max_oracle_calls": max_oracle_calls,
                }))
            })();
            match res {
                Ok(v) => json_response(200, &v),
                Err(e) => api_error_response(e, &redactor),
            }
        }
        Err((code, msg)) => error_json(code, scrub_catalog_str(&redactor, &msg)),
    };
    let _ = req.respond(resp);
}

#[derive(Deserialize, Default)]
struct OracleAnswerHttpBody {
    #[serde(default)]
    answer: Option<serde_json::Value>,
    #[serde(default)]
    abstain: bool,
    #[serde(default)]
    reason: Option<String>,
}

fn handle_agent_run_oracle(mut req: Request, state: &Arc<ServerState>, path: &str) {
    let redactor = build_catalog_redactor(state, None, None);
    let Some(rest) = path.strip_prefix("/api/runs/") else {
        let _ = req.respond(error_json(400, "invalid oracle path"));
        return;
    };
    let Some((raw_run, raw_call)) = rest.split_once("/oracle/") else {
        let _ = req.respond(error_json(400, "invalid oracle path"));
        return;
    };
    let run_id = decode_url_segment(raw_run);
    let call_id = decode_url_segment(raw_call);
    if run_id.is_empty() || run_id.contains('/') || call_id.is_empty() || call_id.contains('/') {
        let _ = req.respond(error_json(400, "invalid run_id or call_id"));
        return;
    }

    let resp = match read_optional_json_body::<OracleAnswerHttpBody>(&mut req, MAX_JSON_BODY_BYTES)
    {
        Ok(body) => {
            let handle = state
                .agent_runs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .get(&run_id)
                .cloned();
            let Some(handle) = handle else {
                let _ = req.respond(error_json(404, format!("agent run '{run_id}' not found")));
                return;
            };
            let mut guard = handle
                .oracle_wait
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let Some(ref mut pending) = *guard else {
                let _ = req.respond(error_json(409, "no active oracle prompt for run"));
                return;
            };
            if pending.call_id != call_id {
                let _ = req.respond(error_json(
                    409,
                    format!(
                        "oracle call mismatch (expected '{}', got '{call_id}')",
                        pending.call_id
                    ),
                ));
                return;
            }
            if body.abstain {
                pending.response = Some(mudroom_ai::HumanEscalationResponse::Abstain(
                    body.reason
                        .unwrap_or_else(|| "abstained by user in UI".to_string()),
                ));
                handle.oracle_cv.notify_all();
                json_response(200, &serde_json::json!({ "ok": true, "abstained": true }))
            } else {
                let answer = body.answer.unwrap_or(serde_json::Value::Null);
                if let Err(err) = mudroom_ai::validate_json_schema(&pending.output_schema, &answer)
                {
                    error_json(400, format!("invalid oracle answer: {err}"))
                } else {
                    pending.response = Some(mudroom_ai::HumanEscalationResponse::Answer(answer));
                    handle.oracle_cv.notify_all();
                    json_response(200, &serde_json::json!({ "ok": true, "abstained": false }))
                }
            }
        }
        Err((code, msg)) => error_json(code, scrub_catalog_str(&redactor, &msg)),
    };
    let _ = req.respond(resp);
}

fn handle_agent_run_cancel(req: Request, state: &Arc<ServerState>, path: &str) {
    let Some(raw_run) = path
        .strip_prefix("/api/runs/")
        .and_then(|rest| rest.strip_suffix("/cancel"))
    else {
        let _ = req.respond(error_json(400, "invalid cancel path"));
        return;
    };
    let run_id = decode_url_segment(raw_run);
    if run_id.is_empty() || run_id.contains('/') {
        let _ = req.respond(error_json(400, "invalid run_id"));
        return;
    }
    let handle = state
        .agent_runs
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&run_id)
        .cloned();
    let Some(handle) = handle else {
        let _ = req.respond(error_json(404, format!("agent run '{run_id}' not found")));
        return;
    };
    handle
        .cancel
        .store(true, std::sync::atomic::Ordering::Relaxed);
    handle.oracle_cv.notify_all();
    let _ = req.respond(json_response(
        200,
        &serde_json::json!({ "ok": true, "run_id": run_id, "cancelled": true }),
    ));
}

fn scrub_mudroom_config_for_response(redactor: &Redactor, mut cfg: MudroomConfig) -> MudroomConfig {
    for r in &mut cfg.library.repo_remotes {
        r.redacted_uri = scrub_catalog_str(redactor, &r.redacted_uri);
    }
    cfg
}

pub(crate) fn route_defaults_for_state(
    state: &ServerState,
    cfg: &MudroomConfig,
    redactor: &Redactor,
) -> RouteBuilderState {
    let mut route = RouteBuilderState::from_mudroom_config(cfg);
    if let Ok((_, lib)) = open_active_library(state, None)
        && let Ok(mut locs) = lib.list_locations()
    {
        for l in &mut locs {
            l.redacted_uri = scrub_catalog_str(redactor, &l.redacted_uri);
        }
        route = route.with_library_locations(&locs);
    }
    route
}

fn handle_settings_get(req: Request, state: &Arc<ServerState>) {
    let redactor = build_catalog_redactor(state, None, None);
    let cfg = scrub_mudroom_config_for_response(&redactor, active_config(state));
    let route_defaults = route_defaults_for_state(state, &cfg, &redactor);
    let cfg_path = state
        .config_path
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .as_ref()
        .map(|p| p.display().to_string());
    let source = state
        .config_source
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    let _ = req.respond(json_response(
        200,
        &serde_json::json!({
            "config": cfg,
            "config_path": cfg_path,
            "source": source,
            "route_defaults": route_defaults,
        }),
    ));
}

#[derive(Deserialize)]
struct SettingsPutBody {
    config: MudroomConfig,
    #[serde(default)]
    config_path: Option<String>,
}

fn write_config_atomically(path: &Path, content: &str) -> std::io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    use std::io::Write as _;
    tmp.write_all(content.as_bytes())?;
    tmp.as_file().sync_all()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(tmp.path(), fs::Permissions::from_mode(0o600))?;
    }
    tmp.persist(path).map_err(|e| e.error)?;
    Ok(())
}

fn handle_settings_put(mut req: Request, state: &Arc<ServerState>) {
    let redactor = build_catalog_redactor(state, None, None);
    let resp = match read_json_body::<SettingsPutBody>(&mut req, MAX_JSON_BODY_BYTES) {
        Ok(mut body) => {
            for r in &body.config.library.repo_remotes {
                if let Err(msg) = validate_no_inline_uri_secrets(&r.redacted_uri) {
                    let _ = req.respond(error_json(400, scrub_catalog_str(&redactor, &msg)));
                    return;
                }
                if let Some(ref ae) = r.auth_env
                    && let Err(e) = mudroom_core::validate_env_name(ae)
                {
                    let _ = req.respond(error_json(
                        400,
                        scrub_catalog_str(&redactor, &e.to_string()),
                    ));
                    return;
                }
            }
            if let Err(e) = body.config.validate() {
                let _ = req.respond(error_json(
                    400,
                    scrub_catalog_str(&redactor, &e.to_string()),
                ));
                return;
            }
            let target_path = if let Some(raw_cp) = body
                .config_path
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if state.allow_remote {
                    let _ = req.respond(api_error_response(
                        ApiErr::forbidden(
                            "overriding config_path is disabled when --allow-remote is enabled",
                        ),
                        &redactor,
                    ));
                    return;
                }
                Some(PathBuf::from(raw_cp))
            } else {
                state
                    .config_path
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone()
                    .or_else(|| {
                        std::env::var_os("XDG_CONFIG_HOME")
                            .filter(|s| !s.is_empty())
                            .map(|d| PathBuf::from(d).join("mudroom").join("config.toml"))
                            .or_else(|| {
                                std::env::var_os("HOME")
                                    .filter(|s| !s.is_empty())
                                    .map(|h| PathBuf::from(h).join(".config/mudroom/config.toml"))
                            })
                    })
            };
            let Some(path) = target_path else {
                let _ = req.respond(error_json(400, "cannot resolve target config.toml path"));
                return;
            };
            body.config = scrub_mudroom_config_for_response(&redactor, body.config);
            let toml_str = match toml::to_string_pretty(&body.config) {
                Ok(s) => s,
                Err(e) => {
                    let _ = req.respond(error_json(
                        400,
                        scrub_catalog_str(&redactor, &format!("serialize TOML failed: {e}")),
                    ));
                    return;
                }
            };
            if let Err(e) = write_config_atomically(&path, &toml_str) {
                let _ = req.respond(error_json(
                    400,
                    scrub_catalog_str(&redactor, &e.to_string()),
                ));
                return;
            }
            *state
                .mudroom_config
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = body.config.clone();
            *state
                .default_route
                .lock()
                .unwrap_or_else(|p| p.into_inner()) =
                RouteBuilderState::from_mudroom_config(&body.config);
            *state.config_path.lock().unwrap_or_else(|p| p.into_inner()) = Some(path.clone());
            *state
                .config_source
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = "saved".to_owned();
            let cfg_path_str = path.display().to_string();
            broadcast_sse_event(
                state,
                BackendEvent::SettingsUpdated {
                    config_path: Some(cfg_path_str.clone()),
                    saved: true,
                },
                &redactor,
            );
            json_response(
                200,
                &serde_json::json!({
                    "saved": true,
                    "config_path": cfg_path_str,
                    "config": body.config,
                }),
            )
        }
        Err((code, msg)) => error_json(code, scrub_catalog_str(&redactor, &msg)),
    };
    let _ = req.respond(resp);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, Ipv4Addr};

    use mudroom_catalog::LibraryInitOptions;
    use mudroom_ui_core::encode_rgba8_to_png_with_icc;
    use tempfile::TempDir;
    use ureq::Agent;

    use crate::ui::{WebServerConfig, WebUiServer};

    fn make_pwa_dir(root: &Path) -> PathBuf {
        let pwa = root.join("pwa-dist");
        fs::create_dir_all(&pwa).unwrap();
        fs::write(
            pwa.join("index.html"),
            "<!doctype html><html><body>Mudroom</body></html>",
        )
        .unwrap();
        fs::write(
            pwa.join("mudroom_ui.js"),
            "export default async function() {}",
        )
        .unwrap();
        fs::write(pwa.join("mudroom_ui_bg.wasm"), b"\0asm\x01\0\0\0").unwrap();
        pwa
    }

    fn make_agent() -> Agent {
        Agent::config_builder()
            .http_status_as_error(false)
            .timeout_connect(Some(std::time::Duration::from_secs(5)))
            .timeout_per_read(Some(std::time::Duration::from_secs(10)))
            .build()
            .into()
    }

    fn start_test_server(
        pwa_dir: &Path,
        default_catalog: Option<String>,
        allow_remote: bool,
        auth_token: Option<Arc<str>>,
    ) -> (WebUiServer, String) {
        let srv = WebUiServer::start(WebServerConfig {
            bind: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
            allow_remote,
            pwa_dir: pwa_dir.to_path_buf(),
            mudroom_config: MudroomConfig::default(),
            config_path: None,
            config_source: "none".to_owned(),
            default_route: RouteBuilderState::default(),
            default_catalog,
            auth_token,
            auth_token_env: None,
        })
        .unwrap();
        let base_url = format!("http://{}", srv.addr());
        (srv, base_url)
    }

    fn read_json(mut resp: ureq::http::Response<ureq::Body>) -> (u16, serde_json::Value) {
        let code = resp.status().as_u16();
        let body = resp.body_mut().read_to_string().unwrap();
        let val = serde_json::from_str(&body)
            .unwrap_or_else(|e| panic!("invalid JSON ({e}) status={code}: {body}"));
        (code, val)
    }

    fn post_json(agent: &Agent, url: &str, body: serde_json::Value) -> (u16, serde_json::Value) {
        read_json(
            agent
                .post(url)
                .header("Content-Type", "application/json")
                .send(body.to_string())
                .unwrap(),
        )
    }

    fn put_json(agent: &Agent, url: &str, body: serde_json::Value) -> (u16, serde_json::Value) {
        read_json(
            agent
                .put(url)
                .header("Content-Type", "application/json")
                .send(body.to_string())
                .unwrap(),
        )
    }

    fn sample_p3_png(seed: u8) -> Vec<u8> {
        let mut p3_icc = vec![0u8; 160];
        p3_icc[0..4].copy_from_slice(&(160u32).to_be_bytes());
        p3_icc[36..40].copy_from_slice(b"acsp");
        p3_icc[128..138].copy_from_slice(b"Display P3");
        let mut rgba = vec![0u8; 48 * 32 * 4];
        for (idx, px) in rgba.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            px[0] = seed.wrapping_add((idx % 37) as u8);
            px[1] = 105u8.wrapping_sub(seed / 3);
            px[2] = 75u8.wrapping_add(seed / 2);
            px[3] = 255;
        }
        encode_rgba8_to_png_with_icc(48, 32, &rgba, true, Some(&p3_icc)).unwrap()
    }

    #[test]
    fn ui_api_library_locations_watchers_cull_cache_repo_workflow() {
        let tmp = TempDir::new().unwrap();
        let pwa = make_pwa_dir(tmp.path());
        let lib_path = tmp.path().join("lib.sqlite");
        let lib_other = tmp.path().join("other.sqlite");
        let lib_split = tmp.path().join("split.sqlite");
        let lib_migrated = tmp.path().join("migrated.sqlite");
        let lib_mirror = tmp.path().join("mirror.sqlite");
        let src_dir = tmp.path().join("card_src");
        let rebound_dir = tmp.path().join("rebound_src");
        let dst_dir = tmp.path().join("archive_dst");
        let extra_dir = tmp.path().join("extra_src");
        for d in [&src_dir, &rebound_dir, &dst_dir, &extra_dir] {
            fs::create_dir_all(d).unwrap();
        }
        let png_a = sample_p3_png(10);
        let png_b = sample_p3_png(120);
        let png_c = sample_p3_png(220);
        fs::write(src_dir.join("HERO_001.png"), &png_a).unwrap();
        fs::write(src_dir.join("SKIP_002.png"), &png_b).unwrap();
        fs::write(rebound_dir.join("HERO_001.png"), &png_a).unwrap();
        fs::write(rebound_dir.join("SKIP_002.png"), &png_b).unwrap();
        fs::write(extra_dir.join("EXTRA_003.png"), &png_c).unwrap();

        let other_store = LibraryStore::init(&lib_other, LibraryInitOptions::default()).unwrap();
        let mut other_state = other_store.load_state().unwrap();
        let other_actor = other_store.actor_id().unwrap();
        let (other_evs, _) = ingest_paths_into_state(
            &mut other_state,
            &other_actor,
            &[extra_dir.join("EXTRA_003.png")],
            &IngestOptions::default(),
        )
        .unwrap();
        other_store.append_events(&other_evs).unwrap();

        let _mirror_store = LibraryStore::init(
            &lib_mirror,
            LibraryInitOptions {
                catalog_id: Some("ui-api-test-cat".to_owned()),
                ..LibraryInitOptions::default()
            },
        )
        .unwrap();

        let (_srv, base) = start_test_server(&pwa, None, false, None);
        let agent = make_agent();

        // Capabilities + status before init
        let (code, caps) = read_json(
            agent
                .get(&format!("{base}/api/capabilities"))
                .call()
                .unwrap(),
        );
        assert_eq!(code, 200);
        assert_eq!(caps["platform"], "web");

        let (code, st) = read_json(
            agent
                .get(&format!(
                    "{base}/api/library/status?path={}",
                    lib_path.display()
                ))
                .call()
                .unwrap(),
        );
        assert_eq!(code, 200);
        assert_eq!(st["exists"], false);

        // Library init + open
        let (code, init_v) = post_json(
            &agent,
            &format!("{base}/api/library/init"),
            serde_json::json!({
                "path": lib_path.display().to_string(),
                "catalog_id": "ui-api-test-cat",
                "library_id": "ui-api-test-lib",
                "actor_id": "act-test-1",
            }),
        );
        assert_eq!(code, 200);
        assert_eq!(init_v["status"]["catalog_id"], "ui-api-test-cat");

        let (code, st) = read_json(
            agent
                .get(&format!("{base}/api/library/status"))
                .call()
                .unwrap(),
        );
        assert_eq!(code, 200);
        assert_eq!(st["exists"], true);

        let (code, open_v) = post_json(
            &agent,
            &format!("{base}/api/library/open"),
            serde_json::json!({ "path": lib_path.display().to_string() }),
        );
        assert_eq!(code, 200);
        assert_eq!(open_v["library_path"], lib_path.display().to_string());

        // Locations register (source_only, archive, cache_mirror, working_tree), list, probe, scan, rebind, delete
        let (code, reg_src) = post_json(
            &agent,
            &format!("{base}/api/library/locations/register"),
            serde_json::json!({
                "name": "card-a",
                "uri": format!("file://{}", src_dir.display()),
                "role": "source_only",
                "scan": true,
            }),
        );
        assert_eq!(code, 200);
        let src_loc_id = reg_src["location"]["id"].as_str().unwrap().to_owned();

        let (code, reg_dst) = post_json(
            &agent,
            &format!("{base}/api/library/locations/register"),
            serde_json::json!({
                "name": "archive-b",
                "uri": format!("file://{}", dst_dir.display()),
                "role": "archive",
                "scan": false,
            }),
        );
        assert_eq!(code, 200);
        let dst_loc_id = reg_dst["location"]["id"].as_str().unwrap().to_owned();

        let (code, reg_tmp) = post_json(
            &agent,
            &format!("{base}/api/library/locations/register"),
            serde_json::json!({
                "location_id": "loc-temp-explicit",
                "name": "temp-loc",
                "uri": format!("file://{}", extra_dir.display()),
                "role": "mirror",
                "scan": false,
            }),
        );
        assert_eq!(code, 200);
        let tmp_loc_id = reg_tmp["location"]["id"].as_str().unwrap().to_owned();

        let (code, locs) = read_json(
            agent
                .get(&format!("{base}/api/library/locations"))
                .call()
                .unwrap(),
        );
        assert_eq!(code, 200);
        assert_eq!(locs["locations"].as_array().unwrap().len(), 3);

        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/library/locations/probe"),
            serde_json::json!({ "location_id": src_loc_id }),
        );
        assert_eq!(code, 200);

        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/library/locations/scan"),
            serde_json::json!({ "location_id": src_loc_id }),
        );
        assert_eq!(code, 200);

        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/library/locations/rebind"),
            serde_json::json!({
                "from_prefix": format!("file://{}", src_dir.display()),
                "to_prefix": format!("file://{}", rebound_dir.display()),
                "dry_run": true,
            }),
        );
        assert_eq!(code, 200);

        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/library/locations/rebind"),
            serde_json::json!({
                "from_prefix": format!("file://{}", src_dir.display()),
                "to_prefix": format!("file://{}", rebound_dir.display()),
                "dry_run": false,
            }),
        );
        assert_eq!(code, 200);

        let (code, idx) = read_json(
            agent
                .get(&format!("{base}/api/io/index?location_id={src_loc_id}"))
                .call()
                .unwrap(),
        );
        assert_eq!(code, 200);
        assert!(!idx["files"].as_array().unwrap().is_empty());

        let (code, del_loc) = read_json(
            agent
                .delete(&format!("{base}/api/library/locations/{tmp_loc_id}"))
                .header("Content-Type", "application/json")
                .call()
                .unwrap(),
        );
        assert_eq!(code, 200);
        assert_eq!(del_loc["removed"], true);

        // Link suggestions list + resolve (expect 404 when empty/unknown)
        let (code, ls) = read_json(
            agent
                .get(&format!("{base}/api/library/link-suggestions"))
                .call()
                .unwrap(),
        );
        assert_eq!(code, 200);
        assert!(ls["suggestions"].is_array());
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/library/link-suggestions/nonexistent/confirm"),
            serde_json::json!({}),
        );
        assert!(code == 400 || code == 404);

        // Watchers CRUD + enable/disable/run-once + delete
        let (code, w_up) = post_json(
            &agent,
            &format!("{base}/api/io/watchers"),
            serde_json::json!({
                "name": "Watcher 1",
                "sources": [{ "location_id": src_loc_id }],
                "dest_location_ids": [dst_loc_id],
                "filter_mode": "cull_before_copy",
                "trigger": "on_mount",
                "template": "{stem}.{ext_lower}",
            }),
        );
        assert_eq!(code, 200);
        let wid = w_up["watcher"]["id"].as_str().unwrap().to_owned();

        let (code, wl) = read_json(
            agent
                .get(&format!("{base}/api/io/watchers"))
                .call()
                .unwrap(),
        );
        assert_eq!(code, 200);
        assert_eq!(wl["watchers"].as_array().unwrap().len(), 1);

        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/io/watchers/{wid}/disable"),
            serde_json::json!({}),
        );
        assert_eq!(code, 200);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/io/watchers/{wid}/enable"),
            serde_json::json!({}),
        );
        assert_eq!(code, 200);
        let (code, w_run) = post_json(
            &agent,
            &format!("{base}/api/io/watchers/{wid}/run-once"),
            serde_json::json!({}),
        );
        assert_eq!(code, 200);
        assert_eq!(w_run["queued_for_filter"].as_array().unwrap().len(), 2);

        // Cull sessions + decide + commit
        let sess_id = format!("source:file://{}", rebound_dir.display());
        let (code, cs) = read_json(
            agent
                .get(&format!(
                    "{base}/api/io/cull/sessions?source=file://{}",
                    rebound_dir.display()
                ))
                .call()
                .unwrap(),
        );
        assert_eq!(code, 200);
        assert!(!cs["sessions"].as_array().unwrap().is_empty());

        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/io/cull/decide"),
            serde_json::json!({
                "session_id": sess_id,
                "source_uri": format!("file://{}", rebound_dir.display()),
                "destinations": [format!("file://{}", dst_dir.display())],
                "decisions": [
                    { "key": "HERO_001.png", "flag": "pick", "rating": 5, "color_label": "green", "copy": true },
                    { "key": "SKIP_002.png", "flag": "reject", "rating": 1, "copy": false }
                ]
            }),
        );
        assert_eq!(code, 200);

        let (code, cc) = post_json(
            &agent,
            &format!("{base}/api/io/cull/commit"),
            serde_json::json!({
                "session_id": sess_id,
                "template": "{stem}.{ext_lower}",
            }),
        );
        assert_eq!(code, 200);
        assert_eq!(cc["committed_count"], 1);
        assert_eq!(cc["skipped_count"], 1);

        let (code, w_del) = read_json(
            agent
                .delete(&format!("{base}/api/io/watchers/{wid}"))
                .header("Content-Type", "application/json")
                .call()
                .unwrap(),
        );
        assert_eq!(code, 200);
        assert_eq!(w_del["removed"], true);

        // Cache status + prune (dry_run & execute)
        let (code, _) = read_json(
            agent
                .get(&format!("{base}/api/io/cache/status"))
                .call()
                .unwrap(),
        );
        assert_eq!(code, 200);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/io/cache/prune"),
            serde_json::json!({ "dry_run": true, "keep_bytes": 0 }),
        );
        assert_eq!(code, 200);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/io/cache/prune"),
            serde_json::json!({ "dry_run": false, "keep_bytes": 1024 }),
        );
        assert_eq!(code, 200);

        // Repo remotes upsert + status + sync (file mirror) + delete
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/io/repo/remotes"),
            serde_json::json!({
                "name": "local-mirror",
                "kind": "sqlite_replica",
                "uri": format!("file://{}", lib_mirror.display()),
                "role": "read_write_mirror",
            }),
        );
        assert_eq!(code, 200);
        let (code, repo_st) = read_json(
            agent
                .get(&format!("{base}/api/io/repo/status"))
                .call()
                .unwrap(),
        );
        assert_eq!(code, 200);
        assert_eq!(repo_st["remotes"].as_array().unwrap().len(), 1);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/io/repo/sync"),
            serde_json::json!({ "remote_name": "local-mirror", "direction": "sync" }),
        );
        assert_eq!(code, 200);
        let (code, _) = read_json(
            agent
                .delete(&format!("{base}/api/io/repo/remotes/local-mirror"))
                .header("Content-Type", "application/json")
                .call()
                .unwrap(),
        );
        assert_eq!(code, 200);

        // Library import (dry_run + execute), merge (preserve_vc & hlc_lww), split (dry_run & prune_source), migrate (dry_run, target, mirror)
        let (code, imp_dry) = post_json(
            &agent,
            &format!("{base}/api/library/import"),
            serde_json::json!({
                "source_path": extra_dir.display().to_string(),
                "dry_run": true,
            }),
        );
        assert_eq!(code, 200);
        assert_eq!(imp_dry["dry_run"], true);

        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/library/merge"),
            serde_json::json!({
                "sources": [lib_other.display().to_string()],
                "policy": "preserve_vc",
                "dry_run": false,
            }),
        );
        assert_eq!(code, 200);

        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/library/split"),
            serde_json::json!({
                "target_path": lib_split.display().to_string(),
                "mode": "checkout_slice",
                "new_actor_id": "act-split-1",
                "dry_run": false,
                "prune_source": false,
            }),
        );
        assert_eq!(code, 200);

        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/library/migrate"),
            serde_json::json!({
                "target_path": lib_migrated.display().to_string(),
                "dry_run": true,
            }),
        );
        assert_eq!(code, 200);

        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/library/migrate"),
            serde_json::json!({
                "target_path": lib_migrated.display().to_string(),
                "dry_run": false,
            }),
        );
        assert_eq!(code, 200);

        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/library/migrate"),
            serde_json::json!({
                "rebind_prefixes": [[format!("file://{}", src_dir.display()), format!("file://{}", rebound_dir.display())]],
                "dry_run": false,
            }),
        );
        assert_eq!(code, 200);
    }

    #[test]
    fn ui_api_catalog_tags_collections_variants_edit_publish_people_settings() {
        let tmp = TempDir::new().unwrap();
        let pwa = make_pwa_dir(tmp.path());
        let lib_path = tmp.path().join("cat_lib.sqlite");
        let media_dir = tmp.path().join("media");
        let publish_dir = tmp.path().join("publish");
        let cfg_path = tmp.path().join("mudroom.toml");
        fs::create_dir_all(&media_dir).unwrap();
        fs::create_dir_all(&publish_dir).unwrap();

        fs::write(media_dir.join("one.png"), sample_p3_png(15)).unwrap();
        fs::write(media_dir.join("two.png"), sample_p3_png(185)).unwrap();

        let store = LibraryStore::init(&lib_path, LibraryInitOptions::default()).unwrap();
        let mut st = store.load_state().unwrap();
        let actor = store.actor_id().unwrap();
        let (evs, _) = ingest_paths_into_state(
            &mut st,
            &actor,
            &[media_dir.join("one.png"), media_dir.join("two.png")],
            &IngestOptions::default(),
        )
        .unwrap();
        store.append_events(&evs).unwrap();

        let (_srv, base) =
            start_test_server(&pwa, Some(lib_path.display().to_string()), false, None);
        let agent = make_agent();

        let (code, search) = post_json(
            &agent,
            &format!("{base}/api/catalog/search"),
            serde_json::json!({ "catalog_path": lib_path.display().to_string(), "query": "" }),
        );
        assert_eq!(code, 200);
        let hits = search["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 2);
        let aid_a = hits[0]["asset_id"].as_str().unwrap().to_owned();
        let aid_b = hits[1]["asset_id"].as_str().unwrap().to_owned();

        // Rate/flag/label + explicit null clear
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/catalog/rate-flag-label"),
            serde_json::json!({
                "asset_ids": [&aid_a, &aid_b],
                "rating": 4,
                "flag": "pick",
                "color_label": "blue",
            }),
        );
        assert_eq!(code, 200);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/catalog/rate-flag-label"),
            serde_json::json!({
                "asset_ids": [&aid_a],
                "rating": null,
                "flag": "none",
                "color_label": null,
            }),
        );
        assert_eq!(code, 200);

        // Metadata set + null clear
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/catalog/metadata"),
            serde_json::json!({
                "asset_ids": [&aid_a],
                "title": "Mountain",
                "description": "Dawn light",
                "rights": "CC-BY",
                "gps": { "lat": 35.0, "lon": 135.7 },
            }),
        );
        assert_eq!(code, 200);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/catalog/metadata"),
            serde_json::json!({
                "asset_ids": [&aid_a],
                "title": null,
                "description": null,
                "rights": null,
                "gps": null,
            }),
        );
        assert_eq!(code, 200);

        // Tags: add, tree, rename, reparent, cycle conflict (409), merge, remove, delete
        for t in ["Place|Japan|Kyoto", "Place|France|Paris", "Place|Spain"] {
            let (code, _) = post_json(
                &agent,
                &format!("{base}/api/catalog/tags"),
                serde_json::json!({ "action": "add", "asset_ids": [&aid_a], "tag": t }),
            );
            assert_eq!(code, 200);
        }
        let (code, _) = read_json(
            agent
                .get(&format!("{base}/api/catalog/tag-tree"))
                .call()
                .unwrap(),
        );
        assert_eq!(code, 200);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/catalog/tags"),
            serde_json::json!({ "action": "rename", "from_tag": "Place|Spain", "to_tag": "Iberia" }),
        );
        assert_eq!(code, 200);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/catalog/tags"),
            serde_json::json!({
                "action": "reparent",
                "from_tag": "Place|Japan",
                "new_parent": "Place|Japan|Kyoto",
            }),
        );
        assert_eq!(code, 409);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/catalog/tags"),
            serde_json::json!({
                "action": "merge",
                "from_tag": "Place|Iberia",
                "to_tag": "Place|France",
            }),
        );
        assert_eq!(code, 200);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/catalog/tags"),
            serde_json::json!({ "action": "remove", "asset_ids": [&aid_a], "tag": "Place|France|Paris" }),
        );
        assert_eq!(code, 200);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/catalog/tags"),
            serde_json::json!({
                "action": "delete",
                "tag": "Place|France",
                "recursive": true,
            }),
        );
        assert_eq!(code, 200);

        // Collections: upsert static + smart, add_items, remove_items, rename via upsert, list, delete
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/catalog/collections"),
            serde_json::json!({ "action": "upsert", "id": "col-1", "name": "Best" }),
        );
        assert_eq!(code, 200);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/catalog/collections"),
            serde_json::json!({
                "action": "upsert",
                "id": "smart-1",
                "name": "Picked",
                "smart_query": "flag:pick",
            }),
        );
        assert_eq!(code, 200);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/catalog/collections"),
            serde_json::json!({
                "action": "add_items",
                "id": "col-1",
                "asset_ids": [&aid_a, &aid_b],
            }),
        );
        assert_eq!(code, 200);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/catalog/collections"),
            serde_json::json!({ "action": "upsert", "id": "col-1", "name": "Top Picks" }),
        );
        assert_eq!(code, 200);
        let (code, cols) = read_json(
            agent
                .get(&format!("{base}/api/catalog/collections"))
                .call()
                .unwrap(),
        );
        assert_eq!(code, 200);
        assert!(cols["collections"].as_array().unwrap().len() >= 2);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/catalog/collections"),
            serde_json::json!({ "action": "remove_items", "id": "col-1", "asset_ids": [&aid_b] }),
        );
        assert_eq!(code, 200);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/catalog/collections"),
            serde_json::json!({ "action": "delete", "id": "smart-1" }),
        );
        assert_eq!(code, 200);

        // Variants fork + auto-id + delete
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/catalog/variants/fork"),
            serde_json::json!({ "asset_id": &aid_a, "variant_id": "vc-1", "name": "BW" }),
        );
        assert_eq!(code, 200);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/catalog/variants/fork"),
            serde_json::json!({ "asset_id": &aid_a, "variant_id": "vc-1" }),
        );
        assert_eq!(code, 409);
        let (code, f_auto) = post_json(
            &agent,
            &format!("{base}/api/catalog/variants/fork"),
            serde_json::json!({ "asset_id": &aid_a }),
        );
        assert_eq!(code, 200);
        let auto_vid = f_auto["variant_id"].as_str().unwrap().to_owned();
        let (code, _) = read_json(
            agent
                .delete(&format!("{base}/api/catalog/variants/{aid_a}/{auto_vid}"))
                .header("Content-Type", "application/json")
                .call()
                .unwrap(),
        );
        assert_eq!(code, 200);

        // Edit: apply, match-look, auto-level, crop + null clear, batches, preview (json/jpeg/png), undo-batch
        let (code, apply_res) = post_json(
            &agent,
            &format!("{base}/api/edit/apply"),
            serde_json::json!({
                "asset_ids": [&aid_a],
                "patch": {
                    "ev": { "op": "set", "value": 0.4 },
                    "contrast": { "op": "add", "value": 5.0 },
                    "saturation": { "op": "scale", "value": 1.1 },
                    "vibrance": { "op": "clear" }
                }
            }),
        );
        assert_eq!(code, 200);
        let batch_id = apply_res["report"]["batch_id"].as_str().unwrap().to_owned();

        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/edit/auto-level"),
            serde_json::json!({ "asset_ids": [&aid_a] }),
        );
        assert_eq!(code, 200);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/edit/match-look"),
            serde_json::json!({ "hero_asset_id": &aid_a, "asset_ids": [&aid_b] }),
        );
        assert_eq!(code, 200);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/edit/crop"),
            serde_json::json!({
                "asset_id": &aid_a,
                "crop": { "left": 0.1, "top": 0.1, "right": 0.9, "bottom": 0.9 },
                "rotation_deg": 1.5,
            }),
        );
        assert_eq!(code, 200);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/edit/crop"),
            serde_json::json!({
                "asset_id": &aid_a,
                "crop": null,
                "rotation_deg": null,
            }),
        );
        assert_eq!(code, 200);

        let (code, batches) = read_json(
            agent
                .get(&format!("{base}/api/edit/batches"))
                .call()
                .unwrap(),
        );
        assert_eq!(code, 200);
        assert!(!batches["batches"].as_array().unwrap().is_empty());

        let (code, prev_json) = post_json(
            &agent,
            &format!("{base}/api/edit/preview"),
            serde_json::json!({ "asset_id": &aid_a, "format": "json", "max_edge_px": 48, "proxy_only": false }),
        );
        assert_eq!(code, 200);
        assert_eq!(prev_json["histogram"]["bins"], 64);

        let mut prev_png = agent
            .post(&format!("{base}/api/edit/preview"))
            .header("Content-Type", "application/json")
            .send(
                serde_json::json!({ "asset_id": &aid_a, "format": "png", "max_edge_px": 48, "proxy_only": false })
                    .to_string(),
            )
            .unwrap();
        assert_eq!(prev_png.status().as_u16(), 200);
        let mut png_bytes = Vec::new();
        prev_png
            .body_mut()
            .as_reader()
            .read_to_end(&mut png_bytes)
            .unwrap();
        assert!(png_bytes.starts_with(b"\x89PNG"));

        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/edit/undo-batch"),
            serde_json::json!({ "batch_id": batch_id }),
        );
        assert_eq!(code, 409);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/edit/undo-batch"),
            serde_json::json!({ "batch_id": batch_id, "conflict_policy": "force" }),
        );
        assert_eq!(code, 200);

        // Publish dry_run + execute (jpeg + png)
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/catalog/publish"),
            serde_json::json!({
                "destination_uri": format!("file://{}", publish_dir.display()),
                "asset_ids": [&aid_a],
                "dry_run": true,
            }),
        );
        assert_eq!(code, 200);
        let (code, pub_exec) = post_json(
            &agent,
            &format!("{base}/api/catalog/publish"),
            serde_json::json!({
                "destination_uri": format!("file://{}", publish_dir.display()),
                "asset_ids": [&aid_a],
                "format": "jpeg",
                "preset": "web_2k",
            }),
        );
        assert_eq!(code, 200);
        assert_eq!(pub_exec["report"]["published"], 1);

        // People: upsert region + sync_xmp, clusters/name, confirm, reject, split, rename, merge, clusters/dismiss, list
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/people/regions"),
            serde_json::json!({
                "asset_id": &aid_a,
                "region_id": "reg-1",
                "rect": { "x": 0.1, "y": 0.1, "w": 0.25, "h": 0.25 },
                "cluster_id": "cl-1",
                "sync_xmp": true,
            }),
        );
        assert_eq!(code, 200);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/people/regions"),
            serde_json::json!({
                "asset_id": &aid_b,
                "region_id": "reg-2",
                "rect": { "x": 0.2, "y": 0.2, "w": 0.2, "h": 0.2 },
                "cluster_id": "cl-2",
            }),
        );
        assert_eq!(code, 200);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/people/clusters/name"),
            serde_json::json!({ "cluster_id": "cl-1", "person_id": "alice", "display_name": "Alice" }),
        );
        assert_eq!(code, 200);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/people/clusters/dismiss"),
            serde_json::json!({ "cluster_id": "cl-2" }),
        );
        assert_eq!(code, 200);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/people/confirm"),
            serde_json::json!({ "asset_id": &aid_b, "region_id": "reg-2", "person_id": "bob", "display_name": "Bob" }),
        );
        assert_eq!(code, 200);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/people/split"),
            serde_json::json!({
                "source_person_id": "alice",
                "target_person_id": "carol",
                "target_display_name": "Carol",
                "regions": [{ "asset_id": &aid_a, "region_id": "reg-1" }],
            }),
        );
        assert_eq!(code, 200);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/people/rename"),
            serde_json::json!({ "person_id": "carol", "display_name": "Carol R." }),
        );
        assert_eq!(code, 200);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/people/merge"),
            serde_json::json!({ "source_person_id": "carol", "target_person_id": "bob" }),
        );
        assert_eq!(code, 200);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/people/reject"),
            serde_json::json!({ "asset_id": &aid_b, "region_id": "reg-2", "reason": "wrong-person:bob" }),
        );
        assert_eq!(code, 200);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/people/reject"),
            serde_json::json!({ "asset_id": &aid_b, "region_id": "reg-2", "reason": "not_a_face" }),
        );
        assert_eq!(code, 200);
        let (code, ppl) = read_json(agent.get(&format!("{base}/api/people")).call().unwrap());
        assert_eq!(code, 200);
        assert!(ppl["people"].is_array());

        // Settings GET & PUT
        let (code, sget) = read_json(agent.get(&format!("{base}/api/settings")).call().unwrap());
        assert_eq!(code, 200);
        let mut cfg = sget["config"].clone();
        cfg["io"]["max_iops"] = serde_json::json!(222);
        let (code, sput) = put_json(
            &agent,
            &format!("{base}/api/settings"),
            serde_json::json!({
                "config": cfg,
                "config_path": cfg_path.display().to_string(),
            }),
        );
        assert_eq!(code, 200);
        assert_eq!(sput["saved"], true);
    }

    #[test]
    fn ui_api_error_branches_and_edge_cases() {
        let tmp = TempDir::new().unwrap();
        let pwa = make_pwa_dir(tmp.path());
        let lib_path = tmp.path().join("err_lib.sqlite");
        let _store = LibraryStore::init(&lib_path, LibraryInitOptions::default()).unwrap();

        let (_srv, base) =
            start_test_server(&pwa, Some(lib_path.display().to_string()), true, None);
        let agent = make_agent();

        // Invalid actor_id on init
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/library/init"),
            serde_json::json!({ "path": tmp.path().join("bad.sqlite").display().to_string(), "actor_id": "bad actor!" }),
        );
        assert_eq!(code, 400);

        // Open nonexistent library
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/library/open"),
            serde_json::json!({ "path": tmp.path().join("missing.sqlite").display().to_string() }),
        );
        assert_eq!(code, 400);

        // Migrate nonexistent source_path & invalid format inference
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/library/migrate"),
            serde_json::json!({ "source_path": "/nonexistent/catalog.lrcat" }),
        );
        assert_eq!(code, 400);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/library/migrate"),
            serde_json::json!({ "source_path": tmp.path().join("unknown.ext").display().to_string() }),
        );
        assert_eq!(code, 400);

        // Merge unknown policy & split validation errors
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/library/merge"),
            serde_json::json!({ "sources": [], "policy": "bogus" }),
        );
        assert_eq!(code, 400);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/library/split"),
            serde_json::json!({ "target_path": "", "mode": "bogus", "new_actor_id": "bad actor!" }),
        );
        assert_eq!(code, 400);

        // Register location with inline secret / invalid role
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/library/locations/register"),
            serde_json::json!({
                "name": "secret-loc",
                "uri": "sftp://user:supersecret@nas.local/photos",
                "role": "archive",
            }),
        );
        assert_eq!(code, 400);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/library/locations/register"),
            serde_json::json!({
                "name": "bad-role",
                "uri": format!("file://{}", tmp.path().display()),
                "role": "mars",
            }),
        );
        assert_eq!(code, 400);
        let (code, del_missing) = read_json(
            agent
                .delete(&format!("{base}/api/library/locations/nonexistent-loc"))
                .header("Content-Type", "application/json")
                .call()
                .unwrap(),
        );
        assert_eq!(code, 200);
        assert_eq!(del_missing["removed"], false);

        // Watcher invalid action & invalid cull decision & missing repo remote
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/io/watchers"),
            serde_json::json!({
                "name": "bad-w",
                "sources": [],
                "dest_location_ids": [],
                "filter_mode": "invalid_mode",
            }),
        );
        assert_eq!(code, 400);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/io/watchers/nonexistent/enable"),
            serde_json::json!({}),
        );
        assert!(code == 400 || code == 404);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/io/cull/decide"),
            serde_json::json!({
                "session_id": "s1",
                "source_uri": "sftp://user:secret@nas/photos",
                "decisions": [{ "key": "a.png", "flag": "pick", "rating": 5 }]
            }),
        );
        assert_eq!(code, 400);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/io/cull/commit"),
            serde_json::json!({ "session_id": "missing-session" }),
        );
        assert!(code == 400 || code == 404);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/io/repo/sync"),
            serde_json::json!({ "remote_name": "does-not-exist" }),
        );
        assert_eq!(code, 400);

        // Catalog / Edit / People / Settings error branches
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/catalog/rate-flag-label"),
            serde_json::json!({ "asset_ids": [], "rating": 9 }),
        );
        assert_eq!(code, 400);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/catalog/tags"),
            serde_json::json!({ "action": "unknown_op" }),
        );
        assert_eq!(code, 400);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/catalog/collections"),
            serde_json::json!({ "action": "unknown_op" }),
        );
        assert_eq!(code, 400);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/catalog/publish"),
            serde_json::json!({ "destination_uri": "", "asset_ids": [] }),
        );
        assert_eq!(code, 400);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/edit/undo-batch"),
            serde_json::json!({ "batch_id": "nonexistent-batch" }),
        );
        assert!(code == 400 || code == 404);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/edit/preview"),
            serde_json::json!({ "asset_id": "nonexistent", "format": "bmp" }),
        );
        assert_eq!(code, 400);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/people/rename"),
            serde_json::json!({ "person_id": "alice", "display_name": "   " }),
        );
        assert_eq!(code, 400);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/people/split"),
            serde_json::json!({ "regions": [], "new_person_id": "x" }),
        );
        assert_eq!(code, 400);

        // Settings PUT with allow_remote=true forbids overriding config_path (403)
        let (code, _) = put_json(
            &agent,
            &format!("{base}/api/settings"),
            serde_json::json!({
                "config": MudroomConfig::default(),
                "config_path": tmp.path().join("forbidden.toml").display().to_string(),
            }),
        );
        assert_eq!(code, 403);
    }

    #[test]
    fn ui_api_watcher_offline_to_online_dest_sync() {
        let tmp = TempDir::new().unwrap();
        let pwa = make_pwa_dir(tmp.path());
        let lib_path = tmp.path().join("lib.sqlite");
        let src_dir = tmp.path().join("card_src");
        let dst_online = tmp.path().join("archive_online");
        let dst_offline = tmp.path().join("archive_unmounted");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&dst_online).unwrap();

        let png = sample_p3_png(42);
        let expected_hash = mudroom_io::hash_bytes(&png);
        fs::write(src_dir.join("IMG_SYNC_01.png"), &png).unwrap();

        let (_srv, base) = start_test_server(&pwa, None, false, None);
        let agent = make_agent();

        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/library/init"),
            serde_json::json!({
                "path": lib_path.display().to_string(),
                "catalog_id": "ui-sync-cat",
            }),
        );
        assert_eq!(code, 200);

        let (code, src_res) = post_json(
            &agent,
            &format!("{base}/api/library/locations/register"),
            serde_json::json!({
                "name": "CardSrc",
                "uri": format!("file://{}", src_dir.display()),
                "role": "source_only",
                "scan": false,
            }),
        );
        assert_eq!(code, 200);
        let src_id = src_res["location"]["id"].as_str().unwrap().to_owned();

        let (code, d1_res) = post_json(
            &agent,
            &format!("{base}/api/library/locations/register"),
            serde_json::json!({
                "name": "DestOnline",
                "uri": format!("file://{}", dst_online.display()),
                "role": "archive",
                "scan": false,
            }),
        );
        assert_eq!(code, 200);
        let d1_id = d1_res["location"]["id"].as_str().unwrap().to_owned();

        let (code, d2_res) = post_json(
            &agent,
            &format!("{base}/api/library/locations/register"),
            serde_json::json!({
                "name": "DestOffline",
                "uri": format!("file://{}", dst_offline.display()),
                "role": "mirror",
                "scan": false,
            }),
        );
        assert_eq!(code, 200);
        let d2_id = d2_res["location"]["id"].as_str().unwrap().to_owned();

        let (code, w_res) = post_json(
            &agent,
            &format!("{base}/api/io/watchers"),
            serde_json::json!({
                "name": "DestCatchupWatcher",
                "sources": [{ "location_id": src_id }],
                "dest_location_ids": [d1_id, d2_id],
                "filter_mode": "immediate",
                "trigger_mode": "continuous",
                "template": "{stem}.{ext_lower}",
            }),
        );
        assert_eq!(code, 200);
        let wid = w_res["watcher"]["id"].as_str().unwrap().to_owned();

        // Run 1: dst_offline does NOT exist -> dst_online gets file, dst_offline is NOT created
        let (code, r1) = post_json(
            &agent,
            &format!("{base}/api/io/watchers/{wid}/run-once"),
            serde_json::json!({}),
        );
        assert_eq!(code, 200);
        assert_eq!(r1["run_state"]["state"], "active");
        assert_eq!(r1["transfer_report"]["files_succeeded"], 1);
        assert!(dst_online.join("IMG_SYNC_01.png").is_file());
        assert!(
            !dst_offline.exists(),
            "unmounted file:// destination must not be prematurely created"
        );
        assert_eq!(
            mudroom_io::hash_file(&dst_online.join("IMG_SYNC_01.png"))
                .unwrap()
                .0,
            expected_hash
        );

        // Mount dst_offline and Run 2 -> catch-up replication writes missing file with exact blake3
        fs::create_dir_all(&dst_offline).unwrap();
        let (code, r2) = post_json(
            &agent,
            &format!("{base}/api/io/watchers/{wid}/run-once"),
            serde_json::json!({}),
        );
        assert_eq!(code, 200);
        assert_eq!(r2["run_state"]["state"], "active");
        assert_eq!(r2["transfer_report"]["files_succeeded"], 1);
        assert!(dst_offline.join("IMG_SYNC_01.png").is_file());
        assert_eq!(
            mudroom_io::hash_file(&dst_offline.join("IMG_SYNC_01.png"))
                .unwrap()
                .0,
            expected_hash
        );
    }

    #[test]
    fn rpc_and_proposals_http_lifecycle_with_conflict_and_undo_sync() {
        let tmp = TempDir::new().unwrap();
        let pwa = make_pwa_dir(tmp.path());
        let lib_path = tmp.path().join("lib.sqlite");
        let media_dir = tmp.path().join("media");
        fs::create_dir_all(&media_dir).unwrap();
        let png = sample_p3_png(42);
        let aid = mudroom_core::AssetId::from_bytes(*blake3::hash(&png).as_bytes());
        let aid_hex = aid.to_hex();
        fs::write(media_dir.join("IMG_PROP.png"), &png).unwrap();

        let (_srv, base) = start_test_server(&pwa, None, false, None);
        let agent = make_agent();

        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/library/init"),
            serde_json::json!({
                "path": lib_path.display().to_string(),
                "catalog_id": "ui-prop-cat",
            }),
        );
        assert_eq!(code, 200);

        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/library/locations/register"),
            serde_json::json!({
                "name": "Media",
                "uri": format!("file://{}", media_dir.display()),
                "role": "archive",
                "scan": true,
            }),
        );
        assert_eq!(code, 200);

        {
            let lib = LibraryStore::open_existing(&lib_path).unwrap();
            let mut state = lib.load_state().unwrap();
            let (mut clock, _) = lib.next_clock().unwrap();
            let ep = EndpointUri::parse(&format!("file://{}", media_dir.display())).unwrap();
            let evs = vec![
                CatalogEvent::new(
                    clock.tick(10_000),
                    CatalogOp::UpsertAsset {
                        asset_id: aid,
                        byte_len: Some(png.len() as u64),
                        format: Some("PNG".to_owned()),
                        pair_key: None,
                    },
                )
                .unwrap(),
                CatalogEvent::new(
                    clock.tick(10_000),
                    CatalogOp::UpsertLocation {
                        asset_id: aid,
                        binding: mudroom_catalog::model::LocationBinding {
                            endpoint_uri: ep,
                            rel_path: mudroom_core::RelPath::parse("IMG_PROP.png").unwrap(),
                            role: mudroom_core::LocationRole::Original,
                            present: true,
                            byte_len: Some(png.len() as u64),
                            mtime_ns: None,
                            sidecar_path: None,
                            sidecar_blake3: None,
                        },
                    },
                )
                .unwrap(),
            ];
            state.apply_events(&evs).unwrap();
            lib.append_events(&evs).unwrap();
        }

        // 1. POST /api/rpc: connect + query + in-process proxy + stage proposal
        let (code, rpc_conn) = post_json(
            &agent,
            &format!("{base}/api/rpc"),
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "mud.connect",
                "params": { "options": { "capability": "stage_only" } }
            }),
        );
        assert_eq!(code, 200);
        assert_eq!(rpc_conn["result"]["library_id"], "ui-prop-cat");

        let (code, rpc_proxy) = post_json(
            &agent,
            &format!("{base}/api/rpc"),
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "img.render_proxy",
                "params": { "asset_id": aid_hex }
            }),
        );
        assert_eq!(code, 200);
        let handle = rpc_proxy["result"].as_str().unwrap().to_owned();

        let (code, rpc_tel) = post_json(
            &agent,
            &format!("{base}/api/rpc"),
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "img.cull_telemetry",
                "params": { "image": handle }
            }),
        );
        assert_eq!(code, 200);
        assert!(rpc_tel["result"]["phash_hex"].as_str().unwrap().len() == 16);

        let (code, rpc_stage) = post_json(
            &agent,
            &format!("{base}/api/rpc"),
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "proposals.stage",
                "params": {
                    "input": {
                        "title": "AI Cull Picks",
                        "ops": [
                            { "asset_id": aid_hex, "op_kind": "set_flag", "value": "pick" },
                            { "asset_id": aid_hex, "op_kind": "set_rating", "value": 4 }
                        ]
                    }
                }
            }),
        );
        assert_eq!(code, 200);
        let pid = rpc_stage["result"]["proposal_id"]
            .as_str()
            .unwrap()
            .to_owned();

        // 2. Concurrent human edit triggers 409 conflict on Accept(Abort), then resolved with TakeProposal
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/catalog/rate-flag-label"),
            serde_json::json!({
                "asset_ids": [aid_hex],
                "rating": 2
            }),
        );
        assert_eq!(code, 200);

        let (code, conflict_resp) = post_json(
            &agent,
            &format!("{base}/api/proposals/{pid}/accept"),
            serde_json::json!({ "conflict_policy": "abort" }),
        );
        assert_eq!(code, 409);
        let keys = conflict_resp["conflicting_keys"].as_array().unwrap();
        assert_eq!(keys.len(), 1);
        let conflict_key = keys[0].as_str().unwrap().to_owned();

        let (code, accept_ok) = post_json(
            &agent,
            &format!("{base}/api/proposals/{pid}/accept"),
            serde_json::json!({
                "conflict_policy": "abort",
                "overrides": { conflict_key: "take_proposal" }
            }),
        );
        assert_eq!(code, 200);
        let batch_id = accept_ok["batch_id"].as_str().unwrap().to_owned();

        // 3. 1-click Undo syncs ProposalStatus::Reverted
        let (code, undo_rep) = post_json(
            &agent,
            &format!("{base}/api/edit/undo-batch"),
            serde_json::json!({
                "batch_id": batch_id,
                "conflict_policy": "abort"
            }),
        );
        assert_eq!(code, 200);
        assert_eq!(undo_rep["reverted_proposal_id"], pid);

        let (code, list_reverted) = read_json(
            agent
                .get(&format!("{base}/api/proposals?status=reverted"))
                .call()
                .unwrap(),
        );
        assert_eq!(code, 200);
        assert_eq!(list_reverted["proposals"].as_array().unwrap().len(), 1);

        // 4. POST /api/proposals + discard
        let (code, staged2) = post_json(
            &agent,
            &format!("{base}/api/proposals"),
            serde_json::json!({
                "title": "Discard Test",
                "ops": [{ "asset_id": aid_hex, "op_kind": "set_flag", "value": "reject" }]
            }),
        );
        assert_eq!(code, 200);
        let pid2 = staged2["summary"]["proposal_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let (code, disc) = post_json(
            &agent,
            &format!("{base}/api/proposals/{pid2}/discard"),
            serde_json::json!({}),
        );
        assert_eq!(code, 200);
        assert_eq!(disc["summary"]["status"], "discarded");
    }

    #[test]
    fn agent_workflows_run_oracle_cancel_and_proposal_source_metadata() {
        let tmp = TempDir::new().unwrap();
        let pwa = make_pwa_dir(tmp.path());
        let lib_path = tmp.path().join("lib.sqlite");
        let media_dir = tmp.path().join("media");
        fs::create_dir_all(&media_dir).unwrap();
        let png = sample_p3_png(77);
        let aid = mudroom_core::AssetId::from_bytes(*blake3::hash(&png).as_bytes());
        fs::write(media_dir.join("IMG_AG1.png"), &png).unwrap();

        let (_srv, base) = start_test_server(&pwa, None, false, None);
        let agent = make_agent();

        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/library/init"),
            serde_json::json!({
                "path": lib_path.display().to_string(),
                "catalog_id": "ui-agent-cat",
            }),
        );
        assert_eq!(code, 200);
        let (code, _) = post_json(
            &agent,
            &format!("{base}/api/library/locations/register"),
            serde_json::json!({
                "name": "Media",
                "uri": format!("file://{}", media_dir.display()),
                "role": "archive",
                "scan": false,
            }),
        );
        assert_eq!(code, 200);

        {
            let lib = LibraryStore::open_existing(&lib_path).unwrap();
            let (mut clock, _) = lib.next_clock().unwrap();
            let ep = EndpointUri::parse(&format!("file://{}", media_dir.display())).unwrap();
            let evs = vec![
                CatalogEvent::new(
                    clock.tick(10_000),
                    CatalogOp::UpsertAsset {
                        asset_id: aid,
                        byte_len: Some(png.len() as u64),
                        format: Some("PNG".to_owned()),
                        pair_key: None,
                    },
                )
                .unwrap(),
                CatalogEvent::new(
                    clock.tick(10_000),
                    CatalogOp::UpsertLocation {
                        asset_id: aid,
                        binding: mudroom_catalog::model::LocationBinding {
                            endpoint_uri: ep,
                            rel_path: mudroom_core::RelPath::parse("IMG_AG1.png").unwrap(),
                            role: mudroom_core::LocationRole::Original,
                            present: true,
                            byte_len: Some(png.len() as u64),
                            mtime_ns: None,
                            sidecar_path: None,
                            sidecar_blake3: None,
                        },
                    },
                )
                .unwrap(),
            ];
            lib.append_events(&evs).unwrap();
        }

        // 1. GET /api/ai/workflows
        let (code, wf_res) = read_json(
            agent
                .get(&format!("{base}/api/ai/workflows"))
                .call()
                .unwrap(),
        );
        assert_eq!(code, 200);
        let wfs = wf_res["workflows"].as_array().unwrap();
        assert!(wfs.iter().any(|w| w["id"] == "burst-cull"));
        assert!(wfs.iter().any(|w| w["id"] == "target-look"));

        // 2. Run burst-cull asynchronously & wait for staged proposal
        let (code, run_res) = post_json(
            &agent,
            &format!("{base}/api/ai/run"),
            serde_json::json!({
                "workflow_id": "burst-cull",
                "oracle": "human",
                "params": { "query": "all" }
            }),
        );
        assert_eq!(code, 200);
        assert_eq!(run_res["capability"], "stage_only");

        let mut pid = String::new();
        for _ in 0..80 {
            let (_, plist) = read_json(
                agent
                    .get(&format!("{base}/api/proposals?status=staged"))
                    .call()
                    .unwrap(),
            );
            if let Some(first) = plist["proposals"].as_array().and_then(|a| a.first()) {
                pid = first["proposal_id"].as_str().unwrap().to_owned();
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(!pid.is_empty(), "burst-cull did not stage proposal");

        // 3. GET /api/proposals/{id} and /diff expose workflow source metadata for [View Code]
        let (code, pget) = read_json(
            agent
                .get(&format!("{base}/api/proposals/{pid}"))
                .call()
                .unwrap(),
        );
        assert_eq!(code, 200);
        assert_eq!(pget["workflow"]["id"], "burst-cull");
        assert!(
            pget["workflow"]["source"]
                .as_str()
                .unwrap()
                .contains("proposals.stage")
        );

        let (code, pdiff) = read_json(
            agent
                .get(&format!("{base}/api/proposals/{pid}/diff"))
                .call()
                .unwrap(),
        );
        assert_eq!(code, 200);
        assert_eq!(pdiff["workflow"]["id"], "burst-cull");

        // 4. Save workflow + HumanUiBackend escalation + cancel
        let (code, saved_wf) = post_json(
            &agent,
            &format!("{base}/api/ai/workflows/save"),
            serde_json::json!({
                "id": "human-tie",
                "title": "Human Tie",
                "source": r#"(async () => {
                  const ans = await ask({
                    prompt: "choose ok",
                    output_schema: { type: "object", required: ["ok"], additionalProperties: false, properties: { ok: { type: "boolean" } } }
                  });
                  return ans;
                })();"#,
                "trust": true
            }),
        );
        assert_eq!(code, 200);
        assert_eq!(saved_wf["workflow"]["trusted"], true);

        let (code, run2) = post_json(
            &agent,
            &format!("{base}/api/ai/run"),
            serde_json::json!({
                "workflow_id": "human-tie",
                "oracle": "human",
            }),
        );
        assert_eq!(code, 200);
        let run2_id = run2["run_id"].as_str().unwrap().to_owned();

        // Wait briefly for HumanUiBackend to block on call_0001 and submit answer
        let mut answered = false;
        for _ in 0..60 {
            let (oc, o_res) = post_json(
                &agent,
                &format!("{base}/api/runs/{run2_id}/oracle/call_0001"),
                serde_json::json!({ "answer": { "ok": true } }),
            );
            if oc == 200 && o_res["ok"] == true {
                answered = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        assert!(answered, "HumanUiBackend did not accept oracle answer");

        // 5. Cancel endpoint works
        let (code, run3) = post_json(
            &agent,
            &format!("{base}/api/ai/run"),
            serde_json::json!({ "workflow_id": "human-tie", "oracle": "human" }),
        );
        assert_eq!(code, 200);
        let run3_id = run3["run_id"].as_str().unwrap().to_owned();
        let (code, can_res) = post_json(
            &agent,
            &format!("{base}/api/runs/{run3_id}/cancel"),
            serde_json::json!({}),
        );
        assert_eq!(code, 200);
        assert_eq!(can_res["cancelled"], true);

        // 5b. `oracle: "auto"` + `model` falls back cleanly to HumanUiBackend when VLM is unconfigured,
        //     and invalid oracle / model values are rejected with 400.
        let (bad_oracle_code, _) = post_json(
            &agent,
            &format!("{base}/api/ai/run"),
            serde_json::json!({
                "workflow_id": "human-tie",
                "oracle": "bogus",
            }),
        );
        assert_eq!(bad_oracle_code, 400);
        let (bad_model_code, _) = post_json(
            &agent,
            &format!("{base}/api/ai/run"),
            serde_json::json!({
                "workflow_id": "human-tie",
                "oracle": "auto",
                "model": "../bad-model",
            }),
        );
        assert_eq!(bad_model_code, 400);

        if mudroom_ai::ImpromptuAskBackend::from_env_and_impromptu(Some("gemini/gemini-2.5-flash"))
            .is_ok_and(|b| !b.is_configured())
        {
            let (code, run_auto) = post_json(
                &agent,
                &format!("{base}/api/ai/run"),
                serde_json::json!({
                    "workflow_id": "human-tie",
                    "oracle": "auto",
                    "model": "gemini/gemini-2.5-flash",
                }),
            );
            assert_eq!(code, 200);
            let run_auto_id = run_auto["run_id"].as_str().unwrap().to_owned();
            let mut auto_answered = false;
            for _ in 0..60 {
                let (oc, o_res) = post_json(
                    &agent,
                    &format!("{base}/api/runs/{run_auto_id}/oracle/call_0001"),
                    serde_json::json!({ "answer": { "ok": true } }),
                );
                if oc == 200 && o_res["ok"] == true {
                    auto_answered = true;
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            assert!(
                auto_answered,
                "oracle=auto did not fall back to HumanUiBackend when VLM unconfigured"
            );
        }

        // 6. Security & validation regressions:
        // P0-1: HTTP endpoints must never read/execute arbitrary local files via workflow_id/source_workflow.
        let secret_file = tmp.path().join("secret_note.txt");
        std::fs::write(&secret_file, "TOP_SECRET_TOKEN=super_secret_123").unwrap();
        let secret_str = secret_file.display().to_string();

        let (code, prop_sec) = post_json(
            &agent,
            &format!("{base}/api/proposals"),
            serde_json::json!({
                "title": "probe",
                "source_workflow": secret_str,
                "ops": [{ "asset_id": aid, "op_kind": "set_flag", "value": "pick" }],
            }),
        );
        assert_eq!(code, 200);
        let sec_pid = prop_sec["proposal"]["proposal_id"].as_str().unwrap();
        let (code, sec_get) = read_json(
            agent
                .get(&format!("{base}/api/proposals/{sec_pid}"))
                .call()
                .unwrap(),
        );
        assert_eq!(code, 200);
        assert!(sec_get["workflow"]["source"].is_null());
        assert!(!sec_get.to_string().contains("TOP_SECRET_TOKEN"));

        let (code, sec_run) = post_json(
            &agent,
            &format!("{base}/api/ai/run"),
            serde_json::json!({ "workflow_id": secret_file.display().to_string() }),
        );
        assert_ne!(code, 200);
        assert!(!sec_run.to_string().contains("TOP_SECRET_TOKEN"));

        // P2-3: /api/ai/workflows/save defaults trust=false when omitted.
        let (code, untrusted_wf) = post_json(
            &agent,
            &format!("{base}/api/ai/workflows/save"),
            serde_json::json!({
                "id": "untrusted-default",
                "source": "(async () => ({ ok: true }))();",
                "capability": "commit_with_undo",
            }),
        );
        assert_eq!(code, 200);
        assert_eq!(untrusted_wf["workflow"]["trusted"], false);

        // P3-4 & P2-1: reject unknown oracle and invalid replay JSON with 400.
        let (code, bad_oracle) = post_json(
            &agent,
            &format!("{base}/api/ai/run"),
            serde_json::json!({ "workflow_id": "burst-cull", "oracle": "bogus" }),
        );
        assert_eq!(
            code, 400,
            "unexpected status for bogus oracle: {bad_oracle}"
        );
        let (code, bad_replay) = post_json(
            &agent,
            &format!("{base}/api/ai/run"),
            serde_json::json!({ "workflow_id": "burst-cull", "replay": { "entries": [{ "value": 1 }] } }),
        );
        assert_eq!(code, 400, "unexpected status for bad replay: {bad_replay}");
    }

    #[test]
    fn scrub_json_value_preserves_valid_json_with_quotes_and_newlines() {
        let cfg = MudroomConfig::default();
        let redactor =
            Redactor::from_parts(&cfg.cloud, &cfg.nas, None, &["MY_TEST_SECRET_ENV"], &|_| {
                Some("secret-val-\"quoted\"\nline2".to_string())
            });
        let mut val = serde_json::json!({
            "AgentRunFinished": {
                "ok": false,
                "error": "failed on secret-val-\"quoted\"\nline2 path",
                "items": ["secret-val-\"quoted\"\nline2"]
            }
        });
        crate::ui::scrub_json_value(&redactor, &mut val);
        let encoded = serde_json::to_string(&val).unwrap();
        assert!(!encoded.contains('\n'), "SSE JSON must be single-line");
        let decoded: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        assert!(
            !decoded["AgentRunFinished"]["error"]
                .as_str()
                .unwrap()
                .contains("secret-val")
        );
    }
}
