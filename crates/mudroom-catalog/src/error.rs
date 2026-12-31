use std::{
    fs::{self, File},
    io::{Read, Write},
    path::Path,
};

use mudroom_core::TransferError;
use tempfile::NamedTempFile;
use thiserror::Error;

/// Result alias for `mudroom-catalog` operations.
pub type Result<T> = std::result::Result<T, CatalogError>;

/// Structured, typed errors emitted by `mudroom-catalog`.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CatalogError {
    /// A catalog field violated domain invariants (e.g., invalid rating, orientation, or float).
    #[error("invalid catalog field '{field}': {detail}")]
    InvalidField {
        /// Name of the invalid field.
        field: String,
        /// Human-readable validation failure detail.
        detail: String,
    },

    /// A relative path or endpoint URI failed traversal or format validation.
    #[error("invalid catalog path or URI: {0}")]
    InvalidPath(String),

    /// Input XML could not be parsed cleanly (syntax error, DTD/XXE, or malformed structure).
    #[error("invalid XML: {0}")]
    InvalidXml(String),

    /// Input XMP packet failed XMP/RDF structural or semantic validation.
    #[error("invalid XMP sidecar: {0}")]
    InvalidXmp(String),

    /// An interchange file declared an unsupported `schema_version`.
    #[error("unsupported canonical catalog schema_version {0} (expected {expected})", expected = crate::crdt::CANONICAL_SCHEMA_VERSION)]
    UnsupportedSchemaVersion(u32),

    /// JSON or NDJSON serialization/deserialization failed.
    #[error("invalid catalog JSON/NDJSON: {0}")]
    Json(String),

    /// Local filesystem I/O failed.
    #[error("catalog I/O error: {0}")]
    Io(String),

    /// SQLite or Postgres catalog storage operation failed.
    #[error("catalog storage error: {0}")]
    Storage(String),

    /// An untrusted metadata payload exceeded the configured byte limit.
    #[error("{kind} payload of {bytes} bytes exceeds limit of {max_bytes} bytes")]
    PayloadTooLarge {
        /// Description of the payload kind (e.g. `"XMP"`, `"NDJSON"`).
        kind: String,
        /// Actual byte length.
        bytes: usize,
        /// Maximum permitted byte length.
        max_bytes: usize,
    },

    /// Conflicting metadata was detected (e.g. divergent dual sidecars).
    #[error("catalog conflict: {0}")]
    Conflict(String),

    /// Referenced asset, collection, or artifact was not found.
    #[error("catalog item not found: {0}")]
    NotFound(String),

    /// Moving/reparenting a tag or collection would introduce a cycle.
    #[error("cycle detected: cannot move '{source_tag}' under '{target_tag}'")]
    CycleDetected {
        /// Source tag or node being moved.
        source_tag: String,
        /// Target parent that lies at or below `source_tag`.
        target_tag: String,
    },
}

impl CatalogError {
    pub(crate) fn invalid_field(field: impl Into<String>, detail: impl Into<String>) -> Self {
        Self::InvalidField {
            field: field.into(),
            detail: detail.into(),
        }
    }
}

impl From<TransferError> for CatalogError {
    fn from(err: TransferError) -> Self {
        Self::InvalidPath(err.to_string())
    }
}

impl From<serde_json::Error> for CatalogError {
    fn from(err: serde_json::Error) -> Self {
        Self::Json(err.to_string())
    }
}

impl From<std::io::Error> for CatalogError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err.to_string())
    }
}

impl From<rusqlite::Error> for CatalogError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Storage(err.to_string())
    }
}

pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut tmp = NamedTempFile::new_in(parent)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.persist(path)
        .map_err(|e| CatalogError::Io(e.error.to_string()))?;
    Ok(())
}

pub(crate) fn read_limited_string(path: &Path, kind: &str, max_bytes: usize) -> Result<String> {
    let file = File::open(path)?;
    let meta = file.metadata()?;
    if meta.len() > max_bytes as u64 {
        return Err(CatalogError::PayloadTooLarge {
            kind: kind.to_owned(),
            bytes: usize::try_from(meta.len()).unwrap_or(usize::MAX),
            max_bytes,
        });
    }
    let mut buf = Vec::with_capacity(usize::try_from(meta.len()).unwrap_or(0));
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)?;
    if buf.len() > max_bytes {
        return Err(CatalogError::PayloadTooLarge {
            kind: kind.to_owned(),
            bytes: buf.len(),
            max_bytes,
        });
    }
    String::from_utf8(buf).map_err(|e| CatalogError::Io(format!("invalid UTF-8 in {kind}: {e}")))
}
