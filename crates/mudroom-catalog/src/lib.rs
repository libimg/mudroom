#![forbid(unsafe_code)]
//! Distributed canonical catalog model, HLC/CRDT merge engine, lossless `.xmp` sidecar codec,
//! and bidirectional adapter/fidelity contract for Mudroom.

pub mod adapter;
pub mod apple_photos;
pub mod capture_one;
mod common;
pub mod crdt;
pub mod darktable;
pub mod digikam;
pub mod error;
pub mod library;
pub mod lightroom;
pub mod matching;
pub mod model;
pub mod photo_mechanic;
pub mod postgres_store;
pub mod store;
pub mod xmp;

pub use adapter::{
    CanonicalJsonAdapter, CaptureOnePickMapping, CatalogExporter, CatalogFormat, CatalogImporter,
    ColorLabelPolicy, ConflictRecord, ConversionDirection, ConversionPolicy, ConversionReport,
    ExportOptions, ExportTarget, FidelityTier, FieldDiagnostic, FolderCollectionPolicy,
    ImportOptions, ImportOutput, ImportSource, JudgmentCallNote, ParametricEditPolicy,
    PickRejectPolicy, SidecarConflictPolicy, StarConversionReport, VirtualCopyPolicy,
    XmpSidecarAdapter, convert_catalog, export_with_format, import_with_format,
};
pub use apple_photos::{
    APPLE_PHOTOS_MANIFEST_NAME, ApplePhotosAdapter, ApplePhotosManifest, ApplePhotosManifestAlbum,
    ApplePhotosManifestAsset,
};
pub use capture_one::{
    CaptureOneAdapter, capture_one_code_from_color, capture_one_color_from_code,
};
pub use crdt::{
    CANONICAL_SCHEMA_VERSION, CanonicalCatalogSnapshot, CatalogEvent, CatalogOp, CatalogState,
    HlcClock, HlcTimestamp, LwwRegister, TypedTagProvenanceAction, append_actor_event_ndjson,
    decode_events_ndjson, decode_events_ndjson_with_limit, encode_events_ndjson, read_actor_shards,
    write_actor_shard,
};
pub use darktable::{
    DarktableAdapter, NS_DARKTABLE, darktable_code_from_color, darktable_color_from_code,
};
pub use digikam::{
    DigiKamAdapter, NS_DIGIKAM, NS_MWG_RS, digikam_code_from_color, digikam_code_from_flag,
    digikam_color_from_code, digikam_pick_from_code,
};
pub use error::{CatalogError, Result};
pub use library::{
    EditConflictPolicy, LibraryIngestObserver, LibraryInitOptions, LibraryMergeOptions,
    LibraryMergeReport, LibraryMigrateOptions, LibraryMigrateReport, LibrarySplitOptions,
    LibrarySplitReport, LibraryStatus, LibraryStore, MigrateTarget, MirrorDirection,
    MirrorSyncReport, PostgresImportOptions, ReconcileIngestOptions, ReconcileIngestReport,
    RepoRemoteRecord, SplitMode, deterministic_conflict_variant_id, open_remote_hub,
    reconcile_ingest_into_state, resolve_default_library_path, resolve_library_path,
};
pub use lightroom::{LightroomAdapter, NS_CRS};
pub use matching::{
    IngestActionKind, IngestItemReport, IngestOptions, IngestReport, MatchCandidate, MatchOptions,
    MatchOutcome, ProbedMediaFile, RelinkOptions, effective_asset_fingerprint,
    enrich_fingerprint_from_xmp, ingest_paths_into_state, match_fingerprint_against_state,
    probe_media_file, promote_asset_in_state, relink_catalog_paths, resolve_link_suggestion,
    score_candidate,
};
pub use model::{
    ActorId, Asset, AssetAlias, AssetFieldKind, AssetKey, AssetMetadata, Collection, CollectionId,
    CollectionKind, CollectionRole, ColorLabel, CropRect, CurvePoint, EditDelta, Flag, GpsCoords,
    IptcCore, KeywordMatchMode, LinkActionKind, LinkSuggestion, LinkSuggestionStatus,
    LocationBinding, LocationKey, LocationRole, NumberOp, Orientation, PairKey, PairKind,
    ProjectedTagSource, ProjectedTypedTag, ProvenanceKind, Rating, RejectReason, SmartPredicate,
    TagKey, TagKind, TagPath, TagProvenance, TagValue, TypedTagEntry, Variant, VariantId,
    VariantRef, project_asset_typed_tags,
};
pub use photo_mechanic::{
    NS_PHOTOMECHANIC, PhotoMechanicAdapter, photo_mechanic_color_from_urgency,
    photo_mechanic_urgency_from_color,
};
pub use postgres_store::{
    CatalogSyncDetail, CatalogSyncReport, POSTGRES_SCHEMA_STATEMENTS, PgParam,
    PostgresCatalogStore, PostgresHubConfig, PostgresTlsMode, TransportCatalogStore,
    build_postgres_predicate_sql, postgres_schema_sql, sync, sync_with_events,
};
pub use store::{
    CATALOG_CACHE_DB_NAME, CATALOG_EVENTS_DIR, CATALOG_MANIFEST_NAME, CATALOG_SNAPSHOT_NAME,
    CatalogCheckout, CatalogCheckoutManifest, CatalogCheckoutStatus, CatalogPredicateQuery,
    CatalogSearchHit, CatalogSearchQuery, CatalogStore, CheckoutInitOptions, CheckoutMode,
    SearchSort, SqliteCatalogStore, build_sqlite_predicate_sql, explain_sqlite_predicate_sql,
    redact_uri_credentials, search_catalog_state, search_catalog_state_with_predicate,
    tokenize_search_text,
};
pub use xmp::{
    DEFAULT_MAX_XMP_BYTES, ForeignAttribute, SidecarConflict, SidecarNaming, SidecarResolution,
    XmpSidecar, resolve_sidecars_for_asset, sidecar_rel_path,
};
