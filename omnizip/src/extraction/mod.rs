//! Recursive archive extraction.
//!
//! Detection → extraction → replace-with-contents → recursion, with the
//! CAB fallback for self-extracting executables. Extractors for
//! CAB and MSI formats delegate to the crate CAB and OLE/MSI modules.

pub mod archive;
pub mod detect;
pub mod error;
pub mod selection;
pub mod walker;

pub use archive::Archive;
pub use detect::detect_bytes;
pub use error::{Error, Result};
pub use selection::{extract_selected, fnmatch, select_files, select_filter};
pub use walker::{
    extract_once, extract_once_with_policy, extract_recursive, extract_recursive_with_policy,
    ExtractedFile,
};
