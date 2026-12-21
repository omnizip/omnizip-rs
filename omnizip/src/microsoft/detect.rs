//! Format detection for the Microsoft compression family.
//!
//! Signatures mirror the Ruby omnizip::microsoft `FormatDetector`:
//! `MSCF` (CAB), `ITSF` (CHM), `KWAJ`, `SZDD` (two magic variants),
//! `ITOLITLS` (LIT), `ISc(` (InstallShield), `\x3F\x5F`/`\x4C\x4E` (HLP).

use crate::microsoft::error::{Error, Result};

/// The formats this crate recognises by magic bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Format {
    /// Microsoft cabinet (`MSCF`).
    Cab,
    /// Compiled HTML Help (`ITSF`).
    Chm,
    /// Windows Help (`\x3F\x5F` or `\x4C\x4E` prefix).
    Hlp,
    /// Compressed KWAJ file.
    Kwaj,
    /// Compressed SZDD file.
    Szdd,
    /// Microsoft Reader / LIT ebook (`ITOLITLS`).
    Lit,
    /// Offline Address Book patch or container.
    Oab,
    /// InstallShield header (`ISc(`).
    InstallShield,
}

/// Slices that must be present at a known offset for a format.
const SIGNATURES: &[(usize, &[u8], Format)] = &[
    (0, b"MSCF\x00\x00\x00\x00", Format::Cab),
    (0, b"ITSF", Format::Chm),
    (0, b"KWAJ", Format::Kwaj),
    (0, b"SZDD", Format::Szdd),
    (0, b"\x88\xF0\x27\x00", Format::Szdd),
    (0, b"ITOLITLS", Format::Lit),
    (0, b"ISc(", Format::InstallShield),
    (0, b"\x3F\x5F", Format::Hlp),
    (0, b"\x4C\x4E", Format::Hlp),
];

/// Detect the format of `data` (at least 8 bytes are consulted).
pub fn detect_bytes(data: &[u8]) -> Option<Format> {
    if let Some(found) = SIGNATURES
        .iter()
        .find(|(offset, magic, _)| {
            data.len() >= offset + magic.len() && &data[*offset..offset + magic.len()] == *magic
        })
        .map(|(_, _, format)| *format)
    {
        return Some(found);
    }
    // OAB has no text magic: its header is two little-endian version words
    // (major 3, minor 1 for full files or 2 for incremental patches).
    if data.len() >= 8
        && data[0..4] == [3, 0, 0, 0]
        && (data[4..8] == [1, 0, 0, 0] || data[4..8] == [2, 0, 0, 0])
    {
        return Some(Format::Oab);
    }
    None
}

/// Detect the format of a file on disk.
pub fn detect_path(path: impl AsRef<std::path::Path>) -> Result<Format> {
    let data = std::fs::read(path.as_ref())?;
    detect_bytes(&data).ok_or(Error::InvalidSignature {
        expected: "MSCF | ITSF | KWAJ | SZDD | ITOLITLS | ISc( | HLP".to_string(),
        got: data
            .get(..8)
            .map(|b| format!("{b:x?}"))
            .unwrap_or_else(|| "empty".to_string()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_major_formats() {
        assert_eq!(detect_bytes(b"MSCF\0\0\0\0rest"), Some(Format::Cab));
        assert_eq!(detect_bytes(b"ITSF\0\0\0\0rest"), Some(Format::Chm));
        assert_eq!(detect_bytes(b"ITOLITLSrest"), Some(Format::Lit));
        assert_eq!(detect_bytes(b"ISc(rest"), Some(Format::InstallShield));
        assert_eq!(detect_bytes(b"KWAJrest"), Some(Format::Kwaj));
        assert_eq!(detect_bytes(b"SZDDrest"), Some(Format::Szdd));
        assert_eq!(detect_bytes(b"\x88\xF0\x27\x00rest"), Some(Format::Szdd));
        assert_eq!(detect_bytes(b"?_rest"), Some(Format::Hlp));
        assert_eq!(detect_bytes(b"LNrest"), Some(Format::Hlp));
        assert_eq!(detect_bytes(b"xxxx"), None);
    }

    #[test]
    fn detects_oab_version_headers() {
        assert_eq!(detect_bytes(&[3, 0, 0, 0, 1, 0, 0, 0]), Some(Format::Oab));
        assert_eq!(detect_bytes(&[3, 0, 0, 0, 2, 0, 0, 0]), Some(Format::Oab));
        assert_eq!(detect_bytes(&[3, 0, 0, 0, 9, 0, 0, 0]), None);
        assert_eq!(detect_bytes(&[3, 0, 0, 0, 1, 0, 0]), None);
    }
}
