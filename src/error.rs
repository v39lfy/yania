use std::path::PathBuf;
use thiserror::Error;

pub type Result<T> = std::result::Result<T, YaniaError>;

#[derive(Debug, Error)]
pub enum YaniaError {
    #[error("invalid path '{0}': {1}")]
    InvalidPath(String, String),

    #[error("path escapes configured root boundary: {0}")]
    PathOutOfBounds(String),

    #[error("file not found: {0}")]
    NotFound(String),

    #[error("filesystem error: {0}")]
    Fs(String),

    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    #[error("watcher error: {0}")]
    Watcher(String),

    #[error("embedder error: {0}")]
    Embedder(String),

    #[error("vector dimension mismatch: table expects {expected}, embedder produces {actual}")]
    DimensionMismatch { expected: usize, actual: usize },

    #[error("lancedb error: {0}")]
    LanceDb(#[from] lancedb::Error),

    #[error("arrow error: {0}")]
    Arrow(#[from] arrow_schema::ArrowError),

    #[error("invalid configuration: {0}")]
    Config(String),

    #[error("invalid root directory: {0}")]
    InvalidRoot(PathBuf),

    #[error("indexer actor unavailable")]
    ActorClosed,

    #[error("operation not supported by this filesystem backend: {0}")]
    Unsupported(String),

    /// Authenticated but not permitted. Distinct from [`Self::NotFound`] so callers can return
    /// HTTP 403 without leaking whether a path exists.
    #[error("forbidden: {0}")]
    Forbidden(String),

    /// Authentication failed (bad credentials, expired/revoked token, ...).
    #[error("authentication failed: {0}")]
    Unauthorized(String),

    /// A state-machine transition lost an atomic race (e.g. a consent resolved twice).
    #[error("conflict: {0}")]
    Conflict(String),

    /// Too many attempts; callers should retry after `retry_after` seconds.
    #[error("rate limited: {message}")]
    RateLimited { retry_after: u64, message: String },

    #[error("internal error: {0}")]
    Internal(String),
}
