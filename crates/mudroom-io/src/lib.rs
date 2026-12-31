#![forbid(unsafe_code)]
//! Thin transport, endpoints, watchers, and SQLite WAL seen store over `libimg-io`.

#[cfg(feature = "bench")]
pub mod bench;
pub mod cache;
pub mod cloud;
pub mod endpoint;
pub mod engine;
pub mod file;
pub mod http;
pub mod journal;
pub mod nas;
pub mod watcher;

use std::fs::File;
use std::io::{self, ErrorKind, Read, Write};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use libimg_codec::{MetadataProbeOptions, probe_container_metadata_bytes};
use libimg_core::{ImgError, ImgResult, IoErrorKind, ResourceBudget};
use mudroom_core::{
    AssetId, CaptureMeta, CloudConfig, EndpointScheme, EndpointUri, NasConfig, RelPath, Result,
    TransferError, parse_capture_date,
};
use tempfile::NamedTempFile;

pub use cache::{
    CacheEntryInfo, CacheFetchOutcome, CachePruneReport, CacheSourceCandidate, EnqueueWalUpload,
    ReadThroughMediaCache, WalFlushReport, WalUploadQueue,
};
pub use cloud::{
    AzureAuth, AzureEndpoint, BoxEndpoint, CloudOptions, DropboxEndpoint, GDriveEndpoint,
    GcsEndpoint, OAuth2Cache, OAuth2Credentials, OneDriveEndpoint, S3Endpoint, SigV4Signer,
    TokenProvider,
};
pub use endpoint::*;
pub use engine::{
    BatchTransferRequest, MultiSourceInput, MultiSourceTransferRequest, RemotePreviewReport,
    TransferCommitObserver, TransferRequest, TransportEngine,
};
pub use file::FileEndpoint;
pub use http::{HttpConfig, HttpEndpoint, HttpUploadMode};
pub use journal::SeenStore;
pub use libimg_io::{
    CancellationToken, CopyMethod, CopyReport, RateLimiterStats, SlabPoolStats, SlabPriority,
};
pub use nas::{SftpEndpoint, SmbEndpoint};
pub use watcher::{
    PersistedWatcherHandle, QuiescenceGate, WatchConfig, Watcher, WatcherDestInput, WatcherHandle,
    WatcherIngestResult, WatcherMountTracker, WatcherSourceInput, is_dest_path_available,
    run_watcher_spec_once, run_watcher_spec_with_dests,
};

pub const STAGING_PREFIX: &str = ".mudroom-part-";
pub(crate) const ETAG_CHANGED: &str = "ETag changed";

pub fn open_source(uri: &EndpointUri, http: &HttpConfig) -> Result<Arc<dyn SourceEndpoint>> {
    open_source_with(uri, http, &CloudConfig::default(), &NasConfig::default())
}
pub fn open_dest(uri: &EndpointUri, http: &HttpConfig) -> Result<Arc<dyn DestEndpoint>> {
    open_dest_with(uri, http, &CloudConfig::default(), &NasConfig::default())
}
pub fn open_source_with_nas(
    uri: &EndpointUri,
    http: &HttpConfig,
    nas: &NasConfig,
) -> Result<Arc<dyn SourceEndpoint>> {
    open_source_with(uri, http, &CloudConfig::default(), nas)
}
pub fn open_dest_with_nas(
    uri: &EndpointUri,
    http: &HttpConfig,
    nas: &NasConfig,
) -> Result<Arc<dyn DestEndpoint>> {
    open_dest_with(uri, http, &CloudConfig::default(), nas)
}
pub fn open_source_with(
    uri: &EndpointUri,
    http: &HttpConfig,
    cloud: &CloudConfig,
    nas: &NasConfig,
) -> Result<Arc<dyn SourceEndpoint>> {
    let opts = || CloudOptions::from_http(http, cloud);
    match uri.scheme() {
        EndpointScheme::File => Ok(Arc::new(FileEndpoint::from_uri(uri)?)),
        s if s.is_http() => Ok(Arc::new(HttpEndpoint::new(uri.clone(), http.clone())?)),
        EndpointScheme::S3 => Ok(Arc::new(S3Endpoint::new(uri.clone(), &cloud.s3, opts())?)),
        EndpointScheme::Gs => Ok(Arc::new(GcsEndpoint::new(uri.clone(), &cloud.gcs, opts())?)),
        EndpointScheme::Az => Ok(Arc::new(AzureEndpoint::new(
            uri.clone(),
            &cloud.azure,
            opts(),
        )?)),
        EndpointScheme::Gdrive => Ok(Arc::new(GDriveEndpoint::new(
            uri.clone(),
            &cloud.gdrive,
            opts(),
        )?)),
        EndpointScheme::Dropbox => Ok(Arc::new(DropboxEndpoint::new(
            uri.clone(),
            &cloud.dropbox,
            opts(),
        )?)),
        EndpointScheme::Box => Ok(Arc::new(BoxEndpoint::new(
            uri.clone(),
            &cloud.box_drive,
            opts(),
        )?)),
        EndpointScheme::OneDrive => Ok(Arc::new(OneDriveEndpoint::new(
            uri.clone(),
            &cloud.onedrive,
            opts(),
        )?)),
        EndpointScheme::Sftp => Ok(Arc::new(SftpEndpoint::new(uri.clone(), nas.sftp.clone())?)),
        EndpointScheme::Smb => Ok(Arc::new(SmbEndpoint::new(uri.clone(), nas.smb.clone())?)),
        _ => Err(TransferError::UnsupportedScheme(uri.to_string())),
    }
}
pub fn open_dest_with(
    uri: &EndpointUri,
    http: &HttpConfig,
    cloud: &CloudConfig,
    nas: &NasConfig,
) -> Result<Arc<dyn DestEndpoint>> {
    let opts = || CloudOptions::from_http(http, cloud);
    match uri.scheme() {
        EndpointScheme::File => Ok(Arc::new(FileEndpoint::from_uri(uri)?)),
        s if s.is_http() => Ok(Arc::new(HttpEndpoint::new(uri.clone(), http.clone())?)),
        EndpointScheme::S3 => Ok(Arc::new(S3Endpoint::new(uri.clone(), &cloud.s3, opts())?)),
        EndpointScheme::Gs => Ok(Arc::new(GcsEndpoint::new(uri.clone(), &cloud.gcs, opts())?)),
        EndpointScheme::Az => Ok(Arc::new(AzureEndpoint::new(
            uri.clone(),
            &cloud.azure,
            opts(),
        )?)),
        EndpointScheme::Gdrive => Ok(Arc::new(GDriveEndpoint::new(
            uri.clone(),
            &cloud.gdrive,
            opts(),
        )?)),
        EndpointScheme::Dropbox => Ok(Arc::new(DropboxEndpoint::new(
            uri.clone(),
            &cloud.dropbox,
            opts(),
        )?)),
        EndpointScheme::Box => Ok(Arc::new(BoxEndpoint::new(
            uri.clone(),
            &cloud.box_drive,
            opts(),
        )?)),
        EndpointScheme::OneDrive => Ok(Arc::new(OneDriveEndpoint::new(
            uri.clone(),
            &cloud.onedrive,
            opts(),
        )?)),
        EndpointScheme::Sftp => Ok(Arc::new(SftpEndpoint::new(uri.clone(), nas.sftp.clone())?)),
        EndpointScheme::Smb => Ok(Arc::new(SmbEndpoint::new(uri.clone(), nas.smb.clone())?)),
        _ => Err(TransferError::UnsupportedScheme(uri.to_string())),
    }
}

/// Best-effort zero-pixel EXIF probe over a bounded header prefix.
pub fn probe_header_bytes(prefix: &[u8], budget: &ResourceBudget) -> CaptureMeta {
    if prefix.is_empty() {
        return CaptureMeta::default();
    }
    let opts = MetadataProbeOptions {
        exif: true,
        icc: false,
        xmp: false,
    };
    let meta = probe_container_metadata_bytes(prefix, opts, budget).ok();
    let Some(exif) = meta.and_then(|m| m.exif) else {
        return CaptureMeta::default();
    };
    let date = exif.capture_time.as_deref().and_then(parse_capture_date);
    CaptureMeta {
        camera_make: exif.make,
        camera_model: exif.model,
        capture_time: exif.capture_time,
        date,
    }
}

pub fn now_unix_ns() -> i64 {
    system_time_to_ns(SystemTime::now()).unwrap_or(0)
}
pub fn system_time_to_ns(t: SystemTime) -> Option<i64> {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_nanos()).ok(),
        Err(e) => i64::try_from(e.duration().as_nanos()).ok()?.checked_neg(),
    }
}
pub fn hash_bytes(bytes: &[u8]) -> AssetId {
    AssetId(blake3::hash(bytes))
}
pub fn hash_reader(r: &mut dyn Read) -> io::Result<(AssetId, u64)> {
    let mut h = blake3::Hasher::new();
    h.update_reader(r)?;
    Ok((AssetId(h.finalize()), h.count()))
}
pub fn hash_file(path: &Path) -> io::Result<(AssetId, u64)> {
    hash_reader(&mut File::open(path)?)
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}
pub(crate) fn io_err(ctx: impl AsRef<str>, e: io::Error) -> TransferError {
    use ErrorKind::*;
    let msg = format!("{}: {e}", ctx.as_ref());
    if e.kind() == NotFound {
        return TransferError::NotFound(msg);
    }
    let k = e.kind();
    let net = matches!(
        k,
        ConnectionReset | ConnectionAborted | ConnectionRefused | BrokenPipe
    );
    let tmp = matches!(
        k,
        TimedOut | Interrupted | WouldBlock | UnexpectedEof | Other
    );
    TransferError::Io(msg, net || tmp)
}
pub(crate) fn is_img_retryable(e: &ImgError) -> bool {
    use IoErrorKind::*;
    let ImgError::IoError { io_kind, .. } = e else {
        return false;
    };
    matches!(io_kind, TimedOut | Interrupted | UnexpectedEof | Other)
}
pub(crate) fn img_err(ctx: &str, e: ImgError) -> TransferError {
    match e {
        ImgError::Cancelled { reason } => TransferError::Cancelled(reason),
        ImgError::IoError { message, .. } if is_etag_changed_msg(&message) => {
            TransferError::EtagChanged(message)
        }
        ImgError::IoError {
            io_kind: IoErrorKind::NotFound,
            ..
        } => TransferError::NotFound(format!("{ctx}: {e}")),
        other => TransferError::Io(format!("{ctx}: {other}"), is_img_retryable(&other)),
    }
}
fn is_etag_changed_msg(msg: &str) -> bool {
    let bare = msg
        .strip_prefix("MultiSink::pump_reader: ")
        .or_else(|| msg.strip_prefix("HeaderRing::fill_from_reader: "))
        .unwrap_or(msg);
    bare.starts_with(ETAG_CHANGED)
}
pub(crate) fn to_img_io(io_kind: IoErrorKind, message: String, offset: Option<u64>) -> ImgError {
    ImgError::IoError {
        io_kind,
        message,
        offset,
    }
}

pub(crate) struct TempStage {
    pub tmp: NamedTempFile,
    pub written: u64,
}
impl TempStage {
    pub fn write(&mut self, chunk: &[u8]) -> ImgResult<()> {
        let map = |e: io::Error| to_img_io(e.kind().into(), e.to_string(), Some(self.written));
        self.tmp.write_all(chunk).map_err(map)?;
        self.written = self.written.saturating_add(chunk.len() as u64);
        Ok(())
    }
    pub fn flush(&mut self, sync: bool) -> ImgResult<()> {
        let r = self.tmp.flush();
        let r = if sync {
            r.and_then(|()| self.tmp.as_file().sync_data())
        } else {
            r
        };
        r.map_err(|e| to_img_io(e.kind().into(), e.to_string(), Some(self.written)))
    }
    pub fn check_len(&self, key: &RelPath, expected: u64) -> Result<()> {
        if self.written != expected {
            let m = format!("{key}: expected {expected}, got {}", self.written);
            return Err(TransferError::SizeMismatch(m));
        }
        Ok(())
    }
}
