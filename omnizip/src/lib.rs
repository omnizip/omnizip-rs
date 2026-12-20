//! # omnizip
//!
//! Umbrella crate for the omnizip workspace: one dependency, every codec,
//! container, Microsoft format, and nested-archive extractor.
//!
//! Each workspace crate is re-exported under its short name:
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
//! Format crates are available as modules too:
//!
//! - codecs: [`lzma`], [`zstd`], [`brotli`], [`deflate`], [`deflate64`],
//!   [`libdeflate`], [`bzip2`], [`lz4`], [`snappy`], [`ppmd`], [`zpaq`],
//!   [`glza`], [`fsst`], [`ricepp`], [`flac`], [`blosc`]
//! - containers: [`zip`], [`tar`], [`sevenzip`], [`rar`], [`cpio`],
//!   [`iso`], [`xar`], [`rpm`], [`ole`], [`par2`], [`archive_core`]
//! - formats & extraction: [`cabriolet`] (CAB / CHM / HLP / LIT / KWAJ /
//!   SZDD / OAB / InstallShield), [`excavate`] (recursive nested-archive
//!   extraction)
//! - infrastructure: [`codecs`], [`filters`], [`checksum`], [`crypto`],
//!   [`ffi`]

#![forbid(unsafe_code)]
#![warn(clippy::pedantic)]

pub use cabriolet;
pub use excavate;
pub use omnizip_archive_core as archive_core;
pub use omnizip_blosc as blosc;
pub use omnizip_brotli as brotli;
pub use omnizip_bzip2 as bzip2;
pub use omnizip_checksum as checksum;
pub use omnizip_codecs as codecs;
pub use omnizip_cpio as cpio;
pub use omnizip_crypto as crypto;
pub use omnizip_deflate as deflate;
pub use omnizip_deflate64 as deflate64;
pub use omnizip_ffi as ffi;
pub use omnizip_filters as filters;
pub use omnizip_flac as flac;
pub use omnizip_fsst as fsst;
pub use omnizip_glza as glza;
pub use omnizip_iso as iso;
pub use omnizip_libdeflate as libdeflate;
pub use omnizip_lz4 as lz4;
pub use omnizip_lzma as lzma;
pub use omnizip_ole as ole;
pub use omnizip_par2 as par2;
pub use omnizip_ppmd as ppmd;
pub use omnizip_rar as rar;
pub use omnizip_ricepp as ricepp;
pub use omnizip_rpm as rpm;
pub use omnizip_sevenzip as sevenzip;
pub use omnizip_snappy as snappy;
pub use omnizip_tar as tar;
pub use omnizip_xar as xar;
pub use omnizip_zip as zip;
pub use omnizip_zpaq as zpaq;
pub use omnizip_zstd as zstd;

/// The common traits and types for codecs and archive containers.
pub mod prelude {
    pub use omnizip_archive_core::security::SecurityPolicy;
    pub use omnizip_archive_core::{
        ArchiveEntry, ArchiveError, ArchiveReader, ArchiveWriter, EntryKind, NewEntry, WriteOptions,
    };
    pub use omnizip_codecs::{
        Capabilities, Codec, CodecId, CodecRegistry, CompressionLevel, OmnizipError, Options,
        Profile,
    };
}

/// The crate version.
#[must_use]
pub const fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[cfg(test)]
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
