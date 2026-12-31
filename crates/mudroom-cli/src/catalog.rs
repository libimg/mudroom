use std::{
    path::{Path, PathBuf},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, bail};
use clap::{Args, Subcommand, ValueEnum};
use mudroom_catalog::{
    ActorId, CanonicalCatalogSnapshot, CaptureOnePickMapping, CatalogCheckout, CatalogEvent,
    CatalogFormat, CatalogOp, CatalogPredicateQuery, CatalogState, CatalogStore,
    CheckoutInitOptions, CheckoutMode, CollectionId, CollectionRole, ColorLabel, ColorLabelPolicy,
    ConversionPolicy, ConversionReport, ExportOptions, FidelityTier, Flag, FolderCollectionPolicy,
    HlcClock, ImportOptions, IngestOptions, LinkSuggestionStatus, LocationRole, MatchOptions,
    ParametricEditPolicy, PgParam, PickRejectPolicy, PreviewImportMode, ProjectedTagSource, Rating,
    RejectReason, RelinkOptions, SearchSort, SidecarConflictPolicy, SidecarNaming, SmartPredicate,
    SqliteCatalogStore, TagKey, TagKind, TagPath, TagProvenance, TagValue,
    TypedTagProvenanceAction, VirtualCopyPolicy, build_postgres_predicate_sql, convert_catalog,
    explain_sqlite_predicate_sql, import_with_format, ingest_paths_into_state, open_remote_hub,
    project_asset_typed_tags, promote_asset_in_state, relink_catalog_paths,
    resolve_link_suggestion, sync_with_events,
};
use mudroom_core::{
    AssetId, CloudConfig, EndpointUri, MudroomConfig, NasConfig, is_postgres_uri, parse_query,
    parse_timestamp_utc_ms, redact_uri_credentials,
};
use serde::Serialize;

use crate::style::{Spinner, Theme};
use crate::{
    config::{ConfigArgs, load_cfg},
    doctor::Redactor,
    emit,
};

const CATALOG_EXAMPLES: &str = "\
Examples:
  mud catalog init ./shoot.mudroom.cat.json --catalog-id shoot
  mud catalog inspect ./shoot.lrcat --ignore-locks
  mud catalog convert ./shoot.lrcat ./out --to capture-one --dry-run
  mud catalog search \"rating:>=4 flag:pick\" --catalog ./checkout
  mud catalog checkout ./checkout --hub postgres://db/mudroom
  mud catalog sync ./checkout";

#[derive(Args)]
#[command(after_help = CATALOG_EXAMPLES)]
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
    /// Inspect, set, confirm, reject, or remove typed tags and provenance on a checkout or canonical catalog.
    Tag(TagArgs),
    /// List, create, and manage static or smart catalog collections.
    Collection(CollectionArgs),
    /// Create a local online or offline field checkout from a Postgres or Transport hub (or local seed).
    Checkout(CheckoutArgs),
    /// Bidirectionally sync a local checkout with a Postgres or Transport hub using HLC/CRDT events.
    Sync(SyncArgs),
    /// Incrementally ingest local media files or folders into a checkout or canonical catalog with 3-tier matching.
    Ingest(IngestArgs),
    /// Scan search roots to relink offline/missing asset locations and promote offline surrogates.
    Relink(RelinkArgs),
    /// List, confirm, or reject Tier 3 ambiguous/fuzzy link suggestions.
    Link(LinkArgs),
    /// Manually promote an offline surrogate or preview asset ID to a canonical blake3 asset ID.
    Promote(PromoteArgs),
    /// List, confirm, reject, name, merge, split, or sync face/person regions and clusters.
    People(PeopleArgs),
    /// Incrementally render and publish an arbitrary selection, collection, or query to a target URI.
    Publish(PublishArgs),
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
pub(crate) struct InspectArgs {
    /// Catalog file or directory path.
    path: PathBuf,
    /// Override inferred source format (canonical, lightroom, capture-one, darktable, digikam, photo-mechanic, apple-photos, xmp).
    #[arg(long)]
    from: Option<CatalogFormat>,
    /// Bypass active SQLite lock files using a read-only snapshot copy.
    #[arg(long)]
    ignore_locks: bool,
    /// Which `.lrdata` preview caches to index during Lightroom import (`all`, `smart`, `standard`, `none`).
    #[arg(long, value_enum, default_value_t = PreviewModeArg::All)]
    previews: PreviewModeArg,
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
    /// Which `.lrdata` preview caches to import (`all`, `smart`, `standard`, `none`).
    #[arg(long, value_enum, default_value_t = PreviewModeArg::All)]
    previews: PreviewModeArg,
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

const SEARCH_HELP_EXAMPLES: &str = "\
DSL Examples:
  mud catalog search \"rating:>=4 flag:pick\" --catalog ./checkout
  mud catalog search \"iso:100..<1600 f:<=2.8 camera:fuji\" --catalog ./checkout
  mud catalog search \"captured:2026-06-01..2026-06-30 near:35.0116,135.7681:10km\" --catalog ./checkout
  mud catalog search \"person:\\\"Alice Kim\\\" (sunset OR sunrise) -@rejected\" --catalog ./checkout
  mud catalog search \"tag:Trip|Japan|*\" --catalog ./checkout --sort captured --desc --format paths
  mud catalog search \"rating:>=4\" --catalog ./checkout --save-smart \"Top Picks\"
  mud catalog search \"literal:weird[chars\" --raw-text --catalog ./checkout --explain";

#[derive(Args)]
#[command(after_help = SEARCH_HELP_EXAMPLES)]
pub(crate) struct SearchArgs {
    /// Search query in Mudroom DSL (free text, `rating:>=4`, `flag:pick`, `camera:fuji`, `captured:2025..2026`, `near:lat,lon:10km`, `person:Alice`, `AND`/`OR`/`NOT`).
    #[arg(default_value = "")]
    query: String,
    /// Treat `<QUERY>` as literal free-text tokens instead of parsing DSL operators.
    #[arg(long)]
    raw_text: bool,
    /// Optional catalog file, checkout directory, or foreign catalog path.
    #[arg(long)]
    catalog: Option<PathBuf>,
    /// Override inferred format for --catalog.
    #[arg(long)]
    from: Option<CatalogFormat>,
    /// Path to disposable SQLite WAL+FTS5 cache file.
    #[arg(long)]
    cache_db: Option<PathBuf>,
    /// Remote hub URI (postgres://... or mudroom-io endpoint) to query directly or seed cache.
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
    /// Result sort order.
    #[arg(long, value_enum, default_value_t = SortArg::Relevance)]
    sort: SortArg,
    /// Reverse sort direction.
    #[arg(long)]
    desc: bool,
    /// Number of hits to skip before returning results.
    #[arg(long, default_value_t = 0)]
    offset: usize,
    /// Maximum hits to return (1..=10000).
    #[arg(long, default_value_t = 200)]
    limit: usize,
    /// Output format (table, compact, paths, json). Global --json overrides this flag.
    #[arg(long, value_enum, default_value_t = SearchFormatArg::Table)]
    format: SearchFormatArg,
    /// Save the compiled predicate as a named smart collection (`CollectionKind::Smart`) in a writable checkout or canonical catalog.
    #[arg(long)]
    save_smart: Option<String>,
    /// Emit parsed query AST and compiled SQL/parameter plan.
    #[arg(long)]
    explain: bool,
    #[arg(long, default_value = "mudroom-cli")]
    actor: String,
    #[arg(long)]
    catalog_id: Option<String>,
    #[command(flatten)]
    cfg: ConfigArgs,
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

#[derive(Args)]
pub(crate) struct TagArgs {
    /// Target checkout directory or canonical `.mudroom.cat.json` catalog file.
    catalog: PathBuf,
    #[arg(long, default_value = "mudroom-cli")]
    actor: String,
    #[command(subcommand)]
    cmd: TagCmd,
}

#[derive(Subcommand)]
pub(crate) enum TagCmd {
    /// List typed tags and provenance across assets (or a single asset).
    List(TagListArgs),
    /// Set a human-authored typed tag (`Human` provenance).
    Set(TagSetArgs),
    /// Emit an automated pipeline typed tag (`Auto` provenance with model & confidence).
    Auto(TagAutoArgs),
    /// Confirm/promote an automated typed tag into a `Human` assertion.
    Confirm(TagConfirmArgs),
    /// Reject/dismiss a typed tag (`Rejected` tombstone suppressing future `Auto` emissions).
    Reject(TagRejectArgs),
    /// Remove a `Human` or `Rejected` typed-tag override.
    Remove(TagKeyTargetArgs),
}

#[derive(Args)]
pub(crate) struct TagListArgs {
    /// Optional full 64-char asset ID or unambiguous hex prefix.
    #[arg(long)]
    asset: Option<String>,
    /// Filter by tag namespace (`kw`, `exif`, `person`, `semantic`, `geo`, `time`, ...).
    #[arg(long)]
    namespace: Option<String>,
    /// Filter by provenance source (`human`, `auto`, `rejected`, `canonical`).
    #[arg(long, value_enum)]
    source: Option<TagSourceFilterArg>,
}

#[derive(Args)]
pub(crate) struct TagSetArgs {
    /// Full 64-char asset ID or unambiguous hex prefix.
    #[arg(long)]
    asset: String,
    /// Tag key (`exif.iso`, `semantic.scene`, `person.alice`, or `Trip|Japan` -> `kw|...`).
    #[arg(long)]
    key: String,
    /// Tag value (`400`, `beach`, `2026-06-15T12:00:00Z`, or `35.0116,135.7681`).
    #[arg(long, allow_hyphen_values = true)]
    value: String,
    /// Explicit value kind (`keyword`, `number`, `timestamp`, `geo`).
    #[arg(long, value_enum, default_value_t = TagKindArg::Keyword)]
    kind: TagKindArg,
    /// Optional numeric unit (e.g. `mm`, `s`, `iso`).
    #[arg(long)]
    unit: Option<String>,
}

#[derive(Args)]
pub(crate) struct TagAutoArgs {
    /// Full 64-char asset ID or unambiguous hex prefix.
    #[arg(long)]
    asset: String,
    /// Tag key (`semantic.scene`, `exif.iso`, `person.cluster:c1`, ...).
    #[arg(long)]
    key: String,
    /// Tag value.
    #[arg(long, allow_hyphen_values = true)]
    value: String,
    /// Explicit value kind (`keyword`, `number`, `timestamp`, `geo`).
    #[arg(long, value_enum, default_value_t = TagKindArg::Keyword)]
    kind: TagKindArg,
    /// Optional numeric unit.
    #[arg(long)]
    unit: Option<String>,
    /// Automated pipeline model identifier (e.g. `siglip2`).
    #[arg(long)]
    model: String,
    /// Automated model version string.
    #[arg(long, visible_alias = "version", default_value = "v1")]
    model_version: String,
    /// Confidence score in `0.0..=1.0`.
    #[arg(long)]
    confidence: f32,
}

#[derive(Args)]
pub(crate) struct TagConfirmArgs {
    /// Full 64-char asset ID or unambiguous hex prefix.
    #[arg(long)]
    asset: String,
    /// Tag key to confirm as `Human`.
    #[arg(long)]
    key: String,
    /// Optional pinned value (omit to pin existing `Auto` value).
    #[arg(long, allow_hyphen_values = true)]
    value: Option<String>,
    /// Explicit value kind when `--value` is supplied.
    #[arg(long, value_enum, default_value_t = TagKindArg::Keyword)]
    kind: TagKindArg,
    /// Optional numeric unit when `--value` is supplied.
    #[arg(long)]
    unit: Option<String>,
}

#[derive(Args)]
pub(crate) struct TagRejectArgs {
    /// Full 64-char asset ID or unambiguous hex prefix.
    #[arg(long)]
    asset: String,
    /// Tag key to mark rejected.
    #[arg(long)]
    key: String,
    /// Rejection reason (`dismissed`, `not-a-face`, `ignored-cluster`, or custom text).
    #[arg(long)]
    reason: Option<String>,
}

#[derive(Args)]
pub(crate) struct TagKeyTargetArgs {
    /// Full 64-char asset ID or unambiguous hex prefix.
    #[arg(long)]
    asset: String,
    /// Tag key to remove.
    #[arg(long)]
    key: String,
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
    /// Which `.lrdata` preview caches to index when seeding from `--source` (`all`, `smart`, `standard`, `none`).
    #[arg(long, value_enum, default_value_t = PreviewModeArg::All)]
    previews: PreviewModeArg,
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
    /// Remote hub URI override (postgres://... or mudroom-io endpoint).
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

#[derive(Args)]
pub(crate) struct IngestArgs {
    /// Target Mudroom checkout directory or canonical .mudroom.cat.json file.
    catalog: PathBuf,
    /// Media files or directories to ingest.
    #[arg(required = true)]
    paths: Vec<PathBuf>,
    /// Semantic location role assigned to ingested files.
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
    /// Preview matching and ingest actions without writing to the catalog.
    #[arg(long)]
    dry_run: bool,
    #[arg(long, default_value = "mudroom-cli")]
    actor: String,
}

#[derive(Args)]
pub(crate) struct RelinkArgs {
    /// Target Mudroom checkout directory or canonical .mudroom.cat.json file.
    catalog: PathBuf,
    /// Directories or files to scan for missing/offline assets.
    #[arg(required = true)]
    search_roots: Vec<PathBuf>,
    /// Semantic location role assigned to relinked files.
    #[arg(long, value_enum, default_value_t = LocationRoleArg::Original)]
    role: LocationRoleArg,
    /// Remove previously missing (present=false) bindings on relinked assets.
    #[arg(long)]
    replace_missing: bool,
    /// Maximum 64-bit Hamming distance for perceptual Tier 2 auto-matching (0..=64).
    #[arg(long, default_value_t = 8, value_parser = clap::value_parser!(u32).range(0..=64))]
    max_hamming: u32,
    /// Capture timestamp tolerance in milliseconds for exact-shot matching (>= 0).
    #[arg(long, default_value_t = 2000, value_parser = clap::value_parser!(i64).range(0..))]
    time_tolerance_ms: i64,
    /// Preview relink actions without writing to the catalog.
    #[arg(long)]
    dry_run: bool,
    #[arg(long, default_value = "mudroom-cli")]
    actor: String,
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
pub(crate) struct LinkArgs {
    /// Target Mudroom checkout directory or canonical .mudroom.cat.json file.
    catalog: PathBuf,
    #[arg(long, default_value = "mudroom-cli")]
    actor: String,
    #[command(subcommand)]
    cmd: LinkCmd,
}

#[derive(Subcommand)]
pub(crate) enum LinkCmd {
    /// List Tier 3 link suggestions.
    List {
        /// Status filter (`pending`, `confirmed`, `rejected`, or `all`).
        #[arg(long, value_enum, default_value_t = LinkStatusFilterArg::Pending)]
        status: LinkStatusFilterArg,
    },
    /// Confirm a pending Tier 3 link suggestion and apply its promotion/location binding.
    Confirm {
        /// Suggestion identifier (e.g. `ls-...`).
        id: String,
    },
    /// Reject a pending Tier 3 link suggestion so future scans suppress it.
    Reject {
        /// Suggestion identifier (e.g. `ls-...`).
        id: String,
    },
}

#[derive(Args)]
pub(crate) struct PromoteArgs {
    /// Target Mudroom checkout directory or canonical .mudroom.cat.json file.
    catalog: PathBuf,
    /// Existing surrogate/preview asset ID or unambiguous hex prefix.
    #[arg(long)]
    from: String,
    /// Canonical target 64-char blake3 hex asset ID (or existing asset prefix).
    #[arg(long)]
    to: String,
    /// Optional human/system promotion rationale.
    #[arg(long)]
    reason: Option<String>,
    #[arg(long, default_value = "mudroom-cli")]
    actor: String,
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
    let (loaded_cfg, pg_env, manifest_env) = match &args.cmd {
        CatalogCmd::Search(a) => (
            load_cfg(&a.cfg).ok().map(|l| l.config),
            a.pg_password_env.clone(),
            None,
        ),
        CatalogCmd::Checkout(a) => (
            load_cfg(&a.cfg).ok().map(|l| l.config),
            a.pg_password_env.clone(),
            None,
        ),
        CatalogCmd::Sync(a) => (
            load_cfg(&a.cfg).ok().map(|l| l.config),
            a.pg_password_env.clone(),
            CatalogCheckout::open(&a.path, a.cache_db.clone())
                .ok()
                .and_then(|c| c.manifest().pg_password_env.clone()),
        ),
        CatalogCmd::Publish(a) => (Some(load_cfg(&a.cfg)?.config), None, None),
        _ => (None, None, None),
    };
    let redactor = build_catalog_redactor(
        loaded_cfg.as_ref(),
        pg_env.as_deref(),
        manifest_env.as_deref(),
    );

    let res = match args.cmd {
        CatalogCmd::Inspect(a) => cmd_inspect(a, json),
        CatalogCmd::Init(a) => cmd_init(a, json),
        CatalogCmd::Convert(a) => cmd_convert(a, json),
        CatalogCmd::Merge(a) => cmd_merge(a, json),
        CatalogCmd::Verify(a) => cmd_verify(a, json),
        CatalogCmd::Search(a) => cmd_search(a, json),
        CatalogCmd::Tag(a) => cmd_tag(a, json),
        CatalogCmd::Collection(a) => cmd_collection(a, json),
        CatalogCmd::Checkout(a) => cmd_checkout(a, json),
        CatalogCmd::Sync(a) => cmd_sync(a, json),
        CatalogCmd::Ingest(a) => cmd_ingest(a, json),
        CatalogCmd::Relink(a) => cmd_relink(a, json),
        CatalogCmd::Link(a) => cmd_link(a, json),
        CatalogCmd::Promote(a) => cmd_promote(a, json),
        CatalogCmd::People(a) => cmd_people(a, json),
        CatalogCmd::Publish(a) => cmd_publish(a, json),
    };
    res.map_err(|e| {
        anyhow!(
            "{}",
            redact_uri_credentials(&redactor.scrub(&format!("{e:#}")))
        )
    })
}

pub(crate) fn build_catalog_redactor_with_extra(
    cfg: Option<&MudroomConfig>,
    pg_password_env: Option<&str>,
    manifest_pg_env: Option<&str>,
    extra_envs: &[String],
) -> Redactor {
    let mut extra: Vec<&str> = Vec::new();
    if let Some(s) = pg_password_env.map(str::trim).filter(|s| !s.is_empty()) {
        extra.push(s);
    }
    if let Some(s) = manifest_pg_env.map(str::trim).filter(|s| !s.is_empty()) {
        extra.push(s);
    }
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

pub(crate) fn build_catalog_redactor(
    cfg: Option<&MudroomConfig>,
    pg_password_env: Option<&str>,
    manifest_pg_env: Option<&str>,
) -> Redactor {
    build_catalog_redactor_with_extra(cfg, pg_password_env, manifest_pg_env, &[])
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
    let sp = Spinner::start_if(!json, "Inspecting catalog...");
    let fmt = match a.from {
        Some(f) => f,
        None => CatalogFormat::infer_from_path(&a.path)?,
    };
    let actor = ActorId::parse(&a.actor)?;
    let cat_id = a.catalog_id.unwrap_or_else(|| default_catalog_id(&a.path));
    let mut opts = ImportOptions::new(actor, cat_id);
    opts.ignore_locks = a.ignore_locks;
    opts.previews = a.previews.into();
    opts.policy = a.policy.build();
    opts.sidecar_naming = opts.policy.sidecar_naming;

    let out = import_with_format(fmt, &a.path, &opts)?;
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

    emit(json, &summary, || {
        let t = Theme::stdout();
        if t.is_human() {
            println!(
                "{} format={} catalog_id={} assets={} collections={} variants={} tags={} diagnostics(L={} A={} P={}) conflicts={} warnings={}",
                t.header("mud catalog inspect", None),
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
        let t = Theme::stdout();
        println!(
            "{}",
            t.ok_line(&format!(
                "initialized canonical catalog '{}' (id={}, schema_version={})",
                rep.path.display(),
                rep.catalog_id,
                rep.schema_version
            ))
        );
    })
}

fn cmd_convert(a: ConvertArgs, json: bool) -> Result<()> {
    let sp = Spinner::start_if(!json, "Converting catalog...");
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
        convert_catalog(src_fmt, &a.src, dst_fmt, &a.dst, &import_opts, &export_opts)?;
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

fn cmd_merge(a: MergeArgs, json: bool) -> Result<()> {
    let sp = Spinner::start_if(!json, "Merging catalogs...");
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
    sp.finish_clear();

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
        let t = Theme::stdout();
        println!(
            "{}",
            t.ok_line(&format!(
                "merged {} catalogs into '{}' (dry_run={}): assets={} collections={}",
                rep.sources_merged,
                rep.out.display(),
                rep.dry_run,
                rep.assets,
                rep.collections
            ))
        );
    })
}

fn cmd_verify(a: VerifyArgs, json: bool) -> Result<()> {
    let sp = Spinner::start_if(!json, "Verifying catalog...");
    let fmt = match a.from {
        Some(f) => f,
        None => CatalogFormat::infer_from_path(&a.path)?,
    };
    let actor = ActorId::parse(&a.actor)?;
    let cat_id = a.catalog_id.unwrap_or_else(|| default_catalog_id(&a.path));
    let mut opts = ImportOptions::new(actor, cat_id);
    opts.ignore_locks = a.ignore_locks;

    let out = import_with_format(fmt, &a.path, &opts)?;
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

    emit(json, &rep, || {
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

fn build_cli_predicate_query(
    a: &SearchArgs,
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
    if let Some(flag) = a.flag {
        clauses.push(SmartPredicate::FlagIs(flag));
    }
    if let Some(ref color) = a.color_label
        && !color.trim().is_empty()
    {
        clauses.push(SmartPredicate::ColorLabelIs(ColorLabel::parse(color)?));
    }
    if let Some(ref tag) = a.tag
        && !tag.trim().is_empty()
    {
        clauses.push(SmartPredicate::TagSubtree(TagPath::parse(tag)?));
    }
    if let Some(ref col) = a.collection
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
        limit: a.limit,
        offset: a.offset,
    };
    Ok((parsed_root, pq))
}

fn now_wall_ms() -> i64 {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(dur.as_millis()).unwrap_or(i64::MAX)
}

fn apply_op_to_writable_catalog(
    catalog_path: &Path,
    actor: &ActorId,
    op: CatalogOp,
) -> Result<(CatalogState, CatalogEvent)> {
    let (mut target, _) = crate::edit::CatalogTarget::open_existing(Some(catalog_path))?;
    let (mut state, _) = target.load_state_and_events()?;
    let max_wall = state
        .actor_watermarks
        .values()
        .map(|t| t.wall_ms)
        .max()
        .unwrap_or(0);
    let mut clock = HlcClock::new(actor.clone(), max_wall);
    let ts = clock.tick(now_wall_ms().max(max_wall.saturating_add(1)));
    let ev = CatalogEvent::new(ts, op)?;
    state.apply_events(std::slice::from_ref(&ev))?;
    target.commit_events(std::slice::from_ref(&ev), &state)?;
    Ok((state, ev))
}

fn load_state_from_writable_target(catalog_path: &Path) -> Result<CatalogState> {
    let (target, _) = crate::edit::CatalogTarget::open_existing(Some(catalog_path))?;
    Ok(target.load_state_and_events()?.0)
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
        format!("{prefix}{:08x}", now_wall_ms() as u32)
    } else {
        trimmed.to_owned()
    };
    CollectionId::parse(&final_id).map_err(Into::into)
}

fn slugify_collection_id(name: &str) -> Result<CollectionId> {
    slugify_collection_id_with_prefix("smart-", name)
}

fn hit_best_paths(h: &mudroom_catalog::CatalogSearchHit) -> &[String] {
    if !h.present_locations.is_empty() {
        &h.present_locations
    } else {
        &h.locations
    }
}

fn format_pg_param(v: &PgParam) -> String {
    match v {
        PgParam::Text(s) => format!("{:?}", redact_uri_credentials(s)),
        PgParam::I16(i) => i.to_string(),
        PgParam::I64(i) => i.to_string(),
        PgParam::F64(f) => f.to_string(),
        PgParam::F32(f) => f.to_string(),
        PgParam::TextArray(arr) => {
            let clean: Vec<String> = arr.iter().map(|s| redact_uri_credentials(s)).collect();
            format!("{clean:?}")
        }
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

fn cmd_search(a: SearchArgs, json: bool) -> Result<()> {
    let started = Instant::now();
    let actor = ActorId::parse(&a.actor)?;
    let (parsed_ast, query) = build_cli_predicate_query(&a)?;

    let saved_smart_collection = if let Some(ref smart_name) = a.save_smart {
        let name = smart_name.trim();
        if name.is_empty() {
            bail!("--save-smart collection name cannot be empty");
        }
        let Some(ref cat_path) = a.catalog else {
            bail!(
                "--save-smart requires a writable --catalog checkout or canonical .mudroom.cat.json"
            );
        };
        let pred = query.predicate.clone().ok_or_else(|| {
            anyhow!("--save-smart requires a non-empty query or facet filter predicate")
        })?;
        let existing_cols = load_state_from_writable_target(cat_path)?.active_collections();
        let (col_id, parent_id, sort_order) = if let Some(c) = existing_cols
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(name))
        {
            if !matches!(c.kind, mudroom_catalog::CollectionKind::Smart { .. }) {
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
        apply_op_to_writable_catalog(
            cat_path,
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
    };

    let (backend, catalog_id, hits, explain) = if let Some(ref cat_path) = a.catalog {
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
            let hits = store.search_with_predicate(&query)?;
            let ex = if a.explain {
                Some(sqlite_explain(parsed_ast, &query)?)
            } else {
                None
            };
            ("sqlite_fts5".to_owned(), cid, hits, ex)
        } else if a.from.is_none()
            && cat_path.is_file()
            && CatalogFormat::infer_from_path(cat_path).is_err()
            && let Ok(lib) = mudroom_catalog::LibraryStore::open_existing(cat_path)
        {
            let cid = lib.catalog_id()?;
            let hits = lib.catalog_store().search_with_predicate(&query)?;
            let ex = if a.explain {
                Some(sqlite_explain(parsed_ast, &query)?)
            } else {
                None
            };
            ("sqlite_library".to_owned(), cid, hits, ex)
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
            let hits = store.search_with_predicate(&query)?;
            let ex = if a.explain {
                Some(sqlite_explain(parsed_ast, &query)?)
            } else {
                None
            };
            ("sqlite_fts5".to_owned(), cid, hits, ex)
        }
    } else if let Some(ref db_path) = a.cache_db {
        if db_path.is_file() && !a.rebuild {
            let store = SqliteCatalogStore::open(db_path)?;
            let cid = store.catalog_id()?;
            let hits = store.search_with_predicate(&query)?;
            let ex = if a.explain {
                Some(sqlite_explain(parsed_ast, &query)?)
            } else {
                None
            };
            ("sqlite_fts5".to_owned(), cid, hits, ex)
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
            let hits = store.search_with_predicate(&query)?;
            let ex = if a.explain {
                Some(sqlite_explain(parsed_ast, &query)?)
            } else {
                None
            };
            ("sqlite_fts5".to_owned(), cid, hits, ex)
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
        let hits = remote.search_with_predicate(&query)?;
        let backend_name = if is_postgres_uri(hub_uri) {
            "postgres"
        } else {
            "transport"
        };
        let ex = if a.explain {
            if is_postgres_uri(hub_uri) {
                let (sql, params) = build_postgres_predicate_sql(&cid, &query)?;
                Some(SearchExplain {
                    parsed_ast,
                    predicate: query.predicate.clone(),
                    sql,
                    params: params.iter().map(format_pg_param).collect(),
                })
            } else {
                Some(SearchExplain {
                    parsed_ast,
                    predicate: query.predicate.clone(),
                    sql: "<in-memory CatalogState predicate evaluation>".to_owned(),
                    params: Vec::new(),
                })
            }
        } else {
            None
        };
        (backend_name.to_owned(), cid, hits, ex)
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
                "search backend={} catalog_id={} hits={} elapsed_us={}{}",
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
                "search backend={} catalog_id={} hits={} elapsed_us={}{}",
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
struct TagEditReport {
    catalog_id: String,
    asset_id: String,
    key: String,
    action: String,
}

fn resolve_asset_by_prefix(state: &CatalogState, spec: &str) -> Result<AssetId> {
    let needle = spec.trim().to_ascii_lowercase();
    if needle.is_empty() {
        bail!("--asset cannot be empty");
    }
    if needle.len() == 64
        && let Ok(id) = AssetId::from_hex(&needle)
    {
        if state.get_asset(id).is_some() {
            return Ok(id);
        }
        bail!("asset {id} not found in catalog");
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

fn cmd_tag(a: TagArgs, json: bool) -> Result<()> {
    let actor = ActorId::parse(&a.actor)?;
    match a.cmd {
        TagCmd::List(l) => {
            let state = load_state_from_writable_target(&a.catalog)?;
            let target_id = l
                .asset
                .as_deref()
                .map(|s| resolve_asset_by_prefix(&state, s))
                .transpose()?;
            let ns_filter = l
                .namespace
                .as_deref()
                .map(|s| s.trim().to_ascii_lowercase());
            let mut rows = Vec::new();
            for asset in state.active_assets() {
                if target_id.is_some_and(|want| want != asset.id) {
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
                    if let Some(src_want) = l.source {
                        let ok = match src_want {
                            TagSourceFilterArg::Human => pt.source == ProjectedTagSource::Human,
                            TagSourceFilterArg::Auto => pt.source == ProjectedTagSource::Auto,
                            TagSourceFilterArg::Rejected => {
                                pt.source == ProjectedTagSource::Rejected
                            }
                            TagSourceFilterArg::Canonical => {
                                pt.source == ProjectedTagSource::Canonical
                            }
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
                println!("tags catalog_id={} total={}", rep.catalog_id, rep.total);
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
        TagCmd::Set(s) => {
            let state = load_state_from_writable_target(&a.catalog)?;
            let aid = resolve_asset_by_prefix(&state, &s.asset)?;
            let key = TagKey::parse_user(&s.key)?;
            let value = parse_typed_tag_value(&s.value, s.kind.into(), s.unit)?;
            let (after, _) = apply_op_to_writable_catalog(
                &a.catalog,
                &actor,
                CatalogOp::SetTypedTag {
                    asset_id: aid,
                    key: key.clone(),
                    value: Some(value),
                    provenance: TagProvenance::Human {
                        actor_id: actor.clone(),
                    },
                },
            )?;
            let rep = TagEditReport {
                catalog_id: after.catalog_id,
                asset_id: aid.to_hex(),
                key: key.canonical_key(),
                action: "set_human".to_owned(),
            };
            emit(json, &rep, || {
                println!("tag {} {} -> {}", rep.action, aid.short_hex_8(), rep.key);
            })
        }
        TagCmd::Auto(au) => {
            let state = load_state_from_writable_target(&a.catalog)?;
            let aid = resolve_asset_by_prefix(&state, &au.asset)?;
            let key = TagKey::parse_user(&au.key)?;
            let value = parse_typed_tag_value(&au.value, au.kind.into(), au.unit)?;
            let prov = TagProvenance::Auto {
                model: au.model,
                model_version: au.model_version,
                confidence: au.confidence,
            };
            prov.validate()?;
            let (after, _) = apply_op_to_writable_catalog(
                &a.catalog,
                &actor,
                CatalogOp::SetTypedTag {
                    asset_id: aid,
                    key: key.clone(),
                    value: Some(value),
                    provenance: prov,
                },
            )?;
            let rep = TagEditReport {
                catalog_id: after.catalog_id,
                asset_id: aid.to_hex(),
                key: key.canonical_key(),
                action: "set_auto".to_owned(),
            };
            emit(json, &rep, || {
                println!("tag {} {} -> {}", rep.action, aid.short_hex_8(), rep.key);
            })
        }
        TagCmd::Confirm(c) => {
            let state = load_state_from_writable_target(&a.catalog)?;
            let aid = resolve_asset_by_prefix(&state, &c.asset)?;
            let asset = state
                .get_asset(aid)
                .ok_or_else(|| anyhow!("asset {aid} not found in catalog"))?;
            let key = resolve_tag_key(&asset, &c.key)?;
            let val = match c.value.as_deref() {
                Some(raw) => parse_typed_tag_value(raw, c.kind.into(), c.unit)?,
                None => asset
                    .metadata
                    .typed_tags
                    .get(&key)
                    .map(|e| e.value.clone())
                    .ok_or_else(|| {
                        anyhow!(
                            "asset {} has no active typed tag '{}' to confirm (pass --value to set explicitly)",
                            aid.short_hex_8(),
                            key.canonical_key()
                        )
                    })?,
            };
            let (after, _) = apply_op_to_writable_catalog(
                &a.catalog,
                &actor,
                CatalogOp::EditTypedTagProvenance {
                    asset_id: aid,
                    key: key.clone(),
                    action: TypedTagProvenanceAction::Confirm {
                        actor_id: actor.clone(),
                        value: val,
                    },
                },
            )?;
            let rep = TagEditReport {
                catalog_id: after.catalog_id,
                asset_id: aid.to_hex(),
                key: key.canonical_key(),
                action: "confirm".to_owned(),
            };
            emit(json, &rep, || {
                println!("tag {} {} -> {}", rep.action, aid.short_hex_8(), rep.key);
            })
        }
        TagCmd::Reject(r) => {
            let state = load_state_from_writable_target(&a.catalog)?;
            let aid = resolve_asset_by_prefix(&state, &r.asset)?;
            let asset = state
                .get_asset(aid)
                .ok_or_else(|| anyhow!("asset {aid} not found in catalog"))?;
            let key = resolve_tag_key(&asset, &r.key)?;
            let reason = parse_reject_reason(r.reason.as_deref());
            let (after, _) = apply_op_to_writable_catalog(
                &a.catalog,
                &actor,
                CatalogOp::EditTypedTagProvenance {
                    asset_id: aid,
                    key: key.clone(),
                    action: TypedTagProvenanceAction::Reject {
                        actor_id: actor.clone(),
                        reason,
                    },
                },
            )?;
            let rep = TagEditReport {
                catalog_id: after.catalog_id,
                asset_id: aid.to_hex(),
                key: key.canonical_key(),
                action: "reject".to_owned(),
            };
            emit(json, &rep, || {
                println!("tag {} {} -> {}", rep.action, aid.short_hex_8(), rep.key);
            })
        }
        TagCmd::Remove(rm) => {
            let state = load_state_from_writable_target(&a.catalog)?;
            let aid = resolve_asset_by_prefix(&state, &rm.asset)?;
            let asset = state
                .get_asset(aid)
                .ok_or_else(|| anyhow!("asset {aid} not found in catalog"))?;
            let key = resolve_tag_key(&asset, &rm.key)?;
            let (after, _) = apply_op_to_writable_catalog(
                &a.catalog,
                &actor,
                CatalogOp::EditTypedTagProvenance {
                    asset_id: aid,
                    key: key.clone(),
                    action: TypedTagProvenanceAction::Remove,
                },
            )?;
            let rep = TagEditReport {
                catalog_id: after.catalog_id,
                asset_id: aid.to_hex(),
                key: key.canonical_key(),
                action: "remove".to_owned(),
            };
            emit(json, &rep, || {
                println!("tag {} {} -> {}", rep.action, aid.short_hex_8(), rep.key);
            })
        }
    }
}

fn cmd_checkout(a: CheckoutArgs, json: bool) -> Result<()> {
    let sp = Spinner::start_if(!json, "Creating catalog checkout...");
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
            let fmt = match a.from {
                Some(f) => f,
                None => CatalogFormat::infer_from_path(src_path)?,
            };
            let mut opts = ImportOptions::new(actor.clone(), cid.clone());
            opts.ignore_locks = a.ignore_locks;
            opts.previews = a.previews.into();
            let imported = import_with_format(fmt, src_path, &opts)?.state;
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
    sp.finish_clear();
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
        let t = Theme::stdout();
        println!(
            "{}",
            t.ok_line(&format!(
                "checkout dir='{}' mode={} catalog_id={} actor={} assets={} collections={} pending_events={} hub={}",
                rep.root_dir.display(),
                rep.mode.as_str(),
                rep.catalog_id,
                rep.actor_id,
                rep.assets,
                rep.collections,
                rep.pending_local_events,
                rep.hub_uri.as_deref().unwrap_or("none"),
            ))
        );
    })
}

fn cmd_sync(a: SyncArgs, json: bool) -> Result<()> {
    let sp = Spinner::start_if(!json, "Syncing catalog with hub...");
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
    sp.finish_clear();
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
        let t = Theme::stdout();
        println!(
            "{}",
            t.ok_line(&format!(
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
            ))
        );
    })
}

fn mutate_writable_catalog_batch<T>(
    catalog_path: &Path,
    dry_run: bool,
    f: impl FnOnce(&mut CatalogState) -> Result<(Vec<CatalogEvent>, T)>,
) -> Result<(CatalogState, T)> {
    let (mut target, _) = crate::edit::CatalogTarget::open_existing(Some(catalog_path))?;
    let (mut state, _) = target.load_state_and_events()?;
    let (events, value) = f(&mut state)?;
    if !dry_run && !events.is_empty() {
        target.commit_events(&events, &state)?;
    }
    Ok((state, value))
}

fn cmd_ingest(a: IngestArgs, json: bool) -> Result<()> {
    let actor = ActorId::parse(&a.actor)?;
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
    let (_, report) = mutate_writable_catalog_batch(&a.catalog, a.dry_run, |state| {
        Ok(ingest_paths_into_state(state, &actor, &a.paths, &opts)?)
    })?;
    emit(json, &report, || {
        println!(
            "ingest scanned={} created={} exact={} promoted={} auto_linked={} suggestions={} dry_run={}",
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

fn cmd_relink(a: RelinkArgs, json: bool) -> Result<()> {
    let actor = ActorId::parse(&a.actor)?;
    let opts = RelinkOptions {
        role: a.role.into(),
        match_opts: MatchOptions {
            max_hamming: a.max_hamming,
            capture_time_tolerance_ms: a.time_tolerance_ms,
        },
        replace_missing: a.replace_missing,
        dry_run: a.dry_run,
    };
    let (_, report) = mutate_writable_catalog_batch(&a.catalog, a.dry_run, |state| {
        Ok(relink_catalog_paths(state, &actor, &a.search_roots, &opts)?)
    })?;
    emit(json, &report, || {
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
    })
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
}

fn cmd_link(a: LinkArgs, json: bool) -> Result<()> {
    let actor = ActorId::parse(&a.actor)?;
    match a.cmd {
        LinkCmd::List { status } => {
            let state = load_state_from_writable_target(&a.catalog)?;
            let wanted = match status {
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
            emit(json, &rep, || {
                println!(
                    "link_suggestions catalog_id={} total={}",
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
            })
        }
        LinkCmd::Confirm { id } => {
            let (after, _) = mutate_writable_catalog_batch(&a.catalog, false, |state| {
                let evs = resolve_link_suggestion(state, &actor, &id, true)?;
                Ok((evs, ()))
            })?;
            let rep = LinkResolveReport {
                catalog_id: after.catalog_id,
                suggestion_id: id,
                status: LinkSuggestionStatus::Confirmed,
            };
            emit(json, &rep, || {
                println!("link {} -> {}", rep.suggestion_id, rep.status);
            })
        }
        LinkCmd::Reject { id } => {
            let (after, _) = mutate_writable_catalog_batch(&a.catalog, false, |state| {
                let evs = resolve_link_suggestion(state, &actor, &id, false)?;
                Ok((evs, ()))
            })?;
            let rep = LinkResolveReport {
                catalog_id: after.catalog_id,
                suggestion_id: id,
                status: LinkSuggestionStatus::Rejected,
            };
            emit(json, &rep, || {
                println!("link {} -> {}", rep.suggestion_id, rep.status);
            })
        }
    }
}

#[derive(Serialize)]
struct PromoteReport {
    catalog_id: String,
    from_id: String,
    to_id: String,
}

fn cmd_promote(a: PromoteArgs, json: bool) -> Result<()> {
    let actor = ActorId::parse(&a.actor)?;
    let (after, (from_id, to_id)) = mutate_writable_catalog_batch(&a.catalog, false, |state| {
        let from_id = resolve_asset_by_prefix(state, &a.from)?;
        let to_id = if a.to.trim().len() == 64 {
            AssetId::from_hex(a.to.trim())?
        } else {
            resolve_asset_by_prefix(state, &a.to)?
        };
        let evs = promote_asset_in_state(state, &actor, from_id, to_id, a.reason.clone())?;
        Ok((evs, (from_id, to_id)))
    })?;
    let rep = PromoteReport {
        catalog_id: after.catalog_id,
        from_id: from_id.to_hex(),
        to_id: to_id.to_hex(),
    };
    emit(json, &rep, || {
        println!(
            "promoted {} -> {}",
            from_id.short_hex_8(),
            to_id.short_hex_8()
        );
    })
}

#[derive(Args)]
pub(crate) struct PeopleArgs {
    #[command(subcommand)]
    pub cmd: PeopleCmd,
}

#[derive(Subcommand)]
pub(crate) enum PeopleCmd {
    /// List named people and unnamed face clusters.
    List {
        /// Target catalog checkout dir, SQLite Library (.db), or .mudroom.cat.json.
        #[arg(long)]
        catalog: Option<PathBuf>,
    },
    /// Add or update a face region on an asset.
    AddRegion {
        #[arg(long)]
        catalog: Option<PathBuf>,
        #[arg(long)]
        asset: String,
        #[arg(long)]
        region_id: String,
        /// Normalized box 'x,y,w,h' in 0.0..=1.0.
        #[arg(long)]
        rect: String,
        #[arg(long)]
        person_id: Option<String>,
        #[arg(long)]
        cluster_id: Option<String>,
        #[arg(long)]
        display_name: Option<String>,
    },
    /// Confirm/assign a person on an existing face region.
    Confirm {
        #[arg(long)]
        catalog: Option<PathBuf>,
        #[arg(long)]
        asset: String,
        #[arg(long)]
        region_id: String,
        #[arg(long)]
        person_id: String,
    },
    /// Reject a face region (`not-a-face`, `wrong-person:<id>`, `dismissed-auto`).
    Reject {
        #[arg(long)]
        catalog: Option<PathBuf>,
        #[arg(long)]
        asset: String,
        #[arg(long)]
        region_id: String,
        #[arg(long, default_value = "not-a-face")]
        reason: String,
    },
    /// Assign a display name and PersonId to an unnamed face cluster.
    NameCluster {
        #[arg(long)]
        catalog: Option<PathBuf>,
        #[arg(long)]
        cluster_id: String,
        #[arg(long)]
        person_id: String,
        #[arg(long)]
        display_name: String,
    },
    /// Merge source_person into target_person.
    Merge {
        #[arg(long)]
        catalog: Option<PathBuf>,
        #[arg(long)]
        source: String,
        #[arg(long)]
        target: String,
    },
    /// Sync asset mwg-rs:Regions into an .xmp sidecar file.
    SyncXmp {
        #[arg(long)]
        catalog: Option<PathBuf>,
        #[arg(long)]
        asset: String,
        #[arg(long)]
        xmp_path: PathBuf,
    },
}

fn cmd_people(args: PeopleArgs, json: bool) -> Result<()> {
    match args.cmd {
        PeopleCmd::List { catalog } => {
            let (cat, _) = crate::edit::CatalogTarget::open(catalog.as_deref())?;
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
        PeopleCmd::AddRegion {
            catalog,
            asset,
            region_id,
            rect,
            person_id,
            cluster_id,
            display_name,
        } => {
            let parts: Vec<f32> = rect
                .split(',')
                .map(|s| s.trim().parse::<f32>())
                .collect::<std::result::Result<Vec<_>, _>>()
                .with_context(|| format!("parse --rect '{rect}' (expected 'x,y,w,h')"))?;
            if parts.len() != 4 {
                bail!("--rect must have 4 floats 'x,y,w,h'");
            }
            let (mut cat, _) = crate::edit::CatalogTarget::open(catalog.as_deref())?;
            let (mut state, _) = cat.load_state_and_events()?;
            let asset_id = resolve_asset_by_prefix(&state, &asset)?;
            let rid = mudroom_catalog::RegionId::parse(&region_id)?;
            let subject = if let Some(pid) = person_id {
                mudroom_catalog::RegionSubject::Named(mudroom_catalog::PersonId::parse(&pid)?)
            } else if let Some(cid) = cluster_id {
                mudroom_catalog::RegionSubject::Cluster(mudroom_catalog::ClusterId::parse(&cid)?)
            } else {
                mudroom_catalog::RegionSubject::Unassigned
            };
            let now_ms = crate::edit::now_utc_ms();
            let mut clock = cat.new_clock(&state, now_ms)?;
            let actor = clock.last().actor_id.clone();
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
                display_name,
                provenance: TagProvenance::Human { actor_id: actor },
                detector_landmarks: None,
            };
            let ev = mudroom_catalog::upsert_face_region(
                &mut state,
                &mut clock,
                now_ms,
                asset_id,
                region.clone(),
            )?;
            cat.commit_events(&[ev], &state)?;
            emit(json, &region, || {
                println!(
                    "upserted region {} on {}",
                    region.id,
                    asset_id.short_hex_8()
                );
            })
        }
        PeopleCmd::Confirm {
            catalog,
            asset,
            region_id,
            person_id,
        } => {
            let (mut cat, _) = crate::edit::CatalogTarget::open(catalog.as_deref())?;
            let (mut state, _) = cat.load_state_and_events()?;
            let asset_id = resolve_asset_by_prefix(&state, &asset)?;
            let rid = mudroom_catalog::RegionId::parse(&region_id)?;
            let pid = mudroom_catalog::PersonId::parse(&person_id)?;
            let now_ms = crate::edit::now_utc_ms();
            let mut clock = cat.new_clock(&state, now_ms)?;
            let ev = mudroom_catalog::assign_region_person(
                &mut state,
                &mut clock,
                now_ms,
                asset_id,
                rid.clone(),
                pid.clone(),
            )?;
            cat.commit_events(&[ev], &state)?;
            emit(
                json,
                &serde_json::json!({"asset_id": asset_id, "region_id": rid, "person_id": pid}),
                || println!("confirmed region {} -> {}", rid, pid),
            )
        }
        PeopleCmd::Reject {
            catalog,
            asset,
            region_id,
            reason,
        } => {
            let rej = if let Some(pid) = reason.strip_prefix("wrong-person:") {
                RejectReason::WrongPerson(pid.to_owned())
            } else if reason == "dismissed-auto" {
                RejectReason::DismissedAutoTag
            } else {
                RejectReason::NotAFace
            };
            let (mut cat, _) = crate::edit::CatalogTarget::open(catalog.as_deref())?;
            let (mut state, _) = cat.load_state_and_events()?;
            let asset_id = resolve_asset_by_prefix(&state, &asset)?;
            let rid = mudroom_catalog::RegionId::parse(&region_id)?;
            let now_ms = crate::edit::now_utc_ms();
            let mut clock = cat.new_clock(&state, now_ms)?;
            let ev = mudroom_catalog::reject_region(
                &mut state,
                &mut clock,
                now_ms,
                asset_id,
                rid.clone(),
                rej,
            )?;
            cat.commit_events(&[ev], &state)?;
            emit(
                json,
                &serde_json::json!({"asset_id": asset_id, "region_id": rid, "rejected": true}),
                || println!("rejected region {} on {}", rid, asset_id.short_hex_8()),
            )
        }
        PeopleCmd::NameCluster {
            catalog,
            cluster_id,
            person_id,
            display_name,
        } => {
            let (mut cat, _) = crate::edit::CatalogTarget::open(catalog.as_deref())?;
            let (mut state, _) = cat.load_state_and_events()?;
            let cid = mudroom_catalog::ClusterId::parse(&cluster_id)?;
            let pid = mudroom_catalog::PersonId::parse(&person_id)?;
            let now_ms = crate::edit::now_utc_ms();
            let mut clock = cat.new_clock(&state, now_ms)?;
            let ev = mudroom_catalog::name_cluster(
                &mut state,
                &mut clock,
                now_ms,
                cid.clone(),
                display_name.clone(),
                Some(pid.clone()),
            )?;
            cat.commit_events(&[ev], &state)?;
            emit(
                json,
                &serde_json::json!({"cluster_id": cid, "person_id": pid, "display_name": display_name}),
                || println!("named cluster {} -> {} ({})", cid, display_name, pid),
            )
        }
        PeopleCmd::Merge {
            catalog,
            source,
            target,
        } => {
            let (mut cat, _) = crate::edit::CatalogTarget::open(catalog.as_deref())?;
            let (mut state, _) = cat.load_state_and_events()?;
            let src = mudroom_catalog::PersonId::parse(&source)?;
            let dst = mudroom_catalog::PersonId::parse(&target)?;
            let now_ms = crate::edit::now_utc_ms();
            let mut clock = cat.new_clock(&state, now_ms)?;
            let ev = mudroom_catalog::merge_persons(
                &mut state,
                &mut clock,
                now_ms,
                src.clone(),
                dst.clone(),
            )?;
            cat.commit_events(&[ev], &state)?;
            emit(
                json,
                &serde_json::json!({"merged": src, "into": dst}),
                || println!("merged {} -> {}", src, dst),
            )
        }
        PeopleCmd::SyncXmp {
            catalog,
            asset,
            xmp_path,
        } => {
            let (cat, _) = crate::edit::CatalogTarget::open(catalog.as_deref())?;
            let (state, _) = cat.load_state_and_events()?;
            let asset_id = resolve_asset_by_prefix(&state, &asset)?;
            let sidecar = mudroom_catalog::sync_asset_regions_to_xmp(&state, asset_id, None)
                .ok_or_else(|| anyhow!("asset '{asset}' not found"))?;
            sidecar.write_file(&xmp_path)?;
            emit(
                json,
                &serde_json::json!({
                    "asset_id": asset_id,
                    "xmp_path": xmp_path,
                    "regions": sidecar.metadata.face_regions.len(),
                }),
                || {
                    println!(
                        "synced {} region(s) to {}",
                        sidecar.metadata.face_regions.len(),
                        xmp_path.display()
                    );
                },
            )
        }
    }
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
pub(crate) struct PublishArgs {
    /// Destination URI (`file:///...`, `applephotos://...`, `s3://...`, `gdrive://...`, `sftp://...`, etc.).
    #[arg(required_unless_present = "location")]
    pub destination: Option<String>,
    /// Existing configured remote name or catalog location URI (`ExistingLocation` target).
    #[arg(long)]
    pub location: Option<String>,
    /// Target catalog checkout dir, SQLite Library (.db), or .mudroom.cat.json.
    #[arg(long)]
    pub catalog: Option<PathBuf>,
    #[command(flatten)]
    pub cfg: ConfigArgs,
    /// Unified Search DSL query selecting assets to publish.
    #[arg(long)]
    pub query: Option<String>,
    /// Collection ID or name selecting assets to publish.
    #[arg(long)]
    pub collection: Option<String>,
    /// Comma-separated explicit asset IDs to publish.
    #[arg(long, value_delimiter = ',')]
    pub assets: Vec<String>,
    /// Target variant ID (or '*' for all variants).
    #[arg(long, default_value = "master")]
    pub variant: String,
    /// Logical target identifier recorded in PublishRecord provenance (defaults to credential-sanitized destination URI).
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
    /// Retract previously published items in `scope` that are no longer selected.
    #[arg(long)]
    pub retract_removed: bool,
    /// Force re-rendering/uploading even when publish_fingerprint matches.
    #[arg(long)]
    pub force: bool,
    /// Preview 3-way publish diff (`New`/`Modified`/`Unchanged`/`OfflineBlocked`/`Removed`) without uploading.
    #[arg(long)]
    pub dry_run: bool,
    /// List stored PublishRecords for `(target_id, scope)` instead of publishing.
    #[arg(long)]
    pub records: bool,
    /// Additional local search roots for locating originals/proxies.
    #[arg(long = "search-root")]
    pub search_roots: Vec<PathBuf>,
    /// Optional output directory for Apple Photos portable bundles.
    #[arg(long)]
    pub bundle_dir: Option<PathBuf>,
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

#[derive(Args)]
pub(crate) struct CollectionArgs {
    #[command(subcommand)]
    cmd: CollectionCmd,
}

#[derive(Subcommand)]
enum CollectionCmd {
    /// List active collections in a Library or catalog checkout.
    List {
        /// Target SQLite Library, catalog checkout dir, or .mudroom.cat.json.
        #[arg(long)]
        catalog: Option<PathBuf>,
    },
    /// Create or update a static (or smart, with --query) collection.
    Create {
        /// Collection display name.
        name: String,
        /// Optional explicit collection ID (defaults to slugified name).
        #[arg(long)]
        id: Option<String>,
        /// Optional Search DSL query turning this into a smart collection.
        #[arg(long)]
        query: Option<String>,
        /// Target SQLite Library, catalog checkout dir, or .mudroom.cat.json.
        #[arg(long)]
        catalog: Option<PathBuf>,
    },
    /// Add one or more assets to a static collection by ID or name.
    Add {
        /// Collection ID or exact name.
        collection: String,
        /// Comma-separated asset IDs (full hex or unambiguous prefix).
        #[arg(long, value_delimiter = ',', required = true)]
        assets: Vec<String>,
        /// Variant ID to attach (default: master).
        #[arg(long, default_value = "master")]
        variant: String,
        /// Target SQLite Library, catalog checkout dir, or .mudroom.cat.json.
        #[arg(long)]
        catalog: Option<PathBuf>,
    },
    /// Remove one or more assets from a static collection by ID or name.
    Remove {
        /// Collection ID or exact name.
        collection: String,
        /// Comma-separated asset IDs (full hex or unambiguous prefix).
        #[arg(long, value_delimiter = ',', required = true)]
        assets: Vec<String>,
        /// Variant ID to remove (default: master).
        #[arg(long, default_value = "master")]
        variant: String,
        /// Target SQLite Library, catalog checkout dir, or .mudroom.cat.json.
        #[arg(long)]
        catalog: Option<PathBuf>,
    },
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

fn resolve_collection_id(state: &CatalogState, spec: &str) -> Result<CollectionId> {
    let trimmed = spec.trim();
    if let Ok(cid) = CollectionId::parse(trimmed)
        && state.active_collections().iter().any(|c| c.id == cid)
    {
        return Ok(cid);
    }
    let matches: Vec<CollectionId> = state
        .active_collections()
        .into_iter()
        .filter(|c| c.name == trimmed)
        .map(|c| c.id)
        .collect();
    match matches.len() {
        1 => Ok(matches[0].clone()),
        0 => bail!("collection '{spec}' not found"),
        n => bail!("collection name '{spec}' is ambiguous across {n} collections; pass its ID"),
    }
}

fn cmd_collection(a: CollectionArgs, json: bool) -> Result<()> {
    match a.cmd {
        CollectionCmd::List { catalog } => {
            let (cat, _) = crate::edit::CatalogTarget::open_existing(catalog.as_deref())?;
            let (state, _) = cat.load_state_and_events()?;
            let rows: Vec<CollectionRowReport> = state
                .active_collections()
                .into_iter()
                .map(|c| {
                    let (kind, item_count, query) = match c.kind {
                        mudroom_catalog::CollectionKind::Static { items } => {
                            ("static".to_owned(), items.len(), None)
                        }
                        mudroom_catalog::CollectionKind::Smart { query } => {
                            ("smart".to_owned(), 0, Some(query))
                        }
                        mudroom_catalog::CollectionKind::Container => {
                            ("container".to_owned(), 0, None)
                        }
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
        CollectionCmd::Create {
            name,
            id,
            query,
            catalog,
        } => {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                bail!("collection name cannot be empty");
            }
            let (mut cat, _) = crate::edit::CatalogTarget::open_existing(catalog.as_deref())?;
            let (mut state, _) = cat.load_state_and_events()?;
            let smart_query = match query.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(q) => {
                    let parsed =
                        parse_query(q).map_err(|e| anyhow!("{}", e.format_with_input(q)))?;
                    SmartPredicate::from_parsed_query(&parsed)?
                }
                None => None,
            };
            let col_id = match id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(raw) => CollectionId::parse(raw)?,
                None => slugify_collection_id_with_prefix(
                    if smart_query.is_some() {
                        "smart-"
                    } else {
                        "col-"
                    },
                    trimmed,
                )?,
            };
            let role = if smart_query.is_some() {
                CollectionRole::SmartAlbum
            } else {
                CollectionRole::Album
            };
            let now_ms = crate::edit::now_utc_ms();
            let mut clock = cat.new_clock(&state, now_ms)?;
            let ev = CatalogEvent::new(
                clock.tick(now_ms),
                CatalogOp::UpsertCollection {
                    id: col_id.clone(),
                    name: trimmed.to_owned(),
                    parent_id: None,
                    role,
                    sort_order: 0,
                    smart_query,
                },
            )?;
            state.apply_event(&ev)?;
            cat.commit_events(&[ev], &state)?;
            let out = serde_json::json!({
                "collection_id": col_id,
                "name": trimmed,
            });
            emit(json, &out, || {
                println!("created collection {col_id} ({trimmed})");
            })
        }
        CollectionCmd::Add {
            collection,
            assets,
            variant,
            catalog,
        } => cmd_collection_items(
            true,
            &collection,
            &assets,
            &variant,
            catalog.as_deref(),
            json,
        ),
        CollectionCmd::Remove {
            collection,
            assets,
            variant,
            catalog,
        } => cmd_collection_items(
            false,
            &collection,
            &assets,
            &variant,
            catalog.as_deref(),
            json,
        ),
    }
}

fn cmd_collection_items(
    is_add: bool,
    collection: &str,
    assets: &[String],
    variant: &str,
    catalog: Option<&Path>,
    json: bool,
) -> Result<()> {
    let (mut cat, _) = crate::edit::CatalogTarget::open_existing(catalog)?;
    let (mut state, _) = cat.load_state_and_events()?;
    let col_id = resolve_collection_id(&state, collection)?;
    let existing_len = match state
        .active_collections()
        .into_iter()
        .find(|c| c.id == col_id)
        .map(|c| c.kind)
    {
        Some(mudroom_catalog::CollectionKind::Static { items }) => items.len(),
        _ => bail!("collection '{collection}' is not a static collection"),
    };
    let vid = mudroom_catalog::VariantId::parse(variant.trim())?;
    let now_ms = crate::edit::now_utc_ms();
    let mut clock = cat.new_clock(&state, now_ms)?;
    let mut events = Vec::with_capacity(assets.len());
    let mut resolved_ids = Vec::with_capacity(assets.len());
    for (idx, raw) in assets.iter().enumerate() {
        let aid = resolve_asset_by_prefix(&state, raw)?;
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
        resolved_ids.push(aid.to_hex());
    }
    cat.commit_events(&events, &state)?;
    let action = if is_add { "added" } else { "removed" };
    let out = serde_json::json!({
        "collection_id": col_id,
        "action": action,
        "count": resolved_ids.len(),
        "asset_ids": resolved_ids,
    });
    emit(json, &out, || {
        println!("{action} {} item(s) on collection {col_id}", events.len());
    })
}

pub(crate) fn cmd_publish(a: PublishArgs, json: bool) -> Result<()> {
    let loaded_cfg = load_cfg(&a.cfg)?;
    let cfg = loaded_cfg.config;
    let (mut cat, root) = crate::edit::CatalogTarget::open_existing(a.catalog.as_deref())?;
    let (mut state, _) = cat.load_state_and_events()?;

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
        let raw = a
            .destination
            .clone()
            .ok_or_else(|| anyhow!("must provide <DESTINATION> or --location <NAME>"))?;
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

    if a.records {
        let recs = mudroom_catalog::list_publish_records(&state, &target_id, a.scope.as_deref());
        return emit(json, &recs, || {
            println!("publish_records={} target={}", recs.len(), target_id);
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

    let selector = if let Some(ref q) = a.query {
        mudroom_catalog::EditSelector::Query(q.clone())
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
                "dry-run publish: new={} modified={} unchanged={} offline_blocked={} removed={}",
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

    let now_ms = crate::edit::now_utc_ms();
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
            "published={} unchanged={} offline={} retracted={}",
            report.published, report.skipped_unchanged, report.skipped_offline, report.retracted
        );
    })
}
