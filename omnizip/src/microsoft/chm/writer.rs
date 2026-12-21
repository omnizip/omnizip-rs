//! CHM (Compiled HTML Help / ITSF) writer, ported from
//! `omnizip/microsoft/chm/compressor.rb`.
//!
//! Files are split by section: section 0 holds uncompressed files and the
//! `::DataSpace/...` system files, section 1 lists LZX-compressed files
//! concatenated into a single content stream. The directory is a set of
//! 4 KiB `PMGL` chunks with `ENCINT` entry fields.
//!
//! The LZX encoder used by the Ruby reference emits uncompressed blocks
//! only, so the output is byte-identical to the Ruby compressor for the
//! same inputs, timestamp, language id and window bits.

use super::{CONTENT_NAME, CONTROL_NAME, GUID1, GUID2, RTABLE_NAME, SPANINFO_NAME};
use crate::microsoft::error::{Error, Result};

const DEFAULT_CHUNK_SIZE: usize = 4096;
const HEADER_SECTION0_SIZE: usize = 24;
const HEADER_SECTION1_SIZE: usize = 84;
const HEADER_SECTION_TABLE_SIZE: usize = 40;
const ITSF_HEADER_SIZE: usize = 56;
const ITSF_HEADER_LEN: u32 = 96;
const LZX_FRAME_SIZE: u32 = 32_768;
const LZX_RESET_INTERVAL_FRAMES: u32 = 2;
const CONTROL_DATA_SIZE: u64 = 28;
const RESET_TABLE_SIZE: u64 = 48;

/// Section a file is stored in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChmSection {
    /// Section 1: concatenated and LZX-compressed (the Ruby `:compressed`).
    Compressed,
    /// Section 0: stored verbatim (the Ruby `:uncompressed`).
    Uncompressed,
}

#[derive(Debug, Clone)]
struct ChmWriteFile {
    name: String,
    data: Vec<u8>,
    section: ChmSection,
}

/// Builder for a CHM archive.
///
/// Paths are stored verbatim; the Ruby convention is a leading `/`. The
/// default timestamp is 0 so repeated builds are byte-identical.
#[derive(Debug, Clone)]
pub struct ChmWriter {
    files: Vec<ChmWriteFile>,
    timestamp: u32,
    language_id: u32,
    window_bits: u32,
}

impl Default for ChmWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl ChmWriter {
    /// Create a writer with window bits 16, language id 0x0409 and
    /// timestamp 0.
    #[must_use]
    pub fn new() -> Self {
        Self {
            files: Vec::new(),
            timestamp: 0,
            language_id: 0x0409,
            window_bits: 16,
        }
    }

    /// Set the ITSF header timestamp.
    pub fn set_timestamp(&mut self, timestamp: u32) -> &mut Self {
        self.timestamp = timestamp;
        self
    }

    /// Set the ITSF header language id.
    pub fn set_language_id(&mut self, language_id: u32) -> &mut Self {
        self.language_id = language_id;
        self
    }

    /// Set the LZX window size in bits (15..=21).
    pub fn set_window_bits(&mut self, window_bits: u32) -> &mut Self {
        self.window_bits = window_bits;
        self
    }

    /// Add a file to the compressed section (section 1).
    pub fn add_file(&mut self, name: impl Into<String>, data: impl Into<Vec<u8>>) -> &mut Self {
        self.add_file_with_section(name, data, ChmSection::Compressed)
    }

    /// Add a file to an explicit section.
    pub fn add_file_with_section(
        &mut self,
        name: impl Into<String>,
        data: impl Into<Vec<u8>>,
        section: ChmSection,
    ) -> &mut Self {
        self.files.push(ChmWriteFile {
            name: name.into(),
            data: data.into(),
            section,
        });
        self
    }

    /// Build the CHM archive bytes.
    ///
    /// # Errors
    ///
    /// Returns an error when no files were added, the window size is out
    /// of range, or a size does not fit its wire field.
    pub fn build(&self) -> Result<Vec<u8>> {
        if self.files.is_empty() {
            return Err(Error::Parse("No files to compress".to_string()));
        }
        if !(15..=21).contains(&self.window_bits) {
            return Err(Error::InvalidField {
                field: "CHM window_bits",
                value: self.window_bits,
            });
        }

        let mut section0: Vec<&ChmWriteFile> = self
            .files
            .iter()
            .filter(|file| file.section == ChmSection::Uncompressed)
            .collect();
        let mut section1: Vec<&ChmWriteFile> = self
            .files
            .iter()
            .filter(|file| file.section == ChmSection::Compressed)
            .collect();
        section0.sort_by(|left, right| left.name.cmp(&right.name));
        section1.sort_by(|left, right| left.name.cmp(&right.name));

        // Compress section 1 (concatenated in sorted path order).
        let mut uncompressed_content = Vec::new();
        let mut section1_entries: Vec<DirectoryEntry> = Vec::with_capacity(section1.len());
        for file in &section1 {
            let offset = uncompressed_content.len();
            uncompressed_content.extend_from_slice(&file.data);
            section1_entries.push(DirectoryEntry {
                name: file.name.clone(),
                section: 1,
                offset: offset as u64,
                length: file.data.len() as u64,
            });
        }
        let compressed_content = if section1.is_empty() {
            Vec::new()
        } else {
            crate::microsoft::cab::lzx::compress(&uncompressed_content)
        };
        let uncompressed_length = uncompressed_content.len() as u64;
        let compressed_length = compressed_content.len() as u64;

        // Build the directory entries in Ruby order: section 0 files,
        // section 1 files, then the system files (when section 1 exists).
        let mut entries: Vec<DirectoryEntry> = Vec::new();
        let mut section0_offset = 0u64;
        for file in &section0 {
            let length = file.data.len() as u64;
            entries.push(DirectoryEntry {
                name: file.name.clone(),
                section: 0,
                offset: section0_offset,
                length,
            });
            section0_offset += length;
        }
        entries.extend(section1_entries);

        let mut control_data = Vec::new();
        let mut reset_table = Vec::new();
        let mut span_info = Vec::new();
        if !section1.is_empty() {
            control_data = build_control_data(self.window_bits);
            reset_table = build_reset_table(uncompressed_length, compressed_length);
            span_info = uncompressed_length.to_le_bytes().to_vec();

            let content_offset = section0_offset;
            entries.push(DirectoryEntry {
                name: CONTENT_NAME.to_string(),
                section: 0,
                offset: content_offset,
                length: compressed_length,
            });
            let control_offset = content_offset + compressed_length;
            entries.push(DirectoryEntry {
                name: CONTROL_NAME.to_string(),
                section: 0,
                offset: control_offset,
                length: control_data.len() as u64,
            });
            let reset_offset = control_offset + control_data.len() as u64;
            entries.push(DirectoryEntry {
                name: RTABLE_NAME.to_string(),
                section: 0,
                offset: reset_offset,
                length: reset_table.len() as u64,
            });
            let span_offset = reset_offset + reset_table.len() as u64;
            entries.push(DirectoryEntry {
                name: SPANINFO_NAME.to_string(),
                section: 0,
                offset: span_offset,
                length: span_info.len() as u64,
            });
        }
        entries.sort_by(|left, right| left.name.cmp(&right.name));

        let chunks = build_pmgl_chunks(&entries);
        let directory_size = chunks.len() * DEFAULT_CHUNK_SIZE;
        let hs0_offset = ITSF_HEADER_SIZE + HEADER_SECTION_TABLE_SIZE;
        let hs1_offset = hs0_offset + HEADER_SECTION0_SIZE;
        let dir_offset = hs1_offset + HEADER_SECTION1_SIZE;
        let cs0_offset = dir_offset + directory_size;
        let cs0_size = section0_offset
            + if section1.is_empty() {
                0
            } else {
                compressed_length
                    + control_data.len() as u64
                    + reset_table.len() as u64
                    + span_info.len() as u64
            };
        let total_size = cs0_offset as u64 + cs0_size;

        let mut out = Vec::with_capacity(total_size as usize);
        // ITSF header (56 bytes).
        out.extend_from_slice(b"ITSF");
        out.extend_from_slice(&3u32.to_le_bytes());
        out.extend_from_slice(&ITSF_HEADER_LEN.to_le_bytes());
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&self.timestamp.to_le_bytes());
        out.extend_from_slice(&self.language_id.to_le_bytes());
        out.extend_from_slice(&GUID1);
        out.extend_from_slice(&GUID2);

        // Header section table (40 bytes).
        out.extend_from_slice(&(hs0_offset as u64).to_le_bytes());
        out.extend_from_slice(&(HEADER_SECTION0_SIZE as u64).to_le_bytes());
        out.extend_from_slice(&(hs1_offset as u64).to_le_bytes());
        out.extend_from_slice(&(HEADER_SECTION1_SIZE as u64).to_le_bytes());
        out.extend_from_slice(&(cs0_offset as u64).to_le_bytes());

        // Header section 0 (24 bytes).
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&total_size.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());

        // Header section 1 (ITSP, 84 bytes).
        out.extend_from_slice(b"ITSP");
        out.extend_from_slice(&1u32.to_le_bytes());
        out.extend_from_slice(&(HEADER_SECTION1_SIZE as u32).to_le_bytes());
        out.extend_from_slice(&10u32.to_le_bytes());
        out.extend_from_slice(&(DEFAULT_CHUNK_SIZE as u32).to_le_bytes());
        out.extend_from_slice(&2u32.to_le_bytes()); // density
        out.extend_from_slice(&1u32.to_le_bytes()); // depth
        out.extend_from_slice(&(-1i32).to_le_bytes()); // index root
        out.extend_from_slice(&0u32.to_le_bytes()); // first PMGL
        let last_pmgl =
            u32::try_from(chunks.len().saturating_sub(1)).map_err(|_| Error::InvalidField {
                field: "CHM last_pmgl",
                value: chunks.len() as u32,
            })?;
        out.extend_from_slice(&last_pmgl.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // unknown2 (Ruby unsigned field stays 0)
        out.extend_from_slice(&(chunks.len() as u32).to_le_bytes());
        out.extend_from_slice(&self.language_id.to_le_bytes());
        out.extend_from_slice(&GUID1);
        for _ in 0..4 {
            out.extend_from_slice(&0u32.to_le_bytes());
        }

        for chunk in &chunks {
            out.extend_from_slice(chunk);
        }
        for file in &section0 {
            out.extend_from_slice(&file.data);
        }
        if !section1.is_empty() {
            out.extend_from_slice(&compressed_content);
            out.extend_from_slice(&control_data);
            out.extend_from_slice(&reset_table);
            out.extend_from_slice(&span_info);
        }
        debug_assert_eq!(out.len(), total_size as usize);
        Ok(out)
    }
}

struct DirectoryEntry {
    name: String,
    section: u32,
    offset: u64,
    length: u64,
}

fn build_control_data(window_bits: u32) -> Vec<u8> {
    let mut control = Vec::with_capacity(CONTROL_DATA_SIZE as usize);
    control.extend_from_slice(&28u32.to_le_bytes());
    control.extend_from_slice(b"LZXC");
    control.extend_from_slice(&2u32.to_le_bytes());
    control.extend_from_slice(&LZX_RESET_INTERVAL_FRAMES.to_le_bytes());
    control.extend_from_slice(&(1u32 << (window_bits - 15)).to_le_bytes());
    control.extend_from_slice(&0u32.to_le_bytes()); // cache size
    control.extend_from_slice(&0u32.to_le_bytes()); // unknown1
    control
}

fn build_reset_table(uncompressed_length: u64, compressed_length: u64) -> Vec<u8> {
    let mut table = Vec::with_capacity(RESET_TABLE_SIZE as usize);
    table.extend_from_slice(&0u32.to_le_bytes()); // unknown1
    table.extend_from_slice(&1u32.to_le_bytes()); // num_entries
    table.extend_from_slice(&8u32.to_le_bytes()); // entry_size
    table.extend_from_slice(&40u32.to_le_bytes()); // table_offset
    table.extend_from_slice(&uncompressed_length.to_le_bytes());
    table.extend_from_slice(&compressed_length.to_le_bytes());
    table.extend_from_slice(&u64::from(LZX_FRAME_SIZE).to_le_bytes());
    table.extend_from_slice(&0u64.to_le_bytes()); // single offset entry (0)
    table
}

fn encode_directory_entry(entry: &DirectoryEntry) -> Vec<u8> {
    let mut data = Vec::new();
    write_encint(&mut data, entry.name.len() as u64);
    data.extend_from_slice(entry.name.as_bytes());
    write_encint(&mut data, u64::from(entry.section));
    write_encint(&mut data, entry.offset);
    write_encint(&mut data, entry.length);
    data
}

fn write_encint(out: &mut Vec<u8>, mut value: u64) {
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

fn build_pmgl_chunks(entries: &[DirectoryEntry]) -> Vec<Vec<u8>> {
    let mut chunks = Vec::new();
    let mut chunk_data: Vec<u8> = Vec::new();
    let mut entries_in_chunk = 0usize;
    for entry in entries {
        let entry_data = encode_directory_entry(entry);
        let chunk_overhead = 20 + ((entries_in_chunk + 1) * 2) + 2;
        if chunk_data.len() + entry_data.len() + chunk_overhead > DEFAULT_CHUNK_SIZE
            && entries_in_chunk > 0
        {
            chunks.push(finalize_pmgl_chunk(&chunk_data, entries_in_chunk));
            chunk_data.clear();
            entries_in_chunk = 0;
        }
        chunk_data.extend_from_slice(&entry_data);
        entries_in_chunk += 1;
    }
    if entries_in_chunk > 0 {
        chunks.push(finalize_pmgl_chunk(&chunk_data, entries_in_chunk));
    }
    chunks
}

fn finalize_pmgl_chunk(data: &[u8], num_entries: usize) -> Vec<u8> {
    let mut chunk = Vec::with_capacity(DEFAULT_CHUNK_SIZE);
    chunk.extend_from_slice(b"PMGL");
    chunk.extend_from_slice(&0u32.to_le_bytes()); // quickref_size
    chunk.extend_from_slice(&0u32.to_le_bytes()); // unknown1
    chunk.extend_from_slice(&(-1i32).to_le_bytes()); // prev_chunk
    chunk.extend_from_slice(&(-1i32).to_le_bytes()); // next_chunk
    chunk.extend_from_slice(data);
    let padding = DEFAULT_CHUNK_SIZE.saturating_sub(chunk.len() + 2);
    if padding > 0 {
        chunk.resize(chunk.len() + padding, 0);
    }
    chunk.extend_from_slice(&(num_entries as u16).to_le_bytes());
    chunk
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encint_matches_ruby_encoding() {
        let mut out = Vec::new();
        write_encint(&mut out, 0);
        assert_eq!(out, vec![0x00]);
        out.clear();
        write_encint(&mut out, 0x80);
        assert_eq!(out, vec![0x81, 0x00]);
        out.clear();
        write_encint(&mut out, 123_456);
        assert_eq!(out, vec![0x87, 0xC4, 0x40]);
    }
}
