//! Format detection by magic bytes — re-exported from the shared format
//! support layer so existing `archive_core::detect` paths remain valid.

pub use crate::format_support::detect::{detect_format, FormatKind};
