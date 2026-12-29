use serde::{Deserialize, Serialize};

use crate::domain::{ConcurrencyHint, TransferError};
use crate::transform::PathTransformConfig;

/// Current `.mudroom.toml` and transport journal schema version.
pub const SCHEMA_VERSION: u32 = 1;

fn default_schema_version() -> u32 {
    SCHEMA_VERSION
}

fn default_quiescence_ms() -> u64 {
    500
}

fn default_poll_interval_ms() -> u64 {
    2_000
}

fn default_header_ring_bytes() -> usize {
    256 * 1024
}

fn default_chunk_bytes() -> usize {
    256 * 1024
}

fn default_in_flight_chunks() -> usize {
    4
}

/// Serializable watcher configuration section of `.mudroom.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WatchConfigSchema {
    /// Minimum time `(size_bytes, mtime_ns, etag)` must stay unchanged before emission.
    #[serde(default = "default_quiescence_ms")]
    pub quiescence_ms: u64,
    /// Polling interval for remote HTTP listings and stability re-checks.
    #[serde(default = "default_poll_interval_ms")]
    pub poll_interval_ms: u64,
}

impl Default for WatchConfigSchema {
    fn default() -> Self {
        Self {
            quiescence_ms: default_quiescence_ms(),
            poll_interval_ms: default_poll_interval_ms(),
        }
    }
}

/// Serializable transport tuning section of `.mudroom.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TransportConfigSchema {
    /// Bounded header-peek window (`1..=16 MiB`; recommended `64–256 KiB`, default `256 KiB`).
    #[serde(default = "default_header_ring_bytes")]
    pub header_ring_bytes: usize,
    /// Streaming chunk size for `MultiSink` fan-out.
    #[serde(default = "default_chunk_bytes")]
    pub chunk_bytes: usize,
    /// Per-destination bounded `MultiSink` queue depth (`1..=16`).
    #[serde(default = "default_in_flight_chunks")]
    pub in_flight_chunks: usize,
    /// Optional override for source concurrency hint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_concurrency: Option<ConcurrencyHint>,
    /// Optional CPU pool thread count (`None` uses available parallelism).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_threads: Option<usize>,
}

impl Default for TransportConfigSchema {
    fn default() -> Self {
        Self {
            header_ring_bytes: default_header_ring_bytes(),
            chunk_bytes: default_chunk_bytes(),
            in_flight_chunks: default_in_flight_chunks(),
            source_concurrency: None,
            cpu_threads: None,
        }
    }
}

/// Top-level `.mudroom.toml` transport, watcher, and path-transform rule configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MudroomConfig {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub transform: PathTransformConfig,
    #[serde(default)]
    pub watch: WatchConfigSchema,
    #[serde(default)]
    pub transport: TransportConfigSchema,
}

impl Default for MudroomConfig {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            transform: PathTransformConfig::default(),
            watch: WatchConfigSchema::default(),
            transport: TransportConfigSchema::default(),
        }
    }
}

impl MudroomConfig {
    /// Parse and strictly validate a `.mudroom.toml` configuration string.
    pub fn from_toml_str(input: &str) -> Result<Self, TransferError> {
        let cfg: Self = toml::from_str(input)
            .map_err(|e| TransferError::InvalidConfig(format!("invalid .mudroom.toml: {e}")))?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Serialize this configuration as pretty TOML.
    pub fn to_toml_string(&self) -> Result<String, TransferError> {
        self.validate()?;
        toml::to_string_pretty(self)
            .map_err(|e| TransferError::InvalidConfig(format!("serialize .mudroom.toml: {e}")))
    }

    /// Validate schema version and numeric bounds.
    pub fn validate(&self) -> Result<(), TransferError> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(TransferError::InvalidConfig(format!(
                "unsupported schema_version {} (expected {SCHEMA_VERSION})",
                self.schema_version
            )));
        }
        if self.watch.poll_interval_ms == 0 {
            return Err(TransferError::InvalidConfig(
                "watch.poll_interval_ms must be > 0".to_owned(),
            ));
        }
        if self.transport.header_ring_bytes == 0
            || self.transport.header_ring_bytes > 16 * 1024 * 1024
        {
            return Err(TransferError::InvalidConfig(
                "transport.header_ring_bytes must be in 1..=16 MiB".to_owned(),
            ));
        }
        if self.transport.chunk_bytes == 0 || self.transport.chunk_bytes > 64 * 1024 * 1024 {
            return Err(TransferError::InvalidConfig(
                "transport.chunk_bytes must be in 1..=64 MiB".to_owned(),
            ));
        }
        if !(1..=16).contains(&self.transport.in_flight_chunks) {
            return Err(TransferError::InvalidConfig(
                "transport.in_flight_chunks must be in 1..=16".to_owned(),
            ));
        }
        if self.transport.cpu_threads == Some(0) {
            return Err(TransferError::InvalidConfig(
                "transport.cpu_threads must be > 0 when set".to_owned(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mudroom_config_toml_round_trip_and_strict_validation() {
        let cfg = MudroomConfig::default();
        let text = cfg.to_toml_string().unwrap();
        let parsed = MudroomConfig::from_toml_str(&text).unwrap();
        assert_eq!(parsed, cfg);

        assert!(MudroomConfig::from_toml_str("schema_version = 99").is_err());
        assert!(MudroomConfig::from_toml_str("unknown_key = true").is_err());
        assert!(MudroomConfig::from_toml_str("[transport]\nin_flight_chunks = 0").is_err());
        assert!(MudroomConfig::from_toml_str("[watch]\npoll_interval_ms = 0").is_err());
    }
}
