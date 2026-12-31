use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, Subcommand, ValueEnum};
use mudroom_catalog::{
    ActorId, CanonicalCatalogSnapshot, CaptureOnePickMapping, CatalogEvent, CatalogFormat,
    CatalogOp, CatalogPredicateQuery, CatalogState, CatalogStore, CollectionId, CollectionKind,
    CollectionRole, ColorLabel, ColorLabelPolicy, ConversionPolicy, ConversionReport,
    EditConflictPolicy, ExportOptions, FidelityTier, Flag, FolderCollectionPolicy, HlcClock,
    ImportOptions, IngestOptions, LibraryInitOptions, LibraryMergeOptions, LibraryMigrateOptions,
    LibrarySplitOptions, LibraryStatus, LibraryStore, LinkSuggestionStatus, LocationRole,
    MatchOptions, MigrateTarget, MirrorDirection, MirrorSyncReport, ParametricEditPolicy,
    PickRejectPolicy, PreviewImportMode, ProjectedTagSource, Rating, RejectReason, RelinkOptions,
    RepoRemoteRecord, SearchSort, SidecarConflictPolicy, SidecarNaming, SmartPredicate, SplitMode,
    SqliteCatalogStore, TagKey, TagKind, TagPath, TagProvenance, TagValue,
    TypedTagProvenanceAction, VirtualCopyPolicy, clone_from_remote, convert_catalog,
    explain_sqlite_predicate_sql, gc_store, import_with_format, ingest_paths_into_state,
    load_remote_store_state, local_sqlite_path_for, project_asset_typed_tags,
    promote_asset_in_state, pull_from_remote, relink_catalog_paths, resolve_library_path,
    resolve_link_suggestion, search_catalog_state_with_predicate,
};
use mudroom_core::{
    AssetId, CloudConfig, EndpointUri, MudroomConfig, NasConfig, RepoBackendKind, RepoRemote,
    RepoRole, RepoSyncStatus, parse_query, parse_timestamp_utc_ms, redact_uri_credentials,
};
use serde::Serialize;

use crate::config::{ConfigArgs, load_cfg};
use crate::doctor::Redactor;
use crate::edit::{CatalogTarget, now_utc_ms};
use crate::emit;
use crate::style::{Spinner, Theme};

const LIBRARY_EXAMPLES: &str = "\
Examples:
  mud lib init
  mud lib init s3://studio-archive/mudroom-lib ./studio/library.sqlite
  mud lib status --verify --json
  mud lib remote add origin s3://studio-archive/mudroom-lib --auth-env AWS_SECRET_ACCESS_KEY
  mud lib sync --all
  mud lib sync --rebind-prefix file:///Volumes/Old=file:///mnt/nas --dry-run
  mud lib import ./card --relink
  mud lib export \"rating:>=4 flag:pick\" --to ./out --format jpeg
  mud lib convert ./shoot.lrcat ./out --to capture-one --dry-run
  mud lib query \"rating:>=4 flag:pick\" --rate 5 --tag +Selects";

#[derive(Args)]
#[command(after_help = LIBRARY_EXAMPLES)]
pub(crate) struct LibraryArgs {
    /// Override Library SQLite path (defaults to `MUDROOM_LIBRARY` -> `./.mudroom/library.sqlite` -> `[library].library_path` -> `$XDG_DATA_HOME/mudroom/library.sqlite`).
    #[arg(long, visible_alias = "lib", global = true, value_name = "PATH")]
    pub library: Option<PathBuf>,
    #[command(flatten)]
    pub cfg: ConfigArgs,
    #[command(subcommand)]
    pub cmd: LibraryCmd,
}

#[derive(Subcommand)]
pub(crate) enum LibraryCmd {
    /// Initialize, open, or clone a local SQLite Library (`library.sqlite` + sibling `local.sqlite`).
    Init(InitArgs),
    /// Show Library identity, paths, asset/remote counts, and verify invariants (`--verify`).
    Status(StatusArgs),
    /// Manage sync remotes (`add`, `list`/`ls`, `remove`/`rm`).
    Remote(RemoteArgs),
    /// Bidirectionally sync op-files (`--push`, `--pull`, `--compact`, `--from`, `--rebind-prefix`, `--split-out`).
    Sync(SyncArgs),
    /// Incrementally ingest or relink media with 3-tier matching (`--relink`, `--promote`, `--confirm-link`).
    Import(ImportArgs),
    /// Render and export edited assets to JPEG, PNG, or TIFF.
    Export(ExportArgs),
    /// Inspect (`--inspect`) or convert external third-party catalog formats (Lightroom, Capture One, darktable, digiKam, Photo Mechanic, Apple Photos, XMP, Canonical).
    Convert(ConvertArgs),
    /// Search assets with the unified DSL and apply query-scoped metadata, tag, collection, or people updates.
    Query(Box<QueryArgs>),
}

#[derive(Args)]
pub(crate) struct InitArgs {
    /// Optional Library path to initialize/open, or remote URI (`file://`, `s3://`, ...) to clone from.
    target: Option<String>,
    /// Optional destination `library.sqlite` path when cloning from a positional remote URI.
    dest: Option<PathBuf>,
    /// Remote Library URI to clone from (when `<TARGET>` or `--library` specifies the local destination).
    #[arg(long)]
    from: Option<String>,
    /// Logical library ID (default: mudroom).
    #[arg(long, alias = "catalog-id")]
    id: Option<String>,
    /// Device actor ID for CRDT events and op-file partitioning.
    #[arg(long)]
    actor: Option<String>,
    /// Remote name to register when cloning.
    #[arg(long, default_value = "origin")]
    remote_name: String,
    /// Open an existing Library if present instead of failing.
    #[arg(long)]
    open: bool,
    /// Overwrite an existing Library SQLite or canonical file.
    #[arg(long)]
    force: bool,
}

#[derive(Args, Default)]
pub(crate) struct StatusArgs {
    /// Optional Library or external file path to inspect/verify (overrides `--library`).
    path: Option<PathBuf>,
    /// Check remote ahead/behind status for a specific remote.
    #[arg(long)]
    remote: Option<String>,
    /// Skip remote reachability probes (local-only status).
    #[arg(long)]
    offline: bool,
    /// Verify Library CRDT/state invariants and sidecar conflict status read-only.
    #[arg(long)]
    verify: bool,
    /// With `--verify`: fail if any warnings or conflicts are present.
    #[arg(long)]
    strict: bool,
    /// With `--verify`: override inferred external format.
    #[arg(long)]
    from: Option<CatalogFormat>,
    /// With `--verify`: bypass active SQLite lock files using a read-only snapshot copy.
    #[arg(long)]
    ignore_locks: bool,
    #[arg(long, default_value = "mudroom-cli")]
    actor: String,
    #[arg(long, alias = "catalog-id")]
    id: Option<String>,
}

#[derive(Args)]
pub(crate) struct RemoteArgs {
    #[command(subcommand)]
    pub cmd: RemoteCmd,
}

#[derive(Subcommand)]
pub(crate) enum RemoteCmd {
    /// Register or update a named Library remote.
    Add {
        name: String,
        uri: String,
        #[arg(long, alias = "catalog-id")]
        id: Option<String>,
        #[arg(long, value_enum, default_value_t = RepoRoleArg::ReadWriteMirror)]
        role: RepoRoleArg,
        /// Environment variable holding password/token (never plaintext secrets).
        #[arg(long)]
        auth_env: Option<String>,
        #[arg(long)]
        auto_sync: bool,
        #[arg(long, default_value_t = 100)]
        priority: u16,
    },
    /// List configured Library remotes.
    #[command(visible_alias = "ls")]
    List,
    /// Remove a configured Library remote.
    #[command(visible_alias = "rm")]
    Remove { name: String },
}

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
pub(crate) enum RepoRoleArg {
    PrimaryHub,
    #[default]
    ReadWriteMirror,
    ReadOnlyMirror,
}

impl From<RepoRoleArg> for RepoRole {
    fn from(v: RepoRoleArg) -> Self {
        match v {
            RepoRoleArg::PrimaryHub => Self::PrimaryHub,
            RepoRoleArg::ReadWriteMirror => Self::ReadWriteMirror,
            RepoRoleArg::ReadOnlyMirror => Self::ReadOnlyMirror,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
pub(crate) enum EditConflictArg {
    #[default]
    PreserveVirtualCopy,
    HlcLww,
}

impl From<EditConflictArg> for EditConflictPolicy {
    fn from(v: EditConflictArg) -> Self {
        match v {
            EditConflictArg::PreserveVirtualCopy => Self::PreserveAsVirtualCopy,
            EditConflictArg::HlcLww => Self::HlcLww,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
pub(crate) enum SplitModeArg {
    #[default]
    CheckoutSlice,
    ArchiveExtract,
}

impl From<SplitModeArg> for SplitMode {
    fn from(v: SplitModeArg) -> Self {
        match v {
            SplitModeArg::CheckoutSlice => Self::CheckoutSlice,
            SplitModeArg::ArchiveExtract => Self::ArchiveExtract,
        }
    }
}

#[derive(Args)]
pub(crate) struct SyncArgs {
    /// Remote name (defaults to the sole configured remote or use `--all`).
    name: Option<String>,
    /// Sync with all configured remotes.
    #[arg(
        long,
        conflicts_with_all = ["compact", "from_sources", "rebind_prefixes", "to_sqlite", "split_out"]
    )]
    all: bool,
    /// Push local unflushed events as immutable gzipped NDJSON op-files to remote(s).
    #[arg(
        long,
        conflicts_with_all = ["pull", "compact", "from_sources", "rebind_prefixes", "to_sqlite", "split_out"]
    )]
    push: bool,
    /// Pull remote checkpoints/op-files into the local SQLite Library.
    #[arg(
        long,
        conflicts_with_all = ["push", "compact", "from_sources", "rebind_prefixes", "to_sqlite", "split_out"]
    )]
    pull: bool,
    /// With `--pull`: rebuild `library.sqlite` from remote checkpoints + op-files (preserving `local.sqlite`).
    #[arg(long, requires = "pull")]
    rebuild: bool,
    /// Compact remote 256-shard checkpoints (`ckpt/`) and prune flushed local event/op caches.
    #[arg(
        long,
        conflicts_with_all = ["push", "pull", "all", "from_sources", "rebind_prefixes", "to_sqlite", "split_out"]
    )]
    compact: bool,
    /// With `--compact`: minimum age in seconds before pruning covered remote op-files (default 24h; 0 = immediate).
    #[arg(long, default_value_t = 86_400)]
    grace_secs: u64,
    /// Deterministically merge one or more Libraries, canonical snapshots, or external files into the Library.
    #[arg(
        long = "from",
        value_name = "PATH",
        conflicts_with_all = ["push", "pull", "all", "compact", "rebind_prefixes", "to_sqlite", "split_out"]
    )]
    from_sources: Vec<PathBuf>,
    /// With `--from`: optional separate output `.sqlite` or `.mudroom.cat.json` path.
    #[arg(long, requires = "from_sources")]
    out: Option<PathBuf>,
    #[arg(long, value_enum, default_value_t = EditConflictArg::PreserveVirtualCopy)]
    edit_conflict: EditConflictArg,
    #[arg(long)]
    merge_collections_by_name: bool,
    /// Bypass active SQLite lock files when merging external sources.
    #[arg(long)]
    ignore_locks: bool,
    /// Rewrite storage URI/path prefixes (`<FROM>=<TO>`, repeatable).
    #[arg(
        long = "rebind-prefix",
        value_name = "FROM=TO",
        conflicts_with_all = ["push", "pull", "all", "compact", "from_sources", "split_out"]
    )]
    rebind_prefixes: Vec<String>,
    /// Migrate active Library to a new SQLite file path.
    #[arg(
        long,
        conflicts_with_all = ["push", "pull", "all", "compact", "from_sources", "split_out"]
    )]
    to_sqlite: Option<PathBuf>,
    /// Verify reachable `file://` targets (`byte_len`, `blake3`) before committing prefix rebinds.
    #[arg(long, requires = "rebind_prefixes")]
    verify: bool,
    /// Extract a scoped sub-Library SQLite file to `<PATH>`.
    #[arg(
        long,
        conflicts_with_all = ["push", "pull", "all", "compact", "from_sources", "rebind_prefixes", "to_sqlite"]
    )]
    split_out: Option<PathBuf>,
    /// Optional Search DSL filter selecting assets for `--split-out`.
    #[arg(long, requires = "split_out")]
    split_query: Option<String>,
    #[arg(long, value_enum, default_value_t = SplitModeArg::CheckoutSlice)]
    split_mode: SplitModeArg,
    /// Explicit ActorId for the extracted sub-Library (`--split-out`).
    #[arg(long, requires = "split_out")]
    split_actor: Option<String>,
    /// Tombstone extracted assets from the source Library (`archive-extract` with `--split-out`).
    #[arg(long, requires = "split_out")]
    prune_source: bool,
    #[arg(long, default_value = "mudroom-cli")]
    actor: String,
    #[arg(long, alias = "catalog-id")]
    id: Option<String>,
    /// Overwrite an existing target file.
    #[arg(long)]
    force: bool,
    /// Preview merge (`--from`), prefix rebind (`--rebind-prefix`), or split (`--split-out`) without writing files or mutating state.
    #[arg(long)]
    dry_run: bool,
}

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
pub(crate) enum LocationRoleArg {
    #[default]
    Original,
    BackupCopy,
    SmartPreview,
    PreviewCache,
}

impl From<LocationRoleArg> for LocationRole {
    fn from(v: LocationRoleArg) -> Self {
        match v {
            LocationRoleArg::Original => Self::Original,
            LocationRoleArg::BackupCopy => Self::BackupCopy,
            LocationRoleArg::SmartPreview => Self::SmartPreview,
            LocationRoleArg::PreviewCache => Self::PreviewCache,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
pub(crate) enum LinkStatusFilterArg {
    #[default]
    Pending,
    Confirmed,
    Rejected,
    All,
}

#[derive(Args)]
pub(crate) struct ImportArgs {
    /// Media files or directories to ingest (or search roots when `--relink` is set).
    paths: Vec<PathBuf>,
    /// Scan `<PATHS>` to relink offline/missing asset locations and promote offline surrogates.
    #[arg(long, conflicts_with_all = ["list_links", "confirm_link", "reject_link", "promote"])]
    relink: bool,
    /// With `--relink`: remove previously missing (`present=false`) bindings on relinked assets.
    #[arg(long, requires = "relink")]
    replace_missing: bool,
    /// List Tier 3 ambiguous/fuzzy link suggestions instead of ingesting.
    #[arg(
        long,
        conflicts_with_all = ["relink", "confirm_link", "reject_link", "promote", "paths"]
    )]
    list_links: bool,
    /// Status filter for `--list-links` (`pending`, `confirmed`, `rejected`, `all`).
    #[arg(long, value_enum, default_value_t = LinkStatusFilterArg::Pending)]
    link_status: LinkStatusFilterArg,
    /// Confirm a pending Tier 3 link suggestion by ID (`ls-...`).
    #[arg(
        long,
        value_name = "ID",
        conflicts_with_all = ["relink", "list_links", "reject_link", "promote", "paths"]
    )]
    confirm_link: Option<String>,
    /// Reject a pending Tier 3 link suggestion by ID (`ls-...`).
    #[arg(
        long,
        value_name = "ID",
        conflicts_with_all = ["relink", "list_links", "confirm_link", "promote", "paths"]
    )]
    reject_link: Option<String>,
    /// Manually promote an offline surrogate asset ID (`--from <ID> --to <ID>`).
    #[arg(
        long,
        conflicts_with_all = ["relink", "list_links", "confirm_link", "reject_link", "paths"],
        requires_all = ["from", "to"]
    )]
    promote: bool,
    /// Existing surrogate/preview asset ID or unambiguous hex prefix (for `--promote`).
    #[arg(long, requires = "promote")]
    from: Option<String>,
    /// Target canonical 64-char blake3 hex asset ID or prefix (for `--promote`).
    #[arg(long, requires = "promote")]
    to: Option<String>,
    /// Optional promotion rationale (for `--promote`).
    #[arg(long)]
    reason: Option<String>,
    /// Semantic location role assigned to ingested/relinked files.
    #[arg(long, value_enum, default_value_t = LocationRoleArg::Original)]
    role: LocationRoleArg,
    /// Explicit endpoint URI override (defaults to `file://<root>`).
    #[arg(long)]
    endpoint_uri: Option<String>,
    /// Root directory used to compute relative paths for ingested files.
    #[arg(long)]
    root: Option<PathBuf>,
    /// Maximum 64-bit Hamming distance for perceptual Tier 2 auto-matching (0..=64).
    #[arg(long, default_value_t = 8, value_parser = clap::value_parser!(u32).range(0..=64))]
    max_hamming: u32,
    /// Capture timestamp tolerance in milliseconds for exact-shot matching (>= 0).
    #[arg(long, default_value_t = 2000, value_parser = clap::value_parser!(i64).range(0..))]
    time_tolerance_ms: i64,
    /// Do not create standalone assets for Tier 3 ambiguous files (emit suggestions only).
    #[arg(long)]
    no_create_on_ambiguous: bool,
    /// Preview matching and ingest/relink actions without mutating the Library.
    #[arg(long)]
    dry_run: bool,
    #[arg(long, default_value = "mudroom-cli")]
    actor: String,
}

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
pub(crate) enum PublishFormatArg {
    #[default]
    Jpeg,
    Png,
    Tiff,
}

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
pub(crate) enum PublishOfflineArg {
    #[default]
    Skip,
    UseProxy,
    Fail,
}

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
pub(crate) enum PublishMetadataPolicyArg {
    #[default]
    KeepAll,
    WebSafe,
    #[value(alias = "strip-all")]
    StripAllExceptColor,
}

#[derive(Args)]
pub(crate) struct ExportArgs {
    /// Unified Search DSL query selecting assets to export.
    pub query: Option<String>,
    /// Unified Search DSL query (flag form).
    #[arg(long = "query", conflicts_with = "query")]
    pub query_flag: Option<String>,
    /// Destination path or URI (`file:///...`, `applephotos://...`, `s3://...`, `gdrive://...`, `sftp://...`, etc.).
    #[arg(long = "to", value_name = "DST", required_unless_present_any = ["location", "records"])]
    pub to: Option<String>,
    /// Existing configured remote name or location URI (`ExistingLocation` target).
    #[arg(long)]
    pub location: Option<String>,
    /// Collection ID or name selecting assets to export.
    #[arg(long)]
    pub collection: Option<String>,
    /// Comma-separated explicit asset IDs to export.
    #[arg(long, value_delimiter = ',')]
    pub assets: Vec<String>,
    /// Target variant ID (or '*' for all variants).
    #[arg(long, default_value = "master")]
    pub variant: String,
    /// Logical target identifier recorded in export provenance (defaults to credential-sanitized destination URI).
    #[arg(long)]
    pub target_id: Option<String>,
    /// Optional scope isolation ID (e.g. album or query key).
    #[arg(long)]
    pub scope: Option<String>,
    /// Output raster format.
    #[arg(long, value_enum, default_value = "jpeg")]
    pub format: PublishFormatArg,
    /// JPEG quality (1..=100).
    #[arg(long, default_value_t = 92)]
    pub quality: u8,
    /// Optional long-edge resize cap in pixels.
    #[arg(long)]
    pub max_edge: Option<u32>,
    /// Embedded/sidecar metadata redaction policy.
    #[arg(long, value_enum, default_value = "keep-all")]
    pub metadata_policy: PublishMetadataPolicyArg,
    /// Write companion .xmp sidecar beside rendered media.
    #[arg(long)]
    pub write_sidecar_xmp: bool,
    /// Policy for offline originals (`skip` | `use-proxy` | `fail`).
    #[arg(long, value_enum, default_value = "skip")]
    pub offline: PublishOfflineArg,
    /// Alias for `--offline use-proxy` (fall back to SmartProxy2048 when originals are offline).
    #[arg(long)]
    pub allow_proxy_fallback: bool,
    /// Retract previously exported items in `scope` that are no longer selected.
    #[arg(long)]
    pub retract_removed: bool,
    /// Force re-rendering/uploading even when fingerprint matches.
    #[arg(long)]
    pub force: bool,
    /// Preview 3-way export diff (`New`/`Modified`/`Unchanged`/`OfflineBlocked`/`Removed`) without uploading.
    #[arg(long)]
    pub dry_run: bool,
    /// List stored export records for `(target_id, scope)` instead of exporting.
    #[arg(long)]
    pub records: bool,
    /// Additional local search roots for locating originals/proxies.
    #[arg(long = "search-root")]
    pub search_roots: Vec<PathBuf>,
    /// Optional output directory for Apple Photos portable bundles.
    #[arg(long)]
    pub bundle_dir: Option<PathBuf>,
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

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
pub(crate) enum PreviewModeArg {
    /// Import both Smart Preview DNGs and standard Previews.lrdata JPEG pyramids.
    #[default]
    All,
    /// Import only Smart Preview DNGs (`LocationRole::SmartPreview`).
    Smart,
    /// Import only standard Previews.lrdata JPEG previews (`LocationRole::PreviewCache`).
    Standard,
    /// Skip `.lrdata` preview caches during import.
    None,
}

impl From<PreviewModeArg> for PreviewImportMode {
    fn from(v: PreviewModeArg) -> Self {
        match v {
            PreviewModeArg::All => Self::All,
            PreviewModeArg::Smart => Self::Smart,
            PreviewModeArg::Standard => Self::Standard,
            PreviewModeArg::None => Self::None,
        }
    }
}

#[derive(Args)]
pub(crate) struct ConvertArgs {
    /// Source external catalog or canonical snapshot file/directory.
    src: PathBuf,
    /// Destination path (omit or pass `--inspect` for read-only inspection).
    dst: Option<PathBuf>,
    /// Inspect `<SRC>` read-only without converting or writing files.
    #[arg(long)]
    inspect: bool,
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
    /// Allow writing a backup-verified foreign SQLite copy or .cos tree.
    #[arg(long)]
    allow_db_copy_write: bool,
    /// Which `.lrdata` preview caches to import (`all`, `smart`, `standard`, `none`).
    #[arg(long, value_enum, default_value_t = PreviewModeArg::All)]
    previews: PreviewModeArg,
    #[arg(long, default_value = "mudroom-cli")]
    actor: String,
    #[arg(long, alias = "catalog-id")]
    id: Option<String>,
    #[command(flatten)]
    policy: PolicyArgs,
}

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
pub(crate) enum SortArg {
    #[default]
    Relevance,
    Captured,
    Rating,
    Id,
}

impl From<SortArg> for SearchSort {
    fn from(v: SortArg) -> Self {
        match v {
            SortArg::Relevance => Self::Relevance,
            SortArg::Captured => Self::Captured,
            SortArg::Rating => Self::Rating,
            SortArg::Id => Self::Id,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, ValueEnum, PartialEq, Eq)]
pub(crate) enum SearchFormatArg {
    #[default]
    Table,
    Compact,
    Paths,
    Json,
}

#[derive(Clone, Copy, Debug, Default, ValueEnum)]
pub(crate) enum TagKindArg {
    #[default]
    Keyword,
    Number,
    Timestamp,
    Geo,
}

impl From<TagKindArg> for TagKind {
    fn from(v: TagKindArg) -> Self {
        match v {
            TagKindArg::Keyword => Self::Keyword,
            TagKindArg::Number => Self::Number,
            TagKindArg::Timestamp => Self::Timestamp,
            TagKindArg::Geo => Self::Geo,
        }
    }
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub(crate) enum TagSourceFilterArg {
    Human,
    Auto,
    Rejected,
    Canonical,
}

const QUERY_HELP_EXAMPLES: &str = "\
DSL & Mutation Examples:
  mud lib query \"rating:>=4 flag:pick\"
  mud lib query \"iso:100..<1600 f:<=2.8 camera:fuji\"
  mud lib query \"captured:2026-06-01..2026-06-30 near:35.0116,135.7681:10km\"
  mud lib query \"person:\\\"Alice Kim\\\" (sunset OR sunrise) -@rejected\"
  mud lib query \"tag:Trip|Japan|*\" --sort captured --desc --format paths
  mud lib query \"rating:>=4\" --save-smart \"Top Picks\"
  mud lib query \"flag:pick\" --rate 5 --tag +Selects --collection +Picks
  mud lib query --assets <ID> --tag \"+exif.iso=1600\" --tag-kind number
  mud lib query --list-collections
  mud lib query --list-people";

#[derive(Args)]
#[command(after_help = QUERY_HELP_EXAMPLES)]
pub(crate) struct QueryArgs {
    /// Search query in Mudroom DSL (`rating:>=4`, `flag:pick`, `camera:fuji`, `captured:2025..2026`, `near:lat,lon:10km`, `person:Alice`, `AND`/`OR`/`NOT`).
    #[arg(default_value = "")]
    query: String,
    /// Treat `<QUERY>` as literal free-text tokens instead of parsing DSL operators.
    #[arg(long)]
    raw_text: bool,
    /// Override inferred format when `--library` points to an external file.
    #[arg(long)]
    from: Option<CatalogFormat>,
    /// Path to disposable SQLite WAL+FTS5 cache file.
    #[arg(long)]
    cache_db: Option<PathBuf>,
    /// Remote hub URI (`file://` / transport endpoint) to query directly or seed cache.
    #[arg(long)]
    hub: Option<String>,
    /// Force rebuild of the SQLite WAL+FTS5 cache before running the query.
    #[arg(long)]
    rebuild: bool,
    /// Bypass active SQLite lock files when reading a foreign source.
    #[arg(long)]
    ignore_locks: bool,
    /// Minimum star rating filter (-1..=5).
    #[arg(
        long,
        allow_negative_numbers = true,
        value_parser = clap::value_parser!(i8).range(-1..=5)
    )]
    min_rating: Option<i8>,
    /// Filter by pick/reject flag (`none`, `pick`, `reject`).
    #[arg(long)]
    filter_flag: Option<Flag>,
    /// Filter by color label.
    #[arg(long)]
    filter_color: Option<String>,
    /// Filter by hierarchical tag prefix (e.g. "Trip|Japan").
    #[arg(long)]
    filter_tag: Option<String>,
    /// Filter by collection name or ID.
    #[arg(long)]
    in_collection: Option<String>,
    /// Result sort order.
    #[arg(long, value_enum, default_value_t = SortArg::Relevance)]
    sort: SortArg,
    /// Reverse sort direction.
    #[arg(long)]
    desc: bool,
    /// Number of hits to skip before returning results.
    #[arg(long, default_value_t = 0)]
    offset: usize,
    /// Maximum hits to return (default: 200 for search; all matches for mutations and `--list-tags`).
    #[arg(long)]
    limit: Option<usize>,
    /// Output format (`table`, `compact`, `paths`, `json`). Global `--json` overrides this flag.
    #[arg(long, value_enum, default_value_t = SearchFormatArg::Table)]
    format: SearchFormatArg,
    /// Save the compiled predicate as a named smart collection.
    #[arg(long)]
    save_smart: Option<String>,
    /// Emit parsed query AST and compiled SQL/parameter plan.
    #[arg(long)]
    explain: bool,
    /// Comma-separated explicit asset IDs or unambiguous prefixes.
    #[arg(long, value_delimiter = ',')]
    assets: Vec<String>,
    /// Explicitly allow mutating all active assets when `<QUERY>` and `--assets` are empty.
    #[arg(long)]
    all: bool,
    /// Preview mutations without writing CRDT events.
    #[arg(long)]
    dry_run: bool,
    /// Set star rating (-1..=5) on matched assets.
    #[arg(
        long,
        allow_negative_numbers = true,
        value_parser = clap::value_parser!(i8).range(-1..=5)
    )]
    rate: Option<i8>,
    /// Set pick/reject flag (`none`, `pick`, `reject`) on matched assets.
    #[arg(long)]
    flag: Option<Flag>,
    /// Set color label (`red`, `yellow`, `green`, `blue`, `purple`, or `none`) on matched assets.
    #[arg(long)]
    color: Option<String>,
    /// Apply tag ops on matched assets (`+key[=val]`, `-key`, `auto:key=val`, `confirm:key[=val]`, `reject:key`).
    #[arg(long = "tag", value_name = "SPEC", allow_hyphen_values = true)]
    tag_ops: Vec<String>,
    /// List typed tags and provenance on matched assets.
    #[arg(long)]
    list_tags: bool,
    /// Filter `--list-tags` by namespace (`kw`, `exif`, `person`, `semantic`, `geo`, `time`, ...).
    #[arg(long)]
    tag_ns: Option<String>,
    /// Filter `--list-tags` by provenance source (`human`, `auto`, `rejected`, `canonical`).
    #[arg(long, value_enum)]
    tag_source: Option<TagSourceFilterArg>,
    /// Explicit value kind for `--tag` (`keyword`, `number`, `timestamp`, `geo`).
    #[arg(long, value_enum, default_value_t = TagKindArg::Keyword)]
    tag_kind: TagKindArg,
    /// Optional numeric unit for `--tag` (e.g. `mm`, `s`, `iso`).
    #[arg(long)]
    tag_unit: Option<String>,
    /// Automated pipeline model identifier for `auto:` tags.
    #[arg(long)]
    model: Option<String>,
    /// Automated model version string for `auto:` tags.
    #[arg(long, visible_alias = "version", default_value = "v1")]
    model_version: String,
    /// Confidence score in `0.0..=1.0` for `auto:` tags.
    #[arg(long)]
    confidence: Option<f32>,
    /// Rejection reason (`dismissed`, `not-a-face`, `ignored-cluster`, or custom text).
    #[arg(long)]
    reason: Option<String>,
    /// Collection ops (`+Name` add matched assets, `-Name` remove matched assets, `=Name` create static collection).
    #[arg(long = "collection", value_name = "SPEC", allow_hyphen_values = true)]
    collection_ops: Vec<String>,
    /// List active collections in the Library.
    #[arg(long)]
    list_collections: bool,
    /// People/region ops (`add-region:...`, `confirm:...`, `reject:...`, `name-cluster:...`, `merge:...`, `sync-xmp:...`).
    #[arg(long = "person", value_name = "SPEC", allow_hyphen_values = true)]
    person_ops: Vec<String>,
    /// List named people and unnamed face clusters.
    #[arg(long)]
    list_people: bool,
    #[arg(long, default_value = "mudroom-cli")]
    actor: String,
    #[arg(long, alias = "catalog-id")]
    id: Option<String>,
}

#[derive(Serialize)]
struct LibraryStatusReport {
    #[serde(flatten)]
    library: LibraryStatus,
    local_sqlite_path: Option<PathBuf>,
    pending_local_events: usize,
    remotes: Vec<RepoSyncStatus>,
}

#[derive(Serialize)]
struct RemoteListReport {
    library_id: String,
    remotes: Vec<RepoRemoteRecord>,
}

#[derive(Serialize)]
struct RemoteRemoveReport {
    name: String,
    removed: bool,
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
struct CanonicalInitReport {
    path: PathBuf,
    catalog_id: String,
    schema_version: u32,
}

#[derive(Serialize)]
struct CanonicalMergeReport {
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
struct SearchExplain {
    parsed_ast: Option<mudroom_core::QueryExpr>,
    predicate: Option<SmartPredicate>,
    sql: String,
    params: Vec<String>,
}

#[derive(Serialize)]
struct SearchReport {
    backend: String,
    catalog_id: String,
    query: String,
    total: usize,
    elapsed_us: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    saved_smart_collection: Option<String>,
    hits: Vec<mudroom_catalog::CatalogSearchHit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    explain: Option<SearchExplain>,
}

#[derive(Serialize)]
struct TagRowReport {
    asset_id: String,
    key: String,
    kind: String,
    value: TagValue,
    source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    confidence: Option<f32>,
}

#[derive(Serialize)]
struct TagListReport {
    catalog_id: String,
    total: usize,
    tags: Vec<TagRowReport>,
}

#[derive(Serialize)]
struct CollectionRowReport {
    id: String,
    name: String,
    kind: String,
    item_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    query: Option<SmartPredicate>,
}

#[derive(Serialize)]
struct LinkListReport {
    catalog_id: String,
    total: usize,
    suggestions: Vec<mudroom_catalog::LinkSuggestion>,
}

#[derive(Serialize)]
struct LinkResolveReport {
    catalog_id: String,
    suggestion_id: String,
    status: LinkSuggestionStatus,
    dry_run: bool,
}

#[derive(Serialize)]
struct PromoteReport {
    catalog_id: String,
    from_id: String,
    to_id: String,
    dry_run: bool,
}

#[derive(Serialize)]
struct QueryMutateReport {
    catalog_id: String,
    matched_assets: usize,
    events_emitted: usize,
    dry_run: bool,
    asset_ids: Vec<String>,
}

pub(crate) struct MudroomIoPublishDest {
    pub(crate) dest: std::sync::Arc<dyn mudroom_io::DestEndpoint>,
    pub(crate) sanitized_base_uri: String,
}

impl mudroom_catalog::PublishDestination for MudroomIoPublishDest {
    fn publish_item(
        &mut self,
        rendered: &mudroom_catalog::RenderedPublishAsset,
        _prior: Option<&mudroom_catalog::PublishRecord>,
    ) -> mudroom_catalog::Result<mudroom_catalog::PublishUploadReceipt> {
        let rel = mudroom_core::RelPath::parse(&rendered.rel_filename)
            .map_err(|e| mudroom_catalog::CatalogError::Io(e.to_string()))?;
        let mut sink = self
            .dest
            .open_staged(&rel)
            .map_err(|e| mudroom_catalog::CatalogError::Io(e.to_string()))?;
        sink.write_chunk(&rendered.image_bytes)
            .map_err(|e| mudroom_catalog::CatalogError::Io(e.to_string()))?;
        sink.finish()
            .map_err(|e| mudroom_catalog::CatalogError::Io(e.to_string()))?;
        let expected = u64::try_from(rendered.image_bytes.len()).unwrap_or(u64::MAX);
        let outcome = sink
            .commit(
                &rel,
                expected,
                rendered.asset_id,
                mudroom_core::CollisionPolicy::Overwrite,
            )
            .map_err(|e| mudroom_catalog::CatalogError::Io(e.to_string()))?;
        let committed_rel = match outcome {
            mudroom_io::CommitOutcome::Committed(r, _)
            | mudroom_io::CommitOutcome::SkippedSameHash(r) => r,
        };
        if let Some(ref xmp) = rendered.sidecar_xmp {
            let stem = rel
                .as_str()
                .rsplit_once('.')
                .map_or(rel.as_str(), |(s, _)| s);
            let xmp_name = format!("{stem}.xmp");
            if let Ok(xmp_rel) = mudroom_core::RelPath::parse(&xmp_name)
                && let Ok(mut xsink) = self.dest.open_staged(&xmp_rel)
                && xsink.write_chunk(xmp.as_bytes()).is_ok()
                && xsink.finish().is_ok()
            {
                let x_len = u64::try_from(xmp.len()).unwrap_or(u64::MAX);
                let _ = xsink.commit(
                    &xmp_rel,
                    x_len,
                    rendered.asset_id,
                    mudroom_core::CollisionPolicy::Overwrite,
                );
            }
        }
        let base = self.sanitized_base_uri.trim_end_matches('/');
        Ok(mudroom_catalog::PublishUploadReceipt {
            remote_item_id: Some(committed_rel.as_str().to_owned()),
            remote_url: Some(mudroom_catalog::sanitize_publish_uri(&format!(
                "{base}/{committed_rel}"
            ))),
        })
    }
}

pub(crate) fn build_catalog_redactor_with_extra(
    cfg: Option<&MudroomConfig>,
    extra_envs: &[String],
) -> Redactor {
    let mut extra: Vec<&str> = Vec::new();
    for s in extra_envs {
        let t = s.trim();
        if !t.is_empty() {
            extra.push(t);
        }
    }
    let default_cloud = CloudConfig::default();
    let default_nas = NasConfig::default();
    let cloud = cfg.map_or(&default_cloud, |c| &c.cloud);
    let nas = cfg.map_or(&default_nas, |c| &c.nas);
    Redactor::from_parts(cloud, nas, None, &extra, &|k| std::env::var(k).ok())
}

pub(crate) fn cmd_library(args: LibraryArgs, json: bool) -> Result<()> {
    let loaded = load_cfg(&args.cfg).ok().map(|l| l.config);
    let mut extra_envs: Vec<String> = Vec::new();
    if let LibraryCmd::Remote(RemoteArgs {
        cmd: RemoteCmd::Add {
            auth_env: Some(env_name),
            ..
        },
    }) = &args.cmd
    {
        extra_envs.push(env_name.clone());
    }
    if let Some(ref cfg) = loaded {
        for r in &cfg.library.repo_remotes {
            if let Some(ref env_name) = r.auth_env {
                extra_envs.push(env_name.clone());
            }
        }
    }
    let resolved_lib_path = resolve_library_path(args.library.as_deref(), loaded.as_ref());
    if let Ok(envs) = LibraryStore::read_repo_remote_auth_envs(&resolved_lib_path) {
        extra_envs.extend(envs);
    }
    if let LibraryCmd::Status(ref st) = args.cmd
        && let Some(ref p) = st.path
        && let Ok(envs) = LibraryStore::read_repo_remote_auth_envs(p)
    {
        extra_envs.extend(envs);
    }
    let redactor = build_catalog_redactor_with_extra(loaded.as_ref(), &extra_envs);
    let res = run_library(args, loaded, json);
    res.map_err(|e| {
        anyhow!(
            "{}",
            redact_uri_credentials(&redactor.scrub(&format!("{e:#}")))
        )
    })
}

fn resolve_single_or_all(
    lib: &LibraryStore,
    name: Option<&str>,
    all: bool,
) -> Result<Option<String>> {
    if all {
        return Ok(None);
    }
    if let Some(n) = name {
        return Ok(Some(n.trim().to_owned()));
    }
    let remotes = lib.list_repo_remotes()?;
    match remotes.len() {
        0 => bail!("no remotes configured in library (use `mud lib remote add`)"),
        1 => Ok(Some(remotes[0].remote.name.clone())),
        n => bail!("library has {n} remotes; specify a remote name or pass --all"),
    }
}

fn run_library(args: LibraryArgs, loaded_cfg: Option<MudroomConfig>, json: bool) -> Result<()> {
    let cfg = match loaded_cfg {
        Some(c) => c,
        None => load_cfg(&args.cfg)?.config,
    };

    match args.cmd {
        LibraryCmd::Init(a) => cmd_init(args.library.as_deref(), a, &cfg, json),
        LibraryCmd::Status(a) => cmd_status(args.library.as_deref(), a, &cfg, json),
        LibraryCmd::Remote(r) => cmd_remote(args.library.as_deref(), r, &cfg, json),
        LibraryCmd::Sync(s) => cmd_sync(args.library.as_deref(), s, &cfg, json),
        LibraryCmd::Import(i) => cmd_import(args.library.as_deref(), i, &cfg, json),
        LibraryCmd::Export(e) => cmd_export(args.library.as_deref(), e, &cfg, json),
        LibraryCmd::Convert(c) => cmd_convert(c, json),
        LibraryCmd::Query(q) => cmd_query(args.library.as_deref(), *q, &cfg, json),
    }
}

fn cmd_init(cli_lib: Option<&Path>, a: InitArgs, cfg: &MudroomConfig, json: bool) -> Result<()> {
    let clone_uri_and_dest: Option<(String, Option<PathBuf>)> = if let Some(ref uri) = a.from {
        if a.dest.is_some() {
            bail!("unexpected positional <DEST> when --from is specified");
        }
        Some((uri.clone(), a.target.as_deref().map(PathBuf::from)))
    } else if let Some(ref t) = a.target
        && t.contains("://")
    {
        Some((t.clone(), a.dest.clone()))
    } else {
        None
    };

    if let Some((uri, dest_override)) = clone_uri_and_dest {
        let sp = Spinner::start_if(!json, "Cloning remote library...");
        let dest = resolve_library_path(dest_override.as_deref().or(cli_lib), Some(cfg));
        let actor_id = a
            .actor
            .as_deref()
            .or(cfg.library.actor_id.as_deref())
            .map(ActorId::parse)
            .transpose()?;
        let (_kind, redacted_uri) = normalize_remote_uri(&uri)?;
        let (_lib, rep) = clone_from_remote(
            &redacted_uri,
            &dest,
            LibraryInitOptions {
                catalog_id: a.id,
                library_id: None,
                actor_id,
                force: a.force,
            },
            &a.remote_name,
            cfg,
        )?;
        sp.finish_clear();
        return emit(json, &rep, || {
            let t = Theme::stdout();
            println!(
                "{}",
                t.ok_line(&format!(
                    "cloned '{}' -> '{}' (local={}, catalog_id={}, pulled={}, assets={})",
                    rep.redacted_uri,
                    dest.display(),
                    local_sqlite_path_for(&dest).display(),
                    rep.catalog_id,
                    rep.pulled_events,
                    rep.local_assets,
                ))
            );
        });
    }

    if a.dest.is_some() {
        bail!("second positional argument is only valid when cloning from a remote URI");
    }

    let target_path = a.target.as_deref().map(PathBuf::from);
    if let Some(ref p) = target_path
        && p.extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("json"))
    {
        if p.exists() && !a.force {
            bail!(
                "refusing to overwrite existing canonical file '{}' (pass --force to replace)",
                p.display()
            );
        }
        let cat_id = a.id.unwrap_or_else(|| default_catalog_id(p));
        let state = CatalogState::new(cat_id.clone())?;
        let snap = CanonicalCatalogSnapshot::new(state, None)?;
        snap.write_to_file(p)?;
        let rep = CanonicalInitReport {
            path: p.clone(),
            catalog_id: cat_id,
            schema_version: snap.schema_version,
        };
        return emit(json, &rep, || {
            let t = Theme::stdout();
            println!(
                "{}",
                t.ok_line(&format!(
                    "initialized canonical snapshot '{}' (id={}, schema_version={})",
                    rep.path.display(),
                    rep.catalog_id,
                    rep.schema_version
                ))
            );
        });
    }

    let target = resolve_library_path(target_path.as_deref().or(cli_lib), Some(cfg));
    if a.open && target.is_file() {
        let lib = LibraryStore::open(&target)?;
        return emit_library_status(
            &lib,
            &StatusArgs {
                offline: true,
                ..Default::default()
            },
            cfg,
            json,
            "opened library",
        );
    }

    let actor_id = a
        .actor
        .as_deref()
        .or(cfg.library.actor_id.as_deref())
        .map(ActorId::parse)
        .transpose()?;
    let lib = LibraryStore::init(
        &target,
        LibraryInitOptions {
            catalog_id: a.id,
            library_id: None,
            actor_id,
            force: a.force,
        },
    )?;
    emit_library_status(
        &lib,
        &StatusArgs {
            offline: true,
            ..Default::default()
        },
        cfg,
        json,
        "initialized library",
    )
}

fn cmd_status(
    cli_lib: Option<&Path>,
    a: StatusArgs,
    cfg: &MudroomConfig,
    json: bool,
) -> Result<()> {
    let target = resolve_library_path(a.path.as_deref().or(cli_lib), Some(cfg));
    if a.verify {
        let is_sqlite_ext = target
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("sqlite") || e.eq_ignore_ascii_case("db"));
        if a.from.is_some()
            || target
                .extension()
                .is_some_and(|e| e.eq_ignore_ascii_case("json"))
            || (!is_sqlite_ext && CatalogFormat::infer_from_path(&target).is_ok())
        {
            return verify_external_path(&target, &a, json);
        }
        let store = match SqliteCatalogStore::open_readonly(&target) {
            Ok(store) => store,
            Err(_) if CatalogFormat::infer_from_path(&target).is_ok() => {
                return verify_external_path(&target, &a, json);
            }
            Err(e) => return Err(e.into()),
        };
        let state = store.load_state()?;
        let validation_error = state.validate().err().map(|e| e.to_string());
        let ok = validation_error.is_none();
        let rep = VerifyReport {
            ok,
            format: CatalogFormat::Canonical,
            catalog_id: state.catalog_id.clone(),
            assets: state.active_assets().len(),
            collections: state.active_collections().len(),
            conflicts: 0,
            warnings: 0,
            validation_error,
            report: ConversionReport::new(
                "sqlite-library",
                mudroom_catalog::ConversionDirection::Import,
                false,
            ),
        };
        emit_verify_report(&rep, json)?;
        if !rep.ok {
            bail!(
                "library verification failed (validation_error={})",
                rep.validation_error.as_deref().unwrap_or("none")
            );
        }
        return Ok(());
    }

    let target = resolve_library_path(a.path.as_deref().or(cli_lib), Some(cfg));
    let lib = LibraryStore::open_existing(&target)?;
    emit_library_status(&lib, &a, cfg, json, "library status")
}

fn verify_external_path(path: &Path, a: &StatusArgs, json: bool) -> Result<()> {
    let sp = Spinner::start_if(!json, "Verifying...");
    let fmt = match a.from {
        Some(f) => f,
        None => CatalogFormat::infer_from_path(path)?,
    };
    let actor = ActorId::parse(&a.actor)?;
    let cat_id = a.id.clone().unwrap_or_else(|| default_catalog_id(path));
    let mut opts = ImportOptions::new(actor, cat_id);
    opts.ignore_locks = a.ignore_locks;

    let out = import_with_format(fmt, path, &opts)?;
    sp.finish_clear();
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

    emit_verify_report(&rep, json)?;
    if !rep.ok {
        bail!(
            "verification failed (conflicts={}, warnings={}, validation_error={})",
            rep.conflicts,
            rep.warnings,
            rep.validation_error.as_deref().unwrap_or("none"),
        );
    }
    Ok(())
}

fn emit_verify_report(rep: &VerifyReport, json: bool) -> Result<()> {
    emit(json, rep, || {
        let t = Theme::stdout();
        let status = if rep.ok {
            t.ok(t.glyphs().ok)
        } else {
            t.err(t.glyphs().err)
        };
        if t.is_human() {
            println!(
                "{status} verify ok={} format={} assets={} collections={} conflicts={} warnings={}{}",
                rep.ok,
                t.code(&rep.format.to_string()),
                rep.assets,
                rep.collections,
                rep.conflicts,
                rep.warnings,
                rep.validation_error
                    .as_deref()
                    .map_or_else(String::new, |e| format!(" validation_error={e}")),
            );
        } else {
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
        }
    })
}

fn cmd_remote(
    cli_lib: Option<&Path>,
    r: RemoteArgs,
    cfg: &MudroomConfig,
    json: bool,
) -> Result<()> {
    let target = resolve_library_path(cli_lib, Some(cfg));
    let lib = LibraryStore::open_existing(&target)?;
    match r.cmd {
        RemoteCmd::Add {
            name,
            uri,
            id,
            role,
            auth_env,
            auto_sync,
            priority,
        } => {
            let (kind, redacted_uri) = normalize_remote_uri(&uri)?;
            let cat_id = match id {
                Some(v) => v,
                None => lib.catalog_id()?,
            };
            let remote = RepoRemote {
                name,
                catalog_id: cat_id,
                kind,
                redacted_uri,
                auth_env,
                role: role.into(),
                auto_sync,
                priority,
            };
            lib.upsert_repo_remote(&remote)?;
            emit(json, &remote, || {
                let t = Theme::stdout();
                println!(
                    "{}",
                    t.ok_line(&format!(
                        "registered remote '{}' ({:?}) -> {}",
                        remote.name, remote.kind, remote.redacted_uri
                    ))
                );
            })
        }
        RemoteCmd::List => {
            let remotes = lib.list_repo_remotes()?;
            let rep = RemoteListReport {
                library_id: lib.library_id()?,
                remotes,
            };
            emit(json, &rep, || {
                println!(
                    "library_id={} remotes={}",
                    rep.library_id,
                    rep.remotes.len()
                );
                for rec in &rep.remotes {
                    println!(
                        "  {} [{}] {} ({:?}, auto_sync={}, prio={})",
                        rec.remote.name,
                        rec.remote.role.as_str(),
                        rec.remote.redacted_uri,
                        rec.remote.kind,
                        rec.remote.auto_sync,
                        rec.remote.priority
                    );
                }
            })
        }
        RemoteCmd::Remove { name } => {
            let removed = lib.remove_repo_remote(&name)?;
            let rep = RemoteRemoveReport { name, removed };
            emit(json, &rep, || {
                let t = Theme::stdout();
                println!(
                    "{}",
                    t.ok_line(&format!("remote '{}' removed={}", rep.name, rep.removed))
                );
            })
        }
    }
}

fn cmd_sync(cli_lib: Option<&Path>, a: SyncArgs, cfg: &MudroomConfig, json: bool) -> Result<()> {
    if !a.from_sources.is_empty() {
        if a.name.is_some() {
            bail!("cannot combine positional remote <NAME> with --from");
        }
        return cmd_sync_merge(cli_lib, &a, cfg, json);
    }
    if !a.rebind_prefixes.is_empty() || a.to_sqlite.is_some() {
        if a.name.is_some() {
            bail!("cannot combine positional remote <NAME> with --rebind-prefix/--to-sqlite");
        }
        return cmd_sync_migrate(cli_lib, &a, cfg, json);
    }
    if let Some(ref split_out) = a.split_out {
        if a.name.is_some() {
            bail!("cannot combine positional remote <NAME> with --split-out");
        }
        let target = resolve_library_path(cli_lib, Some(cfg));
        let lib = LibraryStore::open_existing(&target)?;
        let actor = a.split_actor.as_deref().map(ActorId::parse).transpose()?;
        let rep = lib.split_to(
            split_out,
            &LibrarySplitOptions {
                query: a.split_query,
                mode: a.split_mode.into(),
                new_actor_id: actor,
                prune_source: a.prune_source,
                force: a.force,
                dry_run: a.dry_run,
            },
        )?;
        return emit(json, &rep, || {
            let t = Theme::stdout();
            println!(
                "{}",
                t.ok_line(&format!(
                    "split {:?} '{}' assets={} collections={} variants={} actor={} dry_run={}",
                    rep.mode,
                    rep.target_path.display(),
                    rep.matched_assets,
                    rep.collections_included,
                    rep.variants_included,
                    rep.target_actor_id,
                    rep.dry_run
                ))
            );
        });
    }

    if a.dry_run {
        bail!(
            "--dry-run is only supported with --from, --rebind-prefix/--to-sqlite, or --split-out"
        );
    }

    let target = resolve_library_path(cli_lib, Some(cfg));
    if a.compact {
        let lib = LibraryStore::open_existing(&target)?;
        let remotes = lib.list_repo_remotes()?;
        let remote = match a.name.as_deref() {
            Some(name) => {
                let found = remotes
                    .into_iter()
                    .find(|r| r.remote.name == name.trim())
                    .ok_or_else(|| anyhow!("library remote '{}' not found", name.trim()))?;
                Some(found.remote)
            }
            None if remotes.len() == 1 => Some(remotes[0].remote.clone()),
            None => None,
        };
        let grace_ms = i64::try_from(a.grace_secs.saturating_mul(1000)).unwrap_or(i64::MAX);
        let rep = gc_store(&lib, remote.as_ref(), grace_ms, cfg)?;
        return emit(json, &rep, || {
            let t = Theme::stdout();
            println!(
                "{}",
                t.ok_line(&format!(
                    "compact checkpoint_prefix={:?} shards={} assets={} remote_ops_pruned={} local_events_pruned={} local_cache_pruned={}",
                    rep.checkpoint_prefix,
                    rep.shards_written,
                    rep.assets_checkpointed,
                    rep.remote_ops_pruned,
                    rep.local_events_pruned,
                    rep.local_cache_pruned,
                ))
            );
        });
    }

    if a.pull && a.rebuild {
        let lib = if !target.is_file() && local_sqlite_path_for(&target).is_file() {
            LibraryStore::open(&target)?
        } else {
            LibraryStore::open_existing(&target)?
        };
        let remote_opt = resolve_single_or_all(&lib, a.name.as_deref(), a.all)?;
        let remotes = lib.list_repo_remotes()?;
        let selected: Vec<_> = match remote_opt.as_deref() {
            Some(want) => remotes
                .into_iter()
                .filter(|r| r.remote.name == want)
                .collect(),
            None => remotes,
        };
        if selected.is_empty() {
            bail!("matching remote not found in library");
        }
        for rec in &selected {
            let is_sqlite_peer = rec.remote.kind == RepoBackendKind::SqliteReplica
                || rec.remote.redacted_uri.ends_with(".sqlite")
                || rec.remote.redacted_uri.ends_with(".db");
            if is_sqlite_peer {
                bail!(
                    "--rebuild requires an op-file remote, not SqliteReplica '{}'",
                    rec.remote.name
                );
            }
        }
        let mut reports = Vec::with_capacity(selected.len());
        for (idx, rec) in selected.into_iter().enumerate() {
            reports.push(pull_from_remote(&lib, &rec.remote, cfg, idx == 0)?);
        }
        return emit(json, &reports, || {
            let t = Theme::stdout();
            for r in &reports {
                println!(
                    "{}",
                    t.ok_line(&format!(
                        "pull --rebuild '{}' ({}) pulled={} assets={}",
                        r.remote_name, r.redacted_uri, r.pulled_events, r.local_assets
                    ))
                );
            }
        });
    }

    let lib = LibraryStore::open_existing(&target)?;
    let remote_opt = resolve_single_or_all(&lib, a.name.as_deref(), a.all)?;
    let dir = if a.push {
        MirrorDirection::Push
    } else if a.pull {
        MirrorDirection::Pull
    } else {
        MirrorDirection::Sync
    };
    let verb = if a.push {
        "push"
    } else if a.pull {
        "pull"
    } else {
        "sync"
    };
    let reports = lib.mirror(remote_opt.as_deref(), dir, cfg)?;
    emit_sync_reports(json, &reports, verb)
}

fn cmd_sync_merge(
    cli_lib: Option<&Path>,
    a: &SyncArgs,
    cfg: &MudroomConfig,
    json: bool,
) -> Result<()> {
    if let Some(ref out) = a.out
        && out
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("json"))
    {
        let actor = ActorId::parse(&a.actor)?;
        let base_path = &a.from_sources[0];
        let cat_id =
            a.id.clone()
                .unwrap_or_else(|| default_catalog_id(base_path));
        let mut imports = Vec::new();
        let base_fmt = CatalogFormat::infer_from_path(base_path)?;
        let mut base_opts = ImportOptions::new(actor.clone(), cat_id.clone());
        base_opts.ignore_locks = a.ignore_locks;
        let base_out = import_with_format(base_fmt, base_path, &base_opts)?;
        let mut merged = base_out.state;
        imports.push(base_out.report);

        for other in &a.from_sources[1..] {
            let fmt = CatalogFormat::infer_from_path(other)?;
            let mut opts = ImportOptions::new(actor.clone(), cat_id.clone());
            opts.ignore_locks = a.ignore_locks;
            let out_other = import_with_format(fmt, other, &opts)?;
            merged.merge(&out_other.state);
            imports.push(out_other.report);
        }

        merged.validate()?;
        let snap = CanonicalCatalogSnapshot::new(merged.clone(), None)?;
        if !a.dry_run {
            snap.write_to_file(out)?;
        }
        let rep = CanonicalMergeReport {
            out: out.clone(),
            dry_run: a.dry_run,
            catalog_id: merged.catalog_id.clone(),
            sources_merged: imports.len(),
            assets: merged.active_assets().len(),
            collections: merged.active_collections().len(),
            imports,
        };
        return emit(json, &rep, || {
            let t = Theme::stdout();
            println!(
                "{}",
                t.ok_line(&format!(
                    "merged {} sources into '{}' (dry_run={}): assets={} collections={}",
                    rep.sources_merged,
                    rep.out.display(),
                    rep.dry_run,
                    rep.assets,
                    rep.collections
                ))
            );
        });
    }

    let target = resolve_library_path(cli_lib, Some(cfg));
    let lib = if let Some(ref out) = a.out
        && out != &target
    {
        if out.is_file() {
            LibraryStore::open(out)?
        } else {
            let base = LibraryStore::open_existing(&target)?;
            if !a.dry_run {
                base.migrate(&LibraryMigrateOptions {
                    target: MigrateTarget::Sqlite(out.clone()),
                    rebind_prefixes: Vec::new(),
                    verify: false,
                    force: false,
                    dry_run: false,
                })?;
                LibraryStore::open_existing(out)?
            } else {
                base
            }
        }
    } else {
        LibraryStore::open_existing(&target)?
    };
    let opts = LibraryMergeOptions {
        policy: a.edit_conflict.into(),
        merge_collections_by_name: a.merge_collections_by_name,
        dry_run: a.dry_run,
    };
    let rep = lib.merge_from_paths(&a.from_sources, &opts)?;
    emit(json, &rep, || {
        let t = Theme::stdout();
        println!(
            "{}",
            t.ok_line(&format!(
                "merged assets {} -> {} collections={} variants={} virtual_copies_preserved={} dry_run={}",
                rep.assets_before,
                rep.assets_after,
                rep.collections_after,
                rep.variants_after,
                rep.virtual_copies_preserved,
                rep.dry_run
            ))
        );
    })
}

fn cmd_sync_migrate(
    cli_lib: Option<&Path>,
    a: &SyncArgs,
    cfg: &MudroomConfig,
    json: bool,
) -> Result<()> {
    let rebind_prefixes = a
        .rebind_prefixes
        .iter()
        .map(|s| parse_rebind_pair(s))
        .collect::<Result<Vec<_>>>()?;

    let src_path = resolve_library_path(cli_lib, Some(cfg));
    let lib = LibraryStore::open_existing(&src_path)?;
    let target = match a.to_sqlite {
        Some(ref p) => MigrateTarget::Sqlite(p.clone()),
        None => MigrateTarget::InPlace,
    };

    let rep = lib.migrate(&LibraryMigrateOptions {
        target,
        rebind_prefixes,
        verify: a.verify,
        force: a.force,
        dry_run: a.dry_run,
    })?;
    emit(json, &rep, || {
        let t = Theme::stdout();
        println!(
            "{}",
            t.ok_line(&format!(
                "migrated target='{}' assets={} collections={} variants={} rebound(assets={}, locs={}, reg={}) events={} dry_run={}",
                rep.target,
                rep.assets_migrated,
                rep.collections_migrated,
                rep.variants_migrated,
                rep.assets_rebound,
                rep.locations_rebound,
                rep.registry_rebound,
                rep.events_emitted,
                rep.dry_run
            ))
        );
    })
}

fn cmd_import(
    cli_lib: Option<&Path>,
    a: ImportArgs,
    cfg: &MudroomConfig,
    json: bool,
) -> Result<()> {
    let target = resolve_library_path(cli_lib, Some(cfg));
    let actor = ActorId::parse(&a.actor)?;

    if a.list_links {
        let state = load_state_from_writable_target(&target)?;
        let wanted = match a.link_status {
            LinkStatusFilterArg::Pending => Some(LinkSuggestionStatus::Pending),
            LinkStatusFilterArg::Confirmed => Some(LinkSuggestionStatus::Confirmed),
            LinkStatusFilterArg::Rejected => Some(LinkSuggestionStatus::Rejected),
            LinkStatusFilterArg::All => None,
        };
        let suggestions: Vec<_> = state
            .link_suggestions()
            .into_iter()
            .filter(|s| wanted.is_none_or(|w| s.status == w))
            .collect();
        let rep = LinkListReport {
            catalog_id: state.catalog_id,
            total: suggestions.len(),
            suggestions,
        };
        return emit(json, &rep, || {
            println!(
                "link_suggestions library={} total={}",
                rep.catalog_id, rep.total
            );
            for s in &rep.suggestions {
                println!(
                    "  {} [{}] {} target={} incoming={} conf={:.2} {}",
                    s.id,
                    s.status,
                    s.action,
                    s.target_asset_id.short_hex_8(),
                    s.incoming_asset_id.short_hex_8(),
                    s.confidence,
                    s.rationale
                );
            }
        });
    }

    if let Some(ref id) = a.confirm_link {
        let (after, _) = mutate_writable_catalog_batch(&target, a.dry_run, |state| {
            let evs = resolve_link_suggestion(state, &actor, id, true)?;
            Ok((evs, ()))
        })?;
        let rep = LinkResolveReport {
            catalog_id: after.catalog_id,
            suggestion_id: id.clone(),
            status: LinkSuggestionStatus::Confirmed,
            dry_run: a.dry_run,
        };
        return emit(json, &rep, || {
            println!(
                "link {} -> {} (dry_run={})",
                rep.suggestion_id, rep.status, rep.dry_run
            );
        });
    }

    if let Some(ref id) = a.reject_link {
        let (after, _) = mutate_writable_catalog_batch(&target, a.dry_run, |state| {
            let evs = resolve_link_suggestion(state, &actor, id, false)?;
            Ok((evs, ()))
        })?;
        let rep = LinkResolveReport {
            catalog_id: after.catalog_id,
            suggestion_id: id.clone(),
            status: LinkSuggestionStatus::Rejected,
            dry_run: a.dry_run,
        };
        return emit(json, &rep, || {
            println!(
                "link {} -> {} (dry_run={})",
                rep.suggestion_id, rep.status, rep.dry_run
            );
        });
    }

    if a.promote {
        let from_raw = a
            .from
            .as_deref()
            .ok_or_else(|| anyhow!("--from <SURROGATE_ID> is required with --promote"))?;
        let to_raw =
            a.to.as_deref()
                .ok_or_else(|| anyhow!("--to <CANONICAL_ID> is required with --promote"))?;
        let (after, (from_id, to_id)) =
            mutate_writable_catalog_batch(&target, a.dry_run, |state| {
                let from_id = resolve_asset_by_prefix(state, from_raw)?;
                let to_id = if to_raw.trim().len() == 64 {
                    AssetId::from_hex(to_raw.trim())?
                } else {
                    resolve_asset_by_prefix(state, to_raw)?
                };
                let evs = promote_asset_in_state(state, &actor, from_id, to_id, a.reason.clone())?;
                Ok((evs, (from_id, to_id)))
            })?;
        let rep = PromoteReport {
            catalog_id: after.catalog_id,
            from_id: from_id.to_hex(),
            to_id: to_id.to_hex(),
            dry_run: a.dry_run,
        };
        return emit(json, &rep, || {
            println!(
                "promoted {} -> {} (dry_run={})",
                from_id.short_hex_8(),
                to_id.short_hex_8(),
                rep.dry_run
            );
        });
    }

    if a.paths.is_empty() {
        bail!(
            "provide media <PATHS> to import (or --list-links / --confirm-link / --reject-link / --promote)"
        );
    }

    if a.relink {
        let opts = RelinkOptions {
            role: a.role.into(),
            match_opts: MatchOptions {
                max_hamming: a.max_hamming,
                capture_time_tolerance_ms: a.time_tolerance_ms,
            },
            replace_missing: a.replace_missing,
            dry_run: a.dry_run,
        };
        let (_, report) = mutate_writable_catalog_batch(&target, a.dry_run, |state| {
            Ok(relink_catalog_paths(state, &actor, &a.paths, &opts)?)
        })?;
        return emit(json, &report, || {
            println!(
                "relink scanned={} relinked={} exact={} promoted={} suggestions={} dry_run={}",
                report.files_scanned,
                report.relinked_locations,
                report.exact_matches,
                report.surrogates_promoted,
                report.suggestions_created,
                a.dry_run
            );
            for w in &report.warnings {
                eprintln!("warning: {w}");
            }
        });
    }

    let endpoint_uri = a
        .endpoint_uri
        .as_deref()
        .map(EndpointUri::parse)
        .transpose()?;
    let opts = IngestOptions {
        role: a.role.into(),
        endpoint_uri,
        root_dir: a.root,
        match_opts: MatchOptions {
            max_hamming: a.max_hamming,
            capture_time_tolerance_ms: a.time_tolerance_ms,
        },
        create_new_on_ambiguous: !a.no_create_on_ambiguous,
        dry_run: a.dry_run,
    };
    let (_, report) = mutate_writable_catalog_batch(&target, a.dry_run, |state| {
        Ok(ingest_paths_into_state(state, &actor, &a.paths, &opts)?)
    })?;
    emit(json, &report, || {
        println!(
            "import scanned={} created={} exact={} promoted={} auto_linked={} suggestions={} dry_run={}",
            report.files_scanned,
            report.assets_created,
            report.exact_matches,
            report.surrogates_promoted,
            report.auto_linked,
            report.suggestions_created,
            a.dry_run
        );
        for w in &report.warnings {
            eprintln!("warning: {w}");
        }
    })
}

fn cmd_export(
    cli_lib: Option<&Path>,
    a: ExportArgs,
    cfg: &MudroomConfig,
    json: bool,
) -> Result<()> {
    let target = resolve_library_path(cli_lib, Some(cfg));
    let (mut cat, root) = CatalogTarget::open_existing(Some(&target))?;
    let (mut state, _) = cat.load_state_and_events()?;

    if a.records {
        let target_id = if let Some(ref tid) = a.target_id {
            mudroom_catalog::sanitize_publish_uri(tid)
        } else if let Some(ref loc_name) = a.location {
            let configured: Vec<(String, String)> = cfg
                .library
                .repo_remotes
                .iter()
                .map(|r| (r.name.clone(), r.redacted_uri.clone()))
                .collect();
            let resolved =
                mudroom_catalog::resolve_existing_location_uri(&state, loc_name, &configured)?;
            mudroom_catalog::sanitize_publish_uri(&resolved)
        } else if let Some(ref raw) = a.to {
            let dest = if raw.contains("://") {
                raw.clone()
            } else {
                let p = Path::new(raw);
                let abs = if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    std::env::current_dir()?.join(p)
                };
                format!("file://{}", abs.display())
            };
            mudroom_catalog::sanitize_publish_uri(&dest)
        } else {
            bail!("--records requires --target-id, --to, or --location");
        };
        let recs = mudroom_catalog::list_publish_records(&state, &target_id, a.scope.as_deref());
        return emit(json, &recs, || {
            println!("export_records={} target={}", recs.len(), target_id);
            for r in &recs {
                println!(
                    "  {}:{} {:?} {:?}",
                    r.asset_id.short_hex_8(),
                    r.variant_id,
                    r.status,
                    r.remote_url
                );
            }
        });
    }

    let (raw_destination, target_kind) = if let Some(ref loc_name) = a.location {
        let configured: Vec<(String, String)> = cfg
            .library
            .repo_remotes
            .iter()
            .map(|r| (r.name.clone(), r.redacted_uri.clone()))
            .collect();
        let resolved =
            mudroom_catalog::resolve_existing_location_uri(&state, loc_name, &configured)?;
        (
            resolved,
            mudroom_catalog::PublishTargetKind::ExistingLocation {
                endpoint_name: loc_name.clone(),
            },
        )
    } else {
        let raw =
            a.to.clone()
                .ok_or_else(|| anyhow!("must provide --to <DST> or --location <NAME>"))?;
        let dest = if raw.contains("://") {
            raw
        } else {
            let p = Path::new(&raw);
            let abs = if p.is_absolute() {
                p.to_path_buf()
            } else {
                std::env::current_dir()?.join(p)
            };
            format!("file://{}", abs.display())
        };
        let kind = mudroom_catalog::PublishTargetKind::infer_from_uri(&dest);
        (dest, kind)
    };

    let clean_dest = mudroom_catalog::sanitize_publish_uri(&raw_destination);
    let target_id =
        mudroom_catalog::sanitize_publish_uri(a.target_id.as_deref().unwrap_or(&clean_dest));

    let query_str = a.query.or(a.query_flag);
    let selector = if let Some(q) = query_str {
        mudroom_catalog::EditSelector::Query(q)
    } else if let Some(ref col) = a.collection {
        mudroom_catalog::EditSelector::Collection(col.clone())
    } else if !a.assets.is_empty() {
        let mut ids = Vec::with_capacity(a.assets.len());
        for raw in &a.assets {
            ids.push(resolve_asset_by_prefix(&state, raw)?);
        }
        mudroom_catalog::EditSelector::Assets(ids)
    } else {
        mudroom_catalog::EditSelector::All
    };

    let format = match a.format {
        PublishFormatArg::Jpeg => mudroom_catalog::ExportImageFormat::Jpeg { quality: a.quality },
        PublishFormatArg::Png => mudroom_catalog::ExportImageFormat::Png,
        PublishFormatArg::Tiff => mudroom_catalog::ExportImageFormat::Tiff,
    };
    let metadata_policy = match a.metadata_policy {
        PublishMetadataPolicyArg::KeepAll => libimg_core::MetadataPolicy::KeepAll,
        PublishMetadataPolicyArg::WebSafe => libimg_core::MetadataPolicy::web_safe(),
        PublishMetadataPolicyArg::StripAllExceptColor => {
            libimg_core::MetadataPolicy::StripAllExceptColor
        }
    };
    let offline_policy = match (a.offline, a.allow_proxy_fallback) {
        (PublishOfflineArg::Fail, _) => mudroom_catalog::PublishOffline::FailIfAnyOffline,
        (PublishOfflineArg::UseProxy, _) | (PublishOfflineArg::Skip, true) => {
            mudroom_catalog::PublishOffline::UseProxyIfAvailable
        }
        (PublishOfflineArg::Skip, false) => mudroom_catalog::PublishOffline::SkipOffline,
    };
    let preset = mudroom_catalog::PublishRenderPreset {
        format,
        max_edge_px: a.max_edge,
        metadata_policy,
        embed_xmp: metadata_policy != libimg_core::MetadataPolicy::StripAllExceptColor,
        write_sidecar_xmp: a.write_sidecar_xmp,
    };
    let target_cfg = mudroom_catalog::PublishTargetConfig {
        target_id,
        destination_uri: clean_dest.clone(),
        target_kind,
        scope_id: a.scope.clone(),
        offline_policy,
        retract_removed: a.retract_removed,
        force: a.force,
    };
    let mut roots = a.search_roots.clone();
    if let Some(r) = root {
        roots.push(r);
    }

    let plan =
        mudroom_catalog::plan_publish(&state, &selector, &a.variant, target_cfg, preset, &roots)?;

    if a.dry_run {
        return emit(json, &plan, || {
            println!(
                "dry-run export: new={} modified={} unchanged={} offline_blocked={} removed={}",
                plan.summary.new_count,
                plan.summary.modified_count,
                plan.summary.unchanged_count,
                plan.summary.offline_blocked_count,
                plan.summary.removed_count
            );
        });
    }

    let mut dest_box: Box<dyn mudroom_catalog::PublishDestination> = if raw_destination
        .starts_with("file://")
        || raw_destination.starts_with("applephotos://")
    {
        mudroom_catalog::open_builtin_publish_destination(
            &raw_destination,
            a.bundle_dir.as_deref(),
        )?
    } else {
        let uri = EndpointUri::parse(&raw_destination)?;
        let dest = mudroom_io::open_dest_with(
            &uri,
            &mudroom_io::HttpConfig::default(),
            &cfg.cloud,
            &cfg.nas,
        )?;
        Box::new(MudroomIoPublishDest {
            dest,
            sanitized_base_uri: clean_dest,
        })
    };

    let now_ms = now_utc_ms();
    let mut clock = cat.new_clock(&state, now_ms)?;
    let (events, report) = mudroom_catalog::execute_publish_plan(
        &mut state,
        &mut clock,
        now_ms,
        &plan,
        dest_box.as_mut(),
        &libimg_core::ResourceBudget::default(),
    )?;
    cat.commit_events(&events, &state)?;

    emit(json, &report, || {
        println!(
            "exported={} unchanged={} offline={} retracted={}",
            report.published, report.skipped_unchanged, report.skipped_offline, report.retracted
        );
    })
}

fn cmd_convert(a: ConvertArgs, json: bool) -> Result<()> {
    if a.inspect || a.dst.is_none() {
        let sp = Spinner::start_if(!json, "Inspecting external catalog...");
        let fmt = match a.from {
            Some(f) => f,
            None => CatalogFormat::infer_from_path(&a.src)?,
        };
        let actor = ActorId::parse(&a.actor)?;
        let cat_id = a.id.unwrap_or_else(|| default_catalog_id(&a.src));
        let mut opts = ImportOptions::new(actor, cat_id);
        opts.ignore_locks = a.ignore_locks;
        opts.previews = a.previews.into();
        opts.policy = a.policy.build();
        opts.sidecar_naming = opts.policy.sidecar_naming;

        let out = import_with_format(fmt, &a.src, &opts)?;
        sp.finish_clear();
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

        return emit(json, &summary, || {
            let t = Theme::stdout();
            if t.is_human() {
                println!(
                    "{} format={} catalog_id={} assets={} collections={} variants={} tags={} diagnostics(L={} A={} P={}) conflicts={} warnings={}",
                    t.header("mud lib convert --inspect", None),
                    t.code(&summary.format.to_string()),
                    t.accent(&summary.catalog_id),
                    t.ok(&summary.assets.to_string()),
                    summary.collections,
                    summary.variants,
                    summary.tags,
                    summary.report.count_tier(FidelityTier::Lossless),
                    summary.report.count_tier(FidelityTier::Approximate),
                    summary.report.count_tier(FidelityTier::Passthrough),
                    summary.report.conflicts.len(),
                    summary.report.warnings.len(),
                );
            } else {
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
            }
        });
    }

    let dst = a.dst.as_ref().expect("checked dst is Some");
    let sp = Spinner::start_if(!json, "Converting external catalog...");
    let src_fmt = match a.from {
        Some(f) => f,
        None => CatalogFormat::infer_from_path(&a.src)?,
    };
    let dst_fmt = match a.to {
        Some(f) => f,
        None => infer_target_format(dst)?,
    };
    let actor = ActorId::parse(&a.actor)?;
    let cat_id = a.id.unwrap_or_else(|| default_catalog_id(&a.src));
    let policy = a.policy.build();

    let mut import_opts = ImportOptions::new(actor, cat_id);
    import_opts.ignore_locks = a.ignore_locks;
    import_opts.previews = a.previews.into();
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
        convert_catalog(src_fmt, &a.src, dst_fmt, dst, &import_opts, &export_opts)?;
    sp.finish_clear();

    emit(json, &report, || {
        let t = Theme::stdout();
        if t.is_human() {
            println!(
                "{} {} {} {} (catalog_id={}, dry_run={}): imported={}, exported_sidecars={}, diagnostics(import L/A/P={}/{}/{}, export L/A/P={}/{}/{}), judgment_calls={}",
                t.ok(t.glyphs().ok),
                t.code(&report.source_format.to_string()),
                t.dim(t.glyphs().arrow),
                t.code(&report.target_format.to_string()),
                t.accent(&report.catalog_id),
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
        } else {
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
        }
    })
}

fn cmd_query(cli_lib: Option<&Path>, a: QueryArgs, cfg: &MudroomConfig, json: bool) -> Result<()> {
    let json = json || a.format == SearchFormatArg::Json;
    let target = resolve_library_path(cli_lib, Some(cfg));

    let has_mutations = a.rate.is_some()
        || a.flag.is_some()
        || a.color.is_some()
        || !a.tag_ops.is_empty()
        || !a.collection_ops.is_empty();
    let mode_count = u8::from(a.list_collections)
        + u8::from(a.list_people)
        + u8::from(a.list_tags)
        + u8::from(!a.person_ops.is_empty())
        + u8::from(has_mutations);
    if mode_count > 1 {
        bail!(
            "cannot combine --list-collections, --list-people, --list-tags, --person, or metadata/tag/collection mutations"
        );
    }
    if !a.assets.is_empty() && !a.query.trim().is_empty() {
        bail!("cannot combine --assets with a positional <QUERY>");
    }
    if mode_count > 0 && a.save_smart.is_some() {
        bail!("--save-smart can only be used with plain search queries");
    }

    if a.list_collections {
        return cmd_query_list_collections(&target, json);
    }
    if a.list_people {
        return cmd_query_list_people(&target, json);
    }
    if a.list_tags {
        return cmd_query_list_tags(&target, &a, json);
    }
    if !a.person_ops.is_empty() {
        return cmd_query_people_ops(&target, &a, json);
    }
    if has_mutations {
        return cmd_query_mutate(&target, &a, json);
    }
    if !a.assets.is_empty() {
        bail!(
            "--assets requires --list-tags, --person, or a mutation flag (--rate/--flag/--color/--tag/--collection)"
        );
    }

    cmd_query_search(cli_lib, target, a, cfg, json)
}

fn cmd_query_list_collections(target: &Path, json: bool) -> Result<()> {
    let (cat, _) = CatalogTarget::open_existing(Some(target))?;
    let (state, _) = cat.load_state_and_events()?;
    let rows: Vec<CollectionRowReport> = state
        .active_collections()
        .into_iter()
        .map(|c| {
            let (kind, item_count, query) = match c.kind {
                CollectionKind::Static { items } => ("static".to_owned(), items.len(), None),
                CollectionKind::Smart { query } => ("smart".to_owned(), 0, Some(query)),
                CollectionKind::Container => ("container".to_owned(), 0, None),
            };
            CollectionRowReport {
                id: c.id.to_string(),
                name: c.name,
                kind,
                item_count,
                query,
            }
        })
        .collect();
    emit(json, &rows, || {
        println!("collections={}", rows.len());
        for r in &rows {
            println!(
                "  {} ({}, items={}) \"{}\"",
                r.id, r.kind, r.item_count, r.name
            );
        }
    })
}

fn cmd_query_list_people(target: &Path, json: bool) -> Result<()> {
    let (cat, _) = CatalogTarget::open(Some(target))?;
    let (state, _) = cat.load_state_and_events()?;
    let overview = mudroom_catalog::summarize_people_and_clusters(&state);
    emit(json, &overview, || {
        println!(
            "people={} clusters={}",
            overview.people.len(),
            overview.clusters.len()
        );
        for p in &overview.people {
            println!(
                "  {} ({}) faces={}",
                p.person.display_name, p.person.id, p.region_count
            );
        }
        for c in &overview.clusters {
            println!(
                "  cluster {} regions={} hidden={}",
                c.cluster_id, c.region_count, c.hidden
            );
        }
    })
}

fn resolve_target_asset_ids(
    state: &CatalogState,
    a: &QueryArgs,
    allow_all: bool,
) -> Result<Vec<AssetId>> {
    if !a.assets.is_empty() {
        return a
            .assets
            .iter()
            .map(|raw| resolve_asset_by_prefix(state, raw))
            .collect();
    }
    let (_, pq) = build_cli_predicate_query(a)?;
    if let Some(ref pred) = pq.predicate {
        if a.limit.is_none() && a.offset == 0 {
            pred.validate()?;
            return Ok(state
                .active_assets()
                .into_iter()
                .filter(|asst| pred.matches_in(asst, state))
                .map(|asst| asst.id)
                .collect());
        }
        let hits = search_catalog_state_with_predicate(state, &pq)?;
        return Ok(hits.into_iter().map(|h| h.asset_id).collect());
    }
    if allow_all || a.all {
        return Ok(state
            .active_assets()
            .into_iter()
            .map(|asst| asst.id)
            .collect());
    }
    bail!("refusing to mutate entire library on empty query (pass a query, `--assets`, or `--all`)")
}

fn cmd_query_list_tags(target: &Path, a: &QueryArgs, json: bool) -> Result<()> {
    let state = load_state_from_writable_target(target)?;
    let selected_ids: std::collections::HashSet<AssetId> =
        resolve_target_asset_ids(&state, a, true)?
            .into_iter()
            .collect();
    let ns_filter = a.tag_ns.as_deref().map(|s| s.trim().to_ascii_lowercase());
    let mut rows = Vec::new();
    for asset in state.active_assets() {
        if !selected_ids.contains(&asset.id) {
            continue;
        }
        let aid_hex = asset.id.to_hex();
        for pt in project_asset_typed_tags(&asset) {
            if ns_filter
                .as_deref()
                .is_some_and(|ns| pt.key.namespace() != ns)
            {
                continue;
            }
            if let Some(src_want) = a.tag_source {
                let ok = match src_want {
                    TagSourceFilterArg::Human => pt.source == ProjectedTagSource::Human,
                    TagSourceFilterArg::Auto => pt.source == ProjectedTagSource::Auto,
                    TagSourceFilterArg::Rejected => pt.source == ProjectedTagSource::Rejected,
                    TagSourceFilterArg::Canonical => pt.source == ProjectedTagSource::Canonical,
                };
                if !ok {
                    continue;
                }
            }
            rows.push(TagRowReport {
                asset_id: aid_hex.clone(),
                key: pt.key.canonical_key(),
                kind: pt.value.kind().as_str().to_owned(),
                value: pt.value,
                source: pt.source.as_str().to_owned(),
                confidence: pt.confidence,
            });
        }
    }
    let rep = TagListReport {
        catalog_id: state.catalog_id,
        total: rows.len(),
        tags: rows,
    };
    emit(json, &rep, || {
        println!("tags library={} total={}", rep.catalog_id, rep.total);
        for t in &rep.tags {
            println!(
                "  {} {} ({}) source={} conf={:?} val={:?}",
                &t.asset_id[..8.min(t.asset_id.len())],
                t.key,
                t.kind,
                t.source,
                t.confidence,
                t.value
            );
        }
    })
}

fn cmd_query_people_ops(target: &Path, a: &QueryArgs, json: bool) -> Result<()> {
    let (mut cat, _) = CatalogTarget::open(Some(target))?;
    let (mut state, _) = cat.load_state_and_events()?;
    let now_ms = now_utc_ms();
    let mut clock = cat.new_clock(&state, now_ms)?;
    let actor = clock.last().actor_id.clone();
    let mut emitted = Vec::new();
    let mut last_report: Option<serde_json::Value> = None;

    for spec in &a.person_ops {
        if let Some(rest) = spec.strip_prefix("add-region:") {
            let aid = single_target_asset_id(&state, a)?;
            let mut segs = rest.splitn(3, ':');
            let head = segs.next().unwrap_or("");
            let (rid_s, rect_s) = head.split_once('@').ok_or_else(|| {
                anyhow!(
                    "add-region requires '<region_id>@<x,y,w,h>[:<person_id>[:<display_name>]]'"
                )
            })?;
            let parts: Vec<f32> = rect_s
                .split(',')
                .map(|s| s.trim().parse::<f32>())
                .collect::<std::result::Result<Vec<_>, _>>()
                .with_context(|| format!("parse rect '{rect_s}'"))?;
            if parts.len() != 4 {
                bail!("rect must have 4 floats 'x,y,w,h'");
            }
            let pid_s = segs.next().map(str::trim).filter(|s| !s.is_empty());
            let disp = segs
                .next()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let rid = mudroom_catalog::RegionId::parse(rid_s.trim())?;
            let subject = match pid_s {
                Some(c) if c.starts_with("cluster=") => mudroom_catalog::RegionSubject::Cluster(
                    mudroom_catalog::ClusterId::parse(c.trim_start_matches("cluster="))?,
                ),
                Some(p) => {
                    mudroom_catalog::RegionSubject::Named(mudroom_catalog::PersonId::parse(p)?)
                }
                None => mudroom_catalog::RegionSubject::Unassigned,
            };
            let region = mudroom_catalog::FaceRegion {
                id: rid,
                rect: mudroom_catalog::RegionRect {
                    x: parts[0],
                    y: parts[1],
                    w: parts[2],
                    h: parts[3],
                },
                kind: mudroom_catalog::RegionKind::Face,
                subject,
                display_name: disp,
                provenance: TagProvenance::Human {
                    actor_id: actor.clone(),
                },
                detector_landmarks: None,
            };
            let ev = mudroom_catalog::upsert_face_region(
                &mut state,
                &mut clock,
                now_ms,
                aid,
                region.clone(),
            )?;
            emitted.push(ev);
            last_report = Some(serde_json::to_value(&region)?);
        } else if let Some(rest) = spec.strip_prefix("confirm:") {
            let aid = single_target_asset_id(&state, a)?;
            let (rid_s, pid_s) = rest
                .split_once('=')
                .ok_or_else(|| anyhow!("confirm requires 'confirm:<region_id>=<person_id>'"))?;
            let rid = mudroom_catalog::RegionId::parse(rid_s.trim())?;
            let pid = mudroom_catalog::PersonId::parse(pid_s.trim())?;
            let ev = mudroom_catalog::assign_region_person(
                &mut state,
                &mut clock,
                now_ms,
                aid,
                rid.clone(),
                pid.clone(),
            )?;
            emitted.push(ev);
            last_report =
                Some(serde_json::json!({"asset_id": aid, "region_id": rid, "person_id": pid}));
        } else if let Some(rest) = spec.strip_prefix("reject:") {
            let aid = single_target_asset_id(&state, a)?;
            let (rid_s, reason_s) = rest.split_once('=').unwrap_or((rest, "not-a-face"));
            let rid = mudroom_catalog::RegionId::parse(rid_s.trim())?;
            let rej = if let Some(pid) = reason_s.strip_prefix("wrong-person:") {
                RejectReason::WrongPerson(pid.to_owned())
            } else if reason_s == "dismissed-auto" {
                RejectReason::DismissedAutoTag
            } else {
                RejectReason::NotAFace
            };
            let ev = mudroom_catalog::reject_region(
                &mut state,
                &mut clock,
                now_ms,
                aid,
                rid.clone(),
                rej,
            )?;
            emitted.push(ev);
            last_report =
                Some(serde_json::json!({"asset_id": aid, "region_id": rid, "rejected": true}));
        } else if let Some(rest) = spec.strip_prefix("name-cluster:") {
            let (cid_s, rhs) = rest.split_once('=').ok_or_else(|| {
                anyhow!(
                    "name-cluster requires 'name-cluster:<cluster_id>=<person_id>[:<display_name>]'"
                )
            })?;
            let (pid_s, disp_s) = rhs.split_once(':').unwrap_or((rhs, rhs));
            let cid = mudroom_catalog::ClusterId::parse(cid_s.trim())?;
            let pid = mudroom_catalog::PersonId::parse(pid_s.trim())?;
            let ev = mudroom_catalog::name_cluster(
                &mut state,
                &mut clock,
                now_ms,
                cid.clone(),
                disp_s.trim().to_owned(),
                Some(pid.clone()),
            )?;
            emitted.push(ev);
            last_report = Some(
                serde_json::json!({"cluster_id": cid, "person_id": pid, "display_name": disp_s.trim()}),
            );
        } else if let Some(rest) = spec.strip_prefix("merge:") {
            let (src_s, dst_s) = rest.split_once("=>").ok_or_else(|| {
                anyhow!("merge requires 'merge:<source_person_id>=><target_person_id>'")
            })?;
            let src = mudroom_catalog::PersonId::parse(src_s.trim())?;
            let dst = mudroom_catalog::PersonId::parse(dst_s.trim())?;
            let ev = mudroom_catalog::merge_persons(
                &mut state,
                &mut clock,
                now_ms,
                src.clone(),
                dst.clone(),
            )?;
            emitted.push(ev);
            last_report = Some(serde_json::json!({"merged": src, "into": dst}));
        } else if let Some(xmp_raw) = spec.strip_prefix("sync-xmp:") {
            let aid = single_target_asset_id(&state, a)?;
            let xmp_path = PathBuf::from(xmp_raw.trim());
            let sidecar = mudroom_catalog::sync_asset_regions_to_xmp(&state, aid, None)
                .ok_or_else(|| anyhow!("asset '{aid}' not found"))?;
            if !a.dry_run {
                sidecar.write_file(&xmp_path)?;
            }
            last_report = Some(serde_json::json!({
                "asset_id": aid,
                "xmp_path": xmp_path,
                "regions": sidecar.metadata.face_regions.len(),
            }));
        } else {
            bail!("unsupported --person op '{spec}'");
        }
    }

    if !a.dry_run && !emitted.is_empty() {
        cat.commit_events(&emitted, &state)?;
    }
    let payload = last_report.unwrap_or_else(|| serde_json::json!({"events": emitted.len()}));
    emit(json, &payload, || {
        println!(
            "person ops applied (events={}, dry_run={})",
            emitted.len(),
            a.dry_run
        );
    })
}

fn single_target_asset_id(state: &CatalogState, a: &QueryArgs) -> Result<AssetId> {
    let ids = resolve_target_asset_ids(state, a, false)?;
    match ids.len() {
        1 => Ok(ids[0]),
        0 => bail!("no asset matched"),
        n => bail!("expected 1 target asset, matched {n}"),
    }
}

fn cmd_query_mutate(target: &Path, a: &QueryArgs, json: bool) -> Result<()> {
    let actor = ActorId::parse(&a.actor)?;
    let (mut cat, _) = CatalogTarget::open_existing(Some(target))?;
    let (mut state, _) = cat.load_state_and_events()?;
    let now_ms = now_utc_ms();
    let mut clock = cat.new_clock(&state, now_ms)?;
    let mut events = Vec::new();

    // Standalone static collection creation (`=Name`) does not require asset targets.
    let mut asset_collection_ops = Vec::new();
    for spec in &a.collection_ops {
        if let Some(name_raw) = spec.strip_prefix('=') {
            let trimmed = name_raw.trim();
            if trimmed.is_empty() {
                bail!("collection name cannot be empty");
            }
            let col_id = slugify_collection_id_with_prefix("col-", trimmed)?;
            let ev = CatalogEvent::new(
                clock.tick(now_ms),
                CatalogOp::UpsertCollection {
                    id: col_id,
                    name: trimmed.to_owned(),
                    parent_id: None,
                    role: CollectionRole::Album,
                    sort_order: 0,
                    smart_query: None,
                },
            )?;
            state.apply_event(&ev)?;
            events.push(ev);
        } else {
            asset_collection_ops.push(spec.as_str());
        }
    }

    let needs_assets = a.rate.is_some()
        || a.flag.is_some()
        || a.color.is_some()
        || !a.tag_ops.is_empty()
        || !asset_collection_ops.is_empty();

    let target_ids = if needs_assets {
        resolve_target_asset_ids(&state, a, false)?
    } else {
        Vec::new()
    };

    let expanded_tag_ops = expand_tag_ops(&a.tag_ops, a.tag_kind);

    for &aid in &target_ids {
        if let Some(r) = a.rate {
            let ev = CatalogEvent::new(
                clock.tick(now_ms),
                CatalogOp::SetRating {
                    asset_id: aid,
                    rating: Rating::new(r)?,
                },
            )?;
            state.apply_event(&ev)?;
            events.push(ev);
        }
        if let Some(f) = a.flag {
            let ev = CatalogEvent::new(
                clock.tick(now_ms),
                CatalogOp::SetFlag {
                    asset_id: aid,
                    flag: f,
                },
            )?;
            state.apply_event(&ev)?;
            events.push(ev);
        }
        if let Some(ref c) = a.color {
            let color_label = if c.trim().eq_ignore_ascii_case("none") || c.trim().is_empty() {
                None
            } else {
                Some(ColorLabel::parse(c)?)
            };
            let ev = CatalogEvent::new(
                clock.tick(now_ms),
                CatalogOp::SetColorLabel {
                    asset_id: aid,
                    label: color_label,
                },
            )?;
            state.apply_event(&ev)?;
            events.push(ev);
        }

        for spec in &expanded_tag_ops {
            let op = parse_tag_op_for_asset(&state, aid, &actor, spec, a)?;
            let ev = CatalogEvent::new(clock.tick(now_ms), op)?;
            state.apply_event(&ev)?;
            events.push(ev);
        }
    }

    for spec in asset_collection_ops {
        let (is_add, col_spec) = if let Some(rest) = spec.strip_prefix('+') {
            (true, rest.trim())
        } else if let Some(rest) = spec.strip_prefix('-') {
            (false, rest.trim())
        } else {
            bail!("--collection op '{spec}' must start with '+', '-', or '='");
        };
        if col_spec.is_empty() {
            bail!("collection name/ID cannot be empty");
        }
        let col_id = match find_collection_id(&state, col_spec)? {
            Some(id) => id,
            None if is_add => {
                let id = slugify_collection_id_with_prefix("col-", col_spec)?;
                let ev = CatalogEvent::new(
                    clock.tick(now_ms),
                    CatalogOp::UpsertCollection {
                        id: id.clone(),
                        name: col_spec.to_owned(),
                        parent_id: None,
                        role: CollectionRole::Album,
                        sort_order: 0,
                        smart_query: None,
                    },
                )?;
                state.apply_event(&ev)?;
                events.push(ev);
                id
            }
            None => bail!("collection '{col_spec}' not found"),
        };
        let existing_len = match state
            .active_collections()
            .into_iter()
            .find(|c| c.id == col_id)
            .map(|c| c.kind)
        {
            Some(CollectionKind::Static { items }) => items.len(),
            _ => bail!("collection '{col_spec}' is not a static collection"),
        };
        let vid = mudroom_catalog::VariantId::master();
        for (idx, &aid) in target_ids.iter().enumerate() {
            let item = mudroom_catalog::VariantRef {
                asset_id: aid,
                variant_id: vid.clone(),
            };
            let op = if is_add {
                CatalogOp::AddCollectionItem {
                    collection_id: col_id.clone(),
                    item,
                    order_key: (existing_len + idx + 1) as f64,
                }
            } else {
                CatalogOp::RemoveCollectionItem {
                    collection_id: col_id.clone(),
                    item,
                }
            };
            let ev = CatalogEvent::new(clock.tick(now_ms), op)?;
            state.apply_event(&ev)?;
            events.push(ev);
        }
    }

    if !a.dry_run && !events.is_empty() {
        cat.commit_events(&events, &state)?;
    }

    let rep = QueryMutateReport {
        catalog_id: state.catalog_id,
        matched_assets: target_ids.len(),
        events_emitted: events.len(),
        dry_run: a.dry_run,
        asset_ids: target_ids.iter().map(|id| id.to_hex()).collect(),
    };
    emit(json, &rep, || {
        println!(
            "updated {} asset(s) (events={}, dry_run={})",
            rep.matched_assets, rep.events_emitted, rep.dry_run
        );
    })
}

fn expand_tag_ops(raw_ops: &[String], tag_kind: TagKindArg) -> Vec<String> {
    let mut out = Vec::with_capacity(raw_ops.len());
    for spec in raw_ops {
        if !matches!(tag_kind, TagKindArg::Geo) && !spec.contains('=') && spec.contains(',') {
            for part in spec.split(',') {
                let t = part.trim();
                if !t.is_empty() {
                    out.push(t.to_owned());
                }
            }
        } else {
            out.push(spec.clone());
        }
    }
    out
}

fn parse_tag_op_for_asset(
    state: &CatalogState,
    aid: AssetId,
    actor: &ActorId,
    spec: &str,
    a: &QueryArgs,
) -> Result<CatalogOp> {
    if let Some(rest) = spec.strip_prefix("auto:") {
        let (k, v) = rest
            .split_once('=')
            .ok_or_else(|| anyhow!("auto tag op requires 'auto:<key>=<value>'"))?;
        let model = a
            .model
            .as_deref()
            .ok_or_else(|| anyhow!("--model is required with 'auto:' tag op"))?;
        let confidence = a
            .confidence
            .ok_or_else(|| anyhow!("--confidence is required with 'auto:' tag op"))?;
        let key = TagKey::parse_user(k.trim())?;
        let val = parse_typed_tag_value(v, a.tag_kind.into(), a.tag_unit.clone())?;
        let prov = TagProvenance::Auto {
            model: model.to_owned(),
            model_version: a.model_version.clone(),
            confidence,
        };
        prov.validate()?;
        return Ok(CatalogOp::SetTypedTag {
            asset_id: aid,
            key,
            value: Some(val),
            provenance: prov,
        });
    }
    if let Some(rest) = spec.strip_prefix("confirm:") {
        let asset = state
            .get_asset(aid)
            .ok_or_else(|| anyhow!("asset {aid} not found"))?;
        let (k_raw, val_opt) = match rest.split_once('=') {
            Some((k, v)) => (k.trim(), Some(v)),
            None => (rest.trim(), None),
        };
        let key = resolve_tag_key(&asset, k_raw)?;
        let val = match val_opt {
            Some(raw) => parse_typed_tag_value(raw, a.tag_kind.into(), a.tag_unit.clone())?,
            None => asset
                .metadata
                .typed_tags
                .get(&key)
                .map(|e| e.value.clone())
                .ok_or_else(|| {
                    anyhow!(
                        "asset {} has no active typed tag '{}' to confirm",
                        aid.short_hex_8(),
                        key.canonical_key()
                    )
                })?,
        };
        return Ok(CatalogOp::EditTypedTagProvenance {
            asset_id: aid,
            key,
            action: TypedTagProvenanceAction::Confirm {
                actor_id: actor.clone(),
                value: val,
            },
        });
    }
    if let Some(rest) = spec.strip_prefix("reject:") {
        let asset = state
            .get_asset(aid)
            .ok_or_else(|| anyhow!("asset {aid} not found"))?;
        let key = resolve_tag_key(&asset, rest.trim())?;
        let reason = parse_reject_reason(a.reason.as_deref());
        return Ok(CatalogOp::EditTypedTagProvenance {
            asset_id: aid,
            key,
            action: TypedTagProvenanceAction::Reject {
                actor_id: actor.clone(),
                reason,
            },
        });
    }
    if let Some(rest) = spec.strip_prefix('+') {
        if let Some((k, v)) = rest.split_once('=') {
            let key = TagKey::parse_user(k.trim())?;
            let val = parse_typed_tag_value(v, a.tag_kind.into(), a.tag_unit.clone())?;
            return Ok(CatalogOp::SetTypedTag {
                asset_id: aid,
                key,
                value: Some(val),
                provenance: TagProvenance::Human {
                    actor_id: actor.clone(),
                },
            });
        }
        let path = TagPath::parse(rest.trim())?;
        return Ok(CatalogOp::AddTag {
            asset_id: aid,
            tag: path,
        });
    }
    if let Some(rest) = spec.strip_prefix('-') {
        let trimmed = rest.trim();
        let asset = state
            .get_asset(aid)
            .ok_or_else(|| anyhow!("asset {aid} not found"))?;
        if let Ok(key) = resolve_tag_key(&asset, trimmed)
            && (asset.metadata.typed_tags.contains_key(&key)
                || asset.metadata.rejected_tags.contains_key(&key))
        {
            return Ok(CatalogOp::EditTypedTagProvenance {
                asset_id: aid,
                key,
                action: TypedTagProvenanceAction::Remove,
            });
        }
        let path = TagPath::parse(trimmed)?;
        return Ok(CatalogOp::RemoveTag {
            asset_id: aid,
            tag: path,
        });
    }
    bail!("tag op '{spec}' must begin with '+', '-', 'auto:', 'confirm:', or 'reject:'")
}

fn cmd_query_search(
    cli_lib: Option<&Path>,
    default_target: PathBuf,
    a: QueryArgs,
    cfg: &MudroomConfig,
    json: bool,
) -> Result<()> {
    let started = Instant::now();
    let actor = ActorId::parse(&a.actor)?;
    let (parsed_ast, query) = build_cli_predicate_query(&a)?;

    let saved_smart_collection = if let Some(ref smart_name) = a.save_smart {
        let name = smart_name.trim();
        if name.is_empty() {
            bail!("--save-smart collection name cannot be empty");
        }
        let write_target = cli_lib.unwrap_or(&default_target);
        let pred = query.predicate.clone().ok_or_else(|| {
            anyhow!("--save-smart requires a non-empty query or facet filter predicate")
        })?;
        let existing_cols = load_state_from_writable_target(write_target)?.active_collections();
        let (col_id, parent_id, sort_order) = if let Some(c) = existing_cols
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(name))
        {
            if !matches!(c.kind, CollectionKind::Smart { .. }) {
                bail!(
                    "cannot overwrite non-smart collection '{}' ({}) with --save-smart",
                    c.name,
                    c.id
                );
            }
            (c.id.clone(), c.parent_id.clone(), c.sort_order)
        } else {
            let candidate = slugify_collection_id(name)?;
            if let Some(clash) = existing_cols.iter().find(|c| c.id == candidate) {
                bail!(
                    "generated smart collection id '{}' collides with existing collection '{}'",
                    candidate,
                    clash.name
                );
            }
            (candidate, None, 0)
        };
        if !a.dry_run {
            apply_op_to_writable_catalog(
                write_target,
                &actor,
                CatalogOp::UpsertCollection {
                    id: col_id.clone(),
                    name: name.to_owned(),
                    parent_id,
                    role: CollectionRole::SmartAlbum,
                    sort_order,
                    smart_query: Some(pred),
                },
            )?;
            Some(col_id.as_str().to_owned())
        } else {
            None
        }
    } else {
        None
    };

    let (backend, catalog_id, hits, explain) = if let Some(cat_path) = cli_lib {
        search_path_target(cat_path, &a, &actor, &parsed_ast, &query)?
    } else if let Some(ref db_path) = a.cache_db {
        if db_path.is_file() && !a.rebuild {
            let store = SqliteCatalogStore::open(db_path)?;
            let cid = store.catalog_id()?;
            let hits = store.search_with_predicate(&query)?;
            let ex = a
                .explain
                .then(|| sqlite_explain(parsed_ast.clone(), &query))
                .transpose()?;
            ("sqlite_fts5".to_owned(), cid, hits, ex)
        } else if let Some(ref hub_uri) = a.hub {
            let cat_id = a.id.clone().unwrap_or_else(|| "mudroom".to_owned());
            let state = load_remote_store_state(hub_uri, &cat_id, cfg)?;
            let store = SqliteCatalogStore::open(db_path)?;
            store.rebuild_from_state(&state)?;
            let cid = store.catalog_id()?;
            let hits = store.search_with_predicate(&query)?;
            let ex = a
                .explain
                .then(|| sqlite_explain(parsed_ast.clone(), &query))
                .transpose()?;
            ("sqlite_fts5".to_owned(), cid, hits, ex)
        } else if db_path.is_file() && a.rebuild {
            bail!(
                "cannot rebuild cache database '{}' without --library or --hub",
                db_path.display()
            );
        } else {
            bail!(
                "cache database '{}' does not exist; supply --library or --hub to build it",
                db_path.display()
            );
        }
    } else if let Some(ref hub_uri) = a.hub {
        let cat_id = a.id.clone().unwrap_or_else(|| "mudroom".to_owned());
        let state = load_remote_store_state(hub_uri, &cat_id, cfg)?;
        let cid = state.catalog_id.clone();
        let hits = search_catalog_state_with_predicate(&state, &query)?;
        let ex = if a.explain {
            Some(SearchExplain {
                parsed_ast,
                predicate: query.predicate.clone(),
                sql: "<in-memory CatalogState predicate evaluation>".to_owned(),
                params: Vec::new(),
            })
        } else {
            None
        };
        ("transport".to_owned(), cid, hits, ex)
    } else if default_target.is_file() {
        search_path_target(&default_target, &a, &actor, &parsed_ast, &query)?
    } else {
        bail!(
            "no Library found at '{}' (run `mud lib init`, or pass `--library`, `--cache-db`, or `--hub`)",
            default_target.display()
        );
    };

    let elapsed_us = u64::try_from(started.elapsed().as_micros()).unwrap_or(u64::MAX);
    let rep = SearchReport {
        backend,
        catalog_id,
        query: a.query,
        total: hits.len(),
        elapsed_us,
        saved_smart_collection,
        hits,
        explain,
    };
    let emit_json = json || a.format == SearchFormatArg::Json;
    emit(emit_json, &rep, || match a.format {
        SearchFormatArg::Paths => {
            for h in &rep.hits {
                for p in hit_best_paths(h) {
                    println!("{p}");
                }
            }
        }
        SearchFormatArg::Compact => {
            println!(
                "query backend={} library={} hits={} elapsed_us={}{}",
                rep.backend,
                rep.catalog_id,
                rep.total,
                rep.elapsed_us,
                rep.saved_smart_collection
                    .as_deref()
                    .map_or_else(String::new, |s| format!(" saved_smart={s}")),
            );
            if let Some(ref ex) = rep.explain {
                print_explain_text(ex);
            }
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
        }
        SearchFormatArg::Table | SearchFormatArg::Json => {
            println!(
                "query backend={} library={} hits={} elapsed_us={}{}",
                rep.backend,
                rep.catalog_id,
                rep.total,
                rep.elapsed_us,
                rep.saved_smart_collection
                    .as_deref()
                    .map_or_else(String::new, |s| format!(" saved_smart={s}")),
            );
            if let Some(ref ex) = rep.explain {
                print_explain_text(ex);
            }
            if !rep.hits.is_empty() {
                println!(
                    "{:<10} {:<6} {:<6} {:<20} {:<16} {:<24} PATH",
                    "ID", "RATING", "FLAG", "CAPTURED", "CAMERA", "TITLE"
                );
                for h in &rep.hits {
                    let cam = [h.camera_make.as_deref(), h.camera_model.as_deref()]
                        .into_iter()
                        .flatten()
                        .collect::<Vec<_>>()
                        .join(" ");
                    let cap = h.capture_time.as_deref().unwrap_or("-");
                    let title = h.title.as_deref().unwrap_or("-");
                    let path = hit_best_paths(h)
                        .first()
                        .map(String::as_str)
                        .or_else(|| h.filenames.first().map(String::as_str))
                        .unwrap_or("-");
                    println!(
                        "{:<10} {:<6} {:<6} {:<20} {:<16} {:<24} {}",
                        h.asset_id.short_hex_8(),
                        h.rating.as_i8(),
                        h.flag.as_str(),
                        cap.chars().take(20).collect::<String>(),
                        cam.chars().take(16).collect::<String>(),
                        title.chars().take(24).collect::<String>(),
                        path,
                    );
                }
            }
        }
    })
}

fn search_path_target(
    cat_path: &Path,
    a: &QueryArgs,
    actor: &ActorId,
    parsed_ast: &Option<mudroom_core::QueryExpr>,
    query: &CatalogPredicateQuery,
) -> Result<(
    String,
    String,
    Vec<mudroom_catalog::CatalogSearchHit>,
    Option<SearchExplain>,
)> {
    let resolved_lib = if cat_path.is_dir() && cat_path.join("library.sqlite").is_file() {
        Some(cat_path.join("library.sqlite"))
    } else if a.from.is_none()
        && cat_path.is_file()
        && CatalogFormat::infer_from_path(cat_path).is_err()
    {
        Some(cat_path.to_path_buf())
    } else {
        None
    };
    if let Some(lib_path) = resolved_lib
        && let Ok(lib) = LibraryStore::open_existing(&lib_path)
    {
        let cid = lib.catalog_id()?;
        if a.rebuild {
            let st = lib.load_state()?;
            lib.catalog_store().rebuild_from_state(&st)?;
        }
        let hits = lib.catalog_store().search_with_predicate(query)?;
        let ex = if a.explain {
            Some(sqlite_explain(parsed_ast.clone(), query)?)
        } else {
            None
        };
        return Ok(("sqlite_library".to_owned(), cid, hits, ex));
    }
    let cat_id = a.id.clone().unwrap_or_else(|| default_catalog_id(cat_path));
    let store = match &a.cache_db {
        Some(db_path) if db_path.is_file() && !a.rebuild => SqliteCatalogStore::open(db_path)?,
        Some(db_path) => {
            let state = import_catalog_state_for_search(
                cat_path,
                a.from,
                actor.clone(),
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
                actor.clone(),
                cat_id,
                a.ignore_locks,
            )?;
            let s = SqliteCatalogStore::open_in_memory()?;
            s.rebuild_from_state(&state)?;
            s
        }
    };
    let cid = store.catalog_id()?;
    let hits = store.search_with_predicate(query)?;
    let ex = if a.explain {
        Some(sqlite_explain(parsed_ast.clone(), query)?)
    } else {
        None
    };
    Ok(("sqlite_fts5".to_owned(), cid, hits, ex))
}

fn emit_library_status(
    lib: &LibraryStore,
    a: &StatusArgs,
    cfg: &MudroomConfig,
    json: bool,
    label: &str,
) -> Result<()> {
    let st = lib.status()?;
    let pending = lib.pending_local_events_count()?;
    let remotes = if a.offline {
        Vec::new()
    } else {
        lib.repo_sync_status(a.remote.as_deref(), cfg)?
    };
    let payload = LibraryStatusReport {
        library: st,
        local_sqlite_path: lib.local_path().map(Path::to_path_buf),
        pending_local_events: pending,
        remotes,
    };
    emit(json, &payload, || {
        let t = Theme::stdout();
        let path_str = payload
            .library
            .path
            .as_deref()
            .map_or_else(|| "<in-memory>".to_owned(), |p| p.display().to_string());
        println!(
            "{}",
            t.ok_line(&format!(
                "{label} '{}' (id={}, catalog_id={}, actor={}, assets={}, locations={}, index={}, watchers={}, remotes={}, pending={}, collections={}, variants={})",
                path_str,
                payload.library.library_id,
                payload.library.catalog_id,
                payload.library.actor_id,
                payload.library.assets,
                payload.library.locations_registered,
                payload.library.location_index_entries,
                payload.library.watchers,
                payload.library.repo_remotes,
                payload.pending_local_events,
                payload.library.collections,
                payload.library.variants
            ))
        );
        for rem in &payload.remotes {
            println!(
                "  remote {} [{}]: {} ahead={} behind={} health={:?}",
                rem.remote_name,
                rem.role.as_str(),
                rem.redacted_uri,
                rem.ahead_events,
                rem.behind_events,
                rem.health,
            );
        }
    })
}

fn emit_sync_reports(json: bool, reports: &[MirrorSyncReport], verb: &str) -> Result<()> {
    let list = reports.to_vec();
    emit(json, &list, || {
        let t = Theme::stdout();
        for r in reports {
            println!(
                "{}",
                t.ok_line(&format!(
                    "{verb} '{}' ({}) pushed={} pulled={} assets={} converged={}",
                    r.remote_name,
                    r.redacted_uri,
                    r.pushed_events,
                    r.pulled_events,
                    r.local_assets,
                    r.converged
                ))
            );
        }
    })
}

pub(crate) fn normalize_remote_uri(raw: &str) -> Result<(RepoBackendKind, String)> {
    let trimmed = raw.trim();
    if trimmed.contains("://") {
        let kind = if trimmed.ends_with(".sqlite") || trimmed.ends_with(".db") {
            RepoBackendKind::SqliteReplica
        } else {
            RepoBackendKind::TransportBundle
        };
        return Ok((kind, redact_uri_credentials(trimmed)));
    }
    let p = Path::new(trimmed);
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir()?.join(p)
    };
    let kind = if abs.extension().is_some_and(|e| e == "sqlite" || e == "db") || abs.is_file() {
        RepoBackendKind::SqliteReplica
    } else {
        RepoBackendKind::TransportBundle
    };
    Ok((kind, format!("file://{}", abs.display())))
}

fn parse_rebind_pair(raw: &str) -> Result<(String, String)> {
    let (from, to) = raw
        .split_once('=')
        .ok_or_else(|| anyhow!("--rebind-prefix requires <FROM>=<TO>, got '{raw}'"))?;
    if from.trim().is_empty() || to.trim().is_empty() {
        bail!("--rebind-prefix requires non-empty <FROM>=<TO>, got '{raw}'");
    }
    Ok((from.trim().to_owned(), to.trim().to_owned()))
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

fn build_cli_predicate_query(
    a: &QueryArgs,
) -> Result<(Option<mudroom_core::QueryExpr>, CatalogPredicateQuery)> {
    let mut clauses = Vec::new();
    let parsed_root = if a.raw_text {
        if !a.query.trim().is_empty() {
            clauses.push(SmartPredicate::TextQuery(a.query.clone()));
        }
        None
    } else {
        let parsed =
            parse_query(&a.query).map_err(|e| anyhow!("{}", e.format_with_input(&a.query)))?;
        if let Some(p) = SmartPredicate::from_parsed_query(&parsed)? {
            clauses.push(p);
        }
        parsed.root
    };
    if let Some(min_r) = a.min_rating {
        clauses.push(SmartPredicate::RatingGte(Rating::new(min_r)?));
    }
    if let Some(flag) = a.filter_flag {
        clauses.push(SmartPredicate::FlagIs(flag));
    }
    if let Some(ref color) = a.filter_color
        && !color.trim().is_empty()
    {
        clauses.push(SmartPredicate::ColorLabelIs(ColorLabel::parse(color)?));
    }
    if let Some(ref tag) = a.filter_tag
        && !tag.trim().is_empty()
    {
        clauses.push(SmartPredicate::TagSubtree(TagPath::parse(tag)?));
    }
    if let Some(ref col) = a.in_collection
        && !col.trim().is_empty()
    {
        clauses.push(SmartPredicate::CollectionMatch(col.trim().to_owned()));
    }
    let predicate = match clauses.len() {
        0 => None,
        1 => clauses.into_iter().next(),
        _ => Some(SmartPredicate::And(clauses)),
    };
    let pq = CatalogPredicateQuery {
        predicate,
        sort: a.sort.into(),
        desc: a.desc,
        limit: a.limit.unwrap_or(200),
        offset: a.offset,
    };
    Ok((parsed_root, pq))
}

fn apply_op_to_writable_catalog(
    catalog_path: &Path,
    actor: &ActorId,
    op: CatalogOp,
) -> Result<(CatalogState, CatalogEvent)> {
    let (mut target, _) = CatalogTarget::open_existing(Some(catalog_path))?;
    let (mut state, _) = target.load_state_and_events()?;
    let max_wall = state
        .actor_watermarks
        .values()
        .map(|t| t.wall_ms)
        .max()
        .unwrap_or(0);
    let mut clock = HlcClock::new(actor.clone(), max_wall);
    let ts = clock.tick(now_utc_ms().max(max_wall.saturating_add(1)));
    let ev = CatalogEvent::new(ts, op)?;
    state.apply_events(std::slice::from_ref(&ev))?;
    target.commit_events(std::slice::from_ref(&ev), &state)?;
    Ok((state, ev))
}

fn load_state_from_writable_target(catalog_path: &Path) -> Result<CatalogState> {
    let (target, _) = CatalogTarget::open_existing(Some(catalog_path))?;
    Ok(target.load_state_and_events()?.0)
}

fn mutate_writable_catalog_batch<T>(
    catalog_path: &Path,
    dry_run: bool,
    f: impl FnOnce(&mut CatalogState) -> Result<(Vec<CatalogEvent>, T)>,
) -> Result<(CatalogState, T)> {
    let (mut target, _) = CatalogTarget::open_existing(Some(catalog_path))?;
    let (mut state, _) = target.load_state_and_events()?;
    let (events, value) = f(&mut state)?;
    if !dry_run && !events.is_empty() {
        target.commit_events(&events, &state)?;
    }
    Ok((state, value))
}

fn slugify_collection_id_with_prefix(prefix: &str, name: &str) -> Result<CollectionId> {
    let mut slug = String::from(prefix);
    let mut prev_dash = true;
    for ch in name.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash {
            slug.push('-');
            prev_dash = true;
        }
    }
    let trimmed = slug.trim_end_matches('-');
    let base = prefix.trim_end_matches('-');
    let final_id = if trimmed == base || trimmed.is_empty() {
        format!("{prefix}{:08x}", now_utc_ms() as u32)
    } else {
        trimmed.to_owned()
    };
    CollectionId::parse(&final_id).map_err(Into::into)
}

fn slugify_collection_id(name: &str) -> Result<CollectionId> {
    slugify_collection_id_with_prefix("smart-", name)
}

fn find_collection_id(state: &CatalogState, spec: &str) -> Result<Option<CollectionId>> {
    let trimmed = spec.trim();
    if let Ok(cid) = CollectionId::parse(trimmed)
        && state.active_collections().iter().any(|c| c.id == cid)
    {
        return Ok(Some(cid));
    }
    let matches: Vec<CollectionId> = state
        .active_collections()
        .into_iter()
        .filter(|c| c.name == trimmed)
        .map(|c| c.id)
        .collect();
    match matches.len() {
        1 => Ok(Some(matches[0].clone())),
        0 => Ok(None),
        n => bail!("collection name '{spec}' is ambiguous across {n} collections; pass its ID"),
    }
}

fn hit_best_paths(h: &mudroom_catalog::CatalogSearchHit) -> &[String] {
    if !h.present_locations.is_empty() {
        &h.present_locations
    } else {
        &h.locations
    }
}

fn sqlite_explain(
    parsed_ast: Option<mudroom_core::QueryExpr>,
    query: &CatalogPredicateQuery,
) -> Result<SearchExplain> {
    let (sql, params) = explain_sqlite_predicate_sql(query)?;
    Ok(SearchExplain {
        parsed_ast,
        predicate: query.predicate.clone(),
        sql,
        params: params
            .into_iter()
            .map(|p| redact_uri_credentials(&p))
            .collect(),
    })
}

fn print_explain_text(ex: &SearchExplain) {
    println!(
        "  explain_ast: {}",
        redact_uri_credentials(&format!("{:?}", ex.parsed_ast))
    );
    println!(
        "  explain_predicate: {}",
        redact_uri_credentials(&format!("{:?}", ex.predicate))
    );
    println!("  explain_sql: {}", ex.sql);
    println!("  explain_params: {:?}", ex.params);
}

fn resolve_asset_by_prefix(state: &CatalogState, spec: &str) -> Result<AssetId> {
    let needle = spec.trim().to_ascii_lowercase();
    if needle.is_empty() {
        bail!("--assets cannot contain empty IDs");
    }
    if needle.len() == 64
        && let Ok(id) = AssetId::from_hex(&needle)
    {
        if state.get_asset(id).is_some() {
            return Ok(id);
        }
        bail!("asset {id} not found");
    }
    let matches: Vec<AssetId> = state
        .active_assets()
        .into_iter()
        .map(|a| a.id)
        .filter(|id| id.to_hex().starts_with(&needle))
        .collect();
    match matches.len() {
        0 => bail!("no active asset matches prefix '{spec}'"),
        1 => Ok(matches[0]),
        n => bail!("asset prefix '{spec}' is ambiguous across {n} assets; pass a longer prefix"),
    }
}

fn parse_typed_tag_value(raw: &str, kind: TagKind, unit: Option<String>) -> Result<TagValue> {
    let val = match kind {
        TagKind::Keyword => TagValue::Keyword {
            value: raw.to_owned(),
        },
        TagKind::Number => {
            let n: f64 = raw
                .trim()
                .parse()
                .map_err(|_| anyhow!("invalid finite number '{raw}'"))?;
            TagValue::Number { value: n, unit }
        }
        TagKind::Timestamp => {
            let ms = parse_timestamp_utc_ms(raw).ok_or_else(|| {
                anyhow!("invalid timestamp '{raw}' (expected ISO-8601/RFC-3339/YYYY-MM-DD)")
            })?;
            TagValue::Timestamp {
                utc_ms: ms,
                offset_minutes: None,
            }
        }
        TagKind::Geo => {
            let Some((lat_s, lon_s)) = raw.split_once(',') else {
                bail!("invalid geo coordinates '{raw}'; expected `<lat>,<lon>`");
            };
            let lat: f64 = lat_s
                .trim()
                .parse()
                .map_err(|_| anyhow!("invalid latitude '{lat_s}'"))?;
            let lon: f64 = lon_s
                .trim()
                .parse()
                .map_err(|_| anyhow!("invalid longitude '{lon_s}'"))?;
            TagValue::Geo {
                lat,
                lon,
                altitude_m: None,
            }
        }
    };
    val.validate()?;
    Ok(val)
}

fn parse_reject_reason(raw: Option<&str>) -> Option<RejectReason> {
    let s = raw?.trim();
    if s.is_empty() {
        return None;
    }
    match s.to_ascii_lowercase().as_str() {
        "dismissed" | "dismissed_auto_tag" => Some(RejectReason::DismissedAutoTag),
        "not-a-face" | "not_a_face" => Some(RejectReason::NotAFace),
        "ignored-cluster" | "ignored_cluster" => Some(RejectReason::IgnoredCluster),
        _ => Some(RejectReason::Custom(s.to_owned())),
    }
}

fn resolve_tag_key(asset: &mudroom_catalog::Asset, raw: &str) -> Result<TagKey> {
    let trimmed = raw.trim();
    if let Some(existing) = asset
        .metadata
        .typed_tags
        .keys()
        .chain(asset.metadata.rejected_tags.keys())
        .find(|k| k.canonical_key() == trimmed)
    {
        return Ok(existing.clone());
    }
    TagKey::parse_user(trimmed).map_err(Into::into)
}
