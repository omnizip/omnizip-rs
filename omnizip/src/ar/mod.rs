//! Unix `ar` archives and Debian `.deb` packages.
//!
//! Covers the common SysV/GNU and BSD variants of the `ar` container:
//! `!<arch>\n` global magic, 60-byte member headers, 2-byte alignment
//! padding, GNU long-name string tables (`//` with `/N` references) and
//! BSD inline long names (`#1/N`). Symbol tables (`/`, `/SYM64/`,
//! `__.SYMDEF*`) are recognised and skipped.
//!
//! A Debian package is an `ar` archive whose members are `debian-binary`,
//! `control.tar.*` and `data.tar.*`. [`DebPackage`] validates that layout
//! and exposes the control/data payloads together with their compression
//! suffix; decompressing and unpacking those tarballs is delegated to the
//! ordinary gzip/xz/zstd/bzip2 and tar modules.
//!
//! Boundaries: thin archives (`!<thin>\n`) are rejected; the writer emits
//! the GNU long-name table when needed and does not synthesize a linker
//! symbol table (`/`), which is valid for `.deb` and data-only archives.
#![forbid(unsafe_code)]

mod deb;
mod reader;
mod writer;

pub use deb::{is_deb, DebPackage};
pub use reader::ArReader;
pub use writer::ArWriter;

/// `ar` global archive signature (`!<arch>\n`).
pub const MAGIC: &[u8; 8] = b"!<arch>\n";
/// Fixed member header length.
pub(crate) const HEADER_SIZE: usize = 60;
/// GNU symbol table member name.
pub(crate) const SYMBOL_TABLE: &[u8] = b"/";
/// GNU 64-bit symbol table member name.
pub(crate) const SYMBOL_TABLE_64: &[u8] = b"/SYM64/";
/// GNU extended filename string table member name.
pub(crate) const STRING_TABLE: &[u8] = b"//";
/// BSD symbol table member name prefix.
pub(crate) const BSD_SYMBOL_TABLE: &[u8] = b"__.SYMDEF";
