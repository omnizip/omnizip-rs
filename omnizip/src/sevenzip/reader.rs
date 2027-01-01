//! 7z reader — port of the Ruby `reader.rb` (single-volume path):
//! start header, plain/encoded next header, metadata parse,
//! entry→stream mapping, and folder decoding through the coder chain
//! (Copy / LZMA / LZMA2 / BZip2 / Deflate with delta + BCJ filters),
//! with solid-folder caching. Multi-pack folders decode through the
//! BCJ2 path (Ruby `Bcj2StreamDecompressor`).
//!
//! ## Solid folders and memory
//!
//! A 7z folder is decoded as a unit: every stream in a solid folder is
//! a slice of the same decoded buffer. The decoded size is capped by
//! [`SecurityPolicy::max_solid_folder_size`](crate::archive_core::security::SecurityPolicy::max_solid_folder_size)
//! (default 512 MiB) on `extract_to`, and by the reader's own cap
//! (same default, [`SevenZipReader::with_max_solid_folder_size`]) for
//! direct `read_entry` calls; the cap is checked against the declared
//! folder size before decoding and the coders are given the same output
//! limit. `extract_to` decodes one folder at a time in archive order
//! and writes each entry directly from the decoded buffer (no cache and
//! no per-entry copy); random-access `read_entry` keeps the existing
//! solid-folder cache, bounded by the same cap.
#![forbid(unsafe_code)]

use crate::archive_core::security::{
    enforce_solid_folder_size, SecurityPolicy, DEFAULT_MAX_SOLID_FOLDER_SIZE,
};
use crate::archive_core::{
    prepare_extraction, write_entry_secured, ArchiveEntry, ArchiveError, ArchiveReader, EntryKind,
};
use crate::sevenzip::{
    method, parse_start_header, parser, property, CoderInfo, FileEntry, Folder, StartHeader,
    StreamInfo, START_HEADER_SIZE,
};
use std::collections::HashMap;
use std::path::Path;

/// Hard cap on the decompressed 7z metadata header (encoded header or
/// plain next header). A 64 MiB header is orders of magnitude beyond
/// practical archives and bounds a compressed/steganographic header
/// bomb before any entry policy exists.
pub const MAX_ENCODED_HEADER_BYTES: usize = 64 << 20;

/// Bounded-read cap on the PPMd model arena requested by 7z coder
/// properties (mirrors ZIP method 98's bounded PPMd arena cap).
const MAX_BOUNDED_PPMD_ARENA: u32 = 64 << 20;

/// Reads a 7z archive held in memory.
pub struct SevenZipReader {
    data: Vec<u8>,
    start: StartHeader,
    pub stream_info: StreamInfo,
    pub entries: Vec<FileEntry>,
    password: Option<String>,
    /// Decoded solid folders, cached until all their files are read.
    solid_cache: HashMap<usize, Vec<u8>>,
    /// Reader-level solid-folder size cap for `read_entry` (and
    /// `folder_data`). `extract_to` uses the policy's cap instead.
    max_solid_folder_size: Option<u64>,
}

impl SevenZipReader {
    /// Parse a 7z from raw bytes.
    ///
    /// # Errors
    ///
    /// [`ArchiveError`] on structure, CRC, or decode problems.
    pub fn from_bytes(data: &[u8]) -> Result<Self, ArchiveError> {
        Self::from_bytes_with_password(data, None)
    }

    /// Parse a 7z with a bounded-read policy applied to the encoded
    /// metadata header.
    ///
    /// # Errors
    ///
    /// As [`Self::from_bytes`], or [`ArchiveError::Security`] when the
    /// encoded header expands past the policy allowance.
    pub fn from_bytes_with_policy(
        data: &[u8],
        policy: &SecurityPolicy,
    ) -> Result<Self, ArchiveError> {
        Self::from_bytes_with_password_and_policy(data, None, Some(policy))
    }

    /// Parse with a password (encrypted streams / headers).
    ///
    /// # Errors
    ///
    /// As [`Self::from_bytes`].
    pub fn from_bytes_with_password(
        bytes: &[u8],
        password: Option<&str>,
    ) -> Result<Self, ArchiveError> {
        Self::from_bytes_with_password_and_policy(bytes, password, None)
    }

    /// Parse with a password and an optional policy bounding the
    /// encoded metadata header decode.
    ///
    /// # Errors
    ///
    /// As [`Self::from_bytes`], or [`ArchiveError::Security`] when the
    /// encoded header exceeds the bound.
    pub fn from_bytes_with_password_and_policy(
        bytes: &[u8],
        password: Option<&str>,
        policy: Option<&SecurityPolicy>,
    ) -> Result<Self, ArchiveError> {
        let data: Vec<u8> = bytes.to_vec();
        let start = parse_start_header(&data)?;
        let header_pos = START_HEADER_SIZE + start.next_header_offset as usize;
        let raw = data
            .get(header_pos..header_pos + start.next_header_size as usize)
            .ok_or_else(|| ArchiveError::InvalidArchive("7z: next header out of bounds".into()))?;

        // Verify the next-header CRC.
        let computed = crate::archive_core::crc32(raw);
        if computed != start.next_header_crc {
            return Err(ArchiveError::Checksum(format!(
                "7z: next-header CRC mismatch: stored {:08X}, computed {computed:08X}",
                start.next_header_crc
            )));
        }

        // Encoded header (compressed; AES-encrypted headers arrive as
        // an AES coder in the encoded stream info).
        let header = if raw.first() == Some(&(property::ENCODED_HEADER as u8)) {
            let info = parser::streams_info_top(raw)?;
            let folder = info.folders.first().ok_or_else(|| {
                ArchiveError::InvalidArchive("7z: encoded header has no folder".into())
            })?;
            let pack_pos = START_HEADER_SIZE + info.pack_pos as usize;
            let pack_size = info.pack_sizes.first().copied().unwrap_or(0) as usize;
            let packed = data.get(pack_pos..pack_pos + pack_size).ok_or_else(|| {
                ArchiveError::InvalidArchive("7z: encoded header bytes missing".into())
            })?;
            let header_limit = raw_header_limit(pack_size as u64, policy);
            let expected = usize::try_from(folder.uncompressed_size()).map_err(|_| {
                ArchiveError::InvalidArchive("7z: encoded header size out of range".into())
            })?;
            decode_folder_with_limit(folder, packed, password, expected, Some(header_limit))?
        } else {
            raw.to_vec()
        };

        let (stream_info, entries) = parser::parse_metadata(&header)?;
        let mut reader = Self {
            data,
            start,
            stream_info,
            entries,
            password: password.map(String::from),
            solid_cache: HashMap::new(),
            max_solid_folder_size: policy.map_or(Some(DEFAULT_MAX_SOLID_FOLDER_SIZE), |p| {
                p.max_solid_folder_size
            }),
        };
        reader.map_entries_to_streams();
        Ok(reader)
    }

    /// Override the solid-folder size cap used by `read_entry` and
    /// `folder_data` (`None` disables the cap). `extract_to` uses the
    /// [`SecurityPolicy`]'s `max_solid_folder_size` instead.
    #[must_use]
    pub fn with_max_solid_folder_size(mut self, cap: Option<u64>) -> Self {
        self.max_solid_folder_size = cap;
        self
    }

    /// The reader-level solid-folder size cap.
    #[must_use]
    pub const fn max_solid_folder_size(&self) -> Option<u64> {
        self.max_solid_folder_size
    }

    /// Open from disk.
    ///
    /// # Errors
    ///
    /// IO or archive errors.
    pub fn open(path: &Path) -> Result<Self, ArchiveError> {
        let bytes = std::fs::read(path).map_err(|e| ArchiveError::io("read", path, e))?;
        Self::from_bytes(&bytes)
    }

    /// Open from disk with a password.
    ///
    /// # Errors
    ///
    /// IO or archive errors.
    pub fn open_with_password(path: &Path, password: &str) -> Result<Self, ArchiveError> {
        let bytes = std::fs::read(path).map_err(|e| ArchiveError::io("read", path, e))?;
        Self::from_bytes_with_password(&bytes, Some(password))
    }

    #[must_use]
    pub const fn start_header(&self) -> StartHeader {
        self.start
    }

    fn map_entries_to_streams(&mut self) {
        let mut stream_idx = 0usize;
        for i in 0..self.entries.len() {
            if !self.entries[i].has_stream {
                continue;
            }
            let mut folder_idx = 0usize;
            let mut accumulated = 0usize;
            for (fi, num) in self
                .stream_info
                .num_unpack_streams_in_folders
                .iter()
                .enumerate()
            {
                if stream_idx < accumulated + *num as usize {
                    folder_idx = fi;
                    break;
                }
                accumulated += *num as usize;
            }
            let size = self
                .stream_info
                .unpack_sizes
                .get(stream_idx)
                .copied()
                .unwrap_or(0);
            self.entries[i].folder_index = folder_idx;
            self.entries[i].file_index = i;
            self.entries[i].size = size;
            self.entries[i].crc = self.stream_info.digests.get(stream_idx).copied().flatten();
            stream_idx += 1;
        }
    }

    /// Offset (within the decoded folder) of the file's portion in a
    /// solid block.
    fn solid_offset(&self, entry: &FileEntry) -> usize {
        let mut offset = 0usize;
        for e in &self.entries {
            if e.file_index == entry.file_index {
                break;
            }
            if e.has_stream && e.folder_index == entry.folder_index {
                offset += e.size as usize;
            }
        }
        offset
    }

    /// Sum of the declared sizes of every entry stored in `folder_index`.
    /// A folder's decoded output is capped by this sum under a bounded
    /// read, so a lying folder header cannot expand past what its
    /// entries declare.
    fn folder_declared_bytes(&self, folder_index: usize) -> u64 {
        self.entries
            .iter()
            .filter(|e| e.has_stream && e.folder_index == folder_index)
            .fold(0u64, |acc, e| acc.saturating_add(e.size))
    }

    /// Decode (and cache) a whole folder through the reader's
    /// solid-folder cap.
    fn folder_data(&mut self, folder_index: usize) -> Result<Vec<u8>, ArchiveError> {
        if let Some(cached) = self.solid_cache.get(&folder_index) {
            return Ok(cached.clone());
        }
        let decoded = self.decode_folder_uncached(folder_index, self.max_solid_folder_size)?;
        self.solid_cache.insert(folder_index, decoded.clone());
        Ok(decoded)
    }

    /// Tightest folder-size cap from the policy's solid-folder cap, the
    /// remaining extraction budget (from the start of the operation)
    /// and the sum of declared entry sizes in the folder.
    fn bounded_folder_cap(
        &self,
        folder_index: usize,
        policy: &SecurityPolicy,
        budget: &crate::archive_core::security::ExtractionBudget,
    ) -> Option<u64> {
        let budget_cap = budget
            .remaining_total_limit(policy)
            .map(|remaining| remaining.saturating_add(budget.decompressed_bytes()));
        let declared = Some(self.folder_declared_bytes(folder_index));
        [policy.max_solid_folder_size, budget_cap, declared]
            .into_iter()
            .flatten()
            .min()
    }

    /// Decode a folder without consulting or filling the solid cache,
    /// enforcing `cap` (the declared folder size before any decode and
    /// the actual decoded length afterwards). `extract_to` calls this
    /// once per folder in archive order.
    fn decode_folder_uncached(
        &mut self,
        folder_index: usize,
        cap: Option<u64>,
    ) -> Result<Vec<u8>, ArchiveError> {
        let folder = self.stream_info.folders.get(folder_index).ok_or_else(|| {
            ArchiveError::InvalidArchive(format!("7z: folder {folder_index} missing"))
        })?;
        // Check the declared folder size before allocating anything:
        // a solid folder is decoded as one buffer.
        enforce_solid_folder_size(
            cap,
            folder.uncompressed_size(),
            &format!("7z: solid folder {folder_index}"),
        )?;
        let max_output = cap.map(|c| usize::try_from(c).unwrap_or(usize::MAX));

        // Pack-stream index range for this folder.
        let mut pack_idx = 0usize;
        let mut byte_offset = 0usize;
        for (i, f) in self.stream_info.folders.iter().enumerate() {
            if i == folder_index {
                break;
            }
            pack_idx += f.pack_stream_indices.len();
            for p in &self.stream_info.pack_sizes[pack_idx - f.pack_stream_indices.len()..pack_idx]
            {
                byte_offset += *p as usize;
            }
        }
        let num_packs = folder.pack_stream_indices.len();
        let pack_pos = START_HEADER_SIZE + self.stream_info.pack_pos as usize + byte_offset;
        if num_packs != 1 {
            let decoded =
                self.decode_bcj2_folder(folder, pack_idx, num_packs, pack_pos, max_output)?;
            if let Some(limit) = max_output {
                if decoded.len() > limit {
                    return Err(ArchiveError::Security(format!(
                        "7z: solid folder {folder_index} decoded {} bytes, over the {limit}-byte solid-folder limit",
                        decoded.len()
                    )));
                }
            }
            return Ok(decoded);
        }
        let pack_size = self
            .stream_info
            .pack_sizes
            .get(pack_idx)
            .copied()
            .unwrap_or(0) as usize;
        if let Some(limit) = max_output {
            if pack_size as u64 > crate::archive_core::compressed_payload_cap(limit as u64) {
                return Err(ArchiveError::Security(format!(
                    "7z: folder {folder_index} packed stream ({pack_size} bytes) exceeds the {limit}-byte read limit"
                )));
            }
        }
        let packed = self
            .data
            .get(pack_pos..pack_pos + pack_size)
            .ok_or_else(|| ArchiveError::InvalidArchive("7z: packed data out of bounds".into()))?
            .to_vec();

        let expected = usize::try_from(folder.uncompressed_size()).map_err(|_| {
            ArchiveError::InvalidArchive("7z: folder uncompressed size out of range".into())
        })?;
        let decoded = decode_folder_with_limit(
            folder,
            &packed,
            self.password.as_deref(),
            expected,
            max_output,
        )?;
        if let Some(limit) = max_output {
            if decoded.len() > limit {
                return Err(ArchiveError::Security(format!(
                    "7z: solid folder {folder_index} decoded {} bytes, over the {limit}-byte solid-folder limit",
                    decoded.len()
                )));
            }
        }
        Ok(decoded)
    }

    /// Ruby `Bcj2StreamDecompressor`: a multi-pack folder whose coder
    /// chain ends in the BCJ2 filter. Each of the four BCJ2 inputs is
    /// either bound to a sub-coder's output (decoded first) or fed
    /// directly by a pack stream; the four results are then combined
    /// by the standard BCJ2 decoder.
    fn decode_bcj2_folder(
        &self,
        folder: &Folder,
        first_pack: usize,
        num_packs: usize,
        pack_pos: usize,
        max_output: Option<usize>,
    ) -> Result<Vec<u8>, ArchiveError> {
        let expected_total = usize::try_from(folder.uncompressed_size()).map_err(|_| {
            ArchiveError::InvalidArchive("7z: BCJ2 output size out of range".into())
        })?;
        if let Some(limit) = max_output {
            if expected_total > limit {
                return Err(ArchiveError::Security(format!(
                    "7z: BCJ2 folder declares {expected_total} uncompressed bytes, over the {limit}-byte read limit"
                )));
            }
        }
        let bcj2_idx = folder
            .coders
            .iter()
            .position(|c| c.method_id == method::BCJ2)
            .ok_or_else(|| {
                ArchiveError::InvalidArchive("7z: multi-pack folder without a BCJ2 coder".into())
            })?;

        // Composite in/out stream base index per coder.
        let mut in_base = Vec::with_capacity(folder.coders.len());
        let mut out_base = Vec::with_capacity(folder.coders.len());
        let (mut ins, mut outs) = (0u64, 0u64);
        for coder in &folder.coders {
            in_base.push(ins);
            out_base.push(outs);
            ins += coder.num_in_streams;
            outs += coder.num_out_streams;
        }
        let bcj2_in_base = in_base[bcj2_idx];

        // Absolute byte positions of each pack stream for this folder.
        let mut positions = Vec::with_capacity(num_packs);
        let mut pos = pack_pos;
        for p in &self.stream_info.pack_sizes[first_pack..first_pack + num_packs] {
            positions.push(pos);
            pos += *p as usize;
        }
        let pack_bytes = |pack_idx: usize| -> Result<Vec<u8>, ArchiveError> {
            let size = self.stream_info.pack_sizes[first_pack + pack_idx] as usize;
            if let Some(limit) = max_output {
                if size as u64 > crate::archive_core::compressed_payload_cap(limit as u64) {
                    return Err(ArchiveError::Security(format!(
                        "7z: BCJ2 packed stream ({size} bytes) exceeds the {limit}-byte read limit"
                    )));
                }
            }
            let start = positions[pack_idx];
            self.data
                .get(start..start + size)
                .map(<[u8]>::to_vec)
                .ok_or_else(|| ArchiveError::InvalidArchive("7z: packed data out of bounds".into()))
        };
        // pack_stream_indices[i] = the unbound input stream of pack
        // stream i (not necessarily in sorted order).
        let pack_of_input = |input: u64| -> Option<usize> {
            folder.pack_stream_indices.iter().position(|&i| i == input)
        };
        let bound_output = |input: u64| -> Option<u64> {
            folder
                .bind_pairs
                .iter()
                .find(|&&(bin, _)| bin == input)
                .map(|&(_, out)| out)
        };
        let coder_of_output = |output: u64| -> Option<usize> {
            folder.coders.iter().enumerate().position(|(ci, _)| {
                output >= out_base[ci] && output < out_base[ci] + folder.coders[ci].num_out_streams
            })
        };
        let decode_subcoder = |coder: &CoderInfo,
                               pack_idx: usize,
                               unpack_idx: u64|
         -> Result<Vec<u8>, ArchiveError> {
            let expected = usize::try_from(
                folder
                    .unpack_sizes
                    .get(unpack_idx as usize)
                    .copied()
                    .unwrap_or(0),
            )
            .map_err(|_| {
                ArchiveError::InvalidArchive("7z: BCJ2 sub-stream size out of range".into())
            })?;
            if let Some(limit) = max_output {
                if expected > limit {
                    return Err(ArchiveError::Security(format!(
                        "7z: BCJ2 sub-stream declares {expected} bytes, over the {limit}-byte read limit"
                    )));
                }
            }
            decode_coder(
                coder,
                pack_bytes(pack_idx)?,
                self.password.as_deref(),
                expected,
                max_output,
            )
        };

        let mut streams = crate::filters::Bcj2StreamData::default();
        let mut parts: [Option<Vec<u8>>; 4] = [None, None, None, None];
        for (i, part) in parts.iter_mut().enumerate() {
            let input = bcj2_in_base + i as u64;
            if let Some(output) = bound_output(input) {
                // Bound: fed by a coder's output — find that coder's own
                // unbound input stream (its pack stream) and decode.
                let coder_idx = coder_of_output(output).ok_or_else(|| {
                    ArchiveError::InvalidArchive("7z: BCJ2 bind pair has no source coder".into())
                })?;
                let source_in_base = in_base[coder_idx];
                let source_num_in = folder.coders[coder_idx].num_in_streams;
                let pack_idx = (0..source_num_in)
                    .filter_map(|s| pack_of_input(source_in_base + s))
                    .next()
                    .ok_or_else(|| {
                        ArchiveError::InvalidArchive(
                            "7z: BCJ2 source coder has no pack stream".into(),
                        )
                    })?;
                *part = Some(decode_subcoder(
                    &folder.coders[coder_idx],
                    pack_idx,
                    output,
                )?);
            } else {
                // Unbound: a direct pack stream (typically the rc stream).
                let pack_idx = pack_of_input(input).ok_or_else(|| {
                    ArchiveError::InvalidArchive("7z: BCJ2 unbound input has no pack stream".into())
                })?;
                *part = Some(pack_bytes(pack_idx)?);
            }
        }
        let [main, call, jump, rc] = parts;
        streams.main = main
            .ok_or_else(|| ArchiveError::InvalidArchive("7z: BCJ2 main stream missing".into()))?;
        streams.call = call
            .ok_or_else(|| ArchiveError::InvalidArchive("7z: BCJ2 call stream missing".into()))?;
        streams.jump = jump
            .ok_or_else(|| ArchiveError::InvalidArchive("7z: BCJ2 jump stream missing".into()))?;
        streams.rc =
            rc.ok_or_else(|| ArchiveError::InvalidArchive("7z: BCJ2 rc stream missing".into()))?;

        let decoded = crate::filters::Bcj2Decoder::new(streams).decode(expected_total);
        if decoded.len() != expected_total {
            return Err(ArchiveError::InvalidArchive(format!(
                "7z: BCJ2 decoded {} bytes, expected {expected_total}",
                decoded.len()
            )));
        }
        Ok(decoded)
    }
}

impl SevenZipReader {
    /// Packed byte count for a single-stream folder (solid folders
    /// share packed bytes across streams, so their entries report
    /// none — the Ruby reader's convention).
    fn entry_compressed_size(&self, e: &FileEntry) -> Option<u64> {
        if !e.has_stream {
            return None;
        }
        let num_streams = self
            .stream_info
            .num_unpack_streams_in_folders
            .get(e.folder_index)
            .copied()
            .unwrap_or(1);
        if num_streams != 1 {
            return None;
        }
        let folder = self.stream_info.folders.get(e.folder_index)?;
        Some(
            folder
                .pack_stream_indices
                .iter()
                .filter_map(|&pi| {
                    usize::try_from(pi)
                        .ok()
                        .and_then(|i| self.stream_info.pack_sizes.get(i))
                        .copied()
                })
                .sum(),
        )
    }
}

impl ArchiveReader for SevenZipReader {
    fn entries(&mut self) -> Result<Vec<ArchiveEntry>, ArchiveError> {
        Ok(self
            .entries
            .iter()
            .filter(|e| !e.name.is_empty())
            .map(|e| ArchiveEntry {
                name: e.name.clone(),
                size: Some(e.size),
                mtime: e.mtime,
                mode: e.unix_mode().or(Some(if e.is_dir { 0o755 } else { 0o644 })),
                kind: if e.is_dir {
                    EntryKind::Directory
                } else {
                    EntryKind::Regular
                },
                uid: None,
                gid: None,
                uname: String::new(),
                gname: String::new(),
                method: None,
                compressed_size: self.entry_compressed_size(e),
                crc32: e.crc,
                dos_time: None,
                dos_date: None,
                attributes: e.attributes,
                has_stream: Some(e.has_stream),
                is_empty: Some(e.is_empty),
                is_anti: Some(e.is_anti),
                nlink: None,
                dev_major: None,
                dev_minor: None,
                rdev_major: None,
                rdev_minor: None,
            })
            .collect())
    }

    fn read_entry(&mut self, index: usize) -> Result<Vec<u8>, ArchiveError> {
        self.read_entry_inner(index, None, None, None)
    }

    fn read_entry_bounded(
        &mut self,
        index: usize,
        policy: &SecurityPolicy,
        budget: &crate::archive_core::security::ExtractionBudget,
    ) -> Result<Vec<u8>, ArchiveError> {
        let entry_limit = budget.remaining_stream_limit(policy);
        self.read_entry_inner(index, entry_limit, Some(policy), Some(budget))
    }
}

impl SevenZipReader {
    fn read_entry_inner(
        &mut self,
        index: usize,
        entry_limit: Option<u64>,
        policy: Option<&SecurityPolicy>,
        budget: Option<&crate::archive_core::security::ExtractionBudget>,
    ) -> Result<Vec<u8>, ArchiveError> {
        // Map the listing index (skipping unnamed entries) back to the
        // files-info index.
        let listed: Vec<usize> = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| !e.name.is_empty())
            .map(|(i, _)| i)
            .collect();
        let entry_i = *listed
            .get(index)
            .ok_or_else(|| ArchiveError::InvalidArchive(format!("7z: no entry {index}")))?;
        let entry = self.entries[entry_i].clone();
        if !entry.has_stream {
            return Ok(Vec::new());
        }
        if let Some(limit) = entry_limit {
            if entry.size > limit {
                return Err(ArchiveError::Security(format!(
                    "7z: entry '{}' declares {} uncompressed bytes, over the {limit}-byte read limit",
                    entry.name, entry.size
                )));
            }
        }

        // Under a bounded read the folder decode is capped by the
        // policy's solid-folder cap, the active budget and the sum of
        // declared entry sizes in the folder (a lying folder header
        // cannot expand past what its entries declare).
        let full = match (policy, budget) {
            (Some(policy), Some(budget)) => {
                let cap = self.bounded_folder_cap(entry.folder_index, policy, budget);
                self.decode_folder_uncached(entry.folder_index, cap)?
            }
            _ => self.folder_data(entry.folder_index)?,
        };
        let num_in_folder = self
            .stream_info
            .num_unpack_streams_in_folders
            .get(entry.folder_index)
            .copied()
            .unwrap_or(1);
        let entry_size = usize::try_from(entry.size).unwrap_or(usize::MAX);
        let data = if num_in_folder > 1 {
            let offset = self.solid_offset(&entry);
            match offset.checked_add(entry_size) {
                Some(end) => full.get(offset..end).unwrap_or(&[]).to_vec(),
                None => Vec::new(),
            }
        } else {
            full[..entry_size.min(full.len())].to_vec()
        };
        if let Some(limit) = entry_limit {
            if data.len() as u64 > limit {
                return Err(ArchiveError::Security(format!(
                    "7z: entry '{}' decoded {} bytes, over the {limit}-byte read limit",
                    entry.name,
                    data.len()
                )));
            }
        }

        // Evict the solid cache once every file in the folder has been
        // served.
        if num_in_folder > 1 {
            let _ = &entry_i;
            let all_served = false;
            // Cheap heuristic: keep the cache; large solid folders are
            // served in listing order in practice, and memory is
            // bounded by the folder size. Evict when the last file of
            // the folder is read.
            let last_of_folder = self
                .entries
                .iter()
                .enumerate()
                .filter(|(_, e)| e.has_stream && e.folder_index == entry.folder_index)
                .map(|(i, _)| i)
                .max()
                == Some(entry_i);
            if all_served || last_of_folder {
                self.solid_cache.remove(&entry.folder_index);
            }
        }

        if let Some(crc) = entry.crc {
            let computed = crate::archive_core::crc32(&data);
            if computed != crc {
                return Err(ArchiveError::Checksum(format!(
                    "7z: entry '{}': CRC mismatch: stored {crc:08X}, computed {computed:08X}",
                    entry.name
                )));
            }
        }
        Ok(data)
    }

    /// Sequential bounded-memory extraction: each folder is decoded
    /// once, in archive order, under `policy.max_solid_folder_size`,
    /// its entries are written directly from the decoded buffer and the
    /// folder is dropped before the next one is decoded. No
    /// solid-folder cache and no per-entry `Vec` copy.
    ///
    /// # Errors
    ///
    /// As the default [`ArchiveReader::extract_to`], plus
    /// [`ArchiveError::Security`] when a solid folder exceeds the
    /// policy cap.
    fn extract_to(
        &mut self,
        output_dir: &Path,
        policy: &SecurityPolicy,
    ) -> Result<(), ArchiveError> {
        let listed: Vec<usize> = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, e)| !e.name.is_empty())
            .map(|(i, _)| i)
            .collect();
        let entries = self.entries()?;
        let (sanitized, budget) = prepare_extraction(&entries, policy)?;
        // One decoded folder at a time; a folder is reused for its
        // consecutive entries without re-decoding.
        let mut current: Option<(usize, Vec<u8>)> = None;
        for (index, entry) in entries.iter().enumerate() {
            let Some(safe) = sanitized[index].as_deref() else {
                continue;
            };
            if matches!(
                entry.kind,
                EntryKind::Directory | EntryKind::Symlink(_) | EntryKind::HardLink(_)
            ) {
                write_entry_secured(output_dir, policy, &budget, safe, entry, None)?;
                continue;
            }
            let entry_i = *listed
                .get(index)
                .ok_or_else(|| ArchiveError::InvalidArchive(format!("7z: no entry {index}")))?;
            let fe = &self.entries[entry_i];
            if !fe.has_stream {
                write_entry_secured(output_dir, policy, &budget, safe, entry, Some(&[]))?;
                continue;
            }
            let folder_index = fe.folder_index;
            let entry_size = usize::try_from(fe.size).unwrap_or(usize::MAX);
            let entry_crc = fe.crc;
            let entry_name = fe.name.clone();
            let num_in_folder = self
                .stream_info
                .num_unpack_streams_in_folders
                .get(folder_index)
                .copied()
                .unwrap_or(1);
            let solid_start = (num_in_folder > 1).then(|| self.solid_offset(fe));
            if current.as_ref().is_none_or(|(fi, _)| *fi != folder_index) {
                current = None; // drop the previous folder first
                let cap = self.bounded_folder_cap(folder_index, policy, &budget);
                let decoded = self.decode_folder_uncached(folder_index, cap)?;
                current = Some((folder_index, decoded));
            }
            let Some((_, full)) = current.as_ref() else {
                return Err(ArchiveError::InvalidArchive(
                    "7z: folder buffer missing during extraction".into(),
                ));
            };
            let data: &[u8] = if let Some(offset) = solid_start {
                full.get(offset..offset.saturating_add(entry_size))
                    .unwrap_or(&[])
            } else {
                &full[..entry_size.min(full.len())]
            };
            if let Some(crc) = entry_crc {
                let computed = crate::archive_core::crc32(data);
                if computed != crc {
                    return Err(ArchiveError::Checksum(format!(
                        "7z: entry '{entry_name}': CRC mismatch: stored {crc:08X}, computed {computed:08X}"
                    )));
                }
            }
            write_entry_secured(output_dir, policy, &budget, safe, entry, Some(data))?;
        }
        Ok(())
    }
}

/// Decode one folder's packed stream through its coder chain.
///
/// The coders form a linear chain (7-Zip writes `[AES, LZMA2]`,
/// `[Delta, LZMA2]`-style folders whose bind pairs order the
/// pipeline): the pack stream feeds the first coder's free input, and
/// each coder's output flows into the input named by a bind pair
/// until an unbound (main) output stream is reached. Coders are
/// applied in that pipeline order, NOT in reversed list order.
pub fn decode_folder(
    folder: &Folder,
    packed: &[u8],
    password: Option<&str>,
    unpack_size: usize,
) -> Result<Vec<u8>, ArchiveError> {
    decode_folder_with_limit(folder, packed, password, unpack_size, None)
}

/// [`decode_folder`] with an output limit: every coder is given the
/// remaining allowance (LZMA2/BZip2/Deflate stop at the limit; a
/// declared coder output over the limit is rejected before decoding)
/// and the produced length is verified after each stage. Used by
/// [`SevenZipReader`] to bound solid-folder memory; also rejects a
/// declared folder size or packed payload that cannot decode under
/// the cap before any allocation.
///
/// # Errors
///
/// As [`decode_folder`], plus [`ArchiveError::Security`] when the
/// output would exceed `max_output`.
pub fn decode_folder_with_limit(
    folder: &Folder,
    packed: &[u8],
    password: Option<&str>,
    unpack_size: usize,
    max_output: Option<usize>,
) -> Result<Vec<u8>, ArchiveError> {
    if let Some(limit) = max_output {
        if unpack_size > limit {
            return Err(ArchiveError::Security(format!(
                "7z: folder declares {unpack_size} uncompressed bytes, over the {limit}-byte read limit"
            )));
        }
        if packed.len() as u64 > crate::archive_core::compressed_payload_cap(limit as u64) {
            return Err(ArchiveError::Security(format!(
                "7z: packed stream ({} bytes) exceeds the {limit}-byte read limit",
                packed.len()
            )));
        }
    }
    // Global in-stream index owned by coder i.
    let mut in_base: Vec<u64> = Vec::with_capacity(folder.coders.len());
    let mut out_base: Vec<u64> = Vec::with_capacity(folder.coders.len());
    let mut ins = 0u64;
    let mut outs = 0u64;
    for c in &folder.coders {
        in_base.push(ins);
        out_base.push(outs);
        ins += c.num_in_streams;
        outs += c.num_out_streams;
    }

    let mut data = packed.to_vec();
    let Some(&start_in) = folder.pack_stream_indices.first() else {
        return Err(ArchiveError::InvalidArchive(
            "7z: folder without a pack stream".into(),
        ));
    };
    let mut current_in = start_in;
    // The pack stream must feed an input that no bind pair claims;
    // from there on, bound inputs are reached by following edges.
    if folder.bind_pairs.iter().any(|&(bin, _)| bin == current_in) {
        return Err(ArchiveError::UnsupportedFeature {
            reason: "7z: branching coder chains are not supported".into(),
        });
    }
    loop {
        // The coder whose in-stream range covers current_in.
        let coder_idx = folder
            .coders
            .iter()
            .enumerate()
            .find(|(i, _)| {
                let base = in_base[*i];
                current_in >= base && current_in < base + folder.coders[*i].num_in_streams
            })
            .map(|(i, _)| i)
            .ok_or_else(|| ArchiveError::InvalidArchive("7z: bad pack stream index".into()))?;
        let coder = &folder.coders[coder_idx];
        let _ = current_in - in_base[coder_idx]; // single free input per chain coder
        let out = out_base[coder_idx]; // single out stream per coder in a chain
        let expected = folder
            .unpack_sizes
            .get(out as usize)
            .copied()
            .unwrap_or(unpack_size as u64);
        if let Some(cap) = max_output {
            if expected > cap as u64 {
                return Err(ArchiveError::Security(format!(
                    "7z: folder coder output declares {expected} bytes, over the {cap}-byte solid-folder limit"
                )));
            }
        }
        let expected_usize = usize::try_from(expected).map_err(|_| {
            ArchiveError::InvalidArchive("7z: coder unpack size out of range".into())
        })?;
        data = decode_coder(coder, data, password, expected_usize, max_output)
            .map_err(|e| folder_coder_error(e, max_output.is_some()))?;
        if let Some(cap) = max_output {
            if data.len() > cap {
                return Err(ArchiveError::Security(format!(
                    "7z: folder output {} bytes, over the {cap}-byte solid-folder limit",
                    data.len()
                )));
            }
        }
        match folder.bind_pairs.iter().find(|&&(_, bout)| bout == out) {
            Some(&(next_in, _)) => current_in = next_in,
            None => return Ok(data),
        }
    }
}

/// A codec error naming an output "limit" under a bounded decode is a
/// policy breach, not corruption.
fn folder_coder_error(err: ArchiveError, limited: bool) -> ArchiveError {
    if limited {
        if let ArchiveError::InvalidArchive(message) = &err {
            if message.to_ascii_lowercase().contains("limit") {
                return ArchiveError::Security(format!("7z: {message}"));
            }
        }
    }
    err
}

fn decode_coder(
    coder: &crate::sevenzip::CoderInfo,
    data: Vec<u8>,
    password: Option<&str>,
    unpack_size: usize,
    max_output: Option<usize>,
) -> Result<Vec<u8>, ArchiveError> {
    if let Some(limit) = max_output {
        if unpack_size > limit {
            return Err(ArchiveError::Security(format!(
                "7z: coder declares {unpack_size} uncompressed bytes, over the {limit}-byte read limit"
            )));
        }
    }
    match coder.method_id {
        method::COPY => {
            if let Some(limit) = max_output {
                if data.len() > limit {
                    return Err(ArchiveError::Security(format!(
                        "7z: stored stream ({} bytes) exceeds the {limit}-byte read limit",
                        data.len()
                    )));
                }
            }
            Ok(data)
        }
        method::LZMA2 => {
            let dict_size = match coder.properties.first().copied() {
                Some(prop) => {
                    crate::lzma::lzma2::lzma2_dict_size_from_prop(prop).ok_or_else(|| {
                        ArchiveError::InvalidArchive(format!(
                            "7z LZMA2: invalid dictionary property byte {prop}"
                        ))
                    })?
                }
                None => 1 << 24,
            };
            let out = match max_output {
                Some(limit) => {
                    crate::lzma::lzma2::decode_lzma2_stream_with_limit(&data, dict_size, limit)
                        .map(|(out, _consumed)| out)
                }
                None => crate::lzma::lzma2::decode_lzma2_stream_with_dict(&data, dict_size)
                    .map(|(out, _consumed)| out),
            }
            .map_err(|e| ArchiveError::InvalidArchive(format!("7z LZMA2: {e}")))?;
            Ok(out)
        }
        method::LZMA => {
            let (lc, lp, pb, dict_size) = lzma_props(&coder.properties)?;
            let mut decoder = crate::lzma::decoder::lzma1::Lzma1Decoder::new(lc, lp, pb, dict_size);
            // 7z LZMA streams carry no EOPM; the size is exact.
            let out = match max_output {
                Some(limit) => {
                    decoder.decode_with_limit(&data, Some(unpack_size as u64), false, limit as u64)
                }
                None => decoder.decode(&data, Some(unpack_size as u64), false),
            }
            .map_err(|e| ArchiveError::InvalidArchive(format!("7z LZMA: {e}")))?;
            Ok(out)
        }
        method::BZIP2 => match max_output {
            Some(limit) => crate::bzip2::decompress_framed_with_limit(&data, limit)
                .map_err(|e| ArchiveError::InvalidArchive(format!("7z BZip2: {e}"))),
            None => crate::bzip2::decompress_framed(&data)
                .map_err(|e| ArchiveError::InvalidArchive(format!("7z BZip2: {e}"))),
        },
        method::PPMD => {
            // 7z PPMd coder properties: order (1 byte) + memSize (u32 LE).
            let props = &coder.properties;
            if props.len() < 5 {
                return Err(ArchiveError::InvalidArchive(
                    "7z PPMd: coder properties must be 5 bytes".into(),
                ));
            }
            let order = u32::from(props[0]);
            let mem = u32::from_le_bytes([props[1], props[2], props[3], props[4]]);
            if let Some(limit) = max_output {
                if mem > MAX_BOUNDED_PPMD_ARENA || mem as usize > limit {
                    return Err(ArchiveError::Security(format!(
                        "7z PPMd: model arena {mem} bytes exceeds the bounded-read limit"
                    )));
                }
            }
            let mut model = crate::ppmd::ppmd7::Ppmd7::new(order, mem).ok_or_else(|| {
                ArchiveError::InvalidArchive(format!(
                    "7z PPMd: invalid order {order} or memory size {mem}"
                ))
            })?;
            let mut rc = crate::ppmd::ppmd7::Ppmd7zRangeDec::new(&data);
            if !rc.init() {
                return Err(ArchiveError::InvalidArchive(
                    "7z PPMd: bad range-coder header".into(),
                ));
            }
            model
                .decode(&mut rc, unpack_size)
                .map_err(|e| ArchiveError::InvalidArchive(format!("7z PPMd: {e}")))
        }
        method::DEFLATE => {
            // The hint only sizes the first allocation; inflate's
            // expansion cap is unreachable by valid streams, so no
            // growing-hint ladder (it also broke 32-bit compiles:
            // `1usize << 32` overflows on arm).
            let hint = (data.len() * 6).max(64);
            match max_output {
                Some(limit) => crate::libdeflate::inflate::inflate_with_limit(&data, hint, limit)
                    .map_err(|e| ArchiveError::InvalidArchive(format!("7z Deflate: {e}"))),
                None => crate::libdeflate::inflate::inflate(&data, hint)
                    .map_err(|e| ArchiveError::InvalidArchive(format!("7z Deflate: {e}"))),
            }
        }
        method::DELTA => {
            let distance = coder.properties.first().copied().unwrap_or(0) as usize + 1;
            Ok(crate::filters::Filter::decode(
                &crate::filters::DeltaFilter::new(distance),
                &data,
            ))
        }
        method::BCJ_X86 => Ok(crate::filters::Filter::decode(
            &crate::filters::BcjX86Filter,
            &data,
        )),
        method::BCJ_ARMT => Ok(crate::filters::Filter::decode(
            &crate::filters::BcjArmThumbFilter,
            &data,
        )),
        method::ARM64 => Ok(crate::filters::Filter::decode(
            &crate::filters::BcjArm64Filter,
            &data,
        )),
        method::BCJ_ARM => Ok(crate::filters::Filter::decode(
            &crate::filters::BcjArmFilter,
            &data,
        )),
        method::BCJ_PPC => Ok(crate::filters::Filter::decode(
            &crate::filters::BcjPowerPcFilter,
            &data,
        )),
        method::BCJ_IA64 => Ok(crate::filters::Filter::decode(
            &crate::filters::BcjIa64Filter,
            &data,
        )),
        method::BCJ_SPARC => Ok(crate::filters::Filter::decode(
            &crate::filters::BcjSparcFilter,
            &data,
        )),
        method::AES => {
            let password = password.ok_or_else(|| {
                ArchiveError::Security("7z: archive is AES-encrypted; supply a password".into())
            })?;
            if let Some(limit) = max_output {
                if data.len() as u64 > crate::archive_core::compressed_payload_cap(limit as u64) {
                    return Err(ArchiveError::Security(format!(
                        "7z: encrypted stream ({} bytes) exceeds the {limit}-byte read limit",
                        data.len()
                    )));
                }
            }
            decode_aes_stream(&data, &coder.properties, password)
        }
        method::BCJ2 => Err(ArchiveError::UnsupportedFeature {
            reason: "7z: BCJ2 multi-stream folders are not supported".into(),
        }),
        other => Err(ArchiveError::UnsupportedFeature {
            reason: format!("7z: method {} not supported", method::name(other)),
        }),
    }
}

/// LZMA coder properties: [lc/lp/pb byte][dict u32 LE].
fn lzma_props(props: &[u8]) -> Result<(u32, u32, u32, u32), ArchiveError> {
    let (&b, rest) = props
        .split_first()
        .ok_or_else(|| ArchiveError::InvalidArchive("7z: LZMA coder without properties".into()))?;
    let dict = u32::from_le_bytes(
        rest.get(..4)
            .ok_or_else(|| ArchiveError::InvalidArchive("7z: LZMA properties truncated".into()))?
            .try_into()
            .expect("4"),
    );
    let lc = u32::from(b % 9);
    let rem = b / 9;
    let lp = u32::from(rem % 5);
    let pb = u32::from(rem / 5);
    if lc + lp > 8 {
        return Err(ArchiveError::InvalidArchive(format!(
            "7z: invalid LZMA properties lc={lc} lp={lp} (lc+lp > 8)"
        )));
    }
    Ok((lc, lp, pb, dict))
}

/// Output cap for the encoded 7z header: the structural constant,
/// tightened by the extraction policy's stream-output limit when given.
fn raw_header_limit(packed_len: u64, policy: Option<&SecurityPolicy>) -> usize {
    let mut cap = MAX_ENCODED_HEADER_BYTES;
    if let Some(policy) = policy {
        if let Some(limit) = policy.stream_output_limit(packed_len) {
            cap = cap.min(usize::try_from(limit).unwrap_or(usize::MAX));
        }
    }
    cap
}

/// AES-encrypted stream: coder properties per 7zAes.cpp
/// `SetDecoderProperties2` —
///
/// ```text
/// b0 = cycles | (salt present ? 0x80 : 0) | (iv present ? 0x40 : 0)
/// b1 = (salt_len - 1) << 4 | (iv_len - 1)      [only when set flags]
/// salt bytes, iv bytes (zero-padded to 16)
/// ```
///
/// The whole packed stream is AES-256-CBC ciphertext (the encoder
/// pads to a block; trailing pad bytes are ignored — later coders
/// stop at their declared unpack sizes).
fn decode_aes_stream(packed: &[u8], props: &[u8], password: &str) -> Result<Vec<u8>, ArchiveError> {
    let (&b0, rest) = props
        .split_first()
        .ok_or_else(|| ArchiveError::InvalidArchive("7z: AES coder without properties".into()))?;
    let cycles = b0 & 0x3F;
    if cycles > 24 && cycles != 0x3F {
        return Err(ArchiveError::UnsupportedFeature {
            reason: format!("7z: AES cycles power {cycles} exceeds the supported 24"),
        });
    }
    let mut salt: &[u8] = &[];
    let mut iv = [0u8; 16];
    if b0 & 0xC0 != 0 {
        let (&b1, body) = rest
            .split_first()
            .ok_or_else(|| ArchiveError::InvalidArchive("7z: AES properties truncated".into()))?;
        let salt_len = (usize::from(b0 >> 7 & 1) + usize::from(b1 >> 4)).min(16);
        let iv_len = (usize::from(b0 >> 6 & 1) + usize::from(b1 & 0x0F)).min(16);
        if body.len() != salt_len + iv_len {
            return Err(ArchiveError::InvalidArchive(
                "7z: AES salt/IV sizes do not match the property length".into(),
            ));
        }
        salt = &body[..salt_len];
        iv[..iv_len].copy_from_slice(&body[salt_len..]);
    }
    if packed.len() % 16 != 0 {
        return Err(ArchiveError::InvalidArchive(
            "7z: AES stream is not block aligned".into(),
        ));
    }
    let key = crate::sevenzip::aes256_kdf(password, salt, cycles);
    let mut buf = packed.to_vec();
    crate::crypto::AesCbc256Decrypt::new(&key, &iv).decrypt(&mut buf);
    Ok(buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_non_7z() {
        assert!(SevenZipReader::from_bytes(b"not a seven zip file at all").is_err());
    }

    #[test]
    fn rejects_bad_signature() {
        let mut buf = vec![0u8; 64];
        buf[0..6].copy_from_slice(b"7z\xBC\xAF\x27\x1D");
        assert!(SevenZipReader::from_bytes(&buf).is_err());
    }
}
