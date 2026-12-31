//! KWAJ compressed-file format, ported from
//! `lib/omnizip/formats/kwaj/{parser,decompressor,compressor}.rb`.
//!
//! 14-byte base header (`KWAJ`, signature2, method, data offset, flags)
//! followed by optional fields selected by the flag bits.

use crate::format_support::error::{Error, Result};
use crate::format_support::lzss::{self, LzssMode};

/// Little-endian first signature word (`"KWAJ"`).
pub const SIGNATURE1: u32 = 0x4A41_574B;
/// Second signature word.
pub const SIGNATURE2: u32 = 0xD127_F088;
/// Fixed base-header size.
pub const HEADER_SIZE: usize = 14;

/// KWAJ compression method codes.
pub mod comp {
    pub const NONE: u16 = 0;
    pub const XOR: u16 = 1;
    pub const SZDD: u16 = 2;
    pub const LZH: u16 = 3;
    pub const MSZIP: u16 = 4;
}

/// KWAJ optional-header flag bits.
pub mod flags {
    pub const HASLENGTH: u16 = 0x01;
    pub const HASUNKNOWN1: u16 = 0x02;
    pub const HASUNKNOWN2: u16 = 0x04;
    pub const HASFILENAME: u16 = 0x08;
    pub const HASFILEEXT: u16 = 0x10;
    pub const HASEXTRATEXT: u16 = 0x20;
}

/// Parsed KWAJ header.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct KwajHeader {
    /// Compression method code (`comp::*`).
    pub comp_type: u16,
    /// Byte offset where the compressed payload starts.
    pub data_offset: u16,
    /// Header flag bits.
    pub headers: u16,
    /// Uncompressed length, when the length field is present.
    pub length: Option<u32>,
    /// Embedded filename (name + extension), when present.
    pub filename: Option<String>,
    /// Extra text blob, when present.
    pub extra: Option<Vec<u8>>,
    /// Length of the extra text blob.
    pub extra_length: usize,
}

impl KwajHeader {
    /// Human-readable compression name (`KWAJHeader#compression_name`).
    #[must_use]
    pub fn compression_name(&self) -> String {
        match self.comp_type {
            comp::NONE => "None".to_string(),
            comp::XOR => "XOR".to_string(),
            comp::SZDD => "SZDD".to_string(),
            comp::LZH => "LZH".to_string(),
            comp::MSZIP => "MSZIP".to_string(),
            other => format!("Unknown ({other})"),
        }
    }

    /// Whether the optional length field is present.
    #[must_use]
    pub const fn has_length(&self) -> bool {
        self.headers & flags::HASLENGTH != 0
    }

    /// Whether the optional filename field is present.
    #[must_use]
    pub const fn has_filename(&self) -> bool {
        self.headers & flags::HASFILENAME != 0
    }

    /// Whether the optional extension field is present.
    #[must_use]
    pub const fn has_file_extension(&self) -> bool {
        self.headers & flags::HASFILEEXT != 0
    }

    /// Whether the optional extra-text field is present.
    #[must_use]
    pub const fn has_extra_text(&self) -> bool {
        self.headers & flags::HASEXTRATEXT != 0
    }
}

fn read_slice<'a>(
    data: &'a [u8],
    cursor: usize,
    count: usize,
    what: &'static str,
) -> Result<&'a [u8]> {
    data.get(cursor..cursor.saturating_add(count))
        .ok_or(Error::UnexpectedEof { what })
}

/// Parse a KWAJ header.
///
/// # Errors
///
/// `UnexpectedEof` for truncated headers, `InvalidSignature` for bad
/// magic, and `UnexpectedEof` for unterminated filename fields (the Ruby
/// parser's `ParseError("Filename not null-terminated")`).
pub fn parse(data: &[u8]) -> Result<KwajHeader> {
    if data.len() < HEADER_SIZE {
        return Err(Error::UnexpectedEof {
            what: "KWAJ header",
        });
    }
    let sig1 = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
    let sig2 = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
    if sig1 != SIGNATURE1 || sig2 != SIGNATURE2 {
        return Err(Error::InvalidSignature {
            expected: "KWAJ".to_string(),
            got: format!("{:02X?}", &data[0..8]),
        });
    }
    let comp_type = u16::from_le_bytes([data[8], data[9]]);
    let data_offset = u16::from_le_bytes([data[10], data[11]]);
    let headers = u16::from_le_bytes([data[12], data[13]]);

    let mut header = KwajHeader {
        comp_type,
        data_offset,
        headers,
        ..KwajHeader::default()
    };
    let mut cursor = HEADER_SIZE;

    if header.has_length() {
        let bytes = read_slice(data, cursor, 4, "length field")?;
        header.length = Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]));
        cursor += 4;
    }

    if headers & flags::HASUNKNOWN1 != 0 {
        let _ = read_slice(data, cursor, 2, "unknown1 field")?;
        cursor += 2;
    }

    if headers & flags::HASUNKNOWN2 != 0 {
        let bytes = read_slice(data, cursor, 2, "unknown2 length")?;
        let length = usize::from(u16::from_le_bytes([bytes[0], bytes[1]]));
        cursor += 2;
        if length > 0 {
            let _ = read_slice(data, cursor, length, "unknown2 data")?;
            cursor += length;
        }
    }

    if header.has_filename() || header.has_file_extension() {
        let mut parts: Vec<String> = Vec::new();
        if header.has_filename() {
            let available = data.len().saturating_sub(cursor).min(9);
            let slice = &data[cursor..cursor + available];
            if slice.is_empty() {
                return Err(Error::UnexpectedEof {
                    what: "filename field",
                });
            }
            let null_pos = slice
                .iter()
                .position(|&b| b == 0)
                .ok_or(Error::UnexpectedEof {
                    what: "filename null terminator",
                })?;
            parts.push(String::from_utf8_lossy(&slice[..null_pos]).into_owned());
            cursor += null_pos + 1;
        }
        if header.has_file_extension() {
            let available = data.len().saturating_sub(cursor).min(4);
            let slice = &data[cursor..cursor + available];
            if slice.is_empty() {
                return Err(Error::UnexpectedEof {
                    what: "file extension field",
                });
            }
            let null_pos = slice
                .iter()
                .position(|&b| b == 0)
                .ok_or(Error::UnexpectedEof {
                    what: "file extension null terminator",
                })?;
            let extension = String::from_utf8_lossy(&slice[..null_pos]);
            if !extension.is_empty() {
                parts.push(format!(".{extension}"));
            }
            cursor += null_pos + 1;
        }
        if !parts.is_empty() {
            header.filename = Some(parts.concat());
        }
    }

    if header.has_extra_text() {
        let bytes = read_slice(data, cursor, 2, "extra text length")?;
        let length = usize::from(u16::from_le_bytes([bytes[0], bytes[1]]));
        cursor += 2;
        if length > 0 {
            let extra = read_slice(data, cursor, length, "extra text data")?;
            header.extra = Some(extra.to_vec());
            header.extra_length = length;
        }
    }

    Ok(header)
}

/// Decompress a KWAJ payload using its header.
///
/// # Errors
///
/// `UnsupportedMethod` for LZH and MSZIP payloads (mirroring the Ruby
/// decompressor's unimplemented LZH path).
pub fn extract(data: &[u8], header: &KwajHeader) -> Result<Vec<u8>> {
    let offset = usize::from(header.data_offset);
    let payload = data.get(offset..).ok_or(Error::UnexpectedEof {
        what: "KWAJ compressed data",
    })?;
    match header.comp_type {
        comp::NONE => Ok(payload.to_vec()),
        comp::XOR => Ok(payload.iter().map(|b| b ^ 0xFF).collect()),
        comp::SZDD => lzss::decompress(payload, LzssMode::Expand, None),
        comp::LZH => Err(Error::UnsupportedMethod {
            method: "KWAJ LZH",
            code: comp::LZH,
        }),
        comp::MSZIP => Err(Error::UnsupportedMethod {
            method: "KWAJ MSZIP",
            code: comp::MSZIP,
        }),
        other => Err(Error::UnsupportedMethod {
            method: "KWAJ",
            code: other,
        }),
    }
}

/// Parse and decompress in one call.
///
/// # Errors
///
/// Propagates [`parse`] and [`extract`] errors.
pub fn decompress(data: &[u8]) -> Result<(KwajHeader, Vec<u8>)> {
    let header = parse(data)?;
    let out = extract(data, &header)?;
    Ok((header, out))
}

/// Compression method used when writing a KWAJ file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KwajCompression {
    None,
    Xor,
    Szdd,
}

impl KwajCompression {
    const fn code(self) -> u16 {
        match self {
            Self::None => comp::NONE,
            Self::Xor => comp::XOR,
            Self::Szdd => comp::SZDD,
        }
    }
}

/// Options for [`compress`].
#[derive(Debug, Clone)]
pub struct KwajOptions {
    /// Compression method (defaults to SZDD, like the Ruby compressor).
    pub compression: KwajCompression,
    /// Emit the optional uncompressed-length field.
    pub include_length: bool,
    /// Original filename to embed (split into name + extension).
    pub filename: Option<String>,
    /// Extra text blob to embed.
    pub extra_data: Option<Vec<u8>>,
}

impl Default for KwajOptions {
    fn default() -> Self {
        Self {
            compression: KwajCompression::Szdd,
            include_length: false,
            filename: None,
            extra_data: None,
        }
    }
}

fn split_filename(filename: &str) -> (String, Option<String>) {
    let basename = filename.rsplit(['/', '\\']).next().unwrap_or(filename);
    if let Some(dot) = basename.rfind('.') {
        let name = &basename[..dot];
        let ext = &basename[dot + 1..];
        (
            name.to_string(),
            if ext.is_empty() {
                None
            } else {
                Some(ext.to_string())
            },
        )
    } else {
        (basename.to_string(), None)
    }
}

/// Compress `data` into a complete KWAJ file.
///
/// # Errors
///
/// Propagates LZSS errors.
pub fn compress(data: &[u8], options: &KwajOptions) -> Result<Vec<u8>> {
    let mut flags = 0u16;
    if options.include_length {
        flags |= flags::HASLENGTH;
    }
    let (name_part, ext_part) = match &options.filename {
        Some(name) => split_filename(name),
        None => (String::new(), None),
    };
    let has_name = options.filename.is_some();
    if has_name {
        flags |= flags::HASFILENAME;
    }
    if ext_part.is_some() {
        flags |= flags::HASFILEEXT;
    }
    if options.extra_data.is_some() {
        flags |= flags::HASEXTRATEXT;
    }

    let name_field: Option<String> = if has_name {
        Some(name_part.chars().take(8).collect())
    } else {
        None
    };
    let ext_field: Option<String> = ext_part.as_deref().map(|e| e.chars().take(3).collect());

    let mut data_offset = HEADER_SIZE;
    if options.include_length {
        data_offset += 4;
    }
    if let Some(name) = &name_field {
        data_offset += name.len() + 1;
    }
    if let Some(ext) = &ext_field {
        data_offset += ext.len() + 1;
    }
    if let Some(extra) = &options.extra_data {
        data_offset += 2 + extra.len();
    }

    let mut out = Vec::new();
    out.extend_from_slice(&SIGNATURE1.to_le_bytes());
    out.extend_from_slice(&SIGNATURE2.to_le_bytes());
    out.extend_from_slice(&options.compression.code().to_le_bytes());
    out.extend_from_slice(&(data_offset as u16).to_le_bytes());
    out.extend_from_slice(&flags.to_le_bytes());
    if options.include_length {
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    }
    if let Some(name) = &name_field {
        out.extend_from_slice(name.as_bytes());
        out.push(0);
    }
    if let Some(ext) = &ext_field {
        out.extend_from_slice(ext.as_bytes());
        out.push(0);
    }
    if let Some(extra) = &options.extra_data {
        out.extend_from_slice(&(extra.len() as u16).to_le_bytes());
        out.extend_from_slice(extra);
    }
    debug_assert_eq!(out.len(), data_offset);

    match options.compression {
        KwajCompression::None => out.extend_from_slice(data),
        KwajCompression::Xor => out.extend(data.iter().map(|b| b ^ 0xFF)),
        KwajCompression::Szdd => out.extend_from_slice(&lzss::compress(data, LzssMode::Expand)),
    }
    Ok(out)
}
