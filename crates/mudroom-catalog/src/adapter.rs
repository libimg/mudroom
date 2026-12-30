use std::{fmt, path::PathBuf};

use mudroom_core::{AssetId, EndpointUri, RelPath};
use serde::{Deserialize, Serialize};

use crate::{
    crdt::{CANONICAL_SCHEMA_VERSION, CanonicalCatalogSnapshot, CatalogState},
    error::{CatalogError, Result},
    model::ActorId,
    xmp::SidecarNaming,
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
        }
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
}

impl Default for ExportOptions {
    fn default() -> Self {
        Self {
            sidecar_naming: SidecarNaming::Auto,
            dry_run: false,
            allow_db_copy_write: false,
            include_lossless_diagnostics: false,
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
