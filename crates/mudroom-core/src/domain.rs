use core::fmt;
use core::str::FromStr;

use chrono::{DateTime, Datelike, NaiveDate};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;
use url::Url;

/// Maximum sequential source concurrency (`1..=2`, avoiding seek thrash on SD/HDD).
pub const MAX_SEQUENTIAL_CONCURRENCY: usize = 2;
/// Maximum parallel source/destination concurrency (`1..=32`).
pub const MAX_PARALLEL_CONCURRENCY: usize = 32;
/// Default parallel concurrency for fast local storage.
pub const DEFAULT_PARALLEL_CONCURRENCY: usize = 8;
/// Default parallel concurrency for high-RTT remote endpoints.
pub const DEFAULT_REMOTE_CONCURRENCY: usize = 16;

/// Content-addressed 256-bit `blake3` digest identifying an immutable asset.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AssetId([u8; 32]);

impl AssetId {
    /// Construct an [`AssetId`] from raw 32-byte `blake3` digest bytes.
    #[inline]
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    /// Borrow the raw 32-byte digest.
    #[inline]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Parse a 64-character ASCII hexadecimal digest (case-insensitive).
    pub fn from_hex(hex: &str) -> Result<Self, TransferError> {
        let bytes = hex.as_bytes();
        if bytes.len() != 64 {
            return Err(TransferError::InvalidConfig(format!(
                "invalid blake3 hex length: expected 64, got {}",
                bytes.len()
            )));
        }
        let mut out = [0u8; 32];
        for (i, chunk) in bytes.as_chunks::<2>().0.iter().enumerate() {
            let hi = decode_hex_nibble(chunk[0]).ok_or_else(|| {
                TransferError::InvalidConfig(format!(
                    "invalid hex character in blake3 digest: {hex}"
                ))
            })?;
            let lo = decode_hex_nibble(chunk[1]).ok_or_else(|| {
                TransferError::InvalidConfig(format!(
                    "invalid hex character in blake3 digest: {hex}"
                ))
            })?;
            out[i] = (hi << 4) | lo;
        }
        Ok(Self(out))
    }

    /// Format the full 64-character lowercase hexadecimal digest.
    pub fn to_hex(&self) -> String {
        encode_hex(&self.0)
    }

    /// Format the leading 8 lowercase hexadecimal characters (`{blake3_8}`).
    pub fn short_hex_8(&self) -> String {
        encode_hex(&self.0[..4])
    }
}

fn decode_hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn encode_hex(bytes: &[u8]) -> String {
    const LUT: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(LUT[(b >> 4) as usize] as char);
        out.push(LUT[(b & 0x0f) as usize] as char);
    }
    out
}

impl fmt::Display for AssetId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_hex())
    }
}

impl fmt::Debug for AssetId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "AssetId({})", self.to_hex())
    }
}

impl FromStr for AssetId {
    type Err = TransferError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::from_hex(s)
    }
}

impl Serialize for AssetId {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.to_hex())
    }
}

impl<'de> Deserialize<'de> for AssetId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::from_hex(&s).map_err(serde::de::Error::custom)
    }
}

/// Supported and reserved endpoint URI schemes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EndpointScheme {
    /// Local or mounted filesystem (`file://`).
    File,
    /// Plain HTTP (`http://`).
    Http,
    /// TLS HTTP (`https://`).
    Https,
    /// Reserved seam for SMB/CIFS (`smb://`).
    Smb,
    /// Reserved seam for S3-compatible object storage (`s3://`).
    S3,
    /// Reserved seam for SFTP (`sftp://`).
    Sftp,
}

impl EndpointScheme {
    /// Canonical lowercase scheme token without `://`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Http => "http",
            Self::Https => "https",
            Self::Smb => "smb",
            Self::S3 => "s3",
            Self::Sftp => "sftp",
        }
    }

    /// Whether this scheme is `http` or `https`.
    pub const fn is_http(self) -> bool {
        matches!(self, Self::Http | Self::Https)
    }
}

impl fmt::Display for EndpointScheme {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for EndpointScheme {
    type Err = TransferError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_ascii_lowercase().as_str() {
            "file" => Ok(Self::File),
            "http" => Ok(Self::Http),
            "https" => Ok(Self::Https),
            "smb" => Ok(Self::Smb),
            "s3" => Ok(Self::S3),
            "sftp" => Ok(Self::Sftp),
            other => Err(TransferError::UnsupportedScheme(other.to_owned())),
        }
    }
}

/// Validated, canonicalized endpoint URI (`file://`, `http(s)://`, or reserved
/// `smb://`, `s3://`, `sftp://`).
///
/// Passwords embedded in URI userinfo are rejected to keep credentials out of
/// command lines, logs, and journal rows.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct EndpointUri {
    scheme: EndpointScheme,
    canonical: String,
}

impl EndpointUri {
    /// Parse and validate an endpoint URI string.
    pub fn parse(raw: &str) -> Result<Self, TransferError> {
        if raw.is_empty() || raw.contains('\0') {
            return Err(TransferError::InvalidUri(
                "endpoint URI must be non-empty and contain no NUL bytes".to_owned(),
            ));
        }
        let mut parsed =
            Url::parse(raw).map_err(|e| TransferError::InvalidUri(format!("{raw}: {e}")))?;
        let scheme = EndpointScheme::from_str(parsed.scheme())?;

        if parsed.password().is_some() {
            return Err(TransferError::InvalidUri(
                "embedded passwords in endpoint URIs are not permitted".to_owned(),
            ));
        }
        if parsed.fragment().is_some() {
            parsed.set_fragment(None);
        }

        match scheme {
            EndpointScheme::File => {
                if let Some(host) = parsed.host_str()
                    && !host.is_empty()
                    && !host.eq_ignore_ascii_case("localhost")
                {
                    return Err(TransferError::InvalidUri(format!(
                        "file:// URI must not specify remote host '{host}'"
                    )));
                }
                if parsed.host_str().is_some() {
                    let _ = parsed.set_host(None);
                }
                if parsed.path().is_empty() {
                    return Err(TransferError::InvalidUri(
                        "file:// URI must include an absolute path".to_owned(),
                    ));
                }
                let decoded = percent_decode_utf8(parsed.path())?;
                if decoded.contains('\0') {
                    return Err(TransferError::InvalidUri(
                        "file:// URI contains percent-encoded NUL byte".to_owned(),
                    ));
                }
            }
            EndpointScheme::Http
            | EndpointScheme::Https
            | EndpointScheme::Smb
            | EndpointScheme::S3
            | EndpointScheme::Sftp => {
                if parsed.host_str().is_none_or(str::is_empty) {
                    return Err(TransferError::InvalidUri(format!(
                        "{scheme}:// URI requires a host"
                    )));
                }
            }
        }

        // Normalize trailing slashes on non-root paths so journal keys and lock
        // ordering agree for `file:///a/b` and `file:///a/b/`.
        let path = parsed.path().to_owned();
        if path.len() > 1 && path.ends_with('/') {
            let trimmed = path.trim_end_matches('/');
            let next = if trimmed.is_empty() { "/" } else { trimmed };
            parsed.set_path(next);
        }

        Ok(Self {
            scheme,
            canonical: parsed.into(),
        })
    }

    /// Endpoint scheme.
    #[inline]
    pub const fn scheme(&self) -> EndpointScheme {
        self.scheme
    }

    /// Canonical URI string (safe for journal keys and lock ordering).
    #[inline]
    pub fn as_str(&self) -> &str {
        &self.canonical
    }

    /// Percent-decoded path portion for `file://` URIs (pure, `wasm32`-safe).
    pub fn file_path_str(&self) -> Result<String, TransferError> {
        if self.scheme != EndpointScheme::File {
            return Err(TransferError::InvalidUri(format!(
                "expected file:// URI, got {}",
                self.scheme
            )));
        }
        let parsed = Url::parse(&self.canonical)
            .map_err(|e| TransferError::InvalidUri(format!("{}: {e}", self.canonical)))?;
        percent_decode_utf8(parsed.path())
    }

    /// Join a validated relative key onto this URI, percent-encoding each segment.
    pub fn join_key(&self, key: &RelPath) -> Result<String, TransferError> {
        let mut parsed = Url::parse(&self.canonical)
            .map_err(|e| TransferError::InvalidUri(format!("{}: {e}", self.canonical)))?;
        {
            let mut segs = parsed.path_segments_mut().map_err(|()| {
                TransferError::InvalidUri(format!("URI cannot be a base: {}", self.canonical))
            })?;
            segs.pop_if_empty();
            for part in key.as_str().split('/') {
                segs.push(part);
            }
        }
        Ok(parsed.into())
    }

    /// Canonical `(scheme, host, port)` origin for `http://` and `https://` URIs.
    pub fn http_origin(&self) -> Option<(EndpointScheme, String, u16)> {
        if !self.scheme.is_http() {
            return None;
        }
        let parsed = Url::parse(&self.canonical).ok()?;
        let host = parsed.host_str()?.to_ascii_lowercase();
        let port = parsed.port_or_known_default()?;
        Some((self.scheme, host, port))
    }

    /// Split a full object URI into `(parent_endpoint_uri, file_key)`,
    /// percent-decoding the final segment and preserving any query string.
    pub fn split_last_segment(&self) -> Result<(Self, RelPath), TransferError> {
        let mut parsed = Url::parse(&self.canonical)
            .map_err(|e| TransferError::InvalidUri(format!("{}: {e}", self.canonical)))?;
        let raw_last = parsed
            .path_segments()
            .and_then(|mut it| it.next_back())
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                TransferError::InvalidUri(format!(
                    "URI '{}' has no trailing object segment",
                    self.canonical
                ))
            })?
            .to_owned();
        let decoded = percent_decode_utf8(&raw_last)?;
        validate_single_segment(&decoded, &raw_last)?;
        let key = RelPath::parse(&decoded)?;
        {
            let mut segs = parsed.path_segments_mut().map_err(|()| {
                TransferError::InvalidUri(format!("URI cannot be a base: {}", self.canonical))
            })?;
            segs.pop();
        }
        let base = Self::parse(parsed.as_str())?;
        Ok((base, key))
    }
}

/// Strictly percent-decode a URI path/segment into UTF-8 (pure, `wasm32`-safe).
pub fn percent_decode_utf8(input: &str) -> Result<String, TransferError> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(TransferError::InvalidUri(format!(
                    "truncated percent-encoding in '{input}'"
                )));
            }
            let hi = decode_hex_nibble(bytes[i + 1]).ok_or_else(|| {
                TransferError::InvalidUri(format!("invalid percent-encoding in '{input}'"))
            })?;
            let lo = decode_hex_nibble(bytes[i + 2]).ok_or_else(|| {
                TransferError::InvalidUri(format!("invalid percent-encoding in '{input}'"))
            })?;
            out.push((hi << 4) | lo);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out)
        .map_err(|e| TransferError::InvalidUri(format!("non-UTF-8 URI path: {e}")))
}

impl fmt::Display for EndpointUri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.canonical)
    }
}

impl fmt::Debug for EndpointUri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "EndpointUri({})", self.canonical)
    }
}

impl FromStr for EndpointUri {
    type Err = TransferError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl Serialize for EndpointUri {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.canonical)
    }
}

impl<'de> Deserialize<'de> for EndpointUri {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::parse(&s).map_err(serde::de::Error::custom)
    }
}

/// Returns `true` when `s` begins with a Windows drive prefix such as `C:`.
pub(crate) fn has_drive_prefix(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

/// Validate a single path component (no separators, NULs, controls, `.`, `..`, or drive prefix).
pub(crate) fn validate_single_segment(seg: &str, context: &str) -> Result<(), TransferError> {
    if seg.is_empty() {
        return Err(TransferError::PathTraversal {
            input: context.to_owned(),
            reason: "empty path segment".to_owned(),
        });
    }
    if seg.contains('\0') {
        return Err(TransferError::PathTraversal {
            input: context.replace('\0', "\\0"),
            reason: "contains NUL byte".to_owned(),
        });
    }
    if seg.chars().any(|c| c.is_ascii_control()) {
        return Err(TransferError::PathTraversal {
            input: context.to_owned(),
            reason: "contains ASCII control character".to_owned(),
        });
    }
    if seg.contains('/') || seg.contains('\\') {
        return Err(TransferError::PathTraversal {
            input: context.to_owned(),
            reason: "contains path separator".to_owned(),
        });
    }
    if seg == ".." || seg == "." {
        return Err(TransferError::PathTraversal {
            input: context.to_owned(),
            reason: format!("disallowed relative segment '{seg}'"),
        });
    }
    if has_drive_prefix(seg) {
        return Err(TransferError::PathTraversal {
            input: context.to_owned(),
            reason: "contains Windows drive prefix".to_owned(),
        });
    }
    Ok(())
}

/// Strictly jailed, canonical relative POSIX path.
///
/// Guarantees at construction time:
/// - non-empty, no leading or trailing `/`
/// - no NUL bytes or ASCII control characters
/// - no backslashes (`\`), UNC prefixes (`//`, `\\`), or Windows drive prefixes (`C:`)
/// - no empty (`a//b`), `.`, or `..` segments
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RelPath(String);

impl RelPath {
    /// Parse and enforce the strict traversal jail on `raw`.
    pub fn parse(raw: &str) -> Result<Self, TransferError> {
        if raw.is_empty() {
            return Err(TransferError::PathTraversal {
                input: String::new(),
                reason: "path is empty".to_owned(),
            });
        }
        if raw.contains('\0') {
            return Err(TransferError::PathTraversal {
                input: raw.replace('\0', "\\0"),
                reason: "contains NUL byte".to_owned(),
            });
        }
        if raw.starts_with("//") || raw.starts_with("\\\\") {
            return Err(TransferError::PathTraversal {
                input: raw.to_owned(),
                reason: "UNC or double-slash prefix is forbidden".to_owned(),
            });
        }
        if raw.starts_with('/') {
            return Err(TransferError::PathTraversal {
                input: raw.to_owned(),
                reason: "absolute path is forbidden".to_owned(),
            });
        }
        if raw.contains('\\') {
            return Err(TransferError::PathTraversal {
                input: raw.to_owned(),
                reason: "backslash separator is forbidden".to_owned(),
            });
        }
        if raw.ends_with('/') {
            return Err(TransferError::PathTraversal {
                input: raw.to_owned(),
                reason: "trailing slash is forbidden".to_owned(),
            });
        }
        if has_drive_prefix(raw) {
            return Err(TransferError::PathTraversal {
                input: raw.to_owned(),
                reason: "Windows drive prefix is forbidden".to_owned(),
            });
        }
        for seg in raw.split('/') {
            validate_single_segment(seg, raw)?;
        }
        Ok(Self(raw.to_owned()))
    }

    /// Borrow the canonical POSIX-separated relative path string.
    #[inline]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Parent directory relative path, or `""` when the entry is at root.
    pub fn parent_dir(&self) -> &str {
        match self.0.rsplit_once('/') {
            Some((dir, _)) => dir,
            None => "",
        }
    }

    /// Final path component (file name).
    pub fn file_name(&self) -> &str {
        match self.0.rsplit_once('/') {
            Some((_, name)) => name,
            None => &self.0,
        }
    }

    /// Split [`Self::file_name`] into `(stem, ext)` without the leading dot.
    ///
    /// Leading-dot dotfiles without another dot (e.g. `.gitignore`) return
    /// `(".gitignore", "")`.
    pub fn stem_and_ext(&self) -> (&str, &str) {
        let name = self.file_name();
        match name.rsplit_once('.') {
            Some(("", _)) | None => (name, ""),
            Some((stem, ext)) => (stem, ext),
        }
    }

    /// Iterate over canonical path components.
    pub fn components(&self) -> impl Iterator<Item = &str> {
        self.0.split('/')
    }

    /// Produce a deterministic suffixed sibling path (`stem_{n}.ext` or `stem_{n}`).
    pub fn with_numeric_suffix(&self, n: u32) -> Result<Self, TransferError> {
        let dir = self.parent_dir();
        let (stem, ext) = self.stem_and_ext();
        let file = if ext.is_empty() {
            format!("{stem}_{n}")
        } else {
            format!("{stem}_{n}.{ext}")
        };
        let candidate = if dir.is_empty() {
            file
        } else {
            format!("{dir}/{file}")
        };
        Self::parse(&candidate)
    }
}

impl fmt::Display for RelPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for RelPath {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RelPath({:?})", self.0)
    }
}

impl FromStr for RelPath {
    type Err = TransferError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl Serialize for RelPath {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for RelPath {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::parse(&s).map_err(serde::de::Error::custom)
    }
}

/// Stability/change fingerprint used by the watcher quiescence gate and `seen` cursor.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct EntryFingerprint {
    pub size_bytes: Option<u64>,
    pub mtime_ns: Option<i64>,
    pub etag: Option<String>,
}

/// Metadata describing a single source or destination object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntryMeta {
    /// Relative object key (validated through [`RelPath::parse`] at transform/I/O boundaries).
    pub key: String,
    /// Byte length when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_bytes: Option<u64>,
    /// Modification timestamp in Unix nanoseconds when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtime_ns: Option<i64>,
    /// Remote HTTP/object-store `ETag` when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    /// Verified `blake3` digest when already known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blake3: Option<AssetId>,
}

impl EntryMeta {
    /// Construct an [`EntryMeta`] with only a key populated.
    pub fn new(key: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            size_bytes: None,
            mtime_ns: None,
            etag: None,
            blake3: None,
        }
    }

    /// Extract the `(size_bytes, mtime_ns, etag)` stability fingerprint.
    pub fn fingerprint(&self) -> EntryFingerprint {
        EntryFingerprint {
            size_bytes: self.size_bytes,
            mtime_ns: self.mtime_ns,
            etag: self.etag.clone(),
        }
    }

    /// Validate `self.key` as a strictly jailed [`RelPath`].
    pub fn validated_key(&self) -> Result<RelPath, TransferError> {
        RelPath::parse(&self.key)
    }
}

/// Validated calendar date (`YYYY-MM-DD`) used by path templates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct CaptureDate {
    pub year: u16,
    pub month: u8,
    pub day: u8,
}

impl CaptureDate {
    /// Default fallback date (`1970-01-01`).
    pub const EPOCH: Self = Self {
        year: 1970,
        month: 1,
        day: 1,
    };

    /// Construct a validated Gregorian calendar date.
    pub fn new(year: u16, month: u8, day: u8) -> Option<Self> {
        NaiveDate::from_ymd_opt(i32::from(year), u32::from(month), u32::from(day))?;
        Some(Self { year, month, day })
    }

    /// Parse the leading date of an EXIF (`YYYY:MM:DD ...`) or ISO-8601
    /// (`YYYY-MM-DD...`) timestamp string.
    pub fn parse_exif_or_iso(raw: &str) -> Option<Self> {
        let s = raw.trim();
        let b = s.as_bytes();
        if b.len() < 10 {
            return None;
        }
        let sep1 = b[4];
        let sep2 = b[7];
        if !matches!((sep1, sep2), (b':', b':') | (b'-', b'-')) {
            return None;
        }
        let year = s.get(0..4)?.parse::<u16>().ok()?;
        let month = s.get(5..7)?.parse::<u8>().ok()?;
        let day = s.get(8..10)?.parse::<u8>().ok()?;
        Self::new(year, month, day)
    }

    /// Convert a Unix timestamp in nanoseconds to a UTC [`CaptureDate`].
    pub fn from_unix_ns(mtime_ns: i64) -> Option<Self> {
        let secs = mtime_ns.div_euclid(1_000_000_000);
        let nsecs = mtime_ns.rem_euclid(1_000_000_000) as u32;
        let dt = DateTime::from_timestamp(secs, nsecs)?;
        let year = u16::try_from(dt.year()).ok()?;
        Self::new(year, dt.month() as u8, dt.day() as u8)
    }
}

/// Optional capture metadata probed from an image header (EXIF/container).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CaptureMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera_make: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub camera_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lens_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub serial_number: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_time: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub date: Option<CaptureDate>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orientation: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub iso: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focal_length_mm: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aperture_f_number: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exposure_time: Option<String>,
}

impl CaptureMeta {
    /// Preferred camera label (`camera_model`, falling back to `camera_make`).
    pub fn camera_label(&self) -> Option<&str> {
        self.camera_model
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or_else(|| self.camera_make.as_deref().filter(|s| !s.trim().is_empty()))
    }

    /// Resolve a capture date from `self.date`, `self.capture_time`, or `mtime_ns`.
    pub fn resolve_date(&self, mtime_ns: Option<i64>) -> Option<CaptureDate> {
        self.date
            .or_else(|| {
                self.capture_time
                    .as_deref()
                    .and_then(CaptureDate::parse_exif_or_iso)
            })
            .or_else(|| mtime_ns.and_then(CaptureDate::from_unix_ns))
    }
}

/// Kind of change emitted by a unified watcher after quiescence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WatchEventKind {
    Created,
    Modified,
    Removed,
}

/// Event emitted by a local or remote watcher.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchEvent {
    pub source: EndpointUri,
    pub kind: WatchEventKind,
    pub entry: EntryMeta,
}

/// Endpoint concurrency hint guiding the adaptive read/write pools.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConcurrencyHint {
    /// Low-concurrency sequential access (clamped to `1..=2`, e.g. SD cards, HDDs).
    Sequential(u8),
    /// Parallel access (clamped to `1..=32`, e.g. NVMe, HTTP/S3/SMB).
    Parallel(usize),
}

impl ConcurrencyHint {
    /// Default sequential hint (`1`).
    pub const fn default_sequential() -> Self {
        Self::Sequential(1)
    }

    /// Default parallel hint for fast local storage (`8`).
    pub const fn default_parallel() -> Self {
        Self::Parallel(DEFAULT_PARALLEL_CONCURRENCY)
    }

    /// Default parallel hint for remote network endpoints (`16`).
    pub const fn default_remote() -> Self {
        Self::Parallel(DEFAULT_REMOTE_CONCURRENCY)
    }

    /// Effective clamped concurrency limit (`1..=2` for sequential, `1..=32` for parallel).
    pub const fn effective_limit(self) -> usize {
        match self {
            Self::Sequential(n) => {
                let v = n as usize;
                if v == 0 {
                    1
                } else if v > MAX_SEQUENTIAL_CONCURRENCY {
                    MAX_SEQUENTIAL_CONCURRENCY
                } else {
                    v
                }
            }
            Self::Parallel(n) => {
                if n == 0 {
                    1
                } else if n > MAX_PARALLEL_CONCURRENCY {
                    MAX_PARALLEL_CONCURRENCY
                } else {
                    n
                }
            }
        }
    }

    /// Returns `true` when the endpoint prefers parallel (`> 1`) access.
    pub const fn is_parallel(self) -> bool {
        matches!(self, Self::Parallel(n) if n > 1)
    }
}

/// Destination collision handling policy.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CollisionPolicy {
    /// Skip writing if the existing target has the exact same `blake3` digest;
    /// otherwise fail with [`TransferError::Collision`].
    #[default]
    SkipIfSameHash,
    /// Append a deterministic numeric suffix (`_1`, `_2`, ...) until unused.
    AutoSuffix,
    /// Atomically replace the existing target.
    Overwrite,
    /// Fail whenever the destination key already exists.
    Fail,
}

/// Scheduling priority lane for transport requests.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum TransferPriority {
    /// Interactive single-file transfer or random-access preview/tile read.
    Foreground,
    /// Background bulk batch transfer.
    #[default]
    Bulk,
}

/// Whether source objects remain after all destinations commit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferMode {
    #[default]
    Copy,
    /// Delete the source object only after every destination commits or skips cleanly.
    Move,
}

/// Durable per-destination transfer lifecycle status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferStatus {
    Pending,
    InProgress,
    Committed,
    Skipped,
    Failed,
}

impl TransferStatus {
    /// Canonical lowercase database/wire representation.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "in_progress",
            Self::Committed => "committed",
            Self::Skipped => "skipped",
            Self::Failed => "failed",
        }
    }
}

impl fmt::Display for TransferStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for TransferStatus {
    type Err = TransferError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "pending" => Ok(Self::Pending),
            "in_progress" => Ok(Self::InProgress),
            "committed" => Ok(Self::Committed),
            "skipped" => Ok(Self::Skipped),
            "failed" => Ok(Self::Failed),
            other => Err(TransferError::Journal(format!(
                "unknown transfer status '{other}'"
            ))),
        }
    }
}

/// One planned destination target inside a [`PlannedTransfer`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedDest {
    pub endpoint: EndpointUri,
    pub dest_key: RelPath,
    pub already_committed: bool,
}

/// One planned source-to-many transfer item (previewable via `--dry-run`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedTransfer {
    pub source_entry: EntryMeta,
    pub sequence: u64,
    pub destinations: Vec<PlannedDest>,
    /// `true` when the template uses `{blake3_8}` and the source digest is not
    /// yet known (a placeholder `00000000` is shown until streaming completes).
    pub hash_pending: bool,
    /// Optional index of the matching route rule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matched_route: Option<usize>,
}

/// Reason an entry was omitted from execution in a [`TransferPlan`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    IgnoredByGlob,
    AlreadyCommitted,
}

/// Entry skipped during planning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedSkip {
    pub key: String,
    pub reason: SkipReason,
}

/// Deterministic, dry-run-previewable transfer plan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferPlan {
    pub source: EndpointUri,
    pub mode: TransferMode,
    pub items: Vec<PlannedTransfer>,
    pub skipped: Vec<PlannedSkip>,
    pub total_known_bytes: u64,
}

/// Current execution phase reported in [`TransferProgress`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferPhase {
    Queued,
    Probing,
    Streaming,
    Committing,
    Completed,
    Failed,
}

/// Structured progress snapshot emitted during transfers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferProgress {
    pub source_key: String,
    pub phase: TransferPhase,
    pub priority: TransferPriority,
    pub bytes_transferred: u64,
    pub total_bytes: Option<u64>,
    pub destinations_done: usize,
    pub destinations_total: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blake3: Option<AssetId>,
}

/// Durable watcher `seen` cursor row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeenEntry {
    pub source_uri: EndpointUri,
    pub key: String,
    pub size_bytes: Option<u64>,
    pub mtime_ns: Option<i64>,
    pub etag: Option<String>,
    pub blake3: Option<AssetId>,
    pub updated_at_ns: i64,
}

impl SeenEntry {
    /// Returns `true` when `entry` matches this recorded stability fingerprint.
    pub fn matches_entry(&self, entry: &EntryMeta) -> bool {
        self.size_bytes == entry.size_bytes
            && self.mtime_ns == entry.mtime_ns
            && self.etag == entry.etag
    }
}

/// Durable per-`(source, key, dest)` transfer checkpoint record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TransferRecord {
    pub source_uri: EndpointUri,
    pub source_key: String,
    pub dest_uri: EndpointUri,
    pub dest_key: String,
    pub source_size_bytes: Option<u64>,
    pub source_mtime_ns: Option<i64>,
    pub source_etag: Option<String>,
    pub status: TransferStatus,
    pub bytes_written: u64,
    pub blake3: Option<AssetId>,
    pub attempts: u32,
    pub retryable: bool,
    pub last_error: Option<String>,
    pub updated_at_ns: i64,
}

impl TransferRecord {
    /// Returns `true` when this record completed for the exact same non-empty
    /// source fingerprint.
    ///
    /// Requires at least one of `size_bytes`, `mtime_ns`, `etag`, or `blake3`
    /// to be present on `entry` so un-fingerprinted (e.g. chunked HTTP) entries
    /// are never blindly skipped on resume.
    pub fn is_completed_for(&self, entry: &EntryMeta) -> bool {
        if !matches!(
            self.status,
            TransferStatus::Committed | TransferStatus::Skipped
        ) {
            return false;
        }
        let has_fingerprint = entry.size_bytes.is_some()
            || entry.mtime_ns.is_some()
            || entry.etag.is_some()
            || entry.blake3.is_some();
        if !has_fingerprint {
            return false;
        }
        if let Some(expected_hash) = entry.blake3
            && self.blake3 != Some(expected_hash)
        {
            return false;
        }
        self.source_size_bytes == entry.size_bytes
            && self.source_mtime_ns == entry.mtime_ns
            && self.source_etag == entry.etag
    }
}

/// Outcome for a single destination during a file transfer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DestTransferOutcome {
    pub dest_uri: EndpointUri,
    pub dest_key: Option<RelPath>,
    pub status: TransferStatus,
    pub bytes_written: u64,
    pub retryable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Outcome for a single source file transferred to `1..=N` destinations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileTransferReport {
    pub source_key: String,
    pub bytes_read: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blake3: Option<AssetId>,
    pub source_removed: bool,
    pub ignored: bool,
    pub destinations: Vec<DestTransferOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl FileTransferReport {
    /// Returns `true` when the file had no top-level error and every destination
    /// committed or skipped cleanly.
    pub fn is_ok(&self) -> bool {
        self.error.is_none()
            && self.destinations.iter().all(|d| {
                matches!(
                    d.status,
                    TransferStatus::Committed | TransferStatus::Skipped
                )
            })
    }
}

/// Aggregate outcome for a batch transfer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchTransferReport {
    pub files: Vec<FileTransferReport>,
    pub files_succeeded: usize,
    pub files_failed: usize,
    pub files_ignored: usize,
    pub total_bytes_read: u64,
}

impl BatchTransferReport {
    /// Build summary counters from individual file reports.
    pub fn from_files(files: Vec<FileTransferReport>) -> Self {
        let mut files_succeeded = 0usize;
        let mut files_failed = 0usize;
        let mut files_ignored = 0usize;
        let mut total_bytes_read = 0u64;
        for f in &files {
            total_bytes_read = total_bytes_read.saturating_add(f.bytes_read);
            if f.ignored {
                files_ignored += 1;
            } else if f.is_ok() {
                files_succeeded += 1;
            } else {
                files_failed += 1;
            }
        }
        Self {
            files,
            files_succeeded,
            files_failed,
            files_ignored,
            total_bytes_read,
        }
    }
}

/// Aggregate counts returned by transport journal status queries.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalSummary {
    pub seen_entries: u64,
    pub pending: u64,
    pub in_progress: u64,
    pub committed: u64,
    pub skipped: u64,
    pub failed: u64,
    pub retryable_failed: u64,
}

/// Canonical error type shared across Mudroom domain and transport layers.
#[derive(Debug, Clone, PartialEq, Eq, Error, Serialize, Deserialize)]
#[serde(tag = "kind", content = "detail", rename_all = "snake_case")]
pub enum TransferError {
    #[error("invalid endpoint URI: {0}")]
    InvalidUri(String),

    #[error("unsupported endpoint scheme: {0}")]
    UnsupportedScheme(String),

    #[error("path traversal rejected for '{input}': {reason}")]
    PathTraversal { input: String, reason: String },

    #[error("invalid path template: {0}")]
    InvalidTemplate(String),

    #[error("invalid configuration: {0}")]
    InvalidConfig(String),

    #[error("destination collision at '{dest_key}' (policy: {policy:?})")]
    Collision {
        dest_key: String,
        policy: CollisionPolicy,
    },

    #[error("object not found: {0}")]
    NotFound(String),

    #[error("byte count mismatch for '{key}': expected {expected}, got {actual}")]
    SizeMismatch {
        key: String,
        expected: u64,
        actual: u64,
    },

    #[error("blake3 digest mismatch for '{key}': expected {expected}, got {actual}")]
    DigestMismatch {
        key: String,
        expected: AssetId,
        actual: AssetId,
    },

    #[error("remote endpoint does not support byte-range requests: {0}")]
    RangeUnsupported(String),

    #[error("remote ETag changed for '{key}': expected {expected}, got {actual}")]
    EtagChanged {
        key: String,
        expected: String,
        actual: String,
    },

    #[error("HTTP error {status} for '{url}': {message}")]
    Http {
        status: u16,
        url: String,
        message: String,
    },

    #[error("I/O error ({context}): {message}")]
    Io {
        context: String,
        message: String,
        retryable: bool,
    },

    #[error("journal error: {0}")]
    Journal(String),

    #[error("watcher error: {0}")]
    Watcher(String),

    #[error("operation cancelled or engine shut down: {0}")]
    Cancelled(String),

    #[error("operation not supported: {0}")]
    Unsupported(String),
}

impl TransferError {
    /// Whether retrying this failure without changing configuration or inputs is safe/meaningful.
    pub const fn is_retryable(&self) -> bool {
        match self {
            Self::Io { retryable, .. } => *retryable,
            Self::Http { status, .. } => *status == 408 || *status == 429 || *status >= 500,
            Self::SizeMismatch { .. } | Self::EtagChanged { .. } => true,
            Self::InvalidUri(_)
            | Self::UnsupportedScheme(_)
            | Self::PathTraversal { .. }
            | Self::InvalidTemplate(_)
            | Self::InvalidConfig(_)
            | Self::Collision { .. }
            | Self::NotFound(_)
            | Self::DigestMismatch { .. }
            | Self::RangeUnsupported(_)
            | Self::Journal(_)
            | Self::Watcher(_)
            | Self::Cancelled(_)
            | Self::Unsupported(_) => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asset_id_round_trip() {
        let mut bytes = [0u8; 32];
        for (i, b) in bytes.iter_mut().enumerate() {
            *b = i as u8;
        }
        let id = AssetId::from_bytes(bytes);
        let hex = id.to_hex();
        assert_eq!(hex.len(), 64);
        assert_eq!(id.short_hex_8(), "00010203");
        assert_eq!(AssetId::from_hex(&hex.to_ascii_uppercase()).unwrap(), id);
        assert!(AssetId::from_hex("deadbeef").is_err());
        assert!(AssetId::from_hex(&"z".repeat(64)).is_err());
    }

    #[test]
    fn endpoint_uri_validation_and_normalization() {
        let a = EndpointUri::parse("file:///tmp/photos/").unwrap();
        let b = EndpointUri::parse("file:///tmp/photos").unwrap();
        assert_eq!(a, b);
        assert_eq!(a.file_path_str().unwrap(), "/tmp/photos");

        let http = EndpointUri::parse("https://example.com/bucket/").unwrap();
        let key = RelPath::parse("2026/my photo.jpg").unwrap();
        assert_eq!(
            http.join_key(&key).unwrap(),
            "https://example.com/bucket/2026/my%20photo.jpg"
        );
        let full =
            EndpointUri::parse("https://example.com/bucket/2026/my%20photo.jpg?v=1").unwrap();
        let (base, leaf) = full.split_last_segment().unwrap();
        assert_eq!(base.as_str(), "https://example.com/bucket/2026?v=1");
        assert_eq!(leaf.as_str(), "my photo.jpg");
        assert_eq!(base.join_key(&leaf).unwrap(), full.as_str());
        assert_eq!(
            full.http_origin(),
            Some((EndpointScheme::Https, "example.com".to_owned(), 443))
        );
        assert_eq!(a.http_origin(), None);
        assert!(
            EndpointUri::parse("https://example.com/bucket/a%2Fb.jpg")
                .unwrap()
                .split_last_segment()
                .is_err()
        );

        assert!(EndpointUri::parse("https://user:secret@example.com/x").is_err());
        assert!(EndpointUri::parse("file://evil.host/share").is_err());
        assert!(EndpointUri::parse("file:///tmp/%00bad").is_err());
        assert!(EndpointUri::parse("ftp://example.com/x").is_err());
        assert_eq!(
            EndpointUri::parse("s3://my-bucket/prefix")
                .unwrap()
                .scheme(),
            EndpointScheme::S3
        );
    }

    #[test]
    fn rel_path_jail_rejects_escapes() {
        for bad in [
            "",
            ".",
            "..",
            "../etc/passwd",
            "a/../../etc/passwd",
            "a/./b",
            "a//b",
            "/abs/path",
            "//server/share",
            "\\\\server\\share",
            "a\\b",
            "..\\etc\\passwd",
            "C:foo",
            "C:/Windows/System32",
            "dir/C:foo",
            "foo\0bar",
            "foo\nbar",
            "trailing/",
        ] {
            assert!(
                RelPath::parse(bad).is_err(),
                "expected rejection for {bad:?}"
            );
        }

        let ok = RelPath::parse("DCIM/100RICOH/R0001234.DNG").unwrap();
        assert_eq!(ok.parent_dir(), "DCIM/100RICOH");
        assert_eq!(ok.file_name(), "R0001234.DNG");
        assert_eq!(ok.stem_and_ext(), ("R0001234", "DNG"));
        assert_eq!(
            ok.with_numeric_suffix(2).unwrap().as_str(),
            "DCIM/100RICOH/R0001234_2.DNG"
        );

        let dot = RelPath::parse(".hidden").unwrap();
        assert_eq!(dot.stem_and_ext(), (".hidden", ""));
        assert_eq!(dot.with_numeric_suffix(1).unwrap().as_str(), ".hidden_1");
    }

    #[test]
    fn capture_date_parsing() {
        assert_eq!(
            CaptureDate::parse_exif_or_iso("2026:12:29 15:30:00"),
            CaptureDate::new(2026, 12, 29)
        );
        assert_eq!(
            CaptureDate::parse_exif_or_iso("2026-02-28T10:00:00Z"),
            CaptureDate::new(2026, 2, 28)
        );
        assert_eq!(CaptureDate::parse_exif_or_iso("2026-02-30"), None);
        assert_eq!(CaptureDate::from_unix_ns(0), Some(CaptureDate::EPOCH));
    }

    #[test]
    fn concurrency_hint_clamping() {
        assert_eq!(ConcurrencyHint::Sequential(0).effective_limit(), 1);
        assert_eq!(ConcurrencyHint::Sequential(2).effective_limit(), 2);
        assert_eq!(ConcurrencyHint::Sequential(9).effective_limit(), 2);
        assert_eq!(ConcurrencyHint::Parallel(0).effective_limit(), 1);
        assert_eq!(ConcurrencyHint::Parallel(16).effective_limit(), 16);
        assert_eq!(ConcurrencyHint::Parallel(128).effective_limit(), 32);
    }

    #[test]
    fn transfer_record_is_completed_for_requires_fingerprint_and_checks_blake3() {
        let h1 = AssetId::from_bytes([1; 32]);
        let h2 = AssetId::from_bytes([2; 32]);
        let mut rec = TransferRecord {
            source_uri: EndpointUri::parse("https://example.com/src").unwrap(),
            source_key: "a.jpg".to_owned(),
            dest_uri: EndpointUri::parse("file:///dst").unwrap(),
            dest_key: "a.jpg".to_owned(),
            source_size_bytes: None,
            source_mtime_ns: None,
            source_etag: None,
            status: TransferStatus::Committed,
            bytes_written: 10,
            blake3: Some(h1),
            attempts: 1,
            retryable: false,
            last_error: None,
            updated_at_ns: 0,
        };

        // All-None fingerprint must never match.
        let mut entry = EntryMeta::new("a.jpg");
        assert!(!rec.is_completed_for(&entry));

        // Matching blake3-only matches; differing blake3 does not.
        entry.blake3 = Some(h1);
        assert!(rec.is_completed_for(&entry));
        entry.blake3 = Some(h2);
        assert!(!rec.is_completed_for(&entry));

        // Even when size/etag match, a differing entry.blake3 invalidates completion.
        rec.source_size_bytes = Some(10);
        rec.source_etag = Some("\"v1\"".to_owned());
        entry.size_bytes = Some(10);
        entry.etag = Some("\"v1\"".to_owned());
        assert!(!rec.is_completed_for(&entry));
        entry.blake3 = None;
        assert!(rec.is_completed_for(&entry));
    }
}
