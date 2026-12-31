use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use mudroom_core::{AssetId, EndpointUri};
use serde::Deserialize;

use crate::backend::{
    BackendEvent, PlanBackendRequest, TransferBackendRequest, TransferRunState, TransferSnapshot,
    TransportUiBackend,
};
use crate::catalog::{
    CatalogConversionSummary, CatalogConvertRequest, CatalogOpenRequest, CatalogOpenResponse,
    CatalogSearchRequest, CatalogSearchResponse, CatalogSyncRequest, CatalogSyncResponse,
};
use crate::doctor::{DoctorRequest, DoctorSummary, EnvVarPresence, evaluate_doctor_with_lookup};
#[cfg(target_arch = "wasm32")]
use crate::media::decode_base64;
use crate::media::{
    AssetDetailSnapshot, MediaPreviewStatus, PreviewTier, decode_preview_bytes_with_libimg,
};
use crate::state::RouteBuilderState;

const MAX_BUFFERED_SSE: usize = 256;

#[derive(Debug, Deserialize)]
struct JobAcceptedResponse {
    job_id: u64,
}

#[derive(Debug, Deserialize)]
struct ApiErrorResponse {
    error: String,
}

#[derive(Default)]
struct DoctorCache {
    seq: u64,
    last_summary: Option<DoctorSummary>,
    in_flight_req: Option<DoctorRequest>,
}

#[derive(Default)]
struct RemoteSharedState {
    events: Vec<BackendEvent>,
    server_to_local: HashMap<u64, u64>,
    local_to_server: HashMap<u64, u64>,
    pending_cancels: HashSet<u64>,
    pending_posts: usize,
    buffered_sse: Vec<(u64, BackendEvent)>,
    doctor_cache: DoctorCache,
    wake_cb: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl RemoteSharedState {
    fn wake(&self) {
        if let Some(cb) = &self.wake_cb {
            cb();
        }
    }

    fn push_event(&mut self, ev: BackendEvent) {
        self.events.push(ev);
        self.wake();
    }

    fn register_job_mapping(&mut self, local_id: u64, server_id: u64) -> bool {
        if self.pending_posts > 0 {
            self.pending_posts -= 1;
        }
        self.server_to_local.insert(server_id, local_id);
        self.local_to_server.insert(local_id, server_id);

        let mut remaining = Vec::new();
        let mut flushed = false;
        let mut finished = false;
        for (ev_sid, ev) in std::mem::take(&mut self.buffered_sse) {
            if ev_sid == server_id {
                if is_terminal_job_event(&ev) {
                    finished = true;
                }
                self.events.push(remap_event_job_id(ev, local_id));
                flushed = true;
            } else if self.pending_posts > 0 {
                remaining.push((ev_sid, ev));
            }
        }
        self.buffered_sse = remaining;
        if finished {
            self.server_to_local.remove(&server_id);
            self.local_to_server.remove(&local_id);
        }
        if flushed {
            self.wake();
        }
        self.pending_cancels.remove(&local_id)
    }

    fn finish_failed_post(&mut self, local_id: u64, ev: BackendEvent) {
        if self.pending_posts > 0 {
            self.pending_posts -= 1;
        }
        self.pending_cancels.remove(&local_id);
        if self.pending_posts == 0 {
            self.buffered_sse.clear();
        }
        self.push_event(ev);
    }

    fn ingest_sse_event(&mut self, ev: BackendEvent) {
        let Some(server_id) = event_job_id(&ev) else {
            self.push_event(ev);
            return;
        };
        if let Some(&local_id) = self.server_to_local.get(&server_id) {
            let terminal = is_terminal_job_event(&ev);
            self.push_event(remap_event_job_id(ev, local_id));
            if terminal {
                self.server_to_local.remove(&server_id);
                self.local_to_server.remove(&local_id);
            }
        } else if self.pending_posts > 0 {
            if self.buffered_sse.len() >= MAX_BUFFERED_SSE {
                if let Some(pos) = self
                    .buffered_sse
                    .iter()
                    .position(|(_, e)| matches!(e, BackendEvent::Progress(_)))
                {
                    self.buffered_sse.remove(pos);
                } else if !is_terminal_job_event(&ev) {
                    return;
                } else {
                    self.buffered_sse.remove(0);
                }
            }
            self.buffered_sse.push((server_id, ev));
        }
    }
}

fn is_terminal_job_event(ev: &BackendEvent) -> bool {
    matches!(
        ev,
        BackendEvent::Planned { .. }
            | BackendEvent::PlanCancelled { .. }
            | BackendEvent::PlanFailed { .. }
            | BackendEvent::Finished { .. }
            | BackendEvent::CatalogLoaded { .. }
            | BackendEvent::CatalogSearchResults { .. }
            | BackendEvent::CatalogConverted { .. }
            | BackendEvent::CatalogSynced { .. }
            | BackendEvent::CatalogFailed { .. }
            | BackendEvent::MediaPreviewReady { .. }
            | BackendEvent::MediaPreviewFailed { .. }
            | BackendEvent::AssetDetailLoaded { .. }
            | BackendEvent::AssetDetailFailed { .. }
    )
}

fn event_job_id(ev: &BackendEvent) -> Option<u64> {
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
        | BackendEvent::AssetDetailFailed { job_id, .. } => Some(*job_id),
        BackendEvent::Progress(snap) => Some(snap.job_id),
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

fn remap_event_job_id(ev: BackendEvent, local_id: u64) -> BackendEvent {
    match ev {
        BackendEvent::Planned {
            plan,
            entries,
            is_sample,
            ..
        } => BackendEvent::Planned {
            job_id: local_id,
            plan,
            entries,
            is_sample,
        },
        BackendEvent::PlanCancelled { .. } => BackendEvent::PlanCancelled { job_id: local_id },
        BackendEvent::PlanFailed { error, .. } => BackendEvent::PlanFailed {
            job_id: local_id,
            error,
        },
        BackendEvent::Progress(mut snap) => {
            snap.job_id = local_id;
            BackendEvent::Progress(snap)
        }
        BackendEvent::Finished { mut snapshot, .. } => {
            snapshot.job_id = local_id;
            BackendEvent::Finished {
                job_id: local_id,
                snapshot,
            }
        }
        BackendEvent::CatalogLoaded {
            catalog_id,
            backend,
            hits,
            facets,
            checkout_status,
            ..
        } => BackendEvent::CatalogLoaded {
            job_id: local_id,
            catalog_id,
            backend,
            hits,
            facets,
            checkout_status,
        },
        BackendEvent::CatalogSearchResults {
            catalog_id,
            backend,
            query,
            total,
            elapsed_us,
            hits,
            facets,
            ..
        } => BackendEvent::CatalogSearchResults {
            job_id: local_id,
            catalog_id,
            backend,
            query,
            total,
            elapsed_us,
            hits,
            facets,
        },
        BackendEvent::CatalogConverted { report, .. } => BackendEvent::CatalogConverted {
            job_id: local_id,
            report,
        },
        BackendEvent::CatalogSynced {
            sync,
            checkout_status,
            hits,
            facets,
            ..
        } => BackendEvent::CatalogSynced {
            job_id: local_id,
            sync,
            checkout_status,
            hits,
            facets,
        },
        BackendEvent::CatalogFailed {
            operation, error, ..
        } => BackendEvent::CatalogFailed {
            job_id: local_id,
            operation,
            error,
        },
        BackendEvent::MediaPreviewReady { status, .. } => BackendEvent::MediaPreviewReady {
            job_id: local_id,
            status,
        },
        BackendEvent::MediaPreviewFailed {
            asset_id,
            tier,
            frame_epoch,
            error,
            ..
        } => BackendEvent::MediaPreviewFailed {
            job_id: local_id,
            asset_id,
            tier,
            frame_epoch,
            error,
        },
        BackendEvent::AssetDetailLoaded { detail, .. } => BackendEvent::AssetDetailLoaded {
            job_id: local_id,
            detail,
        },
        BackendEvent::AssetDetailFailed {
            asset_id, error, ..
        } => BackendEvent::AssetDetailFailed {
            job_id: local_id,
            asset_id,
            error,
        },
        other => other,
    }
}

fn failed_transfer_snapshot(job_id: u64, message: String) -> TransferSnapshot {
    TransferSnapshot {
        job_id,
        state: TransferRunState::Failed,
        status_message: message,
        ..Default::default()
    }
}

fn parse_error_body(status: u16, body: &str) -> String {
    if let Ok(parsed) = serde_json::from_str::<ApiErrorResponse>(body)
        && !parsed.error.trim().is_empty()
    {
        return parsed.error;
    }
    let trimmed = body.trim();
    if trimmed.is_empty() {
        format!("HTTP {status}")
    } else {
        format!("HTTP {status}: {trimmed}")
    }
}

fn join_endpoint(base_url: &str, path: &str) -> String {
    if base_url.is_empty() {
        path.to_owned()
    } else {
        format!("{base_url}{path}")
    }
}

enum JobKind {
    Plan,
    Transfer,
}

fn handle_job_post_response(
    shared: &Arc<Mutex<RemoteSharedState>>,
    local_id: u64,
    kind: JobKind,
    res: Result<(u16, String), String>,
) -> Option<u64> {
    let make_err = |msg: String| match kind {
        JobKind::Plan => BackendEvent::PlanFailed {
            job_id: local_id,
            error: msg,
        },
        JobKind::Transfer => BackendEvent::Finished {
            job_id: local_id,
            snapshot: failed_transfer_snapshot(local_id, msg),
        },
    };
    match res {
        Ok((status, body)) if (200..300).contains(&status) => {
            match serde_json::from_str::<JobAcceptedResponse>(&body) {
                Ok(acc) => {
                    let mut st = shared.lock().unwrap_or_else(|p| p.into_inner());
                    let need_cancel = st.register_job_mapping(local_id, acc.job_id);
                    need_cancel.then_some(acc.job_id)
                }
                Err(e) => {
                    let mut st = shared.lock().unwrap_or_else(|p| p.into_inner());
                    st.finish_failed_post(
                        local_id,
                        make_err(format!("invalid server response: {e}")),
                    );
                    None
                }
            }
        }
        Ok((status, body)) => {
            let mut st = shared.lock().unwrap_or_else(|p| p.into_inner());
            st.finish_failed_post(local_id, make_err(parse_error_body(status, &body)));
            None
        }
        Err(err) => {
            let mut st = shared.lock().unwrap_or_else(|p| p.into_inner());
            st.finish_failed_post(local_id, make_err(err));
            None
        }
    }
}

static NEXT_REMOTE_STREAM_ID: AtomicU64 = AtomicU64::new(1);

fn next_remote_stream_key() -> String {
    let seq = NEXT_REMOTE_STREAM_ID.fetch_add(1, Ordering::Relaxed);
    #[cfg(not(target_arch = "wasm32"))]
    let seed = {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        nanos ^ ((std::process::id() as u64) << 32)
    };
    #[cfg(target_arch = "wasm32")]
    let seed = wasm_impl::random_stream_seed();
    format!("remote-{seed:x}-{seq}")
}

/// Asynchronous HTTP + Server-Sent Events backend talking to `mud ui --web`.
///
/// Works in the browser PWA (`wasm32-unknown-unknown` via `fetch` + `EventSource`)
/// as well as from native desktop clients (`ureq` + background SSE stream).
pub struct RemoteHttpBackend {
    base_url: String,
    auth_token: Option<String>,
    next_id: u64,
    shared: Arc<Mutex<RemoteSharedState>>,
    started: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    latest_loupe_epoch: Arc<AtomicU64>,
    stream_id: String,
    #[cfg(target_arch = "wasm32")]
    sse_instance_id: u64,
}

impl Drop for RemoteHttpBackend {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        #[cfg(target_arch = "wasm32")]
        wasm_impl::close_sse(self.sse_instance_id);
    }
}

fn serialize_multi_payload<T: serde::Serialize>(
    req: &T,
    sources: Option<&[EndpointUri]>,
) -> Result<String, String> {
    let mut val = serde_json::to_value(req).map_err(|e| e.to_string())?;
    if let Some(srcs) = sources
        && !srcs.is_empty()
        && let Some(obj) = val.as_object_mut()
    {
        let arr: Vec<serde_json::Value> = srcs
            .iter()
            .map(|u| serde_json::Value::String(u.as_str().to_owned()))
            .collect();
        obj.insert("sources".to_owned(), serde_json::Value::Array(arr));
    }
    serde_json::to_string(&val).map_err(|e| e.to_string())
}

impl RemoteHttpBackend {
    /// Connects to a `mud ui --web` server at `base_url` (e.g. `http://127.0.0.1:7878` or `""` for same-origin).
    pub fn new(base_url: impl Into<String>) -> Self {
        Self::build(base_url.into(), None)
    }

    /// Connects to the same HTTP origin serving the browser PWA (`""`).
    pub fn same_origin() -> Self {
        Self::build(String::new(), None)
    }

    /// Attaches an optional bearer token for native clients connecting to a `--auth-token-env` host.
    ///
    /// On `wasm32`, browser `EventSource` relies on the `POST /api/auth` `HttpOnly` session cookie.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn with_auth_token(mut self, token: Option<String>) -> Self {
        self.auth_token = token.and_then(|t| {
            let trimmed = t.trim().to_owned();
            (!trimmed.is_empty()).then_some(trimmed)
        });
        self
    }

    fn build(raw_base: String, auth_token: Option<String>) -> Self {
        let base_url = raw_base.trim().trim_end_matches('/').to_owned();
        let stream_id = next_remote_stream_key();
        #[cfg(target_arch = "wasm32")]
        let sse_instance_id = wasm_impl::next_instance_id();
        Self {
            base_url,
            auth_token,
            next_id: 0,
            shared: Arc::new(Mutex::new(RemoteSharedState::default())),
            started: Arc::new(AtomicBool::new(false)),
            shutdown: Arc::new(AtomicBool::new(false)),
            latest_loupe_epoch: Arc::new(AtomicU64::new(0)),
            stream_id,
            #[cfg(target_arch = "wasm32")]
            sse_instance_id,
        }
    }

    fn endpoint(&self, path: &str) -> String {
        join_endpoint(&self.base_url, path)
    }

    fn ensure_started(&self) {
        if self.started.swap(true, Ordering::AcqRel) {
            return;
        }
        let sse_url = self.endpoint("/api/events");
        let cfg_url = self.endpoint("/api/config");
        let cat_cfg_url = self.endpoint("/api/catalog/config");
        let shared = Arc::clone(&self.shared);
        let shutdown = Arc::clone(&self.shutdown);
        let token = self.auth_token.clone();

        #[cfg(target_arch = "wasm32")]
        {
            wasm_impl::start_sse(self.sse_instance_id, sse_url, Arc::clone(&shared));
            wasm_impl::fetch_initial_config(cfg_url, token.clone(), Arc::clone(&shared));
            wasm_impl::fetch_catalog_config(cat_cfg_url, token, shared);
            let _ = shutdown;
        }

        #[cfg(not(target_arch = "wasm32"))]
        {
            native_impl::start_sse_thread(sse_url, token.clone(), Arc::clone(&shared), shutdown);
            native_impl::fetch_initial_config(cfg_url, token.clone(), Arc::clone(&shared));
            native_impl::fetch_catalog_config(cat_cfg_url, token, shared);
        }
    }

    fn spawn_catalog_post(
        &self,
        path: &str,
        local_id: u64,
        op: CatalogOpKind,
        payload_res: Result<String, String>,
    ) {
        let url = self.endpoint(path);
        let token = self.auth_token.clone();
        let shared = Arc::clone(&self.shared);

        #[cfg(target_arch = "wasm32")]
        wasm_impl::post_catalog(url, token, local_id, op, payload_res, shared);

        #[cfg(not(target_arch = "wasm32"))]
        native_impl::post_catalog(url, token, local_id, op, payload_res, shared);
    }

    fn spawn_post_plan(
        &self,
        local_id: u64,
        sources: Option<Vec<EndpointUri>>,
        req: PlanBackendRequest,
    ) {
        let payload = serialize_multi_payload(&req, sources.as_deref());
        let url = self.endpoint("/api/plan");
        let token = self.auth_token.clone();
        let shared = Arc::clone(&self.shared);
        let base_url = self.base_url.clone();

        #[cfg(target_arch = "wasm32")]
        wasm_impl::post_plan(url, base_url, token, local_id, payload, shared);

        #[cfg(not(target_arch = "wasm32"))]
        native_impl::post_plan(url, base_url, token, local_id, payload, shared);
    }

    fn spawn_post_transfer(
        &self,
        local_id: u64,
        sources: Option<Vec<EndpointUri>>,
        req: TransferBackendRequest,
    ) {
        let payload = serialize_multi_payload(&req, sources.as_deref());
        let url = self.endpoint("/api/transfers");
        let token = self.auth_token.clone();
        let shared = Arc::clone(&self.shared);
        let base_url = self.base_url.clone();

        #[cfg(target_arch = "wasm32")]
        wasm_impl::post_transfer(url, base_url, token, local_id, payload, shared);

        #[cfg(not(target_arch = "wasm32"))]
        native_impl::post_transfer(url, base_url, token, local_id, payload, shared);
    }

    fn spawn_post_cancel(&self, server_id: u64) {
        let url = self.endpoint(&format!("/api/transfers/{server_id}/cancel"));
        let token = self.auth_token.clone();

        #[cfg(target_arch = "wasm32")]
        wasm_impl::post_cancel(url, token);

        #[cfg(not(target_arch = "wasm32"))]
        native_impl::post_cancel(url, token);
    }

    fn spawn_post_doctor(&self, seq: u64, req: DoctorRequest) {
        let url = self.endpoint("/api/doctor");
        let token = self.auth_token.clone();
        let shared = Arc::clone(&self.shared);

        #[cfg(target_arch = "wasm32")]
        wasm_impl::post_doctor(url, token, seq, req, shared);

        #[cfg(not(target_arch = "wasm32"))]
        native_impl::post_doctor(url, token, seq, req, shared);
    }
}

impl TransportUiBackend for RemoteHttpBackend {
    fn plan(&mut self, req: PlanBackendRequest) -> Result<u64, String> {
        self.ensure_started();
        self.next_id += 1;
        let local_id = self.next_id;
        {
            let mut st = self.shared.lock().unwrap_or_else(|p| p.into_inner());
            st.pending_posts += 1;
        }
        self.spawn_post_plan(local_id, None, req);
        Ok(local_id)
    }

    fn plan_multi(
        &mut self,
        sources: Vec<EndpointUri>,
        mut req: PlanBackendRequest,
    ) -> Result<u64, String> {
        if let Some(first) = sources.first() {
            req.source = first.clone();
        }
        self.ensure_started();
        self.next_id += 1;
        let local_id = self.next_id;
        {
            let mut st = self.shared.lock().unwrap_or_else(|p| p.into_inner());
            st.pending_posts += 1;
        }
        self.spawn_post_plan(local_id, Some(sources), req);
        Ok(local_id)
    }

    fn start_transfer(&mut self, req: TransferBackendRequest) -> Result<u64, String> {
        self.ensure_started();
        self.next_id += 1;
        let local_id = self.next_id;
        {
            let mut st = self.shared.lock().unwrap_or_else(|p| p.into_inner());
            st.pending_posts += 1;
        }
        self.spawn_post_transfer(local_id, None, req);
        Ok(local_id)
    }

    fn start_transfer_multi(
        &mut self,
        sources: Vec<EndpointUri>,
        mut req: TransferBackendRequest,
    ) -> Result<u64, String> {
        if let Some(first) = sources.first() {
            req.source = first.clone();
        }
        self.ensure_started();
        self.next_id += 1;
        let local_id = self.next_id;
        {
            let mut st = self.shared.lock().unwrap_or_else(|p| p.into_inner());
            st.pending_posts += 1;
        }
        self.spawn_post_transfer(local_id, Some(sources), req);
        Ok(local_id)
    }

    fn cancel(&mut self, job_id: u64) {
        let server_id = {
            let mut st = self.shared.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(&sid) = st.local_to_server.get(&job_id) {
                Some(sid)
            } else {
                st.pending_cancels.insert(job_id);
                None
            }
        };
        if let Some(sid) = server_id {
            self.spawn_post_cancel(sid);
        }
    }

    fn poll_progress(&mut self) -> Vec<BackendEvent> {
        self.ensure_started();
        let mut st = self.shared.lock().unwrap_or_else(|p| p.into_inner());
        std::mem::take(&mut st.events)
    }

    fn doctor_summary(&self, req: &DoctorRequest) -> DoctorSummary {
        self.ensure_started();
        let (cached, seq_to_fetch) = {
            let mut st = self.shared.lock().unwrap_or_else(|p| p.into_inner());
            let cache = &mut st.doctor_cache;
            let seq_to_fetch = if cache.in_flight_req.as_ref() == Some(req) {
                None
            } else {
                cache.seq += 1;
                cache.in_flight_req = Some(req.clone());
                Some(cache.seq)
            };
            let cached = cache.last_summary.clone();
            (cached, seq_to_fetch)
        };
        if let Some(seq) = seq_to_fetch {
            self.spawn_post_doctor(seq, req.clone());
        }
        cached
            .unwrap_or_else(|| evaluate_doctor_with_lookup(req, |_| EnvVarPresence::UnknownRemote))
    }

    fn supports_live_transfer(&self) -> bool {
        true
    }

    fn set_repaint_callback(&mut self, cb: Arc<dyn Fn() + Send + Sync>) {
        let mut st = self.shared.lock().unwrap_or_else(|p| p.into_inner());
        st.wake_cb = Some(cb);
    }

    fn load_catalog(&mut self, req: CatalogOpenRequest) -> Result<u64, String> {
        self.ensure_started();
        self.next_id += 1;
        let local_id = self.next_id;
        let payload = serde_json::to_string(&req).map_err(|e| e.to_string());
        self.spawn_catalog_post("/api/catalog/open", local_id, CatalogOpKind::Open, payload);
        Ok(local_id)
    }

    fn search_catalog(&mut self, req: CatalogSearchRequest) -> Result<u64, String> {
        self.ensure_started();
        self.next_id += 1;
        let local_id = self.next_id;
        let payload = serde_json::to_string(&req).map_err(|e| e.to_string());
        self.spawn_catalog_post(
            "/api/catalog/search",
            local_id,
            CatalogOpKind::Search,
            payload,
        );
        Ok(local_id)
    }

    fn convert_catalog(&mut self, req: CatalogConvertRequest) -> Result<u64, String> {
        self.ensure_started();
        self.next_id += 1;
        let local_id = self.next_id;
        let payload = serde_json::to_string(&req).map_err(|e| e.to_string());
        self.spawn_catalog_post(
            "/api/catalog/convert",
            local_id,
            CatalogOpKind::Convert,
            payload,
        );
        Ok(local_id)
    }

    fn sync_catalog(&mut self, req: CatalogSyncRequest) -> Result<u64, String> {
        self.ensure_started();
        self.next_id += 1;
        let local_id = self.next_id;
        let payload = serde_json::to_string(&req).map_err(|e| e.to_string());
        self.spawn_catalog_post("/api/catalog/sync", local_id, CatalogOpKind::Sync, payload);
        Ok(local_id)
    }

    fn fetch_media_preview(
        &mut self,
        asset_id: &str,
        tier: PreviewTier,
        frame_epoch: u64,
    ) -> Result<u64, String> {
        self.ensure_started();
        let parsed = AssetId::from_hex(asset_id.trim())
            .map_err(|_| "invalid asset_id (expected 64-hex blake3)".to_owned())?;
        let clean_id = parsed.to_hex();
        if frame_epoch > 0 {
            self.latest_loupe_epoch
                .fetch_max(frame_epoch, Ordering::AcqRel);
        }
        self.next_id += 1;
        let local_id = self.next_id;
        if frame_epoch > 0 && frame_epoch < self.latest_loupe_epoch.load(Ordering::Acquire) {
            let mut st = self.shared.lock().unwrap_or_else(|p| p.into_inner());
            st.push_event(BackendEvent::MediaPreviewReady {
                job_id: local_id,
                status: MediaPreviewStatus::Superseded {
                    asset_id: clean_id,
                    tier,
                    frame_epoch,
                },
            });
            return Ok(local_id);
        }

        let seg = tier.route_segment();
        let tp = tier.query_param();
        let stream_id = &self.stream_id;
        let url = self.endpoint(&format!(
            "/api/media/{seg}/{clean_id}?tier={tp}&frame_epoch={frame_epoch}&stream_id={stream_id}"
        ));
        let token = self.auth_token.clone();
        let req_args = RemoteMediaFetchArgs {
            url,
            token,
            local_id,
            asset_id: clean_id,
            tier,
            frame_epoch,
            latest_epoch: Arc::clone(&self.latest_loupe_epoch),
            shared: Arc::clone(&self.shared),
        };

        #[cfg(target_arch = "wasm32")]
        wasm_impl::fetch_media_preview(RemoteMediaFetchArgs {
            url: format!("{}&format=json", req_args.url),
            ..req_args
        });

        #[cfg(not(target_arch = "wasm32"))]
        native_impl::fetch_media_preview(req_args);

        Ok(local_id)
    }

    fn fetch_asset_detail(&mut self, asset_id: &str) -> Result<u64, String> {
        self.ensure_started();
        let parsed = AssetId::from_hex(asset_id.trim())
            .map_err(|_| "invalid asset_id (expected 64-hex blake3)".to_owned())?;
        let clean_id = parsed.to_hex();
        self.next_id += 1;
        let local_id = self.next_id;
        let url = self.endpoint(&format!("/api/media/detail/{clean_id}"));
        let token = self.auth_token.clone();
        let shared = Arc::clone(&self.shared);

        #[cfg(target_arch = "wasm32")]
        wasm_impl::fetch_asset_detail(url, token, local_id, clean_id, shared);

        #[cfg(not(target_arch = "wasm32"))]
        native_impl::fetch_asset_detail(url, token, local_id, clean_id, shared);

        Ok(local_id)
    }

    fn cancel_media_before_epoch(&mut self, min_frame_epoch: u64) {
        self.latest_loupe_epoch
            .fetch_max(min_frame_epoch, Ordering::AcqRel);
    }
}

#[derive(Debug, Deserialize)]
struct MediaOfflineResponse {
    #[serde(default)]
    offline_locations: Vec<String>,
    #[serde(default)]
    message: String,
    #[serde(default)]
    offline: bool,
}

#[cfg(target_arch = "wasm32")]
#[derive(Debug, Deserialize)]
struct MediaJsonResponse {
    data_b64: String,
    #[serde(default)]
    from_surrogate: bool,
    #[serde(default)]
    source_label: Option<String>,
    #[serde(default)]
    etag: Option<String>,
}

struct RemoteMediaFetchArgs {
    url: String,
    token: Option<String>,
    local_id: u64,
    asset_id: String,
    tier: PreviewTier,
    frame_epoch: u64,
    latest_epoch: Arc<AtomicU64>,
    shared: Arc<Mutex<RemoteSharedState>>,
}

struct HttpMediaFetchOutput {
    status: u16,
    bytes: Vec<u8>,
    from_surrogate: bool,
    source_label: Option<String>,
    etag: Option<String>,
}

fn is_superseded_epoch(latest_epoch: &AtomicU64, frame_epoch: u64) -> bool {
    frame_epoch > 0 && frame_epoch < latest_epoch.load(Ordering::Acquire)
}

fn handle_media_binary_response(
    shared: &Arc<Mutex<RemoteSharedState>>,
    latest_epoch: &AtomicU64,
    local_id: u64,
    asset_id: String,
    tier: PreviewTier,
    frame_epoch: u64,
    res: Result<HttpMediaFetchOutput, String>,
) {
    if is_superseded_epoch(latest_epoch, frame_epoch) {
        let mut st = shared.lock().unwrap_or_else(|p| p.into_inner());
        st.push_event(BackendEvent::MediaPreviewReady {
            job_id: local_id,
            status: MediaPreviewStatus::Superseded {
                asset_id,
                tier,
                frame_epoch,
            },
        });
        return;
    }

    let ev = match res {
        Ok(out) if out.status == 204 => MediaPreviewStatus::Superseded {
            asset_id,
            tier,
            frame_epoch,
        }
        .into_event(local_id),
        Ok(out) if (200..300).contains(&out.status) => {
            match decode_preview_bytes_with_libimg(
                &asset_id,
                tier,
                frame_epoch,
                &out.bytes,
                out.from_surrogate,
                out.source_label,
                out.etag,
            ) {
                Ok(img) => {
                    if is_superseded_epoch(latest_epoch, frame_epoch) {
                        MediaPreviewStatus::Superseded {
                            asset_id,
                            tier,
                            frame_epoch,
                        }
                        .into_event(local_id)
                    } else {
                        MediaPreviewStatus::Ready(Box::new(img)).into_event(local_id)
                    }
                }
                Err(error) => BackendEvent::MediaPreviewFailed {
                    job_id: local_id,
                    asset_id,
                    tier,
                    frame_epoch,
                    error,
                },
            }
        }
        Ok(out) if out.status == 404 => {
            if let Ok(off) = serde_json::from_slice::<MediaOfflineResponse>(&out.bytes)
                && off.offline
            {
                MediaPreviewStatus::OfflinePlaceholder {
                    asset_id,
                    tier,
                    frame_epoch,
                    offline_locations: off.offline_locations,
                    message: off.message,
                }
                .into_event(local_id)
            } else {
                let text = String::from_utf8_lossy(&out.bytes);
                BackendEvent::MediaPreviewFailed {
                    job_id: local_id,
                    asset_id,
                    tier,
                    frame_epoch,
                    error: parse_error_body(out.status, &text),
                }
            }
        }
        Ok(out) => {
            let text = String::from_utf8_lossy(&out.bytes);
            BackendEvent::MediaPreviewFailed {
                job_id: local_id,
                asset_id,
                tier,
                frame_epoch,
                error: parse_error_body(out.status, &text),
            }
        }
        Err(error) => BackendEvent::MediaPreviewFailed {
            job_id: local_id,
            asset_id,
            tier,
            frame_epoch,
            error,
        },
    };
    let mut st = shared.lock().unwrap_or_else(|p| p.into_inner());
    st.push_event(ev);
}

#[cfg(target_arch = "wasm32")]
fn handle_media_json_response(
    shared: &Arc<Mutex<RemoteSharedState>>,
    latest_epoch: &AtomicU64,
    local_id: u64,
    asset_id: String,
    tier: PreviewTier,
    frame_epoch: u64,
    res: Result<(u16, String), String>,
) {
    if is_superseded_epoch(latest_epoch, frame_epoch) {
        let mut st = shared.lock().unwrap_or_else(|p| p.into_inner());
        st.push_event(
            MediaPreviewStatus::Superseded {
                asset_id,
                tier,
                frame_epoch,
            }
            .into_event(local_id),
        );
        return;
    }
    match res {
        Ok((204, _)) => {
            let mut st = shared.lock().unwrap_or_else(|p| p.into_inner());
            st.push_event(
                MediaPreviewStatus::Superseded {
                    asset_id,
                    tier,
                    frame_epoch,
                }
                .into_event(local_id),
            );
        }
        Ok((status, body)) if (200..300).contains(&status) => {
            match serde_json::from_str::<MediaJsonResponse>(&body) {
                Ok(parsed) => match decode_base64(&parsed.data_b64) {
                    Ok(bytes) => handle_media_binary_response(
                        shared,
                        latest_epoch,
                        local_id,
                        asset_id,
                        tier,
                        frame_epoch,
                        Ok(HttpMediaFetchOutput {
                            status,
                            bytes,
                            from_surrogate: parsed.from_surrogate,
                            source_label: parsed.source_label,
                            etag: parsed.etag,
                        }),
                    ),
                    Err(e) => {
                        let mut st = shared.lock().unwrap_or_else(|p| p.into_inner());
                        st.push_event(BackendEvent::MediaPreviewFailed {
                            job_id: local_id,
                            asset_id,
                            tier,
                            frame_epoch,
                            error: e,
                        });
                    }
                },
                Err(e) => {
                    let mut st = shared.lock().unwrap_or_else(|p| p.into_inner());
                    st.push_event(BackendEvent::MediaPreviewFailed {
                        job_id: local_id,
                        asset_id,
                        tier,
                        frame_epoch,
                        error: format!("invalid media JSON: {e}"),
                    });
                }
            }
        }
        Ok((status, body)) => handle_media_binary_response(
            shared,
            latest_epoch,
            local_id,
            asset_id,
            tier,
            frame_epoch,
            Ok(HttpMediaFetchOutput {
                status,
                bytes: body.into_bytes(),
                from_surrogate: false,
                source_label: None,
                etag: None,
            }),
        ),
        Err(error) => {
            let mut st = shared.lock().unwrap_or_else(|p| p.into_inner());
            st.push_event(BackendEvent::MediaPreviewFailed {
                job_id: local_id,
                asset_id,
                tier,
                frame_epoch,
                error,
            });
        }
    }
}

fn handle_asset_detail_response(
    shared: &Arc<Mutex<RemoteSharedState>>,
    local_id: u64,
    asset_id: String,
    res: Result<(u16, String), String>,
) {
    let ev = match res {
        Ok((status, body)) if (200..300).contains(&status) => {
            match serde_json::from_str::<AssetDetailSnapshot>(&body) {
                Ok(detail) => BackendEvent::AssetDetailLoaded {
                    job_id: local_id,
                    detail: Box::new(detail),
                },
                Err(e) => BackendEvent::AssetDetailFailed {
                    job_id: local_id,
                    asset_id,
                    error: format!("invalid asset detail JSON: {e}"),
                },
            }
        }
        Ok((status, body)) => BackendEvent::AssetDetailFailed {
            job_id: local_id,
            asset_id,
            error: parse_error_body(status, &body),
        },
        Err(error) => BackendEvent::AssetDetailFailed {
            job_id: local_id,
            asset_id,
            error,
        },
    };
    let mut st = shared.lock().unwrap_or_else(|p| p.into_inner());
    st.push_event(ev);
}

impl MediaPreviewStatus {
    fn into_event(self, job_id: u64) -> BackendEvent {
        BackendEvent::MediaPreviewReady {
            job_id,
            status: self,
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum CatalogOpKind {
    Open,
    Search,
    Convert,
    Sync,
}

impl CatalogOpKind {
    const fn label(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Search => "search",
            Self::Convert => "convert",
            Self::Sync => "sync",
        }
    }
}

#[derive(Debug, Deserialize)]
struct CatalogConfigResponse {
    catalog_path: Option<String>,
}

fn handle_catalog_config_response(
    shared: &Arc<Mutex<RemoteSharedState>>,
    res: Result<(u16, String), String>,
) {
    if let Ok((status, body)) = res
        && (200..300).contains(&status)
        && let Ok(parsed) = serde_json::from_str::<CatalogConfigResponse>(&body)
        && let Some(path) = parsed.catalog_path
        && !path.trim().is_empty()
    {
        let mut st = shared.lock().unwrap_or_else(|p| p.into_inner());
        st.push_event(BackendEvent::CatalogConfigured { catalog_path: path });
    }
}

fn handle_catalog_post_response(
    shared: &Arc<Mutex<RemoteSharedState>>,
    local_id: u64,
    op: CatalogOpKind,
    res: Result<(u16, String), String>,
) {
    let ev = match res {
        Ok((status, body)) if (200..300).contains(&status) => match op {
            CatalogOpKind::Open => match serde_json::from_str::<CatalogOpenResponse>(&body) {
                Ok(r) => BackendEvent::CatalogLoaded {
                    job_id: local_id,
                    catalog_id: r.catalog_id,
                    backend: r.backend,
                    hits: r.hits,
                    facets: r.facets,
                    checkout_status: r.checkout_status,
                },
                Err(e) => BackendEvent::CatalogFailed {
                    job_id: local_id,
                    operation: op.label().to_owned(),
                    error: format!("invalid catalog open JSON: {e}"),
                },
            },
            CatalogOpKind::Search => match serde_json::from_str::<CatalogSearchResponse>(&body) {
                Ok(r) => BackendEvent::CatalogSearchResults {
                    job_id: local_id,
                    catalog_id: r.catalog_id,
                    backend: r.backend,
                    query: r.query,
                    total: r.total,
                    elapsed_us: r.elapsed_us,
                    hits: r.hits,
                    facets: r.facets,
                },
                Err(e) => BackendEvent::CatalogFailed {
                    job_id: local_id,
                    operation: op.label().to_owned(),
                    error: format!("invalid catalog search JSON: {e}"),
                },
            },
            CatalogOpKind::Convert => {
                match serde_json::from_str::<CatalogConversionSummary>(&body) {
                    Ok(report) => BackendEvent::CatalogConverted {
                        job_id: local_id,
                        report,
                    },
                    Err(e) => BackendEvent::CatalogFailed {
                        job_id: local_id,
                        operation: op.label().to_owned(),
                        error: format!("invalid catalog convert JSON: {e}"),
                    },
                }
            }
            CatalogOpKind::Sync => match serde_json::from_str::<CatalogSyncResponse>(&body) {
                Ok(r) => BackendEvent::CatalogSynced {
                    job_id: local_id,
                    sync: r.sync,
                    checkout_status: r.checkout_status,
                    hits: r.hits,
                    facets: r.facets,
                },
                Err(e) => BackendEvent::CatalogFailed {
                    job_id: local_id,
                    operation: op.label().to_owned(),
                    error: format!("invalid catalog sync JSON: {e}"),
                },
            },
        },
        Ok((status, body)) => BackendEvent::CatalogFailed {
            job_id: local_id,
            operation: op.label().to_owned(),
            error: parse_error_body(status, &body),
        },
        Err(err) => BackendEvent::CatalogFailed {
            job_id: local_id,
            operation: op.label().to_owned(),
            error: err,
        },
    };
    let mut st = shared.lock().unwrap_or_else(|p| p.into_inner());
    st.push_event(ev);
}

fn handle_doctor_response(
    shared: &Arc<Mutex<RemoteSharedState>>,
    seq: u64,
    _req: DoctorRequest,
    res: Result<(u16, String), String>,
) {
    let mut st = shared.lock().unwrap_or_else(|p| p.into_inner());
    if st.doctor_cache.seq != seq {
        return;
    }
    st.doctor_cache.in_flight_req = None;
    if let Ok((status, body)) = res
        && (200..300).contains(&status)
        && let Ok(summary) = serde_json::from_str::<DoctorSummary>(&body)
    {
        st.doctor_cache.last_summary = Some(summary.clone());
        st.push_event(BackendEvent::DoctorUpdated(summary));
    }
}

#[cfg(not(target_arch = "wasm32"))]
mod native_impl {
    use std::io::{BufRead, BufReader};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Duration;

    use ureq::Agent;
    use ureq::config::RedirectAuthHeaders;

    use super::{
        BackendEvent, CatalogOpKind, DoctorRequest, HttpMediaFetchOutput, JobKind,
        RemoteMediaFetchArgs, RemoteSharedState, RouteBuilderState, handle_asset_detail_response,
        handle_catalog_config_response, handle_catalog_post_response, handle_doctor_response,
        handle_job_post_response, handle_media_binary_response, join_endpoint,
    };

    fn http_agent() -> Agent {
        Agent::config_builder()
            .http_status_as_error(false)
            .redirect_auth_headers(RedirectAuthHeaders::Never)
            .timeout_connect(Some(Duration::from_secs(5)))
            .timeout_per_read(Some(Duration::from_secs(30)))
            .build()
            .into()
    }

    fn sse_agent() -> Agent {
        Agent::config_builder()
            .http_status_as_error(false)
            .redirect_auth_headers(RedirectAuthHeaders::Never)
            .timeout_connect(Some(Duration::from_secs(5)))
            .timeout_per_read(Some(Duration::from_secs(30)))
            .timeout_global(None)
            .build()
            .into()
    }

    fn post_json(url: &str, token: Option<&str>, body: &str) -> Result<(u16, String), String> {
        let agent = http_agent();
        let mut req = agent
            .post(url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json");
        if let Some(tok) = token {
            req = req.header("Authorization", &format!("Bearer {tok}"));
        }
        let mut resp = req.send(body).map_err(|e| e.to_string())?;
        let status = resp.status().as_u16();
        let text = resp
            .body_mut()
            .read_to_string()
            .map_err(|e| e.to_string())?;
        Ok((status, text))
    }

    fn get_json(url: &str, token: Option<&str>) -> Result<(u16, String), String> {
        let agent = http_agent();
        let mut req = agent.get(url).header("Accept", "application/json");
        if let Some(tok) = token {
            req = req.header("Authorization", &format!("Bearer {tok}"));
        }
        let mut resp = req.call().map_err(|e| e.to_string())?;
        let status = resp.status().as_u16();
        let text = resp
            .body_mut()
            .read_to_string()
            .map_err(|e| e.to_string())?;
        Ok((status, text))
    }

    pub(super) fn fetch_initial_config(
        url: String,
        token: Option<String>,
        shared: Arc<Mutex<RemoteSharedState>>,
    ) {
        thread::spawn(move || {
            if let Ok((status, body)) = get_json(&url, token.as_deref())
                && (200..300).contains(&status)
                && let Ok(route) = serde_json::from_str::<RouteBuilderState>(&body)
            {
                let mut st = shared.lock().unwrap_or_else(|p| p.into_inner());
                st.push_event(BackendEvent::RouteLoaded(Box::new(route)));
            }
        });
    }

    pub(super) fn fetch_catalog_config(
        url: String,
        token: Option<String>,
        shared: Arc<Mutex<RemoteSharedState>>,
    ) {
        thread::spawn(move || {
            let res = get_json(&url, token.as_deref());
            handle_catalog_config_response(&shared, res);
        });
    }

    pub(super) fn post_catalog(
        url: String,
        token: Option<String>,
        local_id: u64,
        op: CatalogOpKind,
        payload_res: Result<String, String>,
        shared: Arc<Mutex<RemoteSharedState>>,
    ) {
        thread::spawn(move || {
            let res = match payload_res {
                Ok(payload) => post_json(&url, token.as_deref(), &payload),
                Err(e) => Err(e),
            };
            handle_catalog_post_response(&shared, local_id, op, res);
        });
    }

    pub(super) fn post_doctor(
        url: String,
        token: Option<String>,
        seq: u64,
        req: DoctorRequest,
        shared: Arc<Mutex<RemoteSharedState>>,
    ) {
        thread::spawn(move || {
            let res = match serde_json::to_string(&req) {
                Ok(payload) => post_json(&url, token.as_deref(), &payload),
                Err(e) => Err(e.to_string()),
            };
            handle_doctor_response(&shared, seq, req, res);
        });
    }

    pub(super) fn post_plan(
        url: String,
        base_url: String,
        token: Option<String>,
        local_id: u64,
        payload: Result<String, String>,
        shared: Arc<Mutex<RemoteSharedState>>,
    ) {
        thread::spawn(move || {
            let res = payload.and_then(|body| post_json(&url, token.as_deref(), &body));
            if let Some(sid) = handle_job_post_response(&shared, local_id, JobKind::Plan, res) {
                let cancel_url = join_endpoint(&base_url, &format!("/api/transfers/{sid}/cancel"));
                let _ = post_json(&cancel_url, token.as_deref(), "{}");
            }
        });
    }

    pub(super) fn post_transfer(
        url: String,
        base_url: String,
        token: Option<String>,
        local_id: u64,
        payload: Result<String, String>,
        shared: Arc<Mutex<RemoteSharedState>>,
    ) {
        thread::spawn(move || {
            let res = payload.and_then(|body| post_json(&url, token.as_deref(), &body));
            if let Some(sid) = handle_job_post_response(&shared, local_id, JobKind::Transfer, res) {
                let cancel_url = join_endpoint(&base_url, &format!("/api/transfers/{sid}/cancel"));
                let _ = post_json(&cancel_url, token.as_deref(), "{}");
            }
        });
    }

    pub(super) fn post_cancel(url: String, token: Option<String>) {
        thread::spawn(move || {
            let _ = post_json(&url, token.as_deref(), "{}");
        });
    }

    pub(super) fn fetch_media_preview(args: RemoteMediaFetchArgs) {
        thread::spawn(move || {
            if args.frame_epoch > 0 && args.frame_epoch < args.latest_epoch.load(Ordering::Acquire)
            {
                handle_media_binary_response(
                    &args.shared,
                    &args.latest_epoch,
                    args.local_id,
                    args.asset_id,
                    args.tier,
                    args.frame_epoch,
                    Ok(HttpMediaFetchOutput {
                        status: 200,
                        bytes: Vec::new(),
                        from_surrogate: false,
                        source_label: None,
                        etag: None,
                    }),
                );
                return;
            }
            let res = get_media_bytes(&args.url, args.token.as_deref());
            handle_media_binary_response(
                &args.shared,
                &args.latest_epoch,
                args.local_id,
                args.asset_id,
                args.tier,
                args.frame_epoch,
                res,
            );
        });
    }

    pub(super) fn fetch_asset_detail(
        url: String,
        token: Option<String>,
        local_id: u64,
        asset_id: String,
        shared: Arc<Mutex<RemoteSharedState>>,
    ) {
        thread::spawn(move || {
            let res = get_json(&url, token.as_deref());
            handle_asset_detail_response(&shared, local_id, asset_id, res);
        });
    }

    fn get_media_bytes(url: &str, token: Option<&str>) -> Result<HttpMediaFetchOutput, String> {
        let agent = http_agent();
        let mut req = agent.get(url).header("Accept", "image/jpeg,image/png,*/*");
        if let Some(tok) = token {
            req = req.header("Authorization", &format!("Bearer {tok}"));
        }
        let mut resp = req.call().map_err(|e| e.to_string())?;
        let status = resp.status().as_u16();
        let from_surrogate = resp
            .headers()
            .get("X-Mudroom-Surrogate")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.eq_ignore_ascii_case("true"));
        let source_label = resp
            .headers()
            .get("X-Mudroom-Source")
            .and_then(|v| v.to_str().ok())
            .map(ToOwned::to_owned);
        let etag = resp
            .headers()
            .get("ETag")
            .and_then(|v| v.to_str().ok())
            .map(ToOwned::to_owned);
        let bytes = resp
            .body_mut()
            .with_config()
            .limit(64 * 1024 * 1024)
            .read_to_vec()
            .map_err(|e| e.to_string())?;
        Ok(HttpMediaFetchOutput {
            status,
            bytes,
            from_surrogate,
            source_label,
            etag,
        })
    }

    pub(super) fn start_sse_thread(
        url: String,
        token: Option<String>,
        shared: Arc<Mutex<RemoteSharedState>>,
        shutdown: Arc<AtomicBool>,
    ) {
        thread::spawn(move || {
            let agent = sse_agent();
            let mut last_event_id: Option<String> = None;
            while !shutdown.load(Ordering::Acquire) {
                let mut req = agent.get(&url).header("Accept", "text/event-stream");
                if let Some(tok) = &token {
                    req = req.header("Authorization", &format!("Bearer {tok}"));
                }
                if let Some(id) = &last_event_id {
                    req = req.header("Last-Event-ID", id);
                }
                match req.call() {
                    Ok(resp) if (200..300).contains(&resp.status().as_u16()) => {
                        let reader = BufReader::new(resp.into_body().into_reader());
                        let mut data_buf = String::new();
                        let mut pending_id: Option<String> = None;
                        for line in reader.lines() {
                            if shutdown.load(Ordering::Acquire) {
                                return;
                            }
                            let Ok(line) = line else {
                                break;
                            };
                            if line.is_empty() {
                                if let Some(id) = pending_id.take() {
                                    last_event_id = Some(id);
                                }
                                if !data_buf.is_empty() {
                                    if let Ok(ev) = serde_json::from_str::<BackendEvent>(&data_buf)
                                    {
                                        let mut st =
                                            shared.lock().unwrap_or_else(|p| p.into_inner());
                                        st.ingest_sse_event(ev);
                                    }
                                    data_buf.clear();
                                }
                                continue;
                            }
                            if line.starts_with(':') {
                                continue;
                            }
                            if let Some(rest) = line.strip_prefix("id:") {
                                let id = rest.strip_prefix(' ').unwrap_or(rest).trim();
                                if !id.is_empty() {
                                    pending_id = Some(id.to_owned());
                                }
                                continue;
                            }
                            if let Some(rest) = line.strip_prefix("data:") {
                                let piece = rest.strip_prefix(' ').unwrap_or(rest);
                                if !data_buf.is_empty() {
                                    data_buf.push('\n');
                                }
                                data_buf.push_str(piece);
                            }
                        }
                    }
                    _ => {}
                }
                if shutdown.load(Ordering::Acquire) {
                    return;
                }
                thread::sleep(Duration::from_millis(250));
            }
        });
    }
}

#[cfg(target_arch = "wasm32")]
mod wasm_impl {
    use std::cell::RefCell;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use wasm_bindgen::JsCast;
    use wasm_bindgen::prelude::*;
    use wasm_bindgen_futures::{JsFuture, spawn_local};

    use super::{
        BackendEvent, CatalogOpKind, DoctorRequest, JobKind, RemoteMediaFetchArgs,
        RemoteSharedState, RouteBuilderState, handle_asset_detail_response,
        handle_catalog_config_response, handle_catalog_post_response, handle_doctor_response,
        handle_job_post_response, handle_media_json_response, join_endpoint,
    };

    static NEXT_INSTANCE: AtomicU64 = AtomicU64::new(1);

    struct ActiveSse {
        es: web_sys::EventSource,
        _on_named: Closure<dyn FnMut(web_sys::MessageEvent)>,
        _on_default: Closure<dyn FnMut(web_sys::MessageEvent)>,
    }

    thread_local! {
        static ACTIVE_SSE: RefCell<HashMap<u64, ActiveSse>> = RefCell::new(HashMap::new());
    }

    pub(super) fn next_instance_id() -> u64 {
        NEXT_INSTANCE.fetch_add(1, Ordering::Relaxed)
    }

    #[wasm_bindgen]
    extern "C" {
        #[wasm_bindgen(js_namespace = Date, js_name = now)]
        fn js_date_now() -> f64;
        #[wasm_bindgen(js_namespace = Math, js_name = random)]
        fn js_math_random() -> f64;
    }

    pub(super) fn random_stream_seed() -> u64 {
        let ts = js_date_now().to_bits();
        let rnd = (js_math_random() * (u32::MAX as f64)) as u64;
        ts ^ (rnd << 16)
    }

    pub(super) fn close_sse(id: u64) {
        ACTIVE_SSE.with(|cell| {
            if let Some(active) = cell.borrow_mut().remove(&id) {
                active.es.close();
            }
        });
    }

    pub(super) fn start_sse(id: u64, url: String, shared: Arc<Mutex<RemoteSharedState>>) {
        let Ok(es) = web_sys::EventSource::new(&url) else {
            return;
        };
        let make_handler = || {
            let shared_cb = Arc::clone(&shared);
            Closure::wrap(Box::new(move |ev: web_sys::MessageEvent| {
                if let Some(txt) = ev.data().as_string()
                    && let Ok(parsed) = serde_json::from_str::<BackendEvent>(&txt)
                {
                    let mut st = shared_cb.lock().unwrap_or_else(|p| p.into_inner());
                    st.ingest_sse_event(parsed);
                }
            }) as Box<dyn FnMut(web_sys::MessageEvent)>)
        };
        let on_named = make_handler();
        let on_default = make_handler();
        let _ =
            es.add_event_listener_with_callback("backend_event", on_named.as_ref().unchecked_ref());
        es.set_onmessage(Some(on_default.as_ref().unchecked_ref()));

        ACTIVE_SSE.with(|cell| {
            cell.borrow_mut().insert(
                id,
                ActiveSse {
                    es,
                    _on_named: on_named,
                    _on_default: on_default,
                },
            );
        });
    }

    async fn fetch_text(
        method: &str,
        url: &str,
        token: Option<&str>,
        body: Option<&str>,
    ) -> Result<(u16, String), String> {
        let win = web_sys::window().ok_or_else(|| "browser window unavailable".to_owned())?;
        let opts = web_sys::RequestInit::new();
        opts.set_method(method);
        opts.set_mode(web_sys::RequestMode::SameOrigin);
        let headers = web_sys::Headers::new().map_err(|e| format!("{e:?}"))?;
        let _ = headers.set("Accept", "application/json");
        if let Some(b) = body {
            let _ = headers.set("Content-Type", "application/json");
            opts.set_body(&JsValue::from_str(b));
        }
        if let Some(tok) = token {
            let _ = headers.set("Authorization", &format!("Bearer {tok}"));
        }
        opts.set_headers(&headers);

        let request = web_sys::Request::new_with_str_and_init(url, &opts)
            .map_err(|e| format!("request init: {e:?}"))?;
        let resp_val = JsFuture::from(win.fetch_with_request(&request))
            .await
            .map_err(|e| format!("fetch failed: {e:?}"))?;
        let resp: web_sys::Response = resp_val
            .dyn_into()
            .map_err(|_| "invalid Response object".to_owned())?;
        let status = resp.status();
        let text_promise = resp.text().map_err(|e| format!("read body: {e:?}"))?;
        let text_val = JsFuture::from(text_promise)
            .await
            .map_err(|e| format!("body text: {e:?}"))?;
        let text = text_val.as_string().unwrap_or_default();
        Ok((status, text))
    }

    pub(super) fn fetch_initial_config(
        url: String,
        token: Option<String>,
        shared: Arc<Mutex<RemoteSharedState>>,
    ) {
        spawn_local(async move {
            if let Ok((status, body)) = fetch_text("GET", &url, token.as_deref(), None).await
                && (200..300).contains(&status)
                && let Ok(route) = serde_json::from_str::<RouteBuilderState>(&body)
            {
                let mut st = shared.lock().unwrap_or_else(|p| p.into_inner());
                st.push_event(BackendEvent::RouteLoaded(Box::new(route)));
            }
        });
    }

    pub(super) fn fetch_catalog_config(
        url: String,
        token: Option<String>,
        shared: Arc<Mutex<RemoteSharedState>>,
    ) {
        spawn_local(async move {
            let res = fetch_text("GET", &url, token.as_deref(), None).await;
            handle_catalog_config_response(&shared, res);
        });
    }

    pub(super) fn post_catalog(
        url: String,
        token: Option<String>,
        local_id: u64,
        op: CatalogOpKind,
        payload_res: Result<String, String>,
        shared: Arc<Mutex<RemoteSharedState>>,
    ) {
        spawn_local(async move {
            let res = match payload_res {
                Ok(payload) => fetch_text("POST", &url, token.as_deref(), Some(&payload)).await,
                Err(e) => Err(e),
            };
            handle_catalog_post_response(&shared, local_id, op, res);
        });
    }

    pub(super) fn post_doctor(
        url: String,
        token: Option<String>,
        seq: u64,
        req: DoctorRequest,
        shared: Arc<Mutex<RemoteSharedState>>,
    ) {
        spawn_local(async move {
            let res = match serde_json::to_string(&req) {
                Ok(payload) => fetch_text("POST", &url, token.as_deref(), Some(&payload)).await,
                Err(e) => Err(e.to_string()),
            };
            handle_doctor_response(&shared, seq, req, res);
        });
    }

    pub(super) fn post_plan(
        url: String,
        base_url: String,
        token: Option<String>,
        local_id: u64,
        payload: Result<String, String>,
        shared: Arc<Mutex<RemoteSharedState>>,
    ) {
        spawn_local(async move {
            let res = match payload {
                Ok(body) => fetch_text("POST", &url, token.as_deref(), Some(&body)).await,
                Err(e) => Err(e),
            };
            if let Some(sid) = handle_job_post_response(&shared, local_id, JobKind::Plan, res) {
                let cancel_url = join_endpoint(&base_url, &format!("/api/transfers/{sid}/cancel"));
                let _ = fetch_text("POST", &cancel_url, token.as_deref(), Some("{}")).await;
            }
        });
    }

    pub(super) fn post_transfer(
        url: String,
        base_url: String,
        token: Option<String>,
        local_id: u64,
        payload: Result<String, String>,
        shared: Arc<Mutex<RemoteSharedState>>,
    ) {
        spawn_local(async move {
            let res = match payload {
                Ok(body) => fetch_text("POST", &url, token.as_deref(), Some(&body)).await,
                Err(e) => Err(e),
            };
            if let Some(sid) = handle_job_post_response(&shared, local_id, JobKind::Transfer, res) {
                let cancel_url = join_endpoint(&base_url, &format!("/api/transfers/{sid}/cancel"));
                let _ = fetch_text("POST", &cancel_url, token.as_deref(), Some("{}")).await;
            }
        });
    }

    pub(super) fn post_cancel(url: String, token: Option<String>) {
        spawn_local(async move {
            let _ = fetch_text("POST", &url, token.as_deref(), Some("{}")).await;
        });
    }

    pub(super) fn fetch_media_preview(args: RemoteMediaFetchArgs) {
        spawn_local(async move {
            let res = fetch_text("GET", &args.url, args.token.as_deref(), None).await;
            handle_media_json_response(
                &args.shared,
                &args.latest_epoch,
                args.local_id,
                args.asset_id,
                args.tier,
                args.frame_epoch,
                res,
            );
        });
    }

    pub(super) fn fetch_asset_detail(
        url: String,
        token: Option<String>,
        local_id: u64,
        asset_id: String,
        shared: Arc<Mutex<RemoteSharedState>>,
    ) {
        spawn_local(async move {
            let res = fetch_text("GET", &url, token.as_deref(), None).await;
            handle_asset_detail_response(&shared, local_id, asset_id, res);
        });
    }
}
