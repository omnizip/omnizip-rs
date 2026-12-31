//! Shared support for the top-level archive format modules.
//!
//! The format modules (`cab`, `chm`, `hlp`, `lit`, `kwaj`, `szdd`, `oab` and
//! `installshield`) share error types, format detection and stream helpers.
//! Those shared items live here, while each format remains a top-level module
//! beside `zip`, `tar`, `rar`, `iso`, `xar`, `cpio`, `rpm`, `ole` and the
//! other archive containers.

pub mod detect;
pub mod error;

pub(crate) mod crc32;
pub(crate) mod huffman;
pub(crate) mod lzss;
pub(crate) mod md5;

pub use detect::{detect_format, FormatKind};
pub use error::{Error, Result};

#[cfg(all(feature = "cab", feature = "chm"))]
pub mod streaming;

#[cfg(all(
    feature = "cab",
    feature = "chm",
    feature = "hlp",
    feature = "lit",
    feature = "kwaj",
    feature = "oab",
    feature = "szdd",
    feature = "installshield"
))]
pub mod validator;
