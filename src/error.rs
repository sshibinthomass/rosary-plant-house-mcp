//! Unified error type for `rosary-plant-house-mcp`.

use thiserror::Error;

/// Errors returned by configuration, Firestore, API validation, sandbox, and MCP layers.
#[derive(Debug, Error)]
pub enum Error {
    /// Configuration or environment variable error.
    #[error("configuration error: {0}")]
    Config(String),

    /// Authentication or OAuth token exchange failure.
    #[error("auth error: {0}")]
    Auth(String),

    /// Firestore HTTP or codec error (never contains credentials or tokens).
    #[error("firestore error: {0}")]
    Firestore(String),

    /// Requested document already exists during create precondition check.
    #[error("document already exists: {collection}/{id}")]
    AlreadyExists {
        /// Collection name.
        collection: String,
        /// Document ID.
        id: String,
    },

    /// Requested document was not found.
    #[error("document not found: {collection}/{id}")]
    NotFound {
        /// Collection name.
        collection: String,
        /// Document ID.
        id: String,
    },

    /// Input validation failure in a `rosary.*` operation.
    #[error("validation error: {0}")]
    Validation(String),

    /// Write attempted while `ROSARY_ALLOW_WRITES` is disabled.
    #[error("writes are disabled (read-only mode); set ROSARY_ALLOW_WRITES=true to enable writes")]
    WritesDisabled,

    /// Execution budget exceeded (backend calls, writes, or timeout).
    #[error("limit exceeded: {0}")]
    LimitExceeded(String),

    /// QuickJS sandbox execution error.
    #[error("sandbox error: {0}")]
    Sandbox(String),

    /// I/O error.
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    /// JSON serialization or deserialization error.
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
}

/// Convenience result alias using [`Error`].
pub type Result<T> = std::result::Result<T, Error>;
