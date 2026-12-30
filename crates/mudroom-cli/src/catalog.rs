use std::{
    path::{Path, PathBuf},
    time::Instant,
};

use anyhow::{Result, anyhow, bail};
use clap::{Args, Subcommand, ValueEnum};
use mudroom_catalog::{
    ActorId, CanonicalCatalogSnapshot, CaptureOnePickMapping, CatalogCheckout, CatalogFormat,
    CatalogSearchQuery, CatalogState, CatalogStore, CheckoutInitOptions, CheckoutMode,
    ColorLabelPolicy, ConversionPolicy, ConversionReport, ExportOptions, FidelityTier, Flag,
    FolderCollectionPolicy, ImportOptions, ParametricEditPolicy, PickRejectPolicy,
    PostgresCatalogStore, PostgresHubConfig, SidecarConflictPolicy, SidecarNaming,
    SqliteCatalogStore, TransportCatalogStore, VirtualCopyPolicy, convert_catalog,
    import_with_format, redact_uri_credentials, sync_with_events,
};
use mudroom_core::{CloudConfig, EndpointUri, MudroomConfig, NasConfig};
use mudroom_transport::HttpConfig;
use serde::Serialize;

use crate::{
    config::{ConfigArgs, load_cfg},
    doctor::Redactor,
    emit,
};

#[derive(Args)]
pub(crate) struct CatalogArgs {
    #[command(subcommand)]
    pub cmd: CatalogCmd,
}

#[derive(Subcommand)]
pub(crate) enum CatalogCmd {
    /// Inspect a catalog (.mudroom.cat.json, .lrcat, .cocatalogdb, .cosessiondb, .eip, .cos, darktable library.db, digikam4.db, .photoslibrary, apple_photos_manifest.json, .xmp) read-only.
    Inspect(InspectArgs),
    /// Initialize a new empty canonical .mudroom.cat.json catalog file.
    Init(InitArgs),
    /// Convert a catalog across formats via Mudroom Canonical (canonical, lightroom, capture-one, darktable, digikam, photo-mechanic, apple-photos, xmp).
    Convert(ConvertArgs),
    /// Merge two or more catalogs deterministically using HLC/CRDT state.
    Merge(MergeArgs),
    /// Verify catalog invariants, schema, and sidecar conflict status read-only.
    Verify(VerifyArgs),
    /// Search catalog metadata via disposable SQLite WAL+FTS5 cache or remote Postgres/Transport hub.
    Search(SearchArgs),
    /// Create a local online or offline field checkout from a Postgres or Transport hub (or local seed).
    Checkout(CheckoutArgs),
    /// Bidirectionally sync a local checkout with a Postgres or Transport hub using HLC/CRDT events.
    Sync(SyncArgs),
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
    /// Override inferred source format (canonical, lightroom, capture-one, darktable, digikam, photo-mechanic, apple-photos, xmp).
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
    /// Override inferred source format (canonical, lightroom, capture-one, darktable, digikam, photo-mechanic, apple-photos, xmp).
    #[arg(long)]
    from: Option<CatalogFormat>,
    /// Override inferred destination format (canonical, lightroom, capture-one, darktable, digikam, photo-mechanic, apple-photos, xmp).
    #[arg(long)]
    to: Option<CatalogFormat>,
    /// Plan conversion and emit ConversionReport without writing target files.
    #[arg(long)]
    dry_run: bool,
    /// Bypass active SQLite lock files using a read-only snapshot copy.
    #[arg(long)]
    ignore_locks: bool,
    /// Allow writing a backup-verified foreign catalog SQLite copy (.lrcat / .cocatalogdb / library.db / digikam4.db) or .cos tree.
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
    /// Override inferred format (canonical, lightroom, capture-one, darktable, digikam, photo-mechanic, apple-photos, xmp).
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

#[derive(Args)]
pub(crate) struct SearchArgs {
    /// Free-text query matching asset IDs, filenames, titles, captions, tags, collections, locations, and camera/lens.
    #[arg(default_value = "")]
    query: String,
    /// Optional catalog file, checkout directory, or foreign catalog path.
    #[arg(long)]
    catalog: Option<PathBuf>,
    /// Override inferred format for --catalog.
    #[arg(long)]
    from: Option<CatalogFormat>,
    /// Path to disposable SQLite WAL+FTS5 cache file.
    #[arg(long)]
    cache_db: Option<PathBuf>,
    /// Remote hub URI (postgres://... or mudroom-transport endpoint) to query directly or seed cache.
    #[arg(long)]
    hub: Option<String>,
    /// Environment variable name holding the Postgres password (avoids secrets in URI/CLI args).
    #[arg(long)]
    pg_password_env: Option<String>,
    /// Force rebuild of the SQLite WAL+FTS5 cache before running the search.
    #[arg(long)]
    rebuild: bool,
    /// Bypass active SQLite lock files when reading a foreign catalog source.
    #[arg(long)]
    ignore_locks: bool,
    /// Minimum star rating filter (-1..=5).
    #[arg(
        long,
        allow_negative_numbers = true,
        value_parser = clap::value_parser!(i8).range(-1..=5)
    )]
    min_rating: Option<i8>,
    /// Filter by pick/reject flag (none, pick, reject).
    #[arg(long)]
    flag: Option<Flag>,
    /// Filter by color label.
    #[arg(long)]
    color_label: Option<String>,
    /// Filter by hierarchical tag prefix (e.g. "Trip|Japan").
    #[arg(long)]
    tag: Option<String>,
    /// Filter by collection name or ID.
    #[arg(long)]
    collection: Option<String>,
    /// Maximum hits to return (1..=10000).
    #[arg(long, default_value_t = 200)]
    limit: usize,
    #[arg(long, default_value = "mudroom-cli")]
    actor: String,
    #[arg(long)]
    catalog_id: Option<String>,
    #[command(flatten)]
    cfg: ConfigArgs,
}

#[derive(Args)]
pub(crate) struct CheckoutArgs {
    /// Local checkout directory path.
    dest: PathBuf,
    /// Remote hub URI (postgres://... or file:// / smb:// / s3:// / sftp:// endpoint).
    #[arg(long)]
    hub: Option<String>,
    /// Optional local catalog file or directory to seed an offline checkout when --hub is omitted.
    #[arg(long, conflicts_with = "hub")]
    source: Option<PathBuf>,
    /// Override inferred format for --source.
    #[arg(long)]
    from: Option<CatalogFormat>,
    /// Explicit path for the disposable SQLite WAL+FTS5 cache file.
    #[arg(long)]
    cache_db: Option<PathBuf>,
    /// Initialize checkout in explicit offline field mode.
    #[arg(long)]
    offline: bool,
    /// Overwrite an existing checkout directory.
    #[arg(long)]
    force: bool,
    /// Environment variable name holding the Postgres password.
    #[arg(long)]
    pg_password_env: Option<String>,
    #[arg(long)]
    ignore_locks: bool,
    #[arg(long, default_value = "mudroom-cli")]
    actor: String,
    #[arg(long)]
    catalog_id: Option<String>,
    #[command(flatten)]
    cfg: ConfigArgs,
}

#[derive(Args)]
pub(crate) struct SyncArgs {
    /// Local checkout directory containing manifest.json.
    path: PathBuf,
    /// Remote hub URI override (postgres://... or mudroom-transport endpoint).
    #[arg(long)]
    hub: Option<String>,
    /// Explicit path for the disposable SQLite WAL+FTS5 cache file.
    #[arg(long)]
    cache_db: Option<PathBuf>,
    /// Environment variable name holding the Postgres password.
    #[arg(long)]
    pg_password_env: Option<String>,
    #[command(flatten)]
    cfg: ConfigArgs,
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

#[derive(Serialize)]
struct SearchReport {
    backend: String,
    catalog_id: String,
    query: String,
    total: usize,
    elapsed_us: u64,
    hits: Vec<mudroom_catalog::CatalogSearchHit>,
}

#[derive(Serialize)]
struct CheckoutReport {
    root_dir: PathBuf,
    cache_db_path: PathBuf,
    catalog_id: String,
    mode: CheckoutMode,
    actor_id: ActorId,
    hub_uri: Option<String>,
    pending_local_events: usize,
    total_events: usize,
    assets: usize,
    collections: usize,
}

#[derive(Serialize)]
struct SyncCliReport {
    root_dir: PathBuf,
    hub_uri: String,
    mode: CheckoutMode,
    catalog_id: String,
    pushed_events: usize,
    pulled_events: usize,
    pending_local_events: usize,
    local_assets: usize,
    remote_assets: usize,
    local_collections: usize,
    remote_collections: usize,
    converged: bool,
}

pub(crate) fn cmd_catalog(args: CatalogArgs, json: bool) -> Result<()> {
    match args.cmd {
        CatalogCmd::Inspect(a) => cmd_inspect(a, json),
        CatalogCmd::Init(a) => cmd_init(a, json),
        CatalogCmd::Convert(a) => cmd_convert(a, json),
        CatalogCmd::Merge(a) => cmd_merge(a, json),
        CatalogCmd::Verify(a) => cmd_verify(a, json),
        CatalogCmd::Search(a) => {
            let loaded = load_cfg(&a.cfg).ok().map(|l| l.config);
            let redactor =
                build_catalog_redactor(loaded.as_ref(), a.pg_password_env.as_deref(), None);
            cmd_search(a, json).map_err(|e| anyhow!("{}", redactor.scrub(&e.to_string())))
        }
        CatalogCmd::Checkout(a) => {
            let loaded = load_cfg(&a.cfg).ok().map(|l| l.config);
            let redactor =
                build_catalog_redactor(loaded.as_ref(), a.pg_password_env.as_deref(), None);
            cmd_checkout(a, json).map_err(|e| anyhow!("{}", redactor.scrub(&e.to_string())))
        }
        CatalogCmd::Sync(a) => {
            let loaded = load_cfg(&a.cfg).ok().map(|l| l.config);
            let manifest_env = CatalogCheckout::open(&a.path, a.cache_db.clone())
                .ok()
                .and_then(|c| c.manifest().pg_password_env.clone());
            let redactor = build_catalog_redactor(
                loaded.as_ref(),
                a.pg_password_env.as_deref(),
                manifest_env.as_deref(),
            );
            cmd_sync(a, json).map_err(|e| anyhow!("{}", redactor.scrub(&e.to_string())))
        }
    }
}

fn build_catalog_redactor(
    cfg: Option<&MudroomConfig>,
    pg_password_env: Option<&str>,
    manifest_pg_env: Option<&str>,
) -> Redactor {
    let mut extra: Vec<&str> = Vec::new();
    if let Some(s) = pg_password_env.map(str::trim).filter(|s| !s.is_empty()) {
        extra.push(s);
    }
    if let Some(s) = manifest_pg_env.map(str::trim).filter(|s| !s.is_empty()) {
        extra.push(s);
    }
    let default_cloud = CloudConfig::default();
    let default_nas = NasConfig::default();
    let cloud = cfg.map_or(&default_cloud, |c| &c.cloud);
    let nas = cfg.map_or(&default_nas, |c| &c.nas);
    Redactor::from_parts(cloud, nas, None, &extra, &|k| std::env::var(k).ok())
}

fn is_postgres_uri(uri: &str) -> bool {
    let low = uri.trim().to_ascii_lowercase();
    low.starts_with("postgres://") || low.starts_with("postgresql://")
}

fn open_remote_hub(
    uri: &str,
    catalog_id: &str,
    pg_password_env: Option<&str>,
    cfg: &MudroomConfig,
    readonly: bool,
) -> Result<(Box<dyn CatalogStore>, String)> {
    let redacted = redact_uri_credentials(uri);
    if is_postgres_uri(uri) {
        let pg_cfg = PostgresHubConfig::parse(uri, catalog_id, pg_password_env)?;
        let store = if readonly {
            PostgresCatalogStore::connect_readonly(pg_cfg)?
        } else {
            PostgresCatalogStore::connect(pg_cfg)?
        };
        Ok((Box::new(store), redacted))
    } else {
        let ep = EndpointUri::parse(uri)?;
        let store = TransportCatalogStore::open_with(
            &ep,
            catalog_id,
            &HttpConfig::default(),
            &cfg.cloud,
            &cfg.nas,
        )?;
        Ok((Box::new(store), redacted))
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

fn import_catalog_state_for_search(
    path: &Path,
    from: Option<CatalogFormat>,
    actor: ActorId,
    catalog_id: String,
    ignore_locks: bool,
) -> Result<CatalogState> {
    let fmt = match from {
        Some(f) => f,
        None => CatalogFormat::infer_from_path(path)?,
    };
    let mut opts = ImportOptions::new(actor, catalog_id);
    opts.ignore_locks = ignore_locks;
    Ok(import_with_format(fmt, path, &opts)?.state)
}

fn cmd_search(a: SearchArgs, json: bool) -> Result<()> {
    let started = Instant::now();
    let actor = ActorId::parse(&a.actor)?;
    let query = CatalogSearchQuery {
        text: a.query.clone(),
        min_rating: a.min_rating,
        flag: a.flag,
        color_label: a.color_label.clone(),
        tag: a.tag.clone(),
        collection: a.collection.clone(),
        limit: a.limit,
    };

    let (backend, catalog_id, hits) = if let Some(ref cat_path) = a.catalog {
        if cat_path.is_dir()
            && cat_path
                .join(mudroom_catalog::CATALOG_MANIFEST_NAME)
                .is_file()
        {
            let checkout = CatalogCheckout::open(cat_path, a.cache_db.clone())?;
            let store = if a.rebuild {
                checkout.rebuild_cache()?
            } else {
                checkout.open_or_rebuild_cache()?
            };
            let cid = store.catalog_id()?;
            let hits = store.search_with_query(&query)?;
            ("sqlite_fts5".to_owned(), cid, hits)
        } else {
            let cat_id = a
                .catalog_id
                .clone()
                .unwrap_or_else(|| default_catalog_id(cat_path));
            let store = match &a.cache_db {
                Some(db_path) if db_path.is_file() && !a.rebuild => {
                    SqliteCatalogStore::open(db_path)?
                }
                Some(db_path) => {
                    let state = import_catalog_state_for_search(
                        cat_path,
                        a.from,
                        actor,
                        cat_id,
                        a.ignore_locks,
                    )?;
                    let s = SqliteCatalogStore::open(db_path)?;
                    s.rebuild_from_state(&state)?;
                    s
                }
                None => {
                    let state = import_catalog_state_for_search(
                        cat_path,
                        a.from,
                        actor,
                        cat_id,
                        a.ignore_locks,
                    )?;
                    let s = SqliteCatalogStore::open_in_memory()?;
                    s.rebuild_from_state(&state)?;
                    s
                }
            };
            let cid = store.catalog_id()?;
            let hits = store.search_with_query(&query)?;
            ("sqlite_fts5".to_owned(), cid, hits)
        }
    } else if let Some(ref db_path) = a.cache_db {
        if db_path.is_file() && !a.rebuild {
            let store = SqliteCatalogStore::open(db_path)?;
            let cid = store.catalog_id()?;
            let hits = store.search_with_query(&query)?;
            ("sqlite_fts5".to_owned(), cid, hits)
        } else if let Some(ref hub_uri) = a.hub {
            let cfg = load_cfg(&a.cfg)?.config;
            let cat_id = a.catalog_id.clone().unwrap_or_else(|| "mudroom".to_owned());
            let (remote, _) =
                open_remote_hub(hub_uri, &cat_id, a.pg_password_env.as_deref(), &cfg, true)?;
            let state = remote.load_state()?;
            let events = remote.pull_events_since(&Default::default())?;
            let store = SqliteCatalogStore::open(db_path)?;
            store.rebuild_from_state_and_events(&state, &events)?;
            let cid = store.catalog_id()?;
            let hits = store.search_with_query(&query)?;
            ("sqlite_fts5".to_owned(), cid, hits)
        } else if db_path.is_file() && a.rebuild {
            bail!(
                "cannot rebuild cache database '{}' without --catalog or --hub",
                db_path.display()
            );
        } else {
            bail!(
                "cache database '{}' does not exist; supply --catalog or --hub to build it",
                db_path.display()
            );
        }
    } else if let Some(ref hub_uri) = a.hub {
        let cfg = load_cfg(&a.cfg)?.config;
        let cat_id = a.catalog_id.clone().unwrap_or_else(|| "mudroom".to_owned());
        let (remote, _) =
            open_remote_hub(hub_uri, &cat_id, a.pg_password_env.as_deref(), &cfg, true)?;
        let cid = remote.catalog_id()?;
        let hits = remote.search_with_query(&query)?;
        let backend_name = if is_postgres_uri(hub_uri) {
            "postgres"
        } else {
            "transport"
        };
        (backend_name.to_owned(), cid, hits)
    } else {
        bail!("specify --catalog, --cache-db, or --hub to search");
    };

    let elapsed_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
    let rep = SearchReport {
        backend,
        catalog_id,
        query: a.query,
        total: hits.len(),
        elapsed_us,
        hits,
    };
    emit(json, &rep, || {
        println!(
            "search backend={} catalog_id={} hits={} elapsed_us={}",
            rep.backend, rep.catalog_id, rep.total, rep.elapsed_us
        );
        for h in &rep.hits {
            println!(
                "  {} rating={} flag={} title={:?} files={:?} tags={:?}",
                h.asset_id.short_hex_8(),
                h.rating,
                h.flag,
                h.title,
                h.filenames,
                h.tags.iter().map(|t| t.as_str()).collect::<Vec<_>>()
            );
        }
    })
}

fn cmd_checkout(a: CheckoutArgs, json: bool) -> Result<()> {
    let actor = ActorId::parse(&a.actor)?;
    let mode = if a.offline || a.hub.is_none() {
        CheckoutMode::Offline
    } else {
        CheckoutMode::Online
    };

    let (cat_id, initial_state, initial_events, redacted_hub, seeded_from_hub) =
        if let Some(ref hub_uri) = a.hub {
            let cfg = load_cfg(&a.cfg)?.config;
            let cid = a.catalog_id.clone().unwrap_or_else(|| "mudroom".to_owned());
            let (remote, redacted) =
                open_remote_hub(hub_uri, &cid, a.pg_password_env.as_deref(), &cfg, false)?;
            let state = remote.load_state()?;
            let events = remote.pull_events_since(&Default::default())?;
            let eff_cid = if state.catalog_id.is_empty() {
                cid
            } else {
                state.catalog_id.clone()
            };
            (eff_cid, state, events, Some(redacted), true)
        } else if let Some(ref src_path) = a.source {
            let cid = a
                .catalog_id
                .clone()
                .unwrap_or_else(|| default_catalog_id(src_path));
            let imported = import_catalog_state_for_search(
                src_path,
                a.from,
                actor.clone(),
                cid.clone(),
                a.ignore_locks,
            )?;
            let eff_cid = if imported.catalog_id.is_empty() {
                cid
            } else {
                imported.catalog_id.clone()
            };
            let seed_events = imported.to_seed_events_now(&actor)?;
            (
                eff_cid.clone(),
                CatalogState::new(eff_cid)?,
                seed_events,
                None,
                false,
            )
        } else {
            let cid = a
                .catalog_id
                .clone()
                .unwrap_or_else(|| default_catalog_id(&a.dest));
            let state = CatalogState::new(cid.clone())?;
            (cid, state, Vec::new(), None, false)
        };

    let checkout = CatalogCheckout::init(
        &a.dest,
        CheckoutInitOptions {
            cache_db_path: a.cache_db,
            catalog_id: cat_id,
            actor_id: actor,
            mode,
            hub_uri: redacted_hub,
            pg_password_env: a.pg_password_env,
            seeded_from_hub,
            force: a.force,
        },
        &initial_state,
        &initial_events,
    )?;

    let status = checkout.status()?;
    let rep = CheckoutReport {
        root_dir: checkout.root_dir().to_path_buf(),
        cache_db_path: status.cache_db_path,
        catalog_id: status.catalog_id,
        mode: status.mode,
        actor_id: status.actor_id,
        hub_uri: status.hub_uri,
        pending_local_events: status.pending_local_events,
        total_events: status.total_events,
        assets: status.assets,
        collections: status.collections,
    };
    emit(json, &rep, || {
        println!(
            "checkout dir='{}' mode={} catalog_id={} actor={} assets={} collections={} pending_events={} hub={}",
            rep.root_dir.display(),
            rep.mode.as_str(),
            rep.catalog_id,
            rep.actor_id,
            rep.assets,
            rep.collections,
            rep.pending_local_events,
            rep.hub_uri.as_deref().unwrap_or("none"),
        );
    })
}

fn cmd_sync(a: SyncArgs, json: bool) -> Result<()> {
    let cfg = load_cfg(&a.cfg)?.config;
    let mut checkout = CatalogCheckout::open(&a.path, a.cache_db)?;
    let hub_uri = a
        .hub
        .as_deref()
        .or(checkout.manifest().hub_uri.as_deref())
        .ok_or_else(|| anyhow!("no hub URI configured in checkout manifest; pass --hub <URI>"))?
        .to_owned();
    let pg_env = a
        .pg_password_env
        .as_deref()
        .or(checkout.manifest().pg_password_env.as_deref())
        .map(str::to_owned);

    if is_postgres_uri(&hub_uri) && hub_uri.contains("[REDACTED]") && pg_env.is_none() {
        bail!(
            "manifest hub URI '{}' has redacted credentials; pass --pg-password-env or --hub <URI> to authenticate",
            redact_uri_credentials(&hub_uri)
        );
    }

    // Ensure disposable SQLite cache reflects any local events/<actor>.ndjson edits before syncing.
    let cache = checkout.rebuild_cache()?;

    let (remote, redacted_hub) = open_remote_hub(
        &hub_uri,
        &checkout.manifest().catalog_id,
        pg_env.as_deref(),
        &cfg,
        false,
    )?;
    let detail = sync_with_events(&cache, remote.as_ref())?;
    checkout.record_synced(
        &detail.pushed_events,
        &detail.pulled_events,
        &detail.remote_watermarks,
    )?;
    let status_after = checkout.status()?;
    let report = detail.report;

    let rep = SyncCliReport {
        root_dir: checkout.root_dir().to_path_buf(),
        hub_uri: redacted_hub,
        mode: status_after.mode,
        catalog_id: report.catalog_id,
        pushed_events: report.pushed_events,
        pulled_events: report.pulled_events,
        pending_local_events: status_after.pending_local_events,
        local_assets: report.local_assets,
        remote_assets: report.remote_assets,
        local_collections: report.local_collections,
        remote_collections: report.remote_collections,
        converged: report.converged,
    };
    emit(json, &rep, || {
        println!(
            "synced dir='{}' hub={} catalog_id={} pushed={} pulled={} pending={} assets={} collections={} converged={}",
            rep.root_dir.display(),
            rep.hub_uri,
            rep.catalog_id,
            rep.pushed_events,
            rep.pulled_events,
            rep.pending_local_events,
            rep.local_assets,
            rep.local_collections,
            rep.converged,
        );
    })
}
