use std::sync::Arc;

use mudroom_core::{
    CaptureMeta, CloudConfig, EndpointScheme, EndpointUri, EntryMeta, NasConfig,
    PathTransformConfig, TransferMode, TransferPlan, TransportConfig,
};
use serde::{Deserialize, Serialize};

use crate::catalog::{
    CatalogAssetRow, CatalogCheckoutUiStatus, CatalogConversionSummary, CatalogConvertRequest,
    CatalogFacets, CatalogOpenRequest, CatalogSearchRequest, CatalogSyncRequest,
    CatalogSyncSummary,
};
use crate::doctor::{DoctorRequest, DoctorSummary, EnvVarPresence, evaluate_doctor_with_lookup};
use crate::media::{AssetDetailSnapshot, MediaPreviewStatus, PreviewTier};
use crate::plan::{build_plan_preview, sample_entries};
use crate::state::RouteBuilderState;

/// Maximum number of recent error entries retained in a [`TransferSnapshot`].
pub const MAX_RECENT_ERRORS: usize = 32;

/// Target snapshot publish cadence (~30 Hz = 33 ms).
pub const PROGRESS_COALESCE_INTERVAL_MS: u64 = 33;

/// Request passed to [`TransportUiBackend::plan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanBackendRequest {
    pub source: EndpointUri,
    pub destinations: Vec<EndpointUri>,
    pub mode: TransferMode,
    pub transform: PathTransformConfig,
    pub transport: TransportConfig,
    pub cloud: CloudConfig,
    pub nas: NasConfig,
    pub bearer_token_env: Option<String>,
    pub db_path: Option<String>,
    pub resume: bool,
    pub probe_headers: bool,
}

/// Request passed to [`TransportUiBackend::start_transfer`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferBackendRequest {
    pub source: EndpointUri,
    pub destinations: Vec<EndpointUri>,
    pub mode: TransferMode,
    pub transform: PathTransformConfig,
    pub transport: TransportConfig,
    pub cloud: CloudConfig,
    pub nas: NasConfig,
    pub bearer_token_env: Option<String>,
    pub db_path: Option<String>,
    pub resume: bool,
    pub entries: Option<Vec<EntryMeta>>,
}

/// Lifecycle state of an active or finished transfer job.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferRunState {
    #[default]
    Idle,
    Planning,
    Running,
    Cancelling,
    Completed,
    Cancelled,
    Failed,
}

impl TransferRunState {
    pub const fn is_active(self) -> bool {
        matches!(self, Self::Planning | Self::Running | Self::Cancelling)
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Idle => "Idle",
            Self::Planning => "Planning",
            Self::Running => "Running",
            Self::Cancelling => "Cancelling",
            Self::Completed => "Completed",
            Self::Cancelled => "Cancelled",
            Self::Failed => "Failed",
        }
    }
}

/// Per-destination lane status.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LaneStatus {
    #[default]
    Pending,
    Active,
    Done,
    PartialError,
    Cancelled,
}

impl LaneStatus {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Pending => "Pending",
            Self::Active => "Active",
            Self::Done => "Done",
            Self::PartialError => "Errors",
            Self::Cancelled => "Cancelled",
        }
    }
}

/// Live progress counters for one destination sink lane.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DestLaneProgress {
    pub dest_uri: String,
    pub scheme: Option<EndpointScheme>,
    pub files_done: usize,
    pub files_failed: usize,
    pub files_total: usize,
    pub bytes_written: u64,
    pub bytes_total: u64,
    pub throughput_mb_s: f64,
    pub active_workers: usize,
    pub status: LaneStatus,
    pub last_error: Option<String>,
    pub retryable: bool,
}

impl DestLaneProgress {
    pub fn fraction(&self) -> f32 {
        if self.bytes_total > 0 {
            (self.bytes_written as f64 / self.bytes_total as f64).clamp(0.0, 1.0) as f32
        } else if self.files_total > 0 {
            ((self.files_done + self.files_failed) as f64 / self.files_total as f64).clamp(0.0, 1.0)
                as f32
        } else if self.status == LaneStatus::Done {
            1.0
        } else {
            0.0
        }
    }
}

/// 4-Pool engine telemetry (`SlabPool`, copy/stripe methods, `RateLimiter`).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PoolTelemetry {
    pub slab_size_bytes: usize,
    pub slab_total: usize,
    pub slab_in_use: usize,
    pub slab_budget_bytes: u64,
    pub slab_peak_bytes: u64,
    pub slab_reuses: u64,
    pub slab_reuse_pct: f64,
    pub kernel_copies: u64,
    pub striped_reads: u64,
    pub streamed_reads: u64,
    pub buffered_fallbacks: u64,
    pub bytes_granted: u64,
    pub ops_granted: u64,
    pub rate_waits: u64,
}

/// Structured transfer failure entry surfaced to the UI error list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferErrorEntry {
    pub source_key: String,
    pub dest_uri: String,
    pub message: String,
    pub retryable: bool,
}

/// Coalesced progress & telemetry snapshot delivered to the UI at up to 30 Hz.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TransferSnapshot {
    pub job_id: u64,
    pub state: TransferRunState,
    pub files_succeeded: usize,
    pub files_failed: usize,
    pub files_ignored: usize,
    pub files_total: usize,
    pub bytes_read: u64,
    pub total_bytes: u64,
    pub throughput_mb_s: f64,
    pub lanes: Vec<DestLaneProgress>,
    pub telemetry: PoolTelemetry,
    pub recent_errors: Vec<TransferErrorEntry>,
    pub status_message: String,
}

/// Asynchronous events emitted by a [`TransportUiBackend`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum BackendEvent {
    Planned {
        job_id: u64,
        plan: TransferPlan,
        entries: Vec<(EntryMeta, Option<CaptureMeta>)>,
        is_sample: bool,
    },
    PlanCancelled {
        job_id: u64,
    },
    PlanFailed {
        job_id: u64,
        error: String,
    },
    Progress(TransferSnapshot),
    Finished {
        job_id: u64,
        snapshot: TransferSnapshot,
    },
    DoctorUpdated(DoctorSummary),
    RouteLoaded(Box<RouteBuilderState>),
    CatalogConfigured {
        catalog_path: String,
    },
    CatalogLoaded {
        job_id: u64,
        catalog_id: String,
        backend: String,
        hits: Vec<CatalogAssetRow>,
        facets: CatalogFacets,
        checkout_status: Option<CatalogCheckoutUiStatus>,
    },
    CatalogSearchResults {
        job_id: u64,
        catalog_id: String,
        backend: String,
        query: String,
        total: usize,
        elapsed_us: u64,
        hits: Vec<CatalogAssetRow>,
        facets: Option<CatalogFacets>,
    },
    CatalogConverted {
        job_id: u64,
        report: CatalogConversionSummary,
    },
    CatalogSynced {
        job_id: u64,
        sync: CatalogSyncSummary,
        checkout_status: Option<CatalogCheckoutUiStatus>,
        hits: Vec<CatalogAssetRow>,
        facets: CatalogFacets,
    },
    CatalogFailed {
        job_id: u64,
        operation: String,
        error: String,
    },
    MediaPreviewReady {
        job_id: u64,
        status: MediaPreviewStatus,
    },
    MediaPreviewFailed {
        job_id: u64,
        asset_id: String,
        tier: PreviewTier,
        frame_epoch: u64,
        error: String,
    },
    AssetDetailLoaded {
        job_id: u64,
        detail: Box<AssetDetailSnapshot>,
    },
    AssetDetailFailed {
        job_id: u64,
        asset_id: String,
        error: String,
    },
    LibraryUpdated {
        library_path: String,
    },
    IoStateUpdated {
        scope: String,
    },
    CatalogMutated {
        catalog_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        batch_id: Option<String>,
        events_emitted: usize,
    },
    EditApplied {
        catalog_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        batch_id: Option<String>,
        dry_run: bool,
    },
    PeopleUpdated {
        catalog_id: String,
        events_emitted: usize,
    },
    SettingsUpdated {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        config_path: Option<String>,
        saved: bool,
    },
}

/// Non-blocking backend boundary for planning, executing, cancelling, and diagnosing
/// Mudroom transport runs from the GPU UI thread.
pub trait TransportUiBackend: Send {
    /// Starts an asynchronous scan/plan job and returns its `job_id`.
    fn plan(&mut self, req: PlanBackendRequest) -> Result<u64, String>;

    /// Starts an asynchronous `M -> N` scan/plan job across multiple sources and returns its `job_id`.
    fn plan_multi(
        &mut self,
        sources: Vec<EndpointUri>,
        mut req: PlanBackendRequest,
    ) -> Result<u64, String> {
        if sources.len() > 1 {
            return Err("multi-source plan is not supported by this backend".to_owned());
        }
        if let Some(first) = sources.into_iter().next() {
            req.source = first;
        }
        self.plan(req)
    }

    /// Starts an asynchronous transfer job and returns its `job_id`.
    fn start_transfer(&mut self, req: TransferBackendRequest) -> Result<u64, String>;

    /// Starts an asynchronous `M -> N` deduplicated transfer job across multiple sources.
    fn start_transfer_multi(
        &mut self,
        sources: Vec<EndpointUri>,
        mut req: TransferBackendRequest,
    ) -> Result<u64, String> {
        if sources.len() > 1 {
            return Err("multi-source transfer is not supported by this backend".to_owned());
        }
        if let Some(first) = sources.into_iter().next() {
            req.source = first;
        }
        self.start_transfer(req)
    }

    /// Requests immediate cancellation of `job_id`.
    fn cancel(&mut self, job_id: u64);

    /// Drains any pending backend events without blocking the UI thread.
    fn poll_progress(&mut self) -> Vec<BackendEvent>;

    /// Evaluates endpoint readiness and env-var bindings (never reads raw secret values).
    fn doctor_summary(&self, req: &DoctorRequest) -> DoctorSummary;

    /// Returns `true` when this backend can execute real local/remote transfers.
    fn supports_live_transfer(&self) -> bool {
        true
    }

    /// Registers an optional repaint callback triggered when async events arrive.
    fn set_repaint_callback(&mut self, _cb: Arc<dyn Fn() + Send + Sync>) {}

    /// Opens or reloads a catalog file, checkout directory, or remote hub asynchronously.
    fn load_catalog(&mut self, _req: CatalogOpenRequest) -> Result<u64, String> {
        Err("Catalog backend unavailable".to_owned())
    }

    /// Executes an FTS5 / hub faceted search asynchronously.
    fn search_catalog(&mut self, _req: CatalogSearchRequest) -> Result<u64, String> {
        Err("Catalog backend unavailable".to_owned())
    }

    /// Runs star-topology conversion across all 8 catalog formats asynchronously.
    fn convert_catalog(&mut self, _req: CatalogConvertRequest) -> Result<u64, String> {
        Err("Catalog backend unavailable".to_owned())
    }

    /// Bidirectionally syncs a local `CatalogCheckout` with a Postgres or I/O hub asynchronously.
    fn sync_catalog(&mut self, _req: CatalogSyncRequest) -> Result<u64, String> {
        Err("Catalog backend unavailable".to_owned())
    }

    /// Fetches or decodes a lazy media preview for `(asset_id, tier)` stamped with `frame_epoch`.
    fn fetch_media_preview(
        &mut self,
        _asset_id: &str,
        _tier: PreviewTier,
        _frame_epoch: u64,
    ) -> Result<u64, String> {
        Err("Media preview backend unavailable".to_owned())
    }

    /// Fetches full asset detail (locations, surrogate availability, EXIF pill) for `asset_id`.
    fn fetch_asset_detail(&mut self, _asset_id: &str) -> Result<u64, String> {
        Err("Asset detail backend unavailable".to_owned())
    }

    /// Cancels queued/in-flight media preview work older than `min_frame_epoch`.
    fn cancel_media_before_epoch(&mut self, _min_frame_epoch: u64) {}
}

/// Canonical UI backend trait alias.
pub use TransportUiBackend as UiBackend;

/// Pure-Rust `wasm32`-compatible preview backend used by the browser PWA when
/// running without an active `mud ui --web` HTTP/SSE remote backend.
#[derive(Debug, Default)]
pub struct PreviewBackend {
    next_id: u64,
    events: Vec<BackendEvent>,
}

impl PreviewBackend {
    pub fn new() -> Self {
        Self::default()
    }
}

impl TransportUiBackend for PreviewBackend {
    fn plan(&mut self, req: PlanBackendRequest) -> Result<u64, String> {
        self.next_id += 1;
        let job_id = self.next_id;
        let entries = sample_entries();
        let dest_strs: Vec<String> = req.destinations.iter().map(ToString::to_string).collect();
        let preview = build_plan_preview(
            req.source.as_str(),
            &dest_strs,
            req.mode,
            &req.transform,
            &entries,
        );
        if let Some(err) = preview.error {
            self.events
                .push(BackendEvent::PlanFailed { job_id, error: err });
            return Ok(job_id);
        }
        let tx = mudroom_core::PathTransform::compile(req.transform).map_err(|e| e.to_string())?;
        let plan = tx
            .plan_batch(req.source, &req.destinations, req.mode, &entries)
            .map_err(|e| e.to_string())?;
        self.events.push(BackendEvent::Planned {
            job_id,
            plan,
            entries,
            is_sample: true,
        });
        Ok(job_id)
    }

    fn start_transfer(&mut self, _req: TransferBackendRequest) -> Result<u64, String> {
        Err(
            "Browser/PWA preview mode: connect to a host daemon for live transfer execution"
                .to_owned(),
        )
    }

    fn cancel(&mut self, _job_id: u64) {}

    fn poll_progress(&mut self) -> Vec<BackendEvent> {
        std::mem::take(&mut self.events)
    }

    fn doctor_summary(&self, req: &DoctorRequest) -> DoctorSummary {
        evaluate_doctor_with_lookup(req, |_| EnvVarPresence::UnknownRemote)
    }

    fn supports_live_transfer(&self) -> bool {
        false
    }

    fn load_catalog(&mut self, _req: CatalogOpenRequest) -> Result<u64, String> {
        Err(
            "Browser/PWA preview mode: connect to a host daemon for live catalog operations"
                .to_owned(),
        )
    }

    fn search_catalog(&mut self, _req: CatalogSearchRequest) -> Result<u64, String> {
        Err("Browser/PWA preview mode: connect to a host daemon for live catalog search".to_owned())
    }

    fn convert_catalog(&mut self, _req: CatalogConvertRequest) -> Result<u64, String> {
        Err("Browser/PWA preview mode: connect to a host daemon for catalog conversion".to_owned())
    }

    fn sync_catalog(&mut self, _req: CatalogSyncRequest) -> Result<u64, String> {
        Err("Browser/PWA preview mode: connect to a host daemon for catalog sync".to_owned())
    }
}
