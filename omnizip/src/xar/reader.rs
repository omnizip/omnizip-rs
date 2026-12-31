//! XAR reader — header, zlib TOC (XML parse), heap access with
//! per-file decompression and SHA-1 checksum verification.
#![forbid(unsafe_code)]

use crate::archive_core::{ArchiveEntry, ArchiveError, ArchiveReader, EntryKind};
use crate::xar::toc::{self, Toc};
use crate::xar::{
    parse_header, zlib_decompress, ENCODING_BZIP2, ENCODING_GZIP, ENCODING_LZMA, ENCODING_NONE,
    ENCODING_XZ, HEADER_SIZE,
};
use std::path::Path;

/// Reads a XAR archive held in memory.
pub struct XarReader {
    data: Vec<u8>,
    pub toc: Toc,
    heap_start: usize,
}

impl XarReader {
    /// Parse a XAR from raw bytes.
    ///
    /// # Errors
    ///
    /// [`ArchiveError`] on header, TOC, or checksum problems.
    pub fn from_bytes(data: &[u8]) -> Result<Self, ArchiveError> {
        let header = parse_header(data)?;
        let toc_start = HEADER_SIZE;
        let toc_len = usize::try_from(header.toc_compressed_size).map_err(|_| {
            ArchiveError::InvalidArchive("xar: TOC size does not fit address space".into())
        })?;
        let toc_end = toc_start
            .checked_add(toc_len)
            .ok_or_else(|| ArchiveError::InvalidArchive("xar: TOC size overflows offset".into()))?;
        let compressed = data
            .get(toc_start..toc_end)
            .ok_or_else(|| ArchiveError::InvalidArchive("xar: TOC out of bounds".into()))?;
        let xml = zlib_decompress(compressed)?;
        if xml.len() as u64 != header.toc_uncompressed_size {
            return Err(ArchiveError::InvalidArchive(format!(
                "xar: TOC size mismatch: header says {}, got {}",
                header.toc_uncompressed_size,
                xml.len()
            )));
        }
        let toc = toc::parse_toc(&xml)
            .map_err(|e| ArchiveError::InvalidArchive(format!("xar: TOC XML: {e}")))?;

        // TOC checksum sits right after the compressed TOC; verify it
        // when the style says SHA-1.
        let after_toc = toc_end;
        if toc.checksum.0 == "sha1" {
            let (offset, size) = (toc.checksum.1, toc.checksum.2);
            if size == 20 {
                // XAR's TOC-checksum offset counts from the heap start,
                // which is where the checksum itself begins.
                let start = after_toc
                    .checked_add(usize::try_from(offset).unwrap_or(usize::MAX))
                    .ok_or_else(|| {
                        ArchiveError::InvalidArchive("xar: TOC checksum offset overflows".into())
                    })?;
                let end = start.checked_add(20).ok_or_else(|| {
                    ArchiveError::InvalidArchive("xar: TOC checksum offset overflows".into())
                })?;
                let stored = data.get(start..end).ok_or_else(|| {
                    ArchiveError::InvalidArchive("xar: TOC checksum missing".into())
                })?;
                let computed = crate::crypto::sha1(compressed);
                if stored != computed {
                    return Err(ArchiveError::Checksum("xar: TOC checksum mismatch".into()));
                }
            }
        }

        // Heap offsets (including the checksum's own offset 0) count
        // from the byte after the compressed TOC.
        Ok(Self {
            data: data.to_vec(),
            toc,
            heap_start: after_toc,
        })
    }

    /// Open from disk.
    ///
    /// # Errors
    ///
    /// IO or archive errors.
    pub fn open(path: &Path) -> Result<Self, ArchiveError> {
        let data = std::fs::read(path).map_err(|e| ArchiveError::io("read", path, e))?;
        Self::from_bytes(&data)
    }

    /// Raw archived bytes for one entry (by TOC index).
    fn raw_entry(&self, index: usize) -> Result<(Vec<u8>, &toc::TocData), ArchiveError> {
        let entry = self
            .toc
            .entries
            .get(index)
            .ok_or_else(|| ArchiveError::InvalidArchive(format!("xar: no entry {index}")))?;
        let data = entry.data.as_ref().ok_or_else(|| {
            ArchiveError::InvalidArchive(format!("xar: entry '{}' has no data", entry.name))
        })?;
        let offset = usize::try_from(data.offset).map_err(|_| {
            ArchiveError::InvalidArchive("xar: heap offset does not fit address space".into())
        })?;
        let length = usize::try_from(data.length).map_err(|_| {
            ArchiveError::InvalidArchive("xar: heap length does not fit address space".into())
        })?;
        let start = self
            .heap_start
            .checked_add(offset)
            .ok_or_else(|| ArchiveError::InvalidArchive("xar: heap offset overflows".into()))?;
        let end = start
            .checked_add(length)
            .ok_or_else(|| ArchiveError::InvalidArchive("xar: heap length overflows".into()))?;
        let raw = self
            .data
            .get(start..end)
            .ok_or_else(|| ArchiveError::InvalidArchive("xar: heap data out of bounds".into()))?
            .to_vec();
        Ok((raw, data))
    }
}

impl ArchiveReader for XarReader {
    fn entries(&mut self) -> Result<Vec<ArchiveEntry>, ArchiveError> {
        Ok(self
            .toc
            .entries
            .iter()
            .map(|e| ArchiveEntry {
                name: e.name.clone(),
                size: e.size,
                mtime: e.mtime.map(|t| t as u64),
                mode: e.mode,
                kind: match e.kind.as_str() {
                    "directory" => EntryKind::Directory,
                    "symlink" => EntryKind::Symlink(
                        e.link.as_ref().map(|(_, t)| t.clone()).unwrap_or_default(),
                    ),
                    "hardlink" => EntryKind::HardLink(
                        e.link.as_ref().map(|(_, t)| t.clone()).unwrap_or_default(),
                    ),
                    _ => EntryKind::Regular,
                },
                uid: e.uid.map(|x| x as u32),
                gid: e.gid.map(|x| x as u32),
                uname: String::new(),
                gname: String::new(),
                method: None,
                compressed_size: None,
                crc32: None,
                dos_time: None,
                dos_date: None,
                attributes: None,
                has_stream: None,
                is_empty: None,
                is_anti: None,
                nlink: None,
                dev_major: None,
                dev_minor: None,
                rdev_major: None,
                rdev_minor: None,
            })
            .collect())
    }

    fn read_entry(&mut self, index: usize) -> Result<Vec<u8>, ArchiveError> {
        let (raw, data) = self.raw_entry(index)?;

        // Archived checksum over the stored bytes.
        if let Some(expected) = &data.archived_checksum {
            let computed = to_hex(&crate::crypto::sha1(&raw));
            if !expected.eq_ignore_ascii_case(&computed) {
                return Err(ArchiveError::Checksum(format!(
                    "xar: entry archived-checksum mismatch: expected {expected}, got {computed}"
                )));
            }
        }

        let out = match data.encoding.as_str() {
            "" | ENCODING_NONE => raw,
            ENCODING_GZIP => zlib_decompress(&raw)?,
            ENCODING_BZIP2 => crate::bzip2::decompress_framed(&raw)
                .map_err(|e| ArchiveError::InvalidArchive(format!("xar bzip2: {e}")))?,
            ENCODING_LZMA | "lzma" => crate::lzma::lzma_alone_decompress(&raw)
                .map_err(|e| ArchiveError::InvalidArchive(format!("xar lzma: {e}")))?,
            ENCODING_XZ | "xz" => crate::lzma::xz_decompress(&raw)
                .map_err(|e| ArchiveError::InvalidArchive(format!("xar xz: {e}")))?,
            other => {
                return Err(ArchiveError::UnsupportedFeature {
                    reason: format!("xar: encoding '{other}' not supported"),
                });
            }
        };

        // Extracted checksum over the plain bytes.
        if let Some(expected) = &data.extracted_checksum {
            let computed = to_hex(&crate::crypto::sha1(&out));
            if !expected.eq_ignore_ascii_case(&computed) {
                return Err(ArchiveError::Checksum(format!(
                    "xar: entry extracted-checksum mismatch: expected {expected}, got {computed}"
                )));
            }
        }
        if data.size != 0 && out.len() as u64 != data.size {
            return Err(ArchiveError::InvalidArchive(format!(
                "xar: entry size mismatch: TOC says {}, got {}",
                data.size,
                out.len()
            )));
        }
        Ok(out)
    }
}

fn to_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02x}");
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_non_xar() {
        assert!(XarReader::from_bytes(b"not a xar archive at all").is_err());
    }
}
