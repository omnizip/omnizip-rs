//! CAB binary structures: CFHEADER, CFFOLDER, CFFILE.
//!
//! Wire format per the Microsoft Cabinet Format specification; field
//! names follow the spec / libmspack naming.

/// `MSCF` (the Ruby omnizip::microsoft header reads a 4-byte signature).
pub const SIGNATURE: [u8; 4] = *b"MSCF";

/// Size of the fixed CFHEADER (through `cabinet_index`).
pub const CFHEADER_SIZE: usize = 36;
/// Size of the fixed CFFOLDER (through `type_compress`).
pub const CFFOLDER_SIZE: usize = 8;
/// Size of the fixed CFFILE (through `attribs`).
pub const CFFILE_SIZE: usize = 16;
/// Size of the fixed CFDATA (checksum + sizes).
pub const CFDATA_SIZE: usize = 8;

/// MSZIP sliding window / LZX frame size.
pub const FRAME_SIZE: usize = 32_768;

pub mod flags {
    /// `CFHEADER.flags`: reserved areas present.
    pub const RESERVE_PRESENT: u16 = 0x0004;
    /// `CFHEADER.flags`: previous cabinet linked.
    pub const PREV_CABINET: u16 = 0x0001;
    /// `CFHEADER.flags`: next cabinet linked.
    pub const NEXT_CABINET: u16 = 0x0002;
}

pub mod attribs {
    /// `CFFILE.attribs`: file is read-only.
    pub const READ_ONLY: u16 = 0x0001;
    /// `CFFILE.attribs`: file is hidden.
    pub const HIDDEN: u16 = 0x0002;
    /// `CFFILE.attribs`: file is a system file.
    pub const SYSTEM: u16 = 0x0004;
    /// `CFFILE.attribs`: file was modified since the last backup.
    pub const ARCHIVE: u16 = 0x0020;
    /// `CFFILE.attribs`: file runs after extraction (self-extracting).
    pub const EXECUTE: u16 = 0x0040;
    /// `CFFILE.attribs`: filename is UTF-8 (older writers misuse this).
    pub const UTF8_NAME: u16 = 0x0080;
}

/// Compression method stored in the low bits of `CFFOLDER.type_compress`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CompressionMethod {
    None,
    MsZip,
    Quantum,
    Lzx,
    /// Unrecognized method code: the Ruby parser lists cabinets without
    /// validating the method and fails only on extraction.
    Unknown(u16),
}

impl CompressionMethod {
    /// Decode the method from `type_compress`; unknown codes never fail
    /// at parse time (mirroring the Ruby parser).
    pub fn from_type_compress(type_compress: u16) -> Self {
        match type_compress & 0x000F {
            0 => Self::None,
            1 => Self::MsZip,
            2 => Self::Quantum,
            3 => Self::Lzx,
            code => Self::Unknown(code),
        }
    }

    /// The compression level bits (upper 13 bits of `type_compress`).
    pub fn level_from_type_compress(type_compress: u16) -> u16 {
        type_compress >> 4
    }
}

/// One folder record: a continuous compressed data stream over one method.
#[derive(Debug, Clone)]
pub struct Folder {
    /// Byte offset of the folder's first data block in the archive.
    pub data_start: u32,
    /// Number of data blocks in the folder.
    pub data_blocks: u16,
    /// Raw `type_compress` field (low 3 bits method, upper 13 bits level).
    pub type_compress: u16,
    /// Compression method of the folder.
    pub method: CompressionMethod,
    /// Compression level bits (method-specific meaning).
    pub level: u16,
}

/// One file record: a byte range inside a folder's decompressed stream.
#[derive(Debug, Clone)]
pub struct File {
    /// Uncompressed size in bytes.
    pub size: u32,
    /// Byte offset of the file inside its folder's decompressed stream.
    pub folder_offset: u32,
    /// Raw `CFFILE.folder_index`, including `0xFFFD`-style continuation
    /// markers.
    pub folder_index: u16,
    /// Folder holding this file's data as a concrete index (Ruby
    /// `link_file_to_folder` resolves continuation markers to the
    /// first/last folder at parse time).
    pub folder: u16,
    /// DOS date field (packed).
    pub date: u16,
    /// DOS time field (packed).
    pub time: u16,
    /// Attribute bits (`attribs::*`).
    pub attributes: u16,
    /// File name as stored in the archive.
    pub name: String,
}
