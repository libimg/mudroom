#![forbid(unsafe_code)]

//! Dual-mode, 4-pool physical transport, quiescence-gated watchers, and a
//! minimal SQLite `WAL` checkpoint/`seen` journal built on `mudroom-core` and
//! `libimg-io`.
//!
//! Built-in Wave 1 adapters cover `file://` and `http(s)://`; `smb://`, `s3://`,
//! and `sftp://` integrate through the same [`SourceEndpoint`] and
//! [`DestEndpoint`] traits without modifying the engine.

pub mod endpoint;
pub mod engine;
pub mod file;
pub mod http;
pub mod journal;
pub mod watcher;

use std::sync::Arc;

use libimg_codec::{MetadataProbeOptions, probe_container_metadata_bytes};
use libimg_core::ResourceBudget;
use mudroom_core::{CaptureDate, CaptureMeta, EndpointScheme, EndpointUri, TransferError};

pub use endpoint::{
    CoalescedByteSource, CommitOutcome, DestEndpoint, ListingResult, OpenedStream,
    RangeFallbackPolicy, RangedPrefetchReader, SourceEndpoint, StagedSink,
};
pub use engine::{
    BatchTransferRequest, EngineConfig, ProgressCallback, RemotePreviewReport, TransferRequest,
    TransportEngine,
};
pub use file::FileEndpoint;
pub use http::{HttpConfig, HttpEndpoint, HttpUploadMode};
pub use journal::{
    BatchConfig, BatchedJournal, JournalOp, SqliteJournal, hash_bytes, hash_file, now_unix_ns,
    system_time_to_ns,
};
pub use watcher::{
    InMemorySeenCursor, QuiescenceGate, SeenCursor, WatchConfig, Watcher, WatcherHandle,
};

/// Prefix used for in-flight atomic staging files (ignored by listing and watchers).
pub const STAGING_PREFIX: &str = ".mudroom-part-";

/// Construct a built-in [`SourceEndpoint`] for `uri`.
pub fn open_source(
    uri: &EndpointUri,
    http_config: &HttpConfig,
) -> Result<Arc<dyn SourceEndpoint>, TransferError> {
    match uri.scheme() {
        EndpointScheme::File => Ok(Arc::new(FileEndpoint::from_uri(uri)?)),
        EndpointScheme::Http | EndpointScheme::Https => Ok(Arc::new(HttpEndpoint::new(
            uri.clone(),
            http_config.clone(),
        )?)),
        other @ (EndpointScheme::Smb | EndpointScheme::S3 | EndpointScheme::Sftp) => Err(
            TransferError::UnsupportedScheme(format!("{other}:// adapter is not yet built in")),
        ),
    }
}

/// Construct a built-in [`DestEndpoint`] for `uri`.
pub fn open_dest(
    uri: &EndpointUri,
    http_config: &HttpConfig,
) -> Result<Arc<dyn DestEndpoint>, TransferError> {
    match uri.scheme() {
        EndpointScheme::File => Ok(Arc::new(FileEndpoint::from_uri(uri)?)),
        EndpointScheme::Http | EndpointScheme::Https => Ok(Arc::new(HttpEndpoint::new(
            uri.clone(),
            http_config.clone(),
        )?)),
        other @ (EndpointScheme::Smb | EndpointScheme::S3 | EndpointScheme::Sftp) => Err(
            TransferError::UnsupportedScheme(format!("{other}:// adapter is not yet built in")),
        ),
    }
}

/// Best-effort zero-pixel EXIF probe over a captured `HeaderRing` prefix.
///
/// Non-image or truncated prefixes return an empty [`CaptureMeta`] so generic
/// bit-accurate bulk transfers still succeed on arbitrary file formats.
pub fn probe_header_bytes(prefix: &[u8], budget: &ResourceBudget) -> CaptureMeta {
    if prefix.is_empty() {
        return CaptureMeta::default();
    }
    let opts = MetadataProbeOptions {
        exif: true,
        icc: false,
        xmp: false,
    };
    let Ok(meta) = probe_container_metadata_bytes(prefix, opts, budget) else {
        return CaptureMeta::default();
    };
    capture_from_exif(meta.exif.as_ref())
}

fn capture_from_exif(exif: Option<&libimg_codec::ExifSummary>) -> CaptureMeta {
    let Some(exif) = exif else {
        return CaptureMeta::default();
    };
    let date = exif
        .capture_time
        .as_deref()
        .and_then(CaptureDate::parse_exif_or_iso);
    CaptureMeta {
        camera_make: exif.make.clone(),
        camera_model: exif.model.clone(),
        lens_model: exif.lens_model.clone(),
        serial_number: exif.serial_number.clone(),
        capture_time: exif.capture_time.clone(),
        date,
        orientation: exif.orientation.map(|o| o as u8),
        iso: exif.iso,
        focal_length_mm: exif.focal_length_mm,
        aperture_f_number: exif.aperture_f_number,
        exposure_time: exif.exposure_time.clone(),
    }
}

pub(crate) fn io_error(context: impl Into<String>, err: std::io::Error) -> TransferError {
    if err.kind() == std::io::ErrorKind::NotFound {
        return TransferError::NotFound(format!("{}: {err}", context.into()));
    }
    let retryable = matches!(
        err.kind(),
        std::io::ErrorKind::TimedOut
            | std::io::ErrorKind::Interrupted
            | std::io::ErrorKind::WouldBlock
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::ConnectionRefused
            | std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::UnexpectedEof
            | std::io::ErrorKind::Other
    );
    TransferError::Io {
        context: context.into(),
        message: err.to_string(),
        retryable,
    }
}

pub(crate) fn img_error_to_transfer(
    context: impl Into<String>,
    err: libimg_core::ImgError,
) -> TransferError {
    let retryable = is_img_error_retryable(&err);
    TransferError::Io {
        context: context.into(),
        message: err.to_string(),
        retryable,
    }
}

pub(crate) fn is_img_error_retryable(err: &libimg_core::ImgError) -> bool {
    match err {
        libimg_core::ImgError::IoError { io_kind, .. } => matches!(
            io_kind,
            libimg_core::IoErrorKind::TimedOut
                | libimg_core::IoErrorKind::Interrupted
                | libimg_core::IoErrorKind::UnexpectedEof
                | libimg_core::IoErrorKind::Other
        ),
        _ => false,
    }
}
