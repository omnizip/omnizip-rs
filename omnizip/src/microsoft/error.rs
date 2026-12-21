//! Error types for the omnizip::microsoft crate.

use thiserror::Error;

/// Errors raised while reading or writing Microsoft cabinet and related formats.
#[derive(Debug, Error)]
pub enum Error {
    /// The data does not carry the expected magic bytes.
    #[error("invalid signature: expected {expected:?}, got {got:?}")]
    InvalidSignature { expected: String, got: String },

    /// The data is too short to contain the required structure.
    #[error("unexpected end of data while reading {what}")]
    UnexpectedEof { what: &'static str },

    /// A header field holds a value outside the supported range.
    #[error("invalid {field}: {value:#x}")]
    InvalidField { field: &'static str, value: u32 },

    /// The requested file or folder does not exist.
    #[error("{kind} index {index} out of range (count {count})")]
    OutOfRange {
        kind: &'static str,
        index: usize,
        count: usize,
    },

    /// The compression method of this folder is not implemented yet.
    #[error("unsupported compression method {method} (method {code})")]
    UnsupportedMethod { method: &'static str, code: u16 },

    /// A format feature (for example DRM encryption) is not supported.
    #[error("unsupported: {what}")]
    Unsupported { what: String },

    /// A structure is malformed or fails validation.
    #[error("{0}")]
    Parse(String),

    /// Filesystem access failed.
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// Convenience alias for results in this crate.
pub type Result<T> = std::result::Result<T, Error>;
