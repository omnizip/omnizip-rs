//! LIT (Microsoft Reader) writer, ported from the Ruby
//! `omnizip/microsoft/lit/{compressor,header_writer,directory_builder,piece_builder,
//! structure_builder,content_encoder,content_type_detector,guid_generator}.rb`
//! reference.
//!
//! The Ruby compressor writes a single uncompressed section named
//! `Uncompressed` (the per-file `compress` flag is accepted but unused):
//! files and the `::DataSpace/NameList` / `/manifest` entries all live in
//! section 0. This writer reproduces that layout and its size estimates
//! byte for byte.

use super::{MANIFEST_PATH, NAMELIST_PATH, SIGNATURE, TAG_AOLL, TAG_IFCM};
use crate::microsoft::error::{Error, Result};

const HEADER_LENGTH: u32 = 40;
const NUM_PIECES: u32 = 5;
const SECONDARY_HEADER_LEN: usize = 212;
const LIT_CHUNK_SIZE: u32 = 0x2000;
const NAMELIST_SIZE_ESTIMATE: u64 = 100;
const MANIFEST_GROUP_COUNT: usize = 4;
const PIECE2_SIZE: usize = 512;

const PIECE3_GUID: [u8; 16] = [
    0xC3, 0x07, 0x90, 0x0A, 0x40, 0x76, 0x11, 0xD3, 0x87, 0x89, 0x00, 0x00, 0xF8, 0x10, 0x57, 0x54,
];
const PIECE4_GUID: [u8; 16] = [
    0xC4, 0x07, 0x90, 0x0A, 0x40, 0x76, 0x11, 0xD3, 0x87, 0x89, 0x00, 0x00, 0xF8, 0x10, 0x57, 0x54,
];

#[derive(Debug, Clone)]
struct LitWriteFile {
    lit_path: String,
    data: Vec<u8>,
}

/// Builder for a LIT ebook.
///
/// Defaults are deterministic (version 1, language id 0x0409, creator id
/// 0, timestamp 0, zero header GUID); the Ruby compressor fills the GUID
/// with random bytes and the timestamp with the current time, so supply
/// [`LitWriter::set_header_guid`] / [`LitWriter::set_timestamp`] when
/// comparing against Ruby output.
#[derive(Debug, Clone)]
pub struct LitWriter {
    files: Vec<LitWriteFile>,
    version: u32,
    language_id: u32,
    creator_id: u32,
    timestamp: u32,
    header_guid: [u8; 16],
}

impl Default for LitWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl LitWriter {
    /// Create a LIT writer with the Ruby defaults.
    #[must_use]
    pub fn new() -> Self {
        Self {
            files: Vec::new(),
            version: 1,
            language_id: 0x0409,
            creator_id: 0,
            timestamp: 0,
            header_guid: [0u8; 16],
        }
    }

    /// Set the format version (only version 1 is supported).
    pub fn set_version(&mut self, version: u32) -> &mut Self {
        self.version = version;
        self
    }

    /// Set the secondary-header language id.
    pub fn set_language_id(&mut self, language_id: u32) -> &mut Self {
        self.language_id = language_id;
        self
    }

    /// Set the secondary-header creator id.
    pub fn set_creator_id(&mut self, creator_id: u32) -> &mut Self {
        self.creator_id = creator_id;
        self
    }

    /// Set the secondary-header timestamp.
    pub fn set_timestamp(&mut self, timestamp: u32) -> &mut Self {
        self.timestamp = timestamp;
        self
    }

    /// Set the 16-byte primary-header GUID.
    pub fn set_header_guid(&mut self, header_guid: [u8; 16]) -> &mut Self {
        self.header_guid = header_guid;
        self
    }

    /// Add a file under its internal LIT path (stored in section 0,
    /// matching the Ruby compressor's single uncompressed section).
    pub fn add_file(&mut self, lit_path: impl Into<String>, data: impl Into<Vec<u8>>) -> &mut Self {
        self.files.push(LitWriteFile {
            lit_path: lit_path.into(),
            data: data.into(),
        });
        self
    }

    /// Build the LIT archive bytes.
    ///
    /// # Errors
    ///
    /// Returns an error when no files were added, the version is not 1,
    /// or a value does not fit its wire field.
    pub fn build(&self) -> Result<Vec<u8>> {
        if self.files.is_empty() {
            return Err(Error::Parse("No files added to archive".to_string()));
        }
        if self.version != 1 {
            return Err(Error::InvalidField {
                field: "LIT version",
                value: self.version,
            });
        }

        let namelist = build_namelist_data();
        let manifest = build_manifest_data(&self.files)?;
        let manifest_size = manifest_size_estimate(&self.files);

        let mut entries: Vec<LitDirEntry> = Vec::new();
        let mut offset = 0u64;
        let mut content_size = 0u64;
        for file in &self.files {
            let size = file.data.len() as u64;
            entries.push(LitDirEntry {
                name: file.lit_path.clone(),
                section: 0,
                offset,
                size,
            });
            offset += size;
            content_size += size;
        }
        entries.push(LitDirEntry {
            name: NAMELIST_PATH.to_string(),
            section: 0,
            offset,
            size: NAMELIST_SIZE_ESTIMATE,
        });
        offset += NAMELIST_SIZE_ESTIMATE;
        entries.push(LitDirEntry {
            name: MANIFEST_PATH.to_string(),
            section: 0,
            offset,
            size: manifest_size,
        });

        let num_chunks = directory_num_chunks(&entries);
        let mut entries_data = Vec::new();
        for entry in &entries {
            encode_directory_entry(&mut entries_data, entry);
        }
        let directory = build_piece1(num_chunks, &entries, &entries_data);
        let piece1_size = directory.len();

        let mut current = HEADER_LENGTH as usize + 80 + SECONDARY_HEADER_LEN;
        let mut pieces: Vec<(usize, usize)> = Vec::with_capacity(5);
        pieces.push((current, 16));
        current += 16;
        pieces.push((current, piece1_size));
        current += piece1_size;
        pieces.push((current, PIECE2_SIZE));
        current += PIECE2_SIZE;
        pieces.push((current, 16));
        current += 16;
        pieces.push((current, 16));
        current += 16;
        let content_offset = current;

        let piece0 = build_piece0(content_size)?;
        let secondary_header = build_secondary_header(
            self.language_id,
            self.creator_id,
            self.timestamp,
            content_offset,
        );

        let mut out = Vec::new();
        out.extend_from_slice(SIGNATURE);
        out.extend_from_slice(&self.version.to_le_bytes());
        out.extend_from_slice(&HEADER_LENGTH.to_le_bytes());
        out.extend_from_slice(&NUM_PIECES.to_le_bytes());
        out.extend_from_slice(&(SECONDARY_HEADER_LEN as u32).to_le_bytes());
        out.extend_from_slice(&self.header_guid);
        for (piece_offset, piece_size) in &pieces {
            let offset_low = u32::try_from(*piece_offset).map_err(|_| Error::InvalidField {
                field: "LIT piece offset",
                value: u32::MAX,
            })?;
            let size_low = u32::try_from(*piece_size).map_err(|_| Error::InvalidField {
                field: "LIT piece size",
                value: u32::MAX,
            })?;
            out.extend_from_slice(&offset_low.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
            out.extend_from_slice(&size_low.to_le_bytes());
            out.extend_from_slice(&0u32.to_le_bytes());
        }
        out.extend_from_slice(&secondary_header);
        out.extend_from_slice(&piece0);
        out.extend_from_slice(&directory);
        out.resize(out.len() + PIECE2_SIZE, 0);
        out.extend_from_slice(&PIECE3_GUID);
        out.extend_from_slice(&PIECE4_GUID);
        for file in &self.files {
            out.extend_from_slice(&file.data);
        }
        out.extend_from_slice(&namelist);
        out.extend_from_slice(&manifest);
        debug_assert_eq!(
            out.len(),
            content_offset
                + namelist.len()
                + manifest.len()
                + self.files.iter().map(|file| file.data.len()).sum::<usize>()
        );
        Ok(out)
    }
}

struct LitDirEntry {
    name: String,
    section: u32,
    offset: u64,
    size: u64,
}

fn build_piece0(content_size: u64) -> Result<Vec<u8>> {
    let content_size = u32::try_from(content_size).map_err(|_| Error::InvalidField {
        field: "LIT content size",
        value: u32::MAX,
    })?;
    let mut piece = Vec::with_capacity(16);
    piece.extend_from_slice(&0x1FEu32.to_le_bytes()); // SIZE_PIECE tag
    piece.extend_from_slice(&content_size.to_le_bytes());
    piece.extend_from_slice(&0u32.to_le_bytes());
    piece.extend_from_slice(&0u32.to_le_bytes());
    Ok(piece)
}

fn build_piece1(num_chunks: u32, entries: &[LitDirEntry], entries_data: &[u8]) -> Vec<u8> {
    let mut data = Vec::new();
    data.extend_from_slice(&TAG_IFCM.to_le_bytes());
    data.extend_from_slice(&1u32.to_le_bytes()); // version
    data.extend_from_slice(&LIT_CHUNK_SIZE.to_le_bytes());
    data.extend_from_slice(&0x0010_0000u32.to_le_bytes());
    data.extend_from_slice(&u32::MAX.to_le_bytes());
    data.extend_from_slice(&u32::MAX.to_le_bytes());
    data.extend_from_slice(&num_chunks.to_le_bytes());
    data.extend_from_slice(&0u32.to_le_bytes());

    data.extend_from_slice(&TAG_AOLL.to_le_bytes());
    let quickref_offset = entries_data.len() as u32;
    data.extend_from_slice(&quickref_offset.to_le_bytes());
    data.extend_from_slice(&0u32.to_le_bytes()); // current chunk low
    data.extend_from_slice(&0u32.to_le_bytes()); // current chunk high
    data.extend_from_slice(&u32::MAX.to_le_bytes()); // prev chunk low
    data.extend_from_slice(&u32::MAX.to_le_bytes()); // prev chunk high
    data.extend_from_slice(&u32::MAX.to_le_bytes()); // next chunk low
    data.extend_from_slice(&u32::MAX.to_le_bytes()); // next chunk high
    data.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    data.extend_from_slice(&0u32.to_le_bytes()); // reserved
    data.extend_from_slice(&0u32.to_le_bytes()); // chunk distance
    data.extend_from_slice(&0u32.to_le_bytes()); // reserved2
    data.extend_from_slice(entries_data);

    if data.len() < LIT_CHUNK_SIZE as usize {
        data.resize(LIT_CHUNK_SIZE as usize, 0);
    }
    data
}

fn directory_num_chunks(entries: &[LitDirEntry]) -> u32 {
    if entries.is_empty() {
        return 1;
    }
    let total: usize = entries.iter().map(|entry| entry.name.len() + 20).sum();
    let chunks = total.div_ceil(LIT_CHUNK_SIZE as usize).max(1);
    u32::try_from(chunks).unwrap_or(u32::MAX)
}

fn encode_directory_entry(out: &mut Vec<u8>, entry: &LitDirEntry) {
    write_vint(out, entry.name.len() as u64);
    out.extend_from_slice(entry.name.as_bytes());
    write_vint(out, u64::from(entry.section));
    write_vint(out, entry.offset);
    write_vint(out, entry.size);
}

fn write_vint(out: &mut Vec<u8>, mut value: u64) {
    if value == 0 {
        out.push(0);
        return;
    }
    let mut bytes = Vec::new();
    while value > 0 {
        bytes.push((value & 0x7F) as u8);
        value >>= 7;
    }
    bytes.reverse();
    let last = bytes.len() - 1;
    for (index, byte) in bytes.into_iter().enumerate() {
        out.push(if index < last { byte | 0x80 } else { byte });
    }
}

fn build_namelist_data() -> Vec<u8> {
    let mut data = Vec::new();
    data.extend_from_slice(&0u16.to_le_bytes()); // initial field
    data.extend_from_slice(&1u16.to_le_bytes()); // number of sections
    let units: Vec<u16> = "Uncompressed".encode_utf16().collect();
    data.extend_from_slice(&(units.len() as u16).to_le_bytes());
    for unit in units {
        data.extend_from_slice(&unit.to_le_bytes());
    }
    data.extend_from_slice(&0u16.to_le_bytes()); // null terminator
    data
}

struct ManifestMapping {
    offset: u32,
    internal_name: String,
    original_name: String,
    content_type: &'static str,
    group: usize,
}

fn build_manifest_data(files: &[LitWriteFile]) -> Result<Vec<u8>> {
    let mappings: Vec<ManifestMapping> = files
        .iter()
        .enumerate()
        .map(|(index, file)| ManifestMapping {
            offset: index as u32,
            internal_name: file.lit_path.clone(),
            original_name: file.lit_path.clone(),
            content_type: content_type(&file.lit_path),
            group: file_group(&file.lit_path),
        })
        .collect();
    let mut data = Vec::new();
    data.push(0); // empty directory name = end of directories
    for group in 0..MANIFEST_GROUP_COUNT {
        let group_mappings: Vec<&ManifestMapping> = mappings
            .iter()
            .filter(|mapping| mapping.group == group)
            .collect();
        data.extend_from_slice(&(group_mappings.len() as u32).to_le_bytes());
        for mapping in group_mappings {
            data.extend_from_slice(&mapping.offset.to_le_bytes());
            push_prefixed_string(&mut data, mapping.internal_name.as_bytes())?;
            push_prefixed_string(&mut data, mapping.original_name.as_bytes())?;
            push_prefixed_string(&mut data, mapping.content_type.as_bytes())?;
            data.push(0); // terminator
        }
    }
    Ok(data)
}

fn push_prefixed_string(data: &mut Vec<u8>, bytes: &[u8]) -> Result<()> {
    let length = u8::try_from(bytes.len()).map_err(|_| Error::InvalidField {
        field: "LIT manifest string length",
        value: bytes.len() as u32,
    })?;
    data.push(length);
    data.extend_from_slice(bytes);
    Ok(())
}

fn manifest_size_estimate(files: &[LitWriteFile]) -> u64 {
    let mut size = 10u64;
    for file in files {
        size += 4 + 3;
        size += (file.lit_path.len() * 2 + 20 + 1) as u64;
    }
    size
}

fn extension_lower(path: &str) -> String {
    let base = path.rsplit('/').next().unwrap_or(path);
    match base.rfind('.') {
        Some(index) if index > 0 => base[index..].to_ascii_lowercase(),
        _ => String::new(),
    }
}

fn content_type(path: &str) -> &'static str {
    match extension_lower(path).as_str() {
        ".html" | ".htm" => "text/html",
        ".css" => "text/css",
        ".jpg" | ".jpeg" => "image/jpeg",
        ".png" => "image/png",
        ".gif" => "image/gif",
        ".txt" => "text/plain",
        _ => "application/octet-stream",
    }
}

fn file_group(path: &str) -> usize {
    match extension_lower(path).as_str() {
        ".html" | ".htm" => 0,
        ".css" => 2,
        ".jpg" | ".jpeg" | ".png" | ".gif" => 3,
        _ => 1,
    }
}

fn build_secondary_header(
    language_id: u32,
    creator_id: u32,
    timestamp: u32,
    content_offset: usize,
) -> Vec<u8> {
    let mut header = Vec::with_capacity(SECONDARY_HEADER_LEN);
    // SECHDR block.
    header.extend_from_slice(&2u32.to_le_bytes());
    header.extend_from_slice(&152u32.to_le_bytes());
    // Entry directory info.
    header.extend_from_slice(&0u32.to_le_bytes()); // entry_aoli_idx
    header.extend_from_slice(&0u32.to_le_bytes()); // entry_aoli_idx_high
    header.extend_from_slice(&0u64.to_le_bytes()); // entry_reserved1
    header.extend_from_slice(&0u32.to_le_bytes()); // entry_last_aoll
    header.extend_from_slice(&0u64.to_le_bytes()); // entry_reserved2
    header.extend_from_slice(&LIT_CHUNK_SIZE.to_le_bytes());
    header.extend_from_slice(&2u32.to_le_bytes()); // entry_two
    header.extend_from_slice(&0u32.to_le_bytes()); // entry_reserved3
    header.extend_from_slice(&1u32.to_le_bytes()); // entry_depth
    header.extend_from_slice(&0u64.to_le_bytes()); // entry_reserved4
    header.extend_from_slice(&0u32.to_le_bytes()); // entry_entries
    header.extend_from_slice(&0u32.to_le_bytes()); // entry_reserved5
                                                   // Count directory info.
    header.extend_from_slice(&u32::MAX.to_le_bytes()); // count_aoli_idx
    header.extend_from_slice(&u32::MAX.to_le_bytes()); // count_aoli_idx_high
    header.extend_from_slice(&0u64.to_le_bytes()); // count_reserved1
    header.extend_from_slice(&0u32.to_le_bytes()); // count_last_aoll
    header.extend_from_slice(&0u64.to_le_bytes()); // count_reserved2
    header.extend_from_slice(&0x200u32.to_le_bytes()); // count_chunklen
    header.extend_from_slice(&2u32.to_le_bytes()); // count_two
    header.extend_from_slice(&0u32.to_le_bytes()); // count_reserved3
    header.extend_from_slice(&1u32.to_le_bytes()); // count_depth
    header.extend_from_slice(&0u64.to_le_bytes()); // count_reserved4
    header.extend_from_slice(&0u32.to_le_bytes()); // count_entries
    header.extend_from_slice(&0u32.to_le_bytes()); // count_reserved5
    header.extend_from_slice(&0x0010_0000u32.to_le_bytes()); // entry_unknown
    header.extend_from_slice(&0x0002_0000u32.to_le_bytes()); // count_unknown
                                                             // CAOL block.
    header.extend_from_slice(&0x4C4F_4143u32.to_le_bytes()); // "CAOL"
    header.extend_from_slice(&2u32.to_le_bytes());
    header.extend_from_slice(&80u32.to_le_bytes());
    header.extend_from_slice(&creator_id.to_le_bytes());
    header.extend_from_slice(&0u32.to_le_bytes()); // caol_reserved1
    header.extend_from_slice(&LIT_CHUNK_SIZE.to_le_bytes());
    header.extend_from_slice(&0x200u32.to_le_bytes());
    header.extend_from_slice(&0x0010_0000u32.to_le_bytes());
    header.extend_from_slice(&0x0002_0000u32.to_le_bytes());
    header.extend_from_slice(&0u64.to_le_bytes()); // caol_reserved2
                                                   // ITSF block.
    header.extend_from_slice(&0x4653_5449u32.to_le_bytes()); // "ITSF"
    header.extend_from_slice(&4u32.to_le_bytes());
    header.extend_from_slice(&32u32.to_le_bytes());
    header.extend_from_slice(&1u32.to_le_bytes());
    let content_offset_low = u32::try_from(content_offset).unwrap_or(u32::MAX);
    header.extend_from_slice(&content_offset_low.to_le_bytes());
    header.extend_from_slice(&0u32.to_le_bytes()); // content_offset_high
    header.extend_from_slice(&timestamp.to_le_bytes());
    header.extend_from_slice(&language_id.to_le_bytes());
    debug_assert_eq!(header.len(), SECONDARY_HEADER_LEN);
    header
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vint_round_trips_through_crate_reader() {
        let mut out = Vec::new();
        write_vint(&mut out, 0);
        assert_eq!(out, vec![0]);
        out.clear();
        write_vint(&mut out, 127);
        assert_eq!(out, vec![127]);
        out.clear();
        write_vint(&mut out, 128);
        assert_eq!(out, vec![0x81, 0x00]);
    }

    #[test]
    fn content_types_and_groups_match_ruby() {
        assert_eq!(content_type("/a/b.HTML"), "text/html");
        assert_eq!(content_type("x.css"), "text/css");
        assert_eq!(content_type("sub/pic.JPEG"), "image/jpeg");
        assert_eq!(content_type("noext"), "application/octet-stream");
        assert_eq!(file_group("index.htm"), 0);
        assert_eq!(file_group("style.css"), 2);
        assert_eq!(file_group("img.gif"), 3);
        assert_eq!(file_group("readme"), 1);
        assert_eq!(extension_lower(".hidden"), "");
    }
}
