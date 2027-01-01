//! ZIP container — port of `omnizip/formats/zip/` + `omnizip/zip/` on
//! the [`omnizip::archive_core`] traits: local headers, central
//! directory, EOCD (+ ZIP64), methods store(0) / deflate(8) /
//! deflate64(9) / bzip2(12) / lzma(14) / lzfse(99 IPA) / zstd(93; legacy
//! method 20 read) / xz(95) / ppmd(98), deterministic normalization.
//! Method 99 without the WinZip AES 0x9901 extra field is the Apple IPA
//! LZFSE convention (APPNOTE APPENDIX E.7); with 0x9901 it is WinZip AES
//! (whose encrypted payload decrypts to the real method, including method
//! 99 = LZFSE). Method 91 (ZEE) is detected with an explicit
//! `UnsupportedFeature` boundary.
//!
//! # Deterministic packages (IDML / EPUB)
//!
//! [`ZipWriter::package`] is a deterministic package writer for OCF
//! containers: every entry gets the fixed DOS timestamp 1980-01-01
//! 00:00:00 and fixed unix attributes, insertion order is preserved,
//! per-entry methods are supported, and the stored-first `mimetype`
//! rule is enforced. [`ZipWriter::add_mimetype`],
//! [`ZipWriter::add_epub_mimetype`], [`ZipWriter::add_idml_mimetype`],
//! [`ZipWriter::add_package_file`] and
//! [`ZipWriter::add_package_file_with_method`] are the first-class
//! package API — see `docs/zip-packages.md` for the full contract and
//! the Arrolio / IDML / EPUB examples.
//!
//! # Bounded writes
//!
//! [`ZipStreamWriter`] is the bounded-memory streaming counterpart of
//! [`ZipWriter`]: it writes local headers and streams Store/Deflate
//! payloads directly to any `Write + Seek` sink, patches CRC-32 and sizes
//! in place (no data descriptors), retains only per-entry central-
//! directory metadata, and writes the central directory at `finish`.
//! Deterministic normalization and package mode (stored-first
//! `mimetype`) match [`ZipWriter`]. See `docs/zip-packages.md`.
//!
//! # Bounded reads
//!
//! [`ZipReader::from_bytes_with_policy`] /
//! [`ZipStreamReader::new_with_policy`] (and `set_policy`) apply the
//! shared [`SecurityPolicy`](crate::archive_core::security::SecurityPolicy)
//! caps — entry count, per-entry uncompressed size, total uncompressed
//! size, compression ratio, duplicate and traversal rejection — at parse
//! and decode time. Actual decompressed output is bounded inside the
//! decoders (no unbounded preallocation), and streaming entry reads are
//! capped chunk by chunk. The exact limits and errors are documented in
//! `docs/zip-packages.md`.
#![forbid(unsafe_code)]

pub mod aes;
mod reader;
mod stream_writer;
pub(crate) mod writer;
pub mod zee;
pub mod zipcrypto;

pub(crate) use reader::EntryStreamError;
pub use reader::{ZipEntryStream, ZipReader, ZipStreamReader};
pub use stream_writer::ZipStreamWriter;
pub use writer::{parallel_create, ZipMethod, ZipWriter};

/// Media type stored in the first, uncompressed `mimetype` entry of an
/// EPUB 3 / OCF package (exact bytes, no trailing newline).
pub const EPUB_MIMETYPE: &str = "application/epub+zip";
/// Media type stored in the first, uncompressed `mimetype` entry of an
/// IDML (Adobe InDesign Markup Language) package.
pub const IDML_MIMETYPE: &str = "application/vnd.adobe.indesign-idml-package";

pub(crate) const LOCAL_SIG: u32 = 0x0403_4B50;
pub(crate) const CENTRAL_SIG: u32 = 0x0201_4B50;
pub(crate) const EOCD_SIG: u32 = 0x0605_4B50;
pub(crate) const ZIP64_EOCD_SIG: u32 = 0x0606_4B50;
pub(crate) const ZIP64_LOCATOR_SIG: u32 = 0x0706_4B50;
pub(crate) const ZIP64_EXTRA_TAG: u16 = 0x0001;

pub(crate) const METHOD_STORE: u16 = 0;
pub(crate) const METHOD_DEFLATE: u16 = 8;
pub(crate) const METHOD_DEFLATE64: u16 = 9;
pub(crate) const METHOD_BZIP2: u16 = 12;
pub(crate) const METHOD_LZMA: u16 = 14;
pub(crate) const METHOD_ZSTD: u16 = 93;
/// Legacy pre-APPNOTE Zstandard method id; read-only compatibility.
pub(crate) const METHOD_ZSTD_LEGACY: u16 = 20;
/// XZ compressed data (APPNOTE 6.3.x method 95).
pub(crate) const METHOD_XZ: u16 = 95;
/// PPMd version I, rev 1 (APPNOTE 5.10 method 98): a 2-byte parameter
/// word followed by a Ppmd8 (PPMdI rev. 1) stream.
pub(crate) const METHOD_PPMD: u16 = 98;
/// Apple IPA LZFSE (APPNOTE APPENDIX E.7): method 99 WITHOUT the WinZip
/// AES 0x9901 extra field. With the 0x9901 extra the same method code is
/// WinZip AES (`zip::aes::METHOD_AES`, also 99).
pub(crate) const METHOD_LZFSE: u16 = 99;

pub(crate) const FLAG_ENCRYPTED: u16 = 0x0001;
pub(crate) const FLAG_LZMA_EOS: u16 = 0x0002;
pub(crate) const FLAG_UTF8: u16 = 0x0800;

pub(crate) const VERSION_DEFAULT: u16 = 20;
pub(crate) const VERSION_DEFLATE64: u16 = 21;
pub(crate) const VERSION_ZIP64: u16 = 45;
pub(crate) const VERSION_BZIP2: u16 = 46;
pub(crate) const VERSION_LZMA: u16 = 63;
pub(crate) const VERSION_ZSTD: u16 = 2000; // common mapping for 7-zip-style zstd

pub(crate) const ATTR_DIRECTORY: u32 = 0x10;
pub(crate) const UNIX_DIR_MODE: u32 = 0o755 << 16;
pub(crate) const UNIX_FILE_MODE: u32 = 0o644 << 16;
pub(crate) const UNIX_SYMLINK_MODE: u32 = 0o120777 << 16;
pub(crate) const UNIX_EXTRA_FIELD_TAG: u16 = 0x7875;
