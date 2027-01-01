//! Minimal Foundation Host JSON-RPC 2.0 dispatcher (`mudroom_api::HostRpcDispatcher`)
//! backed by `LibraryStore`, `ReadThroughMediaCache` (`512px` proxy), bounded opaque handles,
//! and in-process `libimg` (`libimg_core` / `libimg_ops` / `libimg_codec`).

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use clap::{Args, ValueEnum};
use libimg_core::ResourceBudget as LibimgBudget;
use libimg_ops::cull::{CullOptions as LibimgCullOptions, compute_cull_telemetry};
use libimg_ops::{
    BorderMode, ChromaticEnvelope, LookBounds, LookProfile as LibimgLookProfile, Op as LibimgOp,
    SceneKey, SolveResult, SolveStatus, SpatialOp, TemporalSmoothOptions, TonalEnvelope,
    extract_look_profile, smooth_edit_deltas, solve_look_profile,
};
use mudroom_api::generated::{
    AcceptProposalOptions, AcceptProposalReport, AssetId as ApiAssetId, AssetSummary,
    BatchId as ApiBatchId, BurstGroup, BurstGroupOptions, CapabilityLevel, ClusterOptions,
    ConflictPolicy as ApiConflictPolicy, ConnectOptions, ContactSheetOptions, CullExposure,
    CullFlag, CullOptions, CullSharpness, CullTelemetry, DagDocument, DagRunResult,
    EditDelta as ApiEditDelta, EditPatch as ApiEditPatch, HeadroomBounds, HostRpcDispatcher,
    HostRpcError, HostRpcErrorCode, HostTransport, ImageHandle, LookDeltaResult,
    LookExtractOptions, LookProfile as ApiLookProfile, OverrideAction, ProposalDiff,
    ProposalDiffItem, ProposalId as ApiProposalId, ProposalListFilter,
    ProposalStatus as ApiProposalStatus, ProposalSummary, ProxyOptions, QueryOptions,
    ResourceBudget as ApiResourceBudget, SessionInfo, SheetHandle, SmoothDeltasOptions,
    SolveLookOptions, StageProposalInput, StagedOp, TimeLocationCluster, UndoBatchReport,
    WorkspaceDocRecord, dispatch_host_rpc,
};
use mudroom_catalog::edit::{
    DecodedLinearFrame, ExportImageFormat, decode_bytes_to_linear, decode_path_to_linear,
    encode_linear_frame, render_contact_sheet_png, resolve_local_asset_path,
};
use mudroom_catalog::proposal::{
    ProposalConflictOverride, ProposalSource, ProposalStatus as CatProposalStatus, ProposedOp,
    StagedProposal, TargetRegisterKey,
};
use mudroom_catalog::{
    ActorId, Asset, BatchId, CatalogError, CatalogPredicateQuery, CatalogState, CollectionId,
    CollectionRole, ColorLabel, ConflictPolicy, Flag, LibraryStore, Rating, SearchSort,
    SmartPredicate, TagKey, TagPath, TagProvenance, TagValue, Variant, VariantId, VariantRef,
    hash_blake3_hex, resolve_library_path, search_catalog_state_with_predicate,
};
use mudroom_core::{
    AssetId, CacheTier, MudroomConfig, WorkspaceDoc, parse_query, parse_timestamp_utc_ms,
};

use crate::config::load_cfg;

const MAX_IMAGE_HANDLES: usize = 256;
const MAX_IMAGE_BYTES: usize = 128 * 1024 * 1024;
const MAX_SHEET_HANDLES: usize = 64;
const MAX_LOOK_PROFILES: usize = 256;
const MAX_DAG_NODES: usize = 64;
const DEFAULT_PROXY_MAX_EDGE: u32 = 512;
const MAX_PROXY_EDGE: u32 = 16_384;
const MAX_CONTACT_CELL_PX: u32 = 4096;
const DEFAULT_CACHE_MAX_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const DEFAULT_QUERY_LIMIT: usize = 500;

static NEXT_SESSION_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
pub(crate) enum CapabilityArg {
    ReadOnly,
    #[default]
    StageOnly,
    CommitWithUndo,
}

impl From<CapabilityArg> for CapabilityLevel {
    fn from(v: CapabilityArg) -> Self {
        match v {
            CapabilityArg::ReadOnly => Self::ReadOnly,
            CapabilityArg::StageOnly => Self::StageOnly,
            CapabilityArg::CommitWithUndo => Self::CommitWithUndo,
        }
    }
}

#[derive(Args, Clone)]
pub(crate) struct RpcArgs {
    /// Target SQLite Library (.sqlite/.db) (defaults to local SQLite Library).
    #[arg(
        long = "library",
        visible_alias = "lib",
        alias = "catalog",
        value_name = "PATH"
    )]
    pub library: Option<PathBuf>,
    /// Initial session capability grant (default: stage-only).
    #[arg(long, value_enum, default_value = "stage-only")]
    pub capability: CapabilityArg,
}

pub(crate) fn cmd_rpc(args: RpcArgs, _json: bool) -> Result<()> {
    let cfg = load_cfg(&crate::config::ConfigArgs::default())?.config;
    let lib_path = args
        .library
        .or_else(|| Some(resolve_library_path(None, Some(&cfg))));
    let dispatcher = MudHostDispatcher::new(lib_path, cfg, args.capability.into());

    let stdin = std::io::stdin();
    let stdout = std::io::stdout();
    let mut out = std::io::BufWriter::new(stdout.lock());
    for line_res in stdin.lock().lines() {
        let line = line_res.context("read JSON-RPC request from stdin")?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let resp = handle_json_rpc_bytes(&dispatcher, trimmed.as_bytes());
        if let Some(resp_val) = resp {
            serde_json::to_writer(&mut out, &resp_val)?;
            out.write_all(b"\n")?;
            out.flush()?;
        }
    }
    Ok(())
}

/// Callback invoked when host RPC mutates proposals/catalog so Web UI SSE clients stay live.
pub(crate) type RpcEventCallback = Arc<dyn Fn(&str, serde_json::Value) + Send + Sync>;

#[derive(Clone)]
struct CachedImageEntry {
    asset_id: Option<AssetId>,
    frame: Arc<DecodedLinearFrame>,
    byte_len: usize,
}

#[derive(Default)]
struct HandleRegistry {
    next_seq: u64,
    images: HashMap<String, CachedImageEntry>,
    image_order: VecDeque<String>,
    total_image_bytes: usize,
    sheets: HashMap<String, Vec<u8>>,
    sheet_order: VecDeque<String>,
    profiles: HashMap<String, LibimgLookProfile>,
    profile_order: VecDeque<String>,
}

impl HandleRegistry {
    fn insert_image(&mut self, asset_id: Option<AssetId>, frame: DecodedLinearFrame) -> String {
        self.next_seq = self.next_seq.saturating_add(1);
        let id = format!("img_{:06}", self.next_seq);
        let byte_len = frame
            .rgba_f32
            .len()
            .saturating_mul(std::mem::size_of::<[f32; 4]>());
        while self.image_order.len() >= MAX_IMAGE_HANDLES
            || (self.total_image_bytes.saturating_add(byte_len) > MAX_IMAGE_BYTES
                && !self.image_order.is_empty())
        {
            if let Some(old) = self.image_order.pop_front()
                && let Some(evicted) = self.images.remove(&old)
            {
                self.total_image_bytes = self.total_image_bytes.saturating_sub(evicted.byte_len);
            }
        }
        self.total_image_bytes = self.total_image_bytes.saturating_add(byte_len);
        self.images.insert(
            id.clone(),
            CachedImageEntry {
                asset_id,
                frame: Arc::new(frame),
                byte_len,
            },
        );
        self.image_order.push_back(id.clone());
        id
    }

    fn get_image(&self, id: &str) -> Option<CachedImageEntry> {
        self.images.get(id).cloned()
    }

    fn get_sheet(&self, id: &str) -> Option<Vec<u8>> {
        self.sheets.get(id).cloned()
    }

    fn insert_sheet(&mut self, png_bytes: Vec<u8>) -> String {
        self.next_seq = self.next_seq.saturating_add(1);
        let id = format!("sheet_{:06}", self.next_seq);
        while self.sheet_order.len() >= MAX_SHEET_HANDLES {
            if let Some(old) = self.sheet_order.pop_front() {
                self.sheets.remove(&old);
            }
        }
        self.sheets.insert(id.clone(), png_bytes);
        self.sheet_order.push_back(id.clone());
        id
    }

    fn insert_profile(&mut self, profile: LibimgLookProfile) -> String {
        self.next_seq = self.next_seq.saturating_add(1);
        let id = format!("look_{:06}", self.next_seq);
        while self.profile_order.len() >= MAX_LOOK_PROFILES {
            if let Some(old) = self.profile_order.pop_front() {
                self.profiles.remove(&old);
            }
        }
        self.profiles.insert(id.clone(), profile);
        self.profile_order.push_back(id.clone());
        id
    }

    fn get_profile(&self, id: &str) -> Option<LibimgLookProfile> {
        self.profiles.get(id).copied()
    }

    fn release(&mut self, id: &str) -> bool {
        let mut removed = false;
        if let Some(evicted) = self.images.remove(id) {
            self.total_image_bytes = self.total_image_bytes.saturating_sub(evicted.byte_len);
            self.image_order.retain(|k| k != id);
            removed = true;
        }
        if self.sheets.remove(id).is_some() {
            self.sheet_order.retain(|k| k != id);
            removed = true;
        }
        removed
    }
}

const fn cap_rank(tier: CapabilityLevel) -> u8 {
    match tier {
        CapabilityLevel::ReadOnly => 0,
        CapabilityLevel::StageOnly => 1,
        CapabilityLevel::CommitWithUndo => 2,
    }
}

pub(crate) struct MudHostDispatcher {
    session_id: String,
    default_library_path: Mutex<Option<PathBuf>>,
    config: Mutex<MudroomConfig>,
    max_capability: CapabilityLevel,
    capability: Mutex<CapabilityLevel>,
    active_library: Mutex<Option<(PathBuf, LibraryStore)>>,
    handles: Mutex<HandleRegistry>,
    event_cb: Option<RpcEventCallback>,
}

impl MudHostDispatcher {
    pub(crate) fn new(
        default_library_path: Option<PathBuf>,
        config: MudroomConfig,
        capability: CapabilityLevel,
    ) -> Self {
        let seq = NEXT_SESSION_SEQ.fetch_add(1, Ordering::Relaxed);
        Self {
            session_id: format!("sess_{seq:04}"),
            default_library_path: Mutex::new(default_library_path),
            config: Mutex::new(config),
            max_capability: capability,
            capability: Mutex::new(capability),
            active_library: Mutex::new(None),
            handles: Mutex::new(HandleRegistry::default()),
            event_cb: None,
        }
    }

    pub(crate) fn with_event_callback(mut self, cb: RpcEventCallback) -> Self {
        self.event_cb = Some(cb);
        self
    }

    pub(crate) fn event_callback_clone(&self) -> Option<RpcEventCallback> {
        self.event_cb.clone()
    }

    pub(crate) fn config_snapshot(&self) -> MudroomConfig {
        self.config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Resolves a `SheetHandle` (`sheet_*`, PNG `<= 2 MiB`) or `ImageHandle` (`img_*`,
    /// JPEG `<= 256 KiB` / `max_edge <= 1024`) from `HandleRegistry` into `(mime_type, bytes)`.
    pub(crate) fn resolve_media(
        &self,
        handle_id: &str,
    ) -> std::result::Result<(String, Vec<u8>), mudroom_ai::AskError> {
        let id = handle_id.trim();
        if id.is_empty() {
            return Err(mudroom_ai::AskError::InvalidArgument(
                "media handle must not be empty".to_string(),
            ));
        }

        let (sheet_opt, image_opt) = {
            let reg = self
                .handles
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (reg.get_sheet(id), reg.get_image(id))
        };

        if let Some(png) = sheet_opt {
            if png.len() > mudroom_ai::MAX_MEDIA_SHEET_BYTES {
                return Err(mudroom_ai::AskError::BudgetExceeded(format!(
                    "sheet handle '{id}' ({} B) exceeds {} B ceiling",
                    png.len(),
                    mudroom_ai::MAX_MEDIA_SHEET_BYTES
                )));
            }
            return Ok(("image/png".to_string(), png));
        }

        let Some(entry) = image_opt else {
            return Err(mudroom_ai::AskError::InvalidArgument(format!(
                "media handle '{id}' not found"
            )));
        };

        let budget = to_libimg_budget(None)
            .map_err(|e| mudroom_ai::AskError::BackendError(e.to_string()))?;
        let base_frame: std::borrow::Cow<'_, DecodedLinearFrame> =
            if entry.frame.width.max(entry.frame.height) > 1024 {
                std::borrow::Cow::Owned(
                    resize_frame_to_max_edge((*entry.frame).clone(), 1024, &budget)
                        .map_err(|e| mudroom_ai::AskError::BackendError(e.to_string()))?,
                )
            } else {
                std::borrow::Cow::Borrowed(entry.frame.as_ref())
            };

        for (edge_limit, quality) in [
            (1024_u32, 88_u8),
            (1024, 72),
            (1024, 56),
            (768, 68),
            (512, 52),
        ] {
            let frame_candidate: std::borrow::Cow<'_, DecodedLinearFrame> =
                if base_frame.width.max(base_frame.height) > edge_limit {
                    std::borrow::Cow::Owned(
                        resize_frame_to_max_edge(base_frame.as_ref().clone(), edge_limit, &budget)
                            .map_err(|e| mudroom_ai::AskError::BackendError(e.to_string()))?,
                    )
                } else {
                    std::borrow::Cow::Borrowed(base_frame.as_ref())
                };
            let jpeg = encode_linear_frame(
                frame_candidate.as_ref(),
                ExportImageFormat::Jpeg { quality },
                libimg_core::MetadataPolicy::StripAllExceptColor,
                None,
                &budget,
            )
            .map_err(|e| mudroom_ai::AskError::BackendError(e.to_string()))?;
            if jpeg.len() <= mudroom_ai::MAX_MEDIA_IMAGE_BYTES {
                return Ok(("image/jpeg".to_string(), jpeg));
            }
        }

        Err(mudroom_ai::AskError::BudgetExceeded(format!(
            "image handle '{id}' JPEG exceeds {} B ceiling even after downscale",
            mudroom_ai::MAX_MEDIA_IMAGE_BYTES
        )))
    }

    pub(crate) fn set_default_library_path(&self, path: Option<PathBuf>) {
        let mut def_guard = self
            .default_library_path
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *def_guard == path {
            return;
        }
        *def_guard = path;
        drop(def_guard);
        *self
            .active_library
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }

    fn emit_event(&self, kind: &str, payload: serde_json::Value) {
        if let Some(ref cb) = self.event_cb {
            cb(kind, payload);
        }
    }

    fn current_capability(&self) -> CapabilityLevel {
        *self
            .capability
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn require_stage_capability(&self, op: &str) -> Result<(), HostRpcError> {
        match self.current_capability() {
            CapabilityLevel::ReadOnly => Err(HostRpcError::new(
                HostRpcErrorCode::CapabilityDenied,
                format!("capability 'read_only' does not permit '{op}'"),
            )),
            CapabilityLevel::StageOnly | CapabilityLevel::CommitWithUndo => Ok(()),
        }
    }

    fn require_commit_capability(&self, op: &str) -> Result<(), HostRpcError> {
        match self.current_capability() {
            CapabilityLevel::CommitWithUndo => Ok(()),
            cap => Err(HostRpcError::new(
                HostRpcErrorCode::CapabilityDenied,
                format!(
                    "capability '{}' does not permit '{op}' (requires 'commit_with_undo')",
                    capability_str(cap)
                ),
            )),
        }
    }

    fn open_library(&self) -> Result<(PathBuf, LibraryStore), HostRpcError> {
        {
            let guard = self
                .active_library
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some((ref p, ref lib)) = *guard {
                return Ok((p.clone(), lib.clone()));
            }
        }
        let target = {
            let explicit = self
                .default_library_path
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone();
            match explicit {
                Some(p) => p,
                None => {
                    let cfg = self
                        .config
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .clone();
                    resolve_library_path(None, Some(&cfg))
                }
            }
        };
        let target = if target.is_dir() {
            target.join("library.sqlite")
        } else {
            target
        };
        if !target.is_file() {
            return Err(HostRpcError::new(
                HostRpcErrorCode::NotFound,
                format!("library '{}' not found", target.display()),
            ));
        }
        let lib = LibraryStore::open_existing(&target).map_err(map_catalog_err)?;
        *self
            .active_library
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some((target.clone(), lib.clone()));
        Ok((target, lib))
    }

    fn load_proxy_frame(
        &self,
        lib_path: &Path,
        lib: &LibraryStore,
        state: &CatalogState,
        asset_id_raw: &str,
        max_edge: u32,
        budget: &LibimgBudget,
    ) -> Result<(AssetId, DecodedLinearFrame), HostRpcError> {
        if asset_id_raw.trim().is_empty() {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "asset_id must not be empty",
            ));
        }
        let asset = resolve_asset(state, asset_id_raw)?;
        let aid = asset.id;

        let cfg = self
            .config
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        let cache_dir = lib_path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("cache");
        let max_bytes = cfg
            .library
            .read_through_cache_max_bytes
            .unwrap_or(DEFAULT_CACHE_MAX_BYTES);
        let cache = lib
            .read_through_cache(&cache_dir, max_bytes)
            .map_err(map_catalog_err)?;

        let use_512_cache = max_edge == DEFAULT_PROXY_MAX_EDGE;
        if use_512_cache
            && let Ok(Some((cached_path, _))) = cache.get(aid, CacheTier::SmartProxy512)
            && let Ok(bytes) = std::fs::read(&cached_path)
            && let Ok(frame) = decode_bytes_to_linear(&bytes, Some("jpg"), budget, true)
        {
            return Ok((aid, frame));
        }

        let source_path = resolve_asset_path_with_library(lib, state, &asset, lib_path, &cfg)
            .ok_or_else(|| {
                HostRpcError::new(
                    HostRpcErrorCode::NotFound,
                    format!("asset '{}' has no locally reachable media file", aid),
                )
            })?;

        let mut frame =
            decode_path_to_linear(&source_path, budget, true).map_err(map_catalog_err)?;
        frame = resize_frame_to_max_edge(frame, max_edge, budget)?;

        if use_512_cache
            && let Ok(jpeg_bytes) = encode_linear_frame(
                &frame,
                ExportImageFormat::Jpeg { quality: 88 },
                libimg_core::MetadataPolicy::StripAllExceptColor,
                None,
                budget,
            )
        {
            let _ = cache.put_bytes(aid, CacheTier::SmartProxy512, &jpeg_bytes, false);
        }
        Ok((aid, frame))
    }
}

fn capability_str(cap: CapabilityLevel) -> &'static str {
    match cap {
        CapabilityLevel::ReadOnly => "read_only",
        CapabilityLevel::StageOnly => "stage_only",
        CapabilityLevel::CommitWithUndo => "commit_with_undo",
    }
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

pub(crate) fn map_catalog_err(err: CatalogError) -> HostRpcError {
    match err {
        CatalogError::NotFound(m) => HostRpcError::new(HostRpcErrorCode::NotFound, m),
        CatalogError::Conflict(m) => HostRpcError::new(HostRpcErrorCode::Conflict, m),
        CatalogError::CycleDetected { .. } => {
            HostRpcError::new(HostRpcErrorCode::Conflict, err.to_string())
        }
        CatalogError::InvalidField { field, detail } => HostRpcError::new(
            HostRpcErrorCode::InvalidArgument,
            format!("{field}: {detail}"),
        ),
        other => HostRpcError::new(HostRpcErrorCode::InternalError, other.to_string()),
    }
}

fn to_libimg_budget(budget: Option<&ApiResourceBudget>) -> Result<LibimgBudget, HostRpcError> {
    let mut out = LibimgBudget {
        max_pixels: 100_000_000,
        ..LibimgBudget::default()
    };
    if let Some(b) = budget {
        if let Some(mb) = b.max_bytes {
            if mb < 64 {
                return Err(HostRpcError::new(
                    HostRpcErrorCode::BudgetExceeded,
                    "max_bytes budget is below minimum required allocation",
                ));
            }
            out.max_live_bytes = mb;
        }
        if let Some(mp) = b.max_pixels {
            if mp < 4 {
                return Err(HostRpcError::new(
                    HostRpcErrorCode::BudgetExceeded,
                    "max_pixels budget is below minimum required allocation",
                ));
            }
            out.max_pixels = mp;
        }
        if let Some(mw) = b.max_wall_ms
            && mw < 2
        {
            return Err(HostRpcError::new(
                HostRpcErrorCode::BudgetExceeded,
                "max_wall_ms budget is below minimum required allocation",
            ));
        }
    }
    Ok(out)
}

fn check_frame_budget(
    frame: &DecodedLinearFrame,
    budget: Option<&ApiResourceBudget>,
) -> Result<(), HostRpcError> {
    let px = u64::from(frame.width) * u64::from(frame.height);
    let bytes = px.saturating_mul(16);
    if let Some(b) = budget {
        if let Some(mp) = b.max_pixels
            && px > mp
        {
            return Err(HostRpcError::new(
                HostRpcErrorCode::BudgetExceeded,
                format!("frame pixels ({px}) exceeds max_pixels ({mp})"),
            ));
        }
        if let Some(mb) = b.max_bytes
            && bytes > mb
        {
            return Err(HostRpcError::new(
                HostRpcErrorCode::BudgetExceeded,
                format!("frame buffer bytes ({bytes}) exceeds max_bytes ({mb})"),
            ));
        }
        if let Some(mw) = b.max_wall_ms
            && mw < 2
        {
            return Err(HostRpcError::new(
                HostRpcErrorCode::BudgetExceeded,
                "max_wall_ms budget is below minimum required wall time",
            ));
        }
    }
    Ok(())
}

fn resize_frame_to_max_edge(
    frame: DecodedLinearFrame,
    max_edge: u32,
    _budget: &LibimgBudget,
) -> Result<DecodedLinearFrame, HostRpcError> {
    let longest = frame.width.max(frame.height);
    if longest <= max_edge || longest == 0 {
        return Ok(frame);
    }
    let scale = f64::from(max_edge) / f64::from(longest);
    let dst_w = ((f64::from(frame.width) * scale).round() as u32).max(1);
    let dst_h = ((f64::from(frame.height) * scale).round() as u32).max(1);
    let op = SpatialOp::BilinearResize {
        dst_width: dst_w,
        dst_height: dst_h,
        border: BorderMode::Clamp,
    };
    let (out_w, out_h, dst) = op
        .apply_rgba_f32(frame.width, frame.height, &frame.rgba_f32)
        .map_err(|e| HostRpcError::new(HostRpcErrorCode::BudgetExceeded, e.to_string()))?;
    DecodedLinearFrame::new(out_w, out_h, dst)
        .map(|mut f| {
            f.orientation = frame.orientation;
            f.exif = frame.exif;
            f
        })
        .map_err(map_catalog_err)
}

fn resolve_asset(state: &CatalogState, raw_id: &str) -> Result<Asset, HostRpcError> {
    let trimmed = raw_id.trim();
    if trimmed.is_empty() {
        return Err(HostRpcError::new(
            HostRpcErrorCode::InvalidArgument,
            "asset_id must not be empty",
        ));
    }
    if let Ok(aid) = AssetId::from_hex(trimmed) {
        let canon = state.resolve_alias_id(aid);
        if let Some(a) = state.get_asset(canon) {
            return Ok(a);
        }
    }
    let lower = trimmed.to_ascii_lowercase();
    let matches: Vec<Asset> = state
        .active_assets()
        .into_iter()
        .filter(|a| a.id.to_hex().starts_with(&lower))
        .collect();
    match matches.len() {
        1 => Ok(matches.into_iter().next().expect("single asset")),
        0 => Err(HostRpcError::new(
            HostRpcErrorCode::NotFound,
            format!("asset '{trimmed}' not found"),
        )),
        n => Err(HostRpcError::new(
            HostRpcErrorCode::InvalidArgument,
            format!("ambiguous asset_id prefix '{trimmed}' matched {n} assets"),
        )),
    }
}

fn resolve_asset_path_with_library(
    lib: &LibraryStore,
    state: &CatalogState,
    asset: &Asset,
    lib_path: &Path,
    cfg: &MudroomConfig,
) -> Option<PathBuf> {
    let mut search_roots = Vec::new();
    if let Some(parent) = lib_path.parent() {
        search_roots.push(parent.to_path_buf());
    }
    if let Ok(recs) = lib.list_locations() {
        for rec in recs {
            let uri_str = cfg
                .library
                .location_aliases
                .get(&rec.id)
                .map(String::as_str)
                .unwrap_or(&rec.redacted_uri);
            if let Some(p) = uri_str.strip_prefix("file://") {
                let base = PathBuf::from(p);
                for loc in &asset.locations {
                    if loc.endpoint_uri.as_str() == rec.redacted_uri {
                        let cand = base.join(loc.rel_path.as_str());
                        if cand.is_file() {
                            return Some(cand);
                        }
                    }
                }
                search_roots.push(base);
            }
        }
    }
    if let Some(canon) = state.get_asset(asset.id)
        && let Some(p) = resolve_local_asset_path(&canon, &search_roots)
    {
        return Some(p);
    }
    resolve_local_asset_path(asset, &search_roots)
}

fn asset_to_summary(asset: &Asset) -> AssetSummary {
    let filename = asset
        .fingerprint
        .original_filename
        .clone()
        .or_else(|| {
            asset
                .locations
                .first()
                .and_then(|l| l.rel_path.as_str().rsplit('/').next().map(str::to_owned))
        })
        .unwrap_or_else(|| asset.id.short_hex_8());
    let capture_time_ms = asset
        .fingerprint
        .capture_time_utc
        .or_else(|| {
            asset
                .metadata
                .capture_time
                .as_deref()
                .and_then(parse_timestamp_utc_ms)
        })
        .unwrap_or(0);
    let rating = u32::try_from(asset.metadata.rating.as_i8().max(0)).unwrap_or(0);
    let flag = match asset.metadata.flag {
        Flag::Pick => CullFlag::Pick,
        Flag::Reject => CullFlag::Reject,
        Flag::None => CullFlag::None,
    };
    AssetSummary {
        id: ApiAssetId::from(asset.id.to_hex()),
        filename,
        capture_time_ms,
        pixel_width: asset.fingerprint.pixel_width.unwrap_or(0),
        pixel_height: asset.fingerprint.pixel_height.unwrap_or(0),
        rating,
        flag,
    }
}

fn map_libimg_cull_to_api(t: &libimg_ops::cull::CullTelemetry) -> CullTelemetry {
    CullTelemetry {
        sharpness: CullSharpness {
            global_laplacian_var: f64::from(t.sharpness.global_laplacian_var),
            center_laplacian_var: f64::from(t.sharpness.center_laplacian_var),
        },
        exposure: CullExposure {
            clipped_highlight_any_pct: f64::from(t.exposure.clipped_highlight_any_pct),
            crushed_shadow_pct: f64::from(t.exposure.crushed_shadow_any_pct),
            mean_luma: f64::from(t.exposure.mean_luma),
        },
        phash_hex: format!("{:016x}", t.phash),
        dhash_hex: format!("{:016x}", t.dhash),
    }
}

fn map_libimg_look_to_api(profile_id: String, p: &LibimgLookProfile) -> ApiLookProfile {
    let mean_luma = f64::from(p.tonal.percentiles[4]);
    let slope = f64::from(p.tonal.midtone_slope).max(0.01);
    let warmth_bias = f64::from(p.chromatic.neutral_ab[1]);
    let saturation_mean = f64::from(p.chromatic.global_chroma_mean);
    ApiLookProfile {
        profile_id,
        mean_luma,
        contrast_ratio: slope,
        warmth_bias,
        saturation_mean,
    }
}

fn synthesize_libimg_look(p: &ApiLookProfile) -> Result<LibimgLookProfile, HostRpcError> {
    if p.profile_id.trim().is_empty() {
        return Err(HostRpcError::new(
            HostRpcErrorCode::InvalidArgument,
            "target_profile.profile_id must not be empty",
        ));
    }
    if !p.mean_luma.is_finite()
        || !p.contrast_ratio.is_finite()
        || p.contrast_ratio <= 0.0
        || !p.warmth_bias.is_finite()
        || !p.saturation_mean.is_finite()
        || p.saturation_mean < 0.0
    {
        return Err(HostRpcError::new(
            HostRpcErrorCode::InvalidArgument,
            "invalid LookProfile numeric metrics",
        ));
    }
    let p50 = (p.mean_luma as f32).clamp(0.05, 0.95);
    let half_iqr = ((p.contrast_ratio as f32) * 0.25).clamp(0.02, 0.45);
    let p25 = (p50 - half_iqr).clamp(0.01, p50);
    let p75 = (p50 + half_iqr).clamp(p50, 0.99);
    let p10 = (p25 - half_iqr * 0.6).clamp(0.005, p25);
    let p90 = (p75 + half_iqr * 0.6).clamp(p75, 0.995);
    let p5 = (p10 * 0.7).clamp(0.002, p10);
    let p95 = (p90 + (1.0 - p90) * 0.4).clamp(p90, 0.998);
    let p1 = (p5 * 0.5).clamp(0.001, p5);
    let p99 = (p95 + (1.0 - p95) * 0.5).clamp(p95, 0.999);
    let percentiles = [p1, p5, p10, p25, p50, p75, p90, p95, p99];
    let scene_key = if p50 < 0.35 {
        SceneKey::LowKey
    } else if p50 > 0.72 {
        SceneKey::HighKey
    } else {
        SceneKey::Neutral
    };
    let c = (p.saturation_mean as f32).clamp(0.0, 0.4);
    let prof = LibimgLookProfile {
        version: libimg_ops::look::LOOK_PROFILE_VERSION,
        tonal: TonalEnvelope {
            percentiles,
            midtone_slope: (p75 - p25) / 0.5,
            black_point: p1,
            shadow_headroom: p10 - p1,
            highlight_headroom: (1.0 - p95).max(0.0),
            scene_key,
        },
        chromatic: ChromaticEnvelope {
            neutral_ab: [0.0, (p.warmth_bias as f32).clamp(-0.3, 0.3)],
            global_chroma_mean: c,
            global_chroma_p90: (c * 1.6).min(0.5),
            shadow_chroma: c * 0.85,
            midtone_chroma: c,
            highlight_chroma: c * 0.7,
            hue_sector_chroma: [c; 8],
            skin_corridor: None,
        },
        bounds: LookBounds::default(),
        scene_key_weight: 0.0,
        creative_lut: None,
    };
    prof.validate()
        .map_err(|e| HostRpcError::new(HostRpcErrorCode::InvalidArgument, e.to_string()))?;
    Ok(prof)
}

fn api_delta_to_mudroom_delta(
    d: &ApiEditDelta,
) -> Result<mudroom_catalog::EditDelta, HostRpcError> {
    let extra = match d.params {
        Some(ref v) if !v.is_null() => serde_json::from_value(v.clone()).map_err(|e| {
            HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                format!("invalid EditDelta params: {e}"),
            )
        })?,
        _ => BTreeMap::new(),
    };
    Ok(mudroom_catalog::EditDelta {
        ev_delta: d.exposure_ev,
        contrast: d.contrast.map(|v| (v / 0.5 * 100.0).clamp(-100.0, 100.0)),
        highlights: d
            .highlights
            .map(|v| (v / 0.25 * 100.0).clamp(-100.0, 100.0)),
        shadows: d.shadows.map(|v| (v / 0.25 * 100.0).clamp(-100.0, 100.0)),
        wb_temp_k: d.temperature_k,
        wb_tint: d.tint,
        saturation: d.saturation.map(|v| (v * 100.0).clamp(-100.0, 100.0)),
        extra,
        ..mudroom_catalog::EditDelta::default()
    })
}

fn api_delta_to_libimg_solve(d: &ApiEditDelta) -> SolveResult {
    let mut ld = libimg_ops::EditDelta::identity();
    if let Some(v) = d.exposure_ev {
        ld.ev_delta = v as f32;
    }
    if let Some(v) = d.contrast {
        ld.contrast_delta = v as f32;
    }
    if let Some(v) = d.highlights {
        ld.highlight_protect = (-v) as f32;
    }
    if let Some(v) = d.shadows {
        ld.shadow_lift = v as f32;
    }
    if let Some(v) = d.temperature_k {
        ld.wb_temp_delta = (v - 5500.0) as f32;
    }
    if let Some(v) = d.tint {
        ld.wb_tint_delta = v as f32;
    }
    if let Some(v) = d.saturation {
        ld.chroma_scale = (1.0 + v).max(0.0) as f32;
    }
    SolveResult {
        delta: ld,
        residual_l: 0.0,
        residual_c: 0.0,
        wb_confidence: 1.0,
        clipped_hl_pct: 0.0,
        status: SolveStatus::Matched,
        reasons: Vec::new(),
    }
}

fn libimg_delta_to_api(ld: &libimg_ops::EditDelta) -> ApiEditDelta {
    ApiEditDelta {
        exposure_ev: Some(f64::from(ld.ev_delta)),
        contrast: Some(f64::from(ld.contrast_delta)),
        highlights: Some(f64::from(-ld.highlight_protect)),
        shadows: Some(f64::from(ld.shadow_lift)),
        temperature_k: Some(5500.0 + f64::from(ld.wb_temp_delta)),
        tint: Some(f64::from(ld.wb_tint_delta)),
        saturation: Some(f64::from(ld.chroma_scale) - 1.0),
        params: None,
    }
}

fn haversine_km(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    const R_KM: f64 = 6371.0;
    let dlat = (lat2 - lat1).to_radians();
    let dlon = (lon2 - lon1).to_radians();
    let a = (dlat / 2.0).sin().powi(2)
        + lat1.to_radians().cos() * lat2.to_radians().cos() * (dlon / 2.0).sin().powi(2);
    let c = 2.0 * a.sqrt().atan2((1.0 - a).sqrt());
    R_KM * c
}

fn parse_hex_u64(hex: &str) -> Result<u64, HostRpcError> {
    u64::from_str_radix(hex.trim(), 16).map_err(|_| {
        HostRpcError::new(
            HostRpcErrorCode::InvalidArgument,
            format!("invalid 64-bit hex hash '{hex}'"),
        )
    })
}

fn map_proposal_status_to_api(st: &CatProposalStatus) -> ApiProposalStatus {
    match st {
        CatProposalStatus::Staged => ApiProposalStatus::Staged,
        CatProposalStatus::Applied { .. } => ApiProposalStatus::Applied,
        CatProposalStatus::Discarded { .. } => ApiProposalStatus::Discarded,
        CatProposalStatus::Reverted { .. } => ApiProposalStatus::Reverted,
    }
}

pub(crate) fn proposal_summary_from_staged(p: &StagedProposal) -> ProposalSummary {
    ProposalSummary {
        proposal_id: ApiProposalId::from(p.proposal_id.as_str()),
        title: p.title.clone(),
        status: map_proposal_status_to_api(&p.status),
        op_count: u32::try_from(p.ops.len()).unwrap_or(u32::MAX),
        created_at_ms: p.created_wall_ms,
    }
}

fn extract_asset_id_from_register_key(key: &TargetRegisterKey) -> Option<ApiAssetId> {
    match key {
        TargetRegisterKey::AssetRating { asset_id }
        | TargetRegisterKey::AssetFlag { asset_id }
        | TargetRegisterKey::AssetColorLabel { asset_id }
        | TargetRegisterKey::AssetTitle { asset_id }
        | TargetRegisterKey::AssetDescription { asset_id }
        | TargetRegisterKey::AssetTypedTag { asset_id, .. }
        | TargetRegisterKey::AssetTag { asset_id, .. }
        | TargetRegisterKey::AssetVariant { asset_id, .. } => {
            Some(ApiAssetId::from(asset_id.to_hex()))
        }
        TargetRegisterKey::Collection { .. }
        | TargetRegisterKey::CollectionItem { .. }
        | TargetRegisterKey::WorkspaceDoc { .. } => None,
    }
}

/// Converts a `mudroom_api::StagedOp` (shorthand scalar or full object) into a `ProposedOp`.
pub(crate) fn parse_staged_op(op: &StagedOp) -> Result<ProposedOp, HostRpcError> {
    let kind = op.op_kind.trim().to_ascii_lowercase();
    let parse_asset = || -> Result<AssetId, HostRpcError> {
        let raw = op
            .asset_id
            .as_ref()
            .map(AsRef::as_ref)
            .or_else(|| op.value.get("asset_id").and_then(serde_json::Value::as_str))
            .ok_or_else(|| {
                HostRpcError::new(
                    HostRpcErrorCode::InvalidArgument,
                    format!("op '{kind}' requires asset_id"),
                )
            })?;
        AssetId::from_hex(raw.trim()).map_err(|e| {
            HostRpcError::new(HostRpcErrorCode::InvalidArgument, format!("asset_id: {e}"))
        })
    };

    if op.value.get("op").is_some()
        && let Ok(parsed) = serde_json::from_value::<ProposedOp>(op.value.clone())
    {
        return Ok(parsed);
    }

    match kind.as_str() {
        "set_rating" => {
            let asset_id = parse_asset()?;
            let raw_r = op
                .value
                .get("rating")
                .unwrap_or(&op.value)
                .as_i64()
                .ok_or_else(|| {
                    HostRpcError::new(
                        HostRpcErrorCode::InvalidArgument,
                        "set_rating requires integer rating in -1..=5",
                    )
                })?;
            let r_i8 = i8::try_from(raw_r).map_err(|_| {
                HostRpcError::new(HostRpcErrorCode::InvalidArgument, "rating out of i8 range")
            })?;
            let rating = Rating::new(r_i8).map_err(map_catalog_err)?;
            Ok(ProposedOp::SetRating { asset_id, rating })
        }
        "set_flag" => {
            let asset_id = parse_asset()?;
            let raw_f = op
                .value
                .get("flag")
                .unwrap_or(&op.value)
                .as_str()
                .ok_or_else(|| {
                    HostRpcError::new(
                        HostRpcErrorCode::InvalidArgument,
                        "set_flag requires string flag (pick|reject|unflagged|none)",
                    )
                })?;
            let flag = match raw_f.trim().to_ascii_lowercase().as_str() {
                "pick" => Flag::Pick,
                "reject" => Flag::Reject,
                "unflagged" | "none" => Flag::None,
                other => {
                    return Err(HostRpcError::new(
                        HostRpcErrorCode::InvalidArgument,
                        format!("unknown flag '{other}'"),
                    ));
                }
            };
            Ok(ProposedOp::SetFlag { asset_id, flag })
        }
        "set_color_label" => {
            let asset_id = parse_asset()?;
            let val = op.value.get("label").unwrap_or(&op.value);
            let label = if val.is_null() {
                None
            } else {
                let s = val.as_str().ok_or_else(|| {
                    HostRpcError::new(
                        HostRpcErrorCode::InvalidArgument,
                        "set_color_label requires string or null",
                    )
                })?;
                if s.trim().is_empty() || s.eq_ignore_ascii_case("none") {
                    None
                } else {
                    Some(ColorLabel::parse(s).map_err(map_catalog_err)?)
                }
            };
            Ok(ProposedOp::SetColorLabel { asset_id, label })
        }
        "set_title" => {
            let asset_id = parse_asset()?;
            let val = op.value.get("title").unwrap_or(&op.value);
            let title = if val.is_null() {
                None
            } else {
                Some(
                    val.as_str()
                        .ok_or_else(|| {
                            HostRpcError::new(
                                HostRpcErrorCode::InvalidArgument,
                                "set_title requires string or null",
                            )
                        })?
                        .to_owned(),
                )
            };
            Ok(ProposedOp::SetTitle { asset_id, title })
        }
        "set_description" => {
            let asset_id = parse_asset()?;
            let val = op.value.get("description").unwrap_or(&op.value);
            let description = if val.is_null() {
                None
            } else {
                Some(
                    val.as_str()
                        .ok_or_else(|| {
                            HostRpcError::new(
                                HostRpcErrorCode::InvalidArgument,
                                "set_description requires string or null",
                            )
                        })?
                        .to_owned(),
                )
            };
            Ok(ProposedOp::SetDescription {
                asset_id,
                description,
            })
        }
        "add_tag" | "remove_tag" => {
            let asset_id = parse_asset()?;
            let raw_t = op
                .value
                .get("tag")
                .unwrap_or(&op.value)
                .as_str()
                .ok_or_else(|| {
                    HostRpcError::new(
                        HostRpcErrorCode::InvalidArgument,
                        format!("{kind} requires string tag"),
                    )
                })?;
            let tag = TagPath::parse(raw_t).map_err(map_catalog_err)?;
            if kind == "add_tag" {
                Ok(ProposedOp::AddTag { asset_id, tag })
            } else {
                Ok(ProposedOp::RemoveTag { asset_id, tag })
            }
        }
        "set_typed_tag" => {
            let asset_id = parse_asset()?;
            let key_raw = op
                .value
                .get("key")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| {
                    HostRpcError::new(
                        HostRpcErrorCode::InvalidArgument,
                        "set_typed_tag requires 'key'",
                    )
                })?;
            let key = TagKey::parse_user(key_raw).map_err(map_catalog_err)?;
            let value: Option<TagValue> = match op.value.get("value") {
                None | Some(serde_json::Value::Null) => None,
                Some(v) => Some(serde_json::from_value(v.clone()).map_err(|e| {
                    HostRpcError::new(HostRpcErrorCode::InvalidArgument, e.to_string())
                })?),
            };
            let provenance: TagProvenance = match op.value.get("provenance") {
                Some(p) => serde_json::from_value(p.clone()).map_err(|e| {
                    HostRpcError::new(HostRpcErrorCode::InvalidArgument, e.to_string())
                })?,
                None => TagProvenance::Auto {
                    confidence: 1.0,
                    model: "host-rpc".to_owned(),
                    model_version: "1".to_owned(),
                },
            };
            let keep_auto = op
                .value
                .get("keep_auto")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            Ok(ProposedOp::SetTypedTag {
                asset_id,
                key,
                value,
                provenance,
                keep_auto,
            })
        }
        "upsert_collection" => {
            let id_raw = op
                .value
                .get("id")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| {
                    HostRpcError::new(
                        HostRpcErrorCode::InvalidArgument,
                        "upsert_collection requires 'id'",
                    )
                })?;
            let id = CollectionId::parse(id_raw).map_err(map_catalog_err)?;
            let name = op
                .value
                .get("name")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| {
                    HostRpcError::new(
                        HostRpcErrorCode::InvalidArgument,
                        "upsert_collection requires 'name'",
                    )
                })?
                .to_owned();
            let parent_id = op
                .value
                .get("parent_id")
                .and_then(serde_json::Value::as_str)
                .map(CollectionId::parse)
                .transpose()
                .map_err(map_catalog_err)?;
            let role: CollectionRole = match op.value.get("role") {
                Some(r) => serde_json::from_value(r.clone()).map_err(|e| {
                    HostRpcError::new(HostRpcErrorCode::InvalidArgument, e.to_string())
                })?,
                None => CollectionRole::Album,
            };
            let sort_order = op
                .value
                .get("sort_order")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(0);
            let smart_query: Option<SmartPredicate> = match op.value.get("smart_query") {
                None | Some(serde_json::Value::Null) => None,
                Some(q) => Some(serde_json::from_value(q.clone()).map_err(|e| {
                    HostRpcError::new(HostRpcErrorCode::InvalidArgument, e.to_string())
                })?),
            };
            Ok(ProposedOp::UpsertCollection {
                id,
                name,
                parent_id,
                role,
                sort_order,
                smart_query,
            })
        }
        "add_collection_item" | "remove_collection_item" => {
            let col_raw = op
                .value
                .get("collection_id")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| {
                    HostRpcError::new(
                        HostRpcErrorCode::InvalidArgument,
                        format!("{kind} requires 'collection_id'"),
                    )
                })?;
            let collection_id = CollectionId::parse(col_raw).map_err(map_catalog_err)?;
            let item: VariantRef = if let Some(it) = op.value.get("item") {
                serde_json::from_value(it.clone()).map_err(|e| {
                    HostRpcError::new(HostRpcErrorCode::InvalidArgument, e.to_string())
                })?
            } else {
                let aid = parse_asset()?;
                let vid = op
                    .value
                    .get("variant_id")
                    .and_then(serde_json::Value::as_str)
                    .map(VariantId::parse)
                    .transpose()
                    .map_err(map_catalog_err)?
                    .unwrap_or_else(VariantId::master);
                VariantRef {
                    asset_id: aid,
                    variant_id: vid,
                }
            };
            if kind == "add_collection_item" {
                let order_key = op
                    .value
                    .get("order_key")
                    .and_then(serde_json::Value::as_f64)
                    .unwrap_or(0.0);
                Ok(ProposedOp::AddCollectionItem {
                    collection_id,
                    item,
                    order_key,
                })
            } else {
                Ok(ProposedOp::RemoveCollectionItem {
                    collection_id,
                    item,
                })
            }
        }
        "upsert_variant" => {
            let asset_id = parse_asset()?;
            let var_val = op.value.get("variant").unwrap_or(&op.value);
            let variant: Variant = if let Ok(v) = serde_json::from_value::<Variant>(var_val.clone())
            {
                v
            } else if let Some(vid_raw) = var_val
                .get("variant_id")
                .and_then(serde_json::Value::as_str)
            {
                let id = VariantId::parse(vid_raw).map_err(map_catalog_err)?;
                let api_delta: ApiEditDelta = var_val
                    .get("delta")
                    .cloned()
                    .map(serde_json::from_value)
                    .transpose()
                    .map_err(|e| {
                        HostRpcError::new(
                            HostRpcErrorCode::InvalidArgument,
                            format!("upsert_variant invalid delta: {e}"),
                        )
                    })?
                    .unwrap_or(ApiEditDelta {
                        exposure_ev: None,
                        contrast: None,
                        highlights: None,
                        shadows: None,
                        temperature_k: None,
                        tint: None,
                        saturation: None,
                        params: None,
                    });
                let edit_delta = api_delta_to_mudroom_delta(&api_delta)?;
                let name = var_val
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned);
                let look_profile_id = var_val
                    .get("look_profile_id")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned);
                Variant {
                    is_master: id == VariantId::master(),
                    id,
                    name,
                    look_profile_id,
                    edit_delta,
                    foreign_passthrough: BTreeMap::new(),
                }
            } else {
                return Err(HostRpcError::new(
                    HostRpcErrorCode::InvalidArgument,
                    "upsert_variant requires a Variant or { variant_id, delta }",
                ));
            };
            Ok(ProposedOp::UpsertVariant {
                asset_id,
                variant: Box::new(variant),
            })
        }
        "remove_variant" => {
            let asset_id = parse_asset()?;
            let vid_raw = op
                .value
                .get("variant_id")
                .unwrap_or(&op.value)
                .as_str()
                .ok_or_else(|| {
                    HostRpcError::new(
                        HostRpcErrorCode::InvalidArgument,
                        "remove_variant requires variant_id",
                    )
                })?;
            let variant_id = VariantId::parse(vid_raw).map_err(map_catalog_err)?;
            Ok(ProposedOp::RemoveVariant {
                asset_id,
                variant_id,
            })
        }
        other => Err(HostRpcError::new(
            HostRpcErrorCode::InvalidArgument,
            format!("unknown staged op_kind '{other}'"),
        )),
    }
}

/// Parses an array of JSON ops accepting either native `ProposedOp` or `StagedOp`.
pub(crate) fn parse_proposal_ops_json(
    raw_ops: &[serde_json::Value],
) -> Result<Vec<ProposedOp>, HostRpcError> {
    let mut out = Vec::with_capacity(raw_ops.len());
    for raw in raw_ops {
        if raw.get("op").is_some() {
            let pop: ProposedOp = serde_json::from_value(raw.clone()).map_err(|e| {
                HostRpcError::new(
                    HostRpcErrorCode::InvalidArgument,
                    format!("invalid proposed_op: {e}"),
                )
            })?;
            out.push(pop);
        } else {
            let staged: StagedOp = serde_json::from_value(raw.clone()).map_err(|e| {
                HostRpcError::new(
                    HostRpcErrorCode::InvalidArgument,
                    format!("invalid staged_op: {e}"),
                )
            })?;
            out.push(parse_staged_op(&staged)?);
        }
    }
    Ok(out)
}

pub(crate) fn parse_override_map(
    overrides: Option<BTreeMap<String, OverrideAction>>,
) -> Result<BTreeMap<TargetRegisterKey, ProposalConflictOverride>, HostRpcError> {
    let mut out = BTreeMap::new();
    if let Some(map) = overrides {
        for (raw_k, act) in map {
            let tk = TargetRegisterKey::parse(&raw_k).map_err(map_catalog_err)?;
            let ov = match act {
                OverrideAction::KeepMine => ProposalConflictOverride::KeepMine,
                OverrideAction::TakeProposal => ProposalConflictOverride::TakeProposal,
            };
            out.insert(tk, ov);
        }
    }
    Ok(out)
}

fn build_libimg_op(op_name: &str, params: &serde_json::Value) -> Result<LibimgOp, HostRpcError> {
    match op_name.trim().to_ascii_lowercase().as_str() {
        "exposure" => {
            let ev = params
                .get("ev")
                .and_then(serde_json::Value::as_f64)
                .ok_or_else(|| {
                    HostRpcError::new(
                        HostRpcErrorCode::InvalidArgument,
                        "exposure node requires numeric 'ev'",
                    )
                })?;
            Ok(LibimgOp::Exposure { ev: ev as f32 })
        }
        "invert" => Ok(LibimgOp::Invert),
        "srgb_to_linear" => Ok(LibimgOp::SrgbToLinear),
        "linear_to_srgb" => Ok(LibimgOp::LinearToSrgb),
        "rgb_to_luma" => Ok(LibimgOp::RgbToLuma),
        "white_balance" => {
            let scales = params
                .get("scales")
                .and_then(serde_json::Value::as_array)
                .filter(|a| a.len() == 3)
                .ok_or_else(|| {
                    HostRpcError::new(
                        HostRpcErrorCode::InvalidArgument,
                        "white_balance node requires 3-element 'scales'",
                    )
                })?;
            let r = scales[0].as_f64().unwrap_or(1.0) as f32;
            let g = scales[1].as_f64().unwrap_or(1.0) as f32;
            let b = scales[2].as_f64().unwrap_or(1.0) as f32;
            Ok(LibimgOp::WhiteBalance { scales: [r, g, b] })
        }
        "clamp" => {
            let min_v = params
                .get("min")
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(0.0) as f32;
            let max_v = params
                .get("max")
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(1.0) as f32;
            Ok(LibimgOp::Clamp {
                min: [min_v; 4],
                max: [max_v; 4],
            })
        }
        "gamma" => {
            let g = params
                .get("gamma")
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(1.0) as f32;
            Ok(LibimgOp::Gamma { gamma: [g; 4] })
        }
        "mul" => {
            let v = params
                .get("value")
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(1.0) as f32;
            Ok(LibimgOp::Mul {
                value: [v, v, v, 1.0],
            })
        }
        "add" => {
            let v = params
                .get("value")
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(0.0) as f32;
            Ok(LibimgOp::Add {
                value: [v, v, v, 0.0],
            })
        }
        other => Err(HostRpcError::new(
            HostRpcErrorCode::InvalidArgument,
            format!("unsupported DAG op '{other}'"),
        )),
    }
}

impl HostRpcDispatcher for MudHostDispatcher {
    fn mud_connect(&self, options: Option<ConnectOptions>) -> Result<SessionInfo, HostRpcError> {
        let mut candidate_path: Option<PathBuf> = None;
        let mut requested_cap: Option<CapabilityLevel> = None;
        if let Some(ref opts) = options {
            if let Some(cap) = opts.capability {
                if cap_rank(cap) > cap_rank(self.max_capability) {
                    return Err(HostRpcError::new(
                        HostRpcErrorCode::CapabilityDenied,
                        format!(
                            "cannot escalate session capability beyond '{}'",
                            capability_str(self.max_capability)
                        ),
                    ));
                }
                requested_cap = Some(cap);
            }
            if let Some(ref lp) = opts.library_path {
                if lp.trim().is_empty() {
                    return Err(HostRpcError::new(
                        HostRpcErrorCode::InvalidArgument,
                        "library_path must not be empty",
                    ));
                }
                candidate_path = Some(PathBuf::from(lp.trim()));
            }
        }
        let lib = if let Some(ref cand_raw) = candidate_path {
            let cand = if cand_raw.is_dir() {
                cand_raw.join("library.sqlite")
            } else {
                cand_raw.clone()
            };
            let opened = LibraryStore::open_existing(&cand).map_err(map_catalog_err)?;
            let library_id = opened.catalog_id().map_err(map_catalog_err)?;
            *self
                .default_library_path
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(cand.clone());
            *self
                .active_library
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((cand, opened));
            library_id
        } else {
            let (_, lib) = self.open_library()?;
            lib.catalog_id().map_err(map_catalog_err)?
        };
        if let Some(cap) = requested_cap {
            *self
                .capability
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = cap;
        }
        Ok(SessionInfo {
            session_id: self.session_id.clone(),
            library_id: lib,
            capability: self.current_capability(),
            protocol_version: 1,
        })
    }

    fn mud_query(
        &self,
        query: String,
        options: Option<QueryOptions>,
    ) -> Result<Vec<AssetSummary>, HostRpcError> {
        if query.trim().is_empty() {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "query must not be empty",
            ));
        }
        if options.as_ref().and_then(|o| o.limit) == Some(0) {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "query limit must be >= 1",
            ));
        }
        let (_, lib) = self.open_library()?;
        let state = lib.load_state().map_err(map_catalog_err)?;
        let trimmed_q = query.trim();
        let predicate = if trimmed_q == "*" || trimmed_q.eq_ignore_ascii_case("all") {
            None
        } else {
            let parsed = parse_query(&query)
                .map_err(|e| HostRpcError::new(HostRpcErrorCode::InvalidArgument, e.to_string()))?;
            SmartPredicate::from_parsed_query(&parsed).map_err(map_catalog_err)?
        };
        let (sort, desc) = match options
            .as_ref()
            .and_then(|o| o.sort.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            None | Some("capture_time") | Some("capture_time_asc") | Some("captured") => {
                (SearchSort::Captured, false)
            }
            Some("capture_time_desc") => (SearchSort::Captured, true),
            Some("rating") | Some("rating_desc") => (SearchSort::Rating, true),
            Some("rating_asc") => (SearchSort::Rating, false),
            Some("id") | Some("id_asc") | Some("filename") | Some("filename_asc") => {
                (SearchSort::Id, false)
            }
            Some("id_desc") | Some("filename_desc") => (SearchSort::Id, true),
            Some("relevance") => (SearchSort::Relevance, false),
            Some(other) => {
                return Err(HostRpcError::new(
                    HostRpcErrorCode::InvalidArgument,
                    format!("unsupported query sort '{other}'"),
                ));
            }
        };
        let limit = options
            .as_ref()
            .and_then(|o| o.limit)
            .map_or(DEFAULT_QUERY_LIMIT, |v| (v as usize).min(10_000));
        let offset = options.as_ref().and_then(|o| o.offset).unwrap_or(0) as usize;
        let hits = search_catalog_state_with_predicate(
            &state,
            &CatalogPredicateQuery {
                predicate,
                sort,
                desc,
                offset,
                limit,
            },
        )
        .map_err(map_catalog_err)?;

        let mut out = Vec::with_capacity(hits.len());
        for hit in hits {
            if let Some(asset) = state.get_asset(hit.asset_id) {
                out.push(asset_to_summary(&asset));
            }
        }
        Ok(out)
    }

    fn mud_group_bursts(
        &self,
        asset_ids: Vec<ApiAssetId>,
        telemetry: BTreeMap<ApiAssetId, CullTelemetry>,
        options: Option<BurstGroupOptions>,
    ) -> Result<Vec<BurstGroup>, HostRpcError> {
        if asset_ids.is_empty() {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "asset_ids must not be empty",
            ));
        }
        let window_ms = options.as_ref().and_then(|o| o.window_ms).unwrap_or(2000);
        if window_ms == 0 {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "window_ms must be >= 1",
            ));
        }
        let max_hamming = options.as_ref().and_then(|o| o.max_hamming).unwrap_or(10);
        for aid in &asset_ids {
            if !telemetry.contains_key(aid) {
                return Err(HostRpcError::new(
                    HostRpcErrorCode::NotFound,
                    format!("telemetry missing for asset '{}'", aid.as_ref()),
                ));
            }
        }

        let (_, lib) = self.open_library()?;
        let state = lib.load_state().map_err(map_catalog_err)?;
        struct Item {
            api_id: ApiAssetId,
            capture_ms: i64,
            phash: u64,
            dhash: u64,
            sharp_center: f64,
            sharp_global: f64,
        }
        let mut items = Vec::with_capacity(asset_ids.len());
        for api_id in asset_ids {
            let asset = resolve_asset(&state, api_id.as_ref())?;
            let tel = telemetry.get(&api_id).expect("checked telemetry");
            let phash = parse_hex_u64(&tel.phash_hex)?;
            let dhash = parse_hex_u64(&tel.dhash_hex)?;
            let capture_ms = asset_to_summary(&asset).capture_time_ms;
            items.push(Item {
                api_id,
                capture_ms,
                phash,
                dhash,
                sharp_center: tel.sharpness.center_laplacian_var,
                sharp_global: tel.sharpness.global_laplacian_var,
            });
        }
        items.sort_by(|a, b| {
            a.capture_ms
                .cmp(&b.capture_ms)
                .then_with(|| a.api_id.as_ref().cmp(b.api_id.as_ref()))
        });

        let mut groups: Vec<Vec<Item>> = Vec::new();
        for it in items {
            let join = if let Some(last_group) = groups.last()
                && let Some(prev) = last_group.last()
            {
                let dt = it.capture_ms.saturating_sub(prev.capture_ms).unsigned_abs();
                let pd = (it.phash ^ prev.phash).count_ones();
                let dd = (it.dhash ^ prev.dhash).count_ones();
                dt <= window_ms && (pd <= max_hamming || dd <= max_hamming)
            } else {
                false
            };
            if join {
                groups.last_mut().expect("last group").push(it);
            } else {
                groups.push(vec![it]);
            }
        }

        let mut out = Vec::with_capacity(groups.len());
        for (idx, grp) in groups.into_iter().enumerate() {
            let anchor = grp
                .iter()
                .max_by(|a, b| {
                    a.sharp_center
                        .total_cmp(&b.sharp_center)
                        .then_with(|| a.sharp_global.total_cmp(&b.sharp_global))
                })
                .expect("non-empty burst")
                .api_id
                .clone();
            out.push(BurstGroup {
                burst_id: format!("burst_{:03}", idx + 1),
                asset_ids: grp.into_iter().map(|i| i.api_id).collect(),
                anchor_asset_id: anchor,
            });
        }
        Ok(out)
    }

    fn mud_cluster_by_time_and_location(
        &self,
        asset_ids: Vec<ApiAssetId>,
        options: Option<ClusterOptions>,
    ) -> Result<Vec<TimeLocationCluster>, HostRpcError> {
        if asset_ids.is_empty() {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "asset_ids must not be empty",
            ));
        }
        let gap_hours = options.as_ref().and_then(|o| o.gap_hours).unwrap_or(4.0);
        if !gap_hours.is_finite() || gap_hours <= 0.0 {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "gap_hours must be > 0",
            ));
        }
        let max_dist_km = options.as_ref().and_then(|o| o.max_distance_km);
        if let Some(d) = max_dist_km
            && (!d.is_finite() || d <= 0.0)
        {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "max_distance_km must be > 0",
            ));
        }

        let (_, lib) = self.open_library()?;
        let state = lib.load_state().map_err(map_catalog_err)?;
        struct CItem {
            api_id: ApiAssetId,
            capture_ms: i64,
            gps: Option<(f64, f64)>,
        }
        let mut items = Vec::with_capacity(asset_ids.len());
        for api_id in asset_ids {
            let asset = resolve_asset(&state, api_id.as_ref())?;
            let capture_ms = asset_to_summary(&asset).capture_time_ms;
            let gps = asset.metadata.gps.map(|g| (g.latitude, g.longitude));
            items.push(CItem {
                api_id,
                capture_ms,
                gps,
            });
        }
        items.sort_by(|a, b| {
            a.capture_ms
                .cmp(&b.capture_ms)
                .then_with(|| a.api_id.as_ref().cmp(b.api_id.as_ref()))
        });

        let gap_ms = (gap_hours * 3_600_000.0).round() as u64;
        let mut clusters: Vec<Vec<CItem>> = Vec::new();
        for it in items {
            let mut join = false;
            if let Some(cur) = clusters.last()
                && let Some(prev) = cur.last()
            {
                let dt = it.capture_ms.saturating_sub(prev.capture_ms).unsigned_abs();
                let dist_ok = match (max_dist_km, prev.gps, it.gps) {
                    (Some(limit_km), Some((la1, lo1)), Some((la2, lo2))) => {
                        haversine_km(la1, lo1, la2, lo2) <= limit_km
                    }
                    _ => true,
                };
                if dt <= gap_ms && dist_ok {
                    join = true;
                }
            }
            if join {
                clusters.last_mut().expect("last cluster").push(it);
            } else {
                clusters.push(vec![it]);
            }
        }

        Ok(clusters
            .into_iter()
            .enumerate()
            .map(|(idx, grp)| {
                let start_ms = grp.first().map_or(0, |i| i.capture_ms);
                let end_ms = grp.last().map_or(0, |i| i.capture_ms);
                TimeLocationCluster {
                    cluster_id: format!("cluster_{:03}", idx + 1),
                    asset_ids: grp.into_iter().map(|i| i.api_id).collect(),
                    start_ms,
                    end_ms,
                }
            })
            .collect())
    }

    fn mud_resolve_edit_patch(
        &self,
        delta: ApiEditDelta,
        patch: ApiEditPatch,
    ) -> Result<ApiEditPatch, HostRpcError> {
        if patch.variant_id.trim().is_empty() {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "patch.variant_id must not be empty",
            ));
        }
        let add_opt = |base: Option<f64>, inc: Option<f64>| -> Option<f64> {
            match (base, inc) {
                (Some(a), Some(b)) => Some(a + b),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            }
        };
        let merged = ApiEditDelta {
            exposure_ev: add_opt(delta.exposure_ev, patch.delta.exposure_ev),
            contrast: patch.delta.contrast.or(delta.contrast),
            highlights: patch.delta.highlights.or(delta.highlights),
            shadows: patch.delta.shadows.or(delta.shadows),
            temperature_k: patch.delta.temperature_k.or(delta.temperature_k),
            tint: patch.delta.tint.or(delta.tint),
            saturation: patch.delta.saturation.or(delta.saturation),
            params: patch.delta.params.or(delta.params),
        };
        Ok(ApiEditPatch {
            variant_id: patch.variant_id,
            delta: merged,
            notes: patch.notes,
        })
    }

    fn mud_workspace_docs_get(
        &self,
        namespace: String,
        doc_id: String,
    ) -> Result<WorkspaceDocRecord, HostRpcError> {
        if namespace.trim().is_empty() || doc_id.trim().is_empty() {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "namespace and doc_id must not be empty",
            ));
        }
        let (_, lib) = self.open_library()?;
        let found = lib
            .get_workspace_doc(&namespace, &doc_id)
            .map_err(map_catalog_err)?;
        let Some((doc, updated_at_ms)) = found else {
            return Err(HostRpcError::new(
                HostRpcErrorCode::NotFound,
                format!("workspace doc '{namespace}/{doc_id}' not found"),
            ));
        };
        let payload: serde_json::Value = serde_json::from_str(&doc.payload_json)
            .map_err(|e| HostRpcError::new(HostRpcErrorCode::InternalError, e.to_string()))?;
        Ok(WorkspaceDocRecord {
            namespace: doc.namespace,
            doc_id: doc.doc_id,
            version: u64::from(doc.schema_version),
            payload,
            updated_at_ms,
        })
    }

    fn mud_workspace_docs_upsert(
        &self,
        namespace: String,
        doc_id: String,
        payload: serde_json::Value,
    ) -> Result<WorkspaceDocRecord, HostRpcError> {
        if namespace.trim().is_empty() || doc_id.trim().is_empty() {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "namespace and doc_id must not be empty",
            ));
        }
        self.require_stage_capability("mud.workspace_docs_upsert")?;
        let (_, lib) = self.open_library()?;
        let payload_json = serde_json::to_string(&payload)
            .map_err(|e| HostRpcError::new(HostRpcErrorCode::InvalidArgument, e.to_string()))?;
        let ev = lib
            .upsert_workspace_doc(WorkspaceDoc {
                namespace: namespace.clone(),
                doc_id: doc_id.clone(),
                schema_version: 1,
                payload_json,
            })
            .map_err(map_catalog_err)?;
        Ok(WorkspaceDocRecord {
            namespace,
            doc_id,
            version: 1,
            payload,
            updated_at_ms: ev.ts.wall_ms,
        })
    }

    fn img_render_proxy(
        &self,
        asset_id: ApiAssetId,
        options: Option<ProxyOptions>,
    ) -> Result<ImageHandle, HostRpcError> {
        let max_edge = options
            .as_ref()
            .and_then(|o| o.max_edge)
            .unwrap_or(DEFAULT_PROXY_MAX_EDGE);
        if max_edge == 0 {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "max_edge must be >= 1",
            ));
        }
        if max_edge > MAX_PROXY_EDGE {
            return Err(HostRpcError::new(
                HostRpcErrorCode::BudgetExceeded,
                format!("max_edge exceeds host proxy ceiling ({MAX_PROXY_EDGE})"),
            ));
        }
        let (lib_path, lib) = self.open_library()?;
        let state = lib.load_state().map_err(map_catalog_err)?;
        let budget = to_libimg_budget(None)?;
        let (aid, frame) = self.load_proxy_frame(
            &lib_path,
            &lib,
            &state,
            asset_id.as_ref(),
            max_edge,
            &budget,
        )?;
        let handle_id = self
            .handles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert_image(Some(aid), frame);
        Ok(ImageHandle::from(handle_id))
    }

    fn img_cull_telemetry(
        &self,
        image: ImageHandle,
        options: Option<CullOptions>,
        budget: Option<ApiResourceBudget>,
    ) -> Result<CullTelemetry, HostRpcError> {
        if image.as_ref().trim().is_empty() {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "image handle must not be empty",
            ));
        }
        if options.as_ref().and_then(|o| o.max_edge) == Some(0) {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "max_edge must be >= 1",
            ));
        }
        let entry = self
            .handles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_image(image.as_ref())
            .ok_or_else(|| {
                HostRpcError::new(
                    HostRpcErrorCode::NotFound,
                    format!("image handle '{}' not found", image.as_ref()),
                )
            })?;
        check_frame_budget(&entry.frame, budget.as_ref())?;
        let img_budget = to_libimg_budget(budget.as_ref())?;
        let owned_frame;
        let frame_ref = if let Some(edge) = options.as_ref().and_then(|o| o.max_edge)
            && entry.frame.width.max(entry.frame.height) > edge
        {
            owned_frame = resize_frame_to_max_edge((*entry.frame).clone(), edge, &img_budget)?;
            &owned_frame
        } else {
            &*entry.frame
        };
        let tel = compute_cull_telemetry(
            frame_ref.width,
            frame_ref.height,
            &frame_ref.rgba_f32,
            &LibimgCullOptions::default(),
            &img_budget,
        )
        .map_err(|e| HostRpcError::new(HostRpcErrorCode::BudgetExceeded, e.to_string()))?;
        Ok(map_libimg_cull_to_api(&tel))
    }

    fn img_cull_telemetry_batch(
        &self,
        asset_ids: Vec<ApiAssetId>,
        options: Option<CullOptions>,
    ) -> Result<BTreeMap<ApiAssetId, CullTelemetry>, HostRpcError> {
        if asset_ids.is_empty() {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "asset_ids must not be empty",
            ));
        }
        let max_edge = options
            .as_ref()
            .and_then(|o| o.max_edge)
            .unwrap_or(DEFAULT_PROXY_MAX_EDGE);
        if max_edge == 0 {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "max_edge must be >= 1",
            ));
        }
        if max_edge > MAX_PROXY_EDGE {
            return Err(HostRpcError::new(
                HostRpcErrorCode::BudgetExceeded,
                format!("max_edge exceeds host limit ({MAX_PROXY_EDGE})"),
            ));
        }
        let (lib_path, lib) = self.open_library()?;
        let state = lib.load_state().map_err(map_catalog_err)?;
        let budget = to_libimg_budget(None)?;
        let mut out = BTreeMap::new();
        let mut last_offline_err: Option<HostRpcError> = None;
        for api_id in asset_ids {
            resolve_asset(&state, api_id.as_ref())?;
            let (_, frame) = match self.load_proxy_frame(
                &lib_path,
                &lib,
                &state,
                api_id.as_ref(),
                max_edge,
                &budget,
            ) {
                Ok(pair) => pair,
                Err(e) if e.code == HostRpcErrorCode::NotFound => {
                    last_offline_err = Some(e);
                    continue;
                }
                Err(e) => return Err(e),
            };
            let tel = compute_cull_telemetry(
                frame.width,
                frame.height,
                &frame.rgba_f32,
                &LibimgCullOptions::default(),
                &budget,
            )
            .map_err(|e| HostRpcError::new(HostRpcErrorCode::BudgetExceeded, e.to_string()))?;
            out.insert(api_id, map_libimg_cull_to_api(&tel));
        }
        if out.is_empty()
            && let Some(err) = last_offline_err
        {
            return Err(err);
        }
        Ok(out)
    }

    fn img_compose_contact_sheet(
        &self,
        asset_ids: Vec<ApiAssetId>,
        options: Option<ContactSheetOptions>,
    ) -> Result<SheetHandle, HostRpcError> {
        if asset_ids.is_empty() {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "asset_ids must not be empty",
            ));
        }
        let cols = options.as_ref().and_then(|o| o.cols).unwrap_or(4);
        if cols == 0 {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "cols must be >= 1",
            ));
        }
        let cell_px = options.as_ref().and_then(|o| o.cell_px).unwrap_or(256);
        if cell_px == 0 {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "cell_px must be >= 1",
            ));
        }
        if cell_px > MAX_CONTACT_CELL_PX {
            return Err(HostRpcError::new(
                HostRpcErrorCode::BudgetExceeded,
                format!("cell_px exceeds host contact sheet ceiling ({MAX_CONTACT_CELL_PX})"),
            ));
        }
        let (lib_path, lib) = self.open_library()?;
        let state = lib.load_state().map_err(map_catalog_err)?;
        let budget = to_libimg_budget(None)?;
        let mut frames = Vec::with_capacity(asset_ids.len());
        for api_id in asset_ids {
            let (_, frame) = self.load_proxy_frame(
                &lib_path,
                &lib,
                &state,
                api_id.as_ref(),
                cell_px.max(DEFAULT_PROXY_MAX_EDGE),
                &budget,
            )?;
            frames.push(frame);
        }
        let png =
            render_contact_sheet_png(&frames, cols, cell_px, &budget).map_err(map_catalog_err)?;
        let sheet_id = self
            .handles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert_sheet(png);
        Ok(SheetHandle::from(sheet_id))
    }

    fn img_extract_look_profile(
        &self,
        image: ImageHandle,
        options: Option<LookExtractOptions>,
    ) -> Result<ApiLookProfile, HostRpcError> {
        if image.as_ref().trim().is_empty() {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "image handle must not be empty",
            ));
        }
        if options.as_ref().and_then(|o| o.sample_count) == Some(0) {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "sample_count must be >= 1",
            ));
        }
        let entry = self
            .handles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_image(image.as_ref())
            .ok_or_else(|| {
                HostRpcError::new(
                    HostRpcErrorCode::NotFound,
                    format!("image handle '{}' not found", image.as_ref()),
                )
            })?;
        let budget = to_libimg_budget(None)?;
        let owned_frame;
        let frame_ref = if let Some(edge) = options.as_ref().and_then(|o| o.max_edge)
            && entry.frame.width.max(entry.frame.height) > edge
        {
            owned_frame = resize_frame_to_max_edge((*entry.frame).clone(), edge, &budget)?;
            &owned_frame
        } else {
            &*entry.frame
        };
        let profile = extract_look_profile(
            frame_ref.width,
            frame_ref.height,
            &frame_ref.rgba_f32,
            &budget,
        )
        .map_err(|e| HostRpcError::new(HostRpcErrorCode::BudgetExceeded, e.to_string()))?;
        let profile_id = self
            .handles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert_profile(profile);
        Ok(map_libimg_look_to_api(profile_id, &profile))
    }

    fn img_solve_look_batch(
        &self,
        target_profile: ApiLookProfile,
        asset_ids: Vec<ApiAssetId>,
        options: Option<SolveLookOptions>,
    ) -> Result<Vec<LookDeltaResult>, HostRpcError> {
        if asset_ids.is_empty() || target_profile.profile_id.trim().is_empty() {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "target_profile.profile_id and asset_ids must not be empty",
            ));
        }
        let strength = options.as_ref().and_then(|o| o.strength).unwrap_or(1.0);
        if !strength.is_finite() || !(0.0..=2.0).contains(&strength) {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "strength must be in 0.0..=2.0",
            ));
        }
        let preserve_wb = options
            .as_ref()
            .and_then(|o| o.preserve_wb)
            .unwrap_or(false);
        let libimg_profile = match self
            .handles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_profile(&target_profile.profile_id)
        {
            Some(p) => p,
            None => synthesize_libimg_look(&target_profile)?,
        };
        let (lib_path, lib) = self.open_library()?;
        let state = lib.load_state().map_err(map_catalog_err)?;
        let budget = to_libimg_budget(None)?;
        let mut out = Vec::with_capacity(asset_ids.len());
        for api_id in asset_ids {
            let (_, frame) = self.load_proxy_frame(
                &lib_path,
                &lib,
                &state,
                api_id.as_ref(),
                DEFAULT_PROXY_MAX_EDGE,
                &budget,
            )?;
            let mut solved = solve_look_profile(
                frame.width,
                frame.height,
                &frame.rgba_f32,
                &libimg_profile,
                &budget,
            )
            .map_err(|e| HostRpcError::new(HostRpcErrorCode::BudgetExceeded, e.to_string()))?;
            let s = strength as f32;
            solved.delta.ev_delta *= s;
            solved.delta.contrast_delta *= s;
            solved.delta.shadow_lift *= s;
            solved.delta.highlight_protect *= s;
            solved.delta.black_lift *= s;
            solved.delta.chroma_scale = (1.0 + (solved.delta.chroma_scale - 1.0) * s).max(0.0);
            if preserve_wb {
                solved.delta.wb_temp_delta = 0.0;
                solved.delta.wb_tint_delta = 0.0;
            } else {
                solved.delta.wb_temp_delta *= s;
                solved.delta.wb_tint_delta *= s;
            }
            let residual_distance = (f64::from(solved.residual_l).powi(2)
                + f64::from(solved.residual_c).powi(2))
            .sqrt();
            out.push(LookDeltaResult {
                asset_id: api_id,
                delta: libimg_delta_to_api(&solved.delta),
                residual_distance,
            });
        }
        Ok(out)
    }

    fn img_smooth_edit_deltas(
        &self,
        deltas: Vec<ApiEditDelta>,
        options: Option<SmoothDeltasOptions>,
    ) -> Result<Vec<ApiEditDelta>, HostRpcError> {
        if deltas.is_empty() {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "deltas must not be empty",
            ));
        }
        let damping = options.as_ref().and_then(|o| o.damping).unwrap_or(0.5);
        if !damping.is_finite() || !(0.0..=1.0).contains(&damping) {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "damping must be in 0.0..=1.0",
            ));
        }
        let window_radius = options
            .as_ref()
            .and_then(|o| o.window_size)
            .map_or(2, |w| (w as usize).clamp(0, 64));
        let solve_results: Vec<SolveResult> =
            deltas.iter().map(api_delta_to_libimg_solve).collect();
        let smoothed = smooth_edit_deltas(
            &solve_results,
            &TemporalSmoothOptions {
                window_radius,
                strength: damping as f32,
                max_ev_jump: 1.5,
                skip_outliers: true,
            },
        )
        .map_err(|e| HostRpcError::new(HostRpcErrorCode::InvalidArgument, e.to_string()))?;
        Ok(smoothed
            .iter()
            .zip(deltas)
            .map(|(ld, orig)| {
                let mut d = libimg_delta_to_api(ld);
                d.params = orig.params;
                d
            })
            .collect())
    }

    fn img_look_distance(&self, a: ApiLookProfile, b: ApiLookProfile) -> Result<f64, HostRpcError> {
        if ![
            a.mean_luma,
            a.contrast_ratio,
            a.warmth_bias,
            a.saturation_mean,
            b.mean_luma,
            b.contrast_ratio,
            b.warmth_bias,
            b.saturation_mean,
        ]
        .into_iter()
        .all(f64::is_finite)
        {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "look profile fields must be finite",
            ));
        }
        if a.contrast_ratio <= 0.0 || b.contrast_ratio <= 0.0 {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "contrast_ratio must be > 0",
            ));
        }
        let dl = a.mean_luma - b.mean_luma;
        let dc = a.contrast_ratio - b.contrast_ratio;
        let dw = a.warmth_bias - b.warmth_bias;
        let ds = a.saturation_mean - b.saturation_mean;
        Ok((dl * dl + dc * dc + dw * dw + ds * ds).sqrt())
    }

    fn img_clamp_safe_headroom(
        &self,
        mut delta: ApiEditDelta,
        bounds: Option<HeadroomBounds>,
    ) -> Result<ApiEditDelta, HostRpcError> {
        let min_ev = bounds
            .as_ref()
            .and_then(|b| b.min_exposure_ev)
            .unwrap_or(-2.0);
        let max_ev = bounds
            .as_ref()
            .and_then(|b| b.max_exposure_ev)
            .unwrap_or(2.0);
        if !min_ev.is_finite() || !max_ev.is_finite() || min_ev > max_ev {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "min_exposure_ev and max_exposure_ev must be finite with min <= max",
            ));
        }
        let max_c = bounds.as_ref().and_then(|b| b.max_contrast).unwrap_or(1.0);
        if !max_c.is_finite() || max_c < 0.0 {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "max_contrast must be finite and >= 0",
            ));
        }
        if let Some(ev) = delta.exposure_ev {
            delta.exposure_ev = Some(ev.clamp(min_ev, max_ev));
        }
        if let Some(c) = delta.contrast {
            delta.contrast = Some(c.clamp(-max_c, max_c));
        }
        Ok(delta)
    }

    fn img_run_dag(
        &self,
        dag: DagDocument,
        inputs: BTreeMap<String, ImageHandle>,
        budget: Option<ApiResourceBudget>,
    ) -> Result<DagRunResult, HostRpcError> {
        if dag.nodes.is_empty() {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "dag.nodes must not be empty",
            ));
        }
        if dag.nodes.len() > MAX_DAG_NODES {
            return Err(HostRpcError::new(
                HostRpcErrorCode::BudgetExceeded,
                format!("dag.nodes exceeds host limit ({MAX_DAG_NODES})"),
            ));
        }
        let max_wall_ms = budget.as_ref().and_then(|b| b.max_wall_ms);
        let t0 = Instant::now();
        let img_budget = to_libimg_budget(budget.as_ref())?;

        let mut env: BTreeMap<String, (Option<AssetId>, DecodedLinearFrame)> = BTreeMap::new();
        {
            let guard = self
                .handles
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for (slot, handle) in &inputs {
                let entry = guard.get_image(handle.as_ref()).ok_or_else(|| {
                    HostRpcError::new(
                        HostRpcErrorCode::NotFound,
                        format!("input image handle '{}' not found", handle.as_ref()),
                    )
                })?;
                check_frame_budget(&entry.frame, budget.as_ref())?;
                env.insert(slot.clone(), (entry.asset_id, (*entry.frame).clone()));
            }
        }

        let mut current = env.values().next().map(|(_, f)| f.clone());
        let mut current_asset = env.values().next().and_then(|(a, _)| *a);
        let mut outputs = BTreeMap::new();

        for node in &dag.nodes {
            if let Some(limit_ms) = max_wall_ms
                && t0.elapsed().as_millis() > u128::from(limit_ms)
            {
                return Err(HostRpcError::new(
                    HostRpcErrorCode::BudgetExceeded,
                    format!("img.run_dag exceeded max_wall_ms ({limit_ms})"),
                ));
            }
            if node.id.trim().is_empty() {
                return Err(HostRpcError::new(
                    HostRpcErrorCode::InvalidArgument,
                    "dag node id must not be empty",
                ));
            }
            let input_key = node.params.get("input").and_then(serde_json::Value::as_str);
            let mut frame = if let Some(k) = input_key {
                let (aid, f) = env.get(k).ok_or_else(|| {
                    HostRpcError::new(
                        HostRpcErrorCode::NotFound,
                        format!("dag node '{}' references unknown input '{k}'", node.id),
                    )
                })?;
                current_asset = *aid;
                f.clone()
            } else if let Some(ref f) = current {
                f.clone()
            } else {
                return Err(HostRpcError::new(
                    HostRpcErrorCode::InvalidArgument,
                    format!("dag node '{}' has no input frame", node.id),
                ));
            };

            if node.op.eq_ignore_ascii_case("resize") {
                let max_edge = node
                    .params
                    .get("max_edge")
                    .and_then(serde_json::Value::as_u64)
                    .map(|v| v as u32)
                    .unwrap_or(DEFAULT_PROXY_MAX_EDGE);
                frame = resize_frame_to_max_edge(frame, max_edge.max(1), &img_budget)?;
            } else {
                let op = build_libimg_op(&node.op, &node.params)?;
                op.apply_rgba_f32(frame.width, frame.height, &mut frame.rgba_f32)
                    .map_err(|e| {
                        HostRpcError::new(HostRpcErrorCode::InvalidArgument, e.to_string())
                    })?;
            }

            let out_handle = self
                .handles
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert_image(current_asset, frame.clone());
            env.insert(node.id.clone(), (current_asset, frame.clone()));
            current = Some(frame);
            outputs.insert(node.id.clone(), ImageHandle::from(out_handle));
        }

        let elapsed_ms = u64::try_from(t0.elapsed().as_millis()).unwrap_or(u64::MAX);
        Ok(DagRunResult {
            outputs,
            elapsed_ms,
        })
    }

    fn img_release_handle(&self, handle_id: String) -> Result<bool, HostRpcError> {
        if handle_id.trim().is_empty() {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "handle_id must not be empty",
            ));
        }
        let removed = self
            .handles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .release(handle_id.trim());
        if !removed {
            return Err(HostRpcError::new(
                HostRpcErrorCode::NotFound,
                format!("handle '{handle_id}' not found"),
            ));
        }
        Ok(true)
    }

    fn proposals_stage(&self, input: StageProposalInput) -> Result<ProposalSummary, HostRpcError> {
        if input.title.trim().is_empty() || input.ops.is_empty() {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "proposal title and ops must not be empty",
            ));
        }
        self.require_stage_capability("proposals.stage")?;
        let (_, lib) = self.open_library()?;
        let actor_id = lib
            .actor_id()
            .unwrap_or_else(|_| ActorId::parse("host-rpc").expect("static actor"));
        let now_ms = now_unix_ms();
        let mut ops = Vec::with_capacity(input.ops.len());
        for raw_op in &input.ops {
            ops.push(parse_staged_op(raw_op)?);
        }
        let digest = hash_blake3_hex(serde_json::to_string(&input).unwrap_or_default().as_bytes());
        let source = match input
            .source_workflow
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(wf) => ProposalSource::SavedWorkflow {
                workflow_id: wf.to_owned(),
                params_json: "{}".to_owned(),
                script_blake3: digest,
            },
            None => ProposalSource::CliScript {
                path_hint: "host_rpc".to_owned(),
                script_blake3: digest,
            },
        };
        let seq = NEXT_SESSION_SEQ.fetch_add(1, Ordering::Relaxed);
        let proposal_id = mudroom_catalog::ProposalId::generate(
            &actor_id,
            now_ms,
            &format!("{}:{}", input.title, seq),
        );
        let staged = StagedProposal {
            proposal_id,
            title: input.title,
            actor_id,
            created_wall_ms: now_ms,
            status: CatProposalStatus::Staged,
            source,
            ops,
            base_revs: BTreeMap::new(),
            notes: Vec::new(),
        };
        let saved = lib.stage_proposal(staged).map_err(map_catalog_err)?;
        let summary = proposal_summary_from_staged(&saved);
        self.emit_event(
            "ProposalStaged",
            serde_json::json!({
                "ProposalStaged": {
                    "proposal_id": summary.proposal_id.as_ref(),
                    "title": summary.title,
                    "op_count": summary.op_count,
                }
            }),
        );
        Ok(summary)
    }

    fn proposals_list(
        &self,
        filter: Option<ProposalListFilter>,
    ) -> Result<Vec<ProposalSummary>, HostRpcError> {
        if filter.as_ref().and_then(|f| f.limit) == Some(0) {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "limit must be >= 1",
            ));
        }
        let (_, lib) = self.open_library()?;
        let status_kind = filter.as_ref().and_then(|f| f.status).map(|s| match s {
            ApiProposalStatus::Staged => "staged",
            ApiProposalStatus::Applied => "applied",
            ApiProposalStatus::Discarded => "discarded",
            ApiProposalStatus::Reverted => "reverted",
        });
        let mut items: Vec<ProposalSummary> = lib
            .list_proposals(status_kind)
            .map_err(map_catalog_err)?
            .iter()
            .map(proposal_summary_from_staged)
            .collect();
        if let Some(limit) = filter.and_then(|f| f.limit) {
            items.truncate(limit as usize);
        }
        Ok(items)
    }

    fn proposals_diff(&self, proposal_id: ApiProposalId) -> Result<ProposalDiff, HostRpcError> {
        if proposal_id.as_ref().trim().is_empty() {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "proposal_id must not be empty",
            ));
        }
        let pid =
            mudroom_catalog::ProposalId::parse(proposal_id.as_ref()).map_err(map_catalog_err)?;
        let (_, lib) = self.open_library()?;
        let diff = lib.diff_proposal(&pid).map_err(map_catalog_err)?;
        let items = diff
            .entries
            .into_iter()
            .map(|e| ProposalDiffItem {
                asset_id: extract_asset_id_from_register_key(&e.target_key),
                register_key: e.target_key.canonical_string(),
                before: e.before,
                after: e.after,
                has_conflict: e.conflict.is_some(),
            })
            .collect();
        Ok(ProposalDiff {
            proposal_id: ApiProposalId::from(diff.proposal_id.as_str()),
            title: diff.title,
            items,
            conflict_count: u32::try_from(diff.counts.conflicts).unwrap_or(u32::MAX),
        })
    }

    fn proposals_accept(
        &self,
        proposal_id: ApiProposalId,
        options: Option<AcceptProposalOptions>,
    ) -> Result<AcceptProposalReport, HostRpcError> {
        if proposal_id.as_ref().trim().is_empty() {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "proposal_id must not be empty",
            ));
        }
        self.require_commit_capability("proposals.accept")?;
        let pid =
            mudroom_catalog::ProposalId::parse(proposal_id.as_ref()).map_err(map_catalog_err)?;
        let policy = match options
            .as_ref()
            .and_then(|o| o.conflict_policy)
            .unwrap_or(ApiConflictPolicy::Abort)
        {
            ApiConflictPolicy::Abort => ConflictPolicy::Abort,
            ApiConflictPolicy::Skip => ConflictPolicy::Skip,
            ApiConflictPolicy::Force => ConflictPolicy::Force,
        };
        let overrides = parse_override_map(options.and_then(|o| o.overrides))?;
        let (_, lib) = self.open_library()?;
        let rep = lib
            .accept_proposal(&pid, policy, &overrides)
            .map_err(map_catalog_err)?;
        let catalog_id = lib.catalog_id().unwrap_or_default();
        self.emit_event(
            "ProposalApplied",
            serde_json::json!({
                "ProposalApplied": {
                    "proposal_id": rep.proposal_id.as_str(),
                    "batch_id": rep.batch_id.as_str(),
                    "catalog_id": catalog_id,
                }
            }),
        );
        Ok(AcceptProposalReport {
            proposal_id: ApiProposalId::from(rep.proposal_id.as_str()),
            batch_id: ApiBatchId::from(rep.batch_id.as_str()),
            applied_count: u32::try_from(rep.applied_ops).unwrap_or(u32::MAX),
            skipped_count: u32::try_from(rep.skipped_conflicts.len() + rep.kept_mine.len())
                .unwrap_or(u32::MAX),
            conflict_count: u32::try_from(rep.conflicts.len()).unwrap_or(u32::MAX),
        })
    }

    fn proposals_discard(
        &self,
        proposal_id: ApiProposalId,
    ) -> Result<ProposalSummary, HostRpcError> {
        if proposal_id.as_ref().trim().is_empty() {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "proposal_id must not be empty",
            ));
        }
        self.require_stage_capability("proposals.discard")?;
        let pid =
            mudroom_catalog::ProposalId::parse(proposal_id.as_ref()).map_err(map_catalog_err)?;
        let (_, lib) = self.open_library()?;
        let prop = lib.discard_proposal(&pid).map_err(map_catalog_err)?;
        let summary = proposal_summary_from_staged(&prop);
        self.emit_event(
            "ProposalDiscarded",
            serde_json::json!({
                "ProposalDiscarded": {
                    "proposal_id": summary.proposal_id.as_ref(),
                }
            }),
        );
        Ok(summary)
    }

    fn edit_undo_batch(
        &self,
        batch_id: ApiBatchId,
        conflict_policy: Option<ApiConflictPolicy>,
    ) -> Result<UndoBatchReport, HostRpcError> {
        if batch_id.as_ref().trim().is_empty() {
            return Err(HostRpcError::new(
                HostRpcErrorCode::InvalidArgument,
                "batch_id must not be empty",
            ));
        }
        self.require_commit_capability("edit.undo_batch")?;
        let bid = BatchId::parse(batch_id.as_ref()).map_err(map_catalog_err)?;
        let policy = match conflict_policy.unwrap_or(ApiConflictPolicy::Abort) {
            ApiConflictPolicy::Abort => ConflictPolicy::Abort,
            ApiConflictPolicy::Skip => ConflictPolicy::Skip,
            ApiConflictPolicy::Force => ConflictPolicy::Force,
        };
        let (_, lib) = self.open_library()?;
        let rep = lib
            .undo_edit_batch(now_unix_ms(), &bid, policy)
            .map_err(map_catalog_err)?;
        let catalog_id = lib.catalog_id().unwrap_or_default();
        if let Some(ref pid) = rep.reverted_proposal_id {
            self.emit_event(
                "ProposalReverted",
                serde_json::json!({
                    "ProposalReverted": {
                        "proposal_id": pid.as_str(),
                        "batch_id": rep.reverted_batch_id.as_str(),
                        "undo_batch_id": rep.undo_batch_id.as_str(),
                    }
                }),
            );
        }
        self.emit_event(
            "CatalogMutated",
            serde_json::json!({
                "CatalogMutated": {
                    "catalog_id": catalog_id,
                    "batch_id": rep.undo_batch_id.as_str(),
                    "events_emitted": rep.restored_variants + rep.removed_variants + rep.restored_fields,
                }
            }),
        );
        Ok(UndoBatchReport {
            reverted_batch_id: ApiBatchId::from(rep.reverted_batch_id.as_str()),
            undo_batch_id: ApiBatchId::from(rep.undo_batch_id.as_str()),
            restored_variants: u32::try_from(rep.restored_variants).unwrap_or(u32::MAX),
            removed_variants: u32::try_from(rep.removed_variants).unwrap_or(u32::MAX),
            restored_fields: u32::try_from(rep.restored_fields).unwrap_or(u32::MAX),
            conflict_count: u32::try_from(rep.conflicts.len()).unwrap_or(u32::MAX),
            skipped_count: u32::try_from(rep.skipped.len()).unwrap_or(u32::MAX),
        })
    }
}

impl HostTransport for MudHostDispatcher {
    fn call(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, HostRpcError> {
        dispatch_host_rpc(self, method, params)
    }
}

impl mudroom_ai::MediaResolver for MudHostDispatcher {
    fn resolve_media(
        &self,
        handle_id: &str,
    ) -> std::result::Result<(String, Vec<u8>), mudroom_ai::AskError> {
        Self::resolve_media(self, handle_id)
    }
}

pub(crate) struct ArcHostTransport(pub(crate) Arc<MudHostDispatcher>);

impl HostTransport for ArcHostTransport {
    fn call(
        &self,
        method: &str,
        params: serde_json::Value,
    ) -> Result<serde_json::Value, HostRpcError> {
        dispatch_host_rpc(&*self.0, method, params)
    }
}

fn json_rpc_error_code(code: HostRpcErrorCode) -> i64 {
    match code {
        HostRpcErrorCode::InvalidArgument => -32602,
        HostRpcErrorCode::NotFound => -32004,
        HostRpcErrorCode::Conflict => -32009,
        HostRpcErrorCode::CapabilityDenied => -32003,
        HostRpcErrorCode::BudgetExceeded => -32008,
        HostRpcErrorCode::InternalError => -32603,
    }
}

/// Parses and executes a JSON-RPC 2.0 request envelope against `dispatcher`.
/// Returns `None` for JSON-RPC notifications (requests without `"id"`).
pub(crate) fn handle_json_rpc_bytes(
    dispatcher: &MudHostDispatcher,
    body_bytes: &[u8],
) -> Option<serde_json::Value> {
    let req_val: serde_json::Value = match serde_json::from_slice(body_bytes) {
        Ok(v) => v,
        Err(e) => {
            return Some(serde_json::json!({
                "jsonrpc": "2.0",
                "id": serde_json::Value::Null,
                "error": {
                    "code": -32700,
                    "message": format!("parse error: {e}"),
                    "data": { "code": "INVALID_ARGUMENT" }
                }
            }));
        }
    };
    handle_json_rpc_value(dispatcher, req_val)
}

pub(crate) fn handle_json_rpc_value(
    dispatcher: &MudHostDispatcher,
    req_val: serde_json::Value,
) -> Option<serde_json::Value> {
    let Some(obj) = req_val.as_object() else {
        return Some(serde_json::json!({
            "jsonrpc": "2.0",
            "id": serde_json::Value::Null,
            "error": {
                "code": -32600,
                "message": "invalid JSON-RPC request: expected JSON object",
                "data": { "code": "INVALID_ARGUMENT" }
            }
        }));
    };

    let has_id = obj.contains_key("id");
    let id_val = obj.get("id").cloned().unwrap_or(serde_json::Value::Null);
    if obj.get("jsonrpc").and_then(serde_json::Value::as_str) != Some("2.0") {
        return Some(serde_json::json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "error": {
                "code": -32600,
                "message": "unsupported jsonrpc version (expected '2.0')",
                "data": { "code": "INVALID_ARGUMENT" }
            }
        }));
    }

    let Some(method) = obj.get("method").and_then(serde_json::Value::as_str) else {
        return Some(serde_json::json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "error": {
                "code": -32600,
                "message": "missing string 'method'",
                "data": { "code": "INVALID_ARGUMENT" }
            }
        }));
    };

    let params = match obj.get("params") {
        None | Some(serde_json::Value::Null) => serde_json::json!({}),
        Some(v) => v.clone(),
    };

    let outcome = dispatch_host_rpc(dispatcher, method, params);
    if !has_id {
        return None;
    }
    Some(match outcome {
        Ok(result) => serde_json::json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "result": result,
        }),
        Err(err) => serde_json::json!({
            "jsonrpc": "2.0",
            "id": id_val,
            "error": {
                "code": json_rpc_error_code(err.code),
                "message": err.message,
                "data": {
                    "code": err.code.as_str(),
                    "details": err.details,
                }
            }
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use libimg_codec::encode_png;
    use libimg_core::{ImageSpec, PixelFormat};
    use mudroom_catalog::{
        ActorId, CatalogEvent, CatalogOp, HlcClock, LibraryInitOptions, LibraryStore,
    };
    use mudroom_core::{EndpointUri, LocationId, LocationKind, LocationRecord, RelPath};
    use tempfile::TempDir;

    fn make_test_png(path: &Path) {
        let w = 64u32;
        let h = 48u32;
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                rgba.push(((x * 4) % 255) as u8);
                rgba.push(((y * 5) % 255) as u8);
                rgba.push(140);
                rgba.push(255);
            }
        }
        let spec = ImageSpec::new(w, h, PixelFormat::RGBA8).unwrap();
        let bytes = encode_png(&spec, &rgba).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    fn write_solid_test_png(path: &Path, rgb: [u8; 3]) {
        let w = 48u32;
        let h = 48u32;
        let mut rgba = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                let jitter = (((x + y) % 8) as u8).saturating_mul(2);
                rgba.push(rgb[0].saturating_add(jitter));
                rgba.push(rgb[1].saturating_add(jitter));
                rgba.push(rgb[2].saturating_add(jitter));
                rgba.push(255);
            }
        }
        let spec = ImageSpec::new(w, h, PixelFormat::RGBA8).unwrap();
        let bytes = encode_png(&spec, &rgba).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    fn setup_test_library() -> (TempDir, PathBuf, AssetId) {
        let tmp = TempDir::new().unwrap();
        let lib_path = tmp.path().join("library.sqlite");
        let media_dir = tmp.path().join("media");
        std::fs::create_dir_all(&media_dir).unwrap();
        let img_path = media_dir.join("DSC0001.png");
        make_test_png(&img_path);

        let store = LibraryStore::init(
            &lib_path,
            LibraryInitOptions {
                catalog_id: Some("rpc-test-cat".to_owned()),
                actor_id: Some(ActorId::parse("rpc-test").unwrap()),
                ..Default::default()
            },
        )
        .unwrap();
        let loc_id = LocationId::parse("loc-media").unwrap();
        let ep = EndpointUri::parse(&format!("file://{}", media_dir.display())).unwrap();
        store
            .upsert_location(&LocationRecord {
                id: loc_id,
                name: "Media".to_owned(),
                kind: LocationKind::LocalDisk,
                redacted_uri: ep.as_str().to_owned(),
                volume_identity: None,
                role: mudroom_core::LocationUsageRole::Archive,
                auth_binding: None,
                reachability: mudroom_core::ReachabilityState::Online {
                    latency_ms: Some(1),
                    free_bytes: None,
                    checked_at_ms: 1_000,
                },
                last_online_ms: Some(1_000),
                indexed_file_count: 1,
                indexed_total_bytes: 0,
            })
            .unwrap();

        let bytes = std::fs::read(&img_path).unwrap();
        let aid = AssetId::from_bytes(*blake3::hash(&bytes).as_bytes());
        let actor = store.actor_id().unwrap();
        let mut clock = HlcClock::new(actor, 10_000);
        let ev1 = CatalogEvent::new(
            clock.tick(10_000),
            CatalogOp::UpsertAsset {
                asset_id: aid,
                byte_len: Some(bytes.len() as u64),
                format: Some("PNG".to_owned()),
                pair_key: None,
            },
        )
        .unwrap();
        let ev2 = CatalogEvent::new(
            clock.tick(10_000),
            CatalogOp::UpsertLocation {
                asset_id: aid,
                binding: mudroom_catalog::model::LocationBinding {
                    endpoint_uri: ep,
                    rel_path: RelPath::parse("DSC0001.png").unwrap(),
                    role: mudroom_core::LocationRole::Original,
                    present: true,
                    byte_len: Some(bytes.len() as u64),
                    mtime_ns: None,
                    sidecar_path: None,
                    sidecar_blake3: None,
                },
            },
        )
        .unwrap();
        store.append_events(&[ev1, ev2]).unwrap();
        (tmp, lib_path, aid)
    }

    #[test]
    fn host_rpc_full_24_op_smoke_and_capabilities() {
        let (tmp, lib_path, aid) = setup_test_library();
        let media_dir = tmp.path().join("media");
        let dir_uri = EndpointUri::parse(&format!("file://{}", media_dir.display())).unwrap();
        let aid_hex = aid.to_hex();
        // ReadOnly dispatcher rejects escalation to StageOnly / CommitWithUndo
        let d_ro = MudHostDispatcher::new(
            Some(lib_path.clone()),
            MudroomConfig::default(),
            CapabilityLevel::ReadOnly,
        );

        let sess = d_ro.mud_connect(None).unwrap();
        assert_eq!(sess.capability, CapabilityLevel::ReadOnly);

        let q = d_ro.mud_query("*".to_owned(), None).unwrap();
        assert_eq!(q.len(), 1);
        assert_eq!(q[0].id.as_ref(), aid_hex);

        let err = d_ro
            .proposals_stage(StageProposalInput {
                title: "Denied".to_owned(),
                ops: vec![StagedOp {
                    asset_id: Some(ApiAssetId::from(aid_hex.as_str())),
                    op_kind: "set_flag".to_owned(),
                    value: serde_json::json!("pick"),
                }],
                source_workflow: None,
            })
            .unwrap_err();
        assert_eq!(err.code, HostRpcErrorCode::CapabilityDenied);

        let esc_err = d_ro
            .mud_connect(Some(ConnectOptions {
                library_path: None,
                capability: Some(CapabilityLevel::StageOnly),
            }))
            .unwrap_err();
        assert_eq!(esc_err.code, HostRpcErrorCode::CapabilityDenied);

        // Dispatcher with max_capability=CommitWithUndo can downgrade to StageOnly,
        // refuses non-existent library_path without poisoning prior library, and can re-elevate <= max_capability.
        let d = MudHostDispatcher::new(
            Some(lib_path.clone()),
            MudroomConfig::default(),
            CapabilityLevel::CommitWithUndo,
        );
        let bad_lib_err = d
            .mud_connect(Some(ConnectOptions {
                library_path: Some(tmp.path().join("nonexistent.sqlite").display().to_string()),
                capability: Some(CapabilityLevel::StageOnly),
            }))
            .unwrap_err();
        assert_eq!(bad_lib_err.code, HostRpcErrorCode::NotFound);
        assert_eq!(d.mud_query("*".to_owned(), None).unwrap().len(), 1);

        let sess = d
            .mud_connect(Some(ConnectOptions {
                library_path: None,
                capability: Some(CapabilityLevel::StageOnly),
            }))
            .unwrap();
        assert_eq!(sess.capability, CapabilityLevel::StageOnly);

        // In-process libimg proxy + ReadThroughMediaCache + cull telemetry + look + DAG
        let h = d
            .img_render_proxy(ApiAssetId::from(aid_hex.as_str()), None)
            .unwrap();
        let tel = d.img_cull_telemetry(h.clone(), None, None).unwrap();
        assert_eq!(tel.phash_hex.len(), 16);
        let batch_tel = d
            .img_cull_telemetry_batch(vec![ApiAssetId::from(aid_hex.as_str())], None)
            .unwrap();
        assert_eq!(batch_tel.len(), 1);

        let bursts = d
            .mud_group_bursts(vec![ApiAssetId::from(aid_hex.as_str())], batch_tel, None)
            .unwrap();
        assert_eq!(bursts.len(), 1);

        let clusters = d
            .mud_cluster_by_time_and_location(vec![ApiAssetId::from(aid_hex.as_str())], None)
            .unwrap();
        assert_eq!(clusters.len(), 1);

        let look = d.img_extract_look_profile(h.clone(), None).unwrap();
        let solved = d
            .img_solve_look_batch(look.clone(), vec![ApiAssetId::from(aid_hex.as_str())], None)
            .unwrap();
        assert_eq!(solved.len(), 1);
        let dist = d.img_look_distance(look.clone(), look).unwrap();
        assert!(dist.abs() < 1e-9);

        let smoothed = d
            .img_smooth_edit_deltas(vec![solved[0].delta.clone()], None)
            .unwrap();
        assert_eq!(smoothed.len(), 1);
        let clamped = d
            .img_clamp_safe_headroom(
                ApiEditDelta {
                    exposure_ev: Some(9.0),
                    contrast: None,
                    highlights: None,
                    shadows: None,
                    temperature_k: None,
                    tint: None,
                    saturation: None,
                    params: None,
                },
                None,
            )
            .unwrap();
        assert_eq!(clamped.exposure_ev, Some(2.0));
        // P1-2: invalid negative max_contrast / NaN bounds return InvalidArgument instead of panicking
        let bad_c = d
            .img_clamp_safe_headroom(
                ApiEditDelta {
                    exposure_ev: None,
                    contrast: Some(0.2),
                    highlights: None,
                    shadows: None,
                    temperature_k: None,
                    tint: None,
                    saturation: None,
                    params: None,
                },
                Some(HeadroomBounds {
                    min_exposure_ev: None,
                    max_exposure_ev: None,
                    max_contrast: Some(-0.5),
                }),
            )
            .unwrap_err();
        assert_eq!(bad_c.code, HostRpcErrorCode::InvalidArgument);
        let bad_nan = d
            .img_clamp_safe_headroom(
                ApiEditDelta {
                    exposure_ev: Some(0.1),
                    contrast: None,
                    highlights: None,
                    shadows: None,
                    temperature_k: None,
                    tint: None,
                    saturation: None,
                    params: None,
                },
                Some(HeadroomBounds {
                    min_exposure_ev: Some(f64::NAN),
                    max_exposure_ev: Some(1.0),
                    max_contrast: None,
                }),
            )
            .unwrap_err();
        assert_eq!(bad_nan.code, HostRpcErrorCode::InvalidArgument);

        // P1-3: multi-frame solve_look_batch -> smooth_edit_deltas -> clamp_safe_headroom shares canonical normalized + Kelvin units
        let low_sat_path = media_dir.join("low_sat.png");
        write_solid_test_png(&low_sat_path, [108, 102, 100]);
        let high_sat_path = media_dir.join("high_sat.png");
        write_solid_test_png(&high_sat_path, [235, 85, 35]);
        let aid_low = AssetId(blake3::hash(b"rpc-low-sat"));
        let aid_high = AssetId(blake3::hash(b"rpc-high-sat"));
        {
            let lib = LibraryStore::open(&lib_path).unwrap();
            let (mut clock, now_ms) = lib.next_clock().unwrap();
            let evs2 = vec![
                CatalogEvent::new(
                    clock.tick(now_ms),
                    CatalogOp::UpsertAsset {
                        asset_id: aid_low,
                        byte_len: None,
                        format: Some("png".to_owned()),
                        pair_key: None,
                    },
                )
                .unwrap(),
                CatalogEvent::new(
                    clock.tick(now_ms),
                    CatalogOp::UpsertLocation {
                        asset_id: aid_low,
                        binding: mudroom_catalog::model::LocationBinding {
                            endpoint_uri: dir_uri.clone(),
                            rel_path: RelPath::parse("low_sat.png").unwrap(),
                            role: mudroom_core::LocationRole::Original,
                            present: true,
                            byte_len: None,
                            mtime_ns: None,
                            sidecar_path: None,
                            sidecar_blake3: None,
                        },
                    },
                )
                .unwrap(),
                CatalogEvent::new(
                    clock.tick(now_ms),
                    CatalogOp::UpsertAsset {
                        asset_id: aid_high,
                        byte_len: None,
                        format: Some("png".to_owned()),
                        pair_key: None,
                    },
                )
                .unwrap(),
                CatalogEvent::new(
                    clock.tick(now_ms),
                    CatalogOp::UpsertLocation {
                        asset_id: aid_high,
                        binding: mudroom_catalog::model::LocationBinding {
                            endpoint_uri: dir_uri.clone(),
                            rel_path: RelPath::parse("high_sat.png").unwrap(),
                            role: mudroom_core::LocationRole::Original,
                            present: true,
                            byte_len: None,
                            mtime_ns: None,
                            sidecar_path: None,
                            sidecar_blake3: None,
                        },
                    },
                )
                .unwrap(),
            ];
            lib.append_events(&evs2).unwrap();
        }
        let h_low = d
            .img_render_proxy(ApiAssetId::from(aid_low.to_hex()), None)
            .unwrap();
        let low_prof = d.img_extract_look_profile(h_low.clone(), None).unwrap();
        let multi_solved = d
            .img_solve_look_batch(
                low_prof,
                vec![
                    ApiAssetId::from(aid_low.to_hex()),
                    ApiAssetId::from(aid_high.to_hex()),
                ],
                None,
            )
            .unwrap();
        assert_eq!(multi_solved.len(), 2);
        let sat_delta = multi_solved[1].delta.saturation.unwrap_or(0.0);
        assert!(
            sat_delta < 0.0,
            "expected negative saturation delta, got {sat_delta}"
        );
        let temp_k = multi_solved[0].delta.temperature_k.unwrap_or(0.0);
        assert!(
            (temp_k - 5500.0).abs() < 200.0,
            "expected temperature_k near 5500K, got {temp_k}"
        );
        let multi_smooth = d
            .img_smooth_edit_deltas(multi_solved.iter().map(|r| r.delta.clone()).collect(), None)
            .unwrap();
        assert_eq!(multi_smooth.len(), 2);
        assert!(multi_smooth[1].saturation.unwrap_or(0.0) < 0.0);
        assert!(multi_smooth[1].temperature_k.unwrap_or(0.0) > 4000.0);
        let _ = d.img_release_handle(h_low.0);

        let sheet = d
            .img_compose_contact_sheet(vec![ApiAssetId::from(aid_hex.as_str())], None)
            .unwrap();
        let dag_res = d
            .img_run_dag(
                DagDocument {
                    version: "1".to_owned(),
                    nodes: vec![mudroom_api::generated::DagNode {
                        id: "n1".to_owned(),
                        op: "exposure".to_owned(),
                        params: serde_json::json!({ "ev": 0.25 }),
                    }],
                },
                BTreeMap::from([("in".to_owned(), h.clone())]),
                None,
            )
            .unwrap();
        assert!(dag_res.outputs.contains_key("n1"));
        assert!(d.img_release_handle(h.0).unwrap());
        assert!(d.img_release_handle(sheet.0).unwrap());

        // Workspace docs + edit patch
        let doc = d
            .mud_workspace_docs_upsert(
                "workflows".to_owned(),
                "wf1".to_owned(),
                serde_json::json!({ "ok": true }),
            )
            .unwrap();
        assert_eq!(doc.doc_id, "wf1");
        let got_doc = d
            .mud_workspace_docs_get("workflows".to_owned(), "wf1".to_owned())
            .unwrap();
        assert_eq!(got_doc.payload["ok"], true);

        let patched = d
            .mud_resolve_edit_patch(
                ApiEditDelta {
                    exposure_ev: Some(0.5),
                    contrast: None,
                    highlights: None,
                    shadows: None,
                    temperature_k: None,
                    tint: None,
                    saturation: None,
                    params: None,
                },
                ApiEditPatch {
                    variant_id: "master".to_owned(),
                    delta: ApiEditDelta {
                        exposure_ev: Some(0.25),
                        contrast: None,
                        highlights: None,
                        shadows: None,
                        temperature_k: None,
                        tint: None,
                        saturation: None,
                        params: None,
                    },
                    notes: None,
                },
            )
            .unwrap();
        assert_eq!(patched.delta.exposure_ev, Some(0.75));

        // Stage proposal under StageOnly, accept requires CommitWithUndo
        let staged = d
            .proposals_stage(StageProposalInput {
                title: "Auto Cull".to_owned(),
                ops: vec![
                    StagedOp {
                        asset_id: Some(ApiAssetId::from(aid_hex.as_str())),
                        op_kind: "set_flag".to_owned(),
                        value: serde_json::json!("pick"),
                    },
                    StagedOp {
                        asset_id: Some(ApiAssetId::from(aid_hex.as_str())),
                        op_kind: "set_rating".to_owned(),
                        value: serde_json::json!(4),
                    },
                ],
                source_workflow: Some("cull_v1".to_owned()),
            })
            .unwrap();
        assert_eq!(staged.status, ApiProposalStatus::Staged);
        assert_eq!(d.proposals_list(None).unwrap().len(), 1);
        let diff = d.proposals_diff(staged.proposal_id.clone()).unwrap();
        assert_eq!(diff.items.len(), 2);

        let accept_denied = d
            .proposals_accept(staged.proposal_id.clone(), None)
            .unwrap_err();
        assert_eq!(accept_denied.code, HostRpcErrorCode::CapabilityDenied);

        // JSON-RPC 2.0 envelope elevates and accepts + undoes
        let resp = handle_json_rpc_bytes(
            &d,
            br#"{"jsonrpc":"2.0","id":1,"method":"mud.connect","params":{"options":{"capability":"commit_with_undo"}}}"#,
        )
        .unwrap();
        assert!(resp.get("result").is_some());

        let rep = d
            .proposals_accept(staged.proposal_id.clone(), None)
            .unwrap();
        assert_eq!(rep.applied_count, 2);

        let undo_rep = d.edit_undo_batch(rep.batch_id.clone(), None).unwrap();
        assert_eq!(undo_rep.restored_fields, 2);

        let listed = d
            .proposals_list(Some(ProposalListFilter {
                status: Some(ApiProposalStatus::Reverted),
                limit: None,
            }))
            .unwrap();
        assert_eq!(listed.len(), 1);

        // Discard flow on a second proposal works under StageOnly (aligned with mudroom-ai)
        let staged2 = d
            .proposals_stage(StageProposalInput {
                title: "Discardable".to_owned(),
                ops: vec![
                    StagedOp {
                        asset_id: Some(ApiAssetId::from(aid_hex.as_str())),
                        op_kind: "set_flag".to_owned(),
                        value: serde_json::json!("reject"),
                    },
                    StagedOp {
                        asset_id: Some(ApiAssetId::from(aid_hex.as_str())),
                        op_kind: "upsert_variant".to_owned(),
                        value: serde_json::json!({
                            "op": "upsert_variant",
                            "asset_id": aid_hex,
                            "variant_id": "vc-look",
                            "delta": { "exposure_ev": 0.25, "contrast": 0.1 }
                        }),
                    },
                ],
                source_workflow: None,
            })
            .unwrap();
        let _ = d
            .mud_connect(Some(ConnectOptions {
                library_path: None,
                capability: Some(CapabilityLevel::StageOnly),
            }))
            .unwrap();
        let disc = d.proposals_discard(staged2.proposal_id).unwrap();
        assert_eq!(disc.status, ApiProposalStatus::Discarded);
    }

    #[test]
    fn resolve_media_returns_bounded_sheet_png_and_image_jpeg() {
        let tmp = TempDir::new().unwrap();
        let lib_path = tmp.path().join("lib.sqlite");
        let media_dir = tmp.path().join("media");
        std::fs::create_dir_all(&media_dir).unwrap();
        let img_path = media_dir.join("wide.png");

        // Create a 1400x700 test frame (> 1024px) to verify downscale + <= 256 KiB JPEG bound.
        let w = 1400_u32;
        let h = 700_u32;
        let mut px = Vec::with_capacity((w * h) as usize);
        for y in 0..h {
            for x in 0..w {
                let n = ((x.wrapping_mul(2_654_435_761) ^ y.wrapping_mul(2_246_822_519)) & 255)
                    as f32
                    / 255.0;
                let r = (((x % 64) as f32) / 64.0) * 0.7 + n * 0.3;
                let g = (((y % 64) as f32) / 64.0) * 0.7 + (1.0 - n) * 0.3;
                px.push([r, g, 0.35, 1.0]);
            }
        }
        let frame = DecodedLinearFrame::new(w, h, px).unwrap();
        let png_bytes = encode_linear_frame(
            &frame,
            ExportImageFormat::Png,
            libimg_core::MetadataPolicy::KeepAll,
            None,
            &LibimgBudget::default(),
        )
        .unwrap();
        std::fs::write(&img_path, &png_bytes).unwrap();

        let lib = LibraryStore::init(&lib_path, LibraryInitOptions::default()).unwrap();
        let (mut clock, now_ms) = lib.next_clock().unwrap();
        let aid = AssetId(blake3::hash(&png_bytes));
        let ep = EndpointUri::parse(&format!("file://{}", media_dir.display())).unwrap();
        lib.append_events(&[
            CatalogEvent::new(
                clock.tick(now_ms),
                CatalogOp::UpsertAsset {
                    asset_id: aid,
                    byte_len: Some(png_bytes.len() as u64),
                    format: Some("PNG".to_owned()),
                    pair_key: None,
                },
            )
            .unwrap(),
            CatalogEvent::new(
                clock.tick(now_ms),
                CatalogOp::UpsertLocation {
                    asset_id: aid,
                    binding: mudroom_catalog::model::LocationBinding {
                        endpoint_uri: ep,
                        rel_path: RelPath::parse("wide.png").unwrap(),
                        role: mudroom_core::LocationRole::Original,
                        present: true,
                        byte_len: Some(png_bytes.len() as u64),
                        mtime_ns: None,
                        sidecar_path: None,
                        sidecar_blake3: None,
                    },
                },
            )
            .unwrap(),
        ])
        .unwrap();

        let d = MudHostDispatcher::new(
            Some(lib_path),
            MudroomConfig::default(),
            CapabilityLevel::StageOnly,
        );
        let api_aid = ApiAssetId::from(aid.to_hex().as_str());
        let img_handle = d
            .img_render_proxy(
                api_aid.clone(),
                Some(ProxyOptions {
                    max_edge: Some(1400),
                    format: None,
                    quality: None,
                }),
            )
            .unwrap();
        let sheet_handle = d
            .img_compose_contact_sheet(
                vec![api_aid],
                Some(ContactSheetOptions {
                    cols: Some(1),
                    cell_px: Some(128),
                    labels: None,
                }),
            )
            .unwrap();

        let (img_mime, img_bytes) = d.resolve_media(img_handle.as_ref()).unwrap();
        assert_eq!(img_mime, "image/jpeg");
        assert!(img_bytes.starts_with(&[0xff, 0xd8, 0xff]));
        assert!(img_bytes.len() <= mudroom_ai::MAX_MEDIA_IMAGE_BYTES);
        let decoded =
            decode_bytes_to_linear(&img_bytes, Some("jpg"), &LibimgBudget::default(), true)
                .unwrap();
        assert!(decoded.width.max(decoded.height) <= 1024);

        let (sheet_mime, sheet_bytes) = d.resolve_media(sheet_handle.as_ref()).unwrap();
        assert_eq!(sheet_mime, "image/png");
        assert!(sheet_bytes.starts_with(&[0x89, 0x50, 0x4e, 0x47]));
        assert!(sheet_bytes.len() <= mudroom_ai::MAX_MEDIA_SHEET_BYTES);

        assert!(d.resolve_media("img_missing").is_err());
        assert!(d.resolve_media("").is_err());
    }
}
