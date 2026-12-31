use mudroom_core::{
    CaptureMeta, CloudConfig, CollisionPolicy, EndpointScheme, EndpointUri, EntryMeta,
    MudroomConfig, NasConfig, PathTransform, PathTransformConfig, ResourcePreset, TransferMode,
    TransportConfig, parse_rate_mbps,
};
use serde::{Deserialize, Serialize};

use crate::backend::{
    BackendEvent, PlanBackendRequest, TransferBackendRequest, TransferRunState, TransferSnapshot,
    TransportUiBackend,
};
use crate::catalog::CatalogUiState;
use crate::doctor::{DoctorRequest, DoctorSummary};
use crate::layout::{CatalogMobileTab, LayoutMode, MobileTab, UiMode};
use crate::plan::{PlanPreview, build_plan_preview, from_transfer_plan, sample_entries};

/// Split comma/newline separated ignore globs cleanly.
pub fn parse_ignore_globs(raw: &str) -> Vec<String> {
    raw.split([',', '\n'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

/// Short uppercase badge for an [`EndpointScheme`].
pub const fn endpoint_scheme_label(scheme: EndpointScheme) -> &'static str {
    match scheme {
        EndpointScheme::File => "FILE",
        EndpointScheme::Http => "HTTP",
        EndpointScheme::Https => "HTTPS",
        EndpointScheme::Smb => "SMB",
        EndpointScheme::S3 => "S3",
        EndpointScheme::Gs => "GCS",
        EndpointScheme::Az => "AZURE",
        EndpointScheme::Gdrive => "GDRIVE",
        EndpointScheme::Dropbox => "DROPBOX",
        EndpointScheme::Box => "BOX",
        EndpointScheme::OneDrive => "ONEDRIVE",
        EndpointScheme::Sftp => "SFTP",
    }
}

/// Transport category label for an [`EndpointScheme`].
pub const fn endpoint_category(scheme: EndpointScheme) -> &'static str {
    match scheme {
        EndpointScheme::File => "Local",
        s if s.is_nas() => "NAS",
        s if s.is_cloud() => "Cloud",
        _ => "HTTP",
    }
}

/// Editable 1->N route, transfer mode, throttle, and path-template inputs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RouteBuilderState {
    pub source_input: String,
    pub dest_inputs: Vec<String>,
    pub mode: TransferMode,
    pub preset: ResourcePreset,
    pub max_mbps_input: String,
    pub max_iops_input: String,
    pub template_input: String,
    pub collision: CollisionPolicy,
    pub ignore_input: String,
    pub resume: bool,
    pub probe_headers: bool,
    pub db_path_input: String,
    pub cloud: CloudConfig,
    pub nas: NasConfig,
    pub bearer_token_env: Option<String>,
    #[serde(default)]
    pub transport: TransportConfig,
}

impl Default for RouteBuilderState {
    fn default() -> Self {
        Self {
            source_input: String::new(),
            dest_inputs: Vec::new(),
            mode: TransferMode::Copy,
            preset: ResourcePreset::Balanced,
            max_mbps_input: String::new(),
            max_iops_input: String::new(),
            template_input: "{yyyy}/{mm}/{dd}/{camera}/{stem}.{ext_lower}".to_owned(),
            collision: CollisionPolicy::SkipIfSameHash,
            ignore_input: "*.THM, .DS_Store".to_owned(),
            resume: true,
            probe_headers: false,
            db_path_input: String::new(),
            cloud: CloudConfig::default(),
            nas: NasConfig::default(),
            bearer_token_env: None,
            transport: TransportConfig::default(),
        }
    }
}

/// Live validation state of [`RouteBuilderState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteValidation {
    pub source: Result<EndpointUri, String>,
    pub destinations: Vec<Result<EndpointUri, String>>,
    pub template_error: Option<String>,
    pub max_mbps: Result<Option<u64>, String>,
    pub max_iops: Result<Option<u64>, String>,
    pub route_error: Option<String>,
}

impl RouteValidation {
    pub fn is_valid(&self) -> bool {
        self.source.is_ok()
            && !self.destinations.is_empty()
            && self.destinations.iter().all(Result::is_ok)
            && self.template_error.is_none()
            && self.max_mbps.is_ok()
            && self.max_iops.is_ok()
            && self.route_error.is_none()
    }
}

fn switch_preset_preserving_overrides(
    prev: &TransportConfig,
    preset: ResourcePreset,
) -> TransportConfig {
    let mut next = preset.config();
    next.header_probe_bytes = prev.header_probe_bytes;
    next.max_mbps = prev.max_mbps;
    next.max_iops = prev.max_iops;
    next.fast_copy = prev.fast_copy;
    next
}

impl RouteBuilderState {
    pub fn from_mudroom_config(cfg: &MudroomConfig) -> Self {
        let db_path_input = cfg
            .library
            .library_path
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        Self {
            preset: cfg.transport.preset,
            max_mbps_input: cfg
                .transport
                .max_mbps
                .map(|m| m.to_string())
                .unwrap_or_default(),
            max_iops_input: cfg
                .transport
                .max_iops
                .map(|i| i.to_string())
                .unwrap_or_default(),
            template_input: cfg.transform.template.clone(),
            collision: cfg.transform.collision,
            ignore_input: cfg.transform.ignore.join(", "),
            db_path_input,
            cloud: cfg.cloud.clone(),
            nas: cfg.nas.clone(),
            transport: cfg.transport.clone(),
            ..Self::default()
        }
    }

    /// Populates empty `source_input` / `dest_inputs` from real persisted `Library` locations.
    pub fn with_library_locations(mut self, locations: &[mudroom_core::LocationRecord]) -> Self {
        if self.source_input.trim().is_empty()
            && let Some(src) = locations
                .iter()
                .find(|l| l.role == mudroom_core::LocationUsageRole::SourceOnly)
        {
            self.source_input = src.redacted_uri.clone();
        }
        if self.dest_inputs.is_empty() {
            let mut dests: Vec<String> = locations
                .iter()
                .filter(|l| {
                    matches!(
                        l.role,
                        mudroom_core::LocationUsageRole::WorkingStore
                            | mudroom_core::LocationUsageRole::Archive
                            | mudroom_core::LocationUsageRole::Mirror
                    )
                })
                .map(|l| l.redacted_uri.clone())
                .collect();
            dests.dedup();
            self.dest_inputs = dests;
        }
        self
    }

    pub fn to_path_transform_config(&self) -> PathTransformConfig {
        PathTransformConfig {
            template: self.template_input.trim().to_owned(),
            ignore: parse_ignore_globs(&self.ignore_input),
            collision: self.collision,
            ..PathTransformConfig::default()
        }
    }

    pub fn parse_max_mbps(&self) -> Result<Option<u64>, String> {
        let s = self.max_mbps_input.trim();
        if s.is_empty() {
            return Ok(None);
        }
        parse_rate_mbps(s).map(Some).map_err(|e| e.to_string())
    }

    pub fn parse_max_iops(&self) -> Result<Option<u64>, String> {
        let s = self.max_iops_input.trim();
        if s.is_empty() {
            return Ok(None);
        }
        let v: u64 = s
            .parse()
            .map_err(|_| format!("invalid max_iops '{s}' (need >= 1)"))?;
        if v == 0 {
            return Err("max_iops must be >= 1".to_owned());
        }
        Ok(Some(v))
    }

    pub fn to_transport_config(&self) -> Result<TransportConfig, String> {
        let mut cfg = if self.transport.preset == self.preset {
            self.transport.clone()
        } else {
            switch_preset_preserving_overrides(&self.transport, self.preset)
        };
        cfg.max_mbps = self.parse_max_mbps()?;
        cfg.max_iops = self.parse_max_iops()?;
        cfg.validate().map_err(|e| e.to_string())?;
        Ok(cfg)
    }

    pub fn validate(&self) -> RouteValidation {
        let source = EndpointUri::parse(self.source_input.trim()).map_err(|e| e.to_string());
        let destinations: Vec<_> = self
            .dest_inputs
            .iter()
            .map(|raw| EndpointUri::parse(raw.trim()).map_err(|e| e.to_string()))
            .collect();
        let template_error = PathTransform::compile(self.to_path_transform_config())
            .err()
            .map(|e| e.to_string());
        let max_mbps = self.parse_max_mbps();
        let max_iops = self.parse_max_iops();
        let route_error = self.validate_route_constraints(
            &source,
            &destinations,
            max_mbps.is_ok() && max_iops.is_ok(),
        );
        RouteValidation {
            source,
            destinations,
            template_error,
            max_mbps,
            max_iops,
            route_error,
        }
    }

    fn validate_route_constraints(
        &self,
        source: &Result<EndpointUri, String>,
        destinations: &[Result<EndpointUri, String>],
        rates_ok: bool,
    ) -> Option<String> {
        if rates_ok && let Err(e) = self.to_transport_config() {
            return Some(e);
        }
        let Ok(src) = source else {
            return None;
        };
        let mut seen = std::collections::BTreeSet::new();
        for res in destinations {
            let Ok(dst) = res else {
                continue;
            };
            if dst == src {
                return Some(format!("destination matches source: {dst}"));
            }
            if !seen.insert(dst.as_str().to_owned()) {
                return Some(format!("duplicate destination endpoint: {dst}"));
            }
        }
        None
    }

    pub fn to_doctor_request(&self) -> DoctorRequest {
        DoctorRequest {
            source: self.source_input.clone(),
            destinations: self.dest_inputs.clone(),
            cloud: self.cloud.clone(),
            nas: self.nas.clone(),
            bearer_token_env: self.bearer_token_env.clone(),
        }
    }
}

/// Complete pure-Rust UI state shared across Desktop, Mobile, and `wasm32` PWA.
#[derive(Debug, Clone)]
pub struct UiState {
    pub route: RouteBuilderState,
    pub route_dirty: bool,
    pub validation: RouteValidation,
    pub preview: PlanPreview,
    pub doctor: DoctorSummary,
    pub snapshot: TransferSnapshot,
    pub source_entries: Vec<(EntryMeta, Option<CaptureMeta>)>,
    pub using_sample_entries: bool,
    pub active_job_id: Option<u64>,
    pub layout_mode: LayoutMode,
    pub ui_mode: UiMode,
    pub mobile_tab: MobileTab,
    pub catalog_mobile_tab: CatalogMobileTab,
    pub catalog: CatalogUiState,
    pub dark_mode: bool,
    pub last_error: Option<String>,
}

impl Default for UiState {
    fn default() -> Self {
        let route = RouteBuilderState::default();
        let source_entries = sample_entries();
        let validation = route.validate();
        let preview = build_plan_preview(
            &route.source_input,
            &route.dest_inputs,
            route.mode,
            &route.to_path_transform_config(),
            &source_entries,
        );
        Self {
            route,
            route_dirty: false,
            validation,
            preview,
            doctor: DoctorSummary::default(),
            snapshot: TransferSnapshot::default(),
            source_entries,
            using_sample_entries: true,
            active_job_id: None,
            layout_mode: LayoutMode::Desktop,
            ui_mode: UiMode::Io,
            mobile_tab: MobileTab::Route,
            catalog_mobile_tab: CatalogMobileTab::Browse,
            catalog: CatalogUiState::default(),
            dark_mode: true,
            last_error: None,
        }
    }
}

impl UiState {
    pub fn new(backend: &dyn TransportUiBackend) -> Self {
        let mut s = Self::default();
        s.refresh_doctor(backend);
        s
    }

    pub fn from_route(route: RouteBuilderState, backend: &dyn TransportUiBackend) -> Self {
        let source_entries = sample_entries();
        let validation = route.validate();
        let preview = build_plan_preview(
            &route.source_input,
            &route.dest_inputs,
            route.mode,
            &route.to_path_transform_config(),
            &source_entries,
        );
        let mut s = Self {
            route,
            route_dirty: false,
            validation,
            preview,
            doctor: DoctorSummary::default(),
            snapshot: TransferSnapshot::default(),
            source_entries,
            using_sample_entries: true,
            active_job_id: None,
            layout_mode: LayoutMode::Desktop,
            ui_mode: UiMode::Io,
            mobile_tab: MobileTab::Route,
            catalog_mobile_tab: CatalogMobileTab::Browse,
            catalog: CatalogUiState::default(),
            dark_mode: true,
            last_error: None,
        };
        s.refresh_doctor(backend);
        s
    }

    pub fn set_viewport_width(&mut self, width_px: f32) {
        self.layout_mode = LayoutMode::from_viewport_width(width_px);
    }

    pub fn recompute_live_preview(&mut self) {
        self.validation = self.route.validate();
        self.preview = build_plan_preview(
            &self.route.source_input,
            &self.route.dest_inputs,
            self.route.mode,
            &self.route.to_path_transform_config(),
            &self.source_entries,
        );
    }

    pub fn set_source(&mut self, uri: String) {
        self.route_dirty = true;
        self.route.source_input = uri;
        self.source_entries = sample_entries();
        self.using_sample_entries = true;
        self.recompute_live_preview();
    }

    pub fn add_destination(&mut self, uri: String) {
        self.route_dirty = true;
        self.route.dest_inputs.push(uri);
        self.recompute_live_preview();
    }

    pub fn set_destination(&mut self, idx: usize, uri: String) {
        if let Some(slot) = self.route.dest_inputs.get_mut(idx) {
            self.route_dirty = true;
            *slot = uri;
            self.recompute_live_preview();
        }
    }

    pub fn remove_destination(&mut self, idx: usize) {
        if idx < self.route.dest_inputs.len() {
            self.route_dirty = true;
            self.route.dest_inputs.remove(idx);
            self.recompute_live_preview();
        }
    }

    pub fn set_mode(&mut self, mode: TransferMode) {
        self.route_dirty = true;
        self.route.mode = mode;
        self.recompute_live_preview();
    }

    pub fn set_preset(&mut self, preset: ResourcePreset) {
        self.route_dirty = true;
        if self.route.preset != preset {
            self.route.preset = preset;
            self.route.transport =
                switch_preset_preserving_overrides(&self.route.transport, preset);
        }
        self.validation = self.route.validate();
    }

    pub fn set_template(&mut self, tpl: String) {
        self.route_dirty = true;
        self.route.template_input = tpl;
        self.recompute_live_preview();
    }

    pub fn set_ignore(&mut self, ignore: String) {
        self.route_dirty = true;
        self.route.ignore_input = ignore;
        self.recompute_live_preview();
    }

    pub fn set_collision(&mut self, collision: CollisionPolicy) {
        self.route_dirty = true;
        self.route.collision = collision;
        self.recompute_live_preview();
    }

    pub fn set_max_mbps(&mut self, max_mbps: String) {
        self.route_dirty = true;
        self.route.max_mbps_input = max_mbps;
        self.validation = self.route.validate();
    }

    pub fn set_max_iops(&mut self, max_iops: String) {
        self.route_dirty = true;
        self.route.max_iops_input = max_iops;
        self.validation = self.route.validate();
    }

    pub fn refresh_doctor(&mut self, backend: &dyn TransportUiBackend) {
        self.doctor = backend.doctor_summary(&self.route.to_doctor_request());
    }

    pub fn build_plan_request(&self) -> Result<PlanBackendRequest, String> {
        let (source, destinations, transport) = self.validated_endpoints_and_transport()?;
        Ok(PlanBackendRequest {
            source,
            destinations,
            mode: self.route.mode,
            transform: self.route.to_path_transform_config(),
            transport,
            cloud: self.route.cloud.clone(),
            nas: self.route.nas.clone(),
            bearer_token_env: self.route.bearer_token_env.as_deref().and_then(non_empty),
            db_path: non_empty(&self.route.db_path_input),
            resume: self.route.resume,
            probe_headers: self.route.probe_headers,
        })
    }

    pub fn build_transfer_request(&self) -> Result<TransferBackendRequest, String> {
        let (source, destinations, transport) = self.validated_endpoints_and_transport()?;
        let entries = (!self.using_sample_entries && !self.source_entries.is_empty())
            .then(|| self.source_entries.iter().map(|(e, _)| e.clone()).collect());
        Ok(TransferBackendRequest {
            source,
            destinations,
            mode: self.route.mode,
            transform: self.route.to_path_transform_config(),
            transport,
            cloud: self.route.cloud.clone(),
            nas: self.route.nas.clone(),
            bearer_token_env: self.route.bearer_token_env.as_deref().and_then(non_empty),
            db_path: non_empty(&self.route.db_path_input),
            resume: self.route.resume,
            entries,
        })
    }

    fn validated_endpoints_and_transport(
        &self,
    ) -> Result<(EndpointUri, Vec<EndpointUri>, TransportConfig), String> {
        let v = self.route.validate();
        let source = v.source?;
        let mut destinations = Vec::with_capacity(v.destinations.len());
        for res in v.destinations {
            destinations.push(res?);
        }
        if destinations.is_empty() {
            return Err("add at least one destination URI".to_owned());
        }
        if let Some(err) = v.template_error {
            return Err(err);
        }
        if let Some(err) = v.route_error {
            return Err(err);
        }
        let transport = self.route.to_transport_config()?;
        Ok((source, destinations, transport))
    }

    pub fn request_plan(&mut self, backend: &mut dyn TransportUiBackend) {
        self.last_error = None;
        self.refresh_doctor(backend);
        match self.build_plan_request().and_then(|req| backend.plan(req)) {
            Ok(job_id) => {
                self.active_job_id = Some(job_id);
                self.snapshot.job_id = job_id;
                self.snapshot.state = TransferRunState::Planning;
                self.snapshot.status_message = "Scanning source & resolving plan...".to_owned();
            }
            Err(e) => {
                self.last_error = Some(e);
            }
        }
    }

    pub fn request_start_transfer(&mut self, backend: &mut dyn TransportUiBackend) {
        self.last_error = None;
        self.refresh_doctor(backend);
        match self
            .build_transfer_request()
            .and_then(|req| backend.start_transfer(req))
        {
            Ok(job_id) => {
                self.active_job_id = Some(job_id);
                self.snapshot = TransferSnapshot {
                    job_id,
                    state: TransferRunState::Running,
                    status_message: "Starting transfer...".to_owned(),
                    ..Default::default()
                };
            }
            Err(e) => {
                self.last_error = Some(e);
            }
        }
    }

    pub fn request_cancel(&mut self, backend: &mut dyn TransportUiBackend) {
        if let Some(job_id) = self.active_job_id {
            backend.cancel(job_id);
            if self.snapshot.state.is_active() {
                self.snapshot.state = TransferRunState::Cancelling;
                self.snapshot.status_message = "Cancelling transfer...".to_owned();
            }
        }
    }

    pub fn request_load_catalog(
        &mut self,
        backend: &mut dyn TransportUiBackend,
        rebuild_cache: bool,
    ) {
        self.catalog.last_error = None;
        match self
            .catalog
            .build_open_request(rebuild_cache)
            .and_then(|req| backend.load_catalog(req))
        {
            Ok(job_id) => {
                self.catalog.active_job_id = Some(job_id);
                self.catalog.busy = true;
                self.catalog.status_message = "Opening catalog...".to_owned();
            }
            Err(e) => {
                self.catalog.busy = false;
                self.catalog.last_error = Some(e);
            }
        }
    }

    pub fn request_search_catalog(&mut self, backend: &mut dyn TransportUiBackend) {
        self.catalog.last_error = None;
        match self
            .catalog
            .build_search_request()
            .and_then(|req| backend.search_catalog(req))
        {
            Ok(job_id) => {
                self.catalog.active_job_id = Some(job_id);
                self.catalog.busy = true;
                self.catalog.status_message = "Searching catalog...".to_owned();
            }
            Err(e) => {
                self.catalog.busy = false;
                self.catalog.last_error = Some(e);
            }
        }
    }

    pub fn request_convert_catalog(&mut self, backend: &mut dyn TransportUiBackend) {
        self.catalog.last_error = None;
        match self
            .catalog
            .build_convert_request()
            .and_then(|req| backend.convert_catalog(req))
        {
            Ok(job_id) => {
                self.catalog.active_job_id = Some(job_id);
                self.catalog.busy = true;
                self.catalog.status_message = if self.catalog.dry_run {
                    "Running conversion dry-run...".to_owned()
                } else {
                    "Converting catalog...".to_owned()
                };
            }
            Err(e) => {
                self.catalog.busy = false;
                self.catalog.last_error = Some(e);
            }
        }
    }

    pub fn request_sync_catalog(&mut self, backend: &mut dyn TransportUiBackend) {
        self.catalog.last_error = None;
        match self
            .catalog
            .build_sync_request()
            .and_then(|req| backend.sync_catalog(req))
        {
            Ok(job_id) => {
                self.catalog.active_job_id = Some(job_id);
                self.catalog.busy = true;
                self.catalog.status_message = "Syncing checkout with hub...".to_owned();
            }
            Err(e) => {
                self.catalog.busy = false;
                self.catalog.last_error = Some(e);
            }
        }
    }

    pub fn poll_backend(&mut self, backend: &mut dyn TransportUiBackend) {
        let mut refresh_doctor = false;
        let mut auto_load_catalog = false;
        for ev in backend.poll_progress() {
            if matches!(ev, BackendEvent::RouteLoaded(_))
                && !self.route_dirty
                && self.active_job_id.is_none()
            {
                refresh_doctor = true;
            }
            if let BackendEvent::CatalogConfigured { catalog_path } = &ev
                && self.catalog.catalog_path.trim().is_empty()
                && self.catalog.active_job_id.is_none()
                && !catalog_path.trim().is_empty()
            {
                auto_load_catalog = true;
            }
            self.apply_backend_event(ev);
        }
        if refresh_doctor {
            self.refresh_doctor(backend);
        }
        if auto_load_catalog {
            self.request_load_catalog(backend, false);
        }
    }

    pub fn apply_backend_event(&mut self, ev: BackendEvent) {
        match ev {
            BackendEvent::Planned {
                job_id,
                plan,
                entries,
                is_sample,
            } => {
                if self.active_job_id != Some(job_id) {
                    return;
                }
                self.active_job_id = None;
                if self.snapshot.state == TransferRunState::Cancelling {
                    self.snapshot.state = TransferRunState::Cancelled;
                    self.snapshot.status_message = "Plan cancelled".to_owned();
                    return;
                }
                let current_src = EndpointUri::parse(self.route.source_input.trim()).ok();
                if current_src.as_ref() != Some(&plan.source) {
                    self.snapshot.state = TransferRunState::Idle;
                    self.snapshot.status_message = "Plan discarded (source URI changed)".to_owned();
                    return;
                }
                self.source_entries = entries;
                self.using_sample_entries = is_sample;
                self.preview = from_transfer_plan(&plan);
                if self.snapshot.state == TransferRunState::Planning {
                    self.snapshot.state = TransferRunState::Idle;
                    self.snapshot.status_message = format!(
                        "Planned {} files ({} skipped)",
                        self.preview.planned_count,
                        self.preview.ignored_count + self.preview.already_completed_count
                    );
                }
            }
            BackendEvent::PlanCancelled { job_id } => {
                if self.active_job_id != Some(job_id) {
                    return;
                }
                self.active_job_id = None;
                self.snapshot.state = TransferRunState::Cancelled;
                self.snapshot.status_message = "Plan cancelled".to_owned();
            }
            BackendEvent::PlanFailed { job_id, error } => {
                if self.active_job_id != Some(job_id) {
                    return;
                }
                self.active_job_id = None;
                self.last_error = Some(error.clone());
                self.snapshot.state = TransferRunState::Failed;
                self.snapshot.status_message = error;
            }
            BackendEvent::Progress(snap) => {
                if self.active_job_id != Some(snap.job_id) {
                    return;
                }
                if self.snapshot.state == TransferRunState::Cancelling {
                    let mut next = snap;
                    next.state = TransferRunState::Cancelling;
                    next.status_message = "Cancelling transfer...".to_owned();
                    self.snapshot = next;
                } else {
                    self.snapshot = snap;
                }
            }
            BackendEvent::Finished { job_id, snapshot } => {
                if self.active_job_id != Some(job_id) {
                    return;
                }
                self.active_job_id = None;
                self.snapshot = snapshot;
            }
            BackendEvent::DoctorUpdated(summary) => {
                self.doctor = summary;
            }
            BackendEvent::RouteLoaded(route) => {
                if !self.route_dirty && self.active_job_id.is_none() {
                    self.route = *route;
                    self.recompute_live_preview();
                }
            }
            BackendEvent::CatalogConfigured { catalog_path } => {
                if self.catalog.catalog_path.trim().is_empty()
                    && self.catalog.active_job_id.is_none()
                    && !catalog_path.trim().is_empty()
                {
                    self.catalog.catalog_path = catalog_path;
                    self.ui_mode = UiMode::Catalog;
                }
            }
            BackendEvent::CatalogLoaded {
                job_id,
                catalog_id,
                backend,
                hits,
                facets,
                checkout_status,
            } => {
                if self.catalog.active_job_id != Some(job_id) {
                    return;
                }
                self.catalog.active_job_id = None;
                self.catalog.busy = false;
                self.catalog.last_error = None;
                self.catalog.catalog_id = Some(catalog_id);
                self.catalog.backend_label = Some(backend);
                self.catalog.search_elapsed_us = None;
                let prev_hub = self
                    .catalog
                    .checkout_status
                    .as_ref()
                    .and_then(|s| s.hub_uri.as_deref())
                    .map(str::trim)
                    .unwrap_or("");
                let prev_env = self
                    .catalog
                    .checkout_status
                    .as_ref()
                    .and_then(|s| s.pg_password_env.as_deref())
                    .map(str::trim)
                    .unwrap_or("");
                let sync_hub_cur = self.catalog.sync_hub_uri.trim();
                let env_cur = self.catalog.pg_password_env.trim();
                if let Some(st) = &checkout_status {
                    if sync_hub_cur.is_empty() || sync_hub_cur == prev_hub {
                        self.catalog.sync_hub_uri = st.hub_uri.clone().unwrap_or_default();
                    }
                    if env_cur.is_empty() || env_cur == prev_env {
                        self.catalog.pg_password_env =
                            st.pg_password_env.clone().unwrap_or_default();
                    }
                } else {
                    if sync_hub_cur == prev_hub {
                        self.catalog.sync_hub_uri.clear();
                    }
                    if env_cur == prev_env {
                        self.catalog.pg_password_env.clear();
                    }
                }
                self.catalog.checkout_status = checkout_status;
                self.catalog.facets = facets;
                self.catalog.total_hits = Some(self.catalog.facets.total_assets);
                self.catalog.hits = hits;
                sync_selected_asset(&mut self.catalog);
                self.catalog.status_message = format!(
                    "Loaded {} asset(s) ({} total in catalog)",
                    self.catalog.hits.len(),
                    self.catalog.facets.total_assets
                );
            }
            BackendEvent::CatalogSearchResults {
                job_id,
                catalog_id,
                backend,
                query: _,
                total,
                elapsed_us,
                hits,
                facets,
            } => {
                if self.catalog.active_job_id != Some(job_id) {
                    return;
                }
                self.catalog.active_job_id = None;
                self.catalog.busy = false;
                self.catalog.last_error = None;
                self.catalog.catalog_id = Some(catalog_id);
                self.catalog.backend_label = Some(backend);
                self.catalog.search_elapsed_us = Some(elapsed_us);
                if let Some(f) = facets {
                    self.catalog.facets = f;
                }
                self.catalog.total_hits = Some(total);
                self.catalog.hits = hits;
                sync_selected_asset(&mut self.catalog);
                self.catalog.status_message = format!("Found {total} hit(s) in {elapsed_us} us");
            }
            BackendEvent::CatalogConverted { job_id, report } => {
                if self.catalog.active_job_id != Some(job_id) {
                    return;
                }
                self.catalog.active_job_id = None;
                self.catalog.busy = false;
                self.catalog.last_error = None;
                self.catalog.status_message = format!(
                    "Converted {} -> {} (dry_run={}): {} asset(s), L={} A={} P={}",
                    report.source_format,
                    report.target_format,
                    report.dry_run,
                    report.assets_processed,
                    report.lossless_count,
                    report.approximate_count,
                    report.passthrough_count,
                );
                self.catalog.last_report = Some(report);
            }
            BackendEvent::CatalogSynced {
                job_id,
                sync,
                checkout_status,
                hits,
                facets,
            } => {
                if self.catalog.active_job_id != Some(job_id) {
                    return;
                }
                self.catalog.active_job_id = None;
                self.catalog.busy = false;
                self.catalog.last_error = None;
                self.catalog.catalog_id = Some(sync.catalog_id.clone());
                self.catalog.checkout_status = checkout_status;
                self.catalog.facets = facets;
                self.catalog.total_hits = Some(self.catalog.facets.total_assets);
                self.catalog.hits = hits;
                sync_selected_asset(&mut self.catalog);
                self.catalog.status_message = format!(
                    "Synced with {} (pushed {}, pulled {}, pending {}, converged={})",
                    sync.hub_uri,
                    sync.pushed_events,
                    sync.pulled_events,
                    sync.pending_local_events,
                    sync.converged
                );
                self.catalog.last_sync = Some(sync);
            }
            BackendEvent::CatalogFailed {
                job_id,
                operation,
                error,
            } => {
                if self.catalog.active_job_id != Some(job_id) {
                    return;
                }
                self.catalog.active_job_id = None;
                self.catalog.busy = false;
                self.catalog.last_error = Some(error.clone());
                self.catalog.status_message = format!("{operation} failed: {error}");
            }
            BackendEvent::MediaPreviewReady { .. }
            | BackendEvent::MediaPreviewFailed { .. }
            | BackendEvent::AssetDetailLoaded { .. }
            | BackendEvent::AssetDetailFailed { .. }
            | BackendEvent::LibraryUpdated { .. }
            | BackendEvent::IoStateUpdated { .. }
            | BackendEvent::CatalogMutated { .. }
            | BackendEvent::EditApplied { .. }
            | BackendEvent::PeopleUpdated { .. }
            | BackendEvent::SettingsUpdated { .. } => {}
        }
    }
}

fn sync_selected_asset(cat: &mut CatalogUiState) {
    if let Some(sel) = &cat.selected_asset_id
        && cat.hits.iter().any(|h| &h.asset_id == sel)
    {
        return;
    }
    cat.selected_asset_id = cat.hits.first().map(|h| h.asset_id.clone());
}

fn non_empty(s: &str) -> Option<String> {
    let t = s.trim();
    (!t.is_empty()).then(|| t.to_owned())
}
