//! Error types for recursive archive extraction.

use thiserror::Error;

/// Errors raised while recursively extracting nested archives.
#[derive(Debug, Error)]
pub enum Error {
    /// The target path already exists.
    #[error("Target {kind} `{name}` already exists.")]
    TargetExists { kind: &'static str, name: String },

    /// The target directory is not empty.
    #[error("Target directory `{name}` is not empty.")]
    TargetNotEmpty { name: String },

    /// The archive could not be recognised.
    #[error("unknown archive: {path}")]
    UnknownArchive { path: String },

    /// A selected file name was not found among the extracted files.
    #[error("File `{name}` not found.")]
    FileNotFound { name: String },

    /// A filter matched no extracted file.
    #[error("Filter `{pattern}` matched no file.")]
    FilterNotFound { pattern: String },

    /// Cooperative cancellation was requested through the streaming
    /// extraction options.
    #[error("extraction cancelled")]
    Cancelled,

    /// A nested archive failed and has no fallback.
    #[error("extraction failed for {path}: {source}")]
    Extract {
        path: String,
        source: Box<dyn std::error::Error + Send + Sync>,
    },

    /// Filesystem access failed.
    #[error(transparent)]
    Io(#[from] std::io::Error),

    /// Error from an underlying archive reader (zip/tar/ole).
    #[error(transparent)]
    Archive(#[from] crate::archive_core::ArchiveError),
}

/// Convenience alias for results in this crate.
pub type Result<T> = std::result::Result<T, Error>;
