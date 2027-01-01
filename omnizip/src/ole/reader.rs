//! CFB reader — DIFAT/FAT chain walking, directory tree traversal
//! (storages as path components), stream reads through the regular
//! FAT or the mini stream.
#![forbid(unsafe_code)]

use crate::archive_core::{ArchiveEntry, ArchiveError, ArchiveReader, EntryKind};
use crate::ole::{fat, obj_type, parse_dir_entry, parse_header, CfbHeader, DirEntry, MINI_CUTOFF};
use std::path::Path;

/// Reads a compound file held in memory.
pub struct OleReader {
    data: Vec<u8>,
    header: CfbHeader,
    /// The flat directory sector chain decoded into entries.
    dir: Vec<DirEntry>,
    /// Full FAT (sector id -> next).
    fat: Vec<u32>,
    /// Mini FAT (mini sector id -> next).
    minifat: Vec<u32>,
    /// The root entry's mini stream (lazily read).
    mini_stream: Vec<u8>,
    /// (path, dir index) for every stream.
    streams: Vec<(String, usize)>,
}

impl OleReader {
    /// Parse a compound file.
    ///
    /// # Errors
    ///
    /// [`ArchiveError`] on structure problems.
    pub fn from_bytes(data: &[u8]) -> Result<Self, ArchiveError> {
        let header = parse_header(data)?;
        let sector = header.sector_size();

        // FAT sectors: the first 109 come from the header's DIFAT
        // slots; larger compound files continue the DIFAT as a chain
        // of sectors (header offset 0x44 → each DIFAT sector holds
        // `entries_per_sector - 1` FAT sector ids plus the next DIFAT
        // sector in its final slot). Apple's 40 MB MSIs exceed the
        // header slots and loop the FAT without following the chain.
        let entries_per_difat = sector / 4 - 1;
        let mut fat = Vec::new();
        let mut fat_sectors = 0usize;
        for &fs in header.difat.iter() {
            if fs == fat::FREESECT {
                continue;
            }
            let off = header.sector_offset(fs);
            let s = data.get(off..off.saturating_add(sector)).ok_or_else(|| {
                ArchiveError::InvalidArchive("ole: FAT sector out of bounds".into())
            })?;
            fat.extend(
                s.chunks_exact(4)
                    .map(|c| u32::from_le_bytes(c.try_into().expect("4"))),
            );
            fat_sectors += 1;
        }
        let mut difat_next = header.first_difat_sector;
        let mut visited = std::collections::HashSet::new();
        // Walk only when the header says the chain exists: ENDOFCHAIN /
        // FREESECT mean "no chain", and a count of 0 overrides even a
        // nonzero head (writers have left 0 there — older omnizip-ole
        // among them).
        while header.num_difat_sectors > 0
            && difat_next != fat::ENDOFCHAIN
            && difat_next != fat::FREESECT
        {
            if !visited.insert(difat_next) || fat_sectors > header.num_fat_sectors as usize + 1 {
                return Err(ArchiveError::InvalidArchive(
                    "ole: DIFAT chain loops or exceeds the FAT count".into(),
                ));
            }
            let off = header.sector_offset(difat_next);
            let s = data.get(off..off.saturating_add(sector)).ok_or_else(|| {
                ArchiveError::InvalidArchive("ole: DIFAT sector out of bounds".into())
            })?;
            let slots = s
                .chunks_exact(4)
                .map(|c| u32::from_le_bytes(c.try_into().expect("4")))
                .collect::<Vec<_>>();
            for &fs in &slots[..entries_per_difat] {
                if fs == fat::FREESECT {
                    continue;
                }
                let off = header.sector_offset(fs);
                let s = data.get(off..off.saturating_add(sector)).ok_or_else(|| {
                    ArchiveError::InvalidArchive("ole: FAT sector out of bounds".into())
                })?;
                fat.extend(
                    s.chunks_exact(4)
                        .map(|c| u32::from_le_bytes(c.try_into().expect("4"))),
                );
                fat_sectors += 1;
            }
            difat_next = slots[entries_per_difat];
        }

        // Directory chain.
        let dir_bytes = read_chain(data, &header, &fat, header.first_dir_sector)?;
        let mut dir = Vec::with_capacity(dir_bytes.len() / 128);
        for i in 0..dir_bytes.len() / 128 {
            if dir_bytes[i * 128 + 66] != obj_type::UNKNOWN {
                dir.push(parse_dir_entry(&dir_bytes, i * 128)?);
            } else {
                dir.push(DirEntry::default());
            }
        }

        // Mini FAT.
        let mut minifat = Vec::new();
        if header.num_minifat_sectors > 0 && header.first_minifat_sector != fat::ENDOFCHAIN {
            let mf = read_chain(data, &header, &fat, header.first_minifat_sector)?;
            minifat.extend(
                mf.chunks_exact(4)
                    .map(|c| u32::from_le_bytes(c.try_into().expect("4"))),
            );
        }

        let root = dir
            .first()
            .ok_or_else(|| ArchiveError::InvalidArchive("ole: no root entry".into()))?;
        let mini_stream = if root.object_type == obj_type::ROOT
            && root.size > 0
            && root.start_sector != fat::ENDOFCHAIN
        {
            read_chain(data, &header, &fat, root.start_sector)?
        } else {
            Vec::new()
        };

        let mut reader = Self {
            data: data.to_vec(),
            header,
            dir,
            fat,
            minifat,
            mini_stream,
            streams: Vec::new(),
        };
        reader.index_streams()?;
        Ok(reader)
    }

    /// Open from disk.
    ///
    /// # Errors
    ///
    /// IO or structure errors.
    pub fn open(path: &Path) -> Result<Self, ArchiveError> {
        let data = std::fs::read(path).map_err(|e| ArchiveError::io("read", path, e))?;
        Self::from_bytes(&data)
    }

    fn index_streams(&mut self) -> Result<(), ArchiveError> {
        if self.dir.is_empty() {
            return Ok(());
        }
        let root_child = self.dir[0].child;
        let mut out = Vec::new();
        if root_child != fat::NOSTREAM {
            let mut visited = std::collections::HashSet::new();
            self.walk_tree(root_child as usize, "", &mut out, &mut visited)?;
        }
        self.streams = out;
        Ok(())
    }

    /// In-order walk of a storage's sibling BST. `visited` guards
    /// against malformed left/right/child links that form cycles
    /// (which would otherwise recurse until stack overflow).
    fn walk_tree(
        &self,
        index: usize,
        prefix: &str,
        out: &mut Vec<(String, usize)>,
        visited: &mut std::collections::HashSet<usize>,
    ) -> Result<(), ArchiveError> {
        if !visited.insert(index) {
            return Err(ArchiveError::InvalidArchive(
                "ole: directory tree cycle".into(),
            ));
        }
        let entry = self.dir.get(index).ok_or_else(|| {
            ArchiveError::InvalidArchive(format!("ole: directory entry {index} missing"))
        })?;
        if entry.left != fat::NOSTREAM && entry.left as usize != index {
            self.walk_tree(entry.left as usize, prefix, out, visited)?;
        }
        let path = if prefix.is_empty() {
            entry.name.clone()
        } else {
            format!("{prefix}/{}", entry.name)
        };
        match entry.object_type {
            obj_type::STREAM => out.push((path, index)),
            obj_type::STORAGE | obj_type::ROOT => {
                if entry.child != fat::NOSTREAM {
                    self.walk_tree(entry.child as usize, &path, out, visited)?;
                }
            }
            _ => {}
        }
        if entry.right != fat::NOSTREAM && entry.right as usize != index {
            self.walk_tree(entry.right as usize, prefix, out, visited)?;
        }
        Ok(())
    }

    /// Read one stream by full path (e.g. `Storage/Stream`).
    ///
    /// # Errors
    ///
    /// [`ArchiveError`] when the stream does not exist.
    pub fn read_stream(&self, path: &str) -> Result<Vec<u8>, ArchiveError> {
        self.read_stream_with_limit(path, None)
    }

    /// Read one stream rejecting a declared size over `max_output`
    /// before reading any sector, and stopping sector reads once
    /// `entry.size` bytes are produced.
    pub(crate) fn read_stream_with_limit(
        &self,
        path: &str,
        max_output: Option<u64>,
    ) -> Result<Vec<u8>, ArchiveError> {
        let index = self
            .streams
            .iter()
            .find(|(p, _)| p == path)
            .map(|(_, i)| *i)
            .ok_or_else(|| ArchiveError::InvalidArchive(format!("ole: no stream '{path}'")))?;
        let entry = &self.dir[index];
        if let Some(limit) = max_output {
            if entry.size > limit {
                return Err(ArchiveError::Security(format!(
                    "ole: stream '{path}' declares {} bytes, over the {limit}-byte read limit",
                    entry.size
                )));
            }
        }
        if entry.size == 0 || entry.start_sector == fat::ENDOFCHAIN {
            return Ok(Vec::new());
        }
        if entry.size < u64::from(self.header.mini_stream_cutoff.max(MINI_CUTOFF)) {
            self.read_mini(entry)
        } else {
            let mut out = read_chain_limited(
                &self.data,
                &self.header,
                &self.fat,
                entry.start_sector,
                Some(entry.size),
            )?;
            out.truncate(usize::try_from(entry.size).unwrap_or(usize::MAX));
            Ok(out)
        }
    }

    fn read_mini(&self, entry: &DirEntry) -> Result<Vec<u8>, ArchiveError> {
        let msize = self.header.mini_sector_size();
        // `entry.size` is an untrusted directory field: never reserve it
        // up front. Start small (the stream grows as sectors are read and
        // stops at `entry.size`).
        let target = usize::try_from(entry.size).unwrap_or(usize::MAX);
        let mut out = Vec::with_capacity(target.min(64 * 1024));
        let mut sect = entry.start_sector;
        let mut guard = 0usize;
        while sect != fat::ENDOFCHAIN && out.len() < target {
            let start = sect as usize * msize;
            let end = (start + msize).min(self.mini_stream.len());
            out.extend_from_slice(self.mini_stream.get(start..end).ok_or_else(|| {
                ArchiveError::InvalidArchive("ole: mini sector out of bounds".into())
            })?);
            sect = *self
                .minifat
                .get(sect as usize)
                .ok_or_else(|| ArchiveError::InvalidArchive("ole: minifat truncated".into()))?;
            guard += 1;
            if guard > 1 << 24 {
                return Err(ArchiveError::InvalidArchive("ole: minifat loop".into()));
            }
        }
        out.truncate(target);
        Ok(out)
    }

    /// All stream paths (storage paths included as directories).
    #[must_use]
    pub fn stream_paths(&self) -> Vec<(String, bool, u64)> {
        let mut out: Vec<(String, bool, u64)> = self
            .streams
            .iter()
            .map(|(p, i)| (p.clone(), false, self.dir[*i].size))
            .collect();
        // Include storages as directory entries (derived from stream
        // path prefixes).
        let mut seen = std::collections::BTreeSet::new();
        for (path, _, _) in &out {
            let mut p = path.as_str();
            while let Some(i) = p.rfind('/') {
                p = &p[..i];
                if !p.is_empty() {
                    seen.insert(p.to_string());
                }
            }
        }
        for s in seen {
            out.push((s, true, 0));
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }
}

/// Read a full sector chain as bytes.
fn read_chain(
    data: &[u8],
    header: &CfbHeader,
    fat: &[u32],
    start: u32,
) -> Result<Vec<u8>, ArchiveError> {
    read_chain_limited(data, header, fat, start, None)
}

/// [`read_chain`] with an optional output cap: stops reading sectors
/// once `max_bytes` have been collected (a declared stream size bounds
/// the working buffer instead of the whole chain).
fn read_chain_limited(
    data: &[u8],
    header: &CfbHeader,
    fat: &[u32],
    start: u32,
    max_bytes: Option<u64>,
) -> Result<Vec<u8>, ArchiveError> {
    let sector = header.sector_size();
    let mut out = Vec::new();
    let mut sect = start;
    let mut guard = 0usize;
    while sect != fat::ENDOFCHAIN {
        if let Some(cap) = max_bytes {
            if out.len() as u64 >= cap {
                break;
            }
        }
        let off = header.sector_offset(sect);
        out.extend_from_slice(
            data.get(off..off.saturating_add(sector))
                .ok_or_else(|| ArchiveError::InvalidArchive("ole: sector out of bounds".into()))?,
        );
        sect = *fat
            .get(sect as usize)
            .ok_or_else(|| ArchiveError::InvalidArchive("ole: fat truncated".into()))?;
        guard += 1;
        if guard > fat.len().max(1) {
            return Err(ArchiveError::InvalidArchive("ole: fat loop".into()));
        }
    }
    Ok(out)
}

impl ArchiveReader for OleReader {
    fn entries(&mut self) -> Result<Vec<ArchiveEntry>, ArchiveError> {
        Ok(self
            .stream_paths()
            .into_iter()
            .map(|(name, is_dir, size)| ArchiveEntry {
                name,
                size: Some(size),
                mtime: None,
                mode: Some(if is_dir { 0o755 } else { 0o644 }),
                kind: if is_dir {
                    EntryKind::Directory
                } else {
                    EntryKind::Regular
                },
                uid: None,
                gid: None,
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
        let paths = self.stream_paths();
        let (name, is_dir, _) = paths
            .get(index)
            .cloned()
            .ok_or_else(|| ArchiveError::InvalidArchive(format!("ole: no entry {index}")))?;
        if is_dir {
            return Ok(Vec::new());
        }
        self.read_stream(&name)
    }

    fn read_entry_bounded(
        &mut self,
        index: usize,
        policy: &crate::archive_core::security::SecurityPolicy,
        budget: &crate::archive_core::security::ExtractionBudget,
    ) -> Result<Vec<u8>, ArchiveError> {
        let limit = budget.remaining_stream_limit(policy);
        let paths = self.stream_paths();
        let (name, is_dir, declared) = paths
            .get(index)
            .cloned()
            .ok_or_else(|| ArchiveError::InvalidArchive(format!("ole: no entry {index}")))?;
        if is_dir {
            return Ok(Vec::new());
        }
        crate::archive_core::ensure_within_limit(&name, declared, limit)?;
        self.read_stream_with_limit(&name, limit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_non_ole() {
        assert!(OleReader::from_bytes(b"surely not an ole file").is_err());
    }
}
