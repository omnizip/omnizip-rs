//! CHM (Compiled HTML Help / ITSF) reader, ported from
//! `lib/omnizip/formats/chm/{parser,decompressor}.rb`.
//!
//! The ITSF header points at two header sections (file length and the
//! `ITSP` directory header) plus the content section. The directory's
//! `PMGL` chunks hold length-prefixed file entries (`ENCINT` fields);
//! section-1 files live in an LZX-compressed content stream described by
//! `ControlData` and a `ResetTable` (or `SpanInfo`).

pub mod writer;

use crate::cab::lzx::LzxDecoder;
use crate::format_support::error::{Error, Result};

/// ITSF header GUID 1.
pub const GUID1: [u8; 16] = [
    0x10, 0xFD, 0x01, 0x7C, 0xAA, 0x7B, 0xD0, 0x11, 0x9E, 0x0C, 0x00, 0xA0, 0xC9, 0x22, 0xE6, 0xEC,
];
/// ITSF header GUID 2.
pub const GUID2: [u8; 16] = [
    0x11, 0xFD, 0x01, 0x7C, 0xAA, 0x7B, 0xD0, 0x11, 0x9E, 0x0C, 0x00, 0xA0, 0xC9, 0x22, 0xE6, 0xEC,
];

/// System file holding the LZX-compressed content stream.
pub const CONTENT_NAME: &str = "::DataSpace/Storage/MSCompressed/Content";
/// System file holding LZXC control data.
pub const CONTROL_NAME: &str = "::DataSpace/Storage/MSCompressed/ControlData";
/// System file holding the uncompressed span length.
pub const SPANINFO_NAME: &str = "::DataSpace/Storage/MSCompressed/SpanInfo";
/// System file holding the LZX reset table.
pub const RTABLE_NAME: &str = "::DataSpace/Storage/MSCompressed/Transform/\
{7FC28940-9D31-11D0-9B27-00A0C91E9C7C}/InstanceData/ResetTable";

const LZX_FRAME_SIZE: u64 = 32_768;
const ITSF_HEADER_SIZE: usize = 56;
const HEADER_SECTION_TABLE_SIZE: usize = 40;
const HEADER_SECTION0_SIZE: usize = 24;
const HEADER_SECTION1_SIZE: usize = 84;

/// One CHM directory entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChmFile {
    /// Entry name as stored in the PMGL chunk.
    pub filename: String,
    /// Section id: 0 = uncompressed content, 1 = LZX-compressed content.
    pub section: u32,
    /// Offset within the section content.
    pub offset: u64,
    /// Uncompressed length.
    pub length: u64,
    /// Whether this is a `::DataSpace/...` system file.
    pub is_system: bool,
}

/// Parsed CHM archive.
#[derive(Debug, Clone)]
pub struct Chm {
    /// ITSF header version.
    pub version: u32,
    /// ITSF header timestamp.
    pub timestamp: u32,
    /// Language id from the ITSF header.
    pub language: u32,
    /// File length from header section 0.
    pub length: u64,
    /// Offset of the `ITSP` directory header.
    pub dir_offset: usize,
    /// Directory chunk size.
    pub chunk_size: usize,
    /// Directory density.
    pub density: u32,
    /// Directory depth.
    pub depth: u32,
    /// PMGI index root chunk (`-1` when absent).
    pub index_root: i32,
    /// First PMGL chunk number.
    pub first_pmgl: u32,
    /// Last PMGL chunk number.
    pub last_pmgl: u32,
    /// Number of directory chunks.
    pub num_chunks: u32,
    /// Offset of the uncompressed content section.
    pub sec0_offset: usize,
    /// Regular directory entries (excluding `::DataSpace/...` system files).
    pub files: Vec<ChmFile>,
    /// System files (`::DataSpace/...`).
    pub system_files: Vec<ChmFile>,
    data: Vec<u8>,
}

fn u16le(data: &[u8], offset: usize) -> Result<u16> {
    data.get(offset..offset + 2)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
        .ok_or(Error::UnexpectedEof { what: "CHM field" })
}

fn u32le(data: &[u8], offset: usize) -> Result<u32> {
    data.get(offset..offset + 4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .ok_or(Error::UnexpectedEof { what: "CHM field" })
}

fn u64le(data: &[u8], offset: usize) -> Result<u64> {
    data.get(offset..offset + 8)
        .map(|b| u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]))
        .ok_or(Error::UnexpectedEof { what: "CHM field" })
}

fn invalid(field: &'static str, value: u32) -> Error {
    Error::InvalidField { field, value }
}

fn read_encint(chunk: &[u8], pos: &mut usize, end: usize) -> Option<u64> {
    let mut result: u64 = 0;
    let mut byte = 0x80u8;
    let mut bytes_read = 0usize;
    while byte & 0x80 != 0 && bytes_read < 9 {
        if *pos >= end {
            return None;
        }
        byte = chunk[*pos];
        *pos += 1;
        result = (result << 7) | u64::from(byte & 0x7F);
        bytes_read += 1;
    }
    if bytes_read == 9 && byte & 0x80 != 0 {
        return None;
    }
    Some(result)
}

fn is_system_name(name: &str) -> bool {
    name.starts_with("::")
}

fn parse_pmgl_chunk(chunk: &[u8]) -> Vec<ChmFile> {
    let mut entries = Vec::new();
    let chunk_end = chunk.len() - 2;
    let Ok(raw_entries) = u16le(chunk, chunk_end) else {
        return entries;
    };
    let mut pos = 20usize;
    for _ in 0..raw_entries {
        if pos >= chunk_end {
            break;
        }
        let Some(name_len) = read_encint(chunk, &mut pos, chunk_end) else {
            break;
        };
        let name_len = name_len as usize;
        if pos.saturating_add(name_len) > chunk_end {
            break;
        }
        let name = &chunk[pos..pos + name_len];
        pos += name_len;
        let (Some(section), Some(offset), Some(length)) = (
            read_encint(chunk, &mut pos, chunk_end),
            read_encint(chunk, &mut pos, chunk_end),
            read_encint(chunk, &mut pos, chunk_end),
        ) else {
            break;
        };
        if name_len < 2 {
            continue;
        }
        if offset == 0 && length == 0 && name.ends_with(b"/") {
            continue;
        }
        if section > 1 {
            continue;
        }
        let filename = String::from_utf8_lossy(name).into_owned();
        let is_system = is_system_name(&filename);
        entries.push(ChmFile {
            filename,
            section: section as u32,
            offset,
            length,
            is_system,
        });
    }
    entries
}

impl Chm {
    /// Parse a CHM archive. The entire file is retained for extraction.
    ///
    /// # Errors
    ///
    /// Returns signature/format errors for malformed headers and a
    /// structure error for truncated input.
    pub fn parse(data: Vec<u8>) -> Result<Self> {
        if data.len() < ITSF_HEADER_SIZE + HEADER_SECTION_TABLE_SIZE {
            return Err(Error::UnexpectedEof {
                what: "ITSF header",
            });
        }
        if &data[0..4] != b"ITSF" {
            return Err(Error::InvalidSignature {
                expected: "ITSF".to_string(),
                got: format!("{:02X?}", &data[0..4]),
            });
        }
        let version = u32le(&data, 4)?;
        let timestamp = u32le(&data, 16)?;
        let language = u32le(&data, 20)?;
        if data[40..56] != GUID1 && data[40..56] != GUID2 {
            return Err(Error::InvalidSignature {
                expected: "CHM GUID".to_string(),
                got: format!("{:02X?}", &data[40..56]),
            });
        }

        let offset_hs0 = u64le(&data, ITSF_HEADER_SIZE)? as usize;
        let offset_hs1 = u64le(&data, ITSF_HEADER_SIZE + 16)? as usize;
        let offset_cs0 = u64le(&data, ITSF_HEADER_SIZE + 32)? as usize;

        let hs0 = data
            .get(offset_hs0..offset_hs0.saturating_add(HEADER_SECTION0_SIZE))
            .ok_or(Error::UnexpectedEof {
                what: "CHM header section 0",
            })?;
        let length = u64le(hs0, 8)?;

        let hs1 = data
            .get(offset_hs1..offset_hs1.saturating_add(HEADER_SECTION1_SIZE))
            .ok_or(Error::UnexpectedEof {
                what: "CHM header section 1",
            })?;
        if &hs1[0..4] != b"ITSP" {
            return Err(Error::InvalidSignature {
                expected: "ITSP".to_string(),
                got: format!("{:02X?}", &hs1[0..4]),
            });
        }
        let chunk_size = u32le(hs1, 16)? as usize;
        let density = u32le(hs1, 20)?;
        let depth = u32le(hs1, 24)?;
        let index_root = i32::from_le_bytes([hs1[28], hs1[29], hs1[30], hs1[31]]);
        let first_pmgl = u32le(hs1, 32)?;
        let last_pmgl = u32le(hs1, 36)?;
        let num_chunks = u32le(hs1, 44)?;
        let dir_offset =
            offset_hs1
                .checked_add(HEADER_SECTION1_SIZE)
                .ok_or(Error::InvalidField {
                    field: "CHM dir_offset",
                    value: 0,
                })?;

        let sec0_offset = if version < 3 {
            dir_offset
                .checked_add(chunk_size.saturating_mul(num_chunks as usize))
                .ok_or(Error::InvalidField {
                    field: "CHM sec0_offset",
                    value: 0,
                })?
        } else {
            offset_cs0
        };

        if sec0_offset as u64 > length {
            return Err(invalid("CHM content section offset", sec0_offset as u32));
        }
        if chunk_size < 20 {
            return Err(invalid("CHM chunk_size", chunk_size as u32));
        }
        if num_chunks == 0 {
            return Err(invalid("CHM num_chunks", 0));
        }
        if num_chunks > 100_000 {
            return Err(invalid("CHM num_chunks", num_chunks));
        }
        if chunk_size > 8192 {
            return Err(invalid("CHM chunk_size", chunk_size as u32));
        }
        if first_pmgl > last_pmgl {
            return Err(invalid("CHM first_pmgl", first_pmgl));
        }
        if index_root != -1 && index_root >= 0 && (index_root as u32) >= num_chunks {
            return Err(invalid("CHM index_root", index_root as u32));
        }

        let mut chm = Self {
            version,
            timestamp,
            language,
            length,
            dir_offset,
            chunk_size,
            density,
            depth,
            index_root,
            first_pmgl,
            last_pmgl,
            num_chunks,
            sec0_offset,
            files: Vec::new(),
            system_files: Vec::new(),
            data,
        };
        chm.read_file_entries()?;
        Ok(chm)
    }

    /// Parse from a borrowed slice (copies the data).
    ///
    /// # Errors
    ///
    /// Same as [`Chm::parse`].
    pub fn from_bytes(data: &[u8]) -> Result<Self> {
        Self::parse(data.to_vec())
    }

    fn read_file_entries(&mut self) -> Result<()> {
        let count = (self.last_pmgl - self.first_pmgl + 1) as usize;
        if count > 100_000 {
            return Err(invalid("CHM PMGL chunk count", count as u32));
        }
        let start = self
            .dir_offset
            .checked_add((self.first_pmgl as usize).saturating_mul(self.chunk_size))
            .ok_or(Error::InvalidField {
                field: "CHM PMGL offset",
                value: 0,
            })?;
        for i in 0..count {
            let off = start + i * self.chunk_size;
            let Some(chunk) = self.data.get(off..off + self.chunk_size) else {
                continue;
            };
            if &chunk[0..4] != b"PMGL" || chunk.len() < 22 {
                continue;
            }
            for file in parse_pmgl_chunk(chunk) {
                if file.is_system {
                    self.system_files.push(file);
                } else {
                    self.files.push(file);
                }
            }
        }
        Ok(())
    }

    /// Find a regular file entry by exact name.
    #[must_use]
    pub fn find(&self, name: &str) -> Option<usize> {
        let trimmed = name.trim_start_matches('/');
        self.files
            .iter()
            .position(|f| f.filename == name || f.filename.trim_start_matches('/') == trimmed)
    }

    fn system_file(&self, name: &str) -> Option<&ChmFile> {
        self.system_files.iter().find(|f| f.filename == name)
    }

    fn read_section0(&self, file: &ChmFile) -> Result<Vec<u8>> {
        if file.section != 0 {
            return Err(invalid("CHM system file section", file.section));
        }
        let start = self
            .sec0_offset
            .checked_add(
                usize::try_from(file.offset).map_err(|_| Error::InvalidField {
                    field: "CHM file offset",
                    value: 0,
                })?,
            )
            .ok_or(Error::InvalidField {
                field: "CHM file offset",
                value: 0,
            })?;
        let len = usize::try_from(file.length).map_err(|_| Error::InvalidField {
            field: "CHM file length",
            value: 0,
        })?;
        let end = start.checked_add(len).ok_or(Error::InvalidField {
            field: "CHM file length",
            value: 0,
        })?;
        self.data
            .get(start..end)
            .map(<[u8]>::to_vec)
            .ok_or(Error::UnexpectedEof {
                what: "CHM section 0 data",
            })
    }

    fn decode_section1(&self) -> Result<Vec<u8>> {
        self.decode_section1_limited(None)
    }

    fn decode_section1_limited(&self, max_output: Option<usize>) -> Result<Vec<u8>> {
        let content = self
            .system_file(CONTENT_NAME)
            .ok_or(invalid("CHM MSCompressed Content", 0))?;
        let control = self
            .system_file(CONTROL_NAME)
            .ok_or(invalid("CHM ControlData", 0))?;
        let control_data = self.read_section0(control)?;
        if control_data.len() != 28 {
            return Err(invalid("CHM ControlData size", control_data.len() as u32));
        }
        if &control_data[4..8] != b"LZXC" {
            return Err(Error::InvalidSignature {
                expected: "LZXC".to_string(),
                got: format!("{:02X?}", &control_data[4..8]),
            });
        }
        let version = u32le(&control_data, 8)?;
        let mut reset_interval = u64::from(u32le(&control_data, 12)?);
        let mut window_size = u64::from(u32le(&control_data, 16)?);
        if version == 2 {
            reset_interval *= LZX_FRAME_SIZE;
            window_size *= LZX_FRAME_SIZE;
        } else if version != 1 {
            return Err(invalid("CHM ControlData version", version));
        }
        let window_bits = match window_size {
            0x008000 => 15u32,
            0x010000 => 16,
            0x020000 => 17,
            0x040000 => 18,
            0x080000 => 19,
            0x100000 => 20,
            0x200000 => 21,
            other => return Err(invalid("CHM LZX window size", other as u32)),
        };
        if reset_interval == 0 || reset_interval % LZX_FRAME_SIZE != 0 {
            return Err(invalid("CHM reset interval", reset_interval as u32));
        }

        // ResetTable entries are compressed offsets at frame boundaries
        // (one per frame, plus the stream end); each reset interval is an
        // independent LZX stream. SpanInfo-only files are one stream.
        let (uncomp_len, reset_offsets) = if let Some(rtable) = self.system_file(RTABLE_NAME) {
            let data = self.read_section0(rtable)?;
            if data.len() < 40 {
                return Err(invalid("CHM ResetTable length", data.len() as u32));
            }
            let frame_len = u64le(&data, 32)?;
            if frame_len != LZX_FRAME_SIZE {
                return Err(invalid("CHM ResetTable frame_len", frame_len as u32));
            }
            let uncomp_len = u64le(&data, 16)?;
            let num_entries = u32le(&data, 4)? as usize;
            let entry_size = u32le(&data, 8)? as usize;
            let table_offset = u32le(&data, 12)? as usize;
            let mut offsets = Vec::with_capacity(num_entries.min(data.len()));
            for index in 0..num_entries {
                let entry_offset =
                    table_offset
                        .checked_add(index * entry_size)
                        .ok_or(Error::UnexpectedEof {
                            what: "CHM ResetTable entry",
                        })?;
                let value = match entry_size {
                    4 => u64::from(u32le(&data, entry_offset)?),
                    8 => u64le(&data, entry_offset)?,
                    other => return Err(invalid("CHM ResetTable entry size", other as u32)),
                };
                let value = usize::try_from(value).map_err(|_| Error::InvalidField {
                    field: "CHM ResetTable offset",
                    value: 0,
                })?;
                offsets.push(value);
            }
            (uncomp_len, Some(offsets))
        } else if let Some(span) = self.system_file(SPANINFO_NAME) {
            let data = self.read_section0(span)?;
            if data.len() != 8 {
                return Err(invalid("CHM SpanInfo size", data.len() as u32));
            }
            let len = u64le(&data, 0)?;
            if len == 0 {
                return Err(invalid("CHM SpanInfo length", 0));
            }
            (len, None)
        } else {
            return Err(invalid("CHM ResetTable/SpanInfo", 0));
        };

        let content_data = self.read_section0(content)?;
        let output_len = usize::try_from(uncomp_len).map_err(|_| Error::InvalidField {
            field: "CHM uncompressed length",
            value: 0,
        })?;
        if output_len == 0 {
            return Ok(Vec::new());
        }
        if let Some(limit) = max_output {
            if output_len > limit {
                return Err(Error::Parse(format!(
                    "CHM section 1 declares {output_len} bytes, over the {limit}-byte read limit"
                )));
            }
        }
        let reset_frames = (reset_interval / LZX_FRAME_SIZE) as usize;
        match reset_offsets {
            Some(offsets) if offsets.len() > 1 => {
                let step = reset_frames.max(1);
                let chunk_limit = (reset_frames * LZX_FRAME_SIZE as usize).max(1);
                let mut out = Vec::with_capacity(output_len.min(64 * 1024));
                let mut remaining = output_len;
                let mut index = 0usize;
                while remaining > 0 {
                    let start = offsets.get(index).copied().ok_or(Error::UnexpectedEof {
                        what: "CHM ResetTable chunk",
                    })?;
                    let end_index = (index + step).min(offsets.len() - 1);
                    let end = offsets[end_index].min(content_data.len());
                    if start >= end {
                        return Err(invalid("CHM ResetTable chunk", start as u32));
                    }
                    let chunk_output = remaining.min(chunk_limit);
                    let mut decoder = LzxDecoder::new(
                        &content_data[start..end],
                        window_bits,
                        0,
                        chunk_output,
                        false,
                    )?;
                    let decoded = decoder.decode_folder()?;
                    if decoded.len() != chunk_output {
                        return Err(invalid("CHM LZX chunk length", decoded.len() as u32));
                    }
                    out.extend_from_slice(&decoded);
                    remaining -= chunk_output;
                    index += step;
                }
                Ok(out)
            }
            other => {
                let start = other
                    .and_then(|offsets| offsets.first().copied())
                    .unwrap_or(0);
                let compressed = content_data.get(start..).ok_or(Error::UnexpectedEof {
                    what: "CHM compressed content",
                })?;
                let mut decoder =
                    LzxDecoder::new(compressed, window_bits, reset_frames, output_len, false)?;
                decoder.decode_folder()
            }
        }
    }

    fn extract_entry(
        &self,
        file: &ChmFile,
        cache: &mut Option<Vec<u8>>,
        max_output: Option<usize>,
    ) -> Result<Vec<u8>> {
        if file.length == 0 {
            return Ok(Vec::new());
        }
        if let Some(limit) = max_output {
            if file.length > limit as u64 {
                return Err(Error::Parse(format!(
                    "CHM file '{}' declares {} bytes, over the {limit}-byte read limit",
                    file.filename, file.length
                )));
            }
        }
        match file.section {
            0 => {
                let data = self.read_section0(file)?;
                if let Some(limit) = max_output {
                    if data.len() > limit {
                        return Err(Error::Parse(format!(
                            "CHM file '{}' exceeds the {limit}-byte read limit",
                            file.filename
                        )));
                    }
                }
                Ok(data)
            }
            1 => {
                if cache.is_none() {
                    *cache = Some(self.decode_section1_limited(max_output)?);
                }
                let content = cache.as_ref().expect("cache populated");
                let start = usize::try_from(file.offset).map_err(|_| Error::InvalidField {
                    field: "CHM file offset",
                    value: 0,
                })?;
                let len = usize::try_from(file.length).map_err(|_| Error::InvalidField {
                    field: "CHM file length",
                    value: 0,
                })?;
                let end = start.checked_add(len).ok_or(Error::InvalidField {
                    field: "CHM file length",
                    value: 0,
                })?;
                content
                    .get(start..end)
                    .map(<[u8]>::to_vec)
                    .ok_or(Error::UnexpectedEof {
                        what: "CHM file range",
                    })
            }
            other => Err(invalid("CHM section id", other)),
        }
    }

    /// Extract a regular file by its index in [`Chm::files`].
    ///
    /// # Errors
    ///
    /// Returns an out-of-range error or propagates decode errors.
    pub fn extract_file(&self, index: usize) -> Result<Vec<u8>> {
        self.extract_file_with_limit(index, None)
    }

    /// [`Self::extract_file`] with a hard cap on the decoded section
    /// stream and returned file (`None` keeps legacy unbounded reads).
    pub fn extract_file_with_limit(
        &self,
        index: usize,
        max_output: Option<usize>,
    ) -> Result<Vec<u8>> {
        let file = self.files.get(index).ok_or(Error::OutOfRange {
            kind: "CHM file",
            index,
            count: self.files.len(),
        })?;
        let mut cache = None;
        self.extract_entry(file, &mut cache, max_output)
    }

    /// Visit every regular file in directory order, handing the callback
    /// `(index, metadata, bytes)`. Compressed-section files share one
    /// decoded-section cache and the callback receives a borrowed slice,
    /// so no per-file copy is made; the slice is valid only for the
    /// callback's lifetime. Returning an error aborts the walk.
    ///
    /// # Errors
    ///
    /// Propagates decode errors and any error returned by `visit`.
    pub fn visit_files<F>(&self, mut visit: F) -> Result<()>
    where
        F: FnMut(usize, &ChmFile, &[u8]) -> Result<()>,
    {
        let mut cache: Option<Vec<u8>> = None;
        for (index, file) in self.files.iter().enumerate() {
            if file.length == 0 {
                visit(index, file, &[])?;
                continue;
            }
            let bytes: &[u8] = match file.section {
                0 => {
                    let start = self
                        .sec0_offset
                        .checked_add(usize::try_from(file.offset).map_err(|_| {
                            Error::InvalidField {
                                field: "CHM file offset",
                                value: 0,
                            }
                        })?)
                        .ok_or(Error::InvalidField {
                            field: "CHM file offset",
                            value: 0,
                        })?;
                    let len = usize::try_from(file.length).map_err(|_| Error::InvalidField {
                        field: "CHM file length",
                        value: 0,
                    })?;
                    let end = start.checked_add(len).ok_or(Error::InvalidField {
                        field: "CHM file length",
                        value: 0,
                    })?;
                    self.data.get(start..end).ok_or(Error::UnexpectedEof {
                        what: "CHM section 0 data",
                    })?
                }
                1 => {
                    if cache.is_none() {
                        cache = Some(self.decode_section1()?);
                    }
                    let content = cache.as_ref().expect("cache populated");
                    let start = usize::try_from(file.offset).map_err(|_| Error::InvalidField {
                        field: "CHM file offset",
                        value: 0,
                    })?;
                    let len = usize::try_from(file.length).map_err(|_| Error::InvalidField {
                        field: "CHM file length",
                        value: 0,
                    })?;
                    let end = start.checked_add(len).ok_or(Error::InvalidField {
                        field: "CHM file length",
                        value: 0,
                    })?;
                    content.get(start..end).ok_or(Error::UnexpectedEof {
                        what: "CHM file range",
                    })?
                }
                other => return Err(invalid("CHM section id", other)),
            };
            visit(index, file, bytes)?;
        }
        Ok(())
    }

    /// Extract every regular file in directory order.
    ///
    /// # Errors
    ///
    /// Propagates decode errors.
    pub fn extract_all(&self) -> Result<Vec<(String, Vec<u8>)>> {
        self.extract_all_with_limit(None)
    }

    /// [`Self::extract_all`] with a hard cap on the decoded section
    /// stream (`None` keeps legacy unbounded reads).
    pub fn extract_all_with_limit(
        &self,
        max_output: Option<usize>,
    ) -> Result<Vec<(String, Vec<u8>)>> {
        let mut cache = None;
        let mut out = Vec::with_capacity(self.files.len());
        for file in &self.files {
            let data = self.extract_entry(file, &mut cache, max_output)?;
            out.push((file.filename.clone(), data));
        }
        Ok(out)
    }
}
