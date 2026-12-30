#![forbid(unsafe_code)]
//! Distributed canonical catalog model, HLC/CRDT merge engine, lossless `.xmp` sidecar codec,
//! and bidirectional adapter/fidelity contract for Mudroom.

pub mod adapter;
pub mod crdt;
pub mod error;
pub mod model;
pub mod xmp;

pub use adapter::{
    CanonicalJsonAdapter, CatalogExporter, CatalogImporter, ConflictRecord, ConversionDirection,
    ConversionReport, ExportOptions, ExportTarget, FidelityTier, FieldDiagnostic, ImportOptions,
    ImportOutput, ImportSource,
};
pub use crdt::{
    CANONICAL_SCHEMA_VERSION, CanonicalCatalogSnapshot, CatalogEvent, CatalogOp, CatalogState,
    HlcClock, HlcTimestamp, LwwRegister, append_actor_event_ndjson, decode_events_ndjson,
    decode_events_ndjson_with_limit, encode_events_ndjson, read_actor_shards, write_actor_shard,
};
pub use error::{CatalogError, Result};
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
