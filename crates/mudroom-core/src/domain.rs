use std::{fmt, str::FromStr};

use chrono::{DateTime, NaiveDate};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use url::Url;

pub type Result<T> = std::result::Result<T, TransferError>;

macro_rules! str_newtype {
    ($ty:ty, $parse:path, $as_str:ident) => {
        impl fmt::Display for $ty {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.$as_str())
            }
        }
        impl FromStr for $ty {
            type Err = TransferError;
            fn from_str(s: &str) -> Result<Self> {
                $parse(s)
            }
        }
        impl TryFrom<String> for $ty {
            type Error = TransferError;
            fn try_from(s: String) -> Result<Self> {
                $parse(&s)
            }
        }
        impl From<$ty> for String {
            fn from(v: $ty) -> Self {
                v.$as_str().into()
            }
        }
    };
}

macro_rules! serde_from_str {
    ($($ty:ty => $label:literal),+ $(,)?) => {$(
        impl std::str::FromStr for $ty {
            type Err = $crate::TransferError;
            fn from_str(s: &str) -> $crate::Result<Self> {
                let n = s.to_ascii_lowercase().replace('-', "_");
                let d = serde::de::value::StrDeserializer::<serde::de::value::Error>::new(&n);
                let bad = |_| $crate::TransferError::InvalidConfig(format!("bad {} '{s}'", $label));
                <Self as serde::Deserialize>::deserialize(d).map_err(bad)
            }
        }
    )+};
}
pub(crate) use serde_from_str;

/// 32-byte `blake3` content digest serialized as 64-char lowercase hex.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct AssetId(pub blake3::Hash);
impl AssetId {
    pub const fn from_bytes(b: [u8; 32]) -> Self {
        Self(blake3::Hash::from_bytes(b))
    }
    pub fn from_hex(s: &str) -> Result<Self> {
        let bad = |e| TransferError::InvalidConfig(format!("blake3: {e}"));
        blake3::Hash::from_hex(s).map(Self).map_err(bad)
    }
    pub fn to_hex(self) -> String {
        self.0.to_hex().to_string()
    }
    pub fn short_hex_8(self) -> String {
        self.0.to_hex()[..8].to_owned()
    }
}
str_newtype!(AssetId, AssetId::from_hex, to_hex);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EndpointScheme {
    File,
    Http,
    Https,
    Smb,
    S3,
    Sftp,
}
impl EndpointScheme {
    pub const fn is_http(self) -> bool {
        matches!(self, Self::Http | Self::Https)
    }
}

/// Validated, normalized endpoint URI (no embedded passwords, fragments, or NULs).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct EndpointUri(Url);
impl EndpointUri {
    pub fn parse(input: &str) -> Result<Self> {
        let bad = |m: &str| TransferError::InvalidUri(m.to_owned());
        if input.is_empty() || input.contains('\0') {
            return Err(bad("URI must be non-empty without NUL bytes"));
        }
        let mut url = Url::parse(input).map_err(|e| bad(&format!("{input}: {e}")))?;
        let s = url.scheme();
        if s.parse::<EndpointScheme>().is_err() {
            return Err(TransferError::UnsupportedScheme(s.to_owned()));
        }
        if url.password().is_some() {
            return Err(bad("embedded passwords are forbidden"));
        }
        url.set_fragment(None);
        if url.scheme() == "file" {
            if !matches!(url.host_str(), None | Some("" | "localhost")) {
                return Err(bad("remote file:// hosts are forbidden"));
            }
            let dec = percent_decode_utf8(url.path()).map_err(|e| bad(&e))?;
            if !dec.starts_with('/') || dec.contains('\0') {
                return Err(bad("file:// path must be absolute without NUL"));
            }
        } else if url.host_str().is_none_or(str::is_empty) {
            return Err(bad(&format!("{}:// requires a host", url.scheme())));
        }
        let trimmed = url.path().trim_end_matches('/').to_owned();
        if trimmed.len() != url.path().len() {
            url.set_path(if trimmed.is_empty() { "/" } else { &trimmed });
        }
        Ok(Self(url))
    }
    pub fn scheme(&self) -> EndpointScheme {
        self.0.scheme().parse().expect("validated scheme")
    }
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
    pub fn file_path_str(&self) -> Result<String> {
        if self.scheme() != EndpointScheme::File {
            return Err(TransferError::InvalidUri(format!("not file://: {self}")));
        }
        percent_decode_utf8(self.0.path()).map_err(TransferError::InvalidUri)
    }
    pub fn join_key(&self, key: &RelPath) -> Result<String> {
        let mut url = self.0.clone();
        let bad = |()| TransferError::InvalidUri(format!("cannot join onto {self}"));
        let mut segs = url.path_segments_mut().map_err(bad)?;
        segs.pop_if_empty().extend(key.components());
        drop(segs);
        Ok(url.into())
    }
    pub fn http_origin(&self) -> Option<(EndpointScheme, String, u16)> {
        let sc = self.scheme();
        let host = sc.is_http().then(|| self.0.host_str())??;
        let port = self.0.port_or_known_default()?;
        Some((sc, host.to_ascii_lowercase(), port))
    }
    pub fn split_last_segment(&self) -> Result<(Self, RelPath)> {
        let it = self.0.path_segments().into_iter().flatten();
        let segs: Vec<&str> = it.filter(|s| !s.is_empty()).collect();
        let bad = || TransferError::InvalidUri(format!("no file segment: {self}"));
        let (last, parent) = segs.split_last().ok_or_else(bad)?;
        let leaf = percent_decode_utf8(last).map_err(TransferError::InvalidUri)?;
        validate_single_segment(&leaf)?;
        let mut url = self.0.clone();
        url.set_path(&format!("/{}", parent.join("/")));
        Ok((Self::parse(url.as_str())?, RelPath(leaf)))
    }
}
str_newtype!(EndpointUri, EndpointUri::parse, as_str);

/// Strictly percent-decode UTF-8, rejecting truncated/invalid escapes and bad UTF-8.
pub fn percent_decode_utf8(input: &str) -> std::result::Result<String, String> {
    let (bytes, mut out, mut i) = (input.as_bytes(), Vec::with_capacity(input.len()), 0);
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = input.get(i + 1..i + 3).filter(|s| s.is_ascii());
            let b = hex.and_then(|s| u8::from_str_radix(s, 16).ok());
            out.push(b.ok_or_else(|| format!("bad percent-encoding in '{input}'"))?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|e| format!("invalid UTF-8 in '{input}': {e}"))
}

pub(crate) fn has_drive_prefix(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

/// Reject empty, `.`, `..`, slashes, control/NUL chars, and Windows drive prefixes.
pub fn validate_single_segment(seg: &str) -> Result<()> {
    let bad = seg.is_empty() || matches!(seg, "." | "..") || seg.contains(['/', '\\']);
    if bad || seg.chars().any(char::is_control) || has_drive_prefix(seg) {
        let m = format!("unsafe segment '{seg}'");
        return Err(TransferError::PathTraversal(m));
    }
    Ok(())
}

/// Canonical, traversal-jailed forward-slash relative path.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct RelPath(String);
impl RelPath {
    pub fn parse(input: &str) -> Result<Self> {
        let bad = || TransferError::PathTraversal(format!("unsafe path '{input}'"));
        let ok = input.split('/').all(|s| validate_single_segment(s).is_ok());
        ok.then(|| Self(input.to_owned())).ok_or_else(bad)
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
    pub fn components(&self) -> impl Iterator<Item = &str> {
        self.0.split('/')
    }
    pub fn parent_dir(&self) -> &str {
        self.0.rsplit_once('/').map_or("", |(p, _)| p)
    }
    pub fn file_name(&self) -> &str {
        self.0.rsplit_once('/').map_or(&self.0, |(_, n)| n)
    }
    pub fn stem_and_ext(&self) -> (&str, &str) {
        let n = self.file_name();
        let ok = |(s, e): &(&str, &str)| !s.is_empty() && !e.is_empty();
        n.rsplit_once('.').filter(ok).unwrap_or((n, ""))
    }
    pub fn with_numeric_suffix(&self, n: u32) -> Result<Self> {
        let ((stem, ext), p) = (self.stem_and_ext(), self.parent_dir());
        let sep = if p.is_empty() { "" } else { "/" };
        let dot = if ext.is_empty() { "" } else { "." };
        Self::parse(&format!("{p}{sep}{stem}_{n}{dot}{ext}"))
    }
}
str_newtype!(RelPath, RelPath::parse, as_str);

pub type EntryFingerprint = (Option<u64>, Option<i64>, Option<String>);

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EntryMeta {
    #[serde(alias = "name")]
    pub key: String,
    #[serde(alias = "size")]
    pub size_bytes: Option<u64>,
    pub mtime_ns: Option<i64>,
    pub etag: Option<String>,
    pub blake3: Option<AssetId>,
}
impl EntryMeta {
    pub fn new(key: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            ..Default::default()
        }
    }
    pub fn fingerprint(&self) -> EntryFingerprint {
        (self.size_bytes, self.mtime_ns, self.etag.clone())
    }
    pub fn has_fingerprint(&self) -> bool {
        self.fingerprint() != (None, None, None) || self.blake3.is_some()
    }
}

pub fn parse_capture_date(s: &str) -> Option<NaiveDate> {
    let p = s.trim().get(..10)?;
    let d = NaiveDate::parse_from_str(p, "%Y:%m:%d");
    d.or_else(|_| NaiveDate::parse_from_str(p, "%Y-%m-%d")).ok()
}
pub fn date_from_unix_ns(ns: i64) -> NaiveDate {
    DateTime::from_timestamp_nanos(ns).date_naive()
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CaptureMeta {
    pub camera_make: Option<String>,
    pub camera_model: Option<String>,
    pub capture_time: Option<String>,
    pub date: Option<NaiveDate>,
}
impl CaptureMeta {
    pub fn camera_label(&self) -> Option<&str> {
        let it = [self.camera_model.as_deref(), self.camera_make.as_deref()];
        let mut it = it.into_iter().flatten().map(str::trim);
        it.find(|s| !s.is_empty())
    }
    pub fn resolved_date(&self) -> Option<NaiveDate> {
        let t = self.capture_time.as_deref();
        self.date.or_else(|| parse_capture_date(t?))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WatchEventKind {
    Created,
    Modified,
    Removed,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchEvent {
    pub source: EndpointUri,
    pub kind: WatchEventKind,
    pub entry: EntryMeta,
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CollisionPolicy {
    #[default]
    SkipIfSameHash,
    AutoSuffix,
    Overwrite,
    Fail,
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferMode {
    #[default]
    Copy,
    Move,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferStatus {
    Committed,
    Skipped,
    Failed,
}
impl TransferStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Committed => "committed",
            Self::Skipped => "skipped",
            Self::Failed => "failed",
        }
    }
    pub const fn is_done(self) -> bool {
        matches!(self, Self::Committed | Self::Skipped)
    }
}
serde_from_str!(EndpointScheme => "scheme", TransferStatus => "status");
serde_from_str!(CollisionPolicy => "collision");

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedDest {
    pub endpoint: EndpointUri,
    pub dest_key: RelPath,
    pub hash_pending: bool,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedTransfer {
    pub source_entry: EntryMeta,
    pub sequence: u64,
    pub destinations: Vec<PlannedDest>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    IgnoredByGlob,
    AlreadyCompleted,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedSkip {
    pub key: String,
    pub reason: SkipReason,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferPlan {
    pub source: EndpointUri,
    pub mode: TransferMode,
    pub items: Vec<PlannedTransfer>,
    pub skipped: Vec<PlannedSkip>,
    pub total_known_bytes: u64,
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferRecord {
    pub source_uri: EndpointUri,
    pub source: EntryMeta,
    #[serde(flatten)]
    pub outcome: DestTransferOutcome,
    pub blake3: Option<AssetId>,
    pub attempts: u32,
    pub updated_at_ns: i64,
}
impl TransferRecord {
    /// True only when done, `e` carries at least one fingerprint, and all match.
    pub fn is_completed_for(&self, e: &EntryMeta) -> bool {
        let h_ok = e.blake3.is_none_or(|h| self.blake3 == Some(h));
        let fp_ok = e.has_fingerprint() && self.source.fingerprint() == e.fingerprint();
        self.outcome.status.is_done() && h_ok && fp_ok
    }
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DestTransferOutcome {
    pub dest_uri: EndpointUri,
    pub dest_key: Option<RelPath>,
    pub status: TransferStatus,
    pub bytes_written: u64,
    pub retryable: bool,
    pub error: Option<String>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferMethod {
    Stream,
    Striped,
    KernelCopy,
    BufferedFallback,
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransportStats {
    pub slab_reuses: u64,
    pub peak_in_use_bytes: u64,
    pub total_allocated_bytes: u64,
    pub bytes_granted: u64,
    pub ops_granted: u64,
    pub rate_waits: u64,
    pub rate_wait_ns: u64,
    pub kernel_copies: u64,
    pub buffered_fallbacks: u64,
    pub striped_reads: u64,
    pub streamed_reads: u64,
}
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileTransferReport {
    pub source_key: String,
    pub bytes_read: u64,
    pub blake3: Option<AssetId>,
    pub source_removed: bool,
    pub ignored: bool,
    pub header_probed: bool,
    pub method: Option<TransferMethod>,
    pub destinations: Vec<DestTransferOutcome>,
    pub error: Option<String>,
}
impl FileTransferReport {
    pub fn is_ok(&self) -> bool {
        self.error.is_none() && self.destinations.iter().all(|d| d.status.is_done())
    }
}
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchTransferReport {
    pub files: Vec<FileTransferReport>,
    pub files_succeeded: usize,
    pub files_failed: usize,
    pub files_ignored: usize,
    pub total_bytes_read: u64,
    pub stats: TransportStats,
}
impl BatchTransferReport {
    pub fn from_files(files: Vec<FileTransferReport>) -> Self {
        let mut r = Self::default();
        for f in &files {
            match (f.ignored, f.is_ok()) {
                (true, _) => r.files_ignored += 1,
                (false, true) => r.files_succeeded += 1,
                (false, false) => r.files_failed += 1,
            }
            r.total_bytes_read = r.total_bytes_read.saturating_add(f.bytes_read);
            match f.method {
                Some(TransferMethod::Stream) => r.stats.streamed_reads += 1,
                Some(TransferMethod::Striped) => r.stats.striped_reads += 1,
                Some(TransferMethod::KernelCopy) => r.stats.kernel_copies += 1,
                Some(TransferMethod::BufferedFallback) => r.stats.buffered_fallbacks += 1,
                None => {}
            }
        }
        r.files = files;
        r
    }
}
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalSummary {
    pub seen_entries: u64,
    pub committed: u64,
    pub skipped: u64,
    pub failed: u64,
    pub retryable_failed: u64,
}
#[derive(Debug, Clone, PartialEq, Eq, Error, Serialize, Deserialize)]
#[serde(tag = "kind", content = "detail", rename_all = "snake_case")]
pub enum TransferError {
    #[error("invalid endpoint URI: {0}")]
    InvalidUri(String),
    #[error("unsupported endpoint scheme: {0}")]
    UnsupportedScheme(String),
    #[error("path traversal rejected: {0}")]
    PathTraversal(String),
    #[error("invalid path template: {0}")]
    InvalidTemplate(String),
    #[error("invalid configuration: {0}")]
    InvalidConfig(String),
    #[error("destination collision: {0}")]
    Collision(String),
    #[error("object not found: {0}")]
    NotFound(String),
    #[error("byte count mismatch: {0}")]
    SizeMismatch(String),
    #[error("blake3 digest mismatch: {0}")]
    DigestMismatch(String),
    #[error("remote endpoint does not support byte-range requests: {0}")]
    RangeUnsupported(String),
    #[error("remote ETag changed: {0}")]
    EtagChanged(String),
    #[error("HTTP {0}: {1}")]
    Http(u16, String),
    #[error("I/O error: {0}")]
    Io(String, bool),
    #[error("journal error: {0}")]
    Journal(String),
    #[error("watcher error: {0}")]
    Watcher(String),
    #[error("operation not supported: {0}")]
    Unsupported(String),
    #[error("transfer cancelled: {0}")]
    Cancelled(String),
}
impl TransferError {
    pub const fn is_retryable(&self) -> bool {
        match self {
            Self::Io(_, r) => *r,
            Self::Http(s, _) => *s == 408 || *s == 429 || *s >= 500,
            Self::SizeMismatch(_) | Self::EtagChanged(_) => true,
            _ => false,
        }
    }
}
