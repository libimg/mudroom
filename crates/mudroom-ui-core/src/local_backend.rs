use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use libimg_codec::{
    JpegEncodeOptions, JpegScale, JpegScaledDecodeOptions, MetadataProbeOptions, PreflightedBytes,
    check_container_prefix_preflight, decode_auto, decode_jpeg_scaled, embed_jpeg_icc,
    encode_jpeg_with_options, encode_png, encode_webp, probe_container_metadata_bytes,
};
use libimg_core::{
    BitDepth, ChannelLayout, Cicp, ColorInfo, ImageSpec, ImgResult, Orientation, PixelFormat,
    Primaries, ResourceBudget, SampleType,
};
use libimg_io::{ByteSink, ByteSource, CancellationToken, SlabPoolStats};
use mudroom_catalog::{
    ActorId, Asset, CatalogFormat, CatalogPredicateQuery, CatalogSearchHit, CatalogState,
    CatalogStore, CollectionKind, ColorLabel, ConversionDirection, ConversionReport, EditDelta,
    ExportOptions, FidelityTier, Flag, ImportOptions, LibraryStore, Rating, SearchSort,
    SmartPredicate, SqliteCatalogStore, TagPath, VariantId, convert_catalog as run_convert_catalog,
    import_with_format, load_remote_store_state, redact_uri_credentials, sync_with_remote,
};
use mudroom_core::{
    AssetId, CloudConfig, CollisionPolicy, EndpointScheme, EndpointUri, EntryMeta, LocationDef,
    LocationId, MudroomConfig, NasConfig, PathTransform, PlannedTransfer, ReachabilityState,
    RelPath, RepoBackendKind, RepoRemote, RepoRole, Result as MudroomResult, TransferError,
    TransferPlan, TransferStatus, parse_query,
};
use mudroom_io::{
    BatchTransferRequest, CommitOutcome, DestEndpoint, FileEndpoint, HttpConfig, ListingResult,
    MultiSourceInput, MultiSourceTransferRequest, OpenedRandom, OpenedStream, SeenStore,
    SourceEndpoint, StagedSink, TransportEngine, open_dest_with, open_source_with,
};

use crate::backend::{
    BackendEvent, DestLaneProgress, LaneStatus, MAX_RECENT_ERRORS, PROGRESS_COALESCE_INTERVAL_MS,
    PlanBackendRequest, PoolTelemetry, TransferBackendRequest, TransferErrorEntry,
    TransferRunState, TransferSnapshot, TransportUiBackend,
};
use crate::catalog::{
    CatalogAssetRow, CatalogCheckoutMode, CatalogCheckoutUiStatus, CatalogConversionSummary,
    CatalogConvertRequest, CatalogDiagnosticRow, CatalogFacetEntry, CatalogFacets,
    CatalogFidelityTier, CatalogFormatUi, CatalogJudgmentCallRow, CatalogLocationSummary,
    CatalogOpenRequest, CatalogOpenResponse, CatalogSearchRequest, CatalogSearchResponse,
    CatalogSyncRequest, CatalogSyncResponse, CatalogSyncSummary, CatalogVariantSummary,
    EditHistogramPayload, RenderedEditPreview,
};
use crate::doctor::{
    DoctorRequest, DoctorSummary, EnvVarPresence, check_endpoint_credential_isolation,
    evaluate_doctor_with_lookup,
};
use crate::media::{
    AssetDetailSnapshot, CachedPreviewEntry, MediaExifPill, MediaPreviewCache, MediaPreviewImage,
    MediaPreviewStatus, PreviewOutputFormat, PreviewTier, color_space_label,
    decode_preview_bytes_with_libimg, decoded_image_to_rgba8, downscale_rgba8,
    extract_embedded_jpeg_from_bytes, extract_jpeg_app1_ifd1_thumb, looks_like_lossless_sof3,
};

const EVENT_CHANNEL_CAPACITY: usize = 256;

/// Pluggable source endpoint opener (defaults to [`mudroom_io::open_source_with`]).
pub type SourceOpener = Arc<
    dyn Fn(
            &EndpointUri,
            &HttpConfig,
            &CloudConfig,
            &NasConfig,
        ) -> MudroomResult<Arc<dyn SourceEndpoint>>
        + Send
        + Sync,
>;

/// Pluggable destination endpoint opener (defaults to [`mudroom_io::open_dest_with`]).
pub type DestOpener = Arc<
    dyn Fn(
            &EndpointUri,
            &HttpConfig,
            &CloudConfig,
            &NasConfig,
        ) -> MudroomResult<Arc<dyn DestEndpoint>>
        + Send
        + Sync,
>;

#[derive(Default)]
struct JobCancelHandle {
    cancelled: AtomicBool,
    token: Mutex<Option<CancellationToken>>,
}

impl JobCancelHandle {
    fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        if let Some(tok) = self
            .token
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
        {
            tok.cancel();
        }
    }

    fn attach(&self, tok: CancellationToken) {
        let mut guard = self.token.lock().unwrap_or_else(|p| p.into_inner());
        if self.cancelled.load(Ordering::Acquire) {
            tok.cancel();
        }
        *guard = Some(tok);
    }

    fn is_cancelled(&self) -> bool {
        if self.cancelled.load(Ordering::Acquire) {
            return true;
        }
        self.token
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
    }
}

const DEFAULT_MEDIA_STREAM_ID: &str = "__default";
const MAX_MEDIA_STREAMS: usize = 256;

/// Cached opened catalog state + disposable SQLite FTS5 index + catalog-scoped preview cache.
struct CachedCatalog {
    key: String,
    state: CatalogState,
    assets_by_id: HashMap<AssetId, Asset>,
    store: SqliteCatalogStore,
    checkout_status: Option<CatalogCheckoutUiStatus>,
    local_reachability: BTreeMap<LocationId, ReachabilityState>,
    local_aliases: BTreeMap<LocationId, EndpointUri>,
    preview_cache: Mutex<MediaPreviewCache>,
}

fn library_local_context(
    lib: &LibraryStore,
) -> (
    BTreeMap<LocationId, ReachabilityState>,
    BTreeMap<LocationId, EndpointUri>,
) {
    let mut reach = BTreeMap::new();
    let mut aliases = BTreeMap::new();
    if let Ok(recs) = lib.list_locations() {
        for r in recs {
            reach.insert(r.id.clone(), r.reachability);
            if let Ok(ep) = EndpointUri::parse(&r.redacted_uri) {
                aliases.insert(r.id, ep);
            }
        }
    }
    (reach, aliases)
}

fn build_assets_index(state: &CatalogState) -> HashMap<AssetId, Asset> {
    state
        .active_assets()
        .into_iter()
        .map(|a| (a.id, a))
        .collect()
}

/// Thread-safe handle allowing HTTP handlers or background workers to execute catalog
/// open/search/convert/sync and media preview rendering without holding the [`LocalBackend`] mutex.
#[derive(Clone)]
pub struct CatalogEngineHandle {
    cache: Arc<Mutex<Option<Arc<CachedCatalog>>>>,
    stream_epochs: Arc<Mutex<HashMap<String, u64>>>,
    cloud: CloudConfig,
    nas: NasConfig,
}

type RepaintCallback = Arc<Mutex<Option<Arc<dyn Fn() + Send + Sync>>>>;

/// Non-blocking local backend running [`TransportEngine`] on background worker threads
/// and publishing coalesced 30 Hz progress snapshots without blocking the UI thread.
pub struct LocalBackend {
    next_id: u64,
    tx: SyncSender<BackendEvent>,
    rx: Receiver<BackendEvent>,
    latest_progress: Arc<Mutex<Option<TransferSnapshot>>>,
    cancellations: Arc<Mutex<HashMap<u64, Arc<JobCancelHandle>>>>,
    open_source: SourceOpener,
    open_dest: DestOpener,
    catalog_cache: Arc<Mutex<Option<Arc<CachedCatalog>>>>,
    stream_epochs: Arc<Mutex<HashMap<String, u64>>>,
    cloud: CloudConfig,
    nas: NasConfig,
    repaint_cb: RepaintCallback,
}

/// Alias matching [`LocalBackend`] for UI/media consumers.
pub type LocalUiBackend = LocalBackend;

impl Default for LocalBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl LocalBackend {
    pub fn new() -> Self {
        Self::with_openers(Arc::new(open_source_with), Arc::new(open_dest_with))
    }

    pub fn with_openers(open_source: SourceOpener, open_dest: DestOpener) -> Self {
        let (tx, rx) = mpsc::sync_channel(EVENT_CHANNEL_CAPACITY);
        Self {
            next_id: 0,
            tx,
            rx,
            latest_progress: Arc::new(Mutex::new(None)),
            cancellations: Arc::new(Mutex::new(HashMap::new())),
            open_source,
            open_dest,
            catalog_cache: Arc::new(Mutex::new(None)),
            stream_epochs: Arc::new(Mutex::new(HashMap::new())),
            cloud: CloudConfig::default(),
            nas: NasConfig::default(),
            repaint_cb: Arc::new(Mutex::new(None)),
        }
    }

    pub fn with_configs(mut self, cloud: CloudConfig, nas: NasConfig) -> Self {
        self.cloud = cloud;
        self.nas = nas;
        self
    }

    /// Returns a cloneable catalog handle that runs without holding the backend lock.
    pub fn catalog_handle(&self) -> CatalogEngineHandle {
        CatalogEngineHandle {
            cache: Arc::clone(&self.catalog_cache),
            stream_epochs: Arc::clone(&self.stream_epochs),
            cloud: self.cloud.clone(),
            nas: self.nas.clone(),
        }
    }

    fn wake_ui(repaint_cb: &RepaintCallback) {
        let cb = repaint_cb.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if let Some(cb) = cb {
            cb();
        }
    }
}

impl TransportUiBackend for LocalBackend {
    fn plan(&mut self, req: PlanBackendRequest) -> Result<u64, String> {
        let transform =
            Arc::new(PathTransform::compile(req.transform.clone()).map_err(|e| e.to_string())?);
        req.transport.validate().map_err(|e| e.to_string())?;
        check_endpoint_credential_isolation(
            &req.source,
            &req.destinations,
            &req.cloud,
            &req.nas,
            req.bearer_token_env.as_deref(),
            env_is_set,
        )?;

        self.next_id += 1;
        let job_id = self.next_id;
        let tx = self.tx.clone();
        let open_source = Arc::clone(&self.open_source);
        let cancel_handle = Arc::new(JobCancelHandle::default());
        let cancellations = Arc::clone(&self.cancellations);
        cancellations
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(job_id, Arc::clone(&cancel_handle));

        thread::spawn(move || {
            let ev = run_plan_job(job_id, req, transform, &cancel_handle, &open_source);
            cancellations
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&job_id);
            let _ = tx.send(ev);
        });

        Ok(job_id)
    }

    fn plan_multi(
        &mut self,
        sources: Vec<EndpointUri>,
        req: PlanBackendRequest,
    ) -> Result<u64, String> {
        if sources.is_empty() {
            return Err("specify at least one source endpoint".to_owned());
        }
        if sources.len() == 1 {
            let mut single = req;
            single.source = sources.into_iter().next().unwrap();
            return self.plan(single);
        }
        let transform =
            Arc::new(PathTransform::compile(req.transform.clone()).map_err(|e| e.to_string())?);
        req.transport.validate().map_err(|e| e.to_string())?;
        for src in &sources {
            check_endpoint_credential_isolation(
                src,
                &req.destinations,
                &req.cloud,
                &req.nas,
                req.bearer_token_env.as_deref(),
                env_is_set,
            )?;
        }

        self.next_id += 1;
        let job_id = self.next_id;
        let tx = self.tx.clone();
        let open_source = Arc::clone(&self.open_source);
        let cancel_handle = Arc::new(JobCancelHandle::default());
        let cancellations = Arc::clone(&self.cancellations);
        cancellations
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(job_id, Arc::clone(&cancel_handle));

        thread::spawn(move || {
            let ev = run_plan_multi_job(
                job_id,
                sources,
                req,
                transform,
                &cancel_handle,
                &open_source,
            );
            cancellations
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&job_id);
            let _ = tx.send(ev);
        });

        Ok(job_id)
    }

    fn start_transfer(&mut self, req: TransferBackendRequest) -> Result<u64, String> {
        let transform =
            Arc::new(PathTransform::compile(req.transform.clone()).map_err(|e| e.to_string())?);
        req.transport.validate().map_err(|e| e.to_string())?;
        check_endpoint_credential_isolation(
            &req.source,
            &req.destinations,
            &req.cloud,
            &req.nas,
            req.bearer_token_env.as_deref(),
            env_is_set,
        )?;

        self.next_id += 1;
        let job_id = self.next_id;
        let cancel_handle = Arc::new(JobCancelHandle::default());
        self.cancellations
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(job_id, Arc::clone(&cancel_handle));

        let ctx = TransferJobCtx {
            job_id,
            req,
            transform,
            cancel_handle,
            cancellations: Arc::clone(&self.cancellations),
            tx: self.tx.clone(),
            latest_progress: Arc::clone(&self.latest_progress),
            open_source: Arc::clone(&self.open_source),
            open_dest: Arc::clone(&self.open_dest),
        };

        thread::spawn(move || run_transfer_job(ctx));

        Ok(job_id)
    }

    fn start_transfer_multi(
        &mut self,
        sources: Vec<EndpointUri>,
        req: TransferBackendRequest,
    ) -> Result<u64, String> {
        if sources.is_empty() {
            return Err("specify at least one source endpoint".to_owned());
        }
        if sources.len() == 1 {
            let mut single = req;
            single.source = sources.into_iter().next().unwrap();
            return self.start_transfer(single);
        }
        let transform =
            Arc::new(PathTransform::compile(req.transform.clone()).map_err(|e| e.to_string())?);
        req.transport.validate().map_err(|e| e.to_string())?;
        for src in &sources {
            check_endpoint_credential_isolation(
                src,
                &req.destinations,
                &req.cloud,
                &req.nas,
                req.bearer_token_env.as_deref(),
                env_is_set,
            )?;
        }

        self.next_id += 1;
        let job_id = self.next_id;
        let cancel_handle = Arc::new(JobCancelHandle::default());
        self.cancellations
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(job_id, Arc::clone(&cancel_handle));

        let ctx = TransferJobCtx {
            job_id,
            req,
            transform,
            cancel_handle,
            cancellations: Arc::clone(&self.cancellations),
            tx: self.tx.clone(),
            latest_progress: Arc::clone(&self.latest_progress),
            open_source: Arc::clone(&self.open_source),
            open_dest: Arc::clone(&self.open_dest),
        };

        thread::spawn(move || run_transfer_multi_job(sources, ctx));

        Ok(job_id)
    }

    fn cancel(&mut self, job_id: u64) {
        if let Some(handle) = self
            .cancellations
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&job_id)
            .cloned()
        {
            handle.cancel();
        }
    }

    fn poll_progress(&mut self) -> Vec<BackendEvent> {
        let mut out = Vec::new();
        if let Some(snap) = self
            .latest_progress
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            out.push(BackendEvent::Progress(snap));
        }
        while let Ok(ev) = self.rx.try_recv() {
            out.push(ev);
        }
        out
    }

    fn doctor_summary(&self, req: &DoctorRequest) -> DoctorSummary {
        evaluate_doctor_with_lookup(req, env_var_presence)
    }

    fn set_repaint_callback(&mut self, cb: Arc<dyn Fn() + Send + Sync>) {
        *self.repaint_cb.lock().unwrap_or_else(|p| p.into_inner()) = Some(cb);
    }

    fn load_catalog(&mut self, req: CatalogOpenRequest) -> Result<u64, String> {
        self.next_id += 1;
        let job_id = self.next_id;
        let tx = self.tx.clone();
        let handle = self.catalog_handle();
        let repaint = Arc::clone(&self.repaint_cb);
        thread::spawn(move || {
            let ev = match handle.open(&req) {
                Ok(resp) => BackendEvent::CatalogLoaded {
                    job_id,
                    catalog_id: resp.catalog_id,
                    backend: resp.backend,
                    hits: resp.hits,
                    facets: resp.facets,
                    checkout_status: resp.checkout_status,
                },
                Err(error) => BackendEvent::CatalogFailed {
                    job_id,
                    operation: "open".to_owned(),
                    error,
                },
            };
            let _ = tx.send(ev);
            Self::wake_ui(&repaint);
        });
        Ok(job_id)
    }

    fn search_catalog(&mut self, req: CatalogSearchRequest) -> Result<u64, String> {
        self.next_id += 1;
        let job_id = self.next_id;
        let tx = self.tx.clone();
        let handle = self.catalog_handle();
        let repaint = Arc::clone(&self.repaint_cb);
        thread::spawn(move || {
            let ev = match handle.search(&req) {
                Ok(resp) => BackendEvent::CatalogSearchResults {
                    job_id,
                    catalog_id: resp.catalog_id,
                    backend: resp.backend,
                    query: resp.query,
                    total: resp.total,
                    elapsed_us: resp.elapsed_us,
                    hits: resp.hits,
                    facets: resp.facets,
                },
                Err(error) => BackendEvent::CatalogFailed {
                    job_id,
                    operation: "search".to_owned(),
                    error,
                },
            };
            let _ = tx.send(ev);
            Self::wake_ui(&repaint);
        });
        Ok(job_id)
    }

    fn convert_catalog(&mut self, req: CatalogConvertRequest) -> Result<u64, String> {
        self.next_id += 1;
        let job_id = self.next_id;
        let tx = self.tx.clone();
        let handle = self.catalog_handle();
        let repaint = Arc::clone(&self.repaint_cb);
        thread::spawn(move || {
            let ev = match handle.convert(&req) {
                Ok(report) => BackendEvent::CatalogConverted { job_id, report },
                Err(error) => BackendEvent::CatalogFailed {
                    job_id,
                    operation: "convert".to_owned(),
                    error,
                },
            };
            let _ = tx.send(ev);
            Self::wake_ui(&repaint);
        });
        Ok(job_id)
    }

    fn sync_catalog(&mut self, req: CatalogSyncRequest) -> Result<u64, String> {
        self.next_id += 1;
        let job_id = self.next_id;
        let tx = self.tx.clone();
        let handle = self.catalog_handle();
        let repaint = Arc::clone(&self.repaint_cb);
        thread::spawn(move || {
            let ev = match handle.sync(&req) {
                Ok(resp) => BackendEvent::CatalogSynced {
                    job_id,
                    sync: resp.sync,
                    checkout_status: resp.checkout_status,
                    hits: resp.hits,
                    facets: resp.facets,
                },
                Err(error) => BackendEvent::CatalogFailed {
                    job_id,
                    operation: "sync".to_owned(),
                    error,
                },
            };
            let _ = tx.send(ev);
            Self::wake_ui(&repaint);
        });
        Ok(job_id)
    }

    fn fetch_media_preview(
        &mut self,
        asset_id: &str,
        tier: PreviewTier,
        frame_epoch: u64,
    ) -> Result<u64, String> {
        let clean_id = asset_id.trim();
        if clean_id.is_empty() {
            return Err("asset_id is required".to_owned());
        }
        let handle = self.catalog_handle();
        self.next_id += 1;
        let job_id = self.next_id;
        let tx = self.tx.clone();
        let repaint = Arc::clone(&self.repaint_cb);
        let id_owned = clean_id.to_owned();
        thread::spawn(move || {
            let ev = match handle.render_media_preview_image(&id_owned, tier, frame_epoch) {
                Ok(status) => BackendEvent::MediaPreviewReady { job_id, status },
                Err(error) => BackendEvent::MediaPreviewFailed {
                    job_id,
                    asset_id: id_owned,
                    tier,
                    frame_epoch,
                    error,
                },
            };
            let _ = tx.send(ev);
            Self::wake_ui(&repaint);
        });
        Ok(job_id)
    }

    fn fetch_asset_detail(&mut self, asset_id: &str) -> Result<u64, String> {
        let clean_id = asset_id.trim();
        if clean_id.is_empty() {
            return Err("asset_id is required".to_owned());
        }
        self.next_id += 1;
        let job_id = self.next_id;
        let tx = self.tx.clone();
        let handle = self.catalog_handle();
        let repaint = Arc::clone(&self.repaint_cb);
        let id_owned = clean_id.to_owned();
        thread::spawn(move || {
            let ev = match handle.asset_detail(&id_owned) {
                Ok(detail) => BackendEvent::AssetDetailLoaded {
                    job_id,
                    detail: Box::new(detail),
                },
                Err(error) => BackendEvent::AssetDetailFailed {
                    job_id,
                    asset_id: id_owned,
                    error,
                },
            };
            let _ = tx.send(ev);
            Self::wake_ui(&repaint);
        });
        Ok(job_id)
    }

    fn cancel_media_before_epoch(&mut self, min_frame_epoch: u64) {
        self.catalog_handle()
            .cancel_media_before_epoch(min_frame_epoch);
    }
}

fn env_is_set(name: &str) -> bool {
    env_var_presence(name).is_present()
}

fn env_var_presence(name: &str) -> EnvVarPresence {
    match std::env::var_os(name) {
        None => EnvVarPresence::Unset,
        Some(v) if v.to_string_lossy().trim().is_empty() => EnvVarPresence::Empty,
        Some(_) => EnvVarPresence::Set,
    }
}

fn open_seen_store(db_path: Option<&str>, create: bool) -> MudroomResult<Option<SeenStore>> {
    let Some(p) = db_path.map(Path::new) else {
        return Ok(None);
    };
    if create || p.exists() {
        Ok(Some(SeenStore::open(p)?))
    } else {
        Ok(None)
    }
}

struct RecordingSource {
    inner: Arc<dyn SourceEndpoint>,
    listed: Mutex<HashMap<String, EntryMeta>>,
}

impl SourceEndpoint for RecordingSource {
    fn uri(&self) -> &EndpointUri {
        self.inner.uri()
    }

    fn concurrency(&self) -> usize {
        self.inner.concurrency()
    }

    fn list(&self, if_none_match: Option<&str>) -> MudroomResult<ListingResult> {
        let res = self.inner.list(if_none_match)?;
        if let ListingResult::Entries { entries, .. } = &res {
            let mut map = self.listed.lock().unwrap_or_else(|p| p.into_inner());
            for entry in entries {
                map.insert(entry.key.clone(), entry.clone());
            }
        }
        Ok(res)
    }

    fn probe(&self) -> MudroomResult<()> {
        self.inner.probe()
    }

    fn stat(&self, key: &RelPath) -> MudroomResult<Option<EntryMeta>> {
        self.inner.stat(key)
    }

    fn open_stream(&self, key: &RelPath) -> MudroomResult<OpenedStream> {
        self.inner.open_stream(key)
    }

    fn open_random(&self, key: &RelPath) -> MudroomResult<Arc<dyn ByteSource>> {
        self.inner.open_random(key)
    }

    fn open_random_checked(&self, k: &RelPath, et: Option<&str>) -> MudroomResult<OpenedRandom> {
        self.inner.open_random_checked(k, et)
    }

    fn local_path(&self, key: &RelPath) -> Option<PathBuf> {
        self.inner.local_path(key)
    }

    fn remove(&self, key: &RelPath) -> MudroomResult<()> {
        self.inner.remove(key)
    }
}

fn run_plan_job(
    job_id: u64,
    req: PlanBackendRequest,
    transform: Arc<PathTransform>,
    cancel_handle: &JobCancelHandle,
    open_source: &SourceOpener,
) -> BackendEvent {
    if cancel_handle.is_cancelled() {
        return BackendEvent::PlanCancelled { job_id };
    }
    let store = match open_seen_store(req.db_path.as_deref(), false) {
        Ok(s) => s,
        Err(e) => {
            return BackendEvent::PlanFailed {
                job_id,
                error: e.to_string(),
            };
        }
    };
    let engine = match TransportEngine::new(req.transport.clone(), store) {
        Ok(e) => e,
        Err(e) => {
            return BackendEvent::PlanFailed {
                job_id,
                error: e.to_string(),
            };
        }
    };
    cancel_handle.attach(engine.cancel_token());
    if cancel_handle.is_cancelled() {
        return BackendEvent::PlanCancelled { job_id };
    }

    let http = HttpConfig {
        bearer_token_env: req.bearer_token_env,
        ..Default::default()
    };
    let src = match open_source(&req.source, &http, &req.cloud, &req.nas) {
        Ok(s) => s,
        Err(e) => {
            return BackendEvent::PlanFailed {
                job_id,
                error: e.to_string(),
            };
        }
    };
    if cancel_handle.is_cancelled() {
        return BackendEvent::PlanCancelled { job_id };
    }

    let recording_src = RecordingSource {
        inner: src,
        listed: Mutex::new(HashMap::new()),
    };
    let plan = match engine.plan(
        &recording_src,
        &req.destinations,
        &transform,
        req.mode,
        req.resume,
        req.probe_headers,
    ) {
        Ok(p) => p,
        Err(TransferError::Cancelled(_)) => return BackendEvent::PlanCancelled { job_id },
        Err(e) => {
            return BackendEvent::PlanFailed {
                job_id,
                error: e.to_string(),
            };
        }
    };
    if cancel_handle.is_cancelled() {
        return BackendEvent::PlanCancelled { job_id };
    }

    let listed = recording_src
        .listed
        .into_inner()
        .unwrap_or_else(|p| p.into_inner());
    let mut entries = Vec::with_capacity(plan.items.len() + plan.skipped.len());
    for item in &plan.items {
        entries.push((item.source_entry.clone(), None));
    }
    for skip in &plan.skipped {
        let meta = listed
            .get(&skip.key)
            .cloned()
            .unwrap_or_else(|| EntryMeta::new(skip.key.clone()));
        entries.push((meta, None));
    }

    BackendEvent::Planned {
        job_id,
        plan,
        entries,
        is_sample: false,
    }
}

struct TransferJobCtx {
    job_id: u64,
    req: TransferBackendRequest,
    transform: Arc<PathTransform>,
    cancel_handle: Arc<JobCancelHandle>,
    cancellations: Arc<Mutex<HashMap<u64, Arc<JobCancelHandle>>>>,
    tx: SyncSender<BackendEvent>,
    latest_progress: Arc<Mutex<Option<TransferSnapshot>>>,
    open_source: SourceOpener,
    open_dest: DestOpener,
}

struct SnapshotMeta {
    job_id: u64,
    max_ram: u64,
    total_files: usize,
    total_bytes: u64,
    s0: SlabPoolStats,
}

fn finish_job(ctx: &TransferJobCtx, snapshot: TransferSnapshot) {
    ctx.cancellations
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(&ctx.job_id);
    *ctx.latest_progress
        .lock()
        .unwrap_or_else(|p| p.into_inner()) = None;
    let _ = ctx.tx.send(BackendEvent::Finished {
        job_id: ctx.job_id,
        snapshot,
    });
}

fn run_transfer_job(ctx: TransferJobCtx) {
    if ctx.cancel_handle.is_cancelled() {
        finish_job(
            &ctx,
            TransferSnapshot {
                job_id: ctx.job_id,
                state: TransferRunState::Cancelled,
                status_message: "Cancelled before start".to_owned(),
                ..Default::default()
            },
        );
        return;
    }
    let store = match open_seen_store(ctx.req.db_path.as_deref(), true) {
        Ok(s) => s,
        Err(e) => {
            finish_job(&ctx, failed_snapshot(ctx.job_id, e.to_string()));
            return;
        }
    };
    let engine = match TransportEngine::new(ctx.req.transport.clone(), store) {
        Ok(e) => Arc::new(e),
        Err(e) => {
            finish_job(&ctx, failed_snapshot(ctx.job_id, e.to_string()));
            return;
        }
    };
    let cancel = engine.cancel_token();
    ctx.cancel_handle.attach(cancel.clone());

    if ctx.cancel_handle.is_cancelled() {
        finish_job(
            &ctx,
            TransferSnapshot {
                job_id: ctx.job_id,
                state: TransferRunState::Cancelled,
                status_message: "Cancelled before start".to_owned(),
                ..Default::default()
            },
        );
        return;
    }

    let http = HttpConfig {
        bearer_token_env: ctx.req.bearer_token_env.clone(),
        ..Default::default()
    };
    let src = match (ctx.open_source)(&ctx.req.source, &http, &ctx.req.cloud, &ctx.req.nas) {
        Ok(s) => s,
        Err(e) => {
            finish_job(&ctx, failed_snapshot(ctx.job_id, e.to_string()));
            return;
        }
    };
    if ctx.cancel_handle.is_cancelled() {
        finish_job(
            &ctx,
            TransferSnapshot {
                job_id: ctx.job_id,
                state: TransferRunState::Cancelled,
                status_message: "Cancelled before start".to_owned(),
                ..Default::default()
            },
        );
        return;
    }

    let entries = match ctx.req.entries.clone() {
        Some(v) => v,
        None => match src.list(None) {
            Ok(ListingResult::Entries { entries, .. }) => entries,
            Ok(ListingResult::NotModified) => Vec::new(),
            Err(e) => {
                finish_job(&ctx, failed_snapshot(ctx.job_id, e.to_string()));
                return;
            }
        },
    };

    let total_files = entries.len();
    let total_bytes: u64 = entries.iter().filter_map(|e| e.size_bytes).sum();

    let mut raw_dests = Vec::with_capacity(ctx.req.destinations.len());
    let mut lane_states = Vec::with_capacity(ctx.req.destinations.len());
    for d in &ctx.req.destinations {
        match (ctx.open_dest)(d, &http, &ctx.req.cloud, &ctx.req.nas) {
            Ok(ep) => {
                let counters = Arc::new(LaneCounters::new(
                    d.to_string(),
                    Some(d.scheme()),
                    total_files,
                    total_bytes,
                ));
                raw_dests.push(Arc::new(ObservedDest {
                    inner: ep,
                    lane: Arc::clone(&counters),
                }) as Arc<dyn DestEndpoint>);
                lane_states.push(counters);
            }
            Err(e) => {
                finish_job(&ctx, failed_snapshot(ctx.job_id, e.to_string()));
                return;
            }
        }
    }

    let meta = SnapshotMeta {
        job_id: ctx.job_id,
        max_ram: ctx.req.transport.max_ram_bytes,
        total_files,
        total_bytes,
        s0: engine.slab_stats(),
    };

    let (done_tx, done_rx) = mpsc::channel();
    let batch_engine = Arc::clone(&engine);
    let batch_req = BatchTransferRequest {
        source: src,
        destinations: raw_dests,
        entries: Some(entries),
        transform: Arc::clone(&ctx.transform),
        mode: ctx.req.mode,
        resume: ctx.req.resume,
    };

    let worker = thread::spawn(move || {
        let res = batch_engine.transfer_batch(batch_req);
        let _ = done_tx.send(res);
    });

    let started = Instant::now();
    let cadence = Duration::from_millis(PROGRESS_COALESCE_INTERVAL_MS);

    let batch_res = loop {
        match done_rx.recv_timeout(cadence) {
            Ok(res) => break res,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let snap =
                    build_live_snapshot(&meta, &cancel, &engine, started.elapsed(), &lane_states);
                *ctx.latest_progress
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) = Some(snap);
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                break Err(TransferError::Io(
                    "transfer worker thread terminated unexpectedly".into(),
                    true,
                ));
            }
        }
    };

    let _ = worker.join();
    let final_snap = build_final_snapshot(
        &meta,
        &cancel,
        &engine,
        started.elapsed(),
        &lane_states,
        batch_res,
    );
    finish_job(&ctx, final_snap);
}

fn run_plan_multi_job(
    job_id: u64,
    sources: Vec<EndpointUri>,
    req: PlanBackendRequest,
    transform: Arc<PathTransform>,
    cancel_handle: &JobCancelHandle,
    open_source: &SourceOpener,
) -> BackendEvent {
    if cancel_handle.is_cancelled() {
        return BackendEvent::PlanCancelled { job_id };
    }
    let store = match open_seen_store(req.db_path.as_deref(), false) {
        Ok(s) => s,
        Err(e) => {
            return BackendEvent::PlanFailed {
                job_id,
                error: e.to_string(),
            };
        }
    };
    let engine = match TransportEngine::new(req.transport.clone(), store) {
        Ok(e) => e,
        Err(e) => {
            return BackendEvent::PlanFailed {
                job_id,
                error: e.to_string(),
            };
        }
    };
    cancel_handle.attach(engine.cancel_token());
    let http = HttpConfig {
        bearer_token_env: req.bearer_token_env,
        ..Default::default()
    };
    let mut multi_inputs = Vec::with_capacity(sources.len());
    for uri in &sources {
        if cancel_handle.is_cancelled() {
            return BackendEvent::PlanCancelled { job_id };
        }
        let ep = match open_source(uri, &http, &req.cloud, &req.nas) {
            Ok(s) => s,
            Err(e) => {
                return BackendEvent::PlanFailed {
                    job_id,
                    error: e.to_string(),
                };
            }
        };
        multi_inputs.push(MultiSourceInput {
            source: ep,
            entries: None,
        });
    }
    let multi_plan = match engine.plan_multi_source(
        &multi_inputs,
        &req.destinations,
        &transform,
        req.mode,
        req.resume,
        req.probe_headers,
    ) {
        Ok(p) => p,
        Err(TransferError::Cancelled(_)) => return BackendEvent::PlanCancelled { job_id },
        Err(e) => {
            return BackendEvent::PlanFailed {
                job_id,
                error: e.to_string(),
            };
        }
    };
    if cancel_handle.is_cancelled() {
        return BackendEvent::PlanCancelled { job_id };
    }
    let mut entries = Vec::with_capacity(multi_plan.items.len() + multi_plan.skipped.len());
    let items: Vec<PlannedTransfer> = multi_plan
        .items
        .into_iter()
        .enumerate()
        .map(|(idx, item)| {
            entries.push((item.source_entry.clone(), None));
            PlannedTransfer {
                source_entry: item.source_entry,
                sequence: (idx + 1) as u64,
                destinations: item.destinations,
            }
        })
        .collect();
    for skip in &multi_plan.skipped {
        entries.push((EntryMeta::new(skip.key.clone()), None));
    }
    let primary_source = multi_plan.sources.into_iter().next().unwrap_or(req.source);
    BackendEvent::Planned {
        job_id,
        plan: TransferPlan {
            source: primary_source,
            mode: multi_plan.mode,
            items,
            skipped: multi_plan.skipped,
            total_known_bytes: multi_plan.total_known_bytes,
        },
        entries,
        is_sample: false,
    }
}

fn run_transfer_multi_job(sources: Vec<EndpointUri>, ctx: TransferJobCtx) {
    if ctx.cancel_handle.is_cancelled() {
        finish_job(
            &ctx,
            TransferSnapshot {
                job_id: ctx.job_id,
                state: TransferRunState::Cancelled,
                status_message: "Cancelled before start".to_owned(),
                ..Default::default()
            },
        );
        return;
    }
    let store = match open_seen_store(ctx.req.db_path.as_deref(), true) {
        Ok(s) => s,
        Err(e) => {
            finish_job(&ctx, failed_snapshot(ctx.job_id, e.to_string()));
            return;
        }
    };
    let engine = match TransportEngine::new(ctx.req.transport.clone(), store) {
        Ok(e) => Arc::new(e),
        Err(e) => {
            finish_job(&ctx, failed_snapshot(ctx.job_id, e.to_string()));
            return;
        }
    };
    let cancel = engine.cancel_token();
    ctx.cancel_handle.attach(cancel.clone());

    let http = HttpConfig {
        bearer_token_env: ctx.req.bearer_token_env.clone(),
        ..Default::default()
    };
    let mut multi_inputs = Vec::with_capacity(sources.len());
    let mut total_files = 0usize;
    let mut total_bytes = 0u64;
    for uri in &sources {
        let ep = match (ctx.open_source)(uri, &http, &ctx.req.cloud, &ctx.req.nas) {
            Ok(s) => s,
            Err(e) => {
                finish_job(&ctx, failed_snapshot(ctx.job_id, e.to_string()));
                return;
            }
        };
        let listed = match ep.list(None) {
            Ok(ListingResult::Entries { entries, .. }) => entries,
            Ok(ListingResult::NotModified) => Vec::new(),
            Err(e) => {
                finish_job(&ctx, failed_snapshot(ctx.job_id, e.to_string()));
                return;
            }
        };
        total_files = total_files.saturating_add(listed.len());
        total_bytes =
            total_bytes.saturating_add(listed.iter().filter_map(|e| e.size_bytes).sum::<u64>());
        multi_inputs.push(MultiSourceInput {
            source: ep,
            entries: Some(listed),
        });
    }

    let mut raw_dests = Vec::with_capacity(ctx.req.destinations.len());
    let mut lane_states = Vec::with_capacity(ctx.req.destinations.len());
    for d in &ctx.req.destinations {
        match (ctx.open_dest)(d, &http, &ctx.req.cloud, &ctx.req.nas) {
            Ok(ep) => {
                let counters = Arc::new(LaneCounters::new(
                    d.to_string(),
                    Some(d.scheme()),
                    total_files,
                    total_bytes,
                ));
                raw_dests.push(Arc::new(ObservedDest {
                    inner: ep,
                    lane: Arc::clone(&counters),
                }) as Arc<dyn DestEndpoint>);
                lane_states.push(counters);
            }
            Err(e) => {
                finish_job(&ctx, failed_snapshot(ctx.job_id, e.to_string()));
                return;
            }
        }
    }

    let meta = SnapshotMeta {
        job_id: ctx.job_id,
        max_ram: ctx.req.transport.max_ram_bytes,
        total_files,
        total_bytes,
        s0: engine.slab_stats(),
    };

    let (done_tx, done_rx) = mpsc::channel();
    let multi_engine = Arc::clone(&engine);
    let multi_req = MultiSourceTransferRequest {
        sources: multi_inputs,
        destinations: raw_dests,
        transform: Arc::clone(&ctx.transform),
        mode: ctx.req.mode,
        resume: ctx.req.resume,
    };
    let worker = thread::spawn(move || {
        let res = multi_engine.transfer_multi_source(multi_req);
        let _ = done_tx.send(res);
    });

    let started = Instant::now();
    let cadence = Duration::from_millis(PROGRESS_COALESCE_INTERVAL_MS);
    let multi_res = loop {
        match done_rx.recv_timeout(cadence) {
            Ok(res) => break res,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let snap =
                    build_live_snapshot(&meta, &cancel, &engine, started.elapsed(), &lane_states);
                *ctx.latest_progress
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) = Some(snap);
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                break Err(TransferError::Io(
                    "multi-source transfer worker thread terminated unexpectedly".into(),
                    true,
                ));
            }
        }
    };
    let _ = worker.join();

    let secs = started.elapsed().as_secs_f64().max(0.001);
    let cancelled = cancel.is_cancelled();
    let final_snap = match multi_res {
        Ok(rep) => {
            let mut recent_errors = Vec::new();
            for f in &rep.files {
                if let Some(err) = &f.error
                    && recent_errors.len() < MAX_RECENT_ERRORS
                {
                    recent_errors.push(TransferErrorEntry {
                        source_key: f.source_key.clone(),
                        dest_uri: String::new(),
                        message: err.clone(),
                        retryable: false,
                    });
                }
                for d in &f.destinations {
                    if let Some(err) = &d.error
                        && recent_errors.len() < MAX_RECENT_ERRORS
                    {
                        recent_errors.push(TransferErrorEntry {
                            source_key: f.source_key.clone(),
                            dest_uri: d.dest_uri.to_string(),
                            message: err.clone(),
                            retryable: d.retryable,
                        });
                    }
                }
            }
            let state = if cancelled {
                TransferRunState::Cancelled
            } else if rep.files_failed > 0 {
                TransferRunState::Failed
            } else {
                TransferRunState::Completed
            };
            let lane_snaps: Vec<DestLaneProgress> = lane_states
                .iter()
                .map(|l| l.snapshot(secs, cancelled, true, rep.files_failed > 0))
                .collect();
            let s1 = engine.slab_stats();
            let r1 = engine.rate_stats();
            TransferSnapshot {
                job_id: meta.job_id,
                state,
                files_succeeded: rep.files_succeeded,
                files_failed: rep.files_failed,
                files_ignored: rep.files_ignored,
                files_total: total_files,
                bytes_read: rep.total_bytes_read,
                total_bytes: total_bytes.max(rep.total_bytes_read),
                throughput_mb_s: (rep.total_bytes_read as f64 / 1_000_000.0) / secs,
                lanes: lane_snaps,
                telemetry: telemetry_from_stats(&meta.s0, &s1, meta.max_ram, &r1, Some(&rep.stats)),
                recent_errors,
                status_message: format!(
                    "{} source(s): {} succeeded ({} deduped), {} failed",
                    rep.sources_scanned,
                    rep.files_succeeded,
                    rep.deduped_duplicates,
                    rep.files_failed
                ),
            }
        }
        Err(TransferError::Cancelled(_)) => TransferSnapshot {
            job_id: meta.job_id,
            state: TransferRunState::Cancelled,
            status_message: "Multi-source transfer cancelled".to_owned(),
            ..Default::default()
        },
        Err(e) => failed_snapshot(meta.job_id, e.to_string()),
    };
    finish_job(&ctx, final_snap);
}

fn failed_snapshot(job_id: u64, msg: String) -> TransferSnapshot {
    TransferSnapshot {
        job_id,
        state: TransferRunState::Failed,
        status_message: msg,
        ..Default::default()
    }
}

fn build_live_snapshot(
    meta: &SnapshotMeta,
    cancel: &CancellationToken,
    engine: &TransportEngine,
    elapsed: Duration,
    lanes: &[Arc<LaneCounters>],
) -> TransferSnapshot {
    let secs = elapsed.as_secs_f64().max(0.001);
    let s1 = engine.slab_stats();
    let r1 = engine.rate_stats();
    let lane_snaps: Vec<DestLaneProgress> = lanes
        .iter()
        .map(|l| l.snapshot(secs, cancel.is_cancelled(), false, false))
        .collect();

    let files_succeeded = lane_snaps.iter().map(|l| l.files_done).min().unwrap_or(0);
    let files_failed = lane_snaps.iter().map(|l| l.files_failed).max().unwrap_or(0);
    let raw_bytes = lane_snaps
        .iter()
        .map(|l| l.bytes_written)
        .max()
        .unwrap_or(0);
    let bytes_read = if meta.total_bytes > 0 {
        raw_bytes.min(meta.total_bytes)
    } else {
        raw_bytes
    };

    let state = if cancel.is_cancelled() {
        TransferRunState::Cancelling
    } else {
        TransferRunState::Running
    };

    TransferSnapshot {
        job_id: meta.job_id,
        state,
        files_succeeded,
        files_failed,
        files_ignored: 0,
        files_total: meta.total_files,
        bytes_read,
        total_bytes: meta.total_bytes,
        throughput_mb_s: (bytes_read as f64 / 1_000_000.0) / secs,
        lanes: lane_snaps,
        telemetry: telemetry_from_stats(&meta.s0, &s1, meta.max_ram, &r1, None),
        recent_errors: Vec::new(),
        status_message: if cancel.is_cancelled() {
            "Cancelling...".to_owned()
        } else {
            format!("Transferring {} file(s)...", meta.total_files)
        },
    }
}

fn build_final_snapshot(
    meta: &SnapshotMeta,
    cancel: &CancellationToken,
    engine: &TransportEngine,
    elapsed: Duration,
    lanes: &[Arc<LaneCounters>],
    res: MudroomResult<mudroom_core::BatchTransferReport>,
) -> TransferSnapshot {
    let secs = elapsed.as_secs_f64().max(0.001);
    let s1 = engine.slab_stats();
    let r1 = engine.rate_stats();
    let cancelled = cancel.is_cancelled();

    match res {
        Ok(rep) => {
            let mut recent_errors = Vec::new();
            let mut file_level_errors = 0usize;
            for f in &rep.files {
                if let Some(err) = &f.error {
                    file_level_errors += 1;
                    if recent_errors.len() < MAX_RECENT_ERRORS {
                        recent_errors.push(TransferErrorEntry {
                            source_key: f.source_key.clone(),
                            dest_uri: String::new(),
                            message: err.clone(),
                            retryable: false,
                        });
                    }
                }
                for d in &f.destinations {
                    if let Some(err) = &d.error
                        && recent_errors.len() < MAX_RECENT_ERRORS
                    {
                        recent_errors.push(TransferErrorEntry {
                            source_key: f.source_key.clone(),
                            dest_uri: d.dest_uri.to_string(),
                            message: err.clone(),
                            retryable: d.retryable,
                        });
                    }
                }
            }
            let state = if cancelled {
                TransferRunState::Cancelled
            } else if rep.files_failed > 0 {
                TransferRunState::Failed
            } else {
                TransferRunState::Completed
            };

            let active_files = rep.files.len().saturating_sub(rep.files_ignored);
            let mut lane_snaps: Vec<DestLaneProgress> = lanes
                .iter()
                .map(|l| l.snapshot(secs, cancelled, true, rep.files_failed > 0))
                .collect();

            // Reconcile per-lane totals & errors directly from BatchTransferReport.
            for (idx, lane_snap) in lane_snaps.iter_mut().enumerate() {
                let mut done = 0usize;
                let mut failed = file_level_errors;
                let mut written = 0u64;
                let mut last_err: Option<(String, bool)> = None;
                for f in rep.files.iter().filter(|f| !f.ignored) {
                    if let Some(d) = f.destinations.get(idx) {
                        written = written.saturating_add(d.bytes_written);
                        match d.status {
                            TransferStatus::Committed | TransferStatus::Skipped => done += 1,
                            TransferStatus::Failed => {
                                failed += 1;
                                if let Some(msg) = &d.error {
                                    last_err = Some((msg.clone(), d.retryable));
                                }
                            }
                        }
                    } else if let Some(err) = &f.error {
                        last_err = Some((err.clone(), false));
                    }
                }
                lane_snap.files_total = active_files;
                lane_snap.files_done = done;
                lane_snap.files_failed = failed;
                if written > 0 {
                    lane_snap.bytes_written = written;
                }
                lane_snap.throughput_mb_s = (lane_snap.bytes_written as f64 / 1_000_000.0) / secs;
                if let Some((msg, retryable)) = last_err {
                    lane_snap.last_error = Some(msg);
                    lane_snap.retryable = retryable;
                }
                lane_snap.status = if cancelled {
                    LaneStatus::Cancelled
                } else if failed > 0 || (done < active_files && rep.files_failed > 0) {
                    LaneStatus::PartialError
                } else {
                    LaneStatus::Done
                };
            }

            let status_message = match state {
                TransferRunState::Cancelled => "Transfer cancelled cleanly".to_owned(),
                TransferRunState::Failed => format!(
                    "Finished with {} failure(s) ({} succeeded)",
                    rep.files_failed, rep.files_succeeded
                ),
                _ => format!(
                    "Completed {} file(s) ({} ignored)",
                    rep.files_succeeded, rep.files_ignored
                ),
            };
            TransferSnapshot {
                job_id: meta.job_id,
                state,
                files_succeeded: rep.files_succeeded,
                files_failed: rep.files_failed,
                files_ignored: rep.files_ignored,
                files_total: meta.total_files,
                bytes_read: rep.total_bytes_read,
                total_bytes: meta.total_bytes.max(rep.total_bytes_read),
                throughput_mb_s: (rep.total_bytes_read as f64 / 1_000_000.0) / secs,
                lanes: lane_snaps,
                telemetry: telemetry_from_stats(&meta.s0, &s1, meta.max_ram, &r1, Some(&rep.stats)),
                recent_errors,
                status_message,
            }
        }
        Err(TransferError::Cancelled(msg)) => {
            let lane_snaps: Vec<DestLaneProgress> = lanes
                .iter()
                .map(|l| l.snapshot(secs, true, true, false))
                .collect();
            let files_succeeded = lane_snaps.iter().map(|l| l.files_done).min().unwrap_or(0);
            let files_failed = lane_snaps.iter().map(|l| l.files_failed).max().unwrap_or(0);
            let bytes_read = lane_snaps
                .iter()
                .map(|l| l.bytes_written)
                .max()
                .unwrap_or(0);
            TransferSnapshot {
                job_id: meta.job_id,
                state: TransferRunState::Cancelled,
                files_succeeded,
                files_failed,
                files_ignored: 0,
                files_total: meta.total_files,
                bytes_read,
                total_bytes: meta.total_bytes.max(bytes_read),
                throughput_mb_s: (bytes_read as f64 / 1_000_000.0) / secs,
                lanes: lane_snaps,
                telemetry: telemetry_from_stats(&meta.s0, &s1, meta.max_ram, &r1, None),
                recent_errors: Vec::new(),
                status_message: format!("Cancelled: {msg}"),
            }
        }
        Err(e) => {
            let err_msg = e.to_string();
            let mut lane_snaps: Vec<DestLaneProgress> = lanes
                .iter()
                .map(|l| l.snapshot(secs, cancelled, true, !cancelled))
                .collect();
            for lane in &mut lane_snaps {
                if !cancelled && lane.last_error.is_none() {
                    lane.last_error = Some(err_msg.clone());
                }
            }
            let files_succeeded = lane_snaps.iter().map(|l| l.files_done).min().unwrap_or(0);
            let files_failed = lane_snaps
                .iter()
                .map(|l| l.files_failed)
                .max()
                .unwrap_or(0)
                .max(usize::from(!cancelled));
            let bytes_read = lane_snaps
                .iter()
                .map(|l| l.bytes_written)
                .max()
                .unwrap_or(0);
            TransferSnapshot {
                job_id: meta.job_id,
                state: if cancelled {
                    TransferRunState::Cancelled
                } else {
                    TransferRunState::Failed
                },
                files_succeeded,
                files_failed,
                files_ignored: 0,
                files_total: meta.total_files,
                bytes_read,
                total_bytes: meta.total_bytes.max(bytes_read),
                throughput_mb_s: (bytes_read as f64 / 1_000_000.0) / secs,
                lanes: lane_snaps,
                telemetry: telemetry_from_stats(&meta.s0, &s1, meta.max_ram, &r1, None),
                recent_errors: vec![TransferErrorEntry {
                    source_key: String::new(),
                    dest_uri: String::new(),
                    message: err_msg.clone(),
                    retryable: e.is_retryable(),
                }],
                status_message: err_msg,
            }
        }
    }
}

fn telemetry_from_stats(
    s0: &SlabPoolStats,
    s1: &SlabPoolStats,
    max_ram: u64,
    r1: &mudroom_io::RateLimiterStats,
    final_stats: Option<&mudroom_core::TransportStats>,
) -> PoolTelemetry {
    let acq0 = s0.acquires_bulk.saturating_add(s0.acquires_priority);
    let acq1 = s1.acquires_bulk.saturating_add(s1.acquires_priority);
    let reuses = final_stats.map_or_else(
        || {
            acq1.saturating_sub(acq0)
                .saturating_sub(s1.peak_in_use as u64)
        },
        |st| st.slab_reuses,
    );
    let total_acq = acq1.saturating_sub(acq0);
    let reuse_pct = if total_acq > 0 {
        ((reuses as f64 / total_acq as f64) * 100.0).clamp(0.0, 100.0)
    } else {
        0.0
    };
    let in_use = s1.bulk_in_use.saturating_add(s1.priority_in_use);
    let peak_bytes = (s1.peak_in_use as u64).saturating_mul(s1.slab_bytes as u64);

    PoolTelemetry {
        slab_size_bytes: s1.slab_bytes,
        slab_total: s1.total_slabs,
        slab_in_use: in_use,
        slab_budget_bytes: max_ram,
        slab_peak_bytes: peak_bytes,
        slab_reuses: reuses,
        slab_reuse_pct: reuse_pct,
        kernel_copies: final_stats.map_or(0, |st| st.kernel_copies),
        striped_reads: final_stats.map_or(0, |st| st.striped_reads),
        streamed_reads: final_stats.map_or(0, |st| st.streamed_reads),
        buffered_fallbacks: final_stats.map_or(0, |st| st.buffered_fallbacks),
        bytes_granted: final_stats.map_or(r1.bytes_granted, |st| st.bytes_granted),
        ops_granted: final_stats.map_or(r1.ops_granted, |st| st.ops_granted),
        rate_waits: final_stats.map_or(r1.waits, |st| st.rate_waits),
    }
}

struct LaneCounters {
    dest_uri: String,
    scheme: Option<EndpointScheme>,
    files_total: usize,
    bytes_total: u64,
    files_done: AtomicUsize,
    files_failed: AtomicUsize,
    bytes_written: AtomicU64,
    active_workers: AtomicUsize,
    last_error: Mutex<Option<(String, bool)>>,
}

impl LaneCounters {
    fn new(
        dest_uri: String,
        scheme: Option<EndpointScheme>,
        files_total: usize,
        bytes_total: u64,
    ) -> Self {
        Self {
            dest_uri,
            scheme,
            files_total,
            bytes_total,
            files_done: AtomicUsize::new(0),
            files_failed: AtomicUsize::new(0),
            bytes_written: AtomicU64::new(0),
            active_workers: AtomicUsize::new(0),
            last_error: Mutex::new(None),
        }
    }

    fn record_error(&self, msg: String, retryable: bool) {
        *self.last_error.lock().unwrap_or_else(|p| p.into_inner()) = Some((msg, retryable));
    }

    fn snapshot(
        &self,
        secs: f64,
        cancelled: bool,
        finished: bool,
        batch_had_errors: bool,
    ) -> DestLaneProgress {
        let files_done = self.files_done.load(Ordering::Relaxed);
        let files_failed = self.files_failed.load(Ordering::Relaxed);
        let bytes_written = self.bytes_written.load(Ordering::Relaxed);
        let active_workers = self.active_workers.load(Ordering::Relaxed);
        let (last_error, retryable) = self
            .last_error
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
            .map_or((None, false), |(m, r)| (Some(m), r));

        let status = if cancelled && finished {
            LaneStatus::Cancelled
        } else if files_failed > 0 || (finished && batch_had_errors) {
            LaneStatus::PartialError
        } else if finished || (self.files_total > 0 && files_done >= self.files_total) {
            LaneStatus::Done
        } else if active_workers > 0 || bytes_written > 0 || files_done > 0 {
            LaneStatus::Active
        } else {
            LaneStatus::Pending
        };

        DestLaneProgress {
            dest_uri: self.dest_uri.clone(),
            scheme: self.scheme,
            files_done,
            files_failed,
            files_total: self.files_total,
            bytes_written,
            bytes_total: self.bytes_total,
            throughput_mb_s: (bytes_written as f64 / 1_000_000.0) / secs,
            active_workers,
            status,
            last_error,
            retryable,
        }
    }
}

struct ObservedDest {
    inner: Arc<dyn DestEndpoint>,
    lane: Arc<LaneCounters>,
}

impl DestEndpoint for ObservedDest {
    fn uri(&self) -> &EndpointUri {
        self.inner.uri()
    }

    fn concurrency(&self) -> usize {
        self.inner.concurrency()
    }

    fn stat(&self, key: &mudroom_core::RelPath) -> MudroomResult<Option<EntryMeta>> {
        self.inner.stat(key)
    }

    fn open_staged(&self, hint_key: &mudroom_core::RelPath) -> MudroomResult<Box<dyn StagedSink>> {
        match self.inner.open_staged(hint_key) {
            Ok(inner) => {
                self.lane.active_workers.fetch_add(1, Ordering::Relaxed);
                Ok(Box::new(ObservedSink {
                    inner: Some(inner),
                    lane: Arc::clone(&self.lane),
                    streamed_bytes: 0,
                    finished: false,
                }))
            }
            Err(e) => {
                self.lane.files_failed.fetch_add(1, Ordering::Relaxed);
                self.lane.record_error(e.to_string(), e.is_retryable());
                Err(e)
            }
        }
    }

    fn open_staged_with(
        &self,
        hint_key: &mudroom_core::RelPath,
        key_final: bool,
        cancel: Option<&CancellationToken>,
    ) -> MudroomResult<Box<dyn StagedSink>> {
        match self.inner.open_staged_with(hint_key, key_final, cancel) {
            Ok(inner) => {
                self.lane.active_workers.fetch_add(1, Ordering::Relaxed);
                Ok(Box::new(ObservedSink {
                    inner: Some(inner),
                    lane: Arc::clone(&self.lane),
                    streamed_bytes: 0,
                    finished: false,
                }))
            }
            Err(e) => {
                self.lane.files_failed.fetch_add(1, Ordering::Relaxed);
                self.lane.record_error(e.to_string(), e.is_retryable());
                Err(e)
            }
        }
    }
}

struct ObservedSink {
    inner: Option<Box<dyn StagedSink>>,
    lane: Arc<LaneCounters>,
    streamed_bytes: u64,
    finished: bool,
}

impl ObservedSink {
    fn mark_finished(&mut self) {
        if !self.finished {
            self.finished = true;
            self.lane.active_workers.fetch_sub(1, Ordering::Relaxed);
        }
    }
}

impl Drop for ObservedSink {
    fn drop(&mut self) {
        self.mark_finished();
    }
}

impl ByteSink for ObservedSink {
    fn write_chunk(&mut self, chunk: &[u8]) -> ImgResult<()> {
        if let Some(inner) = self.inner.as_mut() {
            if let Err(e) = inner.write_chunk(chunk) {
                self.lane.record_error(e.to_string(), false);
                return Err(e);
            }
            let n = chunk.len() as u64;
            self.streamed_bytes = self.streamed_bytes.saturating_add(n);
            self.lane.bytes_written.fetch_add(n, Ordering::Relaxed);
        }
        Ok(())
    }

    fn finish(&mut self) -> ImgResult<()> {
        if let Some(inner) = self.inner.as_mut()
            && let Err(e) = inner.finish()
        {
            self.lane.record_error(e.to_string(), false);
            return Err(e);
        }
        Ok(())
    }
}

impl StagedSink for ObservedSink {
    fn bytes_written(&self) -> u64 {
        self.inner.as_ref().map_or(0, |s| s.bytes_written())
    }

    fn local_stage(&mut self) -> Option<(&Path, &mut u64)> {
        self.inner.as_mut().and_then(|s| s.local_stage())
    }

    fn commit(
        mut self: Box<Self>,
        key: &mudroom_core::RelPath,
        expected: u64,
        hash: AssetId,
        col: CollisionPolicy,
    ) -> MudroomResult<CommitOutcome> {
        let inner = self
            .inner
            .take()
            .expect("ObservedSink inner missing on commit");
        let res = inner.commit(key, expected, hash, col);
        self.mark_finished();
        match &res {
            Ok(CommitOutcome::Committed(_, written)) => {
                let extra = written.saturating_sub(self.streamed_bytes);
                if extra > 0 {
                    self.lane.bytes_written.fetch_add(extra, Ordering::Relaxed);
                }
                self.lane.files_done.fetch_add(1, Ordering::Relaxed);
            }
            Ok(CommitOutcome::SkippedSameHash(_)) => {
                self.lane.files_done.fetch_add(1, Ordering::Relaxed);
            }
            Err(e) => {
                self.lane.files_failed.fetch_add(1, Ordering::Relaxed);
                self.lane.record_error(e.to_string(), e.is_retryable());
            }
        }
        res
    }

    fn abort(mut self: Box<Self>) {
        if let Some(inner) = self.inner.take() {
            inner.abort();
        }
        self.mark_finished();
    }
}

fn cache_key_for(catalog_path: &str, hub_uri: Option<&str>, catalog_id: Option<&str>) -> String {
    let p = catalog_path.trim();
    if !p.is_empty() {
        format!("path:{p}")
    } else {
        use std::hash::{Hash, Hasher};
        let hub = hub_uri.map(str::trim).unwrap_or_default();
        let mut h = std::collections::hash_map::DefaultHasher::new();
        hub.hash(&mut h);
        let digest = h.finish();
        let cid = catalog_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("mudroom");
        format!("hub:{cid}:{digest:016x}")
    }
}

pub fn scrub_uri_query_secrets(input: &str) -> String {
    let base = redact_uri_credentials(input);
    let mut out = base;
    for key in [
        "sig=",
        "signature=",
        "x-amz-signature=",
        "x-amz-security-token=",
        "x-goog-signature=",
        "access_token=",
        "token=",
        "sas=",
        "secret=",
        "client_secret=",
    ] {
        let mut rebuilt = String::with_capacity(out.len());
        let mut rest = out.as_str();
        while !rest.is_empty() {
            let lower = rest.to_ascii_lowercase();
            if let Some(idx) = lower.find(key) {
                let prefix_ok = idx == 0
                    || matches!(rest.as_bytes()[idx - 1], b'?' | b'&' | b';' | b' ' | b',');
                let val_start = idx + key.len();
                if prefix_ok {
                    rebuilt.push_str(&rest[..val_start]);
                    rebuilt.push_str("[REDACTED]");
                    let after = &rest[val_start..];
                    let end = after
                        .find(|c: char| {
                            matches!(c, '&' | '#' | ' ' | '\t' | '\r' | '\n' | '"' | '\'' | ')')
                        })
                        .unwrap_or(after.len());
                    rest = &after[end..];
                } else {
                    rebuilt.push_str(&rest[..val_start]);
                    rest = &rest[val_start..];
                }
            } else {
                rebuilt.push_str(rest);
                break;
            }
        }
        out = rebuilt;
    }
    out
}

fn default_catalog_id(path: &Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s.trim_end_matches(".mudroom.cat").trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("mudroom")
        .to_owned()
}

fn infer_target_format(path: &Path) -> Result<CatalogFormat, String> {
    if !path.exists() && path.extension().is_none() {
        return Ok(CatalogFormat::Xmp);
    }
    CatalogFormat::infer_from_path(path).map_err(|e| scrub_uri_query_secrets(&e.to_string()))
}

fn to_catalog_format(fmt: CatalogFormatUi) -> CatalogFormat {
    match fmt {
        CatalogFormatUi::Canonical => CatalogFormat::Canonical,
        CatalogFormatUi::Lightroom => CatalogFormat::Lightroom,
        CatalogFormatUi::CaptureOne => CatalogFormat::CaptureOne,
        CatalogFormatUi::Darktable => CatalogFormat::Darktable,
        CatalogFormatUi::DigiKam => CatalogFormat::DigiKam,
        CatalogFormatUi::PhotoMechanic => CatalogFormat::PhotoMechanic,
        CatalogFormatUi::ApplePhotos => CatalogFormat::ApplePhotos,
        CatalogFormatUi::Xmp => CatalogFormat::Xmp,
    }
}

fn to_ui_format(fmt: CatalogFormat) -> CatalogFormatUi {
    match fmt {
        CatalogFormat::Canonical => CatalogFormatUi::Canonical,
        CatalogFormat::Lightroom => CatalogFormatUi::Lightroom,
        CatalogFormat::CaptureOne => CatalogFormatUi::CaptureOne,
        CatalogFormat::Darktable => CatalogFormatUi::Darktable,
        CatalogFormat::DigiKam => CatalogFormatUi::DigiKam,
        CatalogFormat::PhotoMechanic => CatalogFormatUi::PhotoMechanic,
        CatalogFormat::ApplePhotos => CatalogFormatUi::ApplePhotos,
        CatalogFormat::Xmp => CatalogFormatUi::Xmp,
    }
}

fn to_ui_fidelity(tier: FidelityTier) -> CatalogFidelityTier {
    match tier {
        FidelityTier::Lossless => CatalogFidelityTier::Lossless,
        FidelityTier::Approximate => CatalogFidelityTier::Approximate,
        FidelityTier::Passthrough => CatalogFidelityTier::Passthrough,
    }
}

fn library_status_to_ui(lib: &LibraryStore) -> Result<CatalogCheckoutUiStatus, String> {
    let st = lib
        .status()
        .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
    let remotes = lib
        .list_repo_remotes()
        .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
    let pending_local_events = lib.pending_local_events_count().unwrap_or(0);
    let hub_uri = remotes
        .first()
        .map(|r| scrub_uri_query_secrets(&r.remote.redacted_uri));
    let mode = if hub_uri.is_some() {
        CatalogCheckoutMode::Online
    } else {
        CatalogCheckoutMode::Offline
    };
    Ok(CatalogCheckoutUiStatus {
        catalog_id: st.catalog_id,
        source_kind: "library".to_owned(),
        mode,
        actor_id: Some(st.actor_id.to_string()),
        hub_uri,
        pending_local_events,
        total_events: st.events,
        assets: st.assets,
        collections: st.collections,
        cache_present: true,
    })
}

fn summarize_edit(
    delta: &mudroom_catalog::EditDelta,
    foreign: &BTreeMap<String, String>,
) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(ev) = delta.ev_delta {
        parts.push(format!("EV {ev:+.2}"));
    }
    if let Some(wb) = delta.wb_temp_k {
        parts.push(format!("WB {wb:.0}K"));
    }
    if let Some(c) = delta.contrast {
        parts.push(format!("Contrast {c:+.0}"));
    }
    if let Some(s) = delta.saturation {
        parts.push(format!("Sat {s:+.0}"));
    }
    if delta.crop.is_some() {
        parts.push("Crop".to_owned());
    }
    if !foreign.is_empty() {
        let keys: Vec<&str> = foreign.keys().map(String::as_str).collect();
        parts.push(format!("passthrough:[{}]", keys.join(",")));
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

fn collections_for_asset_map(state: &CatalogState) -> HashMap<AssetId, Vec<String>> {
    let assets = state.active_assets();
    let cols = state.active_collections();
    let mut map: HashMap<AssetId, Vec<String>> = HashMap::new();
    for col in cols {
        match &col.kind {
            CollectionKind::Static { items } => {
                let mut seen = HashSet::new();
                for item in items {
                    if seen.insert(item.asset_id) {
                        map.entry(item.asset_id).or_default().push(col.name.clone());
                    }
                }
            }
            CollectionKind::Smart { query } => {
                for asset in &assets {
                    if query.matches(asset) {
                        map.entry(asset.id).or_default().push(col.name.clone());
                    }
                }
            }
            CollectionKind::Container => {}
        }
    }
    map
}

#[derive(Default)]
struct RowLocationCtx<'a> {
    defs: Option<&'a BTreeMap<LocationId, LocationDef>>,
    local_reachability: Option<&'a BTreeMap<LocationId, ReachabilityState>>,
    local_aliases: Option<&'a BTreeMap<LocationId, EndpointUri>>,
}

fn asset_to_row(
    asset: &Asset,
    col_names: &[String],
    score: f64,
    loc_ctx: &RowLocationCtx<'_>,
) -> CatalogAssetRow {
    let empty_defs = BTreeMap::new();
    let empty_reach = BTreeMap::new();
    let empty_aliases = BTreeMap::new();
    let defs = loc_ctx.defs.unwrap_or(&empty_defs);
    let local_reach = loc_ctx.local_reachability.unwrap_or(&empty_reach);
    let local_aliases = loc_ctx.local_aliases.unwrap_or(&empty_aliases);

    let mut filenames = Vec::new();
    let mut seen_fn = BTreeSet::new();
    let mut locations = Vec::with_capacity(asset.locations.len());
    for loc in &asset.locations {
        let fname = loc.rel_path.file_name().to_owned();
        if !fname.is_empty() && seen_fn.insert(fname.clone()) {
            filenames.push(fname);
        }
        let endpoint = scrub_uri_query_secrets(loc.endpoint_uri.as_str());
        let rel_path = loc.rel_path.to_string();
        let rel_clean = rel_path.trim_start_matches('/');
        let raw = if let Some((base, query)) = endpoint.split_once('?') {
            format!("{}/{}?{}", base.trim_end_matches('/'), rel_clean, query)
        } else {
            format!("{}/{}", endpoint.trim_end_matches('/'), rel_clean)
        };
        let matching_replica = asset.replicas.iter().find(|r| {
            r.rel_path == loc.rel_path
                && (local_aliases
                    .get(&r.location_id)
                    .is_some_and(|ep| *ep == loc.endpoint_uri)
                    || defs
                        .get(&r.location_id)
                        .and_then(|d| d.canonical_uri.as_deref())
                        .and_then(|u| EndpointUri::parse(u).ok())
                        .is_some_and(|ep| ep == loc.endpoint_uri))
        });
        let lid = matching_replica
            .map(|r| r.location_id.clone())
            .unwrap_or_else(|| LocationId::from_uri(&loc.endpoint_uri));
        let trust = defs
            .get(&lid)
            .and_then(|d| serde_json::to_value(d.trust).ok())
            .and_then(|v| v.as_str().map(ToOwned::to_owned));
        let role = serde_json::to_value(loc.role)
            .ok()
            .and_then(|v| v.as_str().map(ToOwned::to_owned));
        locations.push(CatalogLocationSummary {
            endpoint,
            rel_path,
            present: loc.present,
            raw,
            location_id: Some(lid.to_string()),
            role,
            trust,
        });
    }
    let short_id = asset.id.short_hex_8();
    let primary_filename = filenames
        .first()
        .cloned()
        .unwrap_or_else(|| short_id.clone());

    let mut variants: Vec<CatalogVariantSummary> = asset
        .variants
        .values()
        .map(|v| CatalogVariantSummary {
            variant_id: v.id.to_string(),
            name: v.name.clone(),
            is_master: v.is_master,
            look_profile_id: v.look_profile_id.clone(),
            edit_summary: summarize_edit(&v.edit_delta, &v.foreign_passthrough),
        })
        .collect();
    if variants.is_empty() {
        variants.push(CatalogVariantSummary {
            variant_id: "master".to_owned(),
            name: Some("Master".to_owned()),
            is_master: true,
            look_profile_id: None,
            edit_summary: None,
        });
    }

    let variant_conflicts: Vec<crate::catalog::CatalogVariantConflictSummary> = asset
        .variant_conflicts
        .iter()
        .map(|c| crate::catalog::CatalogVariantConflictSummary {
            variant_id: c.variant_id.to_string(),
            conflict_variant_id: c.conflict_variant_id.to_string(),
            winning_actor: c.winning_rev.actor_id.to_string(),
            conflict_actor: c.conflict_rev.actor_id.to_string(),
            batch_id: c.conflict_batch_id.as_ref().map(|b| b.to_string()),
        })
        .collect();

    let has_known_original = asset.has_known_original_with_defs(defs);
    let is_reachable_here = asset.is_reachable_here(defs, local_reach, local_aliases);
    let distinct_non_dead_copies = asset.distinct_non_dead_copy_locations(defs);
    let min_copies = asset
        .replicas
        .iter()
        .filter(|r| r.state.presence.is_available())
        .filter_map(|r| defs.get(&r.location_id))
        .filter(|d| !d.retired && d.trust != mudroom_core::LocationTrust::Dead)
        .map(|d| d.min_copies)
        .max()
        .unwrap_or(1);

    CatalogAssetRow {
        asset_id: asset.id.to_hex(),
        short_id,
        filenames,
        primary_filename,
        title: asset.metadata.title.clone(),
        description: asset.metadata.description.clone(),
        rating: asset.metadata.rating.as_i8(),
        flag: asset.metadata.flag.as_str().to_owned(),
        color_label: asset
            .metadata
            .color_label
            .as_ref()
            .map(|c| c.as_str().to_owned()),
        tags: asset
            .metadata
            .tags
            .iter()
            .map(|t| t.as_str().to_owned())
            .collect(),
        collections: col_names.to_vec(),
        locations,
        has_known_original,
        is_reachable_here,
        distinct_non_dead_copies,
        min_copies,
        variants,
        variant_conflicts,
        camera_make: asset.metadata.camera_make.clone(),
        camera_model: asset.metadata.camera_model.clone(),
        lens: asset.metadata.lens.clone(),
        capture_time: asset.metadata.capture_time.clone(),
        format: asset.format.clone(),
        byte_len: asset.byte_len,
        score,
    }
}

fn hit_to_row(
    hit: &CatalogSearchHit,
    asset_map: Option<&HashMap<AssetId, &Asset>>,
    col_map: Option<&HashMap<AssetId, Vec<String>>>,
    loc_ctx: &RowLocationCtx<'_>,
) -> CatalogAssetRow {
    if let Some(assets) = asset_map
        && let Some(asset) = assets.get(&hit.asset_id)
    {
        let cols = col_map
            .and_then(|m| m.get(&hit.asset_id))
            .map_or(&[][..], Vec::as_slice);
        return asset_to_row(asset, cols, hit.score, loc_ctx);
    }

    let short_id = hit.asset_id.short_hex_8();
    let primary_filename = hit
        .filenames
        .first()
        .cloned()
        .unwrap_or_else(|| short_id.clone());
    let locations = hit
        .locations
        .iter()
        .map(|raw| {
            let clean = scrub_uri_query_secrets(raw);
            let (endpoint, rel_path) = if let Some((ep, rel)) = clean.rsplit_once('/') {
                (ep.to_owned(), rel.to_owned())
            } else {
                (clean.clone(), String::new())
            };
            CatalogLocationSummary {
                endpoint,
                rel_path,
                present: true,
                raw: clean,
                location_id: None,
                role: None,
                trust: None,
            }
        })
        .collect();
    CatalogAssetRow {
        asset_id: hit.asset_id.to_hex(),
        short_id,
        filenames: hit.filenames.clone(),
        primary_filename,
        title: hit.title.clone(),
        description: hit.description.clone(),
        rating: hit.rating.as_i8(),
        flag: hit.flag.as_str().to_owned(),
        color_label: hit.color_label.as_ref().map(|c| c.as_str().to_owned()),
        tags: hit.tags.iter().map(|t| t.as_str().to_owned()).collect(),
        collections: hit.collections.clone(),
        locations,
        has_known_original: false,
        is_reachable_here: false,
        distinct_non_dead_copies: 0,
        min_copies: 1,
        variants: vec![CatalogVariantSummary {
            variant_id: "master".to_owned(),
            name: Some("Master".to_owned()),
            is_master: true,
            look_profile_id: None,
            edit_summary: None,
        }],
        variant_conflicts: Vec::new(),
        camera_make: hit.camera_make.clone(),
        camera_model: hit.camera_model.clone(),
        lens: hit.lens.clone(),
        capture_time: None,
        format: None,
        byte_len: None,
        score: hit.score,
    }
}

fn hits_from_state(
    state: &CatalogState,
    limit: usize,
    local_reachability: Option<&BTreeMap<LocationId, ReachabilityState>>,
    local_aliases: Option<&BTreeMap<LocationId, EndpointUri>>,
) -> Vec<CatalogAssetRow> {
    let col_map = collections_for_asset_map(state);
    let defs = state.active_location_defs();
    let loc_ctx = RowLocationCtx {
        defs: Some(&defs),
        local_reachability,
        local_aliases,
    };
    state
        .active_assets()
        .into_iter()
        .take(limit)
        .map(|asset| {
            let cols = col_map.get(&asset.id).map_or(&[][..], Vec::as_slice);
            asset_to_row(&asset, cols, 0.0, &loc_ctx)
        })
        .collect()
}

fn build_facets_from_state(state: &CatalogState) -> CatalogFacets {
    let assets = state.active_assets();
    let active_ids: HashSet<AssetId> = assets.iter().map(|a| a.id).collect();
    let cols = state.active_collections();

    let mut loc_counts: BTreeMap<String, (usize, usize)> = BTreeMap::new();
    let mut tag_counts: BTreeMap<String, usize> = BTreeMap::new();
    for asset in &assets {
        let mut per_asset_loc: BTreeMap<String, bool> = BTreeMap::new();
        for loc in &asset.locations {
            let ep = scrub_uri_query_secrets(loc.endpoint_uri.as_str());
            let entry = per_asset_loc.entry(ep).or_insert(false);
            if loc.present {
                *entry = true;
            }
        }
        for (ep, any_present) in per_asset_loc {
            let entry = loc_counts.entry(ep).or_insert((0, 0));
            entry.0 += 1;
            if any_present {
                entry.1 += 1;
            }
        }
        for tag in &asset.metadata.tags {
            *tag_counts.entry(tag.as_str().to_owned()).or_insert(0) += 1;
        }
    }

    let mut locations: Vec<CatalogFacetEntry> = loc_counts
        .into_iter()
        .map(|(name, (count, online_count))| CatalogFacetEntry {
            name,
            count,
            online_count,
        })
        .collect();
    locations.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.name.cmp(&b.name)));

    let mut tags: Vec<CatalogFacetEntry> = tag_counts
        .into_iter()
        .map(|(name, count)| CatalogFacetEntry {
            name,
            count,
            online_count: count,
        })
        .collect();
    tags.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.name.cmp(&b.name)));

    let mut collections: Vec<CatalogFacetEntry> = cols
        .iter()
        .map(|col| {
            let count = match &col.kind {
                CollectionKind::Static { items } => items
                    .iter()
                    .filter(|i| active_ids.contains(&i.asset_id))
                    .map(|i| i.asset_id)
                    .collect::<HashSet<_>>()
                    .len(),
                CollectionKind::Smart { query } => {
                    assets.iter().filter(|a| query.matches(a)).count()
                }
                CollectionKind::Container => 0,
            };
            CatalogFacetEntry {
                name: col.name.clone(),
                count,
                online_count: count,
            }
        })
        .collect();
    collections.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.name.cmp(&b.name)));

    CatalogFacets {
        total_assets: assets.len(),
        total_collections: cols.len(),
        locations,
        tags,
        collections,
    }
}

fn load_remote_state_for_ui(
    uri: &str,
    catalog_id: &str,
    cloud: &CloudConfig,
    nas: &NasConfig,
) -> Result<CatalogState, String> {
    let cfg = MudroomConfig {
        cloud: cloud.clone(),
        nas: nas.clone(),
        ..Default::default()
    };
    load_remote_store_state(uri, catalog_id, &cfg)
        .map_err(|e| scrub_uri_query_secrets(&e.to_string()))
}

const MAX_DIAGNOSTICS_PER_CONVERSION: usize = 200;

fn collect_diagnostics(
    report: &ConversionReport,
    out: &mut Vec<CatalogDiagnosticRow>,
    lossless_kept: &mut usize,
) {
    let dir = match report.direction {
        ConversionDirection::Import => "import",
        ConversionDirection::Export => "export",
    };
    for non_lossless in [true, false] {
        for d in &report.diagnostics {
            if out.len() >= MAX_DIAGNOSTICS_PER_CONVERSION {
                return;
            }
            let is_lossless = d.tier == FidelityTier::Lossless;
            if non_lossless == is_lossless {
                continue;
            }
            if is_lossless {
                if *lossless_kept >= 100 {
                    continue;
                }
                *lossless_kept += 1;
            }
            out.push(CatalogDiagnosticRow {
                direction: dir.to_owned(),
                tier: to_ui_fidelity(d.tier),
                field: d.field.clone(),
                asset_id: d.asset_id.map(|id| id.short_hex_8()),
                path: d.path.as_deref().map(scrub_uri_query_secrets),
                message: scrub_uri_query_secrets(&d.message),
            });
        }
    }
}

fn summarize_star_conversion(
    rep: mudroom_catalog::StarConversionReport,
    dry_run: bool,
) -> CatalogConversionSummary {
    let mut diagnostics = Vec::new();
    let mut lossless_kept = 0usize;
    collect_diagnostics(&rep.import, &mut diagnostics, &mut lossless_kept);
    collect_diagnostics(&rep.export, &mut diagnostics, &mut lossless_kept);

    let lossless_count = rep.import.count_tier(FidelityTier::Lossless)
        + rep.export.count_tier(FidelityTier::Lossless);
    let approximate_count = rep.import.count_tier(FidelityTier::Approximate)
        + rep.export.count_tier(FidelityTier::Approximate);
    let passthrough_count = rep.import.count_tier(FidelityTier::Passthrough)
        + rep.export.count_tier(FidelityTier::Passthrough);

    let mut judgment_calls = Vec::new();
    let mut seen_jc = BTreeSet::new();
    for jc in rep
        .import
        .judgment_calls
        .iter()
        .chain(rep.export.judgment_calls.iter())
    {
        let key = format!("{}:{}", jc.topic, jc.decision);
        if seen_jc.insert(key) {
            judgment_calls.push(CatalogJudgmentCallRow {
                topic: jc.topic.clone(),
                policy_choice: jc.decision.clone(),
                fidelity: to_ui_fidelity(jc.tier),
                note: jc.rationale.clone(),
            });
        }
    }

    let mut conflicts = Vec::new();
    for c in rep
        .import
        .conflicts
        .iter()
        .chain(rep.export.conflicts.iter())
    {
        conflicts.push(format!(
            "{}: {}",
            scrub_uri_query_secrets(&c.target),
            scrub_uri_query_secrets(&c.message)
        ));
    }
    let mut warnings = Vec::new();
    for w in rep.import.warnings.iter().chain(rep.export.warnings.iter()) {
        warnings.push(scrub_uri_query_secrets(w));
    }

    CatalogConversionSummary {
        source_format: to_ui_format(rep.source_format).cli_name().to_owned(),
        target_format: to_ui_format(rep.target_format).cli_name().to_owned(),
        catalog_id: rep.catalog_id,
        dry_run,
        assets_processed: rep.import.assets_processed.max(rep.export.assets_processed),
        assets_created: rep.export.assets_created,
        assets_updated: rep.export.assets_updated,
        assets_skipped: rep.export.assets_skipped,
        collections_processed: rep
            .import
            .collections_processed
            .max(rep.export.collections_processed),
        sidecars_written: rep.export.sidecars_written,
        lossless_count,
        approximate_count,
        passthrough_count,
        diagnostics,
        judgment_calls,
        conflicts,
        warnings,
    }
}

impl CatalogEngineHandle {
    fn open_cached(
        &self,
        req: &CatalogOpenRequest,
    ) -> Result<
        (
            Arc<CachedCatalog>,
            String,
            Vec<CatalogAssetRow>,
            CatalogFacets,
        ),
        String,
    > {
        let raw_path = req.catalog_path.trim();
        let hub_opt = req
            .hub_uri
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let (state, store, backend, checkout_status, local_reachability, local_aliases) =
            if !raw_path.is_empty() {
                let raw = Path::new(raw_path);
                let dir_library = raw.is_dir().then(|| raw.join("library.sqlite"));
                let lib_path = if is_mudroom_library_sqlite(raw) {
                    Some(raw.to_path_buf())
                } else {
                    dir_library.filter(|p| is_mudroom_library_sqlite(p))
                };
                if let Some(lib_path) = lib_path {
                    let lib = LibraryStore::open_existing(&lib_path)
                        .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
                    let state = lib
                        .load_state()
                        .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
                    if req.rebuild_cache {
                        lib.catalog_store()
                            .rebuild_from_state(&state)
                            .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
                    }
                    let ui_st = library_status_to_ui(&lib)?;
                    let (local_reach, local_al) = library_local_context(&lib);
                    (
                        state,
                        lib.catalog_store().clone(),
                        "library (sqlite_fts5)".to_owned(),
                        Some(ui_st),
                        local_reach,
                        local_al,
                    )
                } else {
                    let fmt = CatalogFormat::infer_from_path(raw)
                        .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
                    let actor = ActorId::parse("mudroom-ui").map_err(|e| e.to_string())?;
                    let cat_id = req
                        .catalog_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                        .unwrap_or_else(|| default_catalog_id(raw));
                    let mut opts = ImportOptions::new(actor, cat_id);
                    opts.ignore_locks = req.ignore_locks;
                    let imported = import_with_format(fmt, raw, &opts)
                        .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
                    let store = SqliteCatalogStore::open_in_memory()
                        .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
                    store
                        .rebuild_from_state(&imported.state)
                        .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
                    (
                        imported.state,
                        store,
                        format!("{} (sqlite_fts5)", fmt.as_str()),
                        None,
                        BTreeMap::new(),
                        BTreeMap::new(),
                    )
                }
            } else if let Some(hub_uri) = hub_opt {
                let hub_catalog_id = req
                    .catalog_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("mudroom");
                let state =
                    load_remote_state_for_ui(hub_uri, hub_catalog_id, &self.cloud, &self.nas)?;
                let store = SqliteCatalogStore::open_in_memory()
                    .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
                store
                    .rebuild_from_state(&state)
                    .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
                (
                    state,
                    store,
                    "io (sqlite_fts5)".to_owned(),
                    None,
                    BTreeMap::new(),
                    BTreeMap::new(),
                )
            } else {
                return Err("specify a catalog path or hub URI".to_owned());
            };

        let facets = build_facets_from_state(&state);
        let hits = hits_from_state(&state, 200, Some(&local_reachability), Some(&local_aliases));
        let assets_by_id = build_assets_index(&state);
        let key = cache_key_for(raw_path, hub_opt, req.catalog_id.as_deref());
        let entry = Arc::new(CachedCatalog {
            key,
            state,
            assets_by_id,
            store,
            checkout_status,
            local_reachability,
            local_aliases,
            preview_cache: Mutex::new(MediaPreviewCache::default()),
        });
        {
            let mut guard = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            *guard = Some(Arc::clone(&entry));
        }
        self.stream_epochs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();

        Ok((entry, backend, hits, facets))
    }

    pub fn open(&self, req: &CatalogOpenRequest) -> Result<CatalogOpenResponse, String> {
        let (entry, backend, hits, facets) = self.open_cached(req)?;
        Ok(CatalogOpenResponse {
            catalog_id: entry.state.catalog_id.clone(),
            backend,
            hits,
            facets,
            checkout_status: entry.checkout_status.clone(),
        })
    }

    pub fn facets(&self, req: &CatalogOpenRequest) -> Result<CatalogFacets, String> {
        let key = cache_key_for(
            &req.catalog_path,
            req.hub_uri.as_deref(),
            req.catalog_id.as_deref(),
        );
        if !req.rebuild_cache {
            let cached = {
                let guard = self.cache.lock().unwrap_or_else(|p| p.into_inner());
                guard.as_ref().filter(|c| c.key == key).cloned()
            };
            if let Some(entry) = cached {
                return Ok(build_facets_from_state(&entry.state));
            }
        }
        Ok(self.open(req)?.facets)
    }

    pub fn search(&self, req: &CatalogSearchRequest) -> Result<CatalogSearchResponse, String> {
        let started = Instant::now();
        let raw_path = req.catalog_path.trim();
        let hub_opt = req
            .hub_uri
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let key = cache_key_for(raw_path, hub_opt, req.catalog_id.as_deref());

        let flag = req
            .flag
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(Flag::from_str)
            .transpose()
            .map_err(|e| e.to_string())?;
        let min_rating = req
            .min_rating
            .map(Rating::new)
            .transpose()
            .map_err(|e| e.to_string())?;
        let color_label = req
            .color_label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ColorLabel::parse)
            .transpose()
            .map_err(|e| e.to_string())?;
        let tag_filter = req
            .tag
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(TagPath::parse)
            .transpose()
            .map_err(|e| e.to_string())?;
        let parsed_dsl = parse_query(&req.query).map_err(|e| e.format_with_input(&req.query))?;
        let parsed_pred =
            SmartPredicate::from_parsed_query(&parsed_dsl).map_err(|e| e.to_string())?;
        let effective_limit = req.limit.clamp(1, 10_000);
        let col_filter = req
            .collection
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let loc_filter = req
            .location
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        let cached = {
            let guard = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            guard.as_ref().filter(|c| c.key == key).cloned()
        };
        let entry = match cached {
            Some(c) => c,
            None => {
                self.open_cached(&CatalogOpenRequest {
                    catalog_path: raw_path.to_owned(),
                    hub_uri: hub_opt.map(ToOwned::to_owned),
                    catalog_id: req.catalog_id.clone(),
                    ignore_locks: req.ignore_locks,
                    rebuild_cache: false,
                })?
                .0
            }
        };

        let active = entry.state.active_assets();
        let active_cols = entry.state.active_collections();
        let mut smart_queries = Vec::new();
        let mut has_static_match = false;
        if let Some(col_name) = &col_filter {
            for c in &active_cols {
                if c.name.eq_ignore_ascii_case(col_name) {
                    match &c.kind {
                        CollectionKind::Smart { query } => smart_queries.push(query),
                        CollectionKind::Static { .. } => has_static_match = true,
                        CollectionKind::Container => {}
                    }
                }
            }
        }

        let mut clauses = Vec::new();
        if let Some(p) = parsed_pred {
            clauses.push(p);
        }
        if let Some(r) = min_rating {
            clauses.push(SmartPredicate::RatingGte(r));
        }
        if let Some(f) = flag {
            clauses.push(SmartPredicate::FlagIs(f));
        }
        if let Some(c) = color_label {
            clauses.push(SmartPredicate::ColorLabelIs(c));
        }
        if let Some(t) = tag_filter {
            clauses.push(SmartPredicate::TagSubtree(t));
        }
        if let Some(col_name) = &col_filter {
            if smart_queries.is_empty() {
                clauses.push(SmartPredicate::CollectionMatch(col_name.clone()));
            } else {
                let mut col_preds: Vec<SmartPredicate> =
                    smart_queries.into_iter().cloned().collect();
                if has_static_match {
                    col_preds.push(SmartPredicate::CollectionMatch(col_name.clone()));
                }
                if col_preds.len() == 1 {
                    if let Some(single) = col_preds.into_iter().next() {
                        clauses.push(single);
                    }
                } else {
                    clauses.push(SmartPredicate::Or(col_preds));
                }
            }
        }

        let predicate = match clauses.len() {
            0 => None,
            1 => clauses.into_iter().next(),
            _ => Some(SmartPredicate::And(clauses)),
        };
        // `CatalogPredicateQuery` caps at `MAX_SEARCH_LIMIT` (10_000) without a separate `COUNT(*)`
        // helper in `mudroom-catalog`; UI surfaces `10000+` when `total == 10_000` and the catalog
        // holds more active assets.
        let pred_query = CatalogPredicateQuery {
            predicate,
            sort: SearchSort::Relevance,
            desc: false,
            offset: 0,
            limit: 10_000,
        };

        let raw_hits = entry
            .store
            .search_with_predicate(&pred_query)
            .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
        let asset_map: HashMap<AssetId, &Asset> = active.iter().map(|a| (a.id, a)).collect();
        let col_map = collections_for_asset_map(&entry.state);
        let defs = entry.state.active_location_defs();
        let loc_ctx = RowLocationCtx {
            defs: Some(&defs),
            local_reachability: Some(&entry.local_reachability),
            local_aliases: Some(&entry.local_aliases),
        };

        let (total, rows) = if let Some(loc_needle) = &loc_filter {
            let clean_needle = scrub_uri_query_secrets(loc_needle);
            let mut filtered: Vec<CatalogAssetRow> = raw_hits
                .iter()
                .map(|h| hit_to_row(h, Some(&asset_map), Some(&col_map), &loc_ctx))
                .filter(|row| {
                    row.locations
                        .iter()
                        .any(|l| l.endpoint == clean_needle || l.endpoint == *loc_needle)
                })
                .collect();
            let total = filtered.len();
            filtered.truncate(effective_limit);
            (total, filtered)
        } else {
            let total = raw_hits.len();
            let rows: Vec<CatalogAssetRow> = raw_hits
                .iter()
                .take(effective_limit)
                .map(|h| hit_to_row(h, Some(&asset_map), Some(&col_map), &loc_ctx))
                .collect();
            (total, rows)
        };

        let backend_name = if entry.checkout_status.is_some() {
            "sqlite_fts5".to_owned()
        } else {
            "cached_sqlite_fts5".to_owned()
        };
        let facets = Some(build_facets_from_state(&entry.state));
        let catalog_id = entry.state.catalog_id.clone();

        let elapsed_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
        Ok(CatalogSearchResponse {
            catalog_id,
            backend: backend_name,
            query: req.query.clone(),
            total,
            elapsed_us,
            hits: rows,
            facets,
        })
    }

    pub fn convert(&self, req: &CatalogConvertRequest) -> Result<CatalogConversionSummary, String> {
        let src = Path::new(req.src_path.trim());
        let dst = Path::new(req.dst_path.trim());
        if req.src_path.trim().is_empty() {
            return Err("source catalog path is required".to_owned());
        }
        if req.dst_path.trim().is_empty() && !req.dry_run {
            return Err("destination catalog path is required".to_owned());
        }
        let src_fmt = match req.from_fmt {
            Some(f) => to_catalog_format(f),
            None => CatalogFormat::infer_from_path(src)
                .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?,
        };
        let dst_fmt = match req.to_fmt {
            Some(f) => to_catalog_format(f),
            None => infer_target_format(dst)?,
        };
        let actor = ActorId::parse("mudroom-ui").map_err(|e| e.to_string())?;
        let mut import_opts = ImportOptions::new(actor, default_catalog_id(src));
        import_opts.ignore_locks = req.ignore_locks;
        import_opts.include_lossless_diagnostics = true;

        let export_opts = ExportOptions {
            dry_run: req.dry_run,
            allow_db_copy_write: req.allow_db_copy_write,
            include_lossless_diagnostics: true,
            ..ExportOptions::default()
        };

        let (_, report) =
            run_convert_catalog(src_fmt, src, dst_fmt, dst, &import_opts, &export_opts)
                .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;

        Ok(summarize_star_conversion(report, req.dry_run))
    }

    pub fn sync(&self, req: &CatalogSyncRequest) -> Result<CatalogSyncResponse, String> {
        let raw_path = req.catalog_path.trim();
        if raw_path.is_empty() {
            return Err("library path is required to sync".to_owned());
        }
        let raw = Path::new(raw_path);
        let lib_path = if raw.is_dir() {
            raw.join("library.sqlite")
        } else {
            raw.to_path_buf()
        };
        let lib = LibraryStore::open_existing(&lib_path)
            .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;

        let cfg = MudroomConfig {
            cloud: self.cloud.clone(),
            nas: self.nas.clone(),
            ..Default::default()
        };

        let remotes = lib
            .list_repo_remotes()
            .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
        let (hub_uri_out, catalog_id_out, pushed_events, pulled_events, local_assets, converged) =
            if let Some(hub_uri) = req
                .hub_uri
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let ep = EndpointUri::parse(hub_uri)
                    .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
                let scrubbed = scrub_uri_query_secrets(ep.as_str());
                if let Some(existing) = remotes.iter().find(|r| r.remote.redacted_uri == scrubbed) {
                    let reps = lib
                        .mirror(
                            Some(&existing.remote.name),
                            mudroom_catalog::MirrorDirection::Sync,
                            &cfg,
                        )
                        .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
                    let rep = reps
                        .into_iter()
                        .next()
                        .ok_or_else(|| "mirror sync returned no report".to_owned())?;
                    (
                        rep.redacted_uri,
                        rep.catalog_id,
                        rep.pushed_events,
                        rep.pulled_events,
                        rep.local_assets,
                        rep.converged,
                    )
                } else {
                    let remote_cfg = RepoRemote {
                        name: "_adhoc_hub".to_owned(),
                        catalog_id: lib
                            .catalog_id()
                            .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?,
                        kind: RepoBackendKind::TransportBundle,
                        redacted_uri: scrubbed,
                        auth_env: None,
                        role: RepoRole::PrimaryHub,
                        auto_sync: false,
                        priority: 0,
                    };
                    let rep = sync_with_remote(&lib, &remote_cfg, &cfg)
                        .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
                    (
                        rep.redacted_uri,
                        rep.catalog_id,
                        rep.pushed_events,
                        rep.pulled_events,
                        rep.local_assets,
                        rep.converged,
                    )
                }
            } else {
                let first = remotes
                    .first()
                    .ok_or_else(|| "no remote configured in library; pass hub_uri".to_owned())?;
                let reps = lib
                    .mirror(
                        Some(&first.remote.name),
                        mudroom_catalog::MirrorDirection::Sync,
                        &cfg,
                    )
                    .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
                let rep = reps
                    .into_iter()
                    .next()
                    .ok_or_else(|| "mirror sync returned no report".to_owned())?;
                (
                    rep.redacted_uri,
                    rep.catalog_id,
                    rep.pushed_events,
                    rep.pulled_events,
                    rep.local_assets,
                    rep.converged,
                )
            };
        let ui_status = library_status_to_ui(&lib)?;
        let state = lib
            .load_state()
            .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
        let (local_reachability, local_aliases) = library_local_context(&lib);
        let facets = build_facets_from_state(&state);
        let hits = hits_from_state(&state, 200, Some(&local_reachability), Some(&local_aliases));

        let sync_summary = CatalogSyncSummary {
            hub_uri: hub_uri_out,
            mode: ui_status.mode,
            catalog_id: catalog_id_out,
            pushed_events,
            pulled_events,
            pending_local_events: ui_status.pending_local_events,
            local_assets,
            remote_assets: local_assets,
            local_collections: ui_status.collections,
            remote_collections: ui_status.collections,
            converged,
        };

        let key = cache_key_for(raw_path, None, Some(&sync_summary.catalog_id));
        let assets_by_id = build_assets_index(&state);
        {
            let mut guard = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            *guard = Some(Arc::new(CachedCatalog {
                key,
                state,
                assets_by_id,
                store: lib.catalog_store().clone(),
                checkout_status: Some(ui_status.clone()),
                local_reachability,
                local_aliases,
                preview_cache: Mutex::new(MediaPreviewCache::default()),
            }));
        }
        self.stream_epochs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();

        Ok(CatalogSyncResponse {
            sync: sync_summary,
            checkout_status: Some(ui_status),
            hits,
            facets,
        })
    }

    /// Replaces the cached catalog state from an updated [`LibraryStore`] and invalidates stale previews.
    pub fn refresh_from_library(
        &self,
        library_path: &Path,
        lib: &LibraryStore,
    ) -> Result<CatalogOpenResponse, String> {
        let state = lib
            .load_state()
            .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
        let store = SqliteCatalogStore::open_in_memory()
            .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
        store
            .rebuild_from_state(&state)
            .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
        let (local_reachability, local_aliases) = library_local_context(lib);
        let facets = build_facets_from_state(&state);
        let hits = hits_from_state(&state, 200, Some(&local_reachability), Some(&local_aliases));
        let assets_by_id = build_assets_index(&state);
        let raw_path = library_path.to_string_lossy().to_string();
        let key = cache_key_for(&raw_path, None, Some(&state.catalog_id));
        let entry = Arc::new(CachedCatalog {
            key,
            state: state.clone(),
            assets_by_id,
            store,
            checkout_status: None,
            local_reachability,
            local_aliases,
            preview_cache: Mutex::new(MediaPreviewCache::default()),
        });
        {
            let mut guard = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            *guard = Some(Arc::clone(&entry));
        }
        self.stream_epochs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        Ok(CatalogOpenResponse {
            catalog_id: state.catalog_id,
            backend: "library (sqlite_fts5)".to_owned(),
            hits,
            facets,
            checkout_status: None,
        })
    }

    /// Replaces the cached catalog state from an in-memory [`CatalogState`] snapshot (e.g. after mutations).
    pub fn refresh_from_state(
        &self,
        path_hint: &str,
        state: CatalogState,
        backend: &str,
    ) -> Result<(), String> {
        let store = SqliteCatalogStore::open_in_memory()
            .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
        store
            .rebuild_from_state(&state)
            .map_err(|e| scrub_uri_query_secrets(&e.to_string()))?;
        let assets_by_id = build_assets_index(&state);
        let key = cache_key_for(path_hint, None, Some(&state.catalog_id));
        let entry = Arc::new(CachedCatalog {
            key,
            state,
            assets_by_id,
            store,
            checkout_status: None,
            local_reachability: BTreeMap::new(),
            local_aliases: BTreeMap::new(),
            preview_cache: Mutex::new(MediaPreviewCache::default()),
        });
        {
            let mut guard = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            *guard = Some(Arc::clone(&entry));
        }
        self.stream_epochs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        let _ = backend;
        Ok(())
    }

    /// Renders a live edited preview frame (`EditDelta` applied in linear RGBA_F32 via `mudroom_catalog::edit`)
    /// with Display-P3 ICC preservation + 64-bin RGB/luma histogram.
    pub fn render_edited_preview(
        &self,
        asset_id: &str,
        variant_id: Option<&str>,
        delta_override: Option<&EditDelta>,
        format: PreviewOutputFormat,
        max_edge_px: Option<u32>,
        proxy_only: bool,
    ) -> Result<RenderedEditPreview, String> {
        let catalog = {
            let guard = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            guard.as_ref().cloned()
        }
        .ok_or_else(|| "no catalog is currently loaded".to_owned())?;

        let parsed_id = AssetId::from_hex(asset_id.trim())
            .map_err(|_| format!("invalid asset_id '{asset_id}' (expected 64-hex blake3)"))?;
        let canonical_id = parsed_id.to_hex();
        let asset = catalog
            .assets_by_id
            .get(&parsed_id)
            .cloned()
            .ok_or_else(|| format!("asset '{asset_id}' not found in loaded catalog"))?;

        let resolved_vid = match variant_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(v) => VariantId::parse(v).map_err(|e| e.to_string())?,
            None => VariantId::master(),
        };
        let effective_delta = match delta_override {
            Some(d) => d.clone(),
            None => asset
                .variants
                .get(&resolved_vid)
                .map(|v| v.edit_delta.clone())
                .unwrap_or_default(),
        };

        let resolved_sources = resolve_asset_preview_sources(&asset);
        let candidate_paths: Vec<PathBuf> = if proxy_only {
            resolved_sources
                .surrogates
                .into_iter()
                .map(|(p, _)| p)
                .collect()
        } else {
            resolved_sources
                .originals
                .into_iter()
                .chain(resolved_sources.surrogates)
                .map(|(p, _)| p)
                .collect()
        };
        let source_path = candidate_paths
            .into_iter()
            .find(|p| p.is_file())
            .ok_or_else(|| format!("no readable local media file for asset '{canonical_id}'"))?;

        let budget = ResourceBudget {
            max_live_bytes: 256 * 1024 * 1024,
            max_total_bytes: 512 * 1024 * 1024,
            max_pixels: 100_000_000,
            ..ResourceBudget::default()
        };
        let probed_color = probe_source_color_info(&source_path, &budget);
        let mut frame =
            mudroom_catalog::edit::decode_path_to_linear(&source_path, &budget, proxy_only)
                .map_err(|e| e.to_string())?;
        mudroom_catalog::edit::apply_mudroom_edit_to_frame(
            &mut frame,
            &effective_delta,
            None,
            None,
            &budget,
        )
        .map_err(|e| e.to_string())?;
        let srgb = frame.to_decoded_srgb_rgba8().map_err(|e| e.to_string())?;
        let (mut w, mut h, mut rgba) = decoded_image_to_rgba8(&srgb)?;
        if let Some(edge) = max_edge_px.filter(|&e| e > 0)
            && (w > edge || h > edge)
        {
            let (dw, dh, scaled) = downscale_rgba8(w, h, rgba, edge);
            w = dw;
            h = dh;
            rgba = scaled;
        }
        let histogram = compute_rgba8_histogram_64(&rgba);
        let fmt = PixelFormat::new(ChannelLayout::Rgba, SampleType::U8, BitDepth::B8, false)
            .map_err(|e| e.to_string())?;
        let mut spec = ImageSpec::new(w, h, fmt).map_err(|e| e.to_string())?;
        let mut is_p3 = false;
        let mut icc_bytes: Option<Vec<u8>> = None;
        let color_space = if let Some(color) = probed_color {
            is_p3 = color_space_label(&color) == "Display P3";
            icc_bytes = color.icc_profile.as_deref().map(|s| s.to_vec());
            spec.color = color;
            color_space_label(&spec.color)
        } else {
            "sRGB".to_owned()
        };
        if is_p3 {
            spec.color.primaries = Primaries::DisplayP3;
            if spec.color.cicp.is_none() {
                spec.color.cicp = Some(Cicp::DISPLAY_P3);
            }
        }

        let bytes = match format {
            PreviewOutputFormat::Png => encode_png(&spec, &rgba).map_err(|e| e.to_string())?,
            PreviewOutputFormat::Webp => encode_webp(&spec, &rgba).map_err(|e| e.to_string())?,
            PreviewOutputFormat::Jpeg => {
                let opts = JpegEncodeOptions {
                    quality: 90,
                    ..JpegEncodeOptions::default()
                };
                let mut jpg =
                    encode_jpeg_with_options(&spec, &rgba, opts).map_err(|e| e.to_string())?;
                if let Some(icc) = icc_bytes.as_deref() {
                    jpg = embed_jpeg_icc(&jpg, icc, &budget).map_err(|e| e.to_string())?;
                }
                jpg
            }
        };

        Ok(RenderedEditPreview {
            asset_id: canonical_id,
            variant_id: resolved_vid.as_str().to_owned(),
            width: w,
            height: h,
            color_space,
            content_type: format.content_type().to_owned(),
            bytes,
            histogram,
        })
    }

    fn normalize_stream_key(stream_id: Option<&str>) -> String {
        match stream_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(s) => s.chars().take(64).collect(),
            None => DEFAULT_MEDIA_STREAM_ID.to_owned(),
        }
    }

    /// Returns `true` when `frame_epoch` belongs to `stream_id` (or default stream) and was superseded.
    pub fn is_epoch_superseded_for_stream(
        &self,
        frame_epoch: u64,
        stream_id: Option<&str>,
    ) -> bool {
        if frame_epoch == 0 {
            return false;
        }
        let key = Self::normalize_stream_key(stream_id);
        let guard = self.stream_epochs.lock().unwrap_or_else(|p| p.into_inner());
        guard.get(&key).is_some_and(|&latest| frame_epoch < latest)
    }

    /// Returns `true` when `frame_epoch` belongs to the default loupe/compare stream and was superseded.
    pub fn is_epoch_superseded(&self, frame_epoch: u64) -> bool {
        self.is_epoch_superseded_for_stream(frame_epoch, None)
    }

    /// Advances the minimum non-superseded `frame_epoch` for `stream_id` (or default stream).
    pub fn cancel_media_before_epoch_for_stream(
        &self,
        min_frame_epoch: u64,
        stream_id: Option<&str>,
    ) {
        if min_frame_epoch == 0 {
            return;
        }
        let key = Self::normalize_stream_key(stream_id);
        let mut guard = self.stream_epochs.lock().unwrap_or_else(|p| p.into_inner());
        if !guard.contains_key(&key) && guard.len() >= MAX_MEDIA_STREAMS {
            if let Some(evict_key) = guard
                .keys()
                .find(|k| k.as_str() != DEFAULT_MEDIA_STREAM_ID)
                .cloned()
            {
                guard.remove(&evict_key);
            } else {
                guard.clear();
            }
        }
        let entry = guard.entry(key).or_insert(0);
        *entry = (*entry).max(min_frame_epoch);
    }

    /// Advances the minimum non-superseded default loupe/compare `frame_epoch`.
    pub fn cancel_media_before_epoch(&self, min_frame_epoch: u64) {
        self.cancel_media_before_epoch_for_stream(min_frame_epoch, None);
    }

    /// Resolves and caches an encoded preview (`image/jpeg` or `image/png`) for `(asset_id, tier)`
    /// scoped to the loaded catalog and optional `stream_id`.
    pub fn render_encoded_preview_for_stream(
        &self,
        asset_id: &str,
        tier: PreviewTier,
        frame_epoch: u64,
        stream_id: Option<&str>,
    ) -> Result<MediaEncodedOutcome, String> {
        let catalog = {
            let guard = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            guard.as_ref().cloned()
        }
        .ok_or_else(|| "no catalog is currently loaded".to_owned())?;

        let parsed_id = AssetId::from_hex(asset_id.trim())
            .map_err(|_| format!("invalid asset_id '{asset_id}' (expected 64-hex blake3)"))?;
        let canonical_id = parsed_id.to_hex();
        let asset = catalog
            .assets_by_id
            .get(&parsed_id)
            .cloned()
            .ok_or_else(|| format!("asset '{asset_id}' not found in loaded catalog"))?;

        if frame_epoch > 0 {
            self.cancel_media_before_epoch_for_stream(frame_epoch, stream_id);
        }
        if self.is_epoch_superseded_for_stream(frame_epoch, stream_id) {
            return Ok(MediaEncodedOutcome::Superseded);
        }

        if let Some(cached) = catalog
            .preview_cache
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&canonical_id, tier)
        {
            if self.is_epoch_superseded_for_stream(frame_epoch, stream_id) {
                return Ok(MediaEncodedOutcome::Superseded);
            }
            return Ok(MediaEncodedOutcome::Hit(cached));
        }

        let resolved = resolve_asset_preview_sources(&asset);
        let candidates: Vec<(PathBuf, bool, &'static str)> = resolved
            .originals
            .into_iter()
            .map(|(p, label)| (p, false, label))
            .chain(
                resolved
                    .surrogates
                    .into_iter()
                    .map(|(p, label)| (p, true, label)),
            )
            .collect();

        if candidates.is_empty() {
            let locs = resolved.offline_locations;
            let msg = if locs.is_empty() {
                "No reachable local preview or original".to_owned()
            } else {
                format!("Offline ({}) — no cached preview", locs.join(", "))
            };
            return Ok(MediaEncodedOutcome::OfflinePlaceholder {
                offline_locations: locs,
                message: msg,
            });
        }

        let mut last_err = None;
        for (path, from_surrogate, source_label) in candidates {
            if self.is_epoch_superseded_for_stream(frame_epoch, stream_id) {
                return Ok(MediaEncodedOutcome::Superseded);
            }
            match build_cached_preview_from_file(
                &path,
                &canonical_id,
                tier,
                from_surrogate,
                Some(source_label.to_owned()),
            ) {
                Ok(entry) => {
                    if self.is_epoch_superseded_for_stream(frame_epoch, stream_id) {
                        return Ok(MediaEncodedOutcome::Superseded);
                    }
                    catalog
                        .preview_cache
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .insert(canonical_id, tier, entry.clone());
                    return Ok(MediaEncodedOutcome::Hit(entry));
                }
                Err(e) => {
                    last_err = Some(e);
                }
            }
        }

        Err(last_err.unwrap_or_else(|| format!("unable to decode preview for '{asset_id}'")))
    }

    /// Resolves and caches an encoded preview (`image/jpeg` or `image/png`) for `(asset_id, tier)`
    /// on the default stream.
    pub fn render_encoded_preview(
        &self,
        asset_id: &str,
        tier: PreviewTier,
        frame_epoch: u64,
    ) -> Result<MediaEncodedOutcome, String> {
        self.render_encoded_preview_for_stream(asset_id, tier, frame_epoch, None)
    }

    /// Resolves and decodes RGBA8 pixels + histogram for native UI consumption.
    pub fn render_media_preview_image(
        &self,
        asset_id: &str,
        tier: PreviewTier,
        frame_epoch: u64,
    ) -> Result<MediaPreviewStatus, String> {
        match self.render_encoded_preview(asset_id, tier, frame_epoch)? {
            MediaEncodedOutcome::Superseded => Ok(MediaPreviewStatus::Superseded {
                asset_id: asset_id.to_owned(),
                tier,
                frame_epoch,
            }),
            MediaEncodedOutcome::OfflinePlaceholder {
                offline_locations,
                message,
            } => Ok(MediaPreviewStatus::OfflinePlaceholder {
                asset_id: asset_id.to_owned(),
                tier,
                frame_epoch,
                offline_locations,
                message,
            }),
            MediaEncodedOutcome::Hit(entry) => {
                if self.is_epoch_superseded(frame_epoch) {
                    return Ok(MediaPreviewStatus::Superseded {
                        asset_id: asset_id.to_owned(),
                        tier,
                        frame_epoch,
                    });
                }
                let img = decode_preview_bytes_with_libimg(
                    asset_id,
                    tier,
                    frame_epoch,
                    &entry.encoded_bytes,
                    entry.from_surrogate,
                    entry.source_label,
                    Some(entry.etag),
                )?;
                if self.is_epoch_superseded(frame_epoch) {
                    return Ok(MediaPreviewStatus::Superseded {
                        asset_id: asset_id.to_owned(),
                        tier,
                        frame_epoch,
                    });
                }
                Ok(MediaPreviewStatus::Ready(Box::new(img)))
            }
        }
    }

    /// Returns full detail metadata + EXIF pill for `asset_id`.
    pub fn asset_detail(&self, asset_id: &str) -> Result<AssetDetailSnapshot, String> {
        let catalog = {
            let guard = self.cache.lock().unwrap_or_else(|p| p.into_inner());
            guard.as_ref().cloned()
        }
        .ok_or_else(|| "no catalog is currently loaded".to_owned())?;

        let parsed_id = AssetId::from_hex(asset_id)
            .map_err(|_| format!("invalid asset_id '{asset_id}' (expected 64-hex blake3)"))?;
        let asset = catalog
            .assets_by_id
            .get(&parsed_id)
            .ok_or_else(|| format!("asset '{asset_id}' not found in loaded catalog"))?;

        let col_map = collections_for_asset_map(&catalog.state);
        let cols = col_map.get(&asset.id).map_or(&[][..], Vec::as_slice);
        let defs = catalog.state.active_location_defs();
        let loc_ctx = RowLocationCtx {
            defs: Some(&defs),
            local_reachability: Some(&catalog.local_reachability),
            local_aliases: Some(&catalog.local_aliases),
        };
        let row = asset_to_row(asset, cols, 0.0, &loc_ctx);
        let resolved = resolve_asset_preview_sources(asset);
        let has_online_original = !resolved.originals.is_empty();
        let has_surrogate_preview = !resolved.surrogates.is_empty();

        let mut available_tiers = Vec::new();
        if has_online_original || has_surrogate_preview {
            available_tiers.push(PreviewTier::EmbeddedThumb);
            available_tiers.push(PreviewTier::ScreenPreview1280);
            if has_online_original {
                available_tiers.push(PreviewTier::HighRes2560);
                available_tiers.push(PreviewTier::FullDecode);
            }
        }

        let mut exif = MediaExifPill {
            camera: match (&row.camera_make, &row.camera_model) {
                (Some(mk), Some(md)) if !md.starts_with(mk) => Some(format!("{mk} {md}")),
                (_, Some(md)) => Some(md.clone()),
                (Some(mk), None) => Some(mk.clone()),
                (None, None) => None,
            },
            lens: row.lens.clone(),
            capture_time: row.capture_time.clone(),
            ..Default::default()
        };

        if let Some((path, _)) = resolved
            .originals
            .first()
            .or_else(|| resolved.surrogates.first())
            && let Ok(prefix) = read_bounded_file_prefix(path, 256 * 1024)
        {
            let detail_budget = ResourceBudget {
                max_live_bytes: 64 * 1024 * 1024,
                max_total_bytes: 128 * 1024 * 1024,
                max_pixels: 150_000_000,
                ..ResourceBudget::default()
            };
            let probe_budget = header_probe_budget(&detail_budget);
            if let Ok(rep) = check_container_prefix_preflight(&prefix, false, &probe_budget)
                && let (Some(w), Some(h)) = (rep.width, rep.height)
                && w > 0
                && h > 0
            {
                exif.dimensions = Some((w, h));
            }
            if let Ok(meta) = probe_container_metadata_bytes(
                &prefix,
                MetadataProbeOptions {
                    exif: true,
                    icc: true,
                    xmp: false,
                },
                &detail_budget,
            ) {
                let mut color = ColorInfo::srgb();
                if let Some(p) = meta.primaries {
                    color.primaries = p;
                }
                color.cicp = meta.cicp;
                if let Some(icc) = meta.icc_profile.as_deref() {
                    color.icc_profile = Some(Arc::from(icc));
                }
                exif.color_space = Some(color_space_label(&color));
                if let Some(ex) = meta.exif {
                    if exif.camera.is_none() {
                        exif.camera = match (ex.make, ex.model) {
                            (Some(mk), Some(md)) if !md.starts_with(&mk) => {
                                Some(format!("{mk} {md}"))
                            }
                            (_, Some(md)) => Some(md),
                            (Some(mk), None) => Some(mk),
                            (None, None) => None,
                        };
                    }
                    if exif.lens.is_none() {
                        exif.lens = ex.lens_model;
                    }
                    if exif.capture_time.is_none() {
                        exif.capture_time = ex.capture_time;
                    }
                    exif.iso = ex.iso;
                    exif.shutter_speed = ex.exposure_time;
                    exif.aperture = ex.aperture_f_number.map(|f| format!("f/{f:.1}"));
                    exif.focal_length = ex.focal_length_mm.map(|mm| format!("{mm:.0} mm"));
                }
            }
        }

        Ok(AssetDetailSnapshot {
            asset: row,
            available_tiers,
            has_online_original,
            has_surrogate_preview,
            offline_locations: resolved.offline_locations,
            exif,
        })
    }
}

/// Outcome of [`CatalogEngineHandle::render_encoded_preview`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaEncodedOutcome {
    Hit(CachedPreviewEntry),
    OfflinePlaceholder {
        offline_locations: Vec<String>,
        message: String,
    },
    Superseded,
}

struct ResolvedPreviewSources {
    originals: Vec<(PathBuf, &'static str)>,
    surrogates: Vec<(PathBuf, &'static str)>,
    offline_locations: Vec<String>,
}

fn local_path_from_binding(loc: &mudroom_catalog::LocationBinding) -> Option<PathBuf> {
    if loc.endpoint_uri.scheme() != EndpointScheme::File {
        return None;
    }
    FileEndpoint::from_uri(&loc.endpoint_uri)
        .ok()?
        .local_path(&loc.rel_path)
}

fn resolve_asset_preview_sources(asset: &Asset) -> ResolvedPreviewSources {
    let mut originals = Vec::new();
    let mut surrogates = Vec::new();
    let mut offline_locations = Vec::new();
    for loc in &asset.locations {
        let label = scrub_uri_query_secrets(&format!(
            "{}/{}",
            loc.endpoint_uri.as_str().trim_end_matches('/'),
            loc.rel_path.as_str().trim_start_matches('/')
        ));
        if loc.present
            && let Some(path) = local_path_from_binding(loc)
            && path.is_file()
        {
            match loc.role {
                mudroom_catalog::LocationRole::SmartPreview => {
                    surrogates.push((path, "SmartPreview"));
                }
                mudroom_catalog::LocationRole::PreviewCache => {
                    surrogates.push((path, "PreviewCache"));
                }
                mudroom_catalog::LocationRole::Original => {
                    originals.push((path, "Original"));
                }
                mudroom_catalog::LocationRole::BackupCopy => {
                    originals.push((path, "BackupCopy"));
                }
            }
        } else {
            offline_locations.push(label);
        }
    }
    ResolvedPreviewSources {
        originals,
        surrogates,
        offline_locations,
    }
}

fn read_bounded_file_prefix(path: &Path, max_bytes: usize) -> Result<Vec<u8>, String> {
    let mut file = File::open(path).map_err(|e| format!("open '{}': {e}", path.display()))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("stat '{}': {e}", path.display()))?;
    let to_read = usize::try_from(meta.len())
        .unwrap_or(max_bytes)
        .min(max_bytes);
    let mut buf = vec![0u8; to_read];
    let mut read_total = 0usize;
    while read_total < to_read {
        let n = file
            .read(&mut buf[read_total..])
            .map_err(|e| format!("read '{}': {e}", path.display()))?;
        if n == 0 {
            break;
        }
        read_total += n;
    }
    buf.truncate(read_total);
    Ok(buf)
}

/// Decodes a preview directly from a local file at `path` for `tier` (`< 1 ms` Tier-0 embedded
/// JPEG extraction or DCT-scaled `libimg-codec` decode).
pub fn decode_preview_from_file(
    path: &Path,
    asset_id: &str,
    tier: PreviewTier,
    frame_epoch: u64,
    from_surrogate: bool,
    source_label: Option<String>,
) -> Result<MediaPreviewImage, String> {
    let entry = build_cached_preview_from_file(path, asset_id, tier, from_surrogate, source_label)?;
    let img = decode_preview_bytes_with_libimg(
        asset_id,
        tier,
        frame_epoch,
        &entry.encoded_bytes,
        entry.from_surrogate,
        entry.source_label,
        Some(entry.etag),
    )?;
    Ok(img)
}

fn preview_budget_for_tier(tier: PreviewTier) -> ResourceBudget {
    match tier {
        PreviewTier::EmbeddedThumb => ResourceBudget {
            max_live_bytes: 32 * 1024 * 1024,
            max_total_bytes: 64 * 1024 * 1024,
            max_pixels: 150_000_000,
            ..ResourceBudget::default()
        },
        PreviewTier::ScreenPreview1280 => ResourceBudget {
            max_live_bytes: 128 * 1024 * 1024,
            max_total_bytes: 256 * 1024 * 1024,
            max_pixels: 150_000_000,
            ..ResourceBudget::default()
        },
        PreviewTier::HighRes2560 => ResourceBudget {
            max_live_bytes: 128 * 1024 * 1024,
            max_total_bytes: 256 * 1024 * 1024,
            max_pixels: 150_000_000,
            ..ResourceBudget::default()
        },
        PreviewTier::FullDecode => ResourceBudget {
            max_live_bytes: 512 * 1024 * 1024,
            max_total_bytes: 1024 * 1024 * 1024,
            max_pixels: 150_000_000,
            ..ResourceBudget::default()
        },
    }
}

/// Mirrors `jpeg_codec::decode_jpeg_scaled` preflight relaxation: keeps metadata/pixel limits
/// intact while bypassing full-frame `max_live_bytes` when only probing headers or selecting IDCT scale.
fn header_probe_budget(budget: &ResourceBudget) -> ResourceBudget {
    let mut b = budget.clone();
    b.max_metadata_bytes = budget.max_metadata_bytes.min(budget.max_live_bytes);
    b.max_live_bytes = usize::MAX as u64;
    b.max_total_bytes = usize::MAX as u64;
    b
}

/// Non-JPEG rasters (PNG/WebP/TIFF) cannot IDCT-scale during decode; allow full raster decode
/// up to at least 128 MiB even when called for `EmbeddedThumb` / `ScreenPreview1280`.
fn raster_decode_budget(budget: &ResourceBudget) -> ResourceBudget {
    let mut b = budget.clone();
    b.max_live_bytes = budget.max_live_bytes.max(128 * 1024 * 1024);
    b.max_total_bytes = budget.max_total_bytes.max(256 * 1024 * 1024);
    b.max_pixels = budget.max_pixels.max(100_000_000);
    b
}

fn oriented_dims(w: u32, h: u32, orientation: Option<Orientation>) -> (u32, u32) {
    match orientation {
        Some(
            Orientation::Rotate90
            | Orientation::Rotate270
            | Orientation::Transpose
            | Orientation::Transverse,
        ) => (h, w),
        _ => (w, h),
    }
}

struct ProbedJpegHeader {
    width: u32,
    height: u32,
    color_space: String,
    icc_profile: Option<Vec<u8>>,
}

fn probe_jpeg_header_info(jpg: &[u8], budget: &ResourceBudget) -> Result<ProbedJpegHeader, String> {
    let probe_budget = header_probe_budget(budget);
    let preflight = PreflightedBytes::check(jpg, &probe_budget).map_err(|e| e.to_string())?;
    let rep = preflight.report();
    let mut color = ColorInfo::srgb();
    let mut orientation = None;
    if let Ok(meta) = probe_container_metadata_bytes(
        jpg,
        MetadataProbeOptions {
            exif: true,
            icc: true,
            xmp: false,
        },
        budget,
    ) {
        if let Some(p) = meta.primaries {
            color.primaries = p;
        }
        color.cicp = meta.cicp;
        if let Some(icc) = meta.icc_profile {
            color.icc_profile = Some(Arc::from(icc));
        }
        orientation = meta.exif.and_then(|e| e.orientation);
    }
    let (raw_w, raw_h) = match (rep.width, rep.height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => (w, h),
        _ => return Err("preflight returned empty dimensions".to_owned()),
    };
    let (width, height) = oriented_dims(raw_w, raw_h, orientation);
    let color_space = color_space_label(&color);
    let icc_profile = color.icc_profile.as_deref().map(|b| b.to_vec());
    Ok(ProbedJpegHeader {
        width,
        height,
        color_space,
        icc_profile,
    })
}

fn build_cached_preview_from_file(
    path: &Path,
    asset_id: &str,
    tier: PreviewTier,
    from_surrogate: bool,
    source_label: Option<String>,
) -> Result<CachedPreviewEntry, String> {
    const TIER0_PREFIX_BYTES: usize = 4 * 1024 * 1024;
    const FULL_READ_CAP_BYTES: usize = 64 * 1024 * 1024;

    let meta = fs::metadata(path).map_err(|e| format!("stat '{}': {e}", path.display()))?;
    let file_len = usize::try_from(meta.len()).unwrap_or(usize::MAX);
    let prefer_largest = !matches!(tier, PreviewTier::EmbeddedThumb);
    let initial_cap = if tier == PreviewTier::EmbeddedThumb {
        TIER0_PREFIX_BYTES
    } else {
        FULL_READ_CAP_BYTES
    };
    let mut raw = read_bounded_file_prefix(path, initial_cap)?;
    let budget = preview_budget_for_tier(tier);

    // If the file exceeded the initial read cap (4 MiB Tier-0 prefix or > 64 MiB RAW):
    // - Try following TIFF IFD/SubIFD pointers on disk whenever prefer_largest is set (so a >64 MiB
    //   RAW with a tiny inline 160x120 thumb still finds its full-res preview past 64 MiB) or when
    //   no inline preview was found.
    // - For Tier-0 non-RAW files <= 64 MiB with no inline preview (or corrupt inline preview),
    //   expand read up to FULL_READ_CAP_BYTES instead of passing a truncated 4 MiB prefix.
    let mut replaced_with_seek = false;
    if file_len > raw.len() {
        let inline_embed = extract_embedded_jpeg_from_bytes(&raw, prefer_largest);
        let seek_jpg = if prefer_largest || inline_embed.is_none() {
            read_tiff_embedded_jpeg_via_seek(path, &raw, prefer_largest)
        } else {
            None
        };
        if let Some(ext_jpg) = seek_jpg {
            let keep_inline = inline_embed.is_some_and(|inl| inl.len() > ext_jpg.len());
            if !keep_inline {
                raw = ext_jpg;
                replaced_with_seek = true;
            }
        } else if inline_embed.is_none() {
            if tier == PreviewTier::EmbeddedThumb && file_len <= FULL_READ_CAP_BYTES {
                raw = read_bounded_file_prefix(path, FULL_READ_CAP_BYTES)?;
            } else if file_len > FULL_READ_CAP_BYTES {
                return Err(format!(
                    "file '{}' ({} bytes) exceeds 64 MiB preview cap with no embedded preview",
                    path.display(),
                    file_len
                ));
            }
        }
    }

    let is_plain_jpeg = raw.starts_with(&[0xFF, 0xD8, 0xFF]);

    let EncodedPreviewPart {
        encoded_bytes,
        content_type,
        width,
        height,
        color_space,
        icc_profile,
    } = if is_plain_jpeg {
        if tier == PreviewTier::EmbeddedThumb
            && let Some(thumb) = extract_jpeg_app1_ifd1_thumb(&raw)
            && let Ok(hdr) = probe_jpeg_header_info(thumb, &budget)
        {
            EncodedPreviewPart {
                encoded_bytes: thumb.to_vec(),
                content_type: "image/jpeg",
                width: hdr.width,
                height: hdr.height,
                color_space: hdr.color_space,
                icc_profile: hdr.icc_profile,
            }
        } else {
            if !replaced_with_seek && file_len > raw.len() && file_len <= FULL_READ_CAP_BYTES {
                raw = read_bounded_file_prefix(path, FULL_READ_CAP_BYTES)?;
            }
            if let Ok(hdr) = probe_jpeg_header_info(&raw, &budget)
                && (tier == PreviewTier::FullDecode
                    || tier
                        .max_edge()
                        .is_none_or(|edge| hdr.width.max(hdr.height) <= edge))
                && raw.len() <= 16 * 1024 * 1024
            {
                EncodedPreviewPart {
                    encoded_bytes: raw,
                    content_type: "image/jpeg",
                    width: hdr.width,
                    height: hdr.height,
                    color_space: hdr.color_space,
                    icc_profile: hdr.icc_profile,
                }
            } else {
                encode_scaled_jpeg_slice(&raw, tier, &budget)?
            }
        }
    } else if tier == PreviewTier::FullDecode {
        // FullDecode on non-JPEG: try full decode first (PNG/WebP/TIFF), then embedded JPEG for RAW.
        match decode_auto_for_tier(&raw, None, &budget) {
            Ok(part) => part,
            Err(main_err) => {
                if let Some(jpg_slice) = extract_embedded_jpeg_from_bytes(&raw, true) {
                    encode_scaled_jpeg_slice(jpg_slice, tier, &budget).map_err(|_| main_err)?
                } else {
                    return Err(main_err);
                }
            }
        }
    } else if tier == PreviewTier::EmbeddedThumb {
        if let Some(jpg_slice) = extract_embedded_jpeg_from_bytes(&raw, false)
            && let Ok(part) = try_embedded_jpeg_for_tier(jpg_slice, tier, &budget)
        {
            part
        } else {
            if file_len > raw.len() && file_len <= FULL_READ_CAP_BYTES {
                raw = read_bounded_file_prefix(path, FULL_READ_CAP_BYTES)?;
            }
            decode_auto_for_tier(&raw, tier.max_edge(), &budget)?
        }
    } else {
        // ScreenPreview1280 / HighRes2560 on non-JPEG:
        // If there's an embedded JPEG whose resolution satisfies the tier (or main decode fails, e.g. RAW),
        // prefer the scaled embedded JPEG; otherwise decode & resize the main raster image (PNG/WebP/TIFF).
        let target_edge = tier.max_edge().unwrap_or(2560);
        let embedded = extract_embedded_jpeg_from_bytes(&raw, true);
        let embedded_large_enough = embedded.is_some_and(|jpg| {
            probe_jpeg_header_info(jpg, &budget)
                .is_ok_and(|hdr| hdr.width.max(hdr.height) >= target_edge / 2)
        });
        if embedded_large_enough && let Some(jpg_slice) = embedded {
            match encode_scaled_jpeg_slice(jpg_slice, tier, &budget) {
                Ok(part) => part,
                Err(_) => decode_auto_for_tier(&raw, tier.max_edge(), &budget)?,
            }
        } else {
            match decode_auto_for_tier(&raw, tier.max_edge(), &budget) {
                Ok(part) => part,
                Err(main_err) => {
                    if let Some(jpg_slice) = embedded {
                        encode_scaled_jpeg_slice(jpg_slice, tier, &budget).map_err(|_| main_err)?
                    } else {
                        return Err(main_err);
                    }
                }
            }
        }
    };

    let digest = mudroom_io::hash_bytes(&encoded_bytes);
    let etag = format!(
        "W/\"{}-{}-{}-{}\"",
        asset_id,
        tier.query_param(),
        if from_surrogate { "s" } else { "o" },
        digest.short_hex_8()
    );

    Ok(CachedPreviewEntry {
        encoded_bytes,
        content_type,
        etag,
        width,
        height,
        from_surrogate,
        source_label,
        color_space,
        icc_profile,
    })
}

fn try_embedded_jpeg_for_tier(
    jpg_slice: &[u8],
    tier: PreviewTier,
    budget: &ResourceBudget,
) -> Result<EncodedPreviewPart, String> {
    if tier == PreviewTier::EmbeddedThumb
        && jpg_slice.len() <= 256 * 1024
        && let Ok(hdr) = probe_jpeg_header_info(jpg_slice, budget)
    {
        return Ok(EncodedPreviewPart {
            encoded_bytes: jpg_slice.to_vec(),
            content_type: "image/jpeg",
            width: hdr.width,
            height: hdr.height,
            color_space: hdr.color_space,
            icc_profile: hdr.icc_profile,
        });
    }
    encode_scaled_jpeg_slice(jpg_slice, tier, budget)
}

fn decode_auto_for_tier(
    raw: &[u8],
    max_edge: Option<u32>,
    budget: &ResourceBudget,
) -> Result<EncodedPreviewPart, String> {
    let raster_budget = raster_decode_budget(budget);
    let (_, decoded) = decode_auto(raw, &raster_budget).map_err(|e| e.to_string())?;
    let color_info = decoded.spec.color.clone();
    let cs = color_space_label(&color_info);
    let icc = color_info.icc_profile.as_deref().map(|b| b.to_vec());
    let (w, h, rgba) = decoded_image_to_rgba8(&decoded)?;
    let (sw, sh, srgba) = match max_edge {
        Some(edge) => downscale_rgba8(w, h, rgba, edge),
        None => (w, h, rgba),
    };
    let fmt = PixelFormat::new(ChannelLayout::Rgba, SampleType::U8, BitDepth::B8, false)
        .map_err(|e| e.to_string())?;
    let mut spec = ImageSpec::new(sw, sh, fmt).map_err(|e| e.to_string())?;
    spec.color = color_info;
    let png = encode_png(&spec, &srgba).map_err(|e| e.to_string())?;
    Ok(EncodedPreviewPart {
        encoded_bytes: png,
        content_type: "image/png",
        width: sw,
        height: sh,
        color_space: cs,
        icc_profile: icc,
    })
}

struct EncodedPreviewPart {
    encoded_bytes: Vec<u8>,
    content_type: &'static str,
    width: u32,
    height: u32,
    color_space: String,
    icc_profile: Option<Vec<u8>>,
}

fn pick_jpeg_scale_for_edge(src_w: u32, src_h: u32, target_edge: u32) -> JpegScale {
    let long_edge = src_w.max(src_h);
    if long_edge >= target_edge.saturating_mul(8) {
        JpegScale::Eighth
    } else if long_edge >= target_edge.saturating_mul(4) {
        JpegScale::Quarter
    } else if long_edge >= target_edge.saturating_mul(2) {
        JpegScale::Half
    } else {
        JpegScale::Full
    }
}

fn encode_scaled_jpeg_slice(
    jpg: &[u8],
    tier: PreviewTier,
    budget: &ResourceBudget,
) -> Result<EncodedPreviewPart, String> {
    let probe_budget = header_probe_budget(budget);
    let scale = match (
        tier.max_edge(),
        PreflightedBytes::check(jpg, &probe_budget)
            .ok()
            .and_then(|p| p.report().width.zip(p.report().height)),
    ) {
        (Some(edge), Some((w, h))) if w > 0 && h > 0 => pick_jpeg_scale_for_edge(w, h, edge),
        _ => JpegScale::Full,
    };
    let primary_res = decode_jpeg_scaled(
        jpg,
        JpegScaledDecodeOptions {
            scale,
            apply_orientation: true,
        },
        budget,
    );
    let decoded = match primary_res {
        Ok(img) => img,
        Err(_) if scale != JpegScale::Full => decode_jpeg_scaled(
            jpg,
            JpegScaledDecodeOptions {
                scale: JpegScale::Full,
                apply_orientation: true,
            },
            budget,
        )
        .map_err(|e| e.to_string())?,
        Err(err) => return Err(err.to_string()),
    };
    let mut color_info = decoded.spec.color.clone();
    if color_info.icc_profile.is_none()
        && let Ok(meta) = probe_container_metadata_bytes(
            jpg,
            MetadataProbeOptions {
                exif: false,
                icc: true,
                xmp: false,
            },
            budget,
        )
    {
        if let Some(p) = meta.primaries {
            color_info.primaries = p;
        }
        if color_info.cicp.is_none() {
            color_info.cicp = meta.cicp;
        }
        if let Some(icc) = meta.icc_profile {
            color_info.icc_profile = Some(Arc::from(icc));
        }
    }
    let cs = color_space_label(&color_info);
    if cs == "Display P3" {
        color_info.primaries = Primaries::DisplayP3;
        if color_info.cicp.is_none() {
            color_info.cicp = Some(Cicp::DISPLAY_P3);
        }
    }
    let icc = color_info.icc_profile.as_deref().map(|b| b.to_vec());
    let (w, h, rgba) = decoded_image_to_rgba8(&decoded)?;
    let (sw, sh, srgba) = match tier.max_edge() {
        Some(edge) => downscale_rgba8(w, h, rgba, edge),
        None => (w, h, rgba),
    };
    let fmt = PixelFormat::new(ChannelLayout::Rgba, SampleType::U8, BitDepth::B8, false)
        .map_err(|e| e.to_string())?;
    let mut spec = ImageSpec::new(sw, sh, fmt).map_err(|e| e.to_string())?;
    spec.color = color_info;
    let opts = JpegEncodeOptions {
        quality: 88,
        ..JpegEncodeOptions::default()
    };
    let mut out_jpg = encode_jpeg_with_options(&spec, &srgba, opts).map_err(|e| e.to_string())?;
    if let Some(profile) = spec.color.icc_profile.as_deref() {
        out_jpg = embed_jpeg_icc(&out_jpg, profile, budget).map_err(|e| e.to_string())?;
    }
    Ok(EncodedPreviewPart {
        encoded_bytes: out_jpg,
        content_type: "image/jpeg",
        width: sw,
        height: sh,
        color_space: cs,
        icc_profile: icc,
    })
}

fn read_tiff_embedded_jpeg_via_seek(
    path: &Path,
    header_prefix: &[u8],
    prefer_largest: bool,
) -> Option<Vec<u8>> {
    if header_prefix.len() < 8 {
        return None;
    }
    let le = match &header_prefix[0..2] {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let read_u16 = |b: &[u8]| {
        if le {
            u16::from_le_bytes([b[0], b[1]])
        } else {
            u16::from_be_bytes([b[0], b[1]])
        }
    };
    let read_u32 = |b: &[u8]| {
        if le {
            u32::from_le_bytes([b[0], b[1], b[2], b[3]])
        } else {
            u32::from_be_bytes([b[0], b[1], b[2], b[3]])
        }
    };
    let magic = read_u16(&header_prefix[2..4]);
    if !matches!(magic, 42 | 0x4F52 | 0x0055) {
        return None;
    }
    let ifd0 = read_u32(&header_prefix[4..8]) as u64;
    let mut file = File::open(path).ok()?;
    let file_len = file.metadata().ok()?.len();

    let read_at = |f: &mut File, off: u64, len: usize| -> Option<Vec<u8>> {
        if off.saturating_add(len as u64) > file_len {
            return None;
        }
        f.seek(SeekFrom::Start(off)).ok()?;
        let mut buf = vec![0u8; len];
        f.read_exact(&mut buf).ok()?;
        Some(buf)
    };

    let mut queue = VecDeque::new();
    let mut visited = BTreeSet::new();
    let mut candidates: Vec<(u64, u64)> = Vec::new();
    queue.push_back(ifd0);

    let mut visited_ifds = 0usize;
    while let Some(ifd_off) = queue.pop_front() {
        if visited_ifds >= 32 || !visited.insert(ifd_off) {
            continue;
        }
        visited_ifds += 1;
        let cnt_bytes = match read_at(&mut file, ifd_off, 2) {
            Some(b) => b,
            None => continue,
        };
        let n_entries = read_u16(&cnt_bytes) as usize;
        if n_entries == 0 || n_entries > 256 {
            continue;
        }
        let table_len = n_entries * 12 + 4;
        let table = match read_at(&mut file, ifd_off.saturating_add(2), table_len) {
            Some(b) => b,
            None => continue,
        };

        let mut jpg_off: Option<u64> = None;
        let mut jpg_len: Option<u64> = None;
        let mut strip_off: Option<u64> = None;
        let mut strip_len: Option<u64> = None;
        let mut compression: Option<u32> = None;

        for i in 0..n_entries {
            let entry = &table[i * 12..(i + 1) * 12];
            let tag = read_u16(&entry[0..2]);
            let ty = read_u16(&entry[2..4]);
            let cnt = read_u32(&entry[4..8]);
            let scalar = if cnt == 1 && matches!(ty, 3 | 4 | 13) {
                Some(if ty == 3 {
                    read_u16(&entry[8..10]) as u64
                } else {
                    read_u32(&entry[8..12]) as u64
                })
            } else {
                None
            };
            match tag {
                0x0103 => compression = scalar.map(|v| v as u32),
                0x0111 => strip_off = scalar,
                0x0117 => strip_len = scalar,
                0x0201 => jpg_off = scalar,
                0x0202 => jpg_len = scalar,
                0x014A | 0x8769 => {
                    if let Some(sub) = scalar {
                        queue.push_back(sub);
                    } else if matches!(ty, 4 | 13) && (2..=16).contains(&cnt) {
                        let arr_off = read_u32(&entry[8..12]) as u64;
                        if let Some(raw_arr) = read_at(&mut file, arr_off, cnt as usize * 4) {
                            for k in 0..cnt as usize {
                                queue.push_back(read_u32(&raw_arr[k * 4..(k + 1) * 4]) as u64);
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        let next_ifd = read_u32(&table[n_entries * 12..n_entries * 12 + 4]) as u64;
        if next_ifd > 0 {
            queue.push_back(next_ifd);
        }

        if let (Some(off), Some(len)) = (jpg_off, jpg_len)
            && (64..=16 * 1024 * 1024).contains(&len)
        {
            candidates.push((off, len));
        }
        if matches!(compression, None | Some(6 | 7))
            && let (Some(off), Some(len)) = (strip_off, strip_len)
            && (64..=16 * 1024 * 1024).contains(&len)
        {
            candidates.push((off, len));
        }
    }

    candidates.sort_by_key(|&(_, len)| len);
    if prefer_largest {
        candidates.reverse();
    }
    for (off, len) in candidates {
        if let Some(buf) = read_at(&mut file, off, len as usize)
            && buf.starts_with(&[0xFF, 0xD8, 0xFF])
            && !looks_like_lossless_sof3(&buf)
        {
            return Some(buf);
        }
    }
    None
}

fn is_mudroom_library_sqlite(path: &Path) -> bool {
    if !path.is_file() {
        return false;
    }
    if CatalogFormat::infer_from_path(path).is_ok() {
        return false;
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if ext != "sqlite" && name != "library.sqlite" {
        return false;
    }
    let mut header = [0u8; 16];
    let Ok(mut f) = File::open(path) else {
        return false;
    };
    f.read_exact(&mut header).is_ok() && &header == b"SQLite format 3\0"
}

fn probe_source_color_info(path: &Path, budget: &ResourceBudget) -> Option<ColorInfo> {
    let mut f = File::open(path).ok()?;
    let mut buf = vec![0u8; 256 * 1024];
    let n = f.read(&mut buf).ok()?;
    buf.truncate(n);
    let probed = probe_container_metadata_bytes(
        &buf,
        MetadataProbeOptions {
            exif: true,
            icc: true,
            xmp: false,
        },
        budget,
    )
    .ok()?;
    let mut color = ColorInfo::srgb();
    if let Some(prim) = probed.primaries {
        color.primaries = prim;
    }
    color.cicp = probed.cicp;
    color.icc_profile = probed.icc_profile.map(Arc::from);
    Some(color)
}

fn compute_rgba8_histogram_64(rgba: &[u8]) -> EditHistogramPayload {
    const BINS: usize = 64;
    let mut r = vec![0u32; BINS];
    let mut g = vec![0u32; BINS];
    let mut b = vec![0u32; BINS];
    let mut luma = vec![0u32; BINS];
    for px in rgba.as_chunks::<4>().0 {
        let rv = px[0] as usize;
        let gv = px[1] as usize;
        let bv = px[2] as usize;
        r[rv >> 2] += 1;
        g[gv >> 2] += 1;
        b[bv >> 2] += 1;
        let y = ((54 * rv + 183 * gv + 19 * bv) >> 8).min(255);
        luma[y >> 2] += 1;
    }
    EditHistogramPayload {
        bins: BINS,
        r,
        g,
        b,
        luma,
    }
}
