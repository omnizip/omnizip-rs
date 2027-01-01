//! Recursive archive extraction.
//!
//! Detection → extraction → replace-with-contents → recursion, with the
//! CAB fallback for self-extracting executables. Extractors for
//! CAB and MSI formats delegate to the crate CAB and OLE/MSI modules.
//!
//! For file-path inputs that should be extracted straight to a
//! directory without materializing the archive or its entries in
//! memory, [`extract_to_dir`] (and its policy/options variants) streams
//! TAR, TAR.GZ, single-file gzip, and ZIP archives through
//! [`streaming`].

pub mod archive;
pub mod detect;
pub mod error;
pub mod selection;
pub mod streaming;
pub mod walker;

pub use archive::Archive;
pub use detect::detect_bytes;
pub use error::{Error, Result};
pub use selection::{extract_selected, fnmatch, select_files, select_filter};
pub use streaming::{
    extract_to_dir, extract_to_dir_with_options, extract_to_dir_with_policy, StreamExtractOptions,
    StreamExtractStats, StreamFormat, DEFAULT_STREAM_BUFFER_SIZE, MAX_SYMLINK_TARGET_BYTES,
    MAX_TAR_METADATA_BYTES,
};
pub use walker::{
    extract_once, extract_once_with_policy, extract_recursive, extract_recursive_with_policy,
    ExtractedFile,
};
