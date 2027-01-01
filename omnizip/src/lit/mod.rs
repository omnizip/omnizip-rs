//! LIT eBook reader, ported from
//! `lib/omnizip/formats/lit/{parser,decompressor}.rb`.
//!
//! A LIT file has a 40-byte primary header followed by piece descriptors
//! pointing at the directory (`IFCM` + `AOLL` chunks), GUIDs, and the
//! DataSpace content. The content offset is the end of the furthest
//! piece; section 0 holds uncompressed files, section 1/2/3 are
//! transform layers named by the `::DataSpace/NameList` entry.
//!
//! DES-encrypted (DRM) sections are recognised and reported as
//! unsupported.

pub mod writer;

use crate::format_support::error::{Error, Result};

/// LIT signature.
pub const SIGNATURE: &[u8] = b"ITOLITLS";

/// `IFCM` tag (`"IFCM"` little-endian).
pub const TAG_IFCM: u32 = 0x4D43_4649;
/// `AOLL` tag (`"AOLL"` little-endian).
pub const TAG_AOLL: u32 = 0x4C4C_4F41;
/// `LZXC` tag (`"LZXC"` little-endian).
pub const TAG_LZXC: u32 = 0x4358_5A4C;

/// DES-encrypt transform GUID.
pub const GUID_DESENCRYPT: &str = "{67F6E4A2-60BF-11D3-8540-00C04F58C3CF}";
/// LZX-compress transform GUID.
pub const GUID_LZXCOMPRESS: &str = "{0A9007C6-4076-11D3-8789-0000F8105754}";

const NAMELIST_PATH: &str = "::DataSpace/NameList";
const MANIFEST_PATH: &str = "/manifest";

/// A piece descriptor from the primary header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LitPiece {
    pub offset: u64,
    pub size: u64,
}

/// One internal directory entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LitDirectoryEntry {
    pub name: String,
    pub section: u32,
    pub offset: u64,
    pub size: u64,
}

/// Parsed directory (`IFCM` chunk collection).
#[derive(Debug, Clone, Default)]
pub struct LitDirectory {
    pub num_chunks: u32,
    pub chunk_size: u32,
    pub entries: Vec<LitDirectoryEntry>,
}

impl LitDirectory {
    /// Find an entry by its internal path.
    #[must_use]
    pub fn find(&self, name: &str) -> Option<&LitDirectoryEntry> {
        self.entries.iter().find(|e| e.name == name)
    }
}

/// Parsed transform-section metadata.
#[derive(Debug, Clone, Default)]
pub struct LitSection {
    /// Section id (index into the NameList).
    pub id: usize,
    /// Section name from `::DataSpace/NameList`.
    pub name: String,
    /// Transform GUIDs in application order.
    pub transforms: Vec<String>,
    /// DES encryption present.
    pub encrypted: bool,
    /// LZX compression present.
    pub compressed: bool,
    /// LZX window size in bits, when parsed.
    pub window_size: Option<u32>,
    /// Uncompressed length from the ResetTable.
    pub uncompressed_length: u64,
    /// Compressed length from the ResetTable.
    pub compressed_length: u64,
    /// Reset interval from the ResetTable.
    pub reset_interval: u32,
    /// Reset-table compressed offsets (after the initial zero entry).
    pub reset_table: Vec<u32>,
}

/// One manifest mapping entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LitManifestMapping {
    pub offset: u32,
    pub internal_name: String,
    pub original_name: String,
    pub content_type: String,
    pub group: usize,
}

/// Parsed manifest.
#[derive(Debug, Clone, Default)]
pub struct LitManifest {
    pub mappings: Vec<LitManifestMapping>,
}

impl LitManifest {
    /// Find the mapping for an internal filename.
    #[must_use]
    pub fn find_by_internal(&self, name: &str) -> Option<&LitManifestMapping> {
        self.mappings.iter().find(|m| m.internal_name == name)
    }
}

/// Listing information for one LIT directory file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LitFileInfo {
    pub internal_name: String,
    pub section: u32,
    pub offset: u64,
    pub size: u64,
    /// Original name from the manifest, when a mapping exists.
    pub original_name: Option<String>,
    /// Content type from the manifest, when a mapping exists.
    pub content_type: Option<String>,
}

/// Parsed LIT file.
#[derive(Debug, Clone)]
pub struct Lit {
    /// Primary header version.
    pub version: u32,
    /// Header GUID.
    pub header_guid: [u8; 16],
    /// Piece descriptors.
    pub pieces: Vec<LitPiece>,
    /// Content section byte offset (after the furthest piece).
    pub content_offset: u64,
    /// Directory from piece 1.
    pub directory: Option<LitDirectory>,
    /// Sections indexed by directory section id.
    pub sections: Vec<Option<LitSection>>,
    /// Manifest mappings.
    pub manifest: Option<LitManifest>,
    /// DRM level (`1` when a DES transform is present).
    pub drm_level: u32,
    data: Vec<u8>,
}

fn u32le(data: &[u8], offset: usize) -> Result<u32> {
    data.get(offset..offset + 4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .ok_or(Error::UnexpectedEof { what: "LIT field" })
}

fn u64le(data: &[u8], offset: usize) -> Result<u64> {
    let lo = u64::from(u32le(data, offset)?);
    let hi = u64::from(u32le(data, offset + 4)?);
    Ok(lo | (hi << 32))
}

fn invalid(field: &'static str, value: u32) -> Error {
    Error::InvalidField { field, value }
}

fn read_encint(data: &[u8], pos: &mut usize, end: usize) -> Option<u64> {
    if *pos >= end {
        return None;
    }
    let mut value = 0u64;
    let mut bytes_read = 0usize;
    loop {
        if *pos >= end {
            return None;
        }
        let byte = data[*pos];
        *pos += 1;
        bytes_read += 1;
        value = (value << 7) | u64::from(byte & 0x7F);
        if byte & 0x80 == 0 {
            break;
        }
        if bytes_read >= 10 {
            return None;
        }
    }
    Some(value)
}

fn format_guid(bytes: &[u8]) -> String {
    if bytes.len() < 16 {
        return String::new();
    }
    let p0 = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let p1 = u16::from_le_bytes([bytes[4], bytes[5]]);
    let p2 = u16::from_le_bytes([bytes[6], bytes[7]]);
    let p3 = u16::from_be_bytes([bytes[8], bytes[9]]);
    let p4: String = bytes[10..16].iter().map(|b| format!("{b:02X}")).collect();
    format!("{{{p0:08X}-{p1:04X}-{p2:04X}-{p3:04X}-{p4}}}")
}

impl Lit {
    /// Parse a LIT file.
    ///
    /// # Errors
    ///
    /// Returns signature/field/EOF errors for malformed input.
    pub fn parse(data: Vec<u8>) -> Result<Self> {
        if data.len() < 40 {
            return Err(Error::UnexpectedEof {
                what: "LIT primary header",
            });
        }
        if &data[0..8] != SIGNATURE {
            return Err(Error::InvalidSignature {
                expected: "ITOLITLS".to_string(),
                got: format!("{:02X?}", &data[0..8]),
            });
        }
        let version = u32le(&data, 8)?;
        if version != 1 {
            return Err(invalid("LIT version", version));
        }
        let num_pieces = u32le(&data, 16)? as usize;
        // Bound the piece table by the data actually available before
        // reserving: a crafted header count must not allocate gigabytes.
        if num_pieces > 1024 {
            return Err(invalid("LIT piece count", num_pieces as u32));
        }
        if 40usize
            .checked_add(num_pieces.saturating_mul(16))
            .map_or(true, |end| end > data.len())
        {
            return Err(Error::UnexpectedEof {
                what: "LIT piece table",
            });
        }
        let mut header_guid = [0u8; 16];
        header_guid.copy_from_slice(&data[24..40]);

        let mut pieces = Vec::with_capacity(num_pieces);
        for i in 0..num_pieces {
            let base = 40 + i * 16;
            let offset_high = u32le(&data, base + 4)?;
            let size_high = u32le(&data, base + 12)?;
            if offset_high != 0 || size_high != 0 {
                return Err(invalid("LIT 64-bit piece values", i as u32));
            }
            pieces.push(LitPiece {
                offset: u64::from(u32le(&data, base)?),
                size: u64::from(u32le(&data, base + 8)?),
            });
        }

        let content_end = pieces
            .iter()
            .map(|p| p.offset.saturating_add(p.size))
            .max()
            .unwrap_or(40 + (num_pieces as u64) * 16);

        let directory = if pieces.len() > 1 {
            let piece = pieces[1];
            let start = usize::try_from(piece.offset).unwrap_or(usize::MAX);
            let len = usize::try_from(piece.size).unwrap_or(0);
            match data.get(start..start.saturating_add(len)) {
                Some(piece_data) => Some(parse_directory(piece_data)?),
                None => {
                    return Err(Error::UnexpectedEof {
                        what: "LIT directory piece",
                    })
                }
            }
        } else {
            None
        };

        let mut lit = Self {
            version,
            header_guid,
            pieces,
            content_offset: content_end,
            directory,
            sections: Vec::new(),
            manifest: None,
            drm_level: 0,
            data,
        };
        lit.parse_sections()?;
        lit.parse_manifest();
        Ok(lit)
    }

    /// Parse from a borrowed slice (copies the data).
    ///
    /// # Errors
    ///
    /// Same as [`Lit::parse`].
    pub fn from_bytes(data: &[u8]) -> Result<Self> {
        Self::parse(data.to_vec())
    }

    fn entry_bytes(&self, entry: &LitDirectoryEntry) -> Result<Vec<u8>> {
        let start = usize::try_from(self.content_offset.saturating_add(entry.offset))
            .map_err(|_| invalid("LIT entry offset", 0))?;
        let len = usize::try_from(entry.size).map_err(|_| invalid("LIT entry size", 0))?;
        let end = start
            .checked_add(len)
            .ok_or_else(|| invalid("LIT entry size", 0))?;
        self.data
            .get(start..end)
            .map(<[u8]>::to_vec)
            .ok_or(Error::UnexpectedEof {
                what: "LIT entry data",
            })
    }

    fn section_names(&self) -> Vec<String> {
        let Some(dir) = &self.directory else {
            return Vec::new();
        };
        let Some(entry) = dir.find(NAMELIST_PATH) else {
            return Vec::new();
        };
        let Ok(data) = self.entry_bytes(entry) else {
            return Vec::new();
        };
        if data.len() < 4 {
            return Vec::new();
        }
        let num_sections = usize::from(u16::from_le_bytes([data[2], data[3]]));
        let mut names = Vec::new();
        let mut pos = 4usize;
        for _ in 0..num_sections {
            let Some(len_b) = data.get(pos..pos + 2) else {
                break;
            };
            let units = usize::from(u16::from_le_bytes([len_b[0], len_b[1]]));
            pos += 2;
            let Some(name_bytes) = data.get(pos..pos + units * 2) else {
                break;
            };
            let units_le: Vec<u16> = name_bytes
                .chunks_exact(2)
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            names.push(String::from_utf16_lossy(&units_le));
            pos += units * 2 + 2;
        }
        names
    }

    fn parse_sections(&mut self) -> Result<()> {
        let Some(dir) = self.directory.clone() else {
            return Ok(());
        };
        let mut ids: Vec<usize> = dir
            .entries
            .iter()
            .filter(|e| e.section != 0)
            .map(|e| e.section as usize)
            .collect();
        ids.sort_unstable();
        ids.dedup();
        if ids.is_empty() {
            return Ok(());
        }
        let max_id = *ids.last().unwrap_or(&0);
        if max_id > 4096 {
            return Err(invalid("LIT section id", max_id as u32));
        }
        let names = self.section_names();
        let mut sections: Vec<Option<LitSection>> = (0..=max_id).map(|_| None).collect();
        for &id in &ids {
            let name = names
                .get(id)
                .cloned()
                .unwrap_or_else(|| format!("Section{id}"));
            let mut section = LitSection {
                id,
                name: name.clone(),
                ..LitSection::default()
            };
            let transform_path = format!("::DataSpace/Storage/{name}/Transform/List");
            if let Some(entry) = dir.find(&transform_path) {
                if let Ok(transform_data) = self.entry_bytes(entry) {
                    for chunk in transform_data.chunks_exact(16) {
                        let guid = format_guid(chunk);
                        if guid == GUID_DESENCRYPT {
                            section.encrypted = true;
                            self.drm_level = 1;
                        }
                        if guid == GUID_LZXCOMPRESS {
                            section.compressed = true;
                        }
                        section.transforms.push(guid);
                    }
                }
            }
            if section.compressed {
                let control_path = format!("::DataSpace/Storage/{name}/ControlData");
                if let Some(entry) = dir.find(&control_path) {
                    if let Ok(control_data) = self.entry_bytes(entry) {
                        if let Some(window_size) = parse_lzx_control(&control_data) {
                            section.window_size = Some(window_size);
                        }
                    }
                }
                let reset_path = format!(
                    "::DataSpace/Storage/{name}/Transform/{GUID_LZXCOMPRESS}/InstanceData/ResetTable"
                );
                if let Some(entry) = dir.find(&reset_path) {
                    if let Ok(reset_data) = self.entry_bytes(entry) {
                        parse_reset_table(&reset_data, &mut section);
                    }
                }
            }
            sections[id] = Some(section);
        }
        self.sections = sections;
        Ok(())
    }

    fn parse_manifest(&mut self) {
        let Some(dir) = self.directory.clone() else {
            return;
        };
        let Some(entry) = dir.find(MANIFEST_PATH) else {
            return;
        };
        let Ok(data) = self.entry_bytes(entry) else {
            return;
        };
        self.manifest = Some(parse_manifest_data(&data));
    }

    /// Find a directory entry by its internal path.
    #[must_use]
    pub fn find(&self, name: &str) -> Option<&LitDirectoryEntry> {
        self.directory.as_ref()?.find(name)
    }

    /// List directory entries, optionally resolving manifest original
    /// names and content types (mirrors the Ruby `list_files` helper).
    #[must_use]
    pub fn list_files(&self, use_manifest: bool) -> Vec<LitFileInfo> {
        let Some(dir) = &self.directory else {
            return Vec::new();
        };
        dir.entries
            .iter()
            .filter(|e| e.name != "/" && !e.name.is_empty())
            .map(|e| {
                let mapping = if use_manifest {
                    self.manifest
                        .as_ref()
                        .and_then(|m| m.find_by_internal(&e.name))
                } else {
                    None
                };
                LitFileInfo {
                    internal_name: e.name.clone(),
                    section: e.section,
                    offset: e.offset,
                    size: e.size,
                    original_name: mapping.map(|m| m.original_name.clone()),
                    content_type: mapping.map(|m| m.content_type.clone()),
                }
            })
            .collect()
    }

    /// Decode and return a section's full uncompressed stream.
    ///
    /// Section 0 returns everything after `content_offset`. Non-zero
    /// sections apply their transform chain; DES-encrypted sections are
    /// rejected as unsupported. LZX sections are split at the ResetTable
    /// reset points, each chunk decoded as an independent LZX stream whose
    /// output is `min(remaining, reset_interval)` bytes.
    ///
    /// # Errors
    ///
    /// [`Error::Unsupported`] for DRM sections and structure errors for
    /// missing or malformed section metadata.
    pub fn section_data(&self, section_id: usize) -> Result<Vec<u8>> {
        self.section_data_limited(section_id, None)
    }

    /// [`Self::section_data`] with a hard cap on the decoded output.
    /// Declared section sizes are checked before allocation and the
    /// LZX chunks are decoded at most up to the cap.
    pub fn section_data_limited(
        &self,
        section_id: usize,
        max_output: Option<usize>,
    ) -> Result<Vec<u8>> {
        if section_id == 0 {
            let start = usize::try_from(self.content_offset).unwrap_or(usize::MAX);
            let data = self.data.get(start..).ok_or(Error::UnexpectedEof {
                what: "LIT section 0 content",
            })?;
            if let Some(limit) = max_output {
                if data.len() > limit {
                    return Err(Error::Parse(format!(
                        "LIT section 0 is {} bytes, over the {limit}-byte read limit",
                        data.len()
                    )));
                }
            }
            return Ok(data.to_vec());
        }
        let section = self
            .sections
            .get(section_id)
            .and_then(Option::as_ref)
            .ok_or(Error::OutOfRange {
                kind: "LIT section",
                index: section_id,
                count: self.sections.len(),
            })?;
        if section.encrypted {
            return Err(Error::Unsupported {
                what: format!(
                    "DES-encrypted LIT section {} (DRM level {})",
                    section.name, self.drm_level
                ),
            });
        }
        if section.compressed {
            return self.decode_lzx_section(section, max_output);
        }
        let dir = self.directory.as_ref().ok_or(Error::InvalidField {
            field: "LIT directory",
            value: 0,
        })?;
        let content_path = format!("::DataSpace/Storage/{}/Content", section.name);
        let entry = dir.find(&content_path).ok_or_else(|| Error::Unsupported {
            what: format!("LIT section {} transform chain", section.name),
        })?;
        self.entry_bytes(entry)
    }

    fn decode_lzx_section(
        &self,
        section: &LitSection,
        max_output: Option<usize>,
    ) -> Result<Vec<u8>> {
        let dir = self.directory.as_ref().ok_or(Error::InvalidField {
            field: "LIT directory",
            value: 0,
        })?;
        let control_path = format!("::DataSpace/Storage/{}/ControlData", section.name);
        let control_entry = dir.find(&control_path).ok_or(Error::InvalidField {
            field: "LIT LZX ControlData",
            value: 0,
        })?;
        let control = self.entry_bytes(control_entry)?;
        let window_bits = decode_lzx_control(&control)?;

        let content_path = format!("::DataSpace/Storage/{}/Content", section.name);
        let content_entry = dir.find(&content_path).ok_or(Error::InvalidField {
            field: "LIT LZX Content",
            value: 0,
        })?;
        let mut compressed = self.entry_bytes(content_entry)?;
        if compressed.is_empty() && section.name == "MSCompressed" {
            compressed = self.read_section_data_from_file(section)?;
        }

        let uncompressed_length =
            usize::try_from(section.uncompressed_length).map_err(|_| Error::InvalidField {
                field: "LIT section uncompressed length",
                value: 0,
            })?;
        if uncompressed_length == 0 {
            return Ok(Vec::new());
        }
        if let Some(limit) = max_output {
            if uncompressed_length > limit {
                return Err(Error::Parse(format!(
                    "LIT section {} declares {uncompressed_length} uncompressed bytes, over the {limit}-byte read limit",
                    section.name
                )));
            }
        }
        let reset_interval = section.reset_interval as usize;
        let mut points = Vec::with_capacity(section.reset_table.len() + 1);
        points.push(0usize);
        for &point in &section.reset_table {
            points.push(point as usize);
        }
        let mut out = Vec::with_capacity(uncompressed_length.min(64 * 1024));
        let mut remaining = uncompressed_length;
        for (idx, &start) in points.iter().enumerate() {
            let end = points
                .get(idx + 1)
                .copied()
                .unwrap_or(compressed.len())
                .min(compressed.len());
            if start > end || start >= compressed.len() {
                return Err(Error::InvalidField {
                    field: "LIT reset point",
                    value: start as u32,
                });
            }
            let chunk_output = if reset_interval > 0 {
                remaining.min(reset_interval)
            } else {
                remaining
            };
            if chunk_output == 0 {
                break;
            }
            let mut decoder = crate::cab::lzx::LzxDecoder::new(
                &compressed[start..end],
                window_bits,
                0,
                chunk_output,
                false,
            )?;
            let data = decoder.decode_folder()?;
            if data.len() != chunk_output {
                return Err(Error::InvalidField {
                    field: "LIT LZX decoded length",
                    value: data.len() as u32,
                });
            }
            out.extend_from_slice(&data);
            remaining = remaining.saturating_sub(chunk_output);
            if remaining == 0 {
                break;
            }
        }
        if out.len() != uncompressed_length {
            return Err(Error::InvalidField {
                field: "LIT section decoded length",
                value: out.len() as u32,
            });
        }
        Ok(out)
    }

    /// Ruby fallback for sections whose `/Content` entry is empty
    /// (`read_section_data_from_file`): the section stream starts after
    /// the section-0 data and extends to the furthest entry end of this
    /// section.
    fn read_section_data_from_file(&self, section: &LitSection) -> Result<Vec<u8>> {
        let Some(dir) = &self.directory else {
            return Ok(Vec::new());
        };
        let section_id = section.id;
        let max_end = |entries: &mut dyn Iterator<Item = &LitDirectoryEntry>| -> u64 {
            entries.map(|e| e.offset + e.size).max().unwrap_or(0)
        };
        let section_0_end = max_end(&mut dir.entries.iter().filter(|e| {
            e.section == 0
                && !e.name.starts_with("::DataSpace")
                && !e.name.ends_with('/')
                && !e.name.starts_with("/DRM")
        }));
        let section_end = max_end(
            &mut dir
                .entries
                .iter()
                .filter(|e| e.section as usize == section_id),
        );
        let start = usize::try_from(self.content_offset.saturating_add(section_0_end))
            .unwrap_or(usize::MAX);
        let len = usize::try_from(section_end).unwrap_or(0);
        self.data
            .get(start..start.saturating_add(len))
            .map(<[u8]>::to_vec)
            .ok_or(Error::UnexpectedEof {
                what: "LIT section content",
            })
    }

    /// Extract a file by internal name.
    ///
    /// Section-0 files are returned verbatim; non-zero sections decode
    /// their transform chain (unencrypted LZX supported). DRM-encrypted
    /// sections are rejected as unsupported.
    ///
    /// # Errors
    ///
    /// [`Error::Unsupported`] for DRM-encrypted files and structure
    /// errors for missing entries.
    pub fn extract_file(&self, internal_name: &str) -> Result<Vec<u8>> {
        self.extract_file_with_limit(internal_name, None)
    }

    /// [`Self::extract_file`] with a hard cap on the decoded section
    /// stream and returned file (`None` keeps legacy unbounded reads).
    pub fn extract_file_with_limit(
        &self,
        internal_name: &str,
        max_output: Option<usize>,
    ) -> Result<Vec<u8>> {
        let Some(entry) = self.find(internal_name) else {
            return Err(Error::Unsupported {
                what: format!("LIT file not found: {internal_name}"),
            });
        };
        if entry.section == 0 {
            if let Some(limit) = max_output {
                if usize::try_from(entry.size).unwrap_or(usize::MAX) > limit {
                    return Err(Error::Parse(format!(
                        "LIT file '{internal_name}' declares {} bytes, over the {limit}-byte read limit",
                        entry.size
                    )));
                }
            }
            return self.entry_bytes(entry);
        }
        let section = self
            .sections
            .get(entry.section as usize)
            .and_then(Option::as_ref)
            .ok_or_else(|| invalid("LIT section", entry.section))?;
        if section.encrypted {
            return Err(Error::Unsupported {
                what: format!(
                    "DES-encrypted LIT section {} (DRM level {})",
                    section.name, self.drm_level
                ),
            });
        }
        if !section.compressed {
            let content_path = format!("::DataSpace/Storage/{}/Content", section.name);
            if self.find(&content_path).is_none() {
                return Err(Error::Unsupported {
                    what: format!("LIT section {} transform chain", section.name),
                });
            }
        }
        let data = self.section_data_limited(entry.section as usize, max_output)?;
        let start = usize::try_from(entry.offset).map_err(|_| Error::InvalidField {
            field: "LIT entry offset",
            value: 0,
        })?;
        let len = usize::try_from(entry.size).map_err(|_| Error::InvalidField {
            field: "LIT entry size",
            value: 0,
        })?;
        if let Some(limit) = max_output {
            if len > limit {
                return Err(Error::Parse(format!(
                    "LIT file '{internal_name}' declares {len} bytes, over the {limit}-byte read limit"
                )));
            }
        }
        let end = start.checked_add(len).ok_or(Error::InvalidField {
            field: "LIT entry size",
            value: 0,
        })?;
        data.get(start..end)
            .map(<[u8]>::to_vec)
            .ok_or(Error::OutOfRange {
                kind: "LIT section range",
                index: end,
                count: data.len(),
            })
    }
}

fn parse_directory(piece: &[u8]) -> Result<LitDirectory> {
    if piece.len() < 32 {
        return Err(Error::UnexpectedEof {
            what: "LIT IFCM header",
        });
    }
    let tag = u32le(piece, 0)?;
    if tag != TAG_IFCM {
        return Err(invalid("LIT IFCM tag", tag));
    }
    let chunk_size = u32le(piece, 8)?;
    let num_chunks = u32le(piece, 24)?;
    let mut directory = LitDirectory {
        num_chunks,
        chunk_size,
        entries: Vec::new(),
    };
    let chunk_size_usize = chunk_size as usize;
    if chunk_size_usize == 0 {
        return Ok(directory);
    }
    if chunk_size_usize > 16 * 1024 * 1024 {
        return Err(invalid("LIT directory chunk size", chunk_size));
    }
    for chunk_idx in 0..num_chunks as usize {
        let start = 32 + chunk_idx * chunk_size_usize;
        if start >= piece.len() {
            break;
        }
        let end = (start + chunk_size_usize).min(piece.len());
        let mut padded;
        let chunk: &[u8] = if end - start < chunk_size_usize {
            // The Ruby LIT compressor's directory piece is short by the
            // 32-byte IFCM header (piece size == chunk_size); pad the
            // final chunk with zeros so its entries still parse.
            padded = vec![0u8; chunk_size_usize];
            padded[..end - start].copy_from_slice(&piece[start..end]);
            &padded
        } else {
            &piece[start..end]
        };
        if chunk.len() < 48 {
            continue;
        }
        let chunk_tag = u32le(chunk, 0)?;
        if chunk_tag != TAG_AOLL {
            continue;
        }
        let quickref_offset = u32le(chunk, 4)? as usize;
        let data_size = chunk_size_usize.saturating_sub(quickref_offset + 48);
        let data_end = 48 + data_size;
        let mut pos = 48usize;
        let entry_end = data_end.min(chunk.len());
        while pos < entry_end {
            let Some(name_len) = read_encint(chunk, &mut pos, entry_end) else {
                break;
            };
            let name_len = name_len as usize;
            if pos.saturating_add(name_len) > entry_end {
                break;
            }
            let name = String::from_utf8_lossy(&chunk[pos..pos + name_len]).into_owned();
            pos += name_len;
            let (Some(section), Some(offset), Some(size)) = (
                read_encint(chunk, &mut pos, entry_end),
                read_encint(chunk, &mut pos, entry_end),
                read_encint(chunk, &mut pos, entry_end),
            ) else {
                break;
            };
            directory.entries.push(LitDirectoryEntry {
                name,
                section: sec_u32(section),
                offset,
                size,
            });
        }
    }
    Ok(directory)
}

fn sec_u32(value: u64) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

fn parse_lzx_control(data: &[u8]) -> Option<u32> {
    decode_lzx_control(data).ok()
}

fn decode_lzx_control(data: &[u8]) -> Result<u32> {
    if data.len() < 32 {
        return Err(Error::InvalidField {
            field: "LIT LZX ControlData size",
            value: data.len() as u32,
        });
    }
    // Some sections carry a 16-byte preamble before the 32-byte
    // LZXControlData (num_dwords, LZXC, constant, window_size_code, …).
    let base = if data.len() >= 8 && data[4..8] == TAG_LZXC.to_le_bytes() {
        0
    } else if data.len() >= 24 && data[20..24] == TAG_LZXC.to_le_bytes() {
        16
    } else {
        return Err(Error::InvalidField {
            field: "LIT LZXC tag",
            value: 0,
        });
    };
    let code = u32::from_le_bytes(
        data.get(base + 12..base + 16)
            .and_then(|b| b.try_into().ok())
            .ok_or(Error::UnexpectedEof {
                what: "LIT LZX window size code",
            })?,
    );
    let mut window_size = 15u32;
    let mut code = code;
    while code > 0 {
        code >>= 1;
        window_size += 1;
    }
    if !(15..=21).contains(&window_size) {
        return Err(Error::InvalidField {
            field: "LIT LZX window size",
            value: window_size,
        });
    }
    Ok(window_size)
}

fn parse_reset_table(data: &[u8], section: &mut LitSection) {
    if data.len() < 40 {
        return;
    }
    let num_entries = u32::from_le_bytes([data[4], data[5], data[6], data[7]]);
    let header_length = u32::from_le_bytes([data[12], data[13], data[14], data[15]]) as usize;
    section.uncompressed_length = u64le(data, 16).unwrap_or(0);
    section.compressed_length = u64le(data, 24).unwrap_or(0);
    section.reset_interval = u32le(data, 32).unwrap_or(0);
    let mut pos = header_length + 8;
    for _ in 0..num_entries.saturating_sub(1) {
        if pos + 8 > data.len() {
            break;
        }
        let low = u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]);
        let high = u32::from_le_bytes([data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]]);
        if high != 0 {
            break;
        }
        section.reset_table.push(low);
        pos += 8;
    }
}

fn parse_manifest_data(data: &[u8]) -> LitManifest {
    let mut manifest = LitManifest::default();
    let mut pos = 0usize;
    while pos < data.len() {
        let dir_length = usize::from(data[pos]);
        pos += 1;
        if dir_length == 0 {
            break;
        }
        pos += dir_length;
        for group in 0..4usize {
            if pos + 4 > data.len() {
                break;
            }
            let num_files =
                u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]])
                    as usize;
            pos += 4;
            for _ in 0..num_files {
                let Some((mapping, consumed)) = parse_manifest_entry(data, pos, group) else {
                    break;
                };
                manifest.mappings.push(mapping);
                pos += consumed;
            }
        }
    }
    manifest
}

fn parse_manifest_entry(
    data: &[u8],
    pos: usize,
    group: usize,
) -> Option<(LitManifestMapping, usize)> {
    if pos + 5 > data.len() {
        return None;
    }
    let start = pos;
    let offset = u32::from_le_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]);
    let mut p = pos + 4;
    let internal_length = usize::from(data[p]);
    p += 1;
    if p + internal_length > data.len() {
        return None;
    }
    let internal_name = String::from_utf8_lossy(&data[p..p + internal_length]).into_owned();
    p += internal_length;
    if p >= data.len() {
        return None;
    }
    let original_length = usize::from(data[p]);
    p += 1;
    if p + original_length > data.len() {
        return None;
    }
    let original_name = String::from_utf8_lossy(&data[p..p + original_length]).into_owned();
    p += original_length;
    if p >= data.len() {
        return None;
    }
    let type_length = usize::from(data[p]);
    p += 1;
    if p + type_length > data.len() {
        return None;
    }
    let content_type = String::from_utf8_lossy(&data[p..p + type_length]).into_owned();
    p += type_length;
    p += 1; // terminator
    Some((
        LitManifestMapping {
            offset,
            internal_name,
            original_name,
            content_type,
            group,
        },
        p.saturating_sub(start),
    ))
}
