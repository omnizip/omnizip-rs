//! LHA/LZH archive format (`lha`, `lzh`).
//!
//! # Reader
//!
//! Parses header levels 0, 1, 2 and 3, including extended headers
//! (long filenames/directories, Unix mode/uid/gid/names/mtime, large
//! file sizes, Windows timestamps, UTF-16 names) and validates header
//! checksums/CRCs and per-member CRC-16. Supported compression methods
//! for reading:
//!
//! * `-lh0-` and `-lz4-` (stored)
//! * `-lhd-` (directory marker)
//! * `-lh5-` (8 KiB window), `-lh6-` (32 KiB), `-lh7-` (64 KiB) —
//!   static Huffman + LZSS ("new static Huffman") streams
//!
//! Other methods (`-lh1-`, `-lh2-`, `-lh3-`, `-lh4-`, `-lzs-`, `-lz5-`,
//! `-pm*-`) are listed but report [`ArchiveError::UnsupportedFeature`]
//! when decoded. Self-extracting (MZ) prefixes are not scanned; the
//! archive must start at the LHA header.
//!
//! # Writer
//!
//! [`LhaWriter`] emits deterministic header level 2 archives using the
//! stored `-lh0-` method (plus `-lhd-` for directories and the
//! `name|target` symlink convention). It does not implement
//! `-lh5-`/`-lh6-`/`-lh7-` encoding; stored archives are valid LHA that
//! reference tools read.
//!
//! Filenames from legacy non-UTF-8 archives are decoded lossily as
//! UTF-8; LHA's 0xFF (levels 1–3) and `\` (level 0) separators are
//! normalised to `/`.
#![forbid(unsafe_code)]

mod decode;
mod header;
mod writer;

pub use writer::LhaWriter;

use crate::archive_core::{ArchiveEntry, ArchiveError, ArchiveReader, EntryKind};
use crate::lha::header::{crc16, parse_next, LhaHeader};
use std::path::Path;

/// Maximum entries accepted from one archive.
const MAX_ENTRIES: usize = 1_000_000;

/// Reader for an LHA/LZH archive held in memory.
pub struct LhaReader {
    data: Vec<u8>,
    headers: Vec<LhaHeader>,
    entries: Vec<ArchiveEntry>,
}

impl LhaReader {
    /// Parse an LHA archive from raw bytes.
    ///
    /// # Errors
    ///
    /// [`ArchiveError::InvalidArchive`] on empty input, truncated
    /// headers or member data, bad checksums/header CRCs, or malformed
    /// extended headers.
    pub fn from_bytes(data: &[u8]) -> Result<Self, ArchiveError> {
        if data.is_empty() || data[0] == 0 {
            return Err(ArchiveError::InvalidArchive("not an LHA archive".into()));
        }
        let mut cursor = 0usize;
        let mut headers = Vec::new();
        let mut entries = Vec::new();
        while let Some((header, next)) = parse_next(data, cursor)? {
            if headers.len() >= MAX_ENTRIES {
                return Err(ArchiveError::InvalidArchive(
                    "LHA entry count exceeds limit".into(),
                ));
            }
            let data_len = match header.kind {
                EntryKind::Directory | EntryKind::Symlink(_) => 0,
                _ => header.orig_size,
            };
            let mut entry = ArchiveEntry::file(header.name.clone(), data_len);
            entry.mtime = header.mtime;
            entry.mode = header.mode;
            entry.kind = header.kind.clone();
            entry.uid = header.uid;
            entry.gid = header.gid;
            entry.uname = header.uname.clone();
            entry.gname = header.gname.clone();
            entry.compressed_size = Some(header.comp_size);
            entries.push(entry);
            headers.push(header);
            cursor = next;
        }
        if headers.is_empty() {
            return Err(ArchiveError::InvalidArchive("no LHA entries".into()));
        }
        Ok(Self {
            data: data.to_vec(),
            headers,
            entries,
        })
    }

    /// Open an LHA archive from disk.
    ///
    /// # Errors
    ///
    /// IO or archive structure errors.
    pub fn open(path: &Path) -> Result<Self, ArchiveError> {
        let data = std::fs::read(path).map_err(|e| ArchiveError::io("read", path, e))?;
        Self::from_bytes(&data)
    }

    /// The 5-byte compression method id of entry `index` (e.g. `-lh5-`).
    #[must_use]
    pub fn entry_method(&self, index: usize) -> Option<&str> {
        self.headers.get(index).map(|h| h.method.as_str())
    }

    /// Number of entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the archive has no entries (false for a parsed reader).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

impl ArchiveReader for LhaReader {
    fn entries(&mut self) -> Result<Vec<ArchiveEntry>, ArchiveError> {
        Ok(self.entries.clone())
    }

    fn read_entry(&mut self, index: usize) -> Result<Vec<u8>, ArchiveError> {
        let header = self
            .headers
            .get(index)
            .ok_or_else(|| ArchiveError::InvalidArchive(format!("no LHA entry {index}")))?
            .clone();
        if matches!(header.kind, EntryKind::Directory | EntryKind::Symlink(_)) {
            return Ok(Vec::new());
        }
        let comp_len = usize::try_from(header.comp_size)
            .map_err(|_| ArchiveError::InvalidArchive("LHA compressed size overflow".into()))?;
        let end = header
            .data_start
            .checked_add(comp_len)
            .ok_or_else(|| ArchiveError::InvalidArchive("LHA member offset overflow".into()))?;
        let input = self
            .data
            .get(header.data_start..end)
            .ok_or_else(|| ArchiveError::InvalidArchive("truncated LHA member data".into()))?;
        let output = decode::decompress(&header.method, input, header.orig_size)?;
        if output.len() as u64 != header.orig_size {
            return Err(ArchiveError::InvalidArchive(format!(
                "LHA entry '{}' decompressed to {} bytes, expected {}",
                header.name,
                output.len(),
                header.orig_size
            )));
        }
        if let Some(expected) = header.crc {
            let actual = crc16(&output);
            if actual != expected {
                return Err(ArchiveError::Checksum(format!(
                    "LHA CRC mismatch for '{}': expected {expected:04x}, got {actual:04x}",
                    header.name
                )));
            }
        }
        Ok(output)
    }

    fn read_entry_bounded(
        &mut self,
        index: usize,
        policy: &crate::archive_core::security::SecurityPolicy,
        budget: &crate::archive_core::security::ExtractionBudget,
    ) -> Result<Vec<u8>, ArchiveError> {
        let limit = budget.remaining_stream_limit(policy);
        let (name, declared) = self
            .headers
            .get(index)
            .map(|h| (h.name.clone(), h.orig_size))
            .ok_or_else(|| ArchiveError::InvalidArchive(format!("no LHA entry {index}")))?;
        crate::archive_core::ensure_within_limit(&name, declared, limit)?;
        self.read_entry(index)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive_core::{ArchiveWriter, NewEntry, WriteOptions};

    fn opts() -> WriteOptions {
        WriteOptions::deterministic().with_mtime(1_700_000_000)
    }

    #[test]
    fn rejects_non_lha_and_truncated_input() {
        assert!(LhaReader::from_bytes(b"").is_err());
        assert!(LhaReader::from_bytes(&[0]).is_err());
        assert!(LhaReader::from_bytes(b"not an lha archive at all").is_err());

        let o = opts();
        let mut w = LhaWriter::new();
        w.add_file(&NewEntry::file("a.txt", &o), b"hello", &o)
            .unwrap();
        let bytes = w.finish_bytes().unwrap();
        // Truncate inside the header and inside the data.
        for len in [1usize, 5, 20, 24, 30, bytes.len() - 3] {
            assert!(
                LhaReader::from_bytes(&bytes[..len]).is_err(),
                "truncation at {len} should fail"
            );
        }
        // Corrupt the header CRC.
        let mut bad = bytes.clone();
        bad[27] ^= 0xff;
        assert!(LhaReader::from_bytes(&bad).is_err());
    }

    #[test]
    fn reports_crc_mismatch_and_unsupported_method() {
        let o = opts();
        let mut w = LhaWriter::new();
        w.add_file(&NewEntry::file("a.txt", &o), b"hello", &o)
            .unwrap();
        let mut bytes = w.finish_bytes().unwrap();
        // Flip a data byte: header stays valid, CRC fails.
        let data_pos = bytes.len() - 4;
        bytes[data_pos] ^= 0xff;
        let mut reader = LhaReader::from_bytes(&bytes).unwrap();
        let err = reader.read_entry(0).unwrap_err();
        assert!(matches!(err, ArchiveError::Checksum(_)), "got {err:?}");

        // Unsupported method: patch the method in a level-0 stored header.
        let mut h = Vec::new();
        h.push(0u8); // size placeholder
        h.push(0u8); // checksum placeholder
        h.extend_from_slice(b"-lh1-");
        h.extend_from_slice(&2u32.to_le_bytes()); // compressed size
        h.extend_from_slice(&2u32.to_le_bytes()); // original size
        h.extend_from_slice(&0u32.to_le_bytes()); // DOS time
        h.push(0x20); // attr
        h.push(0); // level
        h.push(1); // name len
        h.push(b'a');
        h.extend_from_slice(&0u16.to_le_bytes()); // crc
        h[0] = (h.len() - 2) as u8;
        let sum: u8 = h[2..].iter().fold(0u8, |a, b| a.wrapping_add(*b));
        h[1] = sum;
        h.extend_from_slice(b"hi");
        let mut reader = LhaReader::from_bytes(&h).unwrap();
        let entries = reader.entries().unwrap();
        assert_eq!(entries[0].name, "a");
        assert!(matches!(
            reader.read_entry(0),
            Err(ArchiveError::UnsupportedFeature { .. })
        ));
    }
}
