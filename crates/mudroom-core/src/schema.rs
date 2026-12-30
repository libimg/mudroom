use serde::{Deserialize, Serialize};

use crate::{PathTransform, PathTransformConfig, Result, TransferError};

pub const SCHEMA_VERSION: u32 = 1;
pub const MAX_DEFAULT_THREADS: usize = 16;
pub const MAX_IN_FLIGHT_CHUNKS: usize = 16;
pub const MAX_HEADER_PROBE_BYTES: usize = 16 * 1024 * 1024;
pub const MAX_CONCURRENCY: usize = 32;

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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TransportConfig {
    /// Worker/CPU thread count (`None` caps available parallelism at `16`).
    pub threads: Option<usize>,
    pub chunk_size: usize,
    pub header_probe_bytes: usize,
    pub in_flight_chunks: usize,
    pub source_concurrency: Option<usize>,
}
impl Default for TransportConfig {
    fn default() -> Self {
        Self {
            threads: None,
            chunk_size: 256 * 1024,
            header_probe_bytes: 256 * 1024,
            in_flight_chunks: 4,
            source_concurrency: None,
        }
    }
}
impl TransportConfig {
    pub fn validate(&self) -> Result<()> {
        let hp_ok = (1..=MAX_HEADER_PROBE_BYTES).contains(&self.header_probe_bytes);
        let q_ok = (1..=MAX_IN_FLIGHT_CHUNKS).contains(&self.in_flight_chunks);
        let sc_ok = self
            .source_concurrency
            .is_none_or(|n| (1..=MAX_CONCURRENCY).contains(&n));
        let checks = [
            (self.threads != Some(0), "threads must be >= 1"),
            (self.chunk_size > 0, "chunk_size must be >= 1"),
            (hp_ok, "header_probe_bytes must be 1..=16MiB"),
            (q_ok, "in_flight_chunks must be 1..=16"),
            (sc_ok, "source_concurrency must be 1..=32"),
        ];
        if let Some((_, msg)) = checks.into_iter().find(|(ok, _)| !ok) {
            return Err(TransferError::InvalidConfig(msg.into()));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MudroomConfig {
    pub schema_version: u32,
    pub transform: PathTransformConfig,
    pub watch: WatchConfigSchema,
    pub transport: TransportConfig,
}
impl Default for MudroomConfig {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            transform: Default::default(),
            watch: Default::default(),
            transport: Default::default(),
        }
    }
}
impl MudroomConfig {
    pub fn from_toml_str(input: &str) -> Result<Self> {
        let bad = |e| TransferError::InvalidConfig(format!("invalid .mudroom.toml: {e}"));
        let cfg: Self = toml::from_str(input).map_err(bad)?;
        cfg.validate()?;
        Ok(cfg)
    }
    pub fn validate(&self) -> Result<()> {
        if self.schema_version != SCHEMA_VERSION {
            let m = format!("unsupported schema_version {}", self.schema_version);
            return Err(TransferError::InvalidConfig(m));
        }
        if self.watch.poll_interval_ms == 0 {
            return Err(TransferError::InvalidConfig("poll_interval_ms >= 1".into()));
        }
        self.transport.validate()?;
        PathTransform::compile(self.transform.clone()).map(|_| ())
    }
}
