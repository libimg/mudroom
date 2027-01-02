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
pub mod edit;
pub mod error;
pub mod library;
pub mod lightroom;
pub mod matching;
pub mod model;
pub mod people;
pub mod photo_mechanic;
pub mod proposal;
pub mod publish;
pub mod store;
pub mod sync;
pub mod xmp;

pub use adapter::{
    CanonicalJsonAdapter, CaptureOnePickMapping, CatalogExporter, CatalogFormat, CatalogImporter,
    ColorLabelPolicy, ConflictRecord, ConversionDirection, ConversionPolicy, ConversionReport,
    ExportOptions, ExportTarget, FidelityTier, FieldDiagnostic, FolderCollectionPolicy,
    ImportOptions, ImportOutput, ImportSource, JudgmentCallNote, ParametricEditPolicy,
    PickRejectPolicy, PreviewImportMode, SidecarConflictPolicy, StarConversionReport,
    VirtualCopyPolicy, XmpSidecarAdapter, convert_catalog, export_with_format, import_with_format,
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
    HlcClock, HlcTimestamp, LocationDefCrdt, LwwRegister, TypedTagProvenanceAction,
    VariantRecipeMvr, WorkspaceDocCrdt, WorkspaceDocPayload, append_actor_event_ndjson,
    decode_events_ndjson, decode_events_ndjson_with_limit, encode_events_ndjson, read_actor_shards,
    validate_workspace_doc_fields, write_actor_shard,
};
pub use darktable::{
    DarktableAdapter, NS_DARKTABLE, darktable_code_from_color, darktable_color_from_code,
};
pub use digikam::{
    DigiKamAdapter, NS_DIGIKAM, NS_MWG_RS, digikam_code_from_color, digikam_code_from_flag,
    digikam_color_from_code, digikam_pick_from_code,
};
pub use edit::{
    AutoOp, BATCH_EDIT_REPORT_SCHEMA, BATCH_PROGRESS_SCHEMA, BatchEditFailure, BatchEditReport,
    BatchExecOptions, BatchProgressEvent, ColorPatch, ConflictPolicy, DecodedLinearFrame,
    DetailPatch, EDIT_PLAN_SCHEMA, EditClusterSummary, EditPatch, EditPlan, EditPlanItem,
    EditPlanSummary, EditSelector, ExportImageFormat, GeometryPatch, LutRef, MatchLookOptions,
    PatchValue, ResolvedPatchOutcome, ScalarOp, StyleProfileRef, UndoBatchReport,
    apply_mudroom_edit_to_frame, auto_level_from_frame, auto_wb_from_frame, cluster_targets,
    commit_edit_plan, decode_bytes_to_linear, decode_path_to_linear, encode_linear_frame,
    extract_look_profile_from_path, fit_style_from_file_pairs, hash_blake3_hex,
    libimg_solve_to_mudroom, mudroom_delta_to_libimg, parse_cube_lut_str, parse_style_profile_str,
    plan_edit_patch, plan_match_look, render_contact_sheet_png, resolve_edit_patch,
    resolve_local_asset_path, select_edit_targets, serialize_style_profile_toml, undo_batch,
};
pub use error::{CatalogError, Result};
pub use library::{
    EditConflictPolicy, LibraryIngestObserver, LibraryInitOptions, LibraryMergeOptions,
    LibraryMergeReport, LibraryMigrateOptions, LibraryMigrateReport, LibrarySplitOptions,
    LibrarySplitReport, LibraryStatus, LibraryStore, MigrateTarget, MirrorDirection,
    MirrorSyncReport, ReconcileIngestOptions, ReconcileIngestReport, RepoRemoteRecord, SplitMode,
    deterministic_conflict_variant_id, local_sqlite_path_for, reconcile_ingest_into_state,
    resolve_default_library_path, resolve_library_path,
};
pub use lightroom::{LightroomAdapter, NS_CRS};
pub use matching::{
    IngestActionKind, IngestItemReport, IngestOptions, IngestReport, MatchCandidate, MatchOptions,
    MatchOutcome, ProbedMediaFile, RelinkOptions, effective_asset_fingerprint,
    enrich_fingerprint_from_xmp, ingest_paths_into_state, is_ignored_media_filename,
    match_fingerprint_against_state, probe_media_file, promote_asset_in_state,
    relink_catalog_paths, resolve_link_suggestion, score_candidate,
};
pub use model::{
    ActorId, Asset, AssetAlias, AssetFieldKind, AssetKey, AssetMetadata, BatchId, BatchMeta,
    BatchPriorAssetField, BatchPriorCollection, BatchPriorVariant, BatchPriorWorkspaceDoc,
    ClusterId, Collection, CollectionId, CollectionKind, CollectionRole, ColorLabel,
    ConflictResolutionChoice, CropRect, CurvePoint, DeleteTagMode, EditDelta, EditRecipe,
    FaceRegion, Flag, GpsCoords, IptcCore, KeywordMatchMode, LinkActionKind, LinkSuggestion,
    LinkSuggestionStatus, LocationBinding, LocationDef, LocationKey, LocationRole, LocationTrust,
    LocationWanted, NumberOp, Orientation, PairKey, PairKind, PersonId, PersonRecord,
    PriorAssetFieldValue, PriorCollectionState, ProjectedTagSource, ProjectedTypedTag, ProposalId,
    ProvenanceKind, PublishRecord, PublishSourceTier, PublishStatus, Rating, RegionId, RegionKind,
    RegionRect, RegionSplit, RegionSubject, RejectReason, ReplicaEntry, ReplicaKey,
    ReplicaPresence, ReplicaState, SmartPredicate, TagCollisionPolicy, TagKey, TagKind, TagPath,
    TagProvenance, TagTreeNode, TagValue, TypedTagEntry, Variant, VariantConflict, VariantId,
    VariantRef, project_asset_typed_tags, sanitize_publish_uri,
};
pub use people::{
    PeopleClusterSummary, PeopleOverview, PersonSummary, assign_region_person, dismiss_cluster,
    merge_persons, name_cluster, reject_region, split_faces_to_person,
    summarize_people_and_clusters, sync_asset_regions_to_xmp, upsert_face_region,
};
pub use photo_mechanic::{
    NS_PHOTOMECHANIC, PhotoMechanicAdapter, photo_mechanic_color_from_urgency,
    photo_mechanic_urgency_from_color,
};
pub use proposal::{
    AcceptProposalReport, BaseRev, ProposalConflictOverride, ProposalDiff, ProposalDiffCounts,
    ProposalDiffEntry, ProposalSource, ProposalStatus, ProposedOp, RegisterConflict,
    StagedProposal, StaleProposalTarget, TargetRegisterKey, capture_base_rev,
    compute_proposal_diff, plan_accept_proposal,
};
pub use publish::{
    ApplePhotosBundlePublisher, LocalDirectoryPublisher, PUBLISH_PLAN_SCHEMA,
    PUBLISH_REPORT_SCHEMA, PublishDestination, PublishDiffKind, PublishOffline, PublishPlan,
    PublishPlanItem, PublishPlanSummary, PublishRenderPreset, PublishReport, PublishTargetConfig,
    PublishTargetKind, PublishUploadReceipt, RenderedPublishAsset, build_policy_xmp_sidecar,
    compute_publish_fingerprint, execute_publish_plan, get_publish_record, list_publish_records,
    open_builtin_publish_destination, plan_publish, render_publish_item,
    resolve_existing_location_uri,
};
pub use store::{
    CatalogPredicateQuery, CatalogSearchHit, CatalogSearchQuery, CatalogStore, SearchSort,
    SqliteCatalogStore, build_sqlite_predicate_sql, explain_sqlite_predicate_sql,
    redact_uri_credentials, search_catalog_state, search_catalog_state_with_predicate,
    tokenize_search_text,
};
pub use sync::{
    CheckpointManifest, RemoteSyncReport, STORE_CKPT_DIR, STORE_MANIFEST_NAME, STORE_OPS_DIR,
    StoreGcReport, StoreRemoteManifest, clone_from_remote, gc_store, load_remote_store_state,
    pull_from_remote, push_to_remote, remote_sync_status_opfile, sync_with_remote,
};
pub use xmp::{
    DEFAULT_MAX_XMP_BYTES, ForeignAttribute, SidecarConflict, SidecarNaming, SidecarResolution,
    XmpSidecar, resolve_sidecars_for_asset, sidecar_rel_path,
};
