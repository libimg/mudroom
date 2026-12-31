use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

/// Supported catalog formats in Mudroom's star-topology converter (`wasm32`-clean view-model).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CatalogFormatUi {
    Canonical,
    Lightroom,
    #[serde(alias = "capture_one")]
    CaptureOne,
    Darktable,
    #[serde(rename = "digikam", alias = "digi_kam", alias = "digi-kam")]
    DigiKam,
    #[serde(alias = "photo_mechanic")]
    PhotoMechanic,
    #[serde(alias = "apple_photos")]
    ApplePhotos,
    Xmp,
}

impl CatalogFormatUi {
    pub const ALL: [Self; 8] = [
        Self::Canonical,
        Self::Xmp,
        Self::Lightroom,
        Self::CaptureOne,
        Self::Darktable,
        Self::DigiKam,
        Self::PhotoMechanic,
        Self::ApplePhotos,
    ];

    pub const fn cli_name(self) -> &'static str {
        match self {
            Self::Canonical => "canonical",
            Self::Lightroom => "lightroom",
            Self::CaptureOne => "capture-one",
            Self::Darktable => "darktable",
            Self::DigiKam => "digikam",
            Self::PhotoMechanic => "photo-mechanic",
            Self::ApplePhotos => "apple-photos",
            Self::Xmp => "xmp",
        }
    }

    pub const fn display_label(self) -> &'static str {
        match self {
            Self::Canonical => "Canonical (.mudroom.cat.json)",
            Self::Lightroom => "Lightroom (.lrcat / XMP)",
            Self::CaptureOne => "Capture One (.cocatalogdb/.cos/.eip)",
            Self::Darktable => "darktable (library.db / XMP)",
            Self::DigiKam => "digiKam (digikam4.db / XMP)",
            Self::PhotoMechanic => "Photo Mechanic (XMP)",
            Self::ApplePhotos => "Apple Photos (.photoslibrary)",
            Self::Xmp => "XMP Sidecars (.xmp)",
        }
    }
}

impl fmt::Display for CatalogFormatUi {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.cli_name())
    }
}

impl FromStr for CatalogFormatUi {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "canonical" | "canonical_json" | "mudroom" | "json" => Ok(Self::Canonical),
            "lightroom" | "lr" | "lrcat" => Ok(Self::Lightroom),
            "capture-one" | "capture_one" | "captureone" | "c1" | "eip" | "cos" => {
                Ok(Self::CaptureOne)
            }
            "darktable" | "dt" => Ok(Self::Darktable),
            "digikam" | "digi_kam" | "digi-kam" | "dk" => Ok(Self::DigiKam),
            "photo-mechanic" | "photo_mechanic" | "photomechanic" | "pm" => Ok(Self::PhotoMechanic),
            "apple-photos" | "apple_photos" | "applephotos" | "photos" => Ok(Self::ApplePhotos),
            "xmp" => Ok(Self::Xmp),
            other => Err(format!("unknown catalog format '{other}'")),
        }
    }
}

/// Fidelity tier classification surfaced by star-topology conversions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogFidelityTier {
    Lossless,
    Approximate,
    Passthrough,
}

impl CatalogFidelityTier {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Lossless => "Lossless",
            Self::Approximate => "Approximate",
            Self::Passthrough => "Passthrough",
        }
    }
}

/// Checkout mode surfaced in the Catalog bar.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogCheckoutMode {
    Online,
    #[default]
    Offline,
}

impl CatalogCheckoutMode {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Online => "Online",
            Self::Offline => "Offline",
        }
    }
}

/// Physical replica summary for one asset location binding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogLocationSummary {
    pub endpoint: String,
    pub rel_path: String,
    pub present: bool,
    pub raw: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust: Option<String>,
}

/// Non-destructive edit variant summary for an asset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogVariantSummary {
    pub variant_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub is_master: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub look_profile_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edit_summary: Option<String>,
}

const fn default_one_u32() -> u32 {
    1
}

/// Summary of an unresolved concurrent edit conflict (`VariantRecipeMvr` head pair).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogVariantConflictSummary {
    pub variant_id: String,
    pub conflict_variant_id: String,
    pub winning_actor: String,
    pub conflict_actor: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_id: Option<String>,
}

/// Single asset row displayed in the Catalog grid/table and Asset Inspector.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CatalogAssetRow {
    pub asset_id: String,
    pub short_id: String,
    #[serde(default)]
    pub filenames: Vec<String>,
    pub primary_filename: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub rating: i8,
    pub flag: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color_label: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub collections: Vec<String>,
    #[serde(default)]
    pub locations: Vec<CatalogLocationSummary>,
    #[serde(default)]
    pub has_known_original: bool,
    #[serde(default)]
    pub is_reachable_here: bool,
    #[serde(default)]
    pub distinct_non_dead_copies: usize,
    #[serde(default = "default_one_u32")]
    pub min_copies: u32,
    #[serde(default)]
    pub variants: Vec<CatalogVariantSummary>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub variant_conflicts: Vec<CatalogVariantConflictSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera_make: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lens: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub byte_len: Option<u64>,
    #[serde(default)]
    pub score: f64,
}

impl CatalogAssetRow {
    pub fn reachable_location_count(&self) -> usize {
        self.locations.iter().filter(|l| l.present).count()
    }

    pub fn offline_location_count(&self) -> usize {
        self.locations.iter().filter(|l| !l.present).count()
    }
}

/// Facet count entry for Locations, hierarchical Tags, or Collections.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogFacetEntry {
    pub name: String,
    pub count: usize,
    #[serde(default)]
    pub online_count: usize,
}

/// 3-way facets (`Locations`, hierarchical `Tags`, `Collections`) computed for an opened catalog.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogFacets {
    pub total_assets: usize,
    pub total_collections: usize,
    #[serde(default)]
    pub locations: Vec<CatalogFacetEntry>,
    #[serde(default)]
    pub tags: Vec<CatalogFacetEntry>,
    #[serde(default)]
    pub collections: Vec<CatalogFacetEntry>,
}

/// Checkout & sync status surfaced in the Catalog header strip.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogCheckoutUiStatus {
    pub catalog_id: String,
    pub source_kind: String,
    pub mode: CatalogCheckoutMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_uri: Option<String>,
    pub pending_local_events: usize,
    pub total_events: usize,
    pub assets: usize,
    pub collections: usize,
    pub cache_present: bool,
}

impl CatalogCheckoutUiStatus {
    pub fn badge_text(&self) -> String {
        match self.mode {
            CatalogCheckoutMode::Online if self.pending_local_events == 0 => "Online".to_owned(),
            CatalogCheckoutMode::Online => {
                format!("Online · {} pending", self.pending_local_events)
            }
            CatalogCheckoutMode::Offline => {
                format!("Offline · {} pending", self.pending_local_events)
            }
        }
    }
}

/// Single diagnostic row emitted by star-topology conversion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogDiagnosticRow {
    pub direction: String,
    pub tier: CatalogFidelityTier,
    pub field: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub message: String,
}

/// Explicit policy judgment-call note emitted during cross-format conversion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogJudgmentCallRow {
    pub topic: String,
    pub policy_choice: String,
    pub fidelity: CatalogFidelityTier,
    pub note: String,
}

/// Summary report returned after `convert_catalog` (real or `--dry-run`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogConversionSummary {
    pub source_format: String,
    pub target_format: String,
    pub catalog_id: String,
    pub dry_run: bool,
    pub assets_processed: usize,
    pub assets_created: usize,
    pub assets_updated: usize,
    pub assets_skipped: usize,
    pub collections_processed: usize,
    pub sidecars_written: usize,
    pub lossless_count: usize,
    pub approximate_count: usize,
    pub passthrough_count: usize,
    #[serde(default)]
    pub diagnostics: Vec<CatalogDiagnosticRow>,
    #[serde(default)]
    pub judgment_calls: Vec<CatalogJudgmentCallRow>,
    #[serde(default)]
    pub conflicts: Vec<String>,
    #[serde(default)]
    pub warnings: Vec<String>,
}

/// Summary report returned after bidirectional `sync_with_events`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogSyncSummary {
    pub hub_uri: String,
    pub mode: CatalogCheckoutMode,
    pub catalog_id: String,
    pub pushed_events: usize,
    pub pulled_events: usize,
    pub pending_local_events: usize,
    pub local_assets: usize,
    pub remote_assets: usize,
    pub local_collections: usize,
    pub remote_collections: usize,
    pub converged: bool,
}

/// Request passed to `TransportUiBackend::load_catalog` and `POST /api/catalog/open`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogOpenRequest {
    #[serde(default)]
    pub catalog_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_uri: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_id: Option<String>,
    #[serde(default)]
    pub ignore_locks: bool,
    #[serde(default)]
    pub rebuild_cache: bool,
}

/// Response returned by `POST /api/catalog/open`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CatalogOpenResponse {
    pub catalog_id: String,
    pub backend: String,
    pub hits: Vec<CatalogAssetRow>,
    pub facets: CatalogFacets,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout_status: Option<CatalogCheckoutUiStatus>,
}

/// Request passed to `TransportUiBackend::search_catalog` and `POST /api/catalog/search`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogSearchRequest {
    #[serde(default)]
    pub catalog_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_uri: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_id: Option<String>,
    #[serde(default)]
    pub query: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_rating: Option<i8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collection: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub location: Option<String>,
    #[serde(default = "default_search_limit")]
    pub limit: usize,
    #[serde(default)]
    pub ignore_locks: bool,
}

const fn default_search_limit() -> usize {
    200
}

impl Default for CatalogSearchRequest {
    fn default() -> Self {
        Self {
            catalog_path: String::new(),
            hub_uri: None,
            catalog_id: None,
            query: String::new(),
            min_rating: None,
            flag: None,
            color_label: None,
            tag: None,
            collection: None,
            location: None,
            limit: default_search_limit(),
            ignore_locks: false,
        }
    }
}

/// Response returned by `POST /api/catalog/search`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CatalogSearchResponse {
    pub catalog_id: String,
    pub backend: String,
    pub query: String,
    pub total: usize,
    pub elapsed_us: u64,
    pub hits: Vec<CatalogAssetRow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub facets: Option<CatalogFacets>,
}

/// Request passed to `TransportUiBackend::convert_catalog` and `POST /api/catalog/convert`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogConvertRequest {
    pub src_path: String,
    #[serde(default)]
    pub dst_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_fmt: Option<CatalogFormatUi>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_fmt: Option<CatalogFormatUi>,
    #[serde(default)]
    pub dry_run: bool,
    #[serde(default)]
    pub ignore_locks: bool,
    #[serde(default)]
    pub allow_db_copy_write: bool,
}

/// Request passed to `TransportUiBackend::sync_catalog` and `POST /api/catalog/sync`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogSyncRequest {
    pub catalog_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_uri: Option<String>,
}

/// Response returned by `POST /api/catalog/sync`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CatalogSyncResponse {
    pub sync: CatalogSyncSummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkout_status: Option<CatalogCheckoutUiStatus>,
    pub hits: Vec<CatalogAssetRow>,
    pub facets: CatalogFacets,
}

/// 64-bin RGB + luminance histogram computed from rendered sRGB preview pixels.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditHistogramPayload {
    pub bins: usize,
    pub r: Vec<u32>,
    pub g: Vec<u32>,
    pub b: Vec<u32>,
    pub luma: Vec<u32>,
}

/// Live rendered preview frame + histogram for `POST /api/edit/preview`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenderedEditPreview {
    pub asset_id: String,
    pub variant_id: String,
    pub width: u32,
    pub height: u32,
    pub color_space: String,
    pub content_type: String,
    pub bytes: Vec<u8>,
    pub histogram: EditHistogramPayload,
}

/// Complete `wasm32`-clean Catalog UI state held inside [`crate::state::UiState`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CatalogUiState {
    pub catalog_path: String,
    pub query: String,
    pub min_rating: Option<i8>,
    pub selected_tag: Option<String>,
    pub selected_collection: Option<String>,
    pub selected_location: Option<String>,
    pub selected_flag: Option<String>,
    pub selected_asset_id: Option<String>,
    pub hits: Vec<CatalogAssetRow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_hits: Option<usize>,
    pub facets: CatalogFacets,
    pub checkout_status: Option<CatalogCheckoutUiStatus>,
    pub convert_src: String,
    pub convert_dst: String,
    pub from_fmt: Option<CatalogFormatUi>,
    pub to_fmt: Option<CatalogFormatUi>,
    pub dry_run: bool,
    pub ignore_locks: bool,
    pub allow_db_copy_write: bool,
    pub last_report: Option<CatalogConversionSummary>,
    pub sync_hub_uri: String,
    pub last_sync: Option<CatalogSyncSummary>,
    pub converter_open: bool,
    pub active_job_id: Option<u64>,
    pub busy: bool,
    pub catalog_id: Option<String>,
    pub backend_label: Option<String>,
    pub search_elapsed_us: Option<u64>,
    pub status_message: String,
    pub last_error: Option<String>,
}

impl Default for CatalogUiState {
    fn default() -> Self {
        Self {
            catalog_path: String::new(),
            query: String::new(),
            min_rating: None,
            selected_tag: None,
            selected_collection: None,
            selected_location: None,
            selected_flag: None,
            selected_asset_id: None,
            hits: Vec::new(),
            total_hits: None,
            facets: CatalogFacets::default(),
            checkout_status: None,
            convert_src: String::new(),
            convert_dst: String::new(),
            from_fmt: None,
            to_fmt: None,
            dry_run: true,
            ignore_locks: false,
            allow_db_copy_write: false,
            last_report: None,
            sync_hub_uri: String::new(),
            last_sync: None,
            converter_open: false,
            active_job_id: None,
            busy: false,
            catalog_id: None,
            backend_label: None,
            search_elapsed_us: None,
            status_message: "Open a catalog file, checkout dir, or hub URI to browse.".to_owned(),
            last_error: None,
        }
    }
}

impl CatalogUiState {
    pub fn selected_asset(&self) -> Option<&CatalogAssetRow> {
        let sel = self.selected_asset_id.as_deref()?;
        self.hits.iter().find(|h| h.asset_id == sel)
    }

    pub fn clear_filters(&mut self) {
        self.query.clear();
        self.min_rating = None;
        self.selected_tag = None;
        self.selected_collection = None;
        self.selected_location = None;
        self.selected_flag = None;
    }

    /// Parses [`Self::query`] with the zero-I/O Mudroom Search DSL and returns
    /// an underlined parse error + hint when invalid.
    pub fn query_parse_error(&self) -> Option<String> {
        let q = self.query.trim();
        if q.is_empty() {
            return None;
        }
        mudroom_core::parse_query(q)
            .err()
            .map(|e| e.format_with_input(q))
    }

    pub fn build_open_request(&self, rebuild_cache: bool) -> Result<CatalogOpenRequest, String> {
        let path = self.catalog_path.trim().to_owned();
        let hub = clean_opt(&self.sync_hub_uri);
        if path.is_empty() && hub.is_none() {
            return Err("enter a catalog path or hub URI before loading".to_owned());
        }
        Ok(CatalogOpenRequest {
            catalog_path: path,
            hub_uri: hub,
            catalog_id: None,
            ignore_locks: self.ignore_locks,
            rebuild_cache,
        })
    }

    pub fn build_search_request(&self) -> Result<CatalogSearchRequest, String> {
        let path = self.catalog_path.trim().to_owned();
        let hub = clean_opt(&self.sync_hub_uri);
        if path.is_empty() && hub.is_none() {
            return Err("load a catalog path or hub URI before searching".to_owned());
        }
        let q = self.query.trim().to_owned();
        if !q.is_empty() {
            mudroom_core::parse_query(&q).map_err(|e| e.format_with_input(&q))?;
        }
        Ok(CatalogSearchRequest {
            catalog_path: path,
            hub_uri: hub,
            catalog_id: None,
            query: q,
            min_rating: self.min_rating,
            flag: self.selected_flag.clone(),
            color_label: None,
            tag: self.selected_tag.clone(),
            collection: self.selected_collection.clone(),
            location: self.selected_location.clone(),
            limit: 200,
            ignore_locks: self.ignore_locks,
        })
    }

    pub fn build_convert_request(&self) -> Result<CatalogConvertRequest, String> {
        let src = self.convert_src.trim();
        if src.is_empty() {
            return Err("converter source path is required".to_owned());
        }
        let dst = self.convert_dst.trim();
        if dst.is_empty() && !self.dry_run {
            return Err("converter destination path is required (or enable Dry Run)".to_owned());
        }
        Ok(CatalogConvertRequest {
            src_path: src.to_owned(),
            dst_path: dst.to_owned(),
            from_fmt: self.from_fmt,
            to_fmt: self.to_fmt,
            dry_run: self.dry_run,
            ignore_locks: self.ignore_locks,
            allow_db_copy_write: self.allow_db_copy_write,
        })
    }

    pub fn build_sync_request(&self) -> Result<CatalogSyncRequest, String> {
        let path = self.catalog_path.trim();
        if path.is_empty() {
            return Err("checkout directory path is required to sync".to_owned());
        }
        Ok(CatalogSyncRequest {
            catalog_path: path.to_owned(),
            hub_uri: clean_opt(&self.sync_hub_uri),
        })
    }
}

fn clean_opt(s: &str) -> Option<String> {
    let t = s.trim();
    (!t.is_empty()).then(|| t.to_owned())
}
