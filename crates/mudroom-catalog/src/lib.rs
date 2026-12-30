#![forbid(unsafe_code)]
//! Distributed canonical catalog model, HLC/CRDT merge engine, lossless `.xmp` sidecar codec,
//! and bidirectional adapter/fidelity contract for Mudroom.

pub mod adapter;
pub mod capture_one;
mod common;
pub mod crdt;
pub mod error;
pub mod lightroom;
pub mod model;
pub mod xmp;

pub use adapter::{
    CanonicalJsonAdapter, CaptureOnePickMapping, CatalogExporter, CatalogFormat, CatalogImporter,
    ColorLabelPolicy, ConflictRecord, ConversionDirection, ConversionPolicy, ConversionReport,
    ExportOptions, ExportTarget, FidelityTier, FieldDiagnostic, FolderCollectionPolicy,
    ImportOptions, ImportOutput, ImportSource, JudgmentCallNote, ParametricEditPolicy,
    PickRejectPolicy, SidecarConflictPolicy, StarConversionReport, VirtualCopyPolicy,
    XmpSidecarAdapter, convert_catalog, export_with_format, import_with_format,
};
pub use capture_one::{
    CaptureOneAdapter, capture_one_code_from_color, capture_one_color_from_code,
};
pub use crdt::{
    CANONICAL_SCHEMA_VERSION, CanonicalCatalogSnapshot, CatalogEvent, CatalogOp, CatalogState,
    HlcClock, HlcTimestamp, LwwRegister, append_actor_event_ndjson, decode_events_ndjson,
    decode_events_ndjson_with_limit, encode_events_ndjson, read_actor_shards, write_actor_shard,
};
pub use error::{CatalogError, Result};
pub use lightroom::{LightroomAdapter, NS_CRS};
pub use model::{
    ActorId, Asset, AssetKey, AssetMetadata, Collection, CollectionId, CollectionKind,
    CollectionRole, ColorLabel, CropRect, CurvePoint, EditDelta, Flag, GpsCoords, IptcCore,
    LocationBinding, LocationKey, Orientation, PairKey, PairKind, Rating, SmartPredicate, TagPath,
    Variant, VariantId, VariantRef,
};
pub use xmp::{
    DEFAULT_MAX_XMP_BYTES, ForeignAttribute, SidecarConflict, SidecarNaming, SidecarResolution,
    XmpSidecar, resolve_sidecars_for_asset, sidecar_rel_path,
};
