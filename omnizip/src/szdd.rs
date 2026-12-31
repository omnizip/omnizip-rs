//! SZDD compressed-file format (`SZDD` / `SZ `), ported from
//! `lib/omnizip/formats/szdd/{parser,decompressor,compressor}.rb`.
//!
//! Two variants share the LZSS codec:
//! - NORMAL (EXPAND.EXE): `SZDD\x88\xF0\x27\x33`, mode `0x41`, missing
//!   filename character, u32 uncompressed size.
//! - QBASIC: `SZ\x20\x88\xF0\x27\x33\xD1`, u32 uncompressed size.

use crate::format_support::error::{Error, Result};
use crate::format_support::lzss::{self, LzssMode};

/// NORMAL (EXPAND.EXE) signature.
pub const SIGNATURE_NORMAL: [u8; 8] = *b"SZDD\x88\xF0\x27\x33";
/// QBASIC signature (`SZ ` + the `\x88\xF0\x27\x33\xD1` tail).
pub const SIGNATURE_QBASIC: [u8; 8] = [0x53, 0x5A, 0x20, 0x88, 0xF0, 0x27, 0x33, 0xD1];

/// Expected compression-mode byte in a NORMAL header.
pub const COMPRESSION_MODE_NORMAL: u8 = 0x41;

/// SZDD header variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SzddFormat {
    /// MS-DOS EXPAND.EXE.
    Normal,
    /// QBasic.
    QBasic,
}

/// Parsed SZDD header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SzddHeader {
    /// Header variant detected from the signature.
    pub format: SzddFormat,
    /// Uncompressed size declared in the header.
    pub length: u32,
    /// Missing filename character (NORMAL only).
    pub missing_char: Option<u8>,
    /// Source filename, when supplied by the caller.
    pub filename: Option<String>,
}

impl SzddHeader {
    /// Byte offset where the compressed stream starts.
    #[must_use]
    pub const fn data_offset(&self) -> usize {
        match self.format {
            SzddFormat::Normal => 14,
            SzddFormat::QBasic => 12,
        }
    }

    /// Whether this is the NORMAL (EXPAND.EXE) variant.
    #[must_use]
    pub const fn normal_format(&self) -> bool {
        matches!(self.format, SzddFormat::Normal)
    }

    /// Expand `compressed_filename` with the missing character, mirroring
    /// `Models::SZDDHeader#suggested_filename`.
    #[must_use]
    pub fn suggested_filename(&self, compressed_filename: &str) -> String {
        if !self.normal_format() {
            return compressed_filename.to_string();
        }
        let Some(missing) = self.missing_char else {
            return compressed_filename.to_string();
        };
        let Some(dot) = compressed_filename.rfind('.') else {
            return compressed_filename.to_string();
        };
        let tail = &compressed_filename[dot + 1..];
        let Some(extension) = tail.strip_suffix('_') else {
            return compressed_filename.to_string();
        };
        if extension.is_empty()
            || !extension
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return compressed_filename.to_string();
        }
        let all_lowercase = !extension.bytes().any(|b| b.is_ascii_uppercase());
        let mut ch = char::from(missing);
        if all_lowercase {
            ch = ch.to_ascii_lowercase();
        } else {
            ch = ch.to_ascii_uppercase();
        }
        format!("{}.{}{}", &compressed_filename[..dot], extension, ch)
    }
}

/// Parse an SZDD header from the start of `data`.
///
/// # Errors
///
/// Returns [`Error::UnexpectedEof`] for truncated headers and
/// [`Error::InvalidSignature`] / [`Error::InvalidField`] for invalid
/// signatures or compression mode.
pub fn parse(data: &[u8]) -> Result<SzddHeader> {
    parse_with_filename(data, None)
}

/// Parse an SZDD header and attach `filename` to it.
///
/// # Errors
///
/// Same as [`parse`].
pub fn parse_with_filename(data: &[u8], filename: Option<&str>) -> Result<SzddHeader> {
    let signature = data.get(..8).ok_or(Error::UnexpectedEof {
        what: "SZDD signature",
    })?;
    if signature == SIGNATURE_NORMAL {
        let rest = data.get(8..14).ok_or(Error::UnexpectedEof {
            what: "SZDD header",
        })?;
        let compression_mode = rest[0];
        if compression_mode != COMPRESSION_MODE_NORMAL {
            return Err(Error::InvalidField {
                field: "SZDD compression mode",
                value: u32::from(compression_mode),
            });
        }
        let missing_char = rest[1];
        let length = u32::from_le_bytes([rest[2], rest[3], rest[4], rest[5]]);
        Ok(SzddHeader {
            format: SzddFormat::Normal,
            length,
            missing_char: Some(missing_char),
            filename: filename.map(str::to_string),
        })
    } else if signature == SIGNATURE_QBASIC {
        let rest = data.get(8..12).ok_or(Error::UnexpectedEof {
            what: "SZDD QBASIC header",
        })?;
        let length = u32::from_le_bytes([rest[0], rest[1], rest[2], rest[3]]);
        Ok(SzddHeader {
            format: SzddFormat::QBasic,
            length,
            missing_char: None,
            filename: filename.map(str::to_string),
        })
    } else {
        Err(Error::InvalidSignature {
            expected: "SZDD".to_string(),
            got: format!("{signature:02X?}"),
        })
    }
}

/// Decompress the SZDD payload after the header.
///
/// # Errors
///
/// Propagates LZSS errors (currently none).
pub fn extract(data: &[u8], header: &SzddHeader) -> Result<Vec<u8>> {
    let offset = header.data_offset();
    let payload = data.get(offset..).ok_or(Error::UnexpectedEof {
        what: "SZDD compressed data",
    })?;
    // The Ruby reference factory forwards `mode:` as a keyword hash to
    // the positional parameter, so both SZDD variants effectively decode
    // with the EXPAND window (offset 16). Mirror that behavior.
    lzss::decompress(payload, LzssMode::Expand, None)
}

/// Parse and decompress in one call.
///
/// # Errors
///
/// Propagates [`parse`] and [`extract`] errors.
pub fn decompress(data: &[u8]) -> Result<(SzddHeader, Vec<u8>)> {
    let header = parse(data)?;
    let out = extract(data, &header)?;
    Ok((header, out))
}

/// Compress `data` into a complete SZDD file.
///
/// `missing_char` is only meaningful for the NORMAL format.
///
/// # Errors
///
/// Errors when `missing_char` is not representable as a single byte
/// (none for the current signature).
pub fn compress(data: &[u8], format: SzddFormat, missing_char: Option<u8>) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    match format {
        SzddFormat::Normal => {
            out.extend_from_slice(&SIGNATURE_NORMAL);
            out.push(COMPRESSION_MODE_NORMAL);
            out.push(missing_char.unwrap_or(0));
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        }
        SzddFormat::QBasic => {
            out.extend_from_slice(&SIGNATURE_QBASIC);
            out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        }
    }
    // Match the Ruby compressor's effective mode (see `extract`).
    out.extend_from_slice(&lzss::compress(data, LzssMode::Expand));
    Ok(out)
}
