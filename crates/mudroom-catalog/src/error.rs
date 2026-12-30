use mudroom_core::TransferError;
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
