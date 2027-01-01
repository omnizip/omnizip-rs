//! CAB parser and extractor, matching the Ruby Omnizip::Formats parser exactly.
//!
//! Header layout note: the Ruby CFHeader record is 36 bytes — a 4-byte
//! `MSCF` signature followed by `reserved1` (4), `cabinet_size` (4),
//! `reserved2` (4), `files_offset` (4), `reserved3` (4), versions (2),
//! counts/flags/set/id (8). The semantic fields (files_offset, folder
//! and file counts, flags) sit at the same byte positions as the MS
//! cabinet spec's, so both real cabinets and Ruby-writer cabinets parse.
//! The spec's 8-byte signature prefix and `numFiles` u32 are never read.

use crate::cab::structures::{self, CompressionMethod, File, Folder};
use crate::format_support::error::{Error, Result};

/// A parsed cabinet: header fields, folders, and file records.
#[derive(Debug, Clone)]
pub struct Cabinet {
    /// `cbCabinet`: total size of this cabinet in bytes.
    pub cabinet_size: u32,
    /// `setID`: identifier shared across a multi-cabinet set.
    pub set_id: u16,
    /// `cabinetIndex`: index within the set.
    pub cabinet_index: u16,
    /// `CFHEADER.flags` (reserve-present, prev/next cabinet bits).
    pub flags: u16,
    /// Header reserve bytes skipped after the reserve block sizes.
    pub header_resv: u16,
    /// Bytes reserved per CFFOLDER record.
    pub folder_resv: u16,
    /// Extra bytes between each CFDATA size field and its payload
    /// (header-level `dataReserve`).
    pub data_resv: u16,
    /// Previous cabinet name (`PREV_CABINET` flag).
    pub prev_name: Option<String>,
    /// Previous cabinet info string.
    pub prev_info: Option<String>,
    /// Next cabinet name (`NEXT_CABINET` flag).
    pub next_name: Option<String>,
    /// Next cabinet info string.
    pub next_info: Option<String>,
    /// Folder records in declaration order.
    pub folders: Vec<Folder>,
    /// File records in declaration order.
    pub files: Vec<File>,
    /// Raw bytes of the cabinet (all parsing and extraction read from here).
    pub data: Vec<u8>,
}

impl Cabinet {
    /// Parse a cabinet from its bytes.
    pub fn parse(data: Vec<u8>) -> Result<Self> {
        Self::parse_inner(data, false)
    }

    /// Parse a cabinet in salvage mode: file records with bad names or
    /// folder indices are skipped instead of failing the parse (Ruby
    /// `parse_handle(..., salvage: true)`). A cabinet with no valid files
    /// left is still an error.
    pub fn parse_salvage(data: Vec<u8>) -> Result<Self> {
        Self::parse_inner(data, true)
    }

    fn parse_inner(data: Vec<u8>, salvage: bool) -> Result<Self> {
        if data.len() < structures::CFHEADER_SIZE {
            return Err(Error::UnexpectedEof { what: "CFHEADER" });
        }
        if data[0..4] != structures::SIGNATURE {
            return Err(Error::InvalidSignature {
                expected: "MSCF".to_string(),
                got: data
                    .get(..4)
                    .map(|b| format!("{b:02X?}"))
                    .unwrap_or_default(),
            });
        }

        let u16le = |off: usize| -> Result<u16> {
            data.get(off..off + 2)
                .map(|b| u16::from_le_bytes(b.try_into().expect("2 bytes")))
                .ok_or(Error::UnexpectedEof {
                    what: "CFHEADER field",
                })
        };
        let u32le = |off: usize| -> Result<u32> {
            data.get(off..off + 4)
                .map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")))
                .ok_or(Error::UnexpectedEof {
                    what: "CFHEADER field",
                })
        };

        let cabinet_size = u32le(8)?;
        let folders_count = u16le(26)? as usize;
        let files_count = u16le(28)? as usize;
        let header_flags = u16le(30)?;
        let set_id = u16le(32)?;
        let cabinet_index = u16le(34)?;

        // Ruby validate_header.
        if folders_count == 0 {
            return Err(Error::InvalidField {
                field: "CFHEADER folder count",
                value: 0,
            });
        }
        if files_count == 0 {
            return Err(Error::InvalidField {
                field: "CFHEADER file count",
                value: 0,
            });
        }

        let mut offset = structures::CFHEADER_SIZE;
        let mut header_resv: u16 = 0;
        let mut folder_resv: u16 = 0;
        let mut data_resv: u16 = 0;
        if header_flags & structures::flags::RESERVE_PRESENT != 0 {
            if offset + 4 > data.len() {
                return Err(Error::UnexpectedEof {
                    what: "CFHEADER reserve block",
                });
            }
            header_resv = u16le(offset)?;
            // Ruby reads the folder/data reserves as single bytes (the
            // spec's u16 data-reserve is truncated to one byte there).
            folder_resv = u16::from(data[offset + 2]);
            data_resv = u16::from(data[offset + 3]);
            offset += 4 + usize::from(header_resv);
        }

        // Linked-cabinet names, when the flags say they are present: the
        // first string of each pair must be non-empty.
        let mut prev_name = None;
        let mut prev_info = None;
        let mut next_name = None;
        let mut next_info = None;
        if header_flags & structures::flags::PREV_CABINET != 0 {
            prev_name = Some(Self::read_string(&data, &mut offset, false)?);
            prev_info = Some(Self::read_string(&data, &mut offset, true)?);
        }
        if header_flags & structures::flags::NEXT_CABINET != 0 {
            next_name = Some(Self::read_string(&data, &mut offset, false)?);
            next_info = Some(Self::read_string(&data, &mut offset, true)?);
        }

        // Folder records: CFFOLDER (8 bytes) + per-folder reserve bytes.
        let mut folders = Vec::with_capacity(folders_count);
        let mut folder_record = offset;
        for _ in 0..folders_count {
            if folder_record + structures::CFFOLDER_SIZE > data.len() {
                return Err(Error::UnexpectedEof {
                    what: "CFFOLDER record",
                });
            }
            let data_start = u32le(folder_record)?;
            let data_blocks = u16le(folder_record + 4)?;
            let type_compress = u16le(folder_record + 6)?;
            folders.push(Folder {
                data_start,
                data_blocks,
                type_compress,
                method: CompressionMethod::from_type_compress(type_compress),
                level: CompressionMethod::level_from_type_compress(type_compress),
            });
            folder_record += structures::CFFOLDER_SIZE + usize::from(folder_resv);
        }

        // File records follow the folder records (the header's
        // files_offset field is informational and is not consulted,
        // mirroring the Ruby parser).
        let mut files = Vec::with_capacity(files_count);
        let mut file_record = folder_record;
        for _ in 0..files_count {
            if file_record + structures::CFFILE_SIZE > data.len() {
                if salvage {
                    break;
                }
                return Err(Error::UnexpectedEof {
                    what: "CFFILE record",
                });
            }
            let size = u32le(file_record)?;
            let folder_offset = u32le(file_record + 4)?;
            let folder_index = u16le(file_record + 8)?;
            let date = u16le(file_record + 10)?;
            let time = u16le(file_record + 12)?;
            let attributes = u16le(file_record + 14)?;

            let name_start = file_record + structures::CFFILE_SIZE;
            let Some(name_len) = data[name_start..].iter().position(|&b| b == 0) else {
                if salvage {
                    break;
                }
                return Err(Error::UnexpectedEof {
                    what: "CFFILE name",
                });
            };
            // The Ruby parser rejects zero-length names at parse time
            // ("Cannot read string"); a violation fixture exercises it.
            if name_len == 0 {
                if salvage {
                    file_record = name_start + 1;
                    continue;
                }
                return Err(Error::InvalidField {
                    field: "CFFILE name length",
                    value: 0,
                });
            }
            let name =
                String::from_utf8_lossy(&data[name_start..name_start + name_len]).into_owned();
            let next_record = name_start + name_len + 1;
            let folder = match Self::resolve_folder_index(folder_index, folders.len()) {
                Ok(folder) => folder,
                Err(error) => {
                    if salvage {
                        file_record = next_record;
                        continue;
                    }
                    return Err(error);
                }
            };
            files.push(File {
                size,
                folder_offset,
                folder_index,
                folder,
                date,
                time,
                attributes,
                name,
            });
            file_record = next_record;
        }

        if salvage && files.is_empty() {
            return Err(Error::Parse("No valid files found in cabinet".to_string()));
        }

        Ok(Self {
            cabinet_size,
            set_id,
            cabinet_index,
            flags: header_flags,
            header_resv,
            folder_resv,
            data_resv,
            prev_name,
            prev_info,
            next_name,
            next_info,
            folders,
            files,
            data,
        })
    }

    /// Whether the header links a previous cabinet.
    #[must_use]
    pub fn has_prev_cabinet(&self) -> bool {
        self.flags & structures::flags::PREV_CABINET != 0
    }

    /// Whether the header links a next cabinet.
    #[must_use]
    pub fn has_next_cabinet(&self) -> bool {
        self.flags & structures::flags::NEXT_CABINET != 0
    }

    /// Whether the header declares reserve areas.
    #[must_use]
    pub fn has_reserve(&self) -> bool {
        self.flags & structures::flags::RESERVE_PRESENT != 0
    }

    /// Ruby `link_file_to_folder`: continuation markers resolve to the
    /// first (`0xFFFD`) or last (`0xFFFE`/`0xFFFF`) folder; anything
    /// else must be a real folder index.
    fn resolve_folder_index(index: u16, folder_count: usize) -> Result<u16> {
        const CONTINUED_FROM_PREV: u16 = 0xFFFD;
        const CONTINUED_TO_NEXT: u16 = 0xFFFE;
        const CONTINUED_PREV_AND_NEXT: u16 = 0xFFFF;
        match index {
            CONTINUED_FROM_PREV => Ok(0),
            CONTINUED_TO_NEXT | CONTINUED_PREV_AND_NEXT => Ok((folder_count - 1) as u16),
            _ if usize::from(index) < folder_count => Ok(index),
            _ => Err(Error::InvalidField {
                field: "CFFILE folder_index",
                value: u32::from(index),
            }),
        }
    }

    fn u16le_at(data: &[u8], off: usize) -> Result<u16> {
        data.get(off..off + 2)
            .map(|b| u16::from_le_bytes(b.try_into().expect("2 bytes")))
            .ok_or(Error::UnexpectedEof {
                what: "CFDATA field",
            })
    }

    /// Split a folder into its raw CFDATA payloads (framing only).
    ///
    /// CFDATA: 4-byte checksum, 1 reserved byte, u16 compressed size,
    /// optional data-reserve bytes, payload.
    pub fn folder_blocks(&self, folder_index: usize) -> Result<Vec<Vec<u8>>> {
        let folder = self.folders.get(folder_index).ok_or(Error::OutOfRange {
            kind: "folder",
            index: folder_index,
            count: self.folders.len(),
        })?;

        let mut offset = folder.data_start as usize;
        let mut blocks = Vec::with_capacity(folder.data_blocks as usize);
        for _ in 0..folder.data_blocks {
            if offset + structures::CFDATA_SIZE > self.data.len() {
                return Err(Error::UnexpectedEof {
                    what: "CFDATA header",
                });
            }
            let compressed_size = Self::u16le_at(&self.data, offset + 4)?;
            let payload_start = offset + structures::CFDATA_SIZE + usize::from(self.data_resv);
            let payload = self
                .data
                .get(payload_start..payload_start + usize::from(compressed_size))
                .ok_or(Error::UnexpectedEof {
                    what: "CFDATA payload",
                })?
                .to_vec();
            blocks.push(payload);
            offset = payload_start + usize::from(compressed_size);
        }
        Ok(blocks)
    }

    /// Output length a folder decoder is asked to produce: the highest
    /// declared `folder_offset + size` among its files (saturating).
    pub fn folder_output_length(&self, folder_index: usize) -> Result<u64> {
        let folder = self.folders.get(folder_index).ok_or(Error::OutOfRange {
            kind: "folder",
            index: folder_index,
            count: self.folders.len(),
        })?;
        let _ = folder;
        Ok(self
            .files
            .iter()
            .filter(|f| usize::from(f.folder_index) == folder_index)
            .map(|f| u64::from(f.folder_offset).saturating_add(u64::from(f.size)))
            .max()
            .unwrap_or(0))
    }

    /// Decompress and return the full folder stream (all data blocks
    /// concatenated).
    pub fn folder_stream(&self, folder_index: usize) -> Result<Vec<u8>> {
        self.folder_stream_inner(folder_index, false, None)
    }

    /// Decode a folder stream in salvage mode: the LZX decoder tolerates
    /// truncated or corrupt streams and returns what it could decode.
    pub fn folder_stream_salvage(&self, folder_index: usize) -> Result<Vec<u8>> {
        self.folder_stream_inner(folder_index, true, None)
    }

    /// [`Self::folder_stream`] with a hard output cap. The folder's
    /// declared output length and the decoder output are both checked
    /// against `max_output` before/while allocating.
    ///
    /// # Errors
    ///
    /// As [`Self::folder_stream`], plus an error when the declared
    /// folder length exceeds `max_output`.
    pub fn folder_stream_with_limit(
        &self,
        folder_index: usize,
        max_output: u64,
    ) -> Result<Vec<u8>> {
        self.folder_stream_inner(folder_index, false, Some(max_output))
    }

    fn folder_stream_inner(
        &self,
        folder_index: usize,
        salvage: bool,
        max_output: Option<u64>,
    ) -> Result<Vec<u8>> {
        let folder = self.folders.get(folder_index).ok_or(Error::OutOfRange {
            kind: "folder",
            index: folder_index,
            count: self.folders.len(),
        })?;

        let payloads = self.folder_blocks(folder_index)?;
        let window_bits = u32::from((folder.type_compress >> 8) & 0x1F);
        let output_length = self
            .files
            .iter()
            .filter(|f| usize::from(f.folder_index) == folder_index)
            .map(|f| u64::from(f.folder_offset).saturating_add(u64::from(f.size)))
            .max()
            .unwrap_or(0);
        let output_length = usize::try_from(output_length).map_err(|_| Error::InvalidField {
            field: "CAB folder output length",
            value: u32::MAX,
        })?;
        if let Some(limit) = max_output {
            if output_length as u64 > limit {
                return Err(Error::Parse(format!(
                    "cab folder {folder_index} declares {output_length} bytes, over the {limit}-byte read limit"
                )));
            }
        }
        match folder.method {
            CompressionMethod::None => {
                let mut out = Vec::new();
                for payload in payloads {
                    if let Some(limit) = max_output {
                        if (out.len() as u64).saturating_add(payload.len() as u64) > limit {
                            return Err(Error::Parse(format!(
                                "cab folder {folder_index} exceeds the {limit}-byte read limit"
                            )));
                        }
                    }
                    out.extend_from_slice(&payload);
                }
                Ok(out)
            }
            CompressionMethod::MsZip => {
                let refs: Vec<&[u8]> = payloads.iter().map(|p| p.as_slice()).collect();
                let cap = max_output
                    .map(|l| usize::try_from(l).unwrap_or(usize::MAX).min(output_length))
                    .unwrap_or(output_length);
                super::mszip::decode_folder_limited(&refs, cap)
            }
            CompressionMethod::Lzx => {
                let concatenated = payloads.concat();
                let mut decoder = super::lzx::LzxDecoder::new(
                    &concatenated,
                    window_bits,
                    0,
                    output_length,
                    salvage,
                )?;
                decoder.decode_folder()
            }
            CompressionMethod::Quantum => {
                let concatenated = payloads.concat();
                let mut decoder = super::quantum::QuantumDecoder::new(&concatenated, window_bits)?;
                decoder.decode_folder(output_length)
            }
            CompressionMethod::Unknown(code) => Err(Error::UnsupportedMethod {
                method: "unknown",
                code,
            }),
        }
    }

    /// Read a NUL-terminated string at `offset`, advancing past the NUL.
    /// With `permit_empty` false, a zero-length string is an error.
    fn read_string(data: &[u8], offset: &mut usize, permit_empty: bool) -> Result<String> {
        let rest = data.get(*offset..).ok_or(Error::UnexpectedEof {
            what: "cabinet string",
        })?;
        let len = rest
            .iter()
            .position(|&b| b == 0)
            .ok_or(Error::UnexpectedEof {
                what: "cabinet string terminator",
            })?;
        if len == 0 && !permit_empty {
            return Err(Error::InvalidField {
                field: "empty cabinet string",
                value: 0,
            });
        }
        let s = String::from_utf8_lossy(&rest[..len]).into_owned();
        *offset += len + 1;
        Ok(s)
    }

    /// Extract every file, decoding each folder exactly once.
    ///
    /// Files come back in record order as `(record index, bytes)`.
    /// [`Self::extract_file`] re-decodes the file's whole folder on
    /// every call, so bulk callers (MSI extraction) use this walk:
    /// folders outer, files inner, one decoded stream resident at a
    /// time — linear instead of quadratic on multi-file folders.
    pub fn extract_all(&self) -> Result<Vec<(usize, Vec<u8>)>> {
        let mut out: Vec<Option<Vec<u8>>> = vec![None; self.files.len()];
        for (folder_index, _folder) in self.folders.iter().enumerate() {
            let indices: Vec<usize> = self
                .files
                .iter()
                .enumerate()
                .filter(|(_, f)| usize::from(f.folder) == folder_index)
                .map(|(i, _)| i)
                .collect();
            if indices.is_empty() {
                continue;
            }
            let stream = self.folder_stream(folder_index)?;
            for i in indices {
                let file = &self.files[i];
                let start = file.folder_offset as usize;
                let end = start
                    .checked_add(file.size as usize)
                    .ok_or(Error::InvalidField {
                        field: "folder_offset + size",
                        value: file.size,
                    })?;
                let bytes = stream
                    .get(start..end)
                    .ok_or(Error::OutOfRange {
                        kind: "folder stream range",
                        index: end,
                        count: stream.len(),
                    })?
                    .to_vec();
                out[i] = Some(bytes);
            }
        }
        out.into_iter()
            .enumerate()
            .map(|(i, bytes)| {
                bytes.map(|b| (i, b)).ok_or(Error::OutOfRange {
                    kind: "file",
                    index: i,
                    count: self.files.len(),
                })
            })
            .collect()
    }

    /// Extract one file by record index: slice the folder stream.
    pub fn extract_file(&self, index: usize) -> Result<Vec<u8>> {
        self.extract_file_inner(index, None)
    }

    /// [`Self::extract_file`] with a hard cap on the decoded folder
    /// stream (and therefore on the returned file).
    pub fn extract_file_with_limit(&self, index: usize, max_output: u64) -> Result<Vec<u8>> {
        self.extract_file_inner(index, Some(max_output))
    }

    fn extract_file_inner(&self, index: usize, max_output: Option<u64>) -> Result<Vec<u8>> {
        let file = self.files.get(index).ok_or(Error::OutOfRange {
            kind: "file",
            index,
            count: self.files.len(),
        })?;
        let stream = match max_output {
            Some(limit) => self.folder_stream_with_limit(file.folder as usize, limit)?,
            None => self.folder_stream(file.folder as usize)?,
        };
        let start = file.folder_offset as usize;
        let end = start
            .checked_add(file.size as usize)
            .ok_or(Error::InvalidField {
                field: "folder_offset + size",
                value: file.size,
            })?;
        stream
            .get(start..end)
            .map(<[u8]>::to_vec)
            .ok_or(Error::UnexpectedEof {
                what: "file data inside folder stream",
            })
    }

    /// [`Self::extract_all`] with a hard cap on each decoded folder
    /// stream (`None` keeps the legacy unbounded behavior).
    pub fn extract_all_with_limit(&self, max_output: Option<u64>) -> Result<Vec<(usize, Vec<u8>)>> {
        let mut out: Vec<Option<Vec<u8>>> = vec![None; self.files.len()];
        for (folder_index, _folder) in self.folders.iter().enumerate() {
            let indices: Vec<usize> = self
                .files
                .iter()
                .enumerate()
                .filter(|(_, f)| usize::from(f.folder) == folder_index)
                .map(|(i, _)| i)
                .collect();
            if indices.is_empty() {
                continue;
            }
            let stream = match max_output {
                Some(limit) => self.folder_stream_with_limit(folder_index, limit)?,
                None => self.folder_stream(folder_index)?,
            };
            for i in indices {
                let file = &self.files[i];
                let start = file.folder_offset as usize;
                let end = start
                    .checked_add(file.size as usize)
                    .ok_or(Error::InvalidField {
                        field: "folder_offset + size",
                        value: file.size,
                    })?;
                let bytes = stream
                    .get(start..end)
                    .ok_or(Error::OutOfRange {
                        kind: "folder stream range",
                        index: end,
                        count: stream.len(),
                    })?
                    .to_vec();
                out[i] = Some(bytes);
            }
        }
        out.into_iter()
            .enumerate()
            .map(|(i, bytes)| {
                bytes.map(|b| (i, b)).ok_or(Error::OutOfRange {
                    kind: "file",
                    index: i,
                    count: self.files.len(),
                })
            })
            .collect()
    }

    /// Extract one file using salvage-mode folder decoding.
    pub fn extract_file_salvage(&self, index: usize) -> Result<Vec<u8>> {
        let file = self.files.get(index).ok_or(Error::OutOfRange {
            kind: "file",
            index,
            count: self.files.len(),
        })?;
        let stream = self.folder_stream_salvage(file.folder as usize)?;
        let start = file.folder_offset as usize;
        let end = start
            .checked_add(file.size as usize)
            .ok_or(Error::InvalidField {
                field: "folder_offset + size",
                value: file.size,
            })?;
        stream
            .get(start..end)
            .map(<[u8]>::to_vec)
            .ok_or(Error::UnexpectedEof {
                what: "file data inside folder stream",
            })
    }

    /// Extract every file independently, keeping failures per file instead
    /// of aborting the whole cabinet (Ruby `extract_all(..., salvage: true)`).
    pub fn extract_all_salvage(&self) -> Vec<(usize, Result<Vec<u8>>)> {
        let mut out: Vec<Option<Result<Vec<u8>>>> = (0..self.files.len()).map(|_| None).collect();
        for (folder_index, _folder) in self.folders.iter().enumerate() {
            let indices: Vec<usize> = self
                .files
                .iter()
                .enumerate()
                .filter(|(_, f)| usize::from(f.folder) == folder_index)
                .map(|(i, _)| i)
                .collect();
            if indices.is_empty() {
                continue;
            }
            match self.folder_stream_salvage(folder_index) {
                Ok(stream) => {
                    for i in indices {
                        let file = &self.files[i];
                        let start = file.folder_offset as usize;
                        let end = start.checked_add(file.size as usize);
                        let result = end
                            .and_then(|e| stream.get(start..e).map(<[u8]>::to_vec))
                            .ok_or(Error::UnexpectedEof {
                                what: "file data inside folder stream",
                            });
                        out[i] = Some(result);
                    }
                }
                Err(error) => {
                    let message = error.to_string();
                    for i in indices {
                        out[i] = Some(Err(Error::Parse(format!(
                            "folder {folder_index}: {message}"
                        ))));
                    }
                }
            }
        }
        out.into_iter()
            .enumerate()
            .map(|(i, result)| {
                (
                    i,
                    result.unwrap_or(Err(Error::UnexpectedEof {
                        what: "file data inside folder stream",
                    })),
                )
            })
            .collect()
    }

    /// Verify the CFDATA checksums of every folder (checksum 0 means
    /// "not present" and is skipped, mirroring the Ruby BlockReader).
    ///
    /// # Errors
    ///
    /// Returns a parse error for the first mismatching block or a
    /// structure error when the block framing is truncated.
    pub fn verify_checksums(&self) -> Result<()> {
        for folder_index in 0..self.folders.len() {
            let folder = &self.folders[folder_index];
            let mut offset = folder.data_start as usize;
            for _ in 0..folder.data_blocks {
                let header = self.data.get(offset..offset + structures::CFDATA_SIZE);
                let Some(header) = header else {
                    return Err(Error::UnexpectedEof {
                        what: "CFDATA header",
                    });
                };
                let checksum = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
                let header_field = u32::from_le_bytes([header[4], header[5], header[6], header[7]]);
                let compressed_size = u16::from_le_bytes([header[4], header[5]]) as usize;
                let payload_start = offset + structures::CFDATA_SIZE + usize::from(self.data_resv);
                let payload = self
                    .data
                    .get(payload_start..payload_start + compressed_size)
                    .ok_or(Error::UnexpectedEof {
                        what: "CFDATA payload",
                    })?;
                if checksum != 0 {
                    let data_cksum = super::writer::cab_checksum(payload, 0);
                    let expected =
                        super::writer::cab_checksum(&header_field.to_le_bytes(), data_cksum);
                    if expected != checksum {
                        return Err(Error::Parse(format!(
                            "Block checksum mismatch in folder {folder_index}"
                        )));
                    }
                }
                offset = payload_start + compressed_size;
            }
        }
        Ok(())
    }

    /// Ruby `append`: link `next` onto the end of this cabinet.
    ///
    /// Ruby never populates the folder merge markers, so the merge is a
    /// concatenation: folders and files of `next` follow this cabinet's,
    /// with `next`'s folder data rebased into this cabinet's buffer and
    /// file folder links rebased past this cabinet's folders (Ruby links
    /// folder objects, which move-semantics gives us for free; circular
    /// and self merges cannot be expressed with owned values).
    pub fn append(self, next: Cabinet) -> Result<Self> {
        Self::merge(self, next)
    }

    /// Ruby `prepend`: link `prev` in front of this cabinet.
    pub fn prepend(self, prev: Cabinet) -> Result<Self> {
        Self::merge(prev, self)
    }

    fn merge(mut left: Cabinet, mut right: Cabinet) -> Result<Self> {
        let base = u32::try_from(left.data.len()).map_err(|_| Error::InvalidField {
            field: "merged cabinet size",
            value: left.data.len() as u32,
        })?;
        let folder_base = left.folders.len();
        for folder in &mut right.folders {
            folder.data_start = folder
                .data_start
                .checked_add(base)
                .ok_or(Error::InvalidField {
                    field: "folder data_start after merge",
                    value: folder.data_start,
                })?;
        }
        for file in &mut right.files {
            let resolved = usize::from(file.folder) + folder_base;
            file.folder = u16::try_from(resolved).map_err(|_| Error::InvalidField {
                field: "file folder link after merge",
                value: resolved as u32,
            })?;
        }
        left.data.extend_from_slice(&right.data);
        left.folders.append(&mut right.folders);
        left.files.append(&mut right.files);
        // The merged set spans from the left cabinet's predecessor to the
        // right cabinet's successor; carry the trailing link metadata over.
        if right.next_name.is_some() || right.has_next_cabinet() {
            left.next_name = right.next_name;
            left.next_info = right.next_info;
            left.flags = (left.flags & !structures::flags::NEXT_CABINET)
                | (right.flags & structures::flags::NEXT_CABINET);
        }
        Ok(left)
    }

    /// Whether this cabinet and `other` declare the same cabinet-set ID.
    #[must_use]
    pub fn is_same_set(&self, other: &Cabinet) -> bool {
        self.set_id == other.set_id
    }

    /// Ruby `search`: every embedded cabinet in `data`, in file order.
    ///
    /// Scans for `MSCF` signatures and keeps those that parse; a false
    /// signature is skipped (four bytes past it). Advance goes by the
    /// cabinet's own `cbCabinet` (never less than the signature width,
    /// which a zero-length header would otherwise loop on). The Ruby
    /// implementation's truncation/false-cabinet and InstallShield
    /// warnings are diagnostics and are not produced.
    pub fn search(data: &[u8]) -> Vec<Self> {
        const SIGNATURE: &[u8; 4] = b"MSCF";
        let mut cabinets = Vec::new();
        let mut offset = 0usize;
        while offset + SIGNATURE.len() <= data.len() {
            if &data[offset..offset + SIGNATURE.len()] == SIGNATURE {
                if let Ok(cabinet) = Self::parse(data[offset..].to_vec()) {
                    let advance = (cabinet.cabinet_size as usize).max(SIGNATURE.len());
                    cabinets.push(cabinet);
                    offset += advance;
                    continue;
                }
                offset += SIGNATURE.len();
            } else {
                offset += 1;
            }
        }
        cabinets
    }
}
