//! # omnizip
//!
//! One crate for the whole omnizip engine: compression codecs, archive
//! formats, and recursive archive extraction.
//!
//! ```
//! use omnizip::codecs::{Codec, CompressionLevel};
//! use omnizip::zstd::ZstdCodec;
//!
//! let data = b"hello omnizip";
//! let codec = ZstdCodec::default();
//! let compressed = codec.compress(data, CompressionLevel::new(3)).unwrap();
//! let plain = codec.decompress(&compressed, data.len() as u32).unwrap();
//! assert_eq!(plain, data);
//! ```
//!
//! Modules:
//!
//! - codecs: [`lzma`], [`zstd`], [`brotli`], [`deflate`], [`deflate64`],
//!   [`libdeflate`], [`bzip2`], [`bzip3`], [`lz4`], [`snappy`], [`ppmd`],
//!   [`zpaq`], [`glza`], [`fsst`], [`ricepp`], [`flac`], [`blosc`], [`lzfse`]
//! - archive formats: [`zip`], [`tar`], [`sevenzip`], [`rar`], [`cpio`],
//!   [`ar`] (and `.deb`), [`lha`], [`warc`], [`mtree`], [`iso`], [`xar`],
//!   [`rpm`], [`ole`], [`cab`], [`chm`], [`hlp`], [`lit`], [`kwaj`],
//!   [`szdd`], [`oab`], [`installshield`], [`par2`], [`archive_core`]
//! - extraction: [`extraction`] (recursive archive extraction)
//! - infrastructure: [`codecs`], [`filters`], [`checksum`], [`crypto`],
//!   [`format_support`]
//! - optional async I/O (feature `tokio`, off by default): [`async_io`]

#![forbid(unsafe_code)]
#![warn(clippy::pedantic)]

mod clock;

pub mod format_support;

#[cfg(feature = "ar")]
pub mod ar;
#[cfg(feature = "archive_core")]
pub mod archive_core;
#[cfg(feature = "tokio")]
pub mod async_io;
#[cfg(feature = "blosc")]
pub mod blosc;
#[cfg(feature = "brotli")]
pub mod brotli;
#[cfg(feature = "bzip2")]
pub mod bzip2;
#[cfg(feature = "bzip3")]
pub mod bzip3;
#[cfg(feature = "cab")]
pub mod cab;
#[cfg(feature = "checksum")]
pub mod checksum;
#[cfg(feature = "chm")]
pub mod chm;
#[cfg(feature = "codecs")]
pub mod codecs;
#[cfg(feature = "cpio")]
pub mod cpio;
#[cfg(feature = "crypto")]
pub mod crypto;
#[cfg(feature = "deflate")]
pub mod deflate;
#[cfg(feature = "deflate64")]
pub mod deflate64;
#[cfg(feature = "extraction")]
pub mod extraction;
#[cfg(feature = "filters")]
pub mod filters;
#[cfg(feature = "flac")]
pub mod flac;
#[cfg(feature = "fsst")]
pub mod fsst;
#[cfg(feature = "glza")]
pub mod glza;
#[cfg(feature = "hlp")]
pub mod hlp;
#[cfg(feature = "installshield")]
pub mod installshield;
#[cfg(feature = "iso")]
pub mod iso;
#[cfg(feature = "kwaj")]
pub mod kwaj;
#[cfg(feature = "lha")]
pub mod lha;
#[cfg(feature = "libdeflate")]
pub mod libdeflate;
#[cfg(feature = "lit")]
pub mod lit;
#[cfg(feature = "lz4")]
pub mod lz4;
#[cfg(feature = "lzfse")]
pub mod lzfse;
#[cfg(feature = "lzma")]
pub mod lzma;
#[cfg(feature = "mtree")]
pub mod mtree;
#[cfg(feature = "oab")]
pub mod oab;
#[cfg(feature = "ole")]
pub mod ole;
#[cfg(feature = "par2")]
pub mod par2;
#[cfg(feature = "ppmd")]
pub mod ppmd;
#[cfg(feature = "rar")]
pub mod rar;
#[cfg(feature = "ricepp")]
pub mod ricepp;
#[cfg(feature = "rpm")]
pub mod rpm;
#[cfg(feature = "sevenzip")]
pub mod sevenzip;
#[cfg(feature = "snappy")]
pub mod snappy;
#[cfg(feature = "szdd")]
pub mod szdd;
#[cfg(feature = "tar")]
pub mod tar;
#[cfg(feature = "warc")]
pub mod warc;
#[cfg(feature = "xar")]
pub mod xar;
#[cfg(feature = "zip")]
pub mod zip;
#[cfg(feature = "zpaq")]
pub mod zpaq;
#[cfg(feature = "zstd")]
pub mod zstd;

/// The common traits and types for codecs and archive containers.
pub mod prelude {
    #[cfg(feature = "archive_core")]
    pub use crate::archive_core::security::{
        ExtractionBudget, PathCollisionTracker, SecurityPolicy,
    };
    #[cfg(feature = "archive_core")]
    pub use crate::archive_core::{
        ArchiveEntry, ArchiveError, ArchiveReader, ArchiveWriter, EntryKind, NewEntry, WriteOptions,
    };
    #[cfg(feature = "codecs")]
    pub use crate::codecs::{
        Capabilities, Codec, CodecId, CodecRegistry, CompressionLevel, OmnizipError, Options,
        Profile,
    };
}

/// The crate version.
#[must_use]
pub const fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[cfg(all(test, feature = "zstd"))]
mod tests {
    use crate::codecs::{Codec, CompressionLevel};

    #[test]
    fn facade_roundtrip_zstd() {
        let data = b"hello omnizip umbrella";
        let codec = crate::zstd::ZstdCodec::default();
        let compressed = codec
            .compress(data, CompressionLevel::new(3))
            .expect("compress");
        let plain = codec
            .decompress(&compressed, u32::try_from(data.len()).expect("len"))
            .expect("decompress");
        assert_eq!(plain, data);
    }
}
