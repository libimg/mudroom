use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::domain::serde_from_str;
use crate::{PathTransform, PathTransformConfig, Result, TransferError};

pub const SCHEMA_VERSION: u32 = 1;
pub const MAX_DEFAULT_THREADS: usize = 16;
pub const MAX_IN_FLIGHT_CHUNKS: usize = 16;
pub const MAX_HEADER_PROBE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_CHUNK_BYTES: usize = 64 * 1024 * 1024;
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MudroomConfig {
    pub schema_version: u32,
    pub transform: PathTransformConfig,
    pub watch: WatchConfigSchema,
    pub transport: TransportConfig,
    pub nas: NasConfig,
}
impl Default for MudroomConfig {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            transform: Default::default(),
            watch: Default::default(),
            transport: Default::default(),
            nas: Default::default(),
        }
    }
}
impl MudroomConfig {
    pub fn from_toml_str(input: &str) -> Result<Self> {
        let bad = |e| bad_cfg(format!("invalid .mudroom.toml: {e}"));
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
        PathTransform::compile(self.transform.clone()).map(|_| ())
    }
}
