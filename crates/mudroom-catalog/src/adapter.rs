use std::{
    fmt, fs,
    path::{Path, PathBuf},
};

use mudroom_core::{AssetId, EndpointUri, RelPath};
use serde::{Deserialize, Serialize};

use crate::{
    crdt::{CANONICAL_SCHEMA_VERSION, CanonicalCatalogSnapshot, CatalogState, HlcClock},
    error::{CatalogError, Result},
    model::{ActorId, AssetKey, LocationBinding},
    xmp::{DEFAULT_MAX_XMP_BYTES, SidecarNaming, XmpSidecar},
};

/// Explicit semantic fidelity classification for mapped catalog fields (`docs/ADAPTERS.md` §1.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FidelityTier {
    /// Exact semantic round-trip (e.g. star ratings, hierarchical keywords, timestamps, static albums).
    Lossless,
    /// Best-effort parametric mapping; original foreign settings stay preserved alongside Mudroom's recipe.
    Approximate,
    /// Unmapped / proprietary data preserved verbatim or surfaced as a diagnostic warning, never silently dropped.
    Passthrough,
}

impl FidelityTier {
    /// Short single-letter badge (`L`, `A`, `P`) used in summary tables.
    pub const fn short_code(self) -> &'static str {
        match self {
            Self::Lossless => "L",
            Self::Approximate => "A",
            Self::Passthrough => "P",
        }
    }

    /// Canonical lowercase label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Lossless => "lossless",
            Self::Approximate => "approximate",
            Self::Passthrough => "passthrough",
        }
    }
}

impl fmt::Display for FidelityTier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Direction of an adapter conversion operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConversionDirection {
    /// External format -> Mudroom canonical catalog.
    Import,
    /// Mudroom canonical catalog -> external format.
    Export,
}

/// Per-field fidelity diagnostic emitted during catalog import or export.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldDiagnostic {
    /// Fidelity tier of the conversion for this field.
    pub tier: FidelityTier,
    /// Source/target field or concept name (e.g. `"crs:Exposure2012"`, `"smart_collection"`).
    pub field: String,
    /// Optional affected asset digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_id: Option<AssetId>,
    /// Optional source or target path context.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Human-readable explanation.
    pub message: String,
}

/// Policy governing pick/reject flag translation across catalog ecosystems (`docs/ADAPTERS.md` §Judgment Calls #1).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PickRejectPolicy {
    /// Keep `mudroom:Flag` independent from `xmp:Rating` (`L` in `.lrcat` / `mudroom:Flag`).
    #[default]
    PreserveCanonicalFlag,
    /// Mirror `Flag::Reject` to `xmp:Rating = -1` (darktable convention) when rating is unrated/rejected.
    MirrorRejectToNegativeRating,
}

/// Policy governing how Capture One folders/tags map to canonical pick/reject flags (`docs/ADAPTERS.md` §Judgment Calls #1).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureOnePickMapping {
    /// Map Session `Selects` folder -> `Flag::Pick` and `Trash` folder -> `Flag::Reject` (`A`); leave color tags purely as labels.
    SelectsFolderOnly,
    /// Map Session `Selects` OR Green color tag (`4`) -> `Flag::Pick`, and `Trash` -> `Flag::Reject` (`A`).
    #[default]
    SelectsAndGreenColorTag,
    /// Never infer pick/reject from Capture One folders or color tags; honor explicit `mudroom:Flag` only.
    ExplicitFlagOnly,
}

/// Policy governing cross-app color label vocabulary mapping (`docs/ADAPTERS.md` §Judgment Calls #2).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColorLabelPolicy {
    /// Preserve standard canonical names (`Red`, `Orange`, `Yellow`, `Green`, `Blue`, `Pink`, `Purple`) and emit an `Approximate` warning when `Orange`/`Pink` target 5-color Lightroom.
    #[default]
    CanonicalVocabulary,
    /// Deterministically collapse Capture One 7-color `Orange -> Yellow` and `Pink -> Purple` when targeting 5-color vocabularies.
    StrictFiveColor,
    /// Preserve raw label strings verbatim without normalization or collapsing.
    PreserveRawString,
}

/// Policy governing physical folders / Capture One Sessions vs. logical collections (`docs/ADAPTERS.md` §Judgment Calls #3).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FolderCollectionPolicy {
    /// Keep physical storage paths strictly in `LocationBinding` and logical albums/sets/projects/groups in `Collection`.
    #[default]
    SeparateLocationsAndCollections,
    /// Additionally mirror physical folder/session hierarchies as virtual `Collection` nodes for cross-app browsing.
    MirrorFoldersAsCollections,
}

/// Policy governing virtual copies / Capture One variants (`docs/ADAPTERS.md` §Judgment Calls #4).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VirtualCopyPolicy {
    /// Group all virtual copies/variants under `base_asset_blake3` + `variant_id` and emit `mudroom:Variant` in XMP.
    #[default]
    MultiVariant,
    /// Export only the `master` variant to flat targets, emitting `Passthrough` warnings for omitted variants.
    FlattenMasterOnly,
}

/// Policy governing divergent `<stem>.xmp` vs `<file>.<ext>.xmp` sidecars (`docs/ADAPTERS.md` §Judgment Calls #5).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SidecarConflictPolicy {
    /// Surface a `ConflictRecord` whenever both sidecars exist for one asset and differ.
    #[default]
    FailOnDivergence,
    /// Prefer `<file>.<ext>.xmp` on divergence while recording a warning diagnostic.
    PreferFileWithExt,
    /// Prefer `<stem>.xmp` on divergence while recording a warning diagnostic.
    PreferStem,
}

/// Policy governing parametric edits vs. proprietary masks/layers/history (`docs/ADAPTERS.md` §Judgment Calls #6).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParametricEditPolicy {
    /// Map shared core global adjustments (`Approximate`) and preserve proprietary namespaces/XML verbatim (`Passthrough`).
    #[default]
    MapCoreApproximateAndPreservePassthrough,
    /// Skip parametric slider translation; preserve foreign adjustment payloads verbatim (`Passthrough`) only.
    PassthroughOnly,
}

/// Explicit cross-format semantic conversion policy (`docs/ADAPTERS.md` §Judgment Calls & Conversion Policy).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversionPolicy {
    /// Pick/reject flag handling across Lightroom, darktable, and XMP.
    pub pick_reject: PickRejectPolicy,
    /// Capture One `Selects` / Green tag / `Trash` culling inference.
    pub capture_one_pick: CaptureOnePickMapping,
    /// Cross-app color-label vocabulary normalization.
    pub color_labels: ColorLabelPolicy,
    /// Physical directories / Sessions vs. logical `Collection` nodes.
    pub folders_vs_collections: FolderCollectionPolicy,
    /// Multi-variant virtual copy handling vs. flat XMP.
    pub virtual_copies: VirtualCopyPolicy,
    /// `<stem>.xmp` vs. `<file>.<ext>.xmp` sidecar naming strategy.
    pub sidecar_naming: SidecarNaming,
    /// Handling when both `<stem>.xmp` and `<file>.<ext>.xmp` exist and diverge.
    pub sidecar_conflict: SidecarConflictPolicy,
    /// Parametric `EditDelta` translation vs. verbatim foreign passthrough.
    pub parametric_edits: ParametricEditPolicy,
}

impl Default for ConversionPolicy {
    fn default() -> Self {
        Self {
            pick_reject: PickRejectPolicy::default(),
            capture_one_pick: CaptureOnePickMapping::default(),
            color_labels: ColorLabelPolicy::default(),
            folders_vs_collections: FolderCollectionPolicy::default(),
            virtual_copies: VirtualCopyPolicy::default(),
            sidecar_naming: SidecarNaming::Auto,
            sidecar_conflict: SidecarConflictPolicy::default(),
            parametric_edits: ParametricEditPolicy::default(),
        }
    }
}

impl ConversionPolicy {
    /// Returns structured judgment-call documentation entries for the active policy configuration.
    pub fn judgment_call_notes(&self) -> Vec<JudgmentCallNote> {
        vec![
            JudgmentCallNote {
                topic: "pick_reject_flags".to_owned(),
                decision: format!("{:?} / {:?}", self.pick_reject, self.capture_one_pick),
                tier: FidelityTier::Approximate,
                rationale: "Canonical separates mudroom:Flag from xmp:Rating; Capture One infers Picks from Selects/Green tag unless ExplicitFlagOnly; XMP mirrors Reject->-1 only if configured.".to_owned(),
            },
            JudgmentCallNote {
                topic: "color_labels".to_owned(),
                decision: format!("{:?}", self.color_labels),
                tier: match self.color_labels {
                    ColorLabelPolicy::StrictFiveColor => FidelityTier::Approximate,
                    _ => FidelityTier::Lossless,
                },
                rationale: "Preserves 7-color Capture One names (Orange/Pink) in Canonical unless StrictFiveColor collapses Orange->Yellow and Pink->Purple for 5-color Lightroom.".to_owned(),
            },
            JudgmentCallNote {
                topic: "folders_vs_collections".to_owned(),
                decision: format!("{:?}", self.folders_vs_collections),
                tier: FidelityTier::Lossless,
                rationale: "Physical folders/Session directories bind to LocationBinding while Albums/Sets/Projects/Groups map to Collection.".to_owned(),
            },
            JudgmentCallNote {
                topic: "virtual_copies_variants".to_owned(),
                decision: format!("{:?}", self.virtual_copies),
                tier: match self.virtual_copies {
                    VirtualCopyPolicy::MultiVariant => FidelityTier::Lossless,
                    VirtualCopyPolicy::FlattenMasterOnly => FidelityTier::Approximate,
                },
                rationale: "Multi-variant recipes group under one base_asset_blake3 + variant_id and serialize via mudroom:Variant in XMP.".to_owned(),
            },
            JudgmentCallNote {
                topic: "sidecar_naming_collision_guard".to_owned(),
                decision: format!("{:?} / {:?}", self.sidecar_naming, self.sidecar_conflict),
                tier: FidelityTier::Lossless,
                rationale: "Defaults to <stem>.xmp and promotes stem-colliding RAW+JPEG pairs to <file>.<ext>.xmp without clobbering.".to_owned(),
            },
            JudgmentCallNote {
                topic: "parametric_edits_vs_passthrough".to_owned(),
                decision: format!("{:?}", self.parametric_edits),
                tier: FidelityTier::Approximate,
                rationale: "Core EV/WB/tone/crop parameters map approximately to EditDelta while proprietary crs:/cos layers/masks stay verbatim Passthrough.".to_owned(),
            },
        ]
    }
}

/// Machine-readable judgment-call decision recorded in [`ConversionReport`] for humans and agents.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JudgmentCallNote {
    /// Judgment-call topic key matching `docs/ADAPTERS.md` §Judgment Calls.
    pub topic: String,
    /// Selected policy rule / variant.
    pub decision: String,
    /// Effective semantic fidelity tier for this mapping.
    pub tier: FidelityTier,
    /// Concise rationale for humans and automated agents.
    pub rationale: String,
}

/// Explicit conflict surfaced during import/export (never silently clobbered).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictRecord {
    /// Relative path or identifier where conflict occurred.
    pub target: String,
    /// Optional asset ID if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset_id: Option<AssetId>,
    /// Conflicting field names.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<String>,
    /// Explanation of the conflict.
    pub message: String,
}

/// Structured report summarizing counts, conflicts, and per-field fidelity diagnostics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConversionReport {
    /// Adapter identifier (e.g. `"canonical_json"`, `"lightroom"`, `"capture_one"`).
    pub adapter_id: String,
    /// Import or export direction.
    pub direction: ConversionDirection,
    /// Whether this run was a dry-run without mutating target artifacts.
    pub dry_run: bool,
    /// Total assets inspected or processed.
    pub assets_processed: usize,
    /// Assets newly added.
    pub assets_created: usize,
    /// Existing assets updated.
    pub assets_updated: usize,
    /// Unchanged or ignored assets skipped.
    pub assets_skipped: usize,
    /// Collections processed.
    pub collections_processed: usize,
    /// Sidecars written (or planned in dry-run).
    pub sidecars_written: usize,
    /// Non-silent conflicts surfaced.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<ConflictRecord>,
    /// Field-level fidelity diagnostics.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diagnostics: Vec<FieldDiagnostic>,
    /// Non-fatal warnings.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// Active cross-format conversion policy applied during this run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<ConversionPolicy>,
    /// Explicit cross-format judgment-call notes emitted for humans and agents.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub judgment_calls: Vec<JudgmentCallNote>,
}

impl ConversionReport {
    /// Creates an empty report for `adapter_id` and `direction`.
    pub fn new(
        adapter_id: impl Into<String>,
        direction: ConversionDirection,
        dry_run: bool,
    ) -> Self {
        Self {
            adapter_id: adapter_id.into(),
            direction,
            dry_run,
            assets_processed: 0,
            assets_created: 0,
            assets_updated: 0,
            assets_skipped: 0,
            collections_processed: 0,
            sidecars_written: 0,
            conflicts: Vec::new(),
            diagnostics: Vec::new(),
            warnings: Vec::new(),
            policy: None,
            judgment_calls: Vec::new(),
        }
    }

    /// Records the active [`ConversionPolicy`] and populates its judgment-call notes.
    pub fn attach_policy(&mut self, policy: &ConversionPolicy) {
        self.policy = Some(policy.clone());
        self.judgment_calls = policy.judgment_call_notes();
    }

    /// Appends a [`FieldDiagnostic`].
    pub fn push_diagnostic(&mut self, diag: FieldDiagnostic) {
        self.diagnostics.push(diag);
    }

    /// Counts diagnostics matching `tier`.
    pub fn count_tier(&self, tier: FidelityTier) -> usize {
        self.diagnostics.iter().filter(|d| d.tier == tier).count()
    }
}

/// Input source descriptor passed to [`CatalogImporter`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportSource {
    /// Local filesystem file or directory (`.lrcat`, `.cocatalogdb`, `.mudroom.cat.json`, sidecar root).
    Path(PathBuf),
    /// Remote or local Mudroom endpoint URI.
    Uri(EndpointUri),
    /// In-memory single-file catalog payload.
    Bytes {
        /// Logical name or filename for diagnostics.
        name: String,
        /// Raw UTF-8 or binary bytes.
        data: Vec<u8>,
    },
    /// In-memory collection of `(rel_path, xml)` sidecar pairs.
    Sidecars(Vec<(RelPath, String)>),
}

/// Output target descriptor passed to [`CatalogExporter`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExportTarget {
    /// Local filesystem file or directory.
    Path(PathBuf),
    /// Remote or local Mudroom endpoint URI.
    Uri(EndpointUri),
    /// In-memory dry-run planning mode.
    DryRun,
}

/// Policy governing which Lightroom `.lrdata` preview caches to index/attach during import.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PreviewImportMode {
    /// Attach both Smart Preview DNGs (`LocationRole::SmartPreview`) and standard `.lrprev` JPEG previews (`LocationRole::PreviewCache`).
    #[default]
    All,
    /// Attach only Smart Preview DNGs (`<Catalog> Smart Previews.lrdata`).
    Smart,
    /// Attach only standard JPEG pyramid previews (`<Catalog> Previews.lrdata`).
    Standard,
    /// Skip all `.lrdata` preview indexing/attachment during import.
    None,
}

impl PreviewImportMode {
    /// Canonical lowercase label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Smart => "smart",
            Self::Standard => "standard",
            Self::None => "none",
        }
    }

    /// Returns `true` when Smart Previews (`.dng`) should be imported.
    pub const fn include_smart(self) -> bool {
        matches!(self, Self::All | Self::Smart)
    }

    /// Returns `true` when standard `.lrprev` JPEG previews should be imported.
    pub const fn include_standard(self) -> bool {
        matches!(self, Self::All | Self::Standard)
    }
}

/// Options controlling catalog import behavior.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportOptions {
    /// Actor identity stamped onto generated HLC events.
    pub actor_id: ActorId,
    /// Logical catalog ID assigned if the source does not carry one.
    pub catalog_id: String,
    /// Sidecar naming convention preference.
    pub sidecar_naming: SidecarNaming,
    /// Reconcile moved/duplicate assets by `blake3` when available.
    pub prefer_blake3_relink: bool,
    /// Emit `Lossless` diagnostics in addition to `Approximate`/`Passthrough`.
    pub include_lossless_diagnostics: bool,
    /// Override active lock-file rejection for read-only snapshot inspection (`--ignore-locks`).
    pub ignore_locks: bool,
    /// Which `.lrdata` preview caches to index and attach during import (`all`, `smart`, `standard`, `none`).
    #[serde(default)]
    pub previews: PreviewImportMode,
    /// Cross-format semantic conversion policy (`docs/ADAPTERS.md`).
    pub policy: ConversionPolicy,
}

impl ImportOptions {
    /// Constructs default import options for `actor_id` and `catalog_id`.
    pub fn new(actor_id: ActorId, catalog_id: impl Into<String>) -> Self {
        Self {
            actor_id,
            catalog_id: catalog_id.into(),
            sidecar_naming: SidecarNaming::Auto,
            prefer_blake3_relink: true,
            include_lossless_diagnostics: false,
            ignore_locks: false,
            previews: PreviewImportMode::All,
            policy: ConversionPolicy::default(),
        }
    }
}

/// Options controlling catalog export behavior.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportOptions {
    /// Target sidecar naming convention (`Stem` for Lightroom, `FileWithExt` for darktable/digiKam).
    pub sidecar_naming: SidecarNaming,
    /// When `true`, compute plan and fidelity report without mutating target files.
    pub dry_run: bool,
    /// Explicit opt-in required before writing a backup-verified foreign catalog DB copy.
    pub allow_db_copy_write: bool,
    /// Emit `Lossless` diagnostics in addition to `Approximate`/`Passthrough`.
    pub include_lossless_diagnostics: bool,
    /// Cross-format semantic conversion policy (`docs/ADAPTERS.md`).
    pub policy: ConversionPolicy,
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            sidecar_naming: SidecarNaming::Auto,
            dry_run: false,
            allow_db_copy_write: false,
            include_lossless_diagnostics: false,
            policy: ConversionPolicy::default(),
        }
    }
}

/// Result returned by [`CatalogImporter::import`].
#[derive(Debug, Clone, PartialEq)]
pub struct ImportOutput {
    /// Imported canonical CRDT catalog state.
    pub state: CatalogState,
    /// Structured fidelity and count report.
    pub report: ConversionReport,
}

/// Bidirectional importer contract implemented by external catalog adapters.
pub trait CatalogImporter: Send + Sync {
    /// Stable lowercase identifier for this adapter (e.g. `"lightroom"`, `"capture_one"`).
    fn format_id(&self) -> &'static str;

    /// Imports an external catalog/sidecar source into a canonical [`CatalogState`] + [`ConversionReport`].
    fn import(&self, source: &ImportSource, opts: &ImportOptions) -> Result<ImportOutput>;
}

/// Bidirectional exporter contract implemented by external catalog adapters.
pub trait CatalogExporter: Send + Sync {
    /// Stable lowercase identifier for this adapter.
    fn format_id(&self) -> &'static str;

    /// Exports a canonical [`CatalogState`] to `target`, returning a [`ConversionReport`].
    fn export(
        &self,
        catalog: &CatalogState,
        target: &ExportTarget,
        opts: &ExportOptions,
    ) -> Result<ConversionReport>;
}

/// Built-in lossless adapter for Mudroom's `.mudroom.cat.json` (`schema_version = 1`) interchange file.
#[derive(Debug, Default, Clone, Copy)]
pub struct CanonicalJsonAdapter;

impl CatalogImporter for CanonicalJsonAdapter {
    fn format_id(&self) -> &'static str {
        "canonical_json"
    }

    fn import(&self, source: &ImportSource, opts: &ImportOptions) -> Result<ImportOutput> {
        let snap = match source {
            ImportSource::Path(path) => CanonicalCatalogSnapshot::read_from_file(path)?,
            ImportSource::Bytes { data, .. } => {
                let s = std::str::from_utf8(data).map_err(|e| {
                    CatalogError::Json(format!("canonical catalog must be UTF-8: {e}"))
                })?;
                CanonicalCatalogSnapshot::from_json(s)?
            }
            _ => {
                return Err(CatalogError::invalid_field(
                    "source",
                    "canonical_json adapter requires a file Path or Bytes payload",
                ));
            }
        };

        let mut report = ConversionReport::new(
            CatalogImporter::format_id(self),
            ConversionDirection::Import,
            false,
        );
        report.attach_policy(&opts.policy);
        let assets = snap.state.active_assets();
        let cols = snap.state.active_collections();
        report.assets_processed = assets.len();
        report.assets_created = assets.len();
        report.collections_processed = cols.len();
        if opts.include_lossless_diagnostics {
            report.push_diagnostic(FieldDiagnostic {
                tier: FidelityTier::Lossless,
                field: format!("mudroom.cat.json@v{CANONICAL_SCHEMA_VERSION}"),
                asset_id: None,
                path: None,
                message: "full CRDT state, locations, tags, collections, and variants imported losslessly"
                    .to_owned(),
            });
        }
        Ok(ImportOutput {
            state: snap.state,
            report,
        })
    }
}

impl CatalogExporter for CanonicalJsonAdapter {
    fn format_id(&self) -> &'static str {
        "canonical_json"
    }

    fn export(
        &self,
        catalog: &CatalogState,
        target: &ExportTarget,
        opts: &ExportOptions,
    ) -> Result<ConversionReport> {
        let snap = CanonicalCatalogSnapshot::new(catalog.clone(), None)?;
        let dry_run = opts.dry_run || matches!(target, ExportTarget::DryRun);
        let mut report = ConversionReport::new(
            CatalogExporter::format_id(self),
            ConversionDirection::Export,
            dry_run,
        );
        report.attach_policy(&opts.policy);
        report.assets_processed = catalog.active_assets().len();
        report.collections_processed = catalog.active_collections().len();

        match target {
            ExportTarget::Path(path) if !dry_run => {
                snap.write_to_file(path)?;
            }
            ExportTarget::Path(_) | ExportTarget::DryRun => {
                let _ = snap.to_json()?;
            }
            ExportTarget::Uri(_) => {
                return Err(CatalogError::invalid_field(
                    "target",
                    "canonical_json adapter expects a local Path or DryRun target",
                ));
            }
        }

        if opts.include_lossless_diagnostics {
            report.push_diagnostic(FieldDiagnostic {
                tier: FidelityTier::Lossless,
                field: format!("mudroom.cat.json@v{CANONICAL_SCHEMA_VERSION}"),
                asset_id: None,
                path: None,
                message: "full CRDT state exported losslessly".to_owned(),
            });
        }
        Ok(report)
    }
}

/// Built-in lossless `.xmp` sidecar directory/bundle adapter supporting `<stem>.xmp` and `<file>.<ext>.xmp`.
#[derive(Debug, Default, Clone, Copy)]
pub struct XmpSidecarAdapter;

impl CatalogImporter for XmpSidecarAdapter {
    fn format_id(&self) -> &'static str {
        "xmp"
    }

    fn import(&self, source: &ImportSource, opts: &ImportOptions) -> Result<ImportOutput> {
        let mut state = CatalogState::new(opts.catalog_id.clone())?;
        let mut report = ConversionReport::new(
            CatalogImporter::format_id(self),
            ConversionDirection::Import,
            false,
        );
        report.attach_policy(&opts.policy);
        let now_ms = crate::common::now_unix_ms();
        let mut clock = HlcClock::new(opts.actor_id.clone(), now_ms);

        let mut items: Vec<(RelPath, String, Option<PathBuf>, Option<EndpointUri>)> = Vec::new();
        match source {
            ImportSource::Sidecars(pairs) => {
                for (rel, xml) in pairs {
                    items.push((rel.clone(), xml.clone(), None, None));
                }
            }
            ImportSource::Bytes { name, data } => {
                let xml = std::str::from_utf8(data)
                    .map_err(|e| CatalogError::InvalidXmp(format!("XMP must be UTF-8: {e}")))?;
                let rel = crate::common::sanitize_rel_path(name)?;
                items.push((rel, xml.to_owned(), None, None));
            }
            ImportSource::Path(path) => {
                if !path.exists() {
                    return Err(CatalogError::NotFound(format!(
                        "XMP source '{}' does not exist",
                        path.display()
                    )));
                }
                if path.is_file() {
                    let parent = path.parent().unwrap_or_else(|| Path::new("."));
                    let ep = crate::common::dir_endpoint_uri(parent)?;
                    let fname = path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .ok_or_else(|| CatalogError::InvalidPath("missing XMP filename".into()))?;
                    let rel = RelPath::parse(&fname)?;
                    let xml =
                        crate::error::read_limited_string(path, "XMP", DEFAULT_MAX_XMP_BYTES)?;
                    items.push((rel, xml, Some(path.clone()), Some(ep)));
                } else if crate::lightroom::is_lightroom_downloader_split_tree(path) {
                    crate::lightroom::import_lightroom_downloader_into_state(
                        path,
                        &mut state,
                        opts,
                        &mut report,
                    )?;
                    return Ok(ImportOutput { state, report });
                } else {
                    let ep = crate::common::dir_endpoint_uri(path)?;
                    let mut xmp_paths = Vec::new();
                    for entry in walkdir::WalkDir::new(path).follow_links(false) {
                        let entry = entry.map_err(|e| CatalogError::Io(e.to_string()))?;
                        if entry.file_type().is_file()
                            && entry
                                .path()
                                .extension()
                                .is_some_and(|ext| ext.eq_ignore_ascii_case("xmp"))
                        {
                            xmp_paths.push(entry.path().to_path_buf());
                        }
                    }
                    xmp_paths.sort();
                    for p in xmp_paths {
                        let rel_os = p
                            .strip_prefix(path)
                            .map_err(|e| CatalogError::Io(e.to_string()))?;
                        let rel = crate::common::sanitize_rel_path(&rel_os.to_string_lossy())?;
                        let xml =
                            crate::error::read_limited_string(&p, "XMP", DEFAULT_MAX_XMP_BYTES)?;
                        items.push((rel, xml, Some(p), Some(ep.clone())));
                    }
                }
            }
            ImportSource::Uri(_) => {
                return Err(CatalogError::invalid_field(
                    "source",
                    "xmp adapter expects a local Path, Sidecars, or Bytes source",
                ));
            }
        }

        for (rel, xml, disk_path, endpoint_uri) in items {
            let sidecar = XmpSidecar::parse(&xml)?;
            // Attempt to find a paired media file on disk if importing from a Path.
            let mut byte_len = None;
            let mut media_rel = rel.clone();
            let mut media_present = false;
            let mut hashed_id = None;
            let mut format = None;
            if let Some(ref xmp_file) = disk_path {
                let probe = crate::common::probe_xmp_paired_media(xmp_file, &rel, &sidecar)?;
                hashed_id = probe.asset_id;
                byte_len = probe.byte_len;
                media_rel = probe.media_rel;
                media_present = probe.present;
                format = probe.format;
            }

            let (asset_id, is_surrogate) = match (hashed_id, sidecar.asset_id) {
                (Some(h), _) => (h, false),
                (None, Some(id)) => (id, false),
                (None, None) => {
                    let id = crate::common::offline_surrogate_id("xmp", rel.as_str());
                    report.push_diagnostic(FieldDiagnostic {
                        tier: FidelityTier::Passthrough,
                        field: "mudroom:Blake3".to_owned(),
                        asset_id: Some(id),
                        path: Some(rel.to_string()),
                        message: "no physical media or mudroom:Blake3 in sidecar; assigned deterministic offline surrogate ID".to_owned(),
                    });
                    (id, true)
                }
            };

            let location = endpoint_uri.map(|ep| LocationBinding {
                endpoint_uri: ep,
                rel_path: media_rel,
                role: crate::model::LocationRole::Original,
                present: media_present,
                byte_len,
                mtime_ns: None,
                sidecar_path: Some(rel.clone()),
                sidecar_blake3: Some(AssetId(blake3::hash(xml.as_bytes()))),
            });

            let is_new = !state.assets.contains_key(&AssetKey(asset_id));
            crate::common::apply_sidecar_to_state(
                &mut state,
                &mut clock,
                now_ms,
                crate::common::ImportedAssetInfo {
                    asset_id,
                    byte_len,
                    format,
                    pair_key: None,
                    location,
                },
                &sidecar,
            )?;
            if is_surrogate {
                crate::common::mark_asset_surrogate(&mut state, &mut clock, now_ms, asset_id)?;
            }
            report.assets_processed += 1;
            if is_new {
                report.assets_created += 1;
            } else {
                report.assets_updated += 1;
            }
            if !sidecar.foreign_attrs.is_empty()
                || !sidecar.foreign_children.is_empty()
                || !sidecar.foreign_descriptions.is_empty()
            {
                report.push_diagnostic(FieldDiagnostic {
                    tier: FidelityTier::Passthrough,
                    field: "foreign_xml".to_owned(),
                    asset_id: Some(asset_id),
                    path: Some(rel.to_string()),
                    message: "preserved foreign XMP namespaces/subtrees verbatim".to_owned(),
                });
            }
        }

        Ok(ImportOutput { state, report })
    }
}

impl CatalogExporter for XmpSidecarAdapter {
    fn format_id(&self) -> &'static str {
        "xmp"
    }

    fn export(
        &self,
        catalog: &CatalogState,
        target: &ExportTarget,
        opts: &ExportOptions,
    ) -> Result<ConversionReport> {
        let dry_run = opts.dry_run || matches!(target, ExportTarget::DryRun);
        let mut report = ConversionReport::new(
            CatalogExporter::format_id(self),
            ConversionDirection::Export,
            dry_run,
        );
        report.attach_policy(&opts.policy);
        let root_dir = match target {
            ExportTarget::Path(p) => Some(p.as_path()),
            ExportTarget::DryRun => None,
            ExportTarget::Uri(_) => {
                return Err(CatalogError::invalid_field(
                    "target",
                    "xmp adapter expects a local Path or DryRun target",
                ));
            }
        };
        let mut eff_opts = opts.clone();
        eff_opts.dry_run = dry_run;
        let _ = crate::common::export_assets_to_xmp_dir(
            catalog,
            root_dir,
            &eff_opts,
            false,
            |_, _, _| Ok(()),
            &mut report,
        )?;
        Ok(report)
    }
}

/// Supported catalog formats in Mudroom's star-topology converter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogFormat {
    /// Mudroom canonical CRDT snapshot (`.mudroom.cat.json` / `.json`).
    Canonical,
    /// Adobe Lightroom Classic (`.lrcat` or `<stem>.xmp` `crs:` tree).
    Lightroom,
    /// Capture One / Phase One (`.cocatalogdb`, `.cosessiondb`, `.cos`, `.eip`, `<stem>.xmp`).
    CaptureOne,
    /// darktable (`library.db` + `data.db` or `<file>.<ext>.xmp` + `_NN` duplicates).
    Darktable,
    /// digiKam (`digikam4.db` or `<file>.<ext>.xmp` / `<stem>.xmp`).
    DigiKam,
    /// Camera Bits Photo Mechanic (`<stem>.xmp` with IPTC stationery & `photoshop:Urgency`).
    PhotoMechanic,
    /// Apple Photos (`.photoslibrary` read-only or export manifest + `.xmp`/`.aae` bundle).
    ApplePhotos,
    /// Standard `.xmp` sidecar directory or single `.xmp` file.
    Xmp,
}

impl CatalogFormat {
    /// Canonical lowercase format identifier.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Canonical => "canonical",
            Self::Lightroom => "lightroom",
            Self::CaptureOne => "capture_one",
            Self::Darktable => "darktable",
            Self::DigiKam => "digikam",
            Self::PhotoMechanic => "photo_mechanic",
            Self::ApplePhotos => "apple_photos",
            Self::Xmp => "xmp",
        }
    }

    /// Infers [`CatalogFormat`] from a filesystem path extension or bundle contents.
    pub fn infer_from_path(path: &Path) -> Result<Self> {
        let lower_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        if lower_name == crate::apple_photos::APPLE_PHOTOS_MANIFEST_NAME {
            return Ok(Self::ApplePhotos);
        }
        if lower_name.ends_with(".mudroom.cat.json") || lower_name.ends_with(".json") {
            return Ok(Self::Canonical);
        }
        if lower_name == "library.db" {
            return Ok(Self::Darktable);
        }
        if lower_name == "digikam4.db" {
            return Ok(Self::DigiKam);
        }
        if lower_name == "photos.sqlite" {
            return Ok(Self::ApplePhotos);
        }
        if lower_name == "managed catalog.mcat" {
            return Ok(Self::Lightroom);
        }
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        match ext.as_str() {
            "lrcat" | "lrlibrary" | "lrdata" | "mcat" => Ok(Self::Lightroom),
            "cocatalogdb" | "cosessiondb" | "cos" | "eip" => Ok(Self::CaptureOne),
            "photoslibrary" => Ok(Self::ApplePhotos),
            "xmp" => Ok(Self::Xmp),
            _ if path.is_dir() => {
                if let Ok(rd) = fs::read_dir(path) {
                    let mut names: Vec<String> = rd
                        .flatten()
                        .filter_map(|e| e.file_name().to_str().map(str::to_ascii_lowercase))
                        .collect();
                    names.sort();
                    for name in names {
                        if name.ends_with(".lrcat")
                            || name.ends_with(".lrlibrary")
                            || name.ends_with(".lrdata")
                            || name == "managed catalog.mcat"
                        {
                            return Ok(Self::Lightroom);
                        }
                        if name.ends_with(".cocatalogdb") || name.ends_with(".cosessiondb") {
                            return Ok(Self::CaptureOne);
                        }
                        if name == "library.db" {
                            return Ok(Self::Darktable);
                        }
                        if name == "digikam4.db" {
                            return Ok(Self::DigiKam);
                        }
                        if name == crate::apple_photos::APPLE_PHOTOS_MANIFEST_NAME {
                            return Ok(Self::ApplePhotos);
                        }
                    }
                }
                if path.join("database").join("Photos.sqlite").is_file()
                    || path.join("Photos.sqlite").is_file()
                {
                    return Ok(Self::ApplePhotos);
                }
                if path.join("CaptureOne").is_dir() {
                    return Ok(Self::CaptureOne);
                }
                if crate::lightroom::is_lrlibrary_dir(path)
                    || crate::lightroom::is_lightroom_downloader_dir(path)
                {
                    return Ok(Self::Lightroom);
                }
                Ok(Self::Xmp)
            }
            _ => Err(CatalogError::invalid_field(
                "format",
                format!(
                    "could not infer catalog format from '{}'; specify --from / --to explicitly",
                    path.display()
                ),
            )),
        }
    }
}

impl std::str::FromStr for CatalogFormat {
    type Err = CatalogError;
    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "canonical" | "canonical_json" | "mudroom" | "json" => Ok(Self::Canonical),
            "lightroom"
            | "lr"
            | "lrcat"
            | "lrlibrary"
            | "lrdata"
            | "lightroom-downloader"
            | "lightroom_downloader"
            | "lightroom-cloud"
            | "lightroom_cloud" => Ok(Self::Lightroom),
            "capture_one" | "capture-one" | "captureone" | "c1" | "eip" | "cos" => {
                Ok(Self::CaptureOne)
            }
            "darktable" | "dt" => Ok(Self::Darktable),
            "digikam" | "digi_kam" | "digi-kam" | "dk" => Ok(Self::DigiKam),
            "photo_mechanic" | "photo-mechanic" | "photomechanic" | "pm" => Ok(Self::PhotoMechanic),
            "apple_photos" | "apple-photos" | "applephotos" | "photos" | "photoslibrary" => {
                Ok(Self::ApplePhotos)
            }
            "xmp" | "sidecar" => Ok(Self::Xmp),
            other => Err(CatalogError::invalid_field(
                "format",
                format!(
                    "unknown catalog format '{other}' (expected canonical, lightroom, capture-one, darktable, digikam, photo-mechanic, apple-photos, or xmp)"
                ),
            )),
        }
    }
}

impl fmt::Display for CatalogFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Combined import + export report emitted by star-topology conversion (`convert_catalog`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StarConversionReport {
    /// Source catalog format.
    pub source_format: CatalogFormat,
    /// Target catalog format.
    pub target_format: CatalogFormat,
    /// Canonical catalog ID.
    pub catalog_id: String,
    /// Import stage report.
    pub import: ConversionReport,
    /// Export stage report.
    pub export: ConversionReport,
}

/// Imports a catalog from `src_path` using `src_fmt`.
pub fn import_with_format(
    src_fmt: CatalogFormat,
    src_path: &Path,
    opts: &ImportOptions,
) -> Result<ImportOutput> {
    let source = ImportSource::Path(src_path.to_path_buf());
    match src_fmt {
        CatalogFormat::Canonical => CanonicalJsonAdapter.import(&source, opts),
        CatalogFormat::Lightroom => crate::lightroom::LightroomAdapter.import(&source, opts),
        CatalogFormat::CaptureOne => crate::capture_one::CaptureOneAdapter.import(&source, opts),
        CatalogFormat::Darktable => crate::darktable::DarktableAdapter.import(&source, opts),
        CatalogFormat::DigiKam => crate::digikam::DigiKamAdapter.import(&source, opts),
        CatalogFormat::PhotoMechanic => {
            crate::photo_mechanic::PhotoMechanicAdapter.import(&source, opts)
        }
        CatalogFormat::ApplePhotos => crate::apple_photos::ApplePhotosAdapter.import(&source, opts),
        CatalogFormat::Xmp => XmpSidecarAdapter.import(&source, opts),
    }
}

/// Exports `catalog` to `dst_path` using `dst_fmt`.
pub fn export_with_format(
    dst_fmt: CatalogFormat,
    catalog: &CatalogState,
    dst_path: &Path,
    opts: &ExportOptions,
) -> Result<ConversionReport> {
    let target = ExportTarget::Path(dst_path.to_path_buf());
    match dst_fmt {
        CatalogFormat::Canonical => CanonicalJsonAdapter.export(catalog, &target, opts),
        CatalogFormat::Lightroom => {
            crate::lightroom::LightroomAdapter.export(catalog, &target, opts)
        }
        CatalogFormat::CaptureOne => {
            crate::capture_one::CaptureOneAdapter.export(catalog, &target, opts)
        }
        CatalogFormat::Darktable => {
            crate::darktable::DarktableAdapter.export(catalog, &target, opts)
        }
        CatalogFormat::DigiKam => crate::digikam::DigiKamAdapter.export(catalog, &target, opts),
        CatalogFormat::PhotoMechanic => {
            crate::photo_mechanic::PhotoMechanicAdapter.export(catalog, &target, opts)
        }
        CatalogFormat::ApplePhotos => {
            crate::apple_photos::ApplePhotosAdapter.export(catalog, &target, opts)
        }
        CatalogFormat::Xmp => XmpSidecarAdapter.export(catalog, &target, opts),
    }
}

/// Performs star-topology conversion (`src_fmt -> Mudroom Canonical -> dst_fmt`).
pub fn convert_catalog(
    src_fmt: CatalogFormat,
    src_path: &Path,
    dst_fmt: CatalogFormat,
    dst_path: &Path,
    import_opts: &ImportOptions,
    export_opts: &ExportOptions,
) -> Result<(CatalogState, StarConversionReport)> {
    if !export_opts.dry_run {
        let same_path = match (fs::canonicalize(src_path), fs::canonicalize(dst_path)) {
            (Ok(s), Ok(d)) => s == d,
            _ => std::path::absolute(src_path).ok() == std::path::absolute(dst_path).ok(),
        };
        let is_foreign_db_export = matches!(
            dst_fmt,
            CatalogFormat::Lightroom
                | CatalogFormat::CaptureOne
                | CatalogFormat::Darktable
                | CatalogFormat::DigiKam
                | CatalogFormat::ApplePhotos
                | CatalogFormat::Canonical
        ) && dst_path.extension().and_then(|e| e.to_str()).is_some_and(
            |e| {
                matches!(
                    e.to_ascii_lowercase().as_str(),
                    "lrcat"
                        | "cocatalogdb"
                        | "cosessiondb"
                        | "cos"
                        | "db"
                        | "sqlite"
                        | "sqlite3"
                        | "photoslibrary"
                        | "json"
                )
            },
        );
        if same_path && (is_foreign_db_export || src_path.is_file()) {
            return Err(CatalogError::Conflict(format!(
                "refusing to overwrite source catalog '{}' in place; export to a distinct destination path",
                dst_path.display()
            )));
        }
    }
    let imported = import_with_format(src_fmt, src_path, import_opts)?;
    let export_report = export_with_format(dst_fmt, &imported.state, dst_path, export_opts)?;
    let report = StarConversionReport {
        source_format: src_fmt,
        target_format: dst_fmt,
        catalog_id: imported.state.catalog_id.clone(),
        import: imported.report,
        export: export_report,
    };
    Ok((imported.state, report))
}
