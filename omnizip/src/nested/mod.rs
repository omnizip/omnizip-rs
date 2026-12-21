//! Rust port of omnizip::nested — recursive nested-archive extraction.
//!
//! Detection → extraction → replace-with-contents → recursion, with the
//! nested-CAB fallback for self-extracting executables. Extractors for
//! CAB/MSI delegate to the omnizip::microsoft and omnizip-msi crates.

pub mod archive;
pub mod detect;
pub mod error;
pub mod selection;
pub mod walker;

pub use archive::Archive;
pub use detect::detect_bytes;
pub use error::{Error, Result};
pub use selection::{extract_selected, fnmatch, select_files, select_filter};
pub use walker::{extract_once, extract_recursive, ExtractedFile};
