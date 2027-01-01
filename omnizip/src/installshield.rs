//! InstallShield 5+ cabinet-set reader, ported from
//! `lib/omnizip/formats/installshield/{parser,volume_reader,decompressor,compression,chunked_stream}.rb`
//! and `lib/omnizip/formats/models/installshield.rb`.
//!
//! An InstallShield cabinet set is a header file (`data1.hdr`) describing
//! directories, components, file groups and files, plus one or more volume
//! files (`data1.cab`, `data2.cab`, …) holding the payloads. Volume headers
//! describe the first and last file each volume carries; split files span
//! consecutive volumes. Files are stored, MSZIP-framed (length-prefixed raw
//! DEFLATE chunks), LZX-compressed (continuous stream framed the same way)
//! and optionally obfuscated with a rolling XOR/rotate/subtract transform.

use std::collections::HashSet;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::format_support::error::{Error, Result};
use crate::format_support::md5::Md5;

/// InstallShield header/volume signature (`ISc(`).
pub const SIGNATURE: u32 = 0x2863_5349;
/// Maximum file groups a component may declare.
pub const MAX_FILE_GROUP_COUNT: usize = 71;
/// Maximum component slots in the cab descriptor.
pub const MAX_COMPONENT_COUNT: usize = 71;
/// Oldest supported major version.
pub const MIN_MAJOR_VERSION: u32 = 5;
/// Newest supported major version.
pub const MAX_MAJOR_VERSION: u32 = 19;
/// Volume header size for version 5.
pub const VOLUME_HEADER_SIZE_V5: usize = 40;
/// Volume header size for version 6+.
pub const VOLUME_HEADER_SIZE_V6: usize = 64;
/// File descriptor size for version 5.
pub const FILE_DESCRIPTOR_SIZE_V5: usize = 0x3A;
/// File descriptor size for version 6+.
pub const FILE_DESCRIPTOR_SIZE_V6: usize = 0x57;
/// File is split across volumes.
pub const FILE_SPLIT: u16 = 0x0001;
/// File payload is obfuscated.
pub const FILE_OBFUSCATED: u16 = 0x0002;
/// File payload is compressed.
pub const FILE_COMPRESSED: u16 = 0x0004;
/// File descriptor is marked invalid.
pub const FILE_INVALID: u16 = 0x0008;
/// No link.
pub const LINK_NONE: u8 = 0;
/// Links to the previous file.
pub const LINK_PREV: u8 = 1;
/// Links to the next file.
pub const LINK_NEXT: u8 = 2;
/// Links both ways.
pub const LINK_BOTH: u8 = 3;
/// Compression type: stored.
pub const COMP_STORED: u8 = 0;
/// Compression type: MSZIP (length-prefixed DEFLATE chunks).
pub const COMP_MSZIP: u8 = 1;
/// Compression type: LZX.
pub const COMP_LZX: u8 = 2;
/// Size of the little-endian chunk length prefix.
pub const CHUNK_PREFIX_SIZE: usize = 2;

const FILE_GROUP_OFFSETS_OFFSET: usize = 0x3E;
const COMPONENT_OFFSETS_OFFSET: usize = 0x15A;
const CAB_DESCRIPTOR_FIXED_SIZE: usize = 0x276;
const MAX_HEADER_SIZE: u64 = 64 * 1024 * 1024;
const MAX_FILE_COUNT: u32 = 1_000_000;
const MAX_DIRECTORY_COUNT: u32 = 100_000;
const MAX_STRING_LENGTH: usize = 4096;
const MAX_LIST_NODES: usize = 10_000;
const MAX_VOLUMES: usize = 10_000;
const DEFAULT_CHUNK_SIZE: usize = 64 * 1024;
const NO_LAST_FILE_OFFSET: u64 = 0x7FFF_FFFF;

fn parse_err(message: impl Into<String>) -> Error {
    Error::Parse(message.into())
}

fn read_u16(data: &[u8], offset: usize) -> Result<u16> {
    data.get(offset..offset + 2)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
        .ok_or_else(|| parse_err("InstallShield record is truncated"))
}

fn read_u32(data: &[u8], offset: usize) -> Result<u32> {
    data.get(offset..offset + 4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .ok_or_else(|| parse_err("InstallShield record is truncated"))
}

fn read_i32(data: &[u8], offset: usize) -> Result<i32> {
    data.get(offset..offset + 4)
        .map(|b| i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .ok_or_else(|| parse_err("InstallShield record is truncated"))
}

fn read_u64(data: &[u8], offset: usize) -> Result<u64> {
    data.get(offset..offset + 8)
        .map(|b| u64::from_le_bytes(b.try_into().expect("8 bytes")))
        .ok_or_else(|| parse_err("InstallShield record is truncated"))
}

fn combine64(low: u32, high: u32) -> u64 {
    (u64::from(high) << 32) | u64::from(low)
}

/// The 20-byte common header present at the start of headers and volumes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommonHeader {
    pub signature: u32,
    pub version: u32,
    pub volume_info: u32,
    pub cab_descriptor_offset: u32,
    pub cab_descriptor_size: u32,
}

impl CommonHeader {
    /// Parse the common header, validating the signature and size.
    ///
    /// # Errors
    ///
    /// Returns a parse error when the buffer is too small or the signature
    /// is not `ISc(`.
    pub fn parse(data: &[u8]) -> Result<Self> {
        if data.len() < 20 {
            return Err(parse_err(format!(
                "InstallShield header is too small ({} bytes)",
                data.len()
            )));
        }
        let signature = read_u32(data, 0)?;
        if signature != SIGNATURE {
            return Err(parse_err(format!(
                "Invalid InstallShield signature: 0x{signature:x}"
            )));
        }
        Ok(Self {
            signature,
            version: read_u32(data, 4)?,
            volume_info: read_u32(data, 8)?,
            cab_descriptor_offset: read_u32(data, 12)?,
            cab_descriptor_size: read_u32(data, 16)?,
        })
    }
}

/// Compression type used by InstallShield file payloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Compression {
    /// Uncompressed payload.
    Stored,
    /// Length-prefixed raw DEFLATE chunks.
    MsZip,
    /// LZX stream framed in the same length-prefixed chunks.
    Lzx,
}

impl Compression {
    /// Numeric compression type id.
    #[must_use]
    pub fn id(self) -> u8 {
        match self {
            Self::Stored => COMP_STORED,
            Self::MsZip => COMP_MSZIP,
            Self::Lzx => COMP_LZX,
        }
    }

    /// Human-readable name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Stored => "stored",
            Self::MsZip => "mszip",
            Self::Lzx => "lzx",
        }
    }

    /// Map a numeric compression id.
    #[must_use]
    pub fn from_type(value: u32) -> Option<Self> {
        match value {
            v if v == u32::from(COMP_STORED) => Some(Self::Stored),
            v if v == u32::from(COMP_MSZIP) => Some(Self::MsZip),
            v if v == u32::from(COMP_LZX) => Some(Self::Lzx),
            _ => None,
        }
    }

    /// Coerce a symbolic name (`stored`/`none`/`store`, `mszip`/`deflate`,
    /// `lzx`).
    ///
    /// # Errors
    ///
    /// Returns an unsupported error for unknown names.
    pub fn coerce(value: &str) -> Result<Self> {
        match value.to_ascii_lowercase().as_str() {
            "stored" | "none" | "store" => Ok(Self::Stored),
            "mszip" | "deflate" => Ok(Self::MsZip),
            "lzx" => Ok(Self::Lzx),
            _ => Err(Error::Unsupported {
                what: format!("Unsupported InstallShield compression type: {value:?}"),
            }),
        }
    }
}

/// One install component.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallShieldComponent {
    pub name: String,
    pub file_group_names: Vec<String>,
}

/// A range of files owned by a file group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallShieldFileGroup {
    pub name: String,
    pub first_file: i32,
    pub last_file: i32,
}

impl InstallShieldFileGroup {
    /// Whether the group has no file range.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.first_file < 0 || self.last_file < 0
    }

    /// Number of files in the range.
    #[must_use]
    pub fn file_count(&self) -> usize {
        if self.is_empty() {
            0
        } else {
            (self.last_file - self.first_file + 1).max(0) as usize
        }
    }

    /// Whether a file index falls inside the group.
    #[must_use]
    pub fn includes(&self, index: usize) -> bool {
        !self.is_empty()
            && index as i64 >= i64::from(self.first_file)
            && index as i64 <= i64::from(self.last_file)
    }
}

/// One file described by the InstallShield header.
#[derive(Debug, Clone)]
pub struct InstallShieldFile {
    /// Record index in the header's file table.
    pub index: usize,
    /// Full name (`directory\filename`, or `filename` without a directory).
    pub name: String,
    /// File name without the directory prefix.
    pub filename: String,
    /// Directory string (may be empty).
    pub directory: String,
    pub directory_index: u16,
    pub name_offset: u32,
    pub flags: u16,
    pub expanded_size: u64,
    pub compressed_size: u64,
    pub data_offset: u64,
    pub md5: [u8; 16],
    pub volume: u16,
    pub link_previous: u32,
    pub link_next: u32,
    pub link_flags: u8,
}

impl InstallShieldFile {
    fn new(index: usize) -> Self {
        Self {
            index,
            name: String::new(),
            filename: String::new(),
            directory: String::new(),
            directory_index: 0,
            name_offset: 0,
            flags: 0,
            expanded_size: 0,
            compressed_size: 0,
            data_offset: 0,
            md5: [0u8; 16],
            volume: 1,
            link_previous: 0,
            link_next: 0,
            link_flags: LINK_NONE,
        }
    }

    /// Whether the file is split across volumes.
    #[must_use]
    pub fn is_split(&self) -> bool {
        self.flags & FILE_SPLIT != 0
    }

    /// Whether the payload is obfuscated.
    #[must_use]
    pub fn is_obfuscated(&self) -> bool {
        self.flags & FILE_OBFUSCATED != 0
    }

    /// Whether the payload is compressed.
    #[must_use]
    pub fn is_compressed(&self) -> bool {
        self.flags & FILE_COMPRESSED != 0
    }

    /// Whether the descriptor is marked invalid.
    #[must_use]
    pub fn is_invalid(&self) -> bool {
        self.flags & FILE_INVALID != 0
    }

    /// Whether the descriptor references usable data.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        !self.is_invalid() && self.name_offset > 0 && self.data_offset > 0
    }

    /// Whether this entry points at another file's data.
    #[must_use]
    pub fn is_linked(&self) -> bool {
        self.link_flags & LINK_PREV != 0
    }

    /// Default compression type derived from the compressed flag.
    #[must_use]
    pub fn compression_type(&self) -> Compression {
        if self.is_compressed() {
            Compression::MsZip
        } else {
            Compression::Stored
        }
    }

    /// Compression type name.
    #[must_use]
    pub fn compression_name(&self) -> &'static str {
        self.compression_type().name()
    }

    /// Flags rendered as a comma-separated description.
    #[must_use]
    pub fn flags_description(&self) -> String {
        let mut names = Vec::new();
        if self.is_split() {
            names.push("split");
        }
        if self.is_obfuscated() {
            names.push("obfuscated");
        }
        if self.is_compressed() {
            names.push("compressed");
        }
        if self.is_invalid() {
            names.push("invalid");
        }
        if names.is_empty() {
            "none".to_string()
        } else {
            names.join(", ")
        }
    }
}

/// A parsed InstallShield 5+ cabinet set header.
#[derive(Debug, Clone, Default)]
pub struct InstallShieldCabinet {
    pub header_path: Option<PathBuf>,
    pub version: u32,
    pub major_version: u32,
    pub volume_info: u32,
    pub cab_descriptor_offset: u32,
    pub cab_descriptor_size: u32,
    pub directories: Vec<String>,
    pub components: Vec<InstallShieldComponent>,
    pub file_groups: Vec<InstallShieldFileGroup>,
    /// Valid files in record order.
    pub files: Vec<InstallShieldFile>,
    /// Number of file descriptors in the header (including skipped ones).
    pub raw_file_count: usize,
}

/// One failed file in an `extract_all`/`test_all` run.
#[derive(Debug)]
pub struct FileFailure {
    pub file_index: usize,
    pub error: Error,
}

/// Outcome of extracting every file of a cabinet set.
#[derive(Debug, Default)]
pub struct ExtractStats {
    pub extracted: usize,
    pub failed: usize,
    pub failures: Vec<FileFailure>,
}

/// Outcome of verifying every file of a cabinet set.
#[derive(Debug, Default)]
pub struct TestStats {
    pub tested: usize,
    pub failed: usize,
    pub failures: Vec<FileFailure>,
}

impl InstallShieldCabinet {
    /// Number of valid files.
    #[must_use]
    pub fn file_count(&self) -> usize {
        self.files.len()
    }

    /// Total expanded size of all valid files.
    #[must_use]
    pub fn total_size(&self) -> u64 {
        self.files.iter().map(|f| f.expanded_size).sum()
    }

    /// Directory name by index.
    #[must_use]
    pub fn directory_name(&self, index: usize) -> Option<&str> {
        self.directories.get(index).map(String::as_str)
    }

    /// Valid files not covered by any file group.
    #[must_use]
    pub fn common_data_files(&self) -> Vec<&InstallShieldFile> {
        self.files
            .iter()
            .filter(|file| {
                !self
                    .file_groups
                    .iter()
                    .any(|group| group.includes(file.index))
            })
            .collect()
    }

    /// File group names.
    #[must_use]
    pub fn file_group_names(&self) -> Vec<&str> {
        self.file_groups.iter().map(|g| g.name.as_str()).collect()
    }

    /// Component names.
    #[must_use]
    pub fn component_names(&self) -> Vec<&str> {
        self.components.iter().map(|c| c.name.as_str()).collect()
    }

    /// Directory containing the header file.
    #[must_use]
    pub fn directory(&self) -> PathBuf {
        match &self.header_path {
            Some(path) => match path.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
                _ => PathBuf::from("."),
            },
            None => PathBuf::from("."),
        }
    }

    /// Base name used to derive volume names (`data1.hdr` → `data`).
    #[must_use]
    pub fn volume_prefix(&self) -> String {
        let base = self
            .header_path
            .as_deref()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .unwrap_or("data1.hdr");
        let index = base
            .char_indices()
            .find(|&(_, c)| c == '.' || c.is_ascii_digit())
            .map_or(base.len(), |(i, _)| i);
        let prefix = &base[..index];
        if prefix.is_empty() {
            Path::new(base)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(base)
                .to_string()
        } else {
            prefix.to_string()
        }
    }

    /// Path of a volume (one-based), resolving case-insensitive file names.
    ///
    /// # Errors
    ///
    /// Returns an IO error when no matching volume file exists.
    pub fn volume_path(&self, index: usize) -> Result<PathBuf> {
        let name = format!("{}{index}.cab", self.volume_prefix());
        let expected = self.directory().join(&name);
        if expected.exists() {
            return Ok(expected);
        }
        if let Some(found) = self.find_case_insensitive(&name) {
            return Ok(found);
        }
        Err(Error::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("InstallShield volume not found: {}", expected.display()),
        )))
    }

    /// Number of volumes that currently exist for this set.
    #[must_use]
    pub fn volume_count(&self) -> usize {
        let mut count = 0;
        while self.volume_exists(count + 1) {
            count += 1;
        }
        count
    }

    /// Whether a volume exists.
    #[must_use]
    pub fn volume_exists(&self, index: usize) -> bool {
        let name = format!("{}{index}.cab", self.volume_prefix());
        self.directory().join(&name).exists() || self.find_case_insensitive(&name).is_some()
    }

    fn find_case_insensitive(&self, name: &str) -> Option<PathBuf> {
        let directory = self.directory();
        let target = name.to_ascii_lowercase();
        let entries = std::fs::read_dir(&directory).ok()?;
        for entry in entries.flatten() {
            let file_name = entry.file_name();
            if let Some(text) = file_name.to_str() {
                if text.to_ascii_lowercase() == target {
                    return Some(entry.path());
                }
            }
        }
        None
    }

    fn find_file(&self, file_index: usize) -> Result<&InstallShieldFile> {
        self.files
            .iter()
            .find(|f| f.index == file_index)
            .ok_or(Error::OutOfRange {
                kind: "InstallShield file",
                index: file_index,
                count: self.files.len(),
            })
    }

    /// Extract one file (by descriptor index) to `output_path`.
    ///
    /// # Errors
    ///
    /// Returns structure errors for invalid names, IO errors for volume
    /// failures and checksum errors for MD5 mismatches.
    pub fn extract_file(
        &self,
        file_index: usize,
        output_path: &Path,
        compression: Option<Compression>,
    ) -> Result<u64> {
        let file = self.find_file(file_index)?;
        if output_path.is_dir() {
            return Err(parse_err(format!(
                "Output path is a directory: {}",
                output_path.display()
            )));
        }
        let effective = effective_compression(file, compression).unwrap_or(file.compression_type());
        let mut sink = DigestSink::new();
        read_file_data(self, file, &mut sink, effective, &mut HashSet::new())?;
        if let Some(parent) = output_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        std::fs::write(output_path, &sink.bytes)?;
        Ok(sink.bytes_written())
    }

    /// Extract every valid file into `output_dir`, collecting failures.
    ///
    /// # Errors
    ///
    /// Only fails when the output directory cannot be created; per-file
    /// failures are reported in [`ExtractStats::failures`].
    pub fn extract_all(
        &self,
        output_dir: &Path,
        compression: Option<Compression>,
    ) -> Result<ExtractStats> {
        std::fs::create_dir_all(output_dir)?;
        let mut stats = ExtractStats::default();
        for file in &self.files {
            let path = output_path_for(file, output_dir);
            let outcome = path.and_then(|p| self.extract_file(file.index, &p, compression));
            match outcome {
                Ok(_) => stats.extracted += 1,
                Err(error) => {
                    stats.failed += 1;
                    stats.failures.push(FileFailure {
                        file_index: file.index,
                        error,
                    });
                }
            }
        }
        Ok(stats)
    }

    /// Verify one file (by descriptor index) without writing to disk.
    ///
    /// # Errors
    ///
    /// Returns the same errors as [`Self::extract_file`].
    pub fn test_file(&self, file_index: usize, compression: Option<Compression>) -> Result<u64> {
        let file = self.find_file(file_index)?;
        let effective = effective_compression(file, compression).unwrap_or(file.compression_type());
        let mut sink = DigestSink::new();
        read_file_data(self, file, &mut sink, effective, &mut HashSet::new())?;
        Ok(sink.bytes_written())
    }

    /// Verify every valid file without writing to disk.
    ///
    /// # Errors
    ///
    /// Per-file failures are reported in [`TestStats::failures`].
    pub fn test_all(&self) -> Result<TestStats> {
        let mut stats = TestStats::default();
        for file in &self.files {
            match self.test_file(file.index, None) {
                Ok(_) => stats.tested += 1,
                Err(error) => {
                    stats.failed += 1;
                    stats.failures.push(FileFailure {
                        file_index: file.index,
                        error,
                    });
                }
            }
        }
        Ok(stats)
    }
}

/// Parse an InstallShield header file (`data1.hdr`).
///
/// # Errors
///
/// Returns IO errors reading the file and parse/unsupported errors for
/// malformed or unsupported headers.
pub fn parse_header_file(path: &Path) -> Result<InstallShieldCabinet> {
    let metadata = std::fs::metadata(path)?;
    let size = metadata.len();
    if size == 0 {
        return Err(parse_err(format!(
            "InstallShield header file is empty: {}",
            path.display()
        )));
    }
    if size > MAX_HEADER_SIZE {
        return Err(parse_err(format!(
            "InstallShield header file is too large ({size} bytes, maximum {MAX_HEADER_SIZE}): {}",
            path.display()
        )));
    }
    let data = std::fs::read(path)?;
    parse_header_data(&data, Some(path))
}

/// Parse InstallShield header bytes.
///
/// # Errors
///
/// Returns parse/unsupported errors for malformed or unsupported headers.
pub fn parse_header_data(data: &[u8], header_path: Option<&Path>) -> Result<InstallShieldCabinet> {
    HeaderParser::new(data).parse(header_path)
}

struct HeaderParser<'a> {
    data: &'a [u8],
    major_version: u32,
    desc_base: usize,
    table_base: usize,
    table: Vec<u32>,
}

impl<'a> HeaderParser<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            major_version: 5,
            desc_base: 0,
            table_base: 0,
            table: Vec::new(),
        }
    }

    fn parse(mut self, header_path: Option<&Path>) -> Result<InstallShieldCabinet> {
        let common = CommonHeader::parse(self.data)?;
        self.major_version = determine_major_version(common.version)?;
        let mut cabinet = InstallShieldCabinet {
            header_path: header_path.map(Path::to_path_buf),
            version: common.version,
            major_version: self.major_version,
            volume_info: common.volume_info,
            cab_descriptor_offset: common.cab_descriptor_offset,
            cab_descriptor_size: common.cab_descriptor_size,
            ..InstallShieldCabinet::default()
        };

        let descriptor = self.parse_cab_descriptor(&common)?;
        self.parse_file_table(&descriptor)?;
        self.parse_directories(&descriptor, &mut cabinet)?;
        self.parse_components(&descriptor, &mut cabinet)?;
        self.parse_file_groups(&descriptor, &mut cabinet)?;
        self.parse_files(&descriptor, &mut cabinet)?;
        Ok(cabinet)
    }

    fn parse_cab_descriptor(&mut self, common: &CommonHeader) -> Result<CabDescriptor> {
        if common.cab_descriptor_size == 0 {
            return Err(parse_err(
                "File contains no InstallShield cab descriptor; pass the header file (data1.hdr), not a data volume",
            ));
        }
        self.desc_base = common.cab_descriptor_offset as usize;
        self.validate_range(self.desc_base, CAB_DESCRIPTOR_FIXED_SIZE, "cab descriptor")?;
        let d = &self.data[self.desc_base..self.desc_base + CAB_DESCRIPTOR_FIXED_SIZE];

        let mut file_group_offsets = [0u32; MAX_FILE_GROUP_COUNT];
        for (i, slot) in file_group_offsets.iter_mut().enumerate() {
            *slot = read_u32(d, FILE_GROUP_OFFSETS_OFFSET + i * 4)?;
        }
        let mut component_offsets = [0u32; MAX_COMPONENT_COUNT];
        for (i, slot) in component_offsets.iter_mut().enumerate() {
            *slot = read_u32(d, COMPONENT_OFFSETS_OFFSET + i * 4)?;
        }
        let descriptor = CabDescriptor {
            file_table_offset: read_u32(d, 0x0C)?,
            file_table_offset2: read_u32(d, 0x2C)?,
            directory_count: read_u32(d, 0x1C)?,
            file_count: read_u32(d, 0x28)?,
            file_group_offsets,
            component_offsets,
        };
        if descriptor.directory_count > MAX_DIRECTORY_COUNT {
            return Err(parse_err(format!(
                "InstallShield directory count is too large: {}",
                descriptor.directory_count
            )));
        }
        if descriptor.file_count > MAX_FILE_COUNT {
            return Err(parse_err(format!(
                "InstallShield file count is too large: {}",
                descriptor.file_count
            )));
        }
        Ok(descriptor)
    }

    fn parse_file_table(&mut self, descriptor: &CabDescriptor) -> Result<()> {
        self.table_base = self
            .desc_base
            .checked_add(descriptor.file_table_offset as usize)
            .ok_or_else(|| parse_err("InstallShield file table offset overflow"))?;
        let count = descriptor.directory_count as usize + descriptor.file_count as usize;
        if count == 0 {
            return Err(parse_err("InstallShield file table is empty"));
        }
        let bytes = count
            .checked_mul(4)
            .ok_or_else(|| parse_err("InstallShield file table size overflow"))?;
        self.validate_range(self.table_base, bytes, "file table")?;
        let table_data = &self.data[self.table_base..self.table_base + bytes];
        let mut table = Vec::with_capacity(count);
        for chunk in table_data.chunks_exact(4) {
            table.push(u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
        }
        self.table = table;
        Ok(())
    }

    fn parse_directories(
        &self,
        descriptor: &CabDescriptor,
        cabinet: &mut InstallShieldCabinet,
    ) -> Result<()> {
        for index in 0..descriptor.directory_count as usize {
            let offset = self.table[index] as usize;
            let name = if offset == 0 {
                String::new()
            } else {
                self.read_string(self.table_base + offset)?
            };
            cabinet.directories.push(name);
        }
        Ok(())
    }

    fn parse_components(
        &self,
        descriptor: &CabDescriptor,
        cabinet: &mut InstallShieldCabinet,
    ) -> Result<()> {
        for &offset in &descriptor.component_offsets {
            if offset == 0 {
                continue;
            }
            let entries = self.walk_offset_list(offset as usize)?;
            for entry in entries {
                let component = self.build_component(&entry)?;
                cabinet.components.push(component);
            }
        }
        Ok(())
    }

    fn parse_file_groups(
        &self,
        descriptor: &CabDescriptor,
        cabinet: &mut InstallShieldCabinet,
    ) -> Result<()> {
        for &offset in &descriptor.file_group_offsets {
            if offset == 0 {
                continue;
            }
            let entries = self.walk_offset_list(offset as usize)?;
            for entry in entries {
                let group = self.build_file_group(&entry)?;
                cabinet.file_groups.push(group);
            }
        }
        Ok(())
    }

    fn parse_files(
        &self,
        descriptor: &CabDescriptor,
        cabinet: &mut InstallShieldCabinet,
    ) -> Result<()> {
        cabinet.raw_file_count = descriptor.file_count as usize;
        for index in 0..descriptor.file_count as usize {
            let file = if self.major_version <= 5 {
                self.build_file_v5(index, cabinet)?
            } else {
                self.build_file_v6(index, descriptor, cabinet)?
            };
            if let Some(file) = file {
                if file.is_valid() {
                    cabinet.files.push(file);
                }
            }
        }
        Ok(())
    }

    fn walk_offset_list(&self, start_offset: usize) -> Result<Vec<OffsetListEntry>> {
        let mut entries = Vec::new();
        let mut offset = start_offset;
        let mut visited = HashSet::new();
        while offset > 0 {
            if visited.contains(&offset) {
                return Err(parse_err(format!(
                    "InstallShield offset list contains a cycle at 0x{offset:x}"
                )));
            }
            if visited.len() >= MAX_LIST_NODES {
                break;
            }
            visited.insert(offset);
            let offset_abs = self
                .desc_base
                .checked_add(offset)
                .ok_or_else(|| parse_err("InstallShield offset list overflow"))?;
            self.validate_range(offset_abs, 12, "offset list entry")?;
            let data = &self.data[offset_abs..offset_abs + 12];
            let entry = OffsetListEntry {
                name_offset: read_u32(data, 0)?,
                descriptor_offset: read_u32(data, 4)?,
                next_offset: read_u32(data, 8)?,
            };
            offset = entry.next_offset as usize;
            entries.push(entry);
        }
        Ok(entries)
    }

    fn build_component(&self, entry: &OffsetListEntry) -> Result<InstallShieldComponent> {
        let name = self.read_string(self.desc_base + entry.name_offset as usize)?;
        let descriptor_offset = self.desc_base + entry.descriptor_offset as usize;
        let padding = if self.major_version <= 5 { 0x6C } else { 0x6B };
        self.validate_range(descriptor_offset, 4 + padding + 6, "component descriptor")?;
        let record = &self.data[descriptor_offset..descriptor_offset + 4 + padding + 6];
        let file_group_count = read_u16(record, 4 + padding)? as usize;
        let table_offset = read_u32(record, 4 + padding + 2)? as usize;
        if file_group_count > MAX_FILE_GROUP_COUNT {
            return Err(parse_err(format!(
                "Component {name:?} declares too many file groups: {file_group_count}"
            )));
        }
        let table_base = self.desc_base + table_offset;
        let mut names = Vec::with_capacity(file_group_count);
        for i in 0..file_group_count {
            let offset_offset = table_base + i * 4;
            self.validate_range(offset_offset, 4, "file group name table")?;
            let value = read_u32(self.data, offset_offset)?;
            names.push(self.read_string(self.desc_base + value as usize)?);
        }
        Ok(InstallShieldComponent {
            name,
            file_group_names: names,
        })
    }

    fn build_file_group(&self, entry: &OffsetListEntry) -> Result<InstallShieldFileGroup> {
        let name = self.read_string(self.desc_base + entry.name_offset as usize)?;
        let descriptor_offset = self.desc_base + entry.descriptor_offset as usize;
        let padding = if self.major_version <= 5 { 0x48 } else { 0x12 };
        self.validate_range(descriptor_offset, 4 + padding + 8, "file group descriptor")?;
        let record = &self.data[descriptor_offset..descriptor_offset + 4 + padding + 8];
        Ok(InstallShieldFileGroup {
            name,
            first_file: read_i32(record, 4 + padding)?,
            last_file: read_i32(record, 4 + padding + 4)?,
        })
    }

    fn build_file_v5(
        &self,
        index: usize,
        cabinet: &InstallShieldCabinet,
    ) -> Result<Option<InstallShieldFile>> {
        let entry_offset = self.table[cabinet.directories.len() + index] as usize;
        if entry_offset == 0 {
            return Ok(None);
        }
        let offset = self.table_base + entry_offset;
        self.validate_range(offset, FILE_DESCRIPTOR_SIZE_V5, "file descriptor")?;
        let record = &self.data[offset..offset + FILE_DESCRIPTOR_SIZE_V5];
        let mut file = InstallShieldFile::new(index);
        file.name_offset = read_u32(record, 0)?;
        file.directory_index = read_u16(record, 4)?;
        file.flags = read_u16(record, 8)?;
        file.expanded_size = u64::from(read_u32(record, 10)?);
        file.compressed_size = u64::from(read_u32(record, 14)?);
        file.data_offset = u64::from(read_u32(record, 38)?);
        file.md5.copy_from_slice(&record[42..58]);
        file.volume = 1;
        file.link_previous = 0;
        file.link_next = 0;
        file.link_flags = LINK_NONE;
        self.apply_file_name(&mut file, cabinet)?;
        Ok(Some(file))
    }

    fn build_file_v6(
        &self,
        index: usize,
        descriptor: &CabDescriptor,
        cabinet: &InstallShieldCabinet,
    ) -> Result<Option<InstallShieldFile>> {
        let offset = self.table_base
            + descriptor.file_table_offset2 as usize
            + index * FILE_DESCRIPTOR_SIZE_V6;
        self.validate_range(offset, FILE_DESCRIPTOR_SIZE_V6, "file descriptor")?;
        let record = &self.data[offset..offset + FILE_DESCRIPTOR_SIZE_V6];
        let mut file = InstallShieldFile::new(index);
        file.flags = read_u16(record, 0)?;
        file.expanded_size = read_u64(record, 2)?;
        file.compressed_size = read_u64(record, 10)?;
        file.data_offset = read_u64(record, 18)?;
        file.md5.copy_from_slice(&record[26..42]);
        file.name_offset = read_u32(record, 58)?;
        file.directory_index = read_u16(record, 62)?;
        file.link_previous = read_u32(record, 76)?;
        file.link_next = read_u32(record, 80)?;
        file.link_flags = record[84];
        file.volume = read_u16(record, 85)?;
        if file.is_valid() && file.volume == 0 {
            return Err(parse_err(format!(
                "InstallShield file descriptor {index} has an invalid volume number"
            )));
        }
        self.apply_file_name(&mut file, cabinet)?;
        Ok(Some(file))
    }

    fn apply_file_name(
        &self,
        file: &mut InstallShieldFile,
        cabinet: &InstallShieldCabinet,
    ) -> Result<()> {
        if !file.is_valid() || file.name_offset == 0 {
            return Ok(());
        }
        let directory_index = file.directory_index as usize;
        if directory_index >= cabinet.directories.len() {
            return Err(parse_err(format!(
                "InstallShield file descriptor {} references directory {}, but only {} directories exist",
                file.index,
                file.directory_index,
                cabinet.directories.len()
            )));
        }
        file.directory = cabinet.directories[directory_index].clone();
        file.filename = self.read_string(self.table_base + file.name_offset as usize)?;
        file.name = if !file.directory.is_empty() {
            format!("{}\\{}", file.directory, file.filename)
        } else {
            file.filename.clone()
        };
        Ok(())
    }

    fn read_string(&self, offset: usize) -> Result<String> {
        if self.major_version >= 17 {
            self.read_utf16_string(offset)
        } else {
            self.read_legacy_string(offset)
        }
    }

    fn read_legacy_string(&self, offset: usize) -> Result<String> {
        self.validate_range(offset, 1, "string")?;
        let rest = &self.data[offset..];
        let length = rest.iter().position(|&b| b == 0).ok_or_else(|| {
            parse_err(format!("Unterminated InstallShield string at 0x{offset:x}"))
        })?;
        if length > MAX_STRING_LENGTH {
            return Err(parse_err(format!(
                "InstallShield string at 0x{offset:x} is too long"
            )));
        }
        Ok(decode_legacy_bytes(&rest[..length]))
    }

    fn read_utf16_string(&self, offset: usize) -> Result<String> {
        self.validate_range(offset, 2, "UTF-16 string")?;
        let mut position = offset;
        let mut chars = 0usize;
        while position + 2 <= self.data.len() {
            let value = u16::from_le_bytes([self.data[position], self.data[position + 1]]);
            if value == 0 {
                break;
            }
            chars += 1;
            if chars > MAX_STRING_LENGTH {
                return Err(parse_err(format!(
                    "InstallShield UTF-16 string at 0x{offset:x} is too long"
                )));
            }
            position += 2;
        }
        if position + 2 > self.data.len() {
            return Err(parse_err(format!(
                "Unterminated InstallShield UTF-16 string at 0x{offset:x}"
            )));
        }
        let bytes = &self.data[offset..position];
        let units: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        Ok(String::from_utf16_lossy(&units))
    }

    fn validate_range(&self, offset: usize, length: usize, what: &str) -> Result<()> {
        let in_bounds = offset
            .checked_add(length)
            .is_some_and(|end| end <= self.data.len());
        if !in_bounds {
            return Err(parse_err(format!(
                "InstallShield {what} is out of bounds (offset 0x{offset:x}, length {length}, header size {})",
                self.data.len()
            )));
        }
        Ok(())
    }
}

struct CabDescriptor {
    file_table_offset: u32,
    file_table_offset2: u32,
    directory_count: u32,
    file_count: u32,
    file_group_offsets: [u32; MAX_FILE_GROUP_COUNT],
    component_offsets: [u32; MAX_COMPONENT_COUNT],
}

struct OffsetListEntry {
    name_offset: u32,
    descriptor_offset: u32,
    next_offset: u32,
}

fn decode_major_version(version: u32) -> (u32, bool) {
    match version >> 24 {
        1 => ((version >> 12) & 0xF, true),
        2 | 4 => {
            let value = version & 0xFFFF;
            (if value == 0 { 0 } else { value / 100 }, true)
        }
        _ => (0, false),
    }
}

fn determine_major_version(version: u32) -> Result<u32> {
    let (major, recognized) = decode_major_version(version);
    if !recognized {
        return Err(Error::Unsupported {
            what: format!(
                "InstallShield header version word 0x{version:x} is not recognized; supported header versions are {MIN_MAJOR_VERSION} through {MAX_MAJOR_VERSION}"
            ),
        });
    }
    if major < MIN_MAJOR_VERSION {
        return Err(Error::Unsupported {
            what: format!(
                "InstallShield header version {major} is not supported; InstallShield 5 or later is required (versions before 5, including Z/LZ-compressed cabinets, are not supported)"
            ),
        });
    }
    if major > MAX_MAJOR_VERSION {
        return Err(Error::Unsupported {
            what: format!(
                "InstallShield header version {major} is not supported; InstallShield 2010 and later (header versions >= 20) are not supported"
            ),
        });
    }
    Ok(major)
}

fn decode_legacy_bytes(bytes: &[u8]) -> String {
    if let Ok(text) = std::str::from_utf8(bytes) {
        return text.to_string();
    }
    let mut out = String::with_capacity(bytes.len());
    for &byte in bytes {
        let ch = match byte {
            0x80 => '\u{20AC}',
            0x82 => '\u{201A}',
            0x83 => '\u{0192}',
            0x84 => '\u{201E}',
            0x85 => '\u{2026}',
            0x86 => '\u{2020}',
            0x87 => '\u{2021}',
            0x88 => '\u{02C6}',
            0x89 => '\u{2030}',
            0x8A => '\u{0160}',
            0x8B => '\u{2039}',
            0x8C => '\u{0152}',
            0x8E => '\u{017D}',
            0x91 => '\u{2018}',
            0x92 => '\u{2019}',
            0x93 => '\u{201C}',
            0x94 => '\u{201D}',
            0x95 => '\u{2022}',
            0x96 => '\u{2013}',
            0x97 => '\u{2014}',
            0x98 => '\u{02DC}',
            0x99 => '\u{2122}',
            0x9A => '\u{0161}',
            0x9B => '\u{203A}',
            0x9C => '\u{0153}',
            0x9E => '\u{017E}',
            0x9F => '\u{0178}',
            _ => char::from(byte),
        };
        out.push(ch);
    }
    out
}

/// Parsed volume header (v5 and v6+ layouts share this shape).
#[derive(Debug, Clone, Copy)]
pub struct VolumeHeader {
    pub data_offset: u64,
    pub first_file_index: u32,
    pub last_file_index: u32,
    pub first_file_offset: u64,
    pub first_file_size_expanded: u64,
    pub first_file_size_compressed: u64,
    last_file_offset_raw: u64,
    pub last_file_size_expanded: u64,
    pub last_file_size_compressed: u64,
}

impl VolumeHeader {
    /// Last file offset, mapping the all-zero marker to `NO_LAST_FILE_OFFSET`.
    #[must_use]
    pub fn last_file_offset(&self) -> u64 {
        if self.last_file_offset_raw == 0 {
            NO_LAST_FILE_OFFSET
        } else {
            self.last_file_offset_raw
        }
    }

    fn parse(data: &[u8], major_version: u32) -> Result<Self> {
        if major_version <= 5 {
            if data.len() < VOLUME_HEADER_SIZE_V5 {
                return Err(parse_err("InstallShield volume header is truncated"));
            }
            let u = |off: usize| -> u32 {
                u32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]])
            };
            Ok(Self {
                data_offset: u64::from(u(0)),
                first_file_index: u(8),
                last_file_index: u(12),
                first_file_offset: u64::from(u(16)),
                first_file_size_expanded: u64::from(u(20)),
                first_file_size_compressed: u64::from(u(24)),
                last_file_offset_raw: u64::from(u(28)),
                last_file_size_expanded: u64::from(u(32)),
                last_file_size_compressed: u64::from(u(36)),
            })
        } else {
            if data.len() < VOLUME_HEADER_SIZE_V6 {
                return Err(parse_err("InstallShield volume header is truncated"));
            }
            Ok(Self {
                data_offset: combine64(read_u32(data, 0)?, read_u32(data, 4)?),
                first_file_index: read_u32(data, 8)?,
                last_file_index: read_u32(data, 12)?,
                first_file_offset: combine64(read_u32(data, 16)?, read_u32(data, 20)?),
                first_file_size_expanded: combine64(read_u32(data, 24)?, read_u32(data, 28)?),
                first_file_size_compressed: combine64(read_u32(data, 32)?, read_u32(data, 36)?),
                last_file_offset_raw: combine64(read_u32(data, 40)?, read_u32(data, 44)?),
                last_file_size_expanded: combine64(read_u32(data, 48)?, read_u32(data, 52)?),
                last_file_size_compressed: combine64(read_u32(data, 56)?, read_u32(data, 60)?),
            })
        }
    }
}

struct Volume {
    index: usize,
    file: File,
    size: u64,
}

/// Streams one file's bytes across the cabinet volumes.
pub struct VolumeReader<'a> {
    cabinet: &'a InstallShieldCabinet,
    file: InstallShieldFile,
    volume_index: usize,
    volume: Option<Volume>,
    volume_header: Option<VolumeHeader>,
    volume_bytes_left: u64,
    obfuscation_offset: u64,
    closed: bool,
}

impl<'a> VolumeReader<'a> {
    /// Open the starting volume for `file`.
    ///
    /// # Errors
    ///
    /// Returns IO errors for missing volumes and parse errors for corrupt
    /// volume headers or out-of-range data.
    pub fn open(cabinet: &'a InstallShieldCabinet, file: &InstallShieldFile) -> Result<Self> {
        let mut reader = Self {
            cabinet,
            file: file.clone(),
            volume_index: usize::from(file.volume),
            volume: None,
            volume_header: None,
            volume_bytes_left: 0,
            obfuscation_offset: 0,
            closed: false,
        };
        reader.open_initial_volume()?;
        Ok(reader)
    }

    /// Current one-based volume number.
    #[must_use]
    pub fn volume_index(&self) -> usize {
        self.volume_index
    }

    /// Parsed header of the current volume.
    #[must_use]
    pub fn volume_header(&self) -> Option<&VolumeHeader> {
        self.volume_header.as_ref()
    }

    /// Whether the file has been fully consumed and the reader closed.
    #[must_use]
    pub fn end_of_file(&self) -> bool {
        self.volume.is_none() && self.closed
    }

    /// Close the current volume.
    pub fn close(&mut self) {
        self.volume = None;
        self.closed = true;
    }

    fn open_initial_volume(&mut self) -> Result<()> {
        let mut attempts = 0usize;
        loop {
            attempts += 1;
            if attempts > MAX_VOLUMES {
                return Err(parse_err(format!(
                    "InstallShield volume chain is too long for file {}",
                    self.file.index
                )));
            }
            self.open_volume(self.volume_index)?;
            if !self.skip_volume_for_file() {
                break;
            }
            self.volume_index += 1;
        }
        Ok(())
    }

    fn skip_volume_for_file(&self) -> bool {
        let Some(header) = &self.volume_header else {
            return false;
        };
        self.cabinet.major_version <= 5 && self.file.index > header.last_file_index as usize
    }

    fn open_volume(&mut self, index: usize) -> Result<()> {
        self.volume = None;
        let path = self.cabinet.volume_path(index)?;
        let mut file = File::open(&path)?;
        let size = file.metadata()?.len();
        let mut common = [0u8; 20];
        if read_up_to(&mut file, &mut common)? < common.len() {
            return Err(parse_err(format!(
                "InstallShield volume {index} is too small: {}",
                path.display()
            )));
        }
        CommonHeader::parse(&common)?;
        let header_size = if self.cabinet.major_version <= 5 {
            VOLUME_HEADER_SIZE_V5
        } else {
            VOLUME_HEADER_SIZE_V6
        };
        let mut header_data = vec![0u8; header_size];
        if read_up_to(&mut file, &mut header_data)? < header_size {
            return Err(parse_err(format!(
                "InstallShield volume {index} has a truncated header: {}",
                path.display()
            )));
        }
        self.volume_header = Some(VolumeHeader::parse(
            &header_data,
            self.cabinet.major_version,
        )?);
        self.volume = Some(Volume { index, file, size });
        self.volume_index = index;
        self.infer_split_for_v5();
        if let Err(error) = self.position_volume() {
            self.volume = None;
            return Err(error);
        }
        Ok(())
    }

    fn infer_split_for_v5(&mut self) {
        if self.cabinet.major_version > 5 || self.file.is_split() {
            return;
        }
        let Some(header) = self.volume_header else {
            return;
        };
        let last_in_volume = self.file.index + 1 < self.cabinet.raw_file_count
            && self.file.index == header.last_file_index as usize
            && header.last_file_size_compressed != self.file.compressed_size;
        let first_in_volume = self.file.index > 0
            && self.file.index == header.first_file_index as usize
            && header.first_file_size_compressed != self.file.compressed_size;
        if last_in_volume || first_in_volume {
            self.file.flags |= FILE_SPLIT;
        }
    }

    fn position_volume(&mut self) -> Result<()> {
        let (data_offset, expanded, compressed) = if self.file.is_split() {
            self.split_portion()?
        } else {
            (
                self.file.data_offset,
                self.file.expanded_size,
                self.file.compressed_size,
            )
        };
        let bytes = if self.file.is_compressed() {
            compressed
        } else {
            expanded
        };
        let (volume_index, volume_size) = {
            let volume = self.volume.as_mut().ok_or_else(|| {
                parse_err(format!(
                    "InstallShield volume reader is closed for file {}",
                    self.file.index
                ))
            })?;
            (volume.index, volume.size)
        };
        let out_of_bounds = data_offset > volume_size
            || data_offset
                .checked_add(bytes)
                .map_or(true, |end| end > volume_size);
        if out_of_bounds {
            return Err(parse_err(format!(
                "InstallShield file {} data range is out of bounds in volume {volume_index}: offset 0x{data_offset:x}, size {bytes}, volume size {volume_size}",
                self.file.index
            )));
        }
        if bytes > 0 && data_offset >= volume_size {
            return Err(parse_err(format!(
                "InstallShield file {} has no data in volume {volume_index}",
                self.file.index
            )));
        }
        {
            let volume = self.volume.as_mut().expect("volume checked above");
            volume.file.seek(SeekFrom::Start(data_offset))?;
        }
        self.volume_bytes_left = bytes;
        Ok(())
    }

    fn split_portion(&self) -> Result<(u64, u64, u64)> {
        let header = self.volume_header.as_ref().ok_or_else(|| {
            parse_err(format!(
                "InstallShield file {} has no volume header",
                self.file.index
            ))
        })?;
        if self.file.index == header.last_file_index as usize
            && header.last_file_offset() != NO_LAST_FILE_OFFSET
        {
            Ok((
                header.last_file_offset(),
                header.last_file_size_expanded,
                header.last_file_size_compressed,
            ))
        } else if self.file.index == header.first_file_index as usize {
            Ok((
                header.first_file_offset,
                header.first_file_size_expanded,
                header.first_file_size_compressed,
            ))
        } else {
            Err(parse_err(format!(
                "InstallShield file {} is marked split but is neither the first nor the last file in volume {}",
                self.file.index,
                self.volume.as_ref().map_or(0, |v| v.index)
            )))
        }
    }

    fn ensure_volume_data(&mut self) -> Result<()> {
        if self.volume.is_some() && self.volume_bytes_left > 0 {
            return Ok(());
        }
        if self.volume.is_none() {
            return Err(parse_err(format!(
                "InstallShield volume reader is closed for file {}",
                self.file.index
            )));
        }
        self.open_volume(self.volume_index + 1)?;
        if self.volume_bytes_left > 0 {
            return Ok(());
        }
        Err(parse_err(format!(
            "InstallShield file {} has no data in volume {}",
            self.file.index,
            self.volume.as_ref().map_or(0, |v| v.index)
        )))
    }

    fn read_from_volume(&mut self, bytes: usize) -> Result<Vec<u8>> {
        let (index, data) = {
            let volume = self.volume.as_mut().ok_or_else(|| {
                parse_err(format!(
                    "InstallShield volume reader is closed for file {}",
                    self.file.index
                ))
            })?;
            let mut buf = vec![0u8; bytes];
            let got = read_up_to(&mut volume.file, &mut buf)?;
            if got != bytes {
                return Err(parse_err(format!(
                    "Unexpected end of InstallShield volume {}: expected {bytes} bytes, got {got}",
                    volume.index
                )));
            }
            (volume.index, buf)
        };
        let _ = index;
        Ok(data)
    }

    fn read_from_current_volume(&mut self, bytes: usize) -> Result<Vec<u8>> {
        self.ensure_volume_data()?;
        let amount = (bytes as u64).min(self.volume_bytes_left) as usize;
        let mut chunk = self.read_from_volume(amount)?;
        self.volume_bytes_left -= chunk.len() as u64;
        self.deobfuscate(&mut chunk);
        Ok(chunk)
    }

    fn deobfuscate(&mut self, data: &mut [u8]) {
        if !self.file.is_obfuscated() {
            return;
        }
        let mut seed = self.obfuscation_offset;
        for byte in data.iter_mut() {
            let mut value = *byte ^ 0xD5;
            value = value.rotate_right(2);
            value = value.wrapping_sub((seed % 0x47) as u8);
            *byte = value;
            seed += 1;
        }
        self.obfuscation_offset = seed;
    }

    /// Read exactly `bytes` bytes (deobfuscated when required), spanning
    /// volumes when needed.
    ///
    /// # Errors
    ///
    /// Returns parse errors for a zero byte count or truncated volumes.
    pub fn read_exact(&mut self, bytes: usize) -> Result<Vec<u8>> {
        if bytes == 0 {
            return Err(parse_err("InstallShield read size must be positive"));
        }
        let mut data = Vec::with_capacity(bytes);
        while data.len() < bytes {
            let chunk = self.read_from_current_volume(bytes - data.len())?;
            data.extend_from_slice(&chunk);
        }
        Ok(data)
    }

    /// Stream `total` bytes in chunks of at most `chunk_size` bytes.
    ///
    /// # Errors
    ///
    /// Returns parse errors for truncated volumes.
    pub fn each_bytes<F: FnMut(&[u8])>(
        &mut self,
        total: u64,
        chunk_size: usize,
        mut f: F,
    ) -> Result<()> {
        let mut remaining = total;
        while remaining > 0 {
            self.ensure_volume_data()?;
            let amount = remaining.min(chunk_size as u64).min(self.volume_bytes_left) as usize;
            let mut chunk = self.read_from_volume(amount)?;
            self.deobfuscate(&mut chunk);
            self.volume_bytes_left -= chunk.len() as u64;
            remaining -= chunk.len() as u64;
            f(&chunk);
        }
        Ok(())
    }
}

fn read_up_to(file: &mut File, buf: &mut [u8]) -> Result<usize> {
    let mut got = 0usize;
    while got < buf.len() {
        match file.read(&mut buf[got..])? {
            0 => break,
            n => got += n,
        }
    }
    Ok(got)
}

/// InstallShield chunk framing: a sequence of two-byte little-endian length
/// prefixes followed by that many bytes. A zero length followed by the
/// `FF FF` end marker (and nothing left) terminates the stream.
pub struct ChunkedStream<'r, 'c> {
    reader: &'r mut VolumeReader<'c>,
    remaining: u64,
}

impl<'r, 'c> ChunkedStream<'r, 'c> {
    /// Create a chunked view over `compressed_size` bytes of `reader`.
    #[must_use]
    pub fn new(reader: &'r mut VolumeReader<'c>, compressed_size: u64) -> Self {
        Self {
            reader,
            remaining: compressed_size,
        }
    }

    /// Read the next framed chunk, or `None` at end of stream.
    ///
    /// # Errors
    ///
    /// Returns parse errors for malformed chunk framing.
    pub fn read_chunk(&mut self) -> Result<Option<Vec<u8>>> {
        if self.remaining == 0 {
            return Ok(None);
        }
        if self.remaining < CHUNK_PREFIX_SIZE as u64 {
            return Err(parse_err(
                "InstallShield compressed stream ends inside a chunk length",
            ));
        }
        let length_bytes = self.reader.read_exact(CHUNK_PREFIX_SIZE)?;
        self.remaining -= CHUNK_PREFIX_SIZE as u64;
        let length = u64::from(u16::from_le_bytes([length_bytes[0], length_bytes[1]]));
        if length == 0 {
            if self.remaining < CHUNK_PREFIX_SIZE as u64 {
                return Err(parse_err("InstallShield end-of-chunk marker is truncated"));
            }
            let marker = self.reader.read_exact(CHUNK_PREFIX_SIZE)?;
            self.remaining -= CHUNK_PREFIX_SIZE as u64;
            if marker == [0xFF, 0xFF] && self.remaining == 0 {
                return Ok(None);
            }
            return Err(parse_err(
                "InstallShield compressed stream contains an invalid end marker",
            ));
        }
        if length > self.remaining {
            return Err(parse_err(format!(
                "InstallShield chunk length {length} exceeds the remaining compressed size {}",
                self.remaining
            )));
        }
        let data = self.reader.read_exact(length as usize)?;
        self.remaining -= length;
        Ok(Some(data))
    }
}

struct DigestSink {
    digest: Md5,
    bytes: Vec<u8>,
}

impl DigestSink {
    fn new() -> Self {
        Self {
            digest: Md5::new(),
            bytes: Vec::new(),
        }
    }

    fn write(&mut self, data: &[u8]) {
        self.digest.update(data);
        self.bytes.extend_from_slice(data);
    }

    fn bytes_written(&self) -> u64 {
        self.bytes.len() as u64
    }
}

fn effective_compression(
    file: &InstallShieldFile,
    requested: Option<Compression>,
) -> Option<Compression> {
    match requested {
        Some(compression) if file.is_compressed() => Some(compression),
        _ => None,
    }
}

fn read_file_data(
    cabinet: &InstallShieldCabinet,
    file: &InstallShieldFile,
    sink: &mut DigestSink,
    compression: Compression,
    seen: &mut HashSet<usize>,
) -> Result<u64> {
    if file.is_linked() {
        if !seen.insert(file.index) {
            return Err(parse_err(format!(
                "InstallShield file link chain contains a cycle at index {}",
                file.index
            )));
        }
        let target_index = file.link_previous as usize;
        if target_index >= cabinet.raw_file_count {
            return Err(parse_err(format!(
                "InstallShield file {} links to invalid file index {target_index}",
                file.index
            )));
        }
        let target = cabinet
            .files
            .iter()
            .find(|candidate| candidate.index == target_index)
            .ok_or_else(|| {
                parse_err(format!(
                    "InstallShield file {} links to missing file index {target_index}",
                    file.index
                ))
            })?;
        return read_file_data(cabinet, target, sink, compression, seen);
    }

    validate_file_for_extraction(file, compression)?;

    let mut reader = VolumeReader::open(cabinet, file)?;
    match compression {
        Compression::Stored => {
            reader.each_bytes(file.expanded_size, DEFAULT_CHUNK_SIZE, |chunk| {
                sink.write(chunk);
            })?;
        }
        Compression::MsZip => inflate_mszip(&mut reader, file, sink)?,
        Compression::Lzx => inflate_lzx(&mut reader, file, sink)?,
    }
    reader.close();

    if sink.bytes_written() != file.expanded_size {
        return Err(parse_err(format!(
            "InstallShield file {} expanded to {} bytes, expected {}",
            file.index,
            sink.bytes_written(),
            file.expanded_size
        )));
    }
    verify_md5(cabinet, file, sink)?;
    Ok(sink.bytes_written())
}

fn validate_file_for_extraction(file: &InstallShieldFile, compression: Compression) -> Result<()> {
    if !file.is_valid() {
        return Err(parse_err(format!(
            "InstallShield file {} is marked invalid",
            file.index
        )));
    }
    if file.is_compressed() {
        if compression == Compression::Stored {
            return Err(Error::Unsupported {
                what: format!(
                    "InstallShield file {} is marked compressed; stored extraction is not valid",
                    file.index
                ),
            });
        }
    } else if compression != Compression::Stored {
        return Err(Error::Unsupported {
            what: format!(
                "InstallShield file {} is not compressed; compression type {} cannot be applied",
                file.index,
                compression.name()
            ),
        });
    }
    Ok(())
}

fn inflate_mszip(
    reader: &mut VolumeReader<'_>,
    file: &InstallShieldFile,
    sink: &mut DigestSink,
) -> Result<()> {
    if file.compressed_size == 0 {
        return Err(parse_err(format!(
            "InstallShield file {} is marked compressed but has no data",
            file.index
        )));
    }
    let mut stream = ChunkedStream::new(reader, file.compressed_size);
    let mut blocks: Vec<Vec<u8>> = Vec::new();
    while let Some(chunk) = stream.read_chunk()? {
        let mut block = Vec::with_capacity(chunk.len() + 2);
        block.extend_from_slice(b"CK");
        block.extend_from_slice(&chunk);
        blocks.push(block);
    }
    let refs: Vec<&[u8]> = blocks.iter().map(Vec::as_slice).collect();
    let limit = usize::try_from(file.expanded_size).unwrap_or(usize::MAX);
    let decoded = crate::cab::mszip::decode_folder_limited(&refs, limit)?;
    sink.write(&decoded);
    Ok(())
}

fn inflate_lzx(
    reader: &mut VolumeReader<'_>,
    file: &InstallShieldFile,
    sink: &mut DigestSink,
) -> Result<()> {
    if file.compressed_size == 0 {
        return Err(parse_err(format!(
            "InstallShield file {} is marked compressed but has no data",
            file.index
        )));
    }
    let mut stream = ChunkedStream::new(reader, file.compressed_size);
    let mut contiguous = Vec::new();
    while let Some(chunk) = stream.read_chunk()? {
        contiguous.extend_from_slice(&chunk);
    }
    let output_length = usize::try_from(file.expanded_size).map_err(|_| {
        parse_err(format!(
            "InstallShield file {} expanded size is too large",
            file.index
        ))
    })?;
    // `expanded_size` is a declared header field: reject a claim that
    // exceeds any plausible LZX expansion of the compressed payload
    // before the decoder is asked to produce it.
    let compressed_len = contiguous.len() as u64;
    if file.expanded_size > compressed_len.saturating_mul(1024).saturating_add(1 << 20) {
        return Err(parse_err(format!(
            "InstallShield file {} expanded size {} exceeds the compressed payload ratio bound",
            file.index, file.expanded_size
        )));
    }
    let mut decoder = crate::cab::lzx::LzxDecoder::new(&contiguous, 15, 0, output_length, false)?;
    let decoded = decoder.decode_folder()?;
    let take = output_length.min(decoded.len());
    sink.write(&decoded[..take]);
    Ok(())
}

fn verify_md5(
    cabinet: &InstallShieldCabinet,
    file: &InstallShieldFile,
    sink: &DigestSink,
) -> Result<()> {
    if cabinet.major_version < 6 {
        return Ok(());
    }
    if file.md5.iter().all(|&b| b == 0) {
        return Ok(());
    }
    let computed = sink.digest.clone().finalize();
    if computed != file.md5 {
        return Err(parse_err(format!(
            "MD5 checksum failure for InstallShield file {} ({})",
            file.index, file.name
        )));
    }
    Ok(())
}

fn output_path_for(file: &InstallShieldFile, output_dir: &Path) -> Result<PathBuf> {
    let name = &file.name;
    if name.is_empty() {
        return Err(parse_err(format!(
            "InstallShield file {} has no name",
            file.index
        )));
    }
    let normalized = name.replace('\\', "/");
    let parts: Vec<&str> = normalized.split('/').collect();
    let bytes = normalized.as_bytes();
    let drive_prefix = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    let unsafe_path = normalized.starts_with('/') || parts.contains(&"..") || drive_prefix;
    if unsafe_path {
        return Err(parse_err(format!(
            "Unsafe InstallShield file name: {name:?}"
        )));
    }
    let mut path = output_dir.to_path_buf();
    for part in parts {
        if !part.is_empty() {
            path.push(part);
        }
    }
    Ok(path)
}
