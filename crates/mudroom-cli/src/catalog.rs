use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use clap::{Args, Subcommand, ValueEnum};
use mudroom_catalog::{
    ActorId, CanonicalCatalogSnapshot, CaptureOnePickMapping, CatalogFormat, CatalogState,
    ColorLabelPolicy, ConversionPolicy, ConversionReport, ExportOptions, FidelityTier,
    FolderCollectionPolicy, ImportOptions, ParametricEditPolicy, PickRejectPolicy,
    SidecarConflictPolicy, SidecarNaming, VirtualCopyPolicy, convert_catalog, import_with_format,
};
use serde::Serialize;

use crate::emit;

#[derive(Args)]
pub(crate) struct CatalogArgs {
    #[command(subcommand)]
    pub cmd: CatalogCmd,
}

#[derive(Subcommand)]
pub(crate) enum CatalogCmd {
    /// Inspect a catalog (.mudroom.cat.json, .lrcat, .cocatalogdb, .cosessiondb, .eip, .cos, .xmp) read-only.
    Inspect(InspectArgs),
    /// Initialize a new empty canonical .mudroom.cat.json catalog file.
    Init(InitArgs),
    /// Convert a catalog across formats via Mudroom Canonical (canonical <-> lightroom <-> capture-one <-> xmp).
    Convert(ConvertArgs),
    /// Merge two or more catalogs deterministically using HLC/CRDT state.
    Merge(MergeArgs),
    /// Verify catalog invariants, schema, and sidecar conflict status read-only.
    Verify(VerifyArgs),
}

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
pub(crate) enum SidecarNamingArg {
    #[default]
    Auto,
    Stem,
    FileWithExt,
}

impl From<SidecarNamingArg> for SidecarNaming {
    fn from(v: SidecarNamingArg) -> Self {
        match v {
            SidecarNamingArg::Auto => Self::Auto,
            SidecarNamingArg::Stem => Self::Stem,
            SidecarNamingArg::FileWithExt => Self::FileWithExt,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
pub(crate) enum PickPolicyArg {
    #[default]
    Preserve,
    MirrorReject,
}

impl From<PickPolicyArg> for PickRejectPolicy {
    fn from(v: PickPolicyArg) -> Self {
        match v {
            PickPolicyArg::Preserve => Self::PreserveCanonicalFlag,
            PickPolicyArg::MirrorReject => Self::MirrorRejectToNegativeRating,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
pub(crate) enum C1PickArg {
    #[default]
    SelectsAndGreen,
    SelectsOnly,
    Explicit,
}

impl From<C1PickArg> for CaptureOnePickMapping {
    fn from(v: C1PickArg) -> Self {
        match v {
            C1PickArg::SelectsAndGreen => Self::SelectsAndGreenColorTag,
            C1PickArg::SelectsOnly => Self::SelectsFolderOnly,
            C1PickArg::Explicit => Self::ExplicitFlagOnly,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
pub(crate) enum ColorPolicyArg {
    #[default]
    Canonical,
    StrictFive,
    Raw,
}

impl From<ColorPolicyArg> for ColorLabelPolicy {
    fn from(v: ColorPolicyArg) -> Self {
        match v {
            ColorPolicyArg::Canonical => Self::CanonicalVocabulary,
            ColorPolicyArg::StrictFive => Self::StrictFiveColor,
            ColorPolicyArg::Raw => Self::PreserveRawString,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
pub(crate) enum VirtualCopyArg {
    #[default]
    MultiVariant,
    FlattenMaster,
}

impl From<VirtualCopyArg> for VirtualCopyPolicy {
    fn from(v: VirtualCopyArg) -> Self {
        match v {
            VirtualCopyArg::MultiVariant => Self::MultiVariant,
            VirtualCopyArg::FlattenMaster => Self::FlattenMasterOnly,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
pub(crate) enum EditPolicyArg {
    #[default]
    Approximate,
    PassthroughOnly,
}

impl From<EditPolicyArg> for ParametricEditPolicy {
    fn from(v: EditPolicyArg) -> Self {
        match v {
            EditPolicyArg::Approximate => Self::MapCoreApproximateAndPreservePassthrough,
            EditPolicyArg::PassthroughOnly => Self::PassthroughOnly,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
pub(crate) enum SidecarConflictArg {
    #[default]
    Fail,
    PreferFileWithExt,
    PreferStem,
}

impl From<SidecarConflictArg> for SidecarConflictPolicy {
    fn from(v: SidecarConflictArg) -> Self {
        match v {
            SidecarConflictArg::Fail => Self::FailOnDivergence,
            SidecarConflictArg::PreferFileWithExt => Self::PreferFileWithExt,
            SidecarConflictArg::PreferStem => Self::PreferStem,
        }
    }
}

#[derive(Args, Default)]
pub(crate) struct PolicyArgs {
    #[arg(long, value_enum, default_value_t = SidecarNamingArg::Auto)]
    sidecar_naming: SidecarNamingArg,
    #[arg(long, value_enum, default_value_t = PickPolicyArg::Preserve)]
    pick_policy: PickPolicyArg,
    #[arg(long, value_enum, default_value_t = C1PickArg::SelectsAndGreen)]
    c1_pick: C1PickArg,
    #[arg(long, value_enum, default_value_t = ColorPolicyArg::Canonical)]
    color_policy: ColorPolicyArg,
    #[arg(long, value_enum, default_value_t = VirtualCopyArg::MultiVariant)]
    virtual_copies: VirtualCopyArg,
    #[arg(long, value_enum, default_value_t = EditPolicyArg::Approximate)]
    edits: EditPolicyArg,
    #[arg(long)]
    mirror_folders_as_collections: bool,
    #[arg(long, value_enum, default_value_t = SidecarConflictArg::Fail)]
    sidecar_conflict: SidecarConflictArg,
}

impl PolicyArgs {
    fn build(&self) -> ConversionPolicy {
        ConversionPolicy {
            pick_reject: self.pick_policy.into(),
            capture_one_pick: self.c1_pick.into(),
            color_labels: self.color_policy.into(),
            folders_vs_collections: if self.mirror_folders_as_collections {
                FolderCollectionPolicy::MirrorFoldersAsCollections
            } else {
                FolderCollectionPolicy::SeparateLocationsAndCollections
            },
            virtual_copies: self.virtual_copies.into(),
            sidecar_naming: self.sidecar_naming.into(),
            sidecar_conflict: self.sidecar_conflict.into(),
            parametric_edits: self.edits.into(),
        }
    }
}

#[derive(Args)]
pub(crate) struct InspectArgs {
    /// Catalog file or directory path.
    path: PathBuf,
    /// Override inferred source format (canonical, lightroom, capture-one, xmp).
    #[arg(long)]
    from: Option<CatalogFormat>,
    /// Bypass active SQLite lock files using a read-only snapshot copy.
    #[arg(long)]
    ignore_locks: bool,
    #[arg(long, default_value = "mudroom-cli")]
    actor: String,
    #[arg(long)]
    catalog_id: Option<String>,
    #[command(flatten)]
    policy: PolicyArgs,
}

#[derive(Args)]
pub(crate) struct InitArgs {
    /// Destination path for the new .mudroom.cat.json catalog.
    path: PathBuf,
    #[arg(long)]
    catalog_id: Option<String>,
    /// Overwrite an existing file.
    #[arg(long)]
    force: bool,
}

#[derive(Args)]
pub(crate) struct ConvertArgs {
    /// Source catalog file or directory.
    src: PathBuf,
    /// Destination catalog file or directory.
    dst: PathBuf,
    /// Override inferred source format (canonical, lightroom, capture-one, xmp).
    #[arg(long)]
    from: Option<CatalogFormat>,
    /// Override inferred destination format (canonical, lightroom, capture-one, xmp).
    #[arg(long)]
    to: Option<CatalogFormat>,
    /// Plan conversion and emit ConversionReport without writing target files.
    #[arg(long)]
    dry_run: bool,
    /// Bypass active SQLite lock files using a read-only snapshot copy.
    #[arg(long)]
    ignore_locks: bool,
    /// Allow writing a backup-verified foreign catalog SQLite copy (.lrcat / .cocatalogdb) or .cos tree.
    #[arg(long)]
    allow_db_copy_write: bool,
    #[arg(long, default_value = "mudroom-cli")]
    actor: String,
    #[arg(long)]
    catalog_id: Option<String>,
    #[command(flatten)]
    policy: PolicyArgs,
}

#[derive(Args)]
pub(crate) struct MergeArgs {
    /// Base catalog path.
    base: PathBuf,
    /// Additional catalog paths to merge into base.
    #[arg(required = true)]
    others: Vec<PathBuf>,
    /// Output canonical .mudroom.cat.json path.
    #[arg(long)]
    out: PathBuf,
    /// Override inferred format for all inputs (otherwise inferred per path).
    #[arg(long)]
    from: Option<CatalogFormat>,
    #[arg(long)]
    ignore_locks: bool,
    #[arg(long)]
    dry_run: bool,
    #[arg(long, default_value = "mudroom-cli")]
    actor: String,
    #[arg(long)]
    catalog_id: Option<String>,
}

#[derive(Args)]
pub(crate) struct VerifyArgs {
    /// Catalog file or directory path to verify.
    path: PathBuf,
    /// Override inferred format (canonical, lightroom, capture-one, xmp).
    #[arg(long)]
    from: Option<CatalogFormat>,
    #[arg(long)]
    ignore_locks: bool,
    /// Fail if any warnings or conflicts are present.
    #[arg(long)]
    strict: bool,
    #[arg(long, default_value = "mudroom-cli")]
    actor: String,
    #[arg(long)]
    catalog_id: Option<String>,
}

#[derive(Serialize)]
struct InspectReport {
    format: CatalogFormat,
    catalog_id: String,
    assets: usize,
    collections: usize,
    variants: usize,
    tags: usize,
    report: ConversionReport,
}

#[derive(Serialize)]
struct InitReport {
    path: PathBuf,
    catalog_id: String,
    schema_version: u32,
}

#[derive(Serialize)]
struct MergeReport {
    out: PathBuf,
    dry_run: bool,
    catalog_id: String,
    sources_merged: usize,
    assets: usize,
    collections: usize,
    imports: Vec<ConversionReport>,
}

#[derive(Serialize)]
struct VerifyReport {
    ok: bool,
    format: CatalogFormat,
    catalog_id: String,
    assets: usize,
    collections: usize,
    conflicts: usize,
    warnings: usize,
    validation_error: Option<String>,
    report: ConversionReport,
}

pub(crate) fn cmd_catalog(args: CatalogArgs, json: bool) -> Result<()> {
    match args.cmd {
        CatalogCmd::Inspect(a) => cmd_inspect(a, json),
        CatalogCmd::Init(a) => cmd_init(a, json),
        CatalogCmd::Convert(a) => cmd_convert(a, json),
        CatalogCmd::Merge(a) => cmd_merge(a, json),
        CatalogCmd::Verify(a) => cmd_verify(a, json),
    }
}

fn default_catalog_id(path: &Path) -> String {
    path.file_stem()
        .and_then(|s| s.to_str())
        .map(|s| s.trim_end_matches(".mudroom.cat").trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("mudroom")
        .to_owned()
}

fn infer_target_format(path: &Path) -> Result<CatalogFormat> {
    if !path.exists() && path.extension().is_none() {
        return Ok(CatalogFormat::Xmp);
    }
    Ok(CatalogFormat::infer_from_path(path)?)
}

fn cmd_inspect(a: InspectArgs, json: bool) -> Result<()> {
    let fmt = match a.from {
        Some(f) => f,
        None => CatalogFormat::infer_from_path(&a.path)?,
    };
    let actor = ActorId::parse(&a.actor)?;
    let cat_id = a.catalog_id.unwrap_or_else(|| default_catalog_id(&a.path));
    let mut opts = ImportOptions::new(actor, cat_id);
    opts.ignore_locks = a.ignore_locks;
    opts.policy = a.policy.build();
    opts.sidecar_naming = opts.policy.sidecar_naming;

    let out = import_with_format(fmt, &a.path, &opts)?;
    let assets = out.state.active_assets();
    let cols = out.state.active_collections();
    let variants: usize = assets.iter().map(|asst| asst.variants.len().max(1)).sum();
    let tags: usize = assets.iter().map(|asst| asst.metadata.tags.len()).sum();

    let summary = InspectReport {
        format: fmt,
        catalog_id: out.state.catalog_id.clone(),
        assets: assets.len(),
        collections: cols.len(),
        variants,
        tags,
        report: out.report,
    };

    emit(json, &summary, || {
        println!(
            "format={} catalog_id={} assets={} collections={} variants={} tags={} diagnostics(L={} A={} P={}) conflicts={} warnings={}",
            summary.format,
            summary.catalog_id,
            summary.assets,
            summary.collections,
            summary.variants,
            summary.tags,
            summary.report.count_tier(FidelityTier::Lossless),
            summary.report.count_tier(FidelityTier::Approximate),
            summary.report.count_tier(FidelityTier::Passthrough),
            summary.report.conflicts.len(),
            summary.report.warnings.len(),
        );
    })
}

fn cmd_init(a: InitArgs, json: bool) -> Result<()> {
    if a.path.exists() && !a.force {
        bail!(
            "refusing to overwrite existing catalog '{}' (pass --force to replace)",
            a.path.display()
        );
    }
    let cat_id = a.catalog_id.unwrap_or_else(|| default_catalog_id(&a.path));
    let state = CatalogState::new(cat_id.clone())?;
    let snap = CanonicalCatalogSnapshot::new(state, None)?;
    snap.write_to_file(&a.path)?;

    let rep = InitReport {
        path: a.path,
        catalog_id: cat_id,
        schema_version: snap.schema_version,
    };
    emit(json, &rep, || {
        println!(
            "initialized canonical catalog '{}' (id={}, schema_version={})",
            rep.path.display(),
            rep.catalog_id,
            rep.schema_version
        );
    })
}

fn cmd_convert(a: ConvertArgs, json: bool) -> Result<()> {
    let src_fmt = match a.from {
        Some(f) => f,
        None => CatalogFormat::infer_from_path(&a.src)?,
    };
    let dst_fmt = match a.to {
        Some(f) => f,
        None => infer_target_format(&a.dst)?,
    };
    let actor = ActorId::parse(&a.actor)?;
    let cat_id = a.catalog_id.unwrap_or_else(|| default_catalog_id(&a.src));
    let policy = a.policy.build();

    let mut import_opts = ImportOptions::new(actor, cat_id);
    import_opts.ignore_locks = a.ignore_locks;
    import_opts.sidecar_naming = policy.sidecar_naming;
    import_opts.policy = policy.clone();

    let export_opts = ExportOptions {
        sidecar_naming: policy.sidecar_naming,
        dry_run: a.dry_run,
        allow_db_copy_write: a.allow_db_copy_write,
        include_lossless_diagnostics: false,
        policy,
    };

    let (_state, report) =
        convert_catalog(src_fmt, &a.src, dst_fmt, &a.dst, &import_opts, &export_opts)?;

    emit(json, &report, || {
        println!(
            "converted {} -> {} (catalog_id={}, dry_run={}): imported={}, exported_sidecars={}, diagnostics(import L/A/P={}/{}/{}, export L/A/P={}/{}/{}), judgment_calls={}",
            report.source_format,
            report.target_format,
            report.catalog_id,
            report.export.dry_run,
            report.import.assets_processed,
            report.export.sidecars_written,
            report.import.count_tier(FidelityTier::Lossless),
            report.import.count_tier(FidelityTier::Approximate),
            report.import.count_tier(FidelityTier::Passthrough),
            report.export.count_tier(FidelityTier::Lossless),
            report.export.count_tier(FidelityTier::Approximate),
            report.export.count_tier(FidelityTier::Passthrough),
            report.export.judgment_calls.len(),
        );
    })
}

fn cmd_merge(a: MergeArgs, json: bool) -> Result<()> {
    let actor = ActorId::parse(&a.actor)?;
    let cat_id = a.catalog_id.unwrap_or_else(|| default_catalog_id(&a.base));

    let mut imports = Vec::new();
    let base_fmt = match a.from {
        Some(f) => f,
        None => CatalogFormat::infer_from_path(&a.base)?,
    };
    let mut base_opts = ImportOptions::new(actor.clone(), cat_id.clone());
    base_opts.ignore_locks = a.ignore_locks;
    let base_out = import_with_format(base_fmt, &a.base, &base_opts)?;
    let mut merged = base_out.state;
    imports.push(base_out.report);

    for other in &a.others {
        let fmt = match a.from {
            Some(f) => f,
            None => CatalogFormat::infer_from_path(other)?,
        };
        let mut opts = ImportOptions::new(actor.clone(), cat_id.clone());
        opts.ignore_locks = a.ignore_locks;
        let out = import_with_format(fmt, other, &opts)?;
        merged.merge(&out.state);
        imports.push(out.report);
    }

    merged.validate()?;
    let snap = CanonicalCatalogSnapshot::new(merged.clone(), None)?;
    if !a.dry_run {
        snap.write_to_file(&a.out)?;
    }

    let rep = MergeReport {
        out: a.out,
        dry_run: a.dry_run,
        catalog_id: merged.catalog_id.clone(),
        sources_merged: imports.len(),
        assets: merged.active_assets().len(),
        collections: merged.active_collections().len(),
        imports,
    };
    emit(json, &rep, || {
        println!(
            "merged {} catalogs into '{}' (dry_run={}): assets={} collections={}",
            rep.sources_merged,
            rep.out.display(),
            rep.dry_run,
            rep.assets,
            rep.collections
        );
    })
}

fn cmd_verify(a: VerifyArgs, json: bool) -> Result<()> {
    let fmt = match a.from {
        Some(f) => f,
        None => CatalogFormat::infer_from_path(&a.path)?,
    };
    let actor = ActorId::parse(&a.actor)?;
    let cat_id = a.catalog_id.unwrap_or_else(|| default_catalog_id(&a.path));
    let mut opts = ImportOptions::new(actor, cat_id);
    opts.ignore_locks = a.ignore_locks;

    let out = import_with_format(fmt, &a.path, &opts)?;
    let validation_error = out.state.validate().err().map(|e| e.to_string());
    let valid = validation_error.is_none();
    let conflicts = out.report.conflicts.len();
    let warnings = out.report.warnings.len();
    let ok = valid && conflicts == 0 && (!a.strict || warnings == 0);

    let rep = VerifyReport {
        ok,
        format: fmt,
        catalog_id: out.state.catalog_id.clone(),
        assets: out.state.active_assets().len(),
        collections: out.state.active_collections().len(),
        conflicts,
        warnings,
        validation_error,
        report: out.report,
    };

    emit(json, &rep, || {
        println!(
            "verify ok={} format={} assets={} collections={} conflicts={} warnings={}{}",
            rep.ok,
            rep.format,
            rep.assets,
            rep.collections,
            rep.conflicts,
            rep.warnings,
            rep.validation_error
                .as_deref()
                .map_or_else(String::new, |e| format!(" validation_error={e}")),
        );
    })?;
    if !rep.ok {
        bail!(
            "catalog verification failed (conflicts={}, warnings={}, validation_error={})",
            rep.conflicts,
            rep.warnings,
            rep.validation_error.as_deref().unwrap_or("none"),
        );
    }
    Ok(())
}
