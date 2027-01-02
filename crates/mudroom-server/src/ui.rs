use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::Result;
use mudroom_core::{CloudConfig, EndpointUri, MudroomConfig, NasConfig, validate_env_name};
use mudroom_ui_core::{
    BackendEvent, CatalogConvertRequest, CatalogOpenRequest, CatalogSearchRequest,
    CatalogSyncRequest, DoctorRequest, DoctorSummary, LocalBackend, MediaEncodedOutcome,
    MediaPreviewStatus, PROGRESS_COALESCE_INTERVAL_MS, PlanBackendRequest, PreviewOutputFormat,
    PreviewTier, RouteBuilderState, TransferBackendRequest, TransportUiBackend, encode_base64,
    encode_preview_entry_as,
};
use percent_encoding::percent_decode_str;
use serde::Serialize;

use crate::redact::Redactor;

pub(crate) const MAX_JSON_BODY_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_IMPORT_UPLOAD_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApiMethod {
    Get,
    Head,
    Post,
    Put,
    Patch,
    Delete,
}

impl ApiMethod {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_uppercase().as_str() {
            "GET" => Some(Self::Get),
            "HEAD" => Some(Self::Head),
            "POST" => Some(Self::Post),
            "PUT" => Some(Self::Put),
            "PATCH" => Some(Self::Patch),
            "DELETE" => Some(Self::Delete),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ApiRequest {
    pub method: ApiMethod,
    pub raw_url: String,
    pub if_none_match: Option<String>,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct ApiResponse {
    pub status: u16,
    pub content_type: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl ApiResponse {
    pub fn json(status: u16, payload: &impl Serialize) -> Self {
        let body = serde_json::to_vec(payload).unwrap_or_else(|_| b"{}".to_vec());
        Self {
            status,
            content_type: "application/json; charset=utf-8".to_owned(),
            headers: vec![
                ("Cache-Control".to_owned(), "no-store".to_owned()),
                ("X-Content-Type-Options".to_owned(), "nosniff".to_owned()),
            ],
            body,
        }
    }

    pub fn error(status: u16, msg: impl Into<String>) -> Self {
        Self::json(status, &serde_json::json!({ "error": msg.into() }))
    }

    pub fn empty(status: u16) -> Self {
        Self {
            status,
            content_type: String::new(),
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    pub fn bytes(status: u16, content_type: impl Into<String>, body: Vec<u8>) -> Self {
        Self {
            status,
            content_type: content_type.into(),
            headers: Vec::new(),
            body,
        }
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    pub fn add_header(&mut self, name: impl Into<String>, value: impl Into<String>) {
        self.headers.push((name.into(), value.into()));
    }
}

pub(crate) enum ApiBodyInput<'a> {
    Bytes(&'a [u8]),
}

pub type EventSink = Arc<dyn Fn(&str) + Send + Sync>;

pub struct RuntimeConfig {
    pub mudroom_config: MudroomConfig,
    pub config_path: Option<PathBuf>,
    pub config_source: String,
    pub default_route: RouteBuilderState,
    pub default_catalog: Option<String>,
    pub is_desktop: bool,
    pub event_sink: Option<EventSink>,
}

pub struct MudroomRuntime {
    state: Arc<ServerState>,
    shutdown: Arc<AtomicBool>,
    pump_thread: Option<JoinHandle<()>>,
}

pub(crate) struct ServerState {
    pub(crate) is_desktop: bool,
    pub(crate) backend: Mutex<LocalBackend>,
    pub(crate) mudroom_config: Mutex<MudroomConfig>,
    pub(crate) config_path: Mutex<Option<PathBuf>>,
    pub(crate) config_source: Mutex<String>,
    pub(crate) default_route: Mutex<RouteBuilderState>,
    pub(crate) default_catalog: Option<String>,
    pub(crate) active_catalog_ctx: Mutex<Option<String>>,
    pub(crate) active_library_path: Mutex<Option<PathBuf>>,
    pub(crate) catalog_write_lock: Mutex<()>,
    pub(crate) cull_sessions: Mutex<HashMap<String, crate::ui_api::CullSessionState>>,
    pub(crate) agent_runs: Mutex<HashMap<String, Arc<crate::ui_api::AgentRunHandle>>>,
    pub(crate) job_redactors: Mutex<HashMap<u64, Redactor>>,
    pub(crate) event_sink: Option<EventSink>,
    pub(crate) rpc_dispatcher: Arc<crate::host_rpc::MudHostDispatcher>,
    pub(crate) shutdown: Arc<AtomicBool>,
}

fn build_server_state(cfg: RuntimeConfig, shutdown: Arc<AtomicBool>) -> Arc<ServerState> {
    let backend = LocalBackend::new().with_configs(
        cfg.mudroom_config.cloud.clone(),
        cfg.mudroom_config.nas.clone(),
    );

    let default_catalog_for_ctx = cfg.default_catalog.clone();
    let initial_lib_path = default_catalog_for_ctx
        .as_deref()
        .map(PathBuf::from)
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("sqlite"))
        });
    let rpc_cfg = cfg.mudroom_config.clone();
    let rpc_lib_init = initial_lib_path.clone();
    let state = Arc::new_cyclic(|weak_state: &std::sync::Weak<ServerState>| {
        let weak_for_rpc = weak_state.clone();
        let dispatcher = Arc::new(
            crate::host_rpc::MudHostDispatcher::new(
                rpc_lib_init,
                rpc_cfg,
                mudroom_api::generated::CapabilityLevel::StageOnly,
            )
            .with_event_callback(Arc::new(move |kind, payload| {
                if let Some(st) = weak_for_rpc.upgrade() {
                    if kind == "ProposalApplied" || kind == "CatalogMutated" {
                        let lib_path_opt = st
                            .active_library_path
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .clone();
                        if let Some(lp) = lib_path_opt
                            && let Ok(lib) = mudroom_catalog::LibraryStore::open_existing(&lp)
                        {
                            let handle = {
                                let b = st.backend.lock().unwrap_or_else(|p| p.into_inner());
                                b.catalog_handle()
                            };
                            let _ = handle.refresh_from_library(&lp, &lib);
                        }
                    }
                    let redactor = build_catalog_redactor(&st, None, None);
                    broadcast_raw_sse_json(&st, &payload, &redactor);
                }
            })),
        );
        ServerState {
            is_desktop: cfg.is_desktop,
            backend: Mutex::new(backend),
            mudroom_config: Mutex::new(cfg.mudroom_config),
            config_path: Mutex::new(cfg.config_path),
            config_source: Mutex::new(cfg.config_source),
            default_route: Mutex::new(cfg.default_route),
            default_catalog: cfg.default_catalog,
            active_catalog_ctx: Mutex::new(None),
            active_library_path: Mutex::new(initial_lib_path),
            catalog_write_lock: Mutex::new(()),
            cull_sessions: Mutex::new(HashMap::new()),
            agent_runs: Mutex::new(HashMap::new()),
            job_redactors: Mutex::new(HashMap::new()),
            event_sink: cfg.event_sink,
            rpc_dispatcher: dispatcher,
            shutdown: Arc::clone(&shutdown),
        }
    });
    if let Some(default_cat) = default_catalog_for_ctx.as_deref() {
        record_active_catalog_ctx(&state, default_cat);
    }
    state
}

impl MudroomRuntime {
    pub fn start(cfg: RuntimeConfig) -> Result<Self> {
        let shutdown = Arc::new(AtomicBool::new(false));
        let state = build_server_state(cfg, Arc::clone(&shutdown));
        let pump_state = Arc::clone(&state);
        let pump_thread = thread::spawn(move || run_event_pump(&pump_state));
        Ok(Self {
            state,
            shutdown,
            pump_thread: Some(pump_thread),
        })
    }

    pub fn dispatch(&self, mut req: ApiRequest) -> ApiResponse {
        let raw_url = req.raw_url;
        let path = raw_url.split(['?', '#']).next().unwrap_or("/");
        if !path.starts_with("/api/") {
            return ApiResponse::error(404, "unknown API endpoint");
        }
        let body_bytes = std::mem::take(&mut req.body);
        let mut input = ApiBodyInput::Bytes(&body_bytes);
        dispatch_api_input(
            &self.state,
            req.method,
            path,
            &raw_url,
            req.if_none_match.as_deref(),
            &mut input,
        )
    }

    pub fn shutdown(&self) {
        self.shutdown.store(true, Ordering::Release);
    }
}

impl Drop for MudroomRuntime {
    fn drop(&mut self) {
        self.shutdown();
        if let Some(h) = self.pump_thread.take() {
            let _ = h.join();
        }
    }
}

fn build_redactor(
    state: &ServerState,
    cloud: Option<&CloudConfig>,
    nas: Option<&NasConfig>,
    bearer_token_env: Option<&str>,
) -> Redactor {
    let cfg = state
        .mudroom_config
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    let lookup = |k: &str| std::env::var(k).ok();
    let base = Redactor::from_parts(&cfg.cloud, &cfg.nas, bearer_token_env, &[], &lookup);
    match (cloud, nas) {
        (None, None) => base,
        _ => {
            let req_r = Redactor::from_parts(
                cloud.unwrap_or(&cfg.cloud),
                nas.unwrap_or(&cfg.nas),
                bearer_token_env,
                &[],
                &lookup,
            );
            base.merge(req_r)
        }
    }
}

pub(crate) fn record_active_catalog_ctx(state: &ServerState, catalog_path: &str) {
    let clean_path = catalog_path.trim();
    if clean_path.is_empty() {
        return;
    }
    let mut guard = state
        .active_catalog_ctx
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    *guard = Some(clean_path.to_owned());
    let pb = PathBuf::from(clean_path);
    if pb.is_file()
        && pb
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("sqlite") || e.eq_ignore_ascii_case("db"))
    {
        *state
            .active_library_path
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(pb.clone());
        state.rpc_dispatcher.set_default_library_path(Some(pb));
    }
}

pub(crate) fn validate_no_inline_uri_secrets(raw: &str) -> std::result::Result<(), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    let inline_pw = mudroom_core::uri_has_inline_password(trimmed)
        && !url::Url::parse(trimmed).ok().is_some_and(|u| {
            u.password() == Some("[REDACTED]") || u.password() == Some("%5BREDACTED%5D")
        });
    if inline_pw || query_part_has_non_redacted_secret(trimmed) {
        return Err(
            "URI must not contain inline passwords or secret query parameters; use *_env bindings instead"
                .to_owned(),
        );
    }
    Ok(())
}

fn query_part_has_non_redacted_secret(trimmed: &str) -> bool {
    let query_part = trimmed
        .split('#')
        .next()
        .and_then(|before_frag| before_frag.split_once('?').map(|(_, q)| q));
    let keys = [
        "password",
        "pass",
        "sig",
        "signature",
        "x-amz-signature",
        "x-amz-security-token",
        "x-goog-signature",
        "access_token",
        "token",
        "sas",
        "secret",
        "client_secret",
    ];
    if let Some(q) = query_part
        && q.split(['&', ';']).any(|pair| {
            let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
            let k_low = k.trim().to_ascii_lowercase();
            keys.iter().any(|s| *s == k_low)
                && !v.eq_ignore_ascii_case("[REDACTED]")
                && !v.eq_ignore_ascii_case("%5BREDACTED%5D")
        })
    {
        return true;
    }
    let scrubbed = mudroom_ui_core::local_backend::scrub_uri_query_secrets(trimmed);
    if trimmed.contains("[REDACTED]") || trimmed.contains("%5BREDACTED%5D") {
        let candidate = trimmed
            .replace(":[REDACTED]@", "@")
            .replace(":%5BREDACTED%5D@", "@")
            .replace("=[REDACTED]", "=")
            .replace("=%5BREDACTED%5D", "=");
        let candidate_norm = url::Url::parse(&candidate)
            .ok()
            .filter(|u| !candidate.chars().any(char::is_whitespace) && !u.cannot_be_a_base())
            .map(|u| u.to_string())
            .unwrap_or(candidate);
        let rescrubbed = mudroom_ui_core::local_backend::scrub_uri_query_secrets(&candidate_norm);
        return rescrubbed != candidate_norm;
    }
    if let Ok(u) = url::Url::parse(trimmed)
        && !trimmed.chars().any(char::is_whitespace)
        && !u.cannot_be_a_base()
    {
        return scrubbed != u.to_string();
    }
    scrubbed != trimmed
}

pub(crate) fn decode_url_segment(raw: &str) -> String {
    percent_decode_str(raw).decode_utf8_lossy().into_owned()
}

fn parse_and_validate_multi_sources(
    raw_val: &mut serde_json::Value,
) -> std::result::Result<Vec<EndpointUri>, String> {
    let mut out = Vec::new();
    let mut has_sources_field = false;
    if let Some(val) = raw_val.get("sources")
        && !val.is_null()
    {
        has_sources_field = true;
        let raw_list: Vec<String> = serde_json::from_value(val.clone())
            .map_err(|e| format!("invalid `sources` array: {e}"))?;
        if raw_list.is_empty() {
            return Err("`sources` array must not be empty when supplied".to_owned());
        }
        for raw_src in raw_list {
            let trimmed = raw_src.trim();
            validate_no_inline_uri_secrets(trimmed)?;
            let ep = EndpointUri::parse(trimmed)
                .map_err(|e| format!("invalid source URI in `sources`: {e}"))?;
            out.push(ep);
        }
    }
    if let Some(src_val) = raw_val.get("source")
        && !src_val.is_null()
    {
        let raw_src = src_val
            .as_str()
            .ok_or_else(|| "invalid `source`: expected URI string".to_owned())?
            .trim();
        if !raw_src.is_empty() {
            validate_no_inline_uri_secrets(raw_src)?;
            let src_ep =
                EndpointUri::parse(raw_src).map_err(|e| format!("invalid `source` URI: {e}"))?;
            if has_sources_field && out.first() != Some(&src_ep) {
                return Err(
                    "`source` must match `sources[0]` when both `source` and `sources` are supplied"
                        .to_owned(),
                );
            }
        }
    }
    if !out.is_empty()
        && raw_val
            .get("source")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .is_none_or(str::is_empty)
        && let Some(first) = out.first()
        && let Some(obj) = raw_val.as_object_mut()
    {
        obj.insert(
            "source".to_owned(),
            serde_json::Value::String(first.as_str().to_owned()),
        );
    }
    Ok(out)
}

pub(crate) fn build_catalog_redactor(
    state: &ServerState,
    extra_auth_env: Option<&str>,
    catalog_path: Option<&str>,
) -> Redactor {
    build_catalog_redactor_with_lookup(state, extra_auth_env, catalog_path, &|k| {
        std::env::var(k).ok()
    })
}

fn build_catalog_redactor_with_lookup(
    state: &ServerState,
    extra_auth_env: Option<&str>,
    catalog_path: Option<&str>,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Redactor {
    let mut extra_envs: Vec<String> = Vec::new();
    if let Some(env_name) = extra_auth_env.map(str::trim).filter(|s| !s.is_empty()) {
        extra_envs.push(env_name.to_owned());
    }
    let mut candidate_paths: std::collections::BTreeSet<PathBuf> =
        std::collections::BTreeSet::new();
    if let Some(active_path) = state
        .active_catalog_ctx
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
    {
        candidate_paths.insert(PathBuf::from(active_path));
    }
    if let Some(path) = catalog_path.map(str::trim).filter(|s| !s.is_empty()) {
        candidate_paths.insert(PathBuf::from(path));
    }
    if let Some(lib_path) = state
        .active_library_path
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
    {
        candidate_paths.insert(lib_path);
    }
    for path in candidate_paths {
        if path.is_file()
            && let Ok(envs) = mudroom_catalog::LibraryStore::read_repo_remote_auth_envs(&path)
        {
            extra_envs.extend(envs);
        }
    }
    let cfg = state
        .mudroom_config
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    for r in &cfg.library.repo_remotes {
        if let Some(ref ae) = r.auth_env {
            extra_envs.push(ae.clone());
        }
    }
    let extra_refs: Vec<&str> = extra_envs.iter().map(String::as_str).collect();
    Redactor::from_parts(&cfg.cloud, &cfg.nas, None, &extra_refs, lookup)
}

pub(crate) fn scrub_catalog_str(redactor: &Redactor, input: &str) -> String {
    mudroom_ui_core::local_backend::scrub_uri_query_secrets(&redactor.scrub(input))
}

fn scrub_catalog_facets(redactor: &Redactor, facets: &mut mudroom_ui_core::CatalogFacets) {
    for loc in &mut facets.locations {
        loc.name = scrub_catalog_str(redactor, &loc.name);
    }
}

fn scrub_catalog_hits(redactor: &Redactor, hits: &mut [mudroom_ui_core::CatalogAssetRow]) {
    for row in hits {
        for loc in &mut row.locations {
            loc.endpoint = scrub_catalog_str(redactor, &loc.endpoint);
            loc.raw = scrub_catalog_str(redactor, &loc.raw);
        }
    }
}

fn scrub_catalog_conversion_summary(
    redactor: &Redactor,
    summary: &mut mudroom_ui_core::CatalogConversionSummary,
) {
    for d in &mut summary.diagnostics {
        d.message = scrub_catalog_str(redactor, &d.message);
        if let Some(p) = &mut d.path {
            *p = scrub_catalog_str(redactor, p);
        }
    }
    for c in &mut summary.conflicts {
        *c = scrub_catalog_str(redactor, c);
    }
    for w in &mut summary.warnings {
        *w = scrub_catalog_str(redactor, w);
    }
}

fn event_job_id(ev: &BackendEvent) -> Option<(u64, bool)> {
    match ev {
        BackendEvent::Planned { job_id, .. }
        | BackendEvent::PlanCancelled { job_id }
        | BackendEvent::PlanFailed { job_id, .. }
        | BackendEvent::Finished { job_id, .. }
        | BackendEvent::CatalogLoaded { job_id, .. }
        | BackendEvent::CatalogSearchResults { job_id, .. }
        | BackendEvent::CatalogConverted { job_id, .. }
        | BackendEvent::CatalogSynced { job_id, .. }
        | BackendEvent::CatalogFailed { job_id, .. }
        | BackendEvent::MediaPreviewReady { job_id, .. }
        | BackendEvent::MediaPreviewFailed { job_id, .. }
        | BackendEvent::AssetDetailLoaded { job_id, .. }
        | BackendEvent::AssetDetailFailed { job_id, .. } => Some((*job_id, true)),
        BackendEvent::Progress(snap) => Some((snap.job_id, false)),
        BackendEvent::DoctorUpdated(_)
        | BackendEvent::RouteLoaded(_)
        | BackendEvent::CatalogConfigured { .. }
        | BackendEvent::LibraryUpdated { .. }
        | BackendEvent::IoStateUpdated { .. }
        | BackendEvent::CatalogMutated { .. }
        | BackendEvent::EditApplied { .. }
        | BackendEvent::PeopleUpdated { .. }
        | BackendEvent::SettingsUpdated { .. } => None,
    }
}

fn emit_scrubbed_event(state: &ServerState, json: &str) {
    if let Some(sink) = &state.event_sink {
        sink(json);
    }
}

pub(crate) fn broadcast_sse_event(state: &ServerState, mut ev: BackendEvent, redactor: &Redactor) {
    scrub_backend_event(&mut ev, redactor);
    if let Ok(json) = serde_json::to_string(&ev) {
        emit_scrubbed_event(state, &json);
    }
}

pub(crate) fn scrub_json_value(redactor: &Redactor, value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(s) => {
            *s = scrub_catalog_str(redactor, s);
        }
        serde_json::Value::Array(items) => {
            for item in items {
                scrub_json_value(redactor, item);
            }
        }
        serde_json::Value::Object(map) => {
            for v in map.values_mut() {
                scrub_json_value(redactor, v);
            }
        }
        serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {}
    }
}

pub(crate) fn broadcast_raw_sse_json(
    state: &ServerState,
    payload: &serde_json::Value,
    redactor: &Redactor,
) {
    let mut scrubbed = payload.clone();
    scrub_json_value(redactor, &mut scrubbed);
    if let Ok(clean) = serde_json::to_string(&scrubbed) {
        emit_scrubbed_event(state, &clean);
    }
}

fn run_event_pump(state: &ServerState) {
    let poll_interval = Duration::from_millis((PROGRESS_COALESCE_INTERVAL_MS / 2).max(10));
    while !state.shutdown.load(Ordering::Acquire) {
        let events = {
            let mut backend = state.backend.lock().unwrap_or_else(|p| p.into_inner());
            backend.poll_progress()
        };
        if !events.is_empty() {
            let default_redactor = build_redactor(state, None, None, None);
            for mut ev in events {
                let job_redactor = if let Some((jid, is_terminal)) = event_job_id(&ev) {
                    let mut map = state
                        .job_redactors
                        .lock()
                        .unwrap_or_else(|p| p.into_inner());
                    if is_terminal {
                        map.remove(&jid)
                    } else {
                        map.get(&jid).cloned()
                    }
                } else {
                    None
                };
                scrub_backend_event(&mut ev, job_redactor.as_ref().unwrap_or(&default_redactor));
                if let Ok(json) = serde_json::to_string(&ev) {
                    emit_scrubbed_event(state, &json);
                }
            }
        }
        thread::sleep(poll_interval);
    }
}

fn dispatch_api_input(
    state: &Arc<ServerState>,
    method: ApiMethod,
    path: &str,
    raw_url: &str,
    if_none_match: Option<&str>,
    body: &mut ApiBodyInput<'_>,
) -> ApiResponse {
    match (method, path) {
        (ApiMethod::Get, "/api/config") => {
            let redactor = build_catalog_redactor(state, None, None);
            let cfg = state
                .mudroom_config
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            let mut route = crate::ui_api::route_defaults_for_state(state, &cfg, &redactor);
            let stored = state
                .default_route
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            if route.source_input.is_empty() && !stored.source_input.is_empty() {
                route.source_input = stored.source_input;
            }
            if route.dest_inputs.is_empty() && !stored.dest_inputs.is_empty() {
                route.dest_inputs = stored.dest_inputs;
            }
            json_response(200, &route)
        }
        (ApiMethod::Get, "/api/doctor") => {
            let route = state
                .default_route
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            let doc_req = doctor_request_from_query(raw_url, &route);
            match validate_doctor_request(&doc_req) {
                Ok(()) => json_response(200, &evaluate_scrubbed_doctor(state, &doc_req)),
                Err(msg) => {
                    let redactor = build_redactor(
                        state,
                        Some(&doc_req.cloud),
                        Some(&doc_req.nas),
                        doc_req.bearer_token_env.as_deref(),
                    );
                    error_json(400, redactor.scrub(&msg))
                }
            }
        }
        (ApiMethod::Post, "/api/doctor") => {
            let base_redactor = build_redactor(state, None, None, None);
            match read_json_body::<DoctorRequest>(body, 256 * 1024) {
                Ok(doc_req) => match validate_doctor_request(&doc_req) {
                    Ok(()) => json_response(200, &evaluate_scrubbed_doctor(state, &doc_req)),
                    Err(msg) => {
                        let redactor = build_redactor(
                            state,
                            Some(&doc_req.cloud),
                            Some(&doc_req.nas),
                            doc_req.bearer_token_env.as_deref(),
                        );
                        error_json(400, redactor.scrub(&msg))
                    }
                },
                Err((code, msg)) => error_json(code, base_redactor.scrub(&msg)),
            }
        }
        (ApiMethod::Post, "/api/plan") => {
            let base_redactor = build_redactor(state, None, None, None);
            match read_json_body::<serde_json::Value>(body, MAX_JSON_BODY_BYTES) {
                Ok(mut raw_val) => match parse_and_validate_multi_sources(&mut raw_val) {
                    Ok(sources) => match serde_json::from_value::<PlanBackendRequest>(raw_val) {
                        Ok(plan_req) => {
                            let redactor = build_redactor(
                                state,
                                Some(&plan_req.cloud),
                                Some(&plan_req.nas),
                                plan_req.bearer_token_env.as_deref(),
                            );
                            if let Err(msg) = validate_endpoint_configs(
                                &plan_req.cloud,
                                &plan_req.nas,
                                plan_req.bearer_token_env.as_deref(),
                            ) {
                                error_json(400, redactor.scrub(&msg))
                            } else {
                                let mut backend =
                                    state.backend.lock().unwrap_or_else(|p| p.into_inner());
                                let job_res = if sources.len() > 1 {
                                    backend.plan_multi(sources, plan_req)
                                } else {
                                    backend.plan(plan_req)
                                };
                                match job_res {
                                    Ok(job_id) => {
                                        state
                                            .job_redactors
                                            .lock()
                                            .unwrap_or_else(|p| p.into_inner())
                                            .insert(job_id, redactor);
                                        json_response(202, &serde_json::json!({ "job_id": job_id }))
                                    }
                                    Err(err) => error_json(400, redactor.scrub(&err)),
                                }
                            }
                        }
                        Err(e) => {
                            error_json(400, base_redactor.scrub(&format!("invalid JSON: {e}")))
                        }
                    },
                    Err(e) => error_json(400, base_redactor.scrub(&e)),
                },
                Err((code, msg)) => error_json(code, base_redactor.scrub(&msg)),
            }
        }
        (ApiMethod::Post, "/api/transfers") => {
            let base_redactor = build_redactor(state, None, None, None);
            match read_json_body::<serde_json::Value>(body, MAX_JSON_BODY_BYTES) {
                Ok(mut raw_val) => match parse_and_validate_multi_sources(&mut raw_val) {
                    Ok(sources) => {
                        match serde_json::from_value::<TransferBackendRequest>(raw_val) {
                            Ok(tx_req) => {
                                let redactor = build_redactor(
                                    state,
                                    Some(&tx_req.cloud),
                                    Some(&tx_req.nas),
                                    tx_req.bearer_token_env.as_deref(),
                                );
                                if let Err(msg) = validate_endpoint_configs(
                                    &tx_req.cloud,
                                    &tx_req.nas,
                                    tx_req.bearer_token_env.as_deref(),
                                ) {
                                    error_json(400, redactor.scrub(&msg))
                                } else {
                                    let mut backend =
                                        state.backend.lock().unwrap_or_else(|p| p.into_inner());
                                    let job_res = if sources.len() > 1 {
                                        backend.start_transfer_multi(sources, tx_req)
                                    } else {
                                        backend.start_transfer(tx_req)
                                    };
                                    match job_res {
                                        Ok(job_id) => {
                                            state
                                                .job_redactors
                                                .lock()
                                                .unwrap_or_else(|p| p.into_inner())
                                                .insert(job_id, redactor);
                                            json_response(
                                                202,
                                                &serde_json::json!({ "job_id": job_id }),
                                            )
                                        }
                                        Err(err) => error_json(400, redactor.scrub(&err)),
                                    }
                                }
                            }
                            Err(e) => {
                                error_json(400, base_redactor.scrub(&format!("invalid JSON: {e}")))
                            }
                        }
                    }
                    Err(e) => error_json(400, base_redactor.scrub(&e)),
                },
                Err((code, msg)) => error_json(code, base_redactor.scrub(&msg)),
            }
        }
        (ApiMethod::Post, p)
            if p.strip_prefix("/api/transfers/")
                .and_then(|s| s.strip_suffix("/cancel"))
                .is_some() =>
        {
            let id_str = p
                .strip_prefix("/api/transfers/")
                .and_then(|s| s.strip_suffix("/cancel"))
                .unwrap_or("");
            match id_str.parse::<u64>() {
                Ok(job_id) => {
                    let mut backend = state.backend.lock().unwrap_or_else(|p| p.into_inner());
                    backend.cancel(job_id);
                    json_response(200, &serde_json::json!({ "ok": true, "job_id": job_id }))
                }
                Err(_) => error_json(400, format!("invalid job id '{id_str}'")),
            }
        }
        (ApiMethod::Get, "/api/catalog/config") => {
            let redactor = build_catalog_redactor(state, None, state.default_catalog.as_deref());
            let clean_catalog = state
                .default_catalog
                .as_deref()
                .map(|p| scrub_catalog_str(&redactor, p));
            json_response(
                200,
                &serde_json::json!({
                    "catalog_path": clean_catalog,
                }),
            )
        }
        (ApiMethod::Post, "/api/catalog/open") => {
            let base_redactor = build_catalog_redactor(state, None, None);
            match read_json_body::<CatalogOpenRequest>(body, MAX_JSON_BODY_BYTES) {
                Ok(open_req) => {
                    let redactor =
                        build_catalog_redactor(state, None, Some(&open_req.catalog_path));
                    let handle = {
                        let backend = state.backend.lock().unwrap_or_else(|p| p.into_inner());
                        backend.catalog_handle()
                    };
                    match handle.open(&open_req) {
                        Ok(mut out) => {
                            record_active_catalog_ctx(state, &open_req.catalog_path);
                            if let Some(st) = &mut out.checkout_status
                                && let Some(hub) = &mut st.hub_uri
                            {
                                *hub = scrub_catalog_str(&redactor, hub);
                            }
                            scrub_catalog_hits(&redactor, &mut out.hits);
                            scrub_catalog_facets(&redactor, &mut out.facets);
                            json_response(200, &out)
                        }
                        Err(err) => error_json(400, scrub_catalog_str(&redactor, &err)),
                    }
                }
                Err((code, msg)) => error_json(code, scrub_catalog_str(&base_redactor, &msg)),
            }
        }
        (ApiMethod::Post, "/api/catalog/search") => {
            let base_redactor = build_catalog_redactor(state, None, None);
            match read_json_body::<CatalogSearchRequest>(body, MAX_JSON_BODY_BYTES) {
                Ok(search_req) => {
                    let redactor =
                        build_catalog_redactor(state, None, Some(&search_req.catalog_path));
                    let handle = {
                        let backend = state.backend.lock().unwrap_or_else(|p| p.into_inner());
                        backend.catalog_handle()
                    };
                    match handle.search(&search_req) {
                        Ok(mut out) => {
                            record_active_catalog_ctx(state, &search_req.catalog_path);
                            out.query = scrub_catalog_str(&redactor, &out.query);
                            scrub_catalog_hits(&redactor, &mut out.hits);
                            if let Some(facets) = &mut out.facets {
                                scrub_catalog_facets(&redactor, facets);
                            }
                            json_response(200, &out)
                        }
                        Err(err) => error_json(400, scrub_catalog_str(&redactor, &err)),
                    }
                }
                Err((code, msg)) => error_json(code, scrub_catalog_str(&base_redactor, &msg)),
            }
        }
        (ApiMethod::Post, "/api/catalog/facets") => {
            let base_redactor = build_catalog_redactor(state, None, None);
            match read_json_body::<CatalogOpenRequest>(body, MAX_JSON_BODY_BYTES) {
                Ok(open_req) => {
                    let redactor =
                        build_catalog_redactor(state, None, Some(&open_req.catalog_path));
                    let handle = {
                        let backend = state.backend.lock().unwrap_or_else(|p| p.into_inner());
                        backend.catalog_handle()
                    };
                    match handle.facets(&open_req) {
                        Ok(mut facets) => {
                            record_active_catalog_ctx(state, &open_req.catalog_path);
                            scrub_catalog_facets(&redactor, &mut facets);
                            json_response(200, &facets)
                        }
                        Err(err) => error_json(400, scrub_catalog_str(&redactor, &err)),
                    }
                }
                Err((code, msg)) => error_json(code, scrub_catalog_str(&base_redactor, &msg)),
            }
        }
        (ApiMethod::Post, "/api/catalog/convert") => {
            let redactor = build_catalog_redactor(state, None, None);
            match read_json_body::<CatalogConvertRequest>(body, MAX_JSON_BODY_BYTES) {
                Ok(conv_req) => {
                    let handle = {
                        let backend = state.backend.lock().unwrap_or_else(|p| p.into_inner());
                        backend.catalog_handle()
                    };
                    match handle.convert(&conv_req) {
                        Ok(mut summary) => {
                            scrub_catalog_conversion_summary(&redactor, &mut summary);
                            json_response(200, &summary)
                        }
                        Err(err) => error_json(400, scrub_catalog_str(&redactor, &err)),
                    }
                }
                Err((code, msg)) => error_json(code, scrub_catalog_str(&redactor, &msg)),
            }
        }
        (ApiMethod::Post, "/api/catalog/sync") => {
            let base_redactor = build_catalog_redactor(state, None, None);
            match read_json_body::<CatalogSyncRequest>(body, MAX_JSON_BODY_BYTES) {
                Ok(sync_req) => {
                    let redactor =
                        build_catalog_redactor(state, None, Some(&sync_req.catalog_path));
                    let handle = {
                        let backend = state.backend.lock().unwrap_or_else(|p| p.into_inner());
                        backend.catalog_handle()
                    };
                    match handle.sync(&sync_req) {
                        Ok(mut out) => {
                            record_active_catalog_ctx(state, &sync_req.catalog_path);
                            out.sync.hub_uri = scrub_catalog_str(&redactor, &out.sync.hub_uri);
                            if let Some(st) = &mut out.checkout_status
                                && let Some(hub) = &mut st.hub_uri
                            {
                                *hub = scrub_catalog_str(&redactor, hub);
                            }
                            scrub_catalog_hits(&redactor, &mut out.hits);
                            scrub_catalog_facets(&redactor, &mut out.facets);
                            json_response(200, &out)
                        }
                        Err(err) => error_json(400, scrub_catalog_str(&redactor, &err)),
                    }
                }
                Err((code, msg)) => error_json(code, scrub_catalog_str(&base_redactor, &msg)),
            }
        }
        (ApiMethod::Get, p) if p.starts_with("/api/media/") => {
            handle_media_request(state, p, raw_url, if_none_match)
        }
        _ => crate::ui_api::dispatch_extended_api(state, method, path, raw_url, body)
            .unwrap_or_else(|| error_json(404, "unknown API endpoint")),
    }
}

fn validate_endpoint_configs(
    cloud: &CloudConfig,
    nas: &NasConfig,
    bearer_token_env: Option<&str>,
) -> std::result::Result<(), String> {
    cloud.validate().map_err(|e| e.to_string())?;
    nas.validate().map_err(|e| e.to_string())?;
    if let Some(env_name) = bearer_token_env {
        validate_env_name(env_name).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn validate_doctor_request(req: &DoctorRequest) -> std::result::Result<(), String> {
    validate_endpoint_configs(&req.cloud, &req.nas, req.bearer_token_env.as_deref())
}

fn evaluate_scrubbed_doctor(state: &ServerState, req: &DoctorRequest) -> DoctorSummary {
    let mut summary = {
        let backend = state.backend.lock().unwrap_or_else(|p| p.into_inner());
        backend.doctor_summary(req)
    };
    let redactor = build_redactor(
        state,
        Some(&req.cloud),
        Some(&req.nas),
        req.bearer_token_env.as_deref(),
    );
    for ep in &mut summary.endpoints {
        ep.uri = redactor.scrub(&ep.uri);
        ep.detail = redactor.scrub(&ep.detail);
    }
    summary
}

fn scrub_backend_event(ev: &mut BackendEvent, redactor: &Redactor) {
    match ev {
        BackendEvent::PlanFailed { error, .. } => {
            *error = redactor.scrub(error);
        }
        BackendEvent::Progress(snap) | BackendEvent::Finished { snapshot: snap, .. } => {
            snap.status_message = redactor.scrub(&snap.status_message);
            for lane in &mut snap.lanes {
                lane.dest_uri = redactor.scrub(&lane.dest_uri);
                if let Some(err) = &mut lane.last_error {
                    *err = redactor.scrub(err);
                }
            }
            for err in &mut snap.recent_errors {
                err.dest_uri = redactor.scrub(&err.dest_uri);
                err.message = redactor.scrub(&err.message);
            }
        }
        BackendEvent::Planned { .. }
        | BackendEvent::PlanCancelled { .. }
        | BackendEvent::DoctorUpdated(_)
        | BackendEvent::RouteLoaded(_)
        | BackendEvent::CatalogConfigured { .. }
        | BackendEvent::CatalogMutated { .. }
        | BackendEvent::EditApplied { .. }
        | BackendEvent::PeopleUpdated { .. } => {}
        BackendEvent::LibraryUpdated { library_path } => {
            *library_path = scrub_catalog_str(redactor, library_path);
        }
        BackendEvent::IoStateUpdated { scope } => {
            *scope = scrub_catalog_str(redactor, scope);
        }
        BackendEvent::SettingsUpdated { config_path, .. } => {
            if let Some(p) = config_path {
                *p = scrub_catalog_str(redactor, p);
            }
        }
        BackendEvent::CatalogLoaded {
            hits,
            facets,
            checkout_status,
            ..
        } => {
            scrub_catalog_hits(redactor, hits);
            scrub_catalog_facets(redactor, facets);
            if let Some(st) = checkout_status
                && let Some(hub) = &mut st.hub_uri
            {
                *hub = scrub_catalog_str(redactor, hub);
            }
        }
        BackendEvent::CatalogSearchResults {
            query,
            hits,
            facets,
            ..
        } => {
            *query = scrub_catalog_str(redactor, query);
            scrub_catalog_hits(redactor, hits);
            if let Some(f) = facets {
                scrub_catalog_facets(redactor, f);
            }
        }
        BackendEvent::CatalogConverted { report, .. } => {
            scrub_catalog_conversion_summary(redactor, report);
        }
        BackendEvent::CatalogSynced {
            sync,
            checkout_status,
            hits,
            facets,
            ..
        } => {
            sync.hub_uri = scrub_catalog_str(redactor, &sync.hub_uri);
            scrub_catalog_hits(redactor, hits);
            scrub_catalog_facets(redactor, facets);
            if let Some(st) = checkout_status
                && let Some(hub) = &mut st.hub_uri
            {
                *hub = scrub_catalog_str(redactor, hub);
            }
        }
        BackendEvent::CatalogFailed { error, .. } => {
            *error = scrub_catalog_str(redactor, error);
        }
        BackendEvent::MediaPreviewReady { status, .. } => {
            if let MediaPreviewStatus::OfflinePlaceholder {
                offline_locations,
                message,
                ..
            } = status
            {
                for loc in offline_locations {
                    *loc = scrub_catalog_str(redactor, loc);
                }
                *message = scrub_catalog_str(redactor, message);
            }
        }
        BackendEvent::MediaPreviewFailed { error, .. }
        | BackendEvent::AssetDetailFailed { error, .. } => {
            *error = scrub_catalog_str(redactor, error);
        }
        BackendEvent::AssetDetailLoaded { detail, .. } => {
            for loc in &mut detail.asset.locations {
                loc.endpoint = scrub_catalog_str(redactor, &loc.endpoint);
                loc.raw = scrub_catalog_str(redactor, &loc.raw);
            }
            for loc in &mut detail.offline_locations {
                *loc = scrub_catalog_str(redactor, loc);
            }
        }
    }
}

fn doctor_request_from_query(raw_url: &str, defaults: &RouteBuilderState) -> DoctorRequest {
    let Some((_, query)) = raw_url.split_once('?') else {
        return defaults.to_doctor_request();
    };
    let mut source: Option<String> = None;
    let mut destinations: Vec<String> = Vec::new();
    let mut bearer_token_env: Option<String> = None;
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let k_plus = k.replace('+', " ");
        let v_plus = v.replace('+', " ");
        let k_dec = percent_decode_str(&k_plus).decode_utf8_lossy();
        let v_dec = percent_decode_str(&v_plus).decode_utf8_lossy();
        match k_dec.as_ref() {
            "source" if !v_dec.trim().is_empty() => source = Some(v_dec.into_owned()),
            "dest" if !v_dec.trim().is_empty() => destinations.push(v_dec.into_owned()),
            "bearer_token_env" if !v_dec.trim().is_empty() => {
                bearer_token_env = Some(v_dec.trim().to_owned());
            }
            _ => {}
        }
    }
    DoctorRequest {
        source: source.unwrap_or_else(|| defaults.source_input.clone()),
        destinations: if destinations.is_empty() {
            defaults.dest_inputs.clone()
        } else {
            destinations
        },
        cloud: defaults.cloud.clone(),
        nas: defaults.nas.clone(),
        bearer_token_env: bearer_token_env.or_else(|| defaults.bearer_token_env.clone()),
    }
}

pub(crate) fn parse_query_params(raw_url: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let without_frag = raw_url.split('#').next().unwrap_or(raw_url);
    let Some((_, query)) = without_frag.split_once('?') else {
        return map;
    };
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let k_plus = k.replace('+', " ");
        let v_plus = v.replace('+', " ");
        let k_dec = percent_decode_str(&k_plus).decode_utf8_lossy().into_owned();
        let v_dec = percent_decode_str(&v_plus).decode_utf8_lossy().into_owned();
        map.insert(k_dec, v_dec);
    }
    map
}

fn strip_weak_etag(s: &str) -> &str {
    let t = s.trim();
    t.strip_prefix("W/").unwrap_or(t).trim()
}

fn etag_matches(if_none_match: &str, etag: &str) -> bool {
    let target = strip_weak_etag(etag);
    if_none_match.split(',').any(|cand| {
        let c = cand.trim();
        c == "*" || c == etag || strip_weak_etag(c) == target
    })
}

fn cacheable_json_response(status: u16, payload: &impl Serialize, etag: &str) -> ApiResponse {
    let body = serde_json::to_vec(payload).unwrap_or_else(|_| b"{}".to_vec());
    ApiResponse {
        status,
        content_type: "application/json; charset=utf-8".to_owned(),
        headers: vec![
            ("ETag".to_owned(), etag.to_owned()),
            (
                "Cache-Control".to_owned(),
                "private, max-age=300".to_owned(),
            ),
            ("X-Content-Type-Options".to_owned(), "nosniff".to_owned()),
        ],
        body,
    }
}

fn handle_media_request(
    state: &Arc<ServerState>,
    path: &str,
    raw_url: &str,
    if_none_match: Option<&str>,
) -> ApiResponse {
    let redactor = build_catalog_redactor(state, None, None);
    let rest = path.strip_prefix("/api/media/").unwrap_or("");
    let Some((kind, raw_id)) = rest.split_once('/') else {
        return error_json(404, "unknown media endpoint");
    };
    let asset_id = raw_id.trim();
    if asset_id.is_empty()
        || asset_id.contains('/')
        || asset_id.contains('\\')
        || asset_id.contains("..")
        || asset_id.bytes().any(|b| b.is_ascii_control())
    {
        return error_json(400, "invalid media asset_id");
    }

    let handle = {
        let backend = state.backend.lock().unwrap_or_else(|p| p.into_inner());
        backend.catalog_handle()
    };

    if kind == "detail" {
        return match handle.asset_detail(asset_id) {
            Ok(mut detail) => {
                for loc in &mut detail.asset.locations {
                    loc.endpoint = scrub_catalog_str(&redactor, &loc.endpoint);
                    loc.raw = scrub_catalog_str(&redactor, &loc.raw);
                }
                for loc in &mut detail.offline_locations {
                    *loc = scrub_catalog_str(&redactor, loc);
                }
                let body = serde_json::to_vec(&detail).unwrap_or_else(|_| b"{}".to_vec());
                let digest = mudroom_io::hash_bytes(&body);
                let detail_etag = format!("W/\"detail-{}-{}\"", asset_id, digest.short_hex_8());
                if let Some(inm) = if_none_match
                    && etag_matches(inm, &detail_etag)
                {
                    ApiResponse::empty(304)
                        .with_header("ETag", detail_etag)
                        .with_header("Cache-Control", "private, max-age=60")
                        .with_header("X-Content-Type-Options", "nosniff")
                } else {
                    ApiResponse::bytes(200, "application/json; charset=utf-8", body)
                        .with_header("ETag", detail_etag)
                        .with_header("Cache-Control", "private, max-age=60")
                        .with_header("X-Content-Type-Options", "nosniff")
                }
            }
            Err(err) => {
                let status = if err.contains("not found") || err.contains("no catalog") {
                    404
                } else {
                    400
                };
                error_json(status, scrub_catalog_str(&redactor, &err))
            }
        };
    }

    let params = parse_query_params(raw_url);
    let default_tier = match kind {
        "thumb" => PreviewTier::EmbeddedThumb,
        "preview" => PreviewTier::ScreenPreview1280,
        "full" => PreviewTier::HighRes2560,
        _ => return error_json(404, "unknown media tier endpoint"),
    };
    let tier = match params.get("tier") {
        Some(raw) => match PreviewTier::from_query_param(raw) {
            Some(t) => t,
            None => return error_json(400, format!("invalid media tier '{raw}'")),
        },
        None => default_tier,
    };
    let frame_epoch = params
        .get("frame_epoch")
        .and_then(|v| v.trim().parse::<u64>().ok())
        .unwrap_or(0);
    let stream_id = params.get("stream_id").map(String::as_str);
    let (want_json, target_fmt) = match params.get("format").map(|s| s.trim()) {
        None | Some("") => (false, None),
        Some(raw) if raw.eq_ignore_ascii_case("json") => (true, None),
        Some(raw) => match PreviewOutputFormat::from_query_param(raw) {
            Some(fmt) => (false, Some(fmt)),
            None => return error_json(400, format!("invalid media format '{raw}'")),
        },
    };

    match handle.render_encoded_preview_for_stream(asset_id, tier, frame_epoch, stream_id) {
        Ok(MediaEncodedOutcome::Superseded) => ApiResponse::empty(204)
            .with_header("X-Mudroom-Superseded", "true")
            .with_header("Cache-Control", "no-store"),
        Ok(MediaEncodedOutcome::OfflinePlaceholder {
            mut offline_locations,
            message,
        }) => {
            for loc in &mut offline_locations {
                *loc = scrub_catalog_str(&redactor, loc);
            }
            let msg = scrub_catalog_str(&redactor, &message);
            json_response(
                404,
                &serde_json::json!({
                    "offline": true,
                    "asset_id": asset_id,
                    "tier": tier,
                    "offline_locations": offline_locations,
                    "message": msg,
                }),
            )
        }
        Ok(MediaEncodedOutcome::Hit(entry)) => {
            let out_etag = if want_json {
                format!("{}-json\"", entry.etag.trim_end_matches('"'))
            } else if let Some(fmt) = target_fmt {
                if entry.content_type == fmt.content_type() {
                    entry.etag.clone()
                } else {
                    format!(
                        "{}-{}\"",
                        entry.etag.trim_end_matches('"'),
                        fmt.query_param()
                    )
                }
            } else {
                entry.etag.clone()
            };

            if let Some(inm) = if_none_match
                && etag_matches(inm, &out_etag)
            {
                return ApiResponse::empty(304)
                    .with_header("ETag", out_etag)
                    .with_header("Cache-Control", "private, max-age=300")
                    .with_header("X-Content-Type-Options", "nosniff");
            }

            let (out_bytes, out_ct) = if let Some(fmt) = target_fmt {
                if entry.content_type == fmt.content_type() {
                    (entry.encoded_bytes, entry.content_type)
                } else {
                    match encode_preview_entry_as(&entry, fmt) {
                        Ok(pair) => pair,
                        Err(err) => return error_json(500, scrub_catalog_str(&redactor, &err)),
                    }
                }
            } else {
                (entry.encoded_bytes, entry.content_type)
            };

            if want_json {
                return cacheable_json_response(
                    200,
                    &serde_json::json!({
                        "data_b64": encode_base64(&out_bytes),
                        "content_type": out_ct,
                        "width": entry.width,
                        "height": entry.height,
                        "color_space": entry.color_space,
                        "from_surrogate": entry.from_surrogate,
                        "source_label": entry.source_label,
                        "etag": out_etag,
                    }),
                    &out_etag,
                )
                .with_header("X-Mudroom-Frame-Epoch", frame_epoch.to_string())
                .with_header("X-Mudroom-Preview-Tier", tier.query_param());
            }

            let mut resp = ApiResponse::bytes(200, out_ct, out_bytes)
                .with_header("ETag", out_etag)
                .with_header("Cache-Control", "private, max-age=300")
                .with_header("X-Content-Type-Options", "nosniff")
                .with_header("X-Mudroom-Frame-Epoch", frame_epoch.to_string())
                .with_header("X-Mudroom-Preview-Tier", tier.query_param())
                .with_header("X-Mudroom-Color-Space", entry.color_space)
                .with_header("X-Mudroom-Width", entry.width.to_string())
                .with_header("X-Mudroom-Height", entry.height.to_string())
                .with_header(
                    "X-Mudroom-Surrogate",
                    if entry.from_surrogate {
                        "true"
                    } else {
                        "false"
                    },
                );
            if let Some(src) = entry.source_label.as_deref() {
                resp.add_header("X-Mudroom-Source", src);
            }
            resp
        }
        Err(err) => {
            let status = if err.contains("not found") || err.contains("no catalog") {
                404
            } else {
                400
            };
            error_json(status, scrub_catalog_str(&redactor, &err))
        }
    }
}

pub(crate) fn read_json_body<T: serde::de::DeserializeOwned>(
    input: &mut ApiBodyInput<'_>,
    max_bytes: usize,
) -> std::result::Result<T, (u16, String)> {
    match input {
        ApiBodyInput::Bytes(bytes) => {
            if bytes.len() > max_bytes {
                return Err((413, format!("request body exceeds {max_bytes} bytes")));
            }
            serde_json::from_slice(bytes).map_err(|e| (400, format!("invalid JSON: {e}")))
        }
    }
}

pub(crate) fn read_optional_json_body<T: serde::de::DeserializeOwned + Default>(
    input: &mut ApiBodyInput<'_>,
    max_bytes: usize,
) -> std::result::Result<T, (u16, String)> {
    match input {
        ApiBodyInput::Bytes([]) => Ok(T::default()),
        _ => read_json_body(input, max_bytes),
    }
}

pub(crate) fn write_upload_body(
    input: &mut ApiBodyInput<'_>,
    dest: &mut fs::File,
    max_bytes: u64,
) -> std::result::Result<u64, (u16, String)> {
    let mut writer = std::io::BufWriter::new(dest);
    let written = match input {
        ApiBodyInput::Bytes(bytes) => {
            let n = bytes.len() as u64;
            if n > max_bytes {
                return Err((413, "uploaded file exceeds 256 MiB limit".to_owned()));
            }
            writer.write_all(bytes).map_err(|e| (400, e.to_string()))?;
            n
        }
    };
    writer.flush().map_err(|e| (400, e.to_string()))?;
    Ok(written)
}

pub(crate) fn json_response(status: u16, payload: &impl Serialize) -> ApiResponse {
    ApiResponse::json(status, payload)
}

pub(crate) fn error_json(status: u16, msg: impl Into<String>) -> ApiResponse {
    ApiResponse::error(status, msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_unit_helpers_and_validation() {
        assert!(validate_no_inline_uri_secrets("").is_ok());
        assert!(validate_no_inline_uri_secrets("s3://bucket/path").is_ok());
        assert!(validate_no_inline_uri_secrets("sftp://user:[REDACTED]@host/dir").is_ok());
        assert!(validate_no_inline_uri_secrets("sftp://user:pw@host/dir").is_err());
        assert!(validate_no_inline_uri_secrets("https://host/obj?token=abc123").is_err());

        let mut tmp_file = tempfile::NamedTempFile::new().unwrap();
        let mut too_big = ApiBodyInput::Bytes(b"0123456789abcdef");
        let err = write_upload_body(&mut too_big, tmp_file.as_file_mut(), 8).unwrap_err();
        assert_eq!(err.0, 413);
    }

    #[test]
    fn runtime_dispatches_doctor_plan_transfer_catalog_and_media() {
        let tmp = tempfile::TempDir::new().unwrap();
        let src_a = tmp.path().join("src_a");
        let src_b = tmp.path().join("src_b");
        let dst = tmp.path().join("dst");
        let conv_dst = tmp.path().join("conv_out.xmp");
        let lib_path = tmp.path().join("lib.sqlite");
        fs::create_dir_all(&src_a).unwrap();
        fs::create_dir_all(&src_b).unwrap();
        fs::create_dir_all(&dst).unwrap();

        let mut rgba = vec![0u8; 32 * 24 * 4];
        for px in rgba.as_chunks_mut::<4>().0 {
            px[0] = 120;
            px[1] = 140;
            px[2] = 180;
            px[3] = 255;
        }
        let png =
            mudroom_ui_core::encode_rgba8_to_png_with_icc(32, 24, &rgba, false, None).unwrap();
        fs::write(src_a.join("photo_a.png"), &png).unwrap();
        fs::write(src_b.join("photo_b.png"), &png).unwrap();

        let store = mudroom_catalog::LibraryStore::init(
            &lib_path,
            mudroom_catalog::LibraryInitOptions::default(),
        )
        .unwrap();
        let mut cat_st = store.load_state().unwrap();
        let actor = store.actor_id().unwrap();
        let (evs, _) = mudroom_catalog::ingest_paths_into_state(
            &mut cat_st,
            &actor,
            &[src_a.join("photo_a.png")],
            &mudroom_catalog::IngestOptions::default(),
        )
        .unwrap();
        store.append_events(&evs).unwrap();

        let events: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let events_sink = Arc::clone(&events);
        let rt = MudroomRuntime::start(RuntimeConfig {
            mudroom_config: MudroomConfig::default(),
            config_path: None,
            config_source: "none".to_owned(),
            default_route: RouteBuilderState::default(),
            default_catalog: Some(lib_path.display().to_string()),
            is_desktop: true,
            event_sink: Some(Arc::new(move |json| {
                events_sink
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(json.to_owned());
            })),
        })
        .unwrap();

        assert_eq!(
            rt.dispatch(ApiRequest {
                method: ApiMethod::Get,
                raw_url: "/api/catalog/config".to_owned(),
                if_none_match: None,
                body: Vec::new(),
            })
            .status,
            200
        );

        let open_r = rt.dispatch(ApiRequest {
            method: ApiMethod::Post,
            raw_url: "/api/catalog/open".to_owned(),
            if_none_match: None,
            body: serde_json::to_vec(&serde_json::json!({
                "catalog_path": lib_path.display().to_string()
            }))
            .unwrap(),
        });
        assert_eq!(open_r.status, 200);
        let open_v: serde_json::Value = serde_json::from_slice(&open_r.body).unwrap();
        let aid = open_v["hits"][0]["asset_id"].as_str().unwrap().to_owned();

        assert_eq!(
            rt.dispatch(ApiRequest {
                method: ApiMethod::Post,
                raw_url: "/api/catalog/search".to_owned(),
                if_none_match: None,
                body: serde_json::to_vec(&serde_json::json!({
                    "catalog_path": lib_path.display().to_string(),
                    "query": "",
                }))
                .unwrap(),
            })
            .status,
            200
        );
        assert_eq!(
            rt.dispatch(ApiRequest {
                method: ApiMethod::Post,
                raw_url: "/api/catalog/facets".to_owned(),
                if_none_match: None,
                body: serde_json::to_vec(&serde_json::json!({
                    "catalog_path": lib_path.display().to_string()
                }))
                .unwrap(),
            })
            .status,
            200
        );
        assert_eq!(
            rt.dispatch(ApiRequest {
                method: ApiMethod::Post,
                raw_url: "/api/catalog/open".to_owned(),
                if_none_match: None,
                body: serde_json::to_vec(&serde_json::json!({ "catalog_path": "" })).unwrap(),
            })
            .status,
            400
        );
        assert_eq!(
            rt.dispatch(ApiRequest {
                method: ApiMethod::Post,
                raw_url: "/api/catalog/convert".to_owned(),
                if_none_match: None,
                body: serde_json::to_vec(&serde_json::json!({
                    "from": "canonical",
                    "to": "xmp",
                    "source": lib_path.display().to_string(),
                    "dest": conv_dst.display().to_string(),
                }))
                .unwrap(),
            })
            .status,
            400
        );
        assert_eq!(
            rt.dispatch(ApiRequest {
                method: ApiMethod::Post,
                raw_url: "/api/catalog/sync".to_owned(),
                if_none_match: None,
                body: serde_json::to_vec(&serde_json::json!({
                    "catalog_path": lib_path.display().to_string()
                }))
                .unwrap(),
            })
            .status,
            400
        );

        assert_eq!(
            rt.dispatch(ApiRequest {
                method: ApiMethod::Get,
                raw_url: format!(
                    "/api/doctor?source=file://{}&dest=file://{}",
                    src_a.display(),
                    dst.display()
                ),
                if_none_match: None,
                body: Vec::new(),
            })
            .status,
            200
        );
        let valid_doc =
            serde_json::to_vec(&RouteBuilderState::default().to_doctor_request()).unwrap();
        assert_eq!(
            rt.dispatch(ApiRequest {
                method: ApiMethod::Post,
                raw_url: "/api/doctor".to_owned(),
                if_none_match: None,
                body: valid_doc,
            })
            .status,
            200
        );
        assert_eq!(
            rt.dispatch(ApiRequest {
                method: ApiMethod::Post,
                raw_url: "/api/doctor".to_owned(),
                if_none_match: None,
                body: br#"{"bearer_token_env":"bad env!"}"#.to_vec(),
            })
            .status,
            400
        );

        let plan_req_struct = PlanBackendRequest {
            source: EndpointUri::parse(&format!("file://{}", src_a.display())).unwrap(),
            destinations: vec![EndpointUri::parse(&format!("file://{}", dst.display())).unwrap()],
            mode: mudroom_core::TransferMode::Copy,
            transform: mudroom_core::PathTransformConfig::default(),
            transport: mudroom_core::ResourcePreset::Balanced.config(),
            cloud: CloudConfig::default(),
            nas: NasConfig::default(),
            bearer_token_env: None,
            db_path: None,
            resume: false,
            probe_headers: false,
        };
        let mut plan_body = serde_json::to_value(&plan_req_struct).unwrap();
        plan_body["sources"] = serde_json::json!([
            format!("file://{}", src_a.display()),
            format!("file://{}", src_b.display())
        ]);
        let plan_r = rt.dispatch(ApiRequest {
            method: ApiMethod::Post,
            raw_url: "/api/plan".to_owned(),
            if_none_match: None,
            body: serde_json::to_vec(&plan_body).unwrap(),
        });
        assert_eq!(plan_r.status, 202);
        let plan_v: serde_json::Value = serde_json::from_slice(&plan_r.body).unwrap();
        let jid = plan_v["job_id"].as_u64().unwrap();

        assert_eq!(
            rt.dispatch(ApiRequest {
                method: ApiMethod::Post,
                raw_url: format!("/api/transfers/{jid}/cancel"),
                if_none_match: None,
                body: b"{}".to_vec(),
            })
            .status,
            200
        );
        assert_eq!(
            rt.dispatch(ApiRequest {
                method: ApiMethod::Post,
                raw_url: "/api/transfers/notanumber/cancel".to_owned(),
                if_none_match: None,
                body: b"{}".to_vec(),
            })
            .status,
            400
        );

        let tx_req_struct = TransferBackendRequest {
            source: EndpointUri::parse(&format!("file://{}", src_a.display())).unwrap(),
            destinations: vec![EndpointUri::parse(&format!("file://{}", dst.display())).unwrap()],
            mode: mudroom_core::TransferMode::Copy,
            transform: mudroom_core::PathTransformConfig::default(),
            transport: mudroom_core::ResourcePreset::Balanced.config(),
            cloud: CloudConfig::default(),
            nas: NasConfig::default(),
            bearer_token_env: None,
            db_path: None,
            resume: false,
            entries: None,
        };
        assert_eq!(
            rt.dispatch(ApiRequest {
                method: ApiMethod::Post,
                raw_url: "/api/transfers".to_owned(),
                if_none_match: None,
                body: serde_json::to_vec(&tx_req_struct).unwrap(),
            })
            .status,
            202
        );

        let det_r = rt.dispatch(ApiRequest {
            method: ApiMethod::Get,
            raw_url: format!("/api/media/detail/{aid}"),
            if_none_match: None,
            body: Vec::new(),
        });
        assert_eq!(det_r.status, 200);
        let det_etag = det_r
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("ETag"))
            .map(|(_, v)| v.clone())
            .unwrap();
        assert_eq!(
            rt.dispatch(ApiRequest {
                method: ApiMethod::Get,
                raw_url: format!("/api/media/detail/{aid}"),
                if_none_match: Some(det_etag),
                body: Vec::new(),
            })
            .status,
            304
        );

        let prev_r = rt.dispatch(ApiRequest {
            method: ApiMethod::Get,
            raw_url: format!("/api/media/preview/{aid}?format=json"),
            if_none_match: None,
            body: Vec::new(),
        });
        assert_eq!(prev_r.status, 200);
        let prev_etag = prev_r
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("ETag"))
            .map(|(_, v)| v.clone())
            .unwrap();
        assert_eq!(
            rt.dispatch(ApiRequest {
                method: ApiMethod::Get,
                raw_url: format!("/api/media/preview/{aid}?format=json"),
                if_none_match: Some(prev_etag),
                body: Vec::new(),
            })
            .status,
            304
        );
        assert_eq!(
            rt.dispatch(ApiRequest {
                method: ApiMethod::Get,
                raw_url: format!("/api/media/full/{aid}?format=jpeg"),
                if_none_match: None,
                body: Vec::new(),
            })
            .status,
            200
        );
        assert_eq!(
            rt.dispatch(ApiRequest {
                method: ApiMethod::Get,
                raw_url: format!("/api/media/thumb/{aid}?tier=bogus"),
                if_none_match: None,
                body: Vec::new(),
            })
            .status,
            400
        );
        assert_eq!(
            rt.dispatch(ApiRequest {
                method: ApiMethod::Get,
                raw_url: format!("/api/media/thumb/{aid}?format=bmp"),
                if_none_match: None,
                body: Vec::new(),
            })
            .status,
            400
        );
        assert_eq!(
            rt.dispatch(ApiRequest {
                method: ApiMethod::Get,
                raw_url: format!("/api/media/unknown/{aid}"),
                if_none_match: None,
                body: Vec::new(),
            })
            .status,
            404
        );
        assert_eq!(
            rt.dispatch(ApiRequest {
                method: ApiMethod::Get,
                raw_url: "/api/media/thumb/..%2Fsecret".to_owned(),
                if_none_match: None,
                body: Vec::new(),
            })
            .status,
            400
        );

        // frame_epoch cancellation: newer epoch succeeds (200), stale epoch cancels (204).
        let ep_ok = rt.dispatch(ApiRequest {
            method: ApiMethod::Get,
            raw_url: format!("/api/media/preview/{aid}?stream_id=test-s&frame_epoch=5"),
            if_none_match: None,
            body: Vec::new(),
        });
        assert_eq!(ep_ok.status, 200);
        assert_eq!(
            rt.dispatch(ApiRequest {
                method: ApiMethod::Get,
                raw_url: format!("/api/media/preview/{aid}?stream_id=test-s&frame_epoch=3"),
                if_none_match: None,
                body: Vec::new(),
            })
            .status,
            204
        );

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while events.lock().unwrap_or_else(|p| p.into_inner()).is_empty()
            && std::time::Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!events.lock().unwrap_or_else(|p| p.into_inner()).is_empty());

        let mut job_ev = BackendEvent::PlanFailed {
            job_id: 99,
            error: "https://user:SuperSecretToken99@host.example/path".to_owned(),
        };
        let job_redactor = Redactor::from_parts(
            &CloudConfig::default(),
            &NasConfig::default(),
            None,
            &[],
            &|_| None,
        );
        scrub_backend_event(&mut job_ev, &job_redactor);
        let scrubbed_ev_json = serde_json::to_string(&job_ev).unwrap();
        assert!(!scrubbed_ev_json.contains("SuperSecretToken99"));
        assert!(scrubbed_ev_json.contains("[REDACTED]"));
    }

    #[test]
    fn build_catalog_redactor_preserves_foreign_files_and_scrubs_library_auth_envs() {
        let dir = tempfile::TempDir::new().unwrap();
        let foreign_lrcat = dir.path().join("shoot.lrcat");
        let stub_bytes = b"foreign-lrcat-placeholder";
        fs::write(&foreign_lrcat, stub_bytes).unwrap();

        let lib_path = dir.path().join("library.sqlite");
        let lib = mudroom_catalog::LibraryStore::init(
            &lib_path,
            mudroom_catalog::LibraryInitOptions::default(),
        )
        .unwrap();
        let env_name = "MUDROOM_UI_UNIT_REDACTOR_ENV_P1";
        let secret_val = "UnitTestRedactorSecretValue42";
        let lookup = |k: &str| (k == env_name).then(|| secret_val.to_owned());
        lib.upsert_repo_remote(&mudroom_core::RepoRemote {
            name: "origin".to_owned(),
            catalog_id: "default".to_owned(),
            kind: mudroom_core::RepoBackendKind::TransportBundle,
            redacted_uri: "s3://bucket/mudroom".to_owned(),
            auth_env: Some(env_name.to_owned()),
            role: mudroom_core::RepoRole::ReadWriteMirror,
            auto_sync: false,
            priority: 10,
        })
        .unwrap();
        drop(lib);

        let state = ServerState {
            is_desktop: true,
            backend: Mutex::new(LocalBackend::new()),
            mudroom_config: Mutex::new(MudroomConfig::default()),
            config_path: Mutex::new(None),
            config_source: Mutex::new("default".to_owned()),
            default_route: Mutex::new(RouteBuilderState::default()),
            default_catalog: None,
            active_catalog_ctx: Mutex::new(Some(foreign_lrcat.display().to_string())),
            active_library_path: Mutex::new(None),
            catalog_write_lock: Mutex::new(()),
            cull_sessions: Mutex::new(HashMap::new()),
            agent_runs: Mutex::new(HashMap::new()),
            job_redactors: Mutex::new(HashMap::new()),
            event_sink: None,
            rpc_dispatcher: Arc::new(crate::host_rpc::MudHostDispatcher::new(
                None,
                MudroomConfig::default(),
                mudroom_api::generated::CapabilityLevel::StageOnly,
            )),
            shutdown: Arc::new(AtomicBool::new(false)),
        };

        let _r0 = build_catalog_redactor_with_lookup(
            &state,
            None,
            Some(&foreign_lrcat.display().to_string()),
            &lookup,
        );
        assert_eq!(fs::read(&foreign_lrcat).unwrap(), stub_bytes);
        assert!(!dir.path().join("shoot.lrcat-wal").exists());
        assert!(!dir.path().join("shoot.lrcat-shm").exists());

        record_active_catalog_ctx(&state, &lib_path.display().to_string());
        let r1 = build_catalog_redactor_with_lookup(&state, None, None, &lookup);
        let scrubbed = scrub_catalog_str(&r1, &format!("leaked {secret_val}"));
        assert!(!scrubbed.contains(secret_val));
        assert!(scrubbed.contains("[REDACTED]"));
    }

    #[test]
    fn mudroom_runtime_in_process_dispatch_upload_media_and_events() {
        let tmp = tempfile::TempDir::new().unwrap();
        let lib_path = tmp.path().join("desktop_lib.sqlite");
        let events: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let events_sink = Arc::clone(&events);

        let rt = MudroomRuntime::start(RuntimeConfig {
            mudroom_config: MudroomConfig::default(),
            config_path: None,
            config_source: "default".to_owned(),
            default_route: RouteBuilderState::default(),
            default_catalog: None,
            is_desktop: true,
            event_sink: Some(Arc::new(move |json| {
                events_sink
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(json.to_owned());
            })),
        })
        .unwrap();

        let caps = rt.dispatch(ApiRequest {
            method: ApiMethod::Get,
            raw_url: "/api/capabilities".to_owned(),
            if_none_match: None,
            body: Vec::new(),
        });
        assert_eq!(caps.status, 200);
        let caps_json: serde_json::Value = serde_json::from_slice(&caps.body).unwrap();
        assert_eq!(caps_json["platform"], "desktop");
        assert_eq!(caps_json["capabilities"]["has_directory_picker"], true);

        let init_resp = rt.dispatch(ApiRequest {
            method: ApiMethod::Post,
            raw_url: "/api/library/init".to_owned(),
            if_none_match: None,
            body: serde_json::to_vec(&serde_json::json!({ "path": lib_path })).unwrap(),
        });
        assert_eq!(init_resp.status, 200);
        assert!(
            events
                .lock()
                .unwrap()
                .iter()
                .any(|e| e.contains("LibraryUpdated")),
            "expected LibraryUpdated on event sink"
        );

        let mut rgba = vec![0u8; 16 * 16 * 4];
        for px in rgba.as_chunks_mut::<4>().0 {
            px[0] = 40;
            px[1] = 180;
            px[2] = 90;
            px[3] = 255;
        }
        let png =
            mudroom_ui_core::encode_rgba8_to_png_with_icc(16, 16, &rgba, false, None).unwrap();

        let up = rt.dispatch(ApiRequest {
            method: ApiMethod::Post,
            raw_url: "/api/library/import/upload?batch_id=b1&rel_path=drop.png".to_owned(),
            if_none_match: None,
            body: png,
        });
        assert_eq!(
            up.status,
            200,
            "upload body: {}",
            String::from_utf8_lossy(&up.body)
        );

        let fin = rt.dispatch(ApiRequest {
            method: ApiMethod::Post,
            raw_url: "/api/library/import/upload?batch_id=b1&finalize=1".to_owned(),
            if_none_match: None,
            body: b"{}".to_vec(),
        });
        assert_eq!(
            fin.status,
            200,
            "finalize body: {}",
            String::from_utf8_lossy(&fin.body)
        );

        let search = rt.dispatch(ApiRequest {
            method: ApiMethod::Post,
            raw_url: "/api/catalog/search".to_owned(),
            if_none_match: None,
            body: serde_json::to_vec(&serde_json::json!({
                "catalog_path": lib_path,
                "query": "",
                "limit": 10
            }))
            .unwrap(),
        });
        assert_eq!(search.status, 200);
        let search_json: serde_json::Value = serde_json::from_slice(&search.body).unwrap();
        let asset_id = search_json["hits"][0]["asset_id"]
            .as_str()
            .expect("ingested asset_id")
            .to_owned();

        let media = rt.dispatch(ApiRequest {
            method: ApiMethod::Get,
            raw_url: format!("/api/media/thumb/{asset_id}"),
            if_none_match: None,
            body: Vec::new(),
        });
        assert_eq!(media.status, 200);
        assert!(media.content_type.starts_with("image/"));
        assert!(!media.body.is_empty());
        let etag = media
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("ETag"))
            .map(|(_, v)| v.clone())
            .expect("ETag header on media");

        let not_mod = rt.dispatch(ApiRequest {
            method: ApiMethod::Get,
            raw_url: format!("/api/media/thumb/{asset_id}"),
            if_none_match: Some(etag),
            body: Vec::new(),
        });
        assert_eq!(not_mod.status, 304);
    }
}
