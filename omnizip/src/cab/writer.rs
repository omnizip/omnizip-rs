//! CAB writer (single folder, single cabinet), matching the Ruby
//! `Omnizip::Formats::CAB::Compressor` wire layout and block checksums.
//!
//! Files are split into 32 KiB CFDATA blocks and each block is
//! compressed independently with the selected method. "None" and
//! "MSZIP" outputs are byte-identical to the Ruby reference for the
//! same metadata and set id.

use super::structures::{self, FRAME_SIZE};
use crate::format_support::error::{Error, Result};

/// Compression method selected for written blocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriterCompression {
    None,
    MsZip,
    Lzx,
    Quantum,
}

impl WriterCompression {
    fn type_compress(self) -> u16 {
        match self {
            Self::None => 0,
            Self::MsZip => 1,
            // The upper bits carry the LZX/Quantum window bits
            // (CFFOLDER type_compress bits 8..12).
            Self::Quantum => (10 << 8) | 2,
            Self::Lzx => (15 << 8) | 3,
        }
    }
}

/// One file to place in a cabinet.
#[derive(Debug, Clone)]
pub struct WriterFile {
    pub name: String,
    pub data: Vec<u8>,
    pub attributes: u16,
    pub date: u16,
    pub time: u16,
}

/// Builder for a single-folder cabinet.
#[derive(Debug, Clone)]
pub struct CabWriter {
    files: Vec<WriterFile>,
    compression: WriterCompression,
    set_id: u16,
    cabinet_index: u16,
}

impl Default for CabWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl CabWriter {
    /// Create a writer using MSZIP compression, set id 0, index 0.
    #[must_use]
    pub fn new() -> Self {
        Self {
            files: Vec::new(),
            compression: WriterCompression::MsZip,
            set_id: 0,
            cabinet_index: 0,
        }
    }

    /// Select the compression method for written blocks.
    pub fn set_compression(&mut self, compression: WriterCompression) -> &mut Self {
        self.compression = compression;
        self
    }

    /// Set the cabinet-set id.
    pub fn set_set_id(&mut self, set_id: u16) -> &mut Self {
        self.set_id = set_id;
        self
    }

    /// Set the cabinet index within its set.
    pub fn set_cabinet_index(&mut self, cabinet_index: u16) -> &mut Self {
        self.cabinet_index = cabinet_index;
        self
    }

    /// Add a file with the archive attribute and zero DOS date/time.
    pub fn add_file(&mut self, name: impl Into<String>, data: impl Into<Vec<u8>>) -> &mut Self {
        self.files.push(WriterFile {
            name: name.into(),
            data: data.into(),
            attributes: structures::attribs::ARCHIVE,
            date: 0,
            time: 0,
        });
        self
    }

    /// Add a file with explicit DOS metadata.
    pub fn add_file_with_metadata(
        &mut self,
        name: impl Into<String>,
        data: impl Into<Vec<u8>>,
        attributes: u16,
        date: u16,
        time: u16,
    ) -> &mut Self {
        self.files.push(WriterFile {
            name: name.into(),
            data: data.into(),
            attributes,
            date,
            time,
        });
        self
    }

    /// Build the cabinet bytes.
    ///
    /// # Errors
    ///
    /// Returns a parse error when no files were added or an
    /// invalid-field error when sizes exceed the wire limits.
    pub fn build(&self) -> Result<Vec<u8>> {
        if self.files.is_empty() {
            return Err(Error::Parse("No files to compress".to_string()));
        }
        let mut offset = structures::CFHEADER_SIZE + structures::CFFOLDER_SIZE;
        let files_offset = offset;
        for file in &self.files {
            offset += structures::CFFILE_SIZE + file.name.len() + 1;
        }
        let data_offset = offset;

        let mut payloads: Vec<(u16, Vec<u8>)> = Vec::new();
        if self.compression == WriterCompression::Lzx {
            // A CAB folder is one continuous LZX stream: a single Intel
            // header on the first block, sequential uncompressed blocks
            // with odd-length padding between them.
            let chunks: Vec<&[u8]> = self
                .files
                .iter()
                .flat_map(|file| file.data.chunks(FRAME_SIZE))
                .collect();
            for (index, chunk) in chunks.iter().enumerate() {
                let block =
                    super::lzx::compress_block(chunk, index == 0, index + 1 == chunks.len());
                payloads.push((chunk.len() as u16, block));
            }
        } else {
            for file in &self.files {
                for chunk in file.data.chunks(FRAME_SIZE) {
                    let compressed = match self.compression {
                        WriterCompression::None => chunk.to_vec(),
                        WriterCompression::MsZip => super::mszip::compress(chunk),
                        WriterCompression::Quantum => super::quantum::compress(chunk, 10)?,
                        WriterCompression::Lzx => unreachable!(),
                    };
                    payloads.push((chunk.len() as u16, compressed));
                }
            }
        }
        let mut blocks: Vec<(u16, u16, Vec<u8>)> = Vec::new();
        for (uncompressed_size, compressed) in payloads {
            let compressed_size =
                u16::try_from(compressed.len()).map_err(|_| Error::InvalidField {
                    field: "CFDATA compressed size",
                    value: compressed.len() as u32,
                })?;
            blocks.push((uncompressed_size, compressed_size, compressed));
        }

        let mut cabinet_size = data_offset;
        for (_, compressed_size, _) in &blocks {
            cabinet_size += structures::CFDATA_SIZE + usize::from(*compressed_size);
        }
        let cabinet_size_u32 = u32::try_from(cabinet_size).map_err(|_| Error::InvalidField {
            field: "cabinet size",
            value: cabinet_size as u32,
        })?;
        let _ = cabinet_size_u32;

        let mut out = Vec::with_capacity(cabinet_size);
        out.extend_from_slice(&structures::SIGNATURE);
        out.extend_from_slice(&0u32.to_le_bytes()); // reserved1
        out.extend_from_slice(&(cabinet_size as u32).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // reserved2
        out.extend_from_slice(&(files_offset as u32).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // reserved3
        out.push(3); // minor version
        out.push(1); // major version
        out.extend_from_slice(&1u16.to_le_bytes()); // num folders
        let num_files = u16::try_from(self.files.len()).map_err(|_| Error::InvalidField {
            field: "CFHEADER file count",
            value: self.files.len() as u32,
        })?;
        out.extend_from_slice(&num_files.to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes()); // flags
        out.extend_from_slice(&self.set_id.to_le_bytes());
        out.extend_from_slice(&self.cabinet_index.to_le_bytes());

        let num_blocks = u16::try_from(blocks.len()).map_err(|_| Error::InvalidField {
            field: "CFFOLDER block count",
            value: blocks.len() as u32,
        })?;
        out.extend_from_slice(&(data_offset as u32).to_le_bytes());
        out.extend_from_slice(&num_blocks.to_le_bytes());
        out.extend_from_slice(&self.compression.type_compress().to_le_bytes());

        let mut folder_offset = 0u32;
        for file in &self.files {
            let size = u32::try_from(file.data.len()).map_err(|_| Error::InvalidField {
                field: "CFFILE size",
                value: file.data.len() as u32,
            })?;
            out.extend_from_slice(&size.to_le_bytes());
            out.extend_from_slice(&folder_offset.to_le_bytes());
            out.extend_from_slice(&0u16.to_le_bytes()); // folder index
            out.extend_from_slice(&file.date.to_le_bytes());
            out.extend_from_slice(&file.time.to_le_bytes());
            out.extend_from_slice(&file.attributes.to_le_bytes());
            out.extend_from_slice(file.name.as_bytes());
            out.push(0);
            folder_offset = folder_offset.checked_add(size).ok_or(Error::InvalidField {
                field: "folder offset",
                value: folder_offset,
            })?;
        }

        for (uncompressed_size, compressed_size, data) in &blocks {
            let checksum = cab_checksum(data, 0);
            let header_field = u32::from(*compressed_size) | (u32::from(*uncompressed_size) << 16);
            let header_checksum = cab_checksum(&header_field.to_le_bytes(), checksum);
            out.extend_from_slice(&header_checksum.to_le_bytes());
            out.extend_from_slice(&compressed_size.to_le_bytes());
            out.extend_from_slice(&uncompressed_size.to_le_bytes());
            out.extend_from_slice(data);
        }
        Ok(out)
    }
}

/// CAB CFDATA XOR checksum, matching the Ruby reference checksum implementation.
#[must_use]
pub fn cab_checksum(data: &[u8], initial: u32) -> u32 {
    let mut checksum = initial;
    let mut chunks = data.chunks_exact(4);
    for chunk in &mut chunks {
        checksum ^= u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
    }
    let remainder = chunks.remainder();
    if !remainder.is_empty() {
        let mut value = 0u32;
        match remainder.len() {
            3 => {
                value |= u32::from(remainder[0]) << 16;
                value |= u32::from(remainder[1]) << 8;
                value |= u32::from(remainder[2]);
            }
            2 => {
                value |= u32::from(remainder[0]) << 8;
                value |= u32::from(remainder[1]);
            }
            1 => value |= u32::from(remainder[0]),
            _ => {}
        }
        checksum ^= value;
    }
    checksum
}
