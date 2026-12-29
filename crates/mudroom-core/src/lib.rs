#![forbid(unsafe_code)]

//! Pure, zero-I/O domain types, deterministic path transforms, and
//! `.mudroom.toml` rule configuration for Mudroom.
//!
//! This crate performs no filesystem, network, thread, process, environment, or
//! wall-clock operations so it compiles identically on native targets and
//! `wasm32-unknown-unknown` and can be shared across transport, CLI, and future
//! UI surfaces.

pub mod domain;
pub mod schema;
pub mod transform;

pub use domain::{
    AssetId, BatchTransferReport, CaptureDate, CaptureMeta, CollisionPolicy, ConcurrencyHint,
    DestTransferOutcome, EndpointScheme, EndpointUri, EntryFingerprint, EntryMeta,
    FileTransferReport, JournalSummary, PlannedDest, PlannedSkip, PlannedTransfer, RelPath,
    SeenEntry, SkipReason, TransferError, TransferMode, TransferPhase, TransferPlan,
    TransferPriority, TransferProgress, TransferRecord, TransferStatus, WatchEvent, WatchEventKind,
    percent_decode_utf8,
};
pub use schema::{MudroomConfig, SCHEMA_VERSION, TransportConfigSchema, WatchConfigSchema};
pub use transform::{
    CollisionResolution, PathTransform, PathTransformConfig, ResolvedPath, RouteRule,
    TextTransform, TransformContext, TransformOutcome, TransformStep, TransformTarget,
    next_collision_path, resolve_collision, slugify,
};
