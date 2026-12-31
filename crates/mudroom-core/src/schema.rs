use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize};

use crate::domain::serde_from_str;
use crate::{
    EndpointUri, LocationId, PathTransform, PathTransformConfig, Result, TransferError,
    normalize_location_uri_prefix, uri_has_inline_password,
};

pub const SCHEMA_VERSION: u32 = 1;
pub const MAX_DEFAULT_THREADS: usize = 16;
pub const MAX_IN_FLIGHT_CHUNKS: usize = 16;
pub const MAX_HEADER_PROBE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_CHUNK_BYTES: usize = 64 * 1024 * 1024;
pub const DEFAULT_CLOUD_PART_BYTES: usize = 8 * 1024 * 1024;
/// Google Drive resumable upload chunk granularity (256 KiB).
pub const GDRIVE_CHUNK_ALIGN: usize = 256 * 1024;
pub const DEFAULT_BOX_CHUNK_THRESHOLD_BYTES: usize = 20 * 1024 * 1024;
pub const DEFAULT_ONEDRIVE_CHUNK_THRESHOLD_BYTES: usize = 4 * 1024 * 1024;
/// Default OneDrive upload-session fragment size (5 MiB = 16 * 320 KiB, matching Graph alignment).
pub const DEFAULT_ONEDRIVE_CHUNK_BYTES: usize = 5 * 1024 * 1024;
pub const MAX_ONEDRIVE_CHUNK_BYTES: usize = 60 * 1024 * 1024;
pub const MAX_CLOUD_RETRIES: u32 = 10;
pub const MAX_CONCURRENCY: usize = 32;
pub const BYTES_PER_MB: u64 = 1_000_000;

fn bad_cfg(m: impl Into<String>) -> TransferError {
    TransferError::InvalidConfig(m.into())
}

/// Parse a strict positive byte size (`K/M/G/T` & `KiB..TiB` binary, `KB..TB` decimal).
pub fn parse_bytes(input: &str) -> Result<u64> {
    let s = input.trim_ascii();
    let bad = || bad_cfg(format!("bad size '{input}'"));
    let i = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
    let n: u64 = s[..i].parse().map_err(|_| bad())?;
    let raw = s[i..].strip_prefix(' ').unwrap_or(&s[i..]);
    let mul: u64 = match raw.to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "ki" | "kib" => 1 << 10,
        "m" | "mi" | "mib" => 1 << 20,
        "g" | "gi" | "gib" => 1 << 30,
        "t" | "ti" | "tib" => 1 << 40,
        "kb" => 1_000,
        "mb" => BYTES_PER_MB,
        "gb" => 1_000_000_000,
        "tb" => 1_000_000_000_000,
        _ => return Err(bad()),
    };
    n.checked_mul(mul).filter(|&v| v > 0).ok_or_else(bad)
}

/// Parse a strict positive rate in decimal MB/s: bare integer (`50`) or `<size>/s` (`50MB/s`).
pub fn parse_rate_mbps(input: &str) -> Result<u64> {
    let s = input.trim_ascii();
    let bad = || bad_cfg(format!("bad rate '{input}' (need >= 1 MB/s)"));
    let m = match s.strip_suffix("/s").or_else(|| s.strip_suffix("/S")) {
        Some(b) if b.ends_with(|c: char| c.is_ascii_alphabetic()) => {
            parse_bytes(b).map_err(|_| bad())? / BYTES_PER_MB
        }
        None if s.bytes().all(|c| c.is_ascii_digit()) => s.parse().map_err(|_| bad())?,
        _ => return Err(bad()),
    };
    let ok = m >= 1 && m.checked_mul(BYTES_PER_MB).is_some();
    ok.then_some(m).ok_or_else(bad)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResourcePreset {
    Quiet,
    #[default]
    Balanced,
    Ludicrous,
}
impl ResourcePreset {
    pub const fn config(self) -> TransportConfig {
        let (th, cs, q, sc, ram, st) = match self {
            Self::Quiet => (Some(2), 256 << 10, 2, Some(2), 32 << 20, 64 << 20),
            Self::Balanced => (None, 1 << 20, 4, None, 256 << 20, 16 << 20),
            Self::Ludicrous => (Some(16), 2 << 20, 8, Some(16), 512 << 20, 8 << 20),
        };
        TransportConfig {
            preset: self,
            threads: th,
            chunk_size: cs,
            header_probe_bytes: 256 << 10,
            in_flight_chunks: q,
            source_concurrency: sc,
            max_ram_bytes: ram,
            max_mbps: None,
            max_iops: None,
            stripe_threshold_bytes: st,
            fast_copy: FastCopyMode::Auto,
        }
    }
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FastCopyMode {
    #[default]
    Auto,
    Always,
    Never,
}
serde_from_str!(ResourcePreset => "preset", FastCopyMode => "fast_copy");

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WatchConfigSchema {
    pub quiescence_ms: u64,
    pub poll_interval_ms: u64,
}
impl Default for WatchConfigSchema {
    fn default() -> Self {
        Self {
            quiescence_ms: 500,
            poll_interval_ms: 2_000,
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum NumOrStr {
    N(u64),
    S(String),
}
fn opt_num(v: Option<NumOrStr>, f: fn(&str) -> Result<u64>) -> Result<Option<u64>> {
    match v {
        None => Ok(None),
        Some(NumOrStr::N(n)) => Ok(Some(n)),
        Some(NumOrStr::S(s)) => f(&s).map(Some),
    }
}
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawTransport {
    preset: ResourcePreset,
    threads: Option<usize>,
    chunk_size: Option<NumOrStr>,
    header_probe_bytes: Option<NumOrStr>,
    in_flight_chunks: Option<usize>,
    source_concurrency: Option<usize>,
    max_ram_bytes: Option<NumOrStr>,
    max_mbps: Option<NumOrStr>,
    max_iops: Option<u64>,
    stripe_threshold_bytes: Option<NumOrStr>,
    fast_copy: Option<FastCopyMode>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawTransport")]
pub struct TransportConfig {
    pub preset: ResourcePreset,
    /// Worker thread count (`None` caps available parallelism at `16`).
    pub threads: Option<usize>,
    pub chunk_size: usize,
    pub header_probe_bytes: usize,
    pub in_flight_chunks: usize,
    pub source_concurrency: Option<usize>,
    pub max_ram_bytes: u64,
    pub max_mbps: Option<u64>,
    pub max_iops: Option<u64>,
    pub stripe_threshold_bytes: u64,
    pub fast_copy: FastCopyMode,
}
impl Default for TransportConfig {
    fn default() -> Self {
        ResourcePreset::Balanced.config()
    }
}
impl TryFrom<RawTransport> for TransportConfig {
    type Error = TransferError;
    fn try_from(r: RawTransport) -> Result<Self> {
        let mut c = r.preset.config();
        let b = |v, d| Ok(opt_num(v, parse_bytes)?.unwrap_or(d));
        let sz = |v, d| usize::try_from(b(v, d as u64)?).map_err(|_| bad_cfg("overflow"));
        c.threads = r.threads.or(c.threads);
        c.chunk_size = sz(r.chunk_size, c.chunk_size)?;
        c.header_probe_bytes = sz(r.header_probe_bytes, c.header_probe_bytes)?;
        c.in_flight_chunks = r.in_flight_chunks.unwrap_or(c.in_flight_chunks);
        c.source_concurrency = r.source_concurrency.or(c.source_concurrency);
        c.max_ram_bytes = b(r.max_ram_bytes, c.max_ram_bytes)?;
        c.max_mbps = opt_num(r.max_mbps, parse_rate_mbps)?.or(c.max_mbps);
        c.max_iops = r.max_iops.or(c.max_iops);
        c.stripe_threshold_bytes = b(r.stripe_threshold_bytes, c.stripe_threshold_bytes)?;
        c.fast_copy = r.fast_copy.unwrap_or(c.fast_copy);
        Ok(c)
    }
}
impl TransportConfig {
    pub fn validate(&self) -> Result<()> {
        let (cs, hp) = (self.chunk_size, self.header_probe_bytes);
        let (q, mb) = (self.in_flight_chunks, self.max_mbps);
        let sc = self.source_concurrency;
        let sc = sc.is_none_or(|n| (1..=MAX_CONCURRENCY).contains(&n));
        let ram = self.max_ram_bytes >= (cs as u64).saturating_mul(2);
        let mb = mb.is_none_or(|m| m >= 1 && m.checked_mul(BYTES_PER_MB).is_some());
        let checks = [
            (self.threads != Some(0), "threads >= 1"),
            ((1..=MAX_CHUNK_BYTES).contains(&cs), "chunk 1..=64MiB"),
            ((1..=MAX_HEADER_PROBE_BYTES).contains(&hp), "hdr 1..=16MiB"),
            ((1..=MAX_IN_FLIGHT_CHUNKS).contains(&q), "in_flight 1..=16"),
            (sc, "source_concurrency must be 1..=32"),
            (ram, "max_ram_bytes must be >= 2 * chunk_size"),
            (mb, "max_mbps must be >= 1 without overflow"),
            (self.max_iops != Some(0), "max_iops must be >= 1"),
            (self.stripe_threshold_bytes >= 1, "stripe_threshold >= 1"),
        ];
        let bad = checks.into_iter().find(|(ok, _)| !ok);
        bad.map_or(Ok(()), |(_, m)| Err(bad_cfg(m)))
    }
}

fn check_env_name(field: &str, name: Option<&str>) -> Result<()> {
    let Some(n) = name else { return Ok(()) };
    let mut b = n.bytes();
    let head = b
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == b'_');
    let tail = b.all(|c| c.is_ascii_alphanumeric() || c == b'_');
    if !head || !tail {
        return Err(bad_cfg(format!(
            "{field} must be a valid env var name ([A-Za-z_][A-Za-z0-9_]*), not a raw secret"
        )));
    }
    Ok(())
}

fn check_nas_limits(label: &str, timeout_secs: u64, concurrency: usize) -> Result<()> {
    if timeout_secs == 0 {
        return Err(bad_cfg(format!("{label}.timeout_secs must be >= 1")));
    }
    if !(1..=MAX_CONCURRENCY).contains(&concurrency) {
        return Err(bad_cfg(format!(
            "{label}.concurrency must be 1..={MAX_CONCURRENCY}"
        )));
    }
    Ok(())
}

/// Non-secret SFTP configuration (secrets are read strictly from named env vars or SSH agent).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SftpConfig {
    pub user: Option<String>,
    pub key_path: Option<PathBuf>,
    pub key_passphrase_env: Option<String>,
    pub password_env: Option<String>,
    pub known_hosts_path: Option<PathBuf>,
    pub insecure_skip_host_key: bool,
    pub use_agent: bool,
    pub timeout_secs: u64,
    pub concurrency: usize,
}
impl Default for SftpConfig {
    fn default() -> Self {
        Self {
            user: None,
            key_path: None,
            key_passphrase_env: None,
            password_env: None,
            known_hosts_path: None,
            insecure_skip_host_key: false,
            use_agent: true,
            timeout_secs: 30,
            concurrency: 8,
        }
    }
}
impl SftpConfig {
    pub fn validate(&self) -> Result<()> {
        check_nas_limits("nas.sftp", self.timeout_secs, self.concurrency)?;
        check_env_name("nas.sftp.password_env", self.password_env.as_deref())?;
        check_env_name(
            "nas.sftp.key_passphrase_env",
            self.key_passphrase_env.as_deref(),
        )?;
        if self.key_passphrase_env.is_some() && self.key_path.is_none() {
            return Err(bad_cfg("nas.sftp.key_passphrase_env requires key_path"));
        }
        if self
            .user
            .as_deref()
            .is_some_and(|u| u.is_empty() || u.chars().any(char::is_control))
        {
            return Err(bad_cfg("nas.sftp.user is empty or contains invalid chars"));
        }
        Ok(())
    }
}

/// Non-secret SMB2/3 configuration (password is read strictly from `password_env`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SmbConfig {
    pub domain: Option<String>,
    pub user: Option<String>,
    pub password_env: Option<String>,
    pub require_encryption: bool,
    pub timeout_secs: u64,
    pub concurrency: usize,
}
impl Default for SmbConfig {
    fn default() -> Self {
        Self {
            domain: None,
            user: None,
            password_env: None,
            require_encryption: false,
            timeout_secs: 30,
            concurrency: 8,
        }
    }
}
impl SmbConfig {
    pub fn validate(&self) -> Result<()> {
        check_nas_limits("nas.smb", self.timeout_secs, self.concurrency)?;
        check_env_name("nas.smb.password_env", self.password_env.as_deref())?;
        for (label, val) in [
            ("nas.smb.domain", self.domain.as_deref()),
            ("nas.smb.user", self.user.as_deref()),
        ] {
            if let Some(v) = val
                && (v.is_empty() || v.contains(['/', '\\']) || v.chars().any(char::is_control))
            {
                return Err(bad_cfg(format!(
                    "{label} is empty or contains invalid chars"
                )));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NasConfig {
    pub sftp: SftpConfig,
    pub smb: SmbConfig,
}
impl NasConfig {
    pub fn validate(&self) -> Result<()> {
        self.sftp.validate()?;
        self.smb.validate()
    }
}

fn de_bytes_usize<'de, D: Deserializer<'de>>(d: D) -> std::result::Result<usize, D::Error> {
    let raw = NumOrStr::deserialize(d)?;
    let n = opt_num(Some(raw), parse_bytes)
        .map_err(serde::de::Error::custom)?
        .unwrap();
    usize::try_from(n).map_err(|_| serde::de::Error::custom("size overflow"))
}

/// Validate a POSIX-style environment variable identifier (rejects raw secrets/URLs/queries).
pub fn validate_env_name(name: &str) -> Result<()> {
    let mut b = name.bytes();
    let head = b
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == b'_');
    if head && b.all(|c| c.is_ascii_alphanumeric() || c == b'_') {
        Ok(())
    } else {
        Err(bad_cfg(
            "invalid env var name (expected [A-Za-z_][A-Za-z0-9_]*)",
        ))
    }
}
fn check_http_opt(url: Option<&str>, label: &str) -> Result<()> {
    let Some(u) = url else { return Ok(()) };
    EndpointUri::parse_http_base(u)
        .map(|_| ())
        .map_err(|e| bad_cfg(format!("{label}: {e}")))
}

/// OAuth2 refresh-token configuration referencing environment variable names only.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OAuth2EnvConfig {
    pub token_url: Option<String>,
    pub client_id_env: Option<String>,
    pub client_secret_env: Option<String>,
    pub refresh_token_env: Option<String>,
    pub scope: Option<String>,
}
impl OAuth2EnvConfig {
    pub fn validate(&self, label: &str) -> Result<()> {
        check_http_opt(self.token_url.as_deref(), &format!("{label}.token_url"))?;
        let vars = [
            &self.client_id_env,
            &self.client_secret_env,
            &self.refresh_token_env,
        ];
        for v in vars.into_iter().flatten() {
            validate_env_name(v)?;
        }
        if self.scope.as_deref().is_some_and(|s| s.trim().is_empty()) {
            return Err(bad_cfg(format!("{label}.scope must be non-empty")));
        }
        Ok(())
    }
}

/// S3 / S3-compatible (R2, MinIO, Ceph) endpoint config (env var names only, no raw secrets).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct S3Config {
    pub endpoint: Option<String>,
    pub region: String,
    pub path_style: Option<bool>,
    pub access_key_env: String,
    pub secret_key_env: String,
    pub session_token_env: String,
    pub anonymous: bool,
}
impl Default for S3Config {
    fn default() -> Self {
        Self {
            endpoint: None,
            region: "us-east-1".into(),
            path_style: None,
            access_key_env: "AWS_ACCESS_KEY_ID".into(),
            secret_key_env: "AWS_SECRET_ACCESS_KEY".into(),
            session_token_env: "AWS_SESSION_TOKEN".into(),
            anonymous: false,
        }
    }
}
impl S3Config {
    pub fn validate(&self) -> Result<()> {
        check_http_opt(self.endpoint.as_deref(), "cloud.s3.endpoint")?;
        let r = &self.region;
        if r.is_empty() || !r.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-') {
            return Err(bad_cfg(format!("invalid cloud.s3.region '{r}'")));
        }
        for v in [
            &self.access_key_env,
            &self.secret_key_env,
            &self.session_token_env,
        ] {
            validate_env_name(v)?;
        }
        Ok(())
    }
}

/// Google Cloud Storage JSON API endpoint config (env var names only, no raw secrets).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GcsConfig {
    pub endpoint: Option<String>,
    pub token_env: String,
    pub oauth: OAuth2EnvConfig,
    pub anonymous: bool,
}
impl Default for GcsConfig {
    fn default() -> Self {
        Self {
            endpoint: None,
            token_env: "MUDROOM_GCS_TOKEN".into(),
            oauth: Default::default(),
            anonymous: false,
        }
    }
}
impl GcsConfig {
    pub fn validate(&self) -> Result<()> {
        check_http_opt(self.endpoint.as_deref(), "cloud.gcs.endpoint")?;
        validate_env_name(&self.token_env)?;
        self.oauth.validate("cloud.gcs.oauth")
    }
}

/// Azure Blob Storage REST endpoint config (env var names only, no raw secrets).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AzureConfig {
    pub endpoint: Option<String>,
    pub account_env: String,
    pub token_env: String,
    pub sas_env: String,
    pub account_key_env: String,
    pub oauth: OAuth2EnvConfig,
    pub anonymous: bool,
}
impl Default for AzureConfig {
    fn default() -> Self {
        Self {
            endpoint: None,
            account_env: "AZURE_STORAGE_ACCOUNT".into(),
            token_env: "MUDROOM_AZURE_TOKEN".into(),
            sas_env: "AZURE_STORAGE_SAS".into(),
            account_key_env: "AZURE_STORAGE_KEY".into(),
            oauth: Default::default(),
            anonymous: false,
        }
    }
}
impl AzureConfig {
    pub fn validate(&self) -> Result<()> {
        check_http_opt(self.endpoint.as_deref(), "cloud.azure.endpoint")?;
        for v in [
            &self.account_env,
            &self.token_env,
            &self.sas_env,
            &self.account_key_env,
        ] {
            validate_env_name(v)?;
        }
        self.oauth.validate("cloud.azure.oauth")
    }
}

/// Google Drive API v3 endpoint config (env var names only, no raw secrets).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GDriveConfig {
    pub endpoint: Option<String>,
    pub token_env: String,
    pub oauth: OAuth2EnvConfig,
}
impl Default for GDriveConfig {
    fn default() -> Self {
        Self {
            endpoint: None,
            token_env: "MUDROOM_GDRIVE_TOKEN".into(),
            oauth: Default::default(),
        }
    }
}
impl GDriveConfig {
    pub fn validate(&self) -> Result<()> {
        check_http_opt(self.endpoint.as_deref(), "cloud.gdrive.endpoint")?;
        validate_env_name(&self.token_env)?;
        self.oauth.validate("cloud.gdrive.oauth")
    }
}

/// Dropbox API v2 endpoint config (env var names only, no raw secrets).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DropboxConfig {
    pub endpoint: Option<String>,
    pub content_endpoint: Option<String>,
    pub notify_endpoint: Option<String>,
    pub token_env: String,
    pub oauth: OAuth2EnvConfig,
}
impl Default for DropboxConfig {
    fn default() -> Self {
        Self {
            endpoint: None,
            content_endpoint: None,
            notify_endpoint: None,
            token_env: "MUDROOM_DROPBOX_TOKEN".into(),
            oauth: Default::default(),
        }
    }
}
impl DropboxConfig {
    pub fn validate(&self) -> Result<()> {
        check_http_opt(self.endpoint.as_deref(), "cloud.dropbox.endpoint")?;
        check_http_opt(
            self.content_endpoint.as_deref(),
            "cloud.dropbox.content_endpoint",
        )?;
        check_http_opt(
            self.notify_endpoint.as_deref(),
            "cloud.dropbox.notify_endpoint",
        )?;
        validate_env_name(&self.token_env)?;
        self.oauth.validate("cloud.dropbox.oauth")
    }
}

/// Box Content API v2 endpoint config (env var names only, no raw secrets).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct BoxConfig {
    pub endpoint: Option<String>,
    pub upload_endpoint: Option<String>,
    pub token_env: String,
    pub oauth: OAuth2EnvConfig,
    /// Minimum file size for Box chunked `upload_sessions` (default 20 MiB).
    #[serde(deserialize_with = "de_bytes_usize")]
    pub chunk_threshold_bytes: usize,
    pub page_limit: u32,
    pub use_marker: bool,
}
impl Default for BoxConfig {
    fn default() -> Self {
        Self {
            endpoint: None,
            upload_endpoint: None,
            token_env: "MUDROOM_BOX_TOKEN".into(),
            oauth: Default::default(),
            chunk_threshold_bytes: DEFAULT_BOX_CHUNK_THRESHOLD_BYTES,
            page_limit: 1000,
            use_marker: true,
        }
    }
}
impl BoxConfig {
    pub fn validate(&self) -> Result<()> {
        check_http_opt(self.endpoint.as_deref(), "cloud.box.endpoint")?;
        check_http_opt(self.upload_endpoint.as_deref(), "cloud.box.upload_endpoint")?;
        validate_env_name(&self.token_env)?;
        if self.chunk_threshold_bytes == 0 {
            return Err(bad_cfg("cloud.box.chunk_threshold_bytes must be >= 1"));
        }
        if !(1..=1000).contains(&self.page_limit) {
            return Err(bad_cfg("cloud.box.page_limit must be 1..=1000"));
        }
        self.oauth.validate("cloud.box.oauth")
    }
}

/// Microsoft Graph OneDrive endpoint config (env var names only, no raw secrets).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OneDriveConfig {
    pub endpoint: Option<String>,
    pub token_env: String,
    pub oauth: OAuth2EnvConfig,
    /// Minimum file size for `createUploadSession` (default 4 MiB).
    #[serde(deserialize_with = "de_bytes_usize")]
    pub chunk_threshold_bytes: usize,
    /// Upload-session fragment size (default 5 MiB = 16 * 320 KiB; Graph max 60 MiB).
    #[serde(deserialize_with = "de_bytes_usize")]
    pub chunk_size_bytes: usize,
}
impl Default for OneDriveConfig {
    fn default() -> Self {
        Self {
            endpoint: None,
            token_env: "MUDROOM_ONEDRIVE_TOKEN".into(),
            oauth: Default::default(),
            chunk_threshold_bytes: DEFAULT_ONEDRIVE_CHUNK_THRESHOLD_BYTES,
            chunk_size_bytes: DEFAULT_ONEDRIVE_CHUNK_BYTES,
        }
    }
}
impl OneDriveConfig {
    pub fn validate(&self) -> Result<()> {
        check_http_opt(self.endpoint.as_deref(), "cloud.onedrive.endpoint")?;
        validate_env_name(&self.token_env)?;
        if self.chunk_threshold_bytes == 0 {
            return Err(bad_cfg("cloud.onedrive.chunk_threshold_bytes must be >= 1"));
        }
        if !(1..=MAX_ONEDRIVE_CHUNK_BYTES).contains(&self.chunk_size_bytes) {
            return Err(bad_cfg("cloud.onedrive.chunk_size_bytes must be 1..=60MiB"));
        }
        self.oauth.validate("cloud.onedrive.oauth")
    }
}

/// Shared cloud transport settings and per-provider auth env-var bindings (no raw secrets).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CloudConfig {
    /// Multipart/resumable/block upload part size (default 8 MiB; S3 min 5 MiB, GCS/Drive 256 KiB step).
    #[serde(deserialize_with = "de_bytes_usize")]
    pub part_size: usize,
    /// Retries for transient HTTP `408`/`429`/`5xx` and retryable network errors (`0..=10`).
    pub max_retries: u32,
    pub s3: S3Config,
    pub gcs: GcsConfig,
    pub azure: AzureConfig,
    pub gdrive: GDriveConfig,
    pub dropbox: DropboxConfig,
    #[serde(rename = "box")]
    pub box_drive: BoxConfig,
    pub onedrive: OneDriveConfig,
}
impl Default for CloudConfig {
    fn default() -> Self {
        Self {
            part_size: DEFAULT_CLOUD_PART_BYTES,
            max_retries: 2,
            s3: Default::default(),
            gcs: Default::default(),
            azure: Default::default(),
            gdrive: Default::default(),
            dropbox: Default::default(),
            box_drive: Default::default(),
            onedrive: Default::default(),
        }
    }
}
impl CloudConfig {
    pub fn validate(&self) -> Result<()> {
        if !(1..=MAX_CHUNK_BYTES).contains(&self.part_size) {
            return Err(bad_cfg("cloud.part_size must be 1..=64MiB"));
        }
        if self.max_retries > MAX_CLOUD_RETRIES {
            return Err(bad_cfg("cloud.max_retries must be 0..=10"));
        }
        self.s3.validate()?;
        self.gcs.validate()?;
        self.azure.validate()?;
        self.gdrive.validate()?;
        self.dropbox.validate()?;
        self.box_drive.validate()?;
        self.onedrive.validate()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LibraryConfig {
    /// Optional explicit SQLite `library.sqlite` path (`[library].library_path`).
    pub library_path: Option<PathBuf>,
    /// Default device `ActorId` for CRDT events emitted on this machine.
    pub actor_id: Option<String>,
    /// Optional read-through media cache budget in bytes (`read_through_cache_max_bytes`).
    #[serde(default, deserialize_with = "de_opt_bytes_u64")]
    pub read_through_cache_max_bytes: Option<u64>,
    /// Credential-free Git-model remotes (`auth_env` / OS Keychain bindings only).
    pub repo_remotes: Vec<crate::RepoRemote>,
    /// Per-device local mount URI bindings (`location_id -> local URI or path`).
    /// Updating this table emits zero CRDT events and avoids cross-device `file://` collisions.
    #[serde(default, alias = "mounts", skip_serializing_if = "BTreeMap::is_empty")]
    pub location_aliases: BTreeMap<LocationId, String>,
}

fn de_opt_bytes_u64<'de, D>(de: D) -> std::result::Result<Option<u64>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw: Option<NumOrStr> = Option::deserialize(de)?;
    opt_num(raw, parse_bytes).map_err(serde::de::Error::custom)
}

impl LibraryConfig {
    pub fn validate(&self) -> Result<()> {
        if let Some(ref actor) = self.actor_id {
            let trimmed = actor.trim();
            if trimmed.is_empty() || trimmed.chars().any(char::is_control) {
                return Err(bad_cfg(
                    "library.actor_id must be non-empty without control chars",
                ));
            }
        }
        if self.read_through_cache_max_bytes == Some(0) {
            return Err(bad_cfg("library.read_through_cache_max_bytes must be >= 1"));
        }
        for remote in &self.repo_remotes {
            let mut copy = remote.clone();
            copy.validate()?;
        }
        for (loc_id, raw_uri) in &self.location_aliases {
            if uri_has_inline_password(raw_uri) {
                return Err(bad_cfg(format!(
                    "library.location_aliases['{}'] must not embed inline credentials",
                    loc_id.as_str()
                )));
            }
            let _ = normalize_location_uri_prefix(raw_uri)?;
        }
        Ok(())
    }

    /// Resolves validated per-device mount aliases (`LocationId -> EndpointUri`).
    pub fn resolved_location_aliases(&self) -> Result<BTreeMap<LocationId, EndpointUri>> {
        let mut out = BTreeMap::new();
        for (loc_id, raw_uri) in &self.location_aliases {
            let norm = normalize_location_uri_prefix(raw_uri)?;
            let ep = EndpointUri::parse(&norm)?;
            out.insert(loc_id.clone(), ep);
        }
        Ok(out)
    }
}

/// Pure TOML updater for `[library.location_aliases]`, preserving unrelated config sections.
pub fn upsert_location_alias_toml(
    existing_toml: &str,
    location_id: &LocationId,
    local_uri: &str,
) -> Result<String> {
    if uri_has_inline_password(local_uri) {
        return Err(bad_cfg(format!(
            "library.location_aliases['{}'] must not embed inline credentials",
            location_id.as_str()
        )));
    }
    let norm = normalize_location_uri_prefix(local_uri)?;
    let _ = EndpointUri::parse(&norm)?;
    let mut doc: toml::Table = if existing_toml.trim().is_empty() {
        toml::Table::new()
    } else {
        toml::from_str(existing_toml).map_err(|e| bad_cfg(format!("parse config TOML: {e}")))?
    };
    let lib_tbl = doc
        .entry("library")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    let lib_map = lib_tbl
        .as_table_mut()
        .ok_or_else(|| bad_cfg("[library] in config must be a table"))?;
    let legacy_mounts = match lib_map.remove("mounts") {
        Some(toml::Value::Table(tbl)) => Some(tbl),
        Some(_) => {
            return Err(bad_cfg("[library.mounts] in config must be a table"));
        }
        None => None,
    };
    let aliases_val = lib_map
        .entry("location_aliases")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    let aliases_map = aliases_val
        .as_table_mut()
        .ok_or_else(|| bad_cfg("[library.location_aliases] in config must be a table"))?;
    if let Some(mounts_tbl) = legacy_mounts {
        for (k, v) in mounts_tbl {
            aliases_map.entry(k).or_insert(v);
        }
    }
    aliases_map.insert(location_id.as_str().to_owned(), toml::Value::String(norm));
    toml::to_string_pretty(&doc).map_err(|e| bad_cfg(format!("serialize config TOML: {e}")))
}

/// Pure, zero-I/O library DB path precedence resolver (`specs/library-and-onboarding.md` §2.1):
/// 1. explicit `--library <PATH>`
/// 2. `MUDROOM_LIBRARY` env var
/// 3. `<cwd>/.mudroom/library.sqlite` (when `workspace_has_dot_mudroom` is true)
/// 4. `[library].library_path` from `.mudroom.toml`
/// 5. `$XDG_DATA_HOME/mudroom/library.sqlite` -> `$HOME/.local/share/mudroom/library.sqlite`
///    (or `%USERPROFILE%\.local\share\mudroom\library.sqlite` / `%LOCALAPPDATA%\mudroom\library.sqlite`).
pub fn resolve_library_path_pure(
    cli_override: Option<&Path>,
    cwd: &Path,
    workspace_has_dot_mudroom: bool,
    config_library_path: Option<&Path>,
    env: &dyn Fn(&str) -> Option<String>,
) -> PathBuf {
    if let Some(p) = cli_override {
        return p.to_path_buf();
    }
    if let Some(raw) = env("MUDROOM_LIBRARY").filter(|s| !s.trim().is_empty()) {
        return PathBuf::from(raw.trim());
    }
    if workspace_has_dot_mudroom {
        return cwd.join(".mudroom").join("library.sqlite");
    }
    if let Some(p) = config_library_path {
        return p.to_path_buf();
    }
    if let Some(xdg) = env("XDG_DATA_HOME").filter(|s| !s.trim().is_empty()) {
        let p = PathBuf::from(xdg.trim());
        if p.is_absolute() {
            return p.join("mudroom").join("library.sqlite");
        }
    }
    if let Some(home) = env("HOME").filter(|s| !s.trim().is_empty()) {
        return PathBuf::from(home.trim())
            .join(".local")
            .join("share")
            .join("mudroom")
            .join("library.sqlite");
    }
    if let Some(profile) = env("USERPROFILE").filter(|s| !s.trim().is_empty()) {
        return PathBuf::from(profile.trim())
            .join(".local")
            .join("share")
            .join("mudroom")
            .join("library.sqlite");
    }
    if let Some(local_app_data) = env("LOCALAPPDATA").filter(|s| !s.trim().is_empty()) {
        return PathBuf::from(local_app_data.trim())
            .join("mudroom")
            .join("library.sqlite");
    }
    cwd.join(".mudroom").join("library.sqlite")
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MudroomConfig {
    pub schema_version: u32,
    pub transform: PathTransformConfig,
    pub watch: WatchConfigSchema,
    #[serde(rename = "io", alias = "transport")]
    pub transport: TransportConfig,
    pub nas: NasConfig,
    pub cloud: CloudConfig,
    pub library: LibraryConfig,
}
impl Default for MudroomConfig {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            transform: Default::default(),
            watch: Default::default(),
            transport: Default::default(),
            nas: Default::default(),
            cloud: Default::default(),
            library: Default::default(),
        }
    }
}
impl MudroomConfig {
    pub fn from_toml_str(input: &str) -> Result<Self> {
        let bad = |e| bad_cfg(format!("invalid config TOML: {e}"));
        let cfg: Self = toml::from_str(input).map_err(bad)?;
        cfg.validate().map(|()| cfg)
    }
    pub fn validate(&self) -> Result<()> {
        if self.schema_version != SCHEMA_VERSION {
            let v = self.schema_version;
            return Err(bad_cfg(format!("unsupported schema_version {v}")));
        }
        if self.watch.poll_interval_ms == 0 {
            return Err(bad_cfg("poll_interval_ms >= 1"));
        }
        self.transport.validate()?;
        self.nas.validate()?;
        self.cloud.validate()?;
        self.library.validate()?;
        PathTransform::compile(self.transform.clone()).map(|_| ())
    }
}
