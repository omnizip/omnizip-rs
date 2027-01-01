//! Zstandard seekable format reader and writer.
//!
//! Implements the Zstandard Seekable Format, version 0.1.0
//! (`contrib/seekable_format/zstd_seekable_compression_format.md` in
//! the reference `zstd` tree). The stream is a sequence of independent
//! Zstandard frames followed by a trailing skippable frame containing a
//! seek table:
//!
//! ```text
//! Frame_0 | Frame_1 | ... | Frame_{N-1} |
//!   [Skippable_Magic (4) | Frame_Size (4) |
//!    Seek_Table_Entries (8 or 12 bytes each) |
//!    Number_Of_Frames (4) | Seek_Table_Descriptor (1) |
//!    Seekable_Magic_Number (4)]
//! ```
//!
//! Because the seek table is an ordinary Zstandard skippable frame
//! (magic `0x184D2A5E`), decoders that do not understand the seekable
//! format skip it and decode the concatenated frames as a normal
//! multi-frame Zstandard stream. Seekable-aware readers use the table
//! to jump directly to a frame and decode only the frames covering a
//! requested decompressed byte range.
//!
//! ## Format constants
//!
//! | Field | Value |
//! |---|---|
//! | Seek-table skippable magic | `0x184D2A5E` (LE bytes `5E 2A 4D 18`) |
//! | Trailing seekable magic | `0x8F92EAB1` (LE bytes `B1 EA 92 8F`) |
//! | Footer | `Number_Of_Frames` u32 LE, `Seek_Table_Descriptor` u8, magic u32 LE |
//! | Descriptor | bit 7 `Checksum_Flag`; bits 6-2 reserved (must be 0); bits 1-0 unused |
//! | Entry | `Compressed_Size` u32 LE, `Decompressed_Size` u32 LE, optional `Checksum` u32 LE |
//! | Checksum | low 32 bits of XXH64(uncompressed frame content), seed 0 |
//!
//! ## Example
//!
//! ```
//! use omnizip::zstd::seekable::{compress_seekable, decompress_seekable, SeekableOptions, SeekableReader};
//!
//! let input: Vec<u8> = (0..70_000u32).map(|i| (i % 251) as u8).collect();
//! let options = SeekableOptions { chunk_size: 16_384, ..SeekableOptions::default() };
//! let archive = compress_seekable(&input, &options).unwrap();
//! assert_eq!(decompress_seekable(&archive).unwrap(), input);
//!
//! let reader = SeekableReader::new(&archive).unwrap();
//! assert_eq!(reader.frame_count(), 5);
//! let slice = reader.decompress_range(20_000, 10_000).unwrap();
//! assert_eq!(slice, &input[20_000..30_000]);
//! ```

#![forbid(unsafe_code)]

use std::fmt;

use crate::zstd::constants::SKIPPABLE_MAGIC_BASE;
use crate::zstd::encoder::block::encode_frame_compressed;
use crate::zstd::xxhash::zstd_frame_checksum;
use crate::zstd::{ZstdDecoder, ZstdError, ZstdLevel};

/// Magic number of the trailing seek-table skippable frame
/// (`0x184D2A50 | 0x0E = 0x184D2A5E`).
pub const SEEK_TABLE_FRAME_MAGIC: u32 = SKIPPABLE_MAGIC_BASE | 0x0E;

/// Magic number that must be the last four bytes of a seekable stream
/// (`0x8F92EAB1`).
pub const SEEKABLE_MAGIC: u32 = 0x8F92_EAB1;

/// Bytes of the skippable-frame header preceding the seek table payload
/// (`Skippable_Magic_Number` + `Frame_Size`).
pub const TABLE_HEADER_SIZE: usize = 8;

/// Size of the `Seek_Table_Footer` (4-byte frame count + 1-byte
/// descriptor + 4-byte magic).
pub const FOOTER_SIZE: usize = 9;

/// Default decompressed chunk size (1 MiB) used by
/// [`SeekableOptions::default`].
pub const DEFAULT_CHUNK_SIZE: usize = 1024 * 1024;

/// Maximum number of frames accepted, matching the reference
/// implementation's `ZSTD_SEEKABLE_MAXFRAMES`.
pub const MAX_FRAMES: u32 = 0x0800_0000;

/// Maximum decompressed size of one frame accepted by the reference
/// encoder (`ZSTD_SEEKABLE_MAX_FRAME_DECOMPRESSED_SIZE`, 1 GiB).
pub const MAX_FRAME_DECOMPRESSED_SIZE: u32 = 0x4000_0000;

/// Descriptor bit 7: each seek-table entry carries a 4-byte checksum.
const CHECKSUM_FLAG: u8 = 0x80;

/// Descriptor bits 6-2 are reserved and must be zero on read; bits 1-0
/// are unused and ignored.
const RESERVED_MASK: u8 = 0b0111_1100;

/// Errors from seekable-format parsing, writing and random access.
#[derive(Debug)]
pub enum SeekableError {
    /// The input does not end with a seekable footer (for example a
    /// plain Zstandard frame, or an empty slice).
    NoSeekTable,
    /// The seek table, a frame, or a checksum is malformed.
    Corrupt {
        /// Human-readable description of the structural problem.
        reason: String,
    },
    /// A requested decompressed range starts past the end of the
    /// stream.
    OutOfBounds {
        /// Requested decompressed start offset.
        offset: u64,
        /// Requested byte count.
        len: u64,
        /// Total decompressed size of the stream.
        total: u64,
    },
    /// A frame index does not exist.
    FrameOutOfBounds {
        /// Requested zero-based frame index.
        index: usize,
        /// Number of frames in the seek table.
        count: usize,
    },
    /// A writer option is outside the format's supported bounds.
    InvalidOption {
        /// Human-readable description of the invalid option.
        reason: String,
    },
    /// A frame failed to decode as Zstandard.
    Zstd(ZstdError),
}

impl fmt::Display for SeekableError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoSeekTable => write!(f, "not a Zstandard seekable stream (missing seek table)"),
            Self::Corrupt { reason } => write!(f, "corrupt seekable Zstandard stream: {reason}"),
            Self::OutOfBounds { offset, len, total } => write!(
                f,
                "decompressed range [{offset}, +{len}) is out of bounds for stream of {total} bytes"
            ),
            Self::FrameOutOfBounds { index, count } => {
                write!(
                    f,
                    "frame index {index} out of bounds (stream has {count} frames)"
                )
            }
            Self::InvalidOption { reason } => write!(f, "invalid seekable option: {reason}"),
            Self::Zstd(err) => write!(f, "zstd frame error: {err}"),
        }
    }
}

impl std::error::Error for SeekableError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Zstd(err) => Some(err),
            _ => None,
        }
    }
}

impl From<ZstdError> for SeekableError {
    fn from(err: ZstdError) -> Self {
        Self::Zstd(err)
    }
}

/// One entry of the seek table, describing a stored Zstandard frame.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SeekTableEntry {
    /// Compressed size of the frame in bytes (`Compressed_Size`).
    pub compressed_size: u32,
    /// Decompressed size of the frame in bytes (`Decompressed_Size`).
    /// `0` for empty or skippable frames.
    pub decompressed_size: u32,
    /// Low 32 bits of XXH64(uncompressed frame), present iff the seek
    /// table descriptor has `Checksum_Flag` set.
    pub checksum: Option<u32>,
}

/// Options for [`SeekableWriter`] / [`compress_seekable`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SeekableOptions {
    /// Decompressed bytes per frame. Must be in `1..=1 GiB`
    /// (`MAX_FRAME_DECOMPRESSED_SIZE`). Default: 1 MiB.
    pub chunk_size: usize,
    /// Zstandard compression level applied independently to each frame.
    pub level: ZstdLevel,
    /// Whether each seek-table entry carries the 4-byte XXH64 checksum
    /// of the frame's uncompressed data. Default: `true`.
    pub checksum: bool,
}

impl Default for SeekableOptions {
    fn default() -> Self {
        Self {
            chunk_size: DEFAULT_CHUNK_SIZE,
            level: ZstdLevel::Default,
            checksum: true,
        }
    }
}

impl SeekableOptions {
    fn validate(&self) -> Result<(), SeekableError> {
        if self.chunk_size == 0 {
            return Err(SeekableError::InvalidOption {
                reason: "chunk_size must be greater than 0".into(),
            });
        }
        if self.chunk_size > MAX_FRAME_DECOMPRESSED_SIZE as usize {
            return Err(SeekableError::InvalidOption {
                reason: format!(
                    "chunk_size {} exceeds maximum frame decompressed size {}",
                    self.chunk_size, MAX_FRAME_DECOMPRESSED_SIZE
                ),
            });
        }
        Ok(())
    }

    const fn entry_size(&self) -> usize {
        if self.checksum {
            12
        } else {
            8
        }
    }
}

/// Streaming writer for the Zstandard seekable format.
///
/// Full chunks are compressed into independent Zstandard frames as
/// they arrive; [`finish`](Self::finish) flushes the final partial
/// chunk (or one empty frame when no bytes were written) and appends
/// the seek-table skippable frame. Output is deterministic for a given
/// `(input, options)`.
pub struct SeekableWriter {
    options: SeekableOptions,
    buf: Vec<u8>,
    frames: Vec<u8>,
    entries: Vec<SeekTableEntry>,
}

impl SeekableWriter {
    /// Create a seekable writer with validated `options`.
    ///
    /// # Errors
    ///
    /// Returns [`SeekableError::InvalidOption`] when `options.chunk_size`
    /// is zero or exceeds 1 GiB.
    pub fn new(options: SeekableOptions) -> Result<Self, SeekableError> {
        options.validate()?;
        let cap = options.chunk_size.min(DEFAULT_CHUNK_SIZE);
        Ok(Self {
            options,
            buf: Vec::with_capacity(cap),
            frames: Vec::new(),
            entries: Vec::new(),
        })
    }

    /// Append decompressed bytes. Every complete `chunk_size` block is
    /// compressed immediately into its own frame.
    ///
    /// # Errors
    ///
    /// Returns [`SeekableError`] when a frame fails to compress or the
    /// format's frame limits are exceeded.
    pub fn write(&mut self, mut input: &[u8]) -> Result<(), SeekableError> {
        while !input.is_empty() {
            let room = self.options.chunk_size - self.buf.len();
            let take = room.min(input.len());
            self.buf.extend_from_slice(&input[..take]);
            input = &input[take..];
            if self.buf.len() == self.options.chunk_size {
                self.flush_chunk()?;
            }
        }
        Ok(())
    }

    /// Number of frames compressed so far (including any chunks flushed
    /// during `write`; the final partial chunk is counted after
    /// [`finish`](Self::finish)).
    #[must_use]
    pub fn entry_count(&self) -> usize {
        self.entries.len()
    }

    /// Seek-table entries for frames compressed so far.
    #[must_use]
    pub fn entries(&self) -> &[SeekTableEntry] {
        &self.entries
    }

    /// Compressed bytes of the frames emitted so far (seek table not
    /// included).
    #[must_use]
    pub fn compressed_len(&self) -> usize {
        self.frames.len()
    }

    fn flush_chunk(&mut self) -> Result<(), SeekableError> {
        if self.entries.len() >= MAX_FRAMES as usize {
            return Err(SeekableError::InvalidOption {
                reason: format!("frame count exceeds MAX_FRAMES ({MAX_FRAMES})"),
            });
        }
        let level = self.options.level.as_reference_level();
        let frame = encode_frame_compressed(&self.buf, level)?;
        let compressed_size = u32::try_from(frame.len()).map_err(|_| SeekableError::Corrupt {
            reason: format!(
                "compressed frame of {} bytes exceeds the u32 seek-table field",
                frame.len()
            ),
        })?;
        let decompressed_size =
            u32::try_from(self.buf.len()).map_err(|_| SeekableError::Corrupt {
                reason: format!(
                    "decompressed chunk of {} bytes exceeds the u32 seek-table field",
                    self.buf.len()
                ),
            })?;
        let checksum = self
            .options
            .checksum
            .then(|| zstd_frame_checksum(&self.buf));
        self.entries.push(SeekTableEntry {
            compressed_size,
            decompressed_size,
            checksum,
        });
        self.frames.extend_from_slice(&frame);
        self.buf.clear();
        Ok(())
    }

    /// Finish the stream: flush any pending chunk (or a single empty
    /// frame when nothing was written) and append the seek-table
    /// skippable frame.
    ///
    /// # Errors
    ///
    /// Returns [`SeekableError`] if a final frame fails to compress or
    /// the seek table would overflow its 32-bit fields.
    pub fn finish(mut self) -> Result<Vec<u8>, SeekableError> {
        if !self.buf.is_empty() || self.entries.is_empty() {
            self.flush_chunk()?;
        }
        let entry_size = self.options.entry_size();
        let entries_len =
            self.entries
                .len()
                .checked_mul(entry_size)
                .ok_or_else(|| SeekableError::Corrupt {
                    reason: "seek table entry bytes overflow usize".into(),
                })?;
        let payload_len =
            entries_len
                .checked_add(FOOTER_SIZE)
                .ok_or_else(|| SeekableError::Corrupt {
                    reason: "seek table payload length overflow".into(),
                })?;
        let payload_u32 = u32::try_from(payload_len).map_err(|_| SeekableError::Corrupt {
            reason: format!("seek table payload of {payload_len} bytes exceeds u32"),
        })?;
        let num_frames = u32::try_from(self.entries.len()).map_err(|_| SeekableError::Corrupt {
            reason: "seek table frame count exceeds u32".into(),
        })?;

        let mut out = self.frames;
        out.reserve(TABLE_HEADER_SIZE + payload_len);
        out.extend_from_slice(&SEEK_TABLE_FRAME_MAGIC.to_le_bytes());
        out.extend_from_slice(&payload_u32.to_le_bytes());
        for entry in &self.entries {
            out.extend_from_slice(&entry.compressed_size.to_le_bytes());
            out.extend_from_slice(&entry.decompressed_size.to_le_bytes());
            if let Some(checksum) = entry.checksum {
                out.extend_from_slice(&checksum.to_le_bytes());
            }
        }
        out.extend_from_slice(&num_frames.to_le_bytes());
        out.push(if self.options.checksum {
            CHECKSUM_FLAG
        } else {
            0
        });
        out.extend_from_slice(&SEEKABLE_MAGIC.to_le_bytes());
        Ok(out)
    }
}

/// Compress `input` into a complete Zstandard seekable stream.
///
/// Equivalent to a [`SeekableWriter`] fed the whole input and
/// finished.
///
/// # Errors
///
/// Returns [`SeekableError::InvalidOption`] for an invalid
/// `options.chunk_size`, and [`SeekableError`] for encoder or format
/// failures.
pub fn compress_seekable(
    input: &[u8],
    options: &SeekableOptions,
) -> Result<Vec<u8>, SeekableError> {
    let mut writer = SeekableWriter::new(options.clone())?;
    writer.write(input)?;
    writer.finish()
}

/// Parse a seekable stream, verify its seek table, and concatenate all
/// frames into the original uncompressed bytes.
///
/// # Errors
///
/// Returns [`SeekableError::NoSeekTable`] when the input does not end
/// with a seekable table, and [`SeekableError::Corrupt`] or
/// [`SeekableError::Zstd`] when a frame/table entry is invalid.
pub fn decompress_seekable(input: &[u8]) -> Result<Vec<u8>, SeekableError> {
    SeekableReader::new(input)?.decompress_all()
}

/// Reader for a complete Zstandard seekable stream held in memory.
///
/// Construction parses and validates the trailing seek table (footer,
/// reserved descriptor bits, table frame header and sizes, entry
/// arrays, and the sum of compressed sizes). Construction does not
/// decompress frames; each [`decode_frame`](Self::decode_frame) /
/// [`decompress_range`](Self::decompress_range) call decodes only the
/// frames it needs.
#[derive(Debug)]
pub struct SeekableReader<'a> {
    data: &'a [u8],
    entries: Vec<SeekTableEntry>,
    checksums: bool,
    table_offset: usize,
    /// Cumulative compressed offsets; `compressed_offsets[0] == 0`,
    /// length `entries.len() + 1`.
    compressed_offsets: Vec<u64>,
    /// Cumulative decompressed offsets; `decompressed_offsets[0] == 0`,
    /// length `entries.len() + 1`.
    decompressed_offsets: Vec<u64>,
}

impl<'a> SeekableReader<'a> {
    /// Parse the seek table at the end of `data`.
    ///
    /// # Errors
    ///
    /// - [`SeekableError::NoSeekTable`] if the last 4 bytes are not
    ///   `0x8F92EAB1` (or the input is shorter than the 9-byte footer).
    /// - [`SeekableError::Corrupt`] if reserved descriptor bits are
    ///   set, the table frame header/size disagrees with the footer,
    ///   frame counts or sizes overflow, an entry has compressed size
    ///   0, or the compressed sizes do not exactly cover the bytes
    ///   before the seek table.
    pub fn new(data: &'a [u8]) -> Result<Self, SeekableError> {
        if data.len() < FOOTER_SIZE {
            return Err(SeekableError::NoSeekTable);
        }
        let footer = &data[data.len() - FOOTER_SIZE..];
        let num_frames =
            u32::from_le_bytes(
                footer[0..4]
                    .try_into()
                    .map_err(|_| SeekableError::Corrupt {
                        reason: "footer frame count".into(),
                    })?,
            );
        let descriptor = footer[4];
        let magic =
            u32::from_le_bytes(
                footer[5..9]
                    .try_into()
                    .map_err(|_| SeekableError::Corrupt {
                        reason: "footer magic".into(),
                    })?,
            );
        if magic != SEEKABLE_MAGIC {
            return Err(SeekableError::NoSeekTable);
        }
        if descriptor & RESERVED_MASK != 0 {
            return Err(SeekableError::Corrupt {
                reason: format!("seek table descriptor has reserved bits set: {descriptor:#04x}"),
            });
        }
        let checksums = descriptor & CHECKSUM_FLAG != 0;
        if num_frames > MAX_FRAMES {
            return Err(SeekableError::Corrupt {
                reason: format!(
                    "seek table declares {num_frames} frames, above MAX_FRAMES {MAX_FRAMES}"
                ),
            });
        }
        if data.len() < TABLE_HEADER_SIZE + FOOTER_SIZE {
            return Err(SeekableError::Corrupt {
                reason: "seek table frame is truncated".into(),
            });
        }
        let entry_size = if checksums { 12usize } else { 8usize };
        let num_frames_usize = num_frames as usize;
        let entries_len =
            num_frames_usize
                .checked_mul(entry_size)
                .ok_or_else(|| SeekableError::Corrupt {
                    reason: "seek table entry bytes overflow usize".into(),
                })?;
        let payload_len =
            entries_len
                .checked_add(FOOTER_SIZE)
                .ok_or_else(|| SeekableError::Corrupt {
                    reason: "seek table payload length overflow".into(),
                })?;
        let payload_u32 = u32::try_from(payload_len).map_err(|_| SeekableError::Corrupt {
            reason: format!("seek table payload of {payload_len} bytes exceeds u32"),
        })?;
        let table_total =
            TABLE_HEADER_SIZE
                .checked_add(payload_len)
                .ok_or_else(|| SeekableError::Corrupt {
                    reason: "seek table total length overflow".into(),
                })?;
        if data.len() < table_total {
            return Err(SeekableError::Corrupt {
                reason: format!(
                    "seek table needs {table_total} bytes but stream is {} bytes",
                    data.len()
                ),
            });
        }
        let table_offset = data.len() - table_total;
        let table = &data[table_offset..];
        let table_magic =
            u32::from_le_bytes(table[0..4].try_into().map_err(|_| SeekableError::Corrupt {
                reason: "seek table magic".into(),
            })?);
        if table_magic != SEEK_TABLE_FRAME_MAGIC {
            return Err(SeekableError::Corrupt {
                reason: format!(
                    "seek table magic {table_magic:#010X} != expected {SEEK_TABLE_FRAME_MAGIC:#010X}"
                ),
            });
        }
        let frame_size =
            u32::from_le_bytes(table[4..8].try_into().map_err(|_| SeekableError::Corrupt {
                reason: "seek table frame size".into(),
            })?);
        if frame_size != payload_u32 {
            return Err(SeekableError::Corrupt {
                reason: format!(
                    "seek table Frame_Size {frame_size} != computed payload size {payload_u32}"
                ),
            });
        }

        let mut entries = Vec::with_capacity(num_frames_usize);
        let mut compressed_offsets = Vec::with_capacity(num_frames_usize + 1);
        let mut decompressed_offsets = Vec::with_capacity(num_frames_usize + 1);
        compressed_offsets.push(0u64);
        decompressed_offsets.push(0u64);
        let mut c_offset = 0u64;
        let mut d_offset = 0u64;
        let mut pos = TABLE_HEADER_SIZE;
        for index in 0..num_frames_usize {
            let compressed_size =
                u32::from_le_bytes(table[pos..pos + 4].try_into().map_err(|_| {
                    SeekableError::Corrupt {
                        reason: format!("frame {index} compressed size"),
                    }
                })?);
            pos += 4;
            let decompressed_size =
                u32::from_le_bytes(table[pos..pos + 4].try_into().map_err(|_| {
                    SeekableError::Corrupt {
                        reason: format!("frame {index} decompressed size"),
                    }
                })?);
            pos += 4;
            let checksum = if checksums {
                let value = u32::from_le_bytes(table[pos..pos + 4].try_into().map_err(|_| {
                    SeekableError::Corrupt {
                        reason: format!("frame {index} checksum"),
                    }
                })?);
                pos += 4;
                Some(value)
            } else {
                None
            };
            if compressed_size == 0 {
                return Err(SeekableError::Corrupt {
                    reason: format!("seek table frame {index} has compressed size 0"),
                });
            }
            c_offset = c_offset
                .checked_add(u64::from(compressed_size))
                .ok_or_else(|| SeekableError::Corrupt {
                    reason: "compressed offset overflow".into(),
                })?;
            d_offset = d_offset
                .checked_add(u64::from(decompressed_size))
                .ok_or_else(|| SeekableError::Corrupt {
                    reason: "decompressed offset overflow".into(),
                })?;
            compressed_offsets.push(c_offset);
            decompressed_offsets.push(d_offset);
            entries.push(SeekTableEntry {
                compressed_size,
                decompressed_size,
                checksum,
            });
        }
        if c_offset != table_offset as u64 {
            return Err(SeekableError::Corrupt {
                reason: format!(
                    "seek table starts at offset {table_offset} but compressed frame sizes sum to {c_offset}"
                ),
            });
        }
        Ok(Self {
            data,
            entries,
            checksums,
            table_offset,
            compressed_offsets,
            decompressed_offsets,
        })
    }

    /// Whether seek-table entries carry per-frame checksums.
    #[must_use]
    pub const fn has_checksum(&self) -> bool {
        self.checksums
    }

    /// Seek-table entries in frame order.
    #[must_use]
    pub fn entries(&self) -> &[SeekTableEntry] {
        &self.entries
    }

    /// Number of stored frames.
    #[must_use]
    pub fn frame_count(&self) -> usize {
        self.entries.len()
    }

    /// Total decompressed size of all frames in bytes.
    #[must_use]
    pub fn uncompressed_size(&self) -> u64 {
        *self.decompressed_offsets.last().unwrap_or(&0)
    }

    /// Byte offset of the seek-table skippable frame within the stream
    /// (also the total compressed size of the stored frames).
    #[must_use]
    pub const fn seek_table_offset(&self) -> usize {
        self.table_offset
    }

    /// Raw bytes of the stored frame at `index` (including its magic).
    ///
    /// # Errors
    ///
    /// Returns [`SeekableError::FrameOutOfBounds`] when `index >= frame_count()`.
    pub fn frame_bytes(&self, index: usize) -> Result<&'a [u8], SeekableError> {
        if index >= self.entries.len() {
            return Err(SeekableError::FrameOutOfBounds {
                index,
                count: self.entries.len(),
            });
        }
        let start = self.compressed_offsets[index] as usize;
        let end = self.compressed_offsets[index + 1] as usize;
        Ok(&self.data[start..end])
    }

    /// Decompress frame `index`, verifying its declared decompressed
    /// size and (when the seek table carries one) its XXH64 checksum.
    ///
    /// # Errors
    ///
    /// Returns [`SeekableError::FrameOutOfBounds`] for a bad index,
    /// [`SeekableError::Zstd`] when the frame is not a valid
    /// Zstandard frame, or [`SeekableError::Corrupt`] when the decoded
    /// length or checksum disagrees with the seek table.
    pub fn decode_frame(&self, index: usize) -> Result<Vec<u8>, SeekableError> {
        let frame = self.frame_bytes(index)?;
        let entry = self.entries[index];
        let mut decoder = ZstdDecoder::new();
        let plain = decoder.decode_stream(frame)?;
        if plain.len() as u64 != u64::from(entry.decompressed_size) {
            return Err(SeekableError::Corrupt {
                reason: format!(
                    "frame {index}: seek table declares {} decompressed bytes, frame decoded {}",
                    entry.decompressed_size,
                    plain.len()
                ),
            });
        }
        if let Some(expected) = entry.checksum {
            let actual = zstd_frame_checksum(&plain);
            if actual != expected {
                return Err(SeekableError::Corrupt {
                    reason: format!(
                        "frame {index}: seek-table checksum mismatch: stored {expected:#010X}, computed {actual:#010X}"
                    ),
                });
            }
        }
        Ok(plain)
    }

    /// Decode every frame and return the full uncompressed stream.
    ///
    /// # Errors
    ///
    /// Propagates the first frame error from
    /// [`decode_frame`](Self::decode_frame).
    pub fn decompress_all(&self) -> Result<Vec<u8>, SeekableError> {
        let mut out = Vec::new();
        for index in 0..self.entries.len() {
            out.extend_from_slice(&self.decode_frame(index)?);
        }
        Ok(out)
    }

    /// Decompress the uncompressed byte range starting at `offset` for
    /// up to `len` bytes, decoding only the frames that overlap the
    /// range.
    ///
    /// Matching the reference `ZSTD_seekable_decompress` contract: if
    /// `len` extends past the end of the stream it is clamped to the
    /// available bytes; `offset > uncompressed_size()` is an error; an
    /// empty request returns an empty vector.
    ///
    /// # Errors
    ///
    /// Returns [`SeekableError::OutOfBounds`] when `offset` exceeds the
    /// stream's decompressed size, and propagates frame errors from
    /// [`decode_frame`](Self::decode_frame).
    pub fn decompress_range(&self, offset: u64, len: usize) -> Result<Vec<u8>, SeekableError> {
        let total = self.uncompressed_size();
        if offset > total {
            return Err(SeekableError::OutOfBounds {
                offset,
                len: len as u64,
                total,
            });
        }
        let want = (len as u64).min(total - offset);
        let want = usize::try_from(want).map_err(|_| SeekableError::OutOfBounds {
            offset,
            len: len as u64,
            total,
        })?;
        if want == 0 {
            return Ok(Vec::new());
        }
        let end = offset + want as u64;
        let mut out = Vec::with_capacity(want.min(DEFAULT_CHUNK_SIZE));
        // Last frame whose decompressed start offset is <= the request.
        let mut index = self
            .decompressed_offsets
            .partition_point(|&d| d <= offset)
            .saturating_sub(1);
        while index < self.entries.len() && self.decompressed_offsets[index] < end {
            let d_start = self.decompressed_offsets[index];
            let d_end = self.decompressed_offsets[index + 1];
            if d_end == d_start {
                // Empty/skippable frame: contributes no plaintext.
                index += 1;
                continue;
            }
            let frame = self.decode_frame(index)?;
            let from = usize::try_from(offset.max(d_start) - d_start).map_err(|_| {
                SeekableError::Corrupt {
                    reason: "frame slice start exceeds usize".into(),
                }
            })?;
            let to =
                usize::try_from(end.min(d_end) - d_start).map_err(|_| SeekableError::Corrupt {
                    reason: "frame slice end exceeds usize".into(),
                })?;
            if to > frame.len() || from > to {
                return Err(SeekableError::Corrupt {
                    reason: format!(
                        "frame {index}: decoded length {} inconsistent with seek table span {}",
                        frame.len(),
                        d_end - d_start
                    ),
                });
            }
            out.extend_from_slice(&frame[from..to]);
            index += 1;
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn corpus(len: usize) -> Vec<u8> {
        let row = b"seekable test record: the quick brown fox jumps over the lazy dog\n";
        let mut out = Vec::with_capacity(len);
        while out.len() < len {
            out.extend_from_slice(row);
        }
        out.truncate(len);
        out
    }

    #[test]
    fn magic_constants_match_spec() {
        assert_eq!(SEEK_TABLE_FRAME_MAGIC, 0x184D_2A5E);
        assert_eq!(
            SEEK_TABLE_FRAME_MAGIC.to_le_bytes(),
            [0x5E, 0x2A, 0x4D, 0x18]
        );
        assert_eq!(SEEKABLE_MAGIC, 0x8F92_EAB1);
        assert_eq!(SEEKABLE_MAGIC.to_le_bytes(), [0xB1, 0xEA, 0x92, 0x8F]);
    }

    #[test]
    fn table_layout_matches_spec_for_two_chunks() {
        let input = corpus(20_000);
        let options = SeekableOptions {
            chunk_size: 8_000,
            level: ZstdLevel::Fast,
            checksum: true,
        };
        let archive = compress_seekable(&input, &options).expect("compress");
        let reader = SeekableReader::new(&archive).expect("reader");
        assert_eq!(reader.frame_count(), 3);
        assert!(reader.has_checksum());
        assert_eq!(reader.uncompressed_size(), 20_000);

        // Footer is the last 9 bytes: count, descriptor (bit 7 set),
        // seekable magic.
        let footer = &archive[archive.len() - FOOTER_SIZE..];
        assert_eq!(&footer[0..4], &3u32.to_le_bytes());
        assert_eq!(footer[4], 0x80);
        assert_eq!(&footer[5..9], &SEEKABLE_MAGIC.to_le_bytes());

        // Seek-table frame header sits right after the stored frames.
        let table = &archive[reader.seek_table_offset()..];
        assert_eq!(&table[0..4], &SEEK_TABLE_FRAME_MAGIC.to_le_bytes());
        let payload = 3 * 12 + 9;
        assert_eq!(&table[4..8], &u32::try_from(payload).unwrap().to_le_bytes());

        // Entries: compressed sizes sum to the table offset, decompressed
        // sizes sum to the input length, and checksum is XXH64 low 32.
        let mut csum = 0u64;
        let mut dsum = 0u64;
        for (i, entry) in reader.entries().iter().enumerate() {
            assert_eq!(
                entry.checksum,
                Some(zstd_frame_checksum(
                    &input[i * 8_000..((i + 1) * 8_000).min(20_000)]
                ))
            );
            csum += u64::from(entry.compressed_size);
            dsum += u64::from(entry.decompressed_size);
        }
        assert_eq!(csum as usize, reader.seek_table_offset());
        assert_eq!(dsum, 20_000);
        assert_eq!(reader.decompress_all().expect("all"), input);
    }

    #[test]
    fn range_across_frame_boundaries() {
        let input = corpus(10_000);
        let options = SeekableOptions {
            chunk_size: 3_000,
            level: ZstdLevel::Fast,
            checksum: true,
        };
        let archive = compress_seekable(&input, &options).expect("compress");
        let reader = SeekableReader::new(&archive).expect("reader");
        for (start, len) in [
            (0usize, 10_000usize),
            (2_999, 2),
            (3_000, 3_001),
            (9_999, 100),
            (0, 0),
        ] {
            let got = reader.decompress_range(start as u64, len).expect("range");
            let end = (start + len).min(input.len());
            assert_eq!(got, &input[start..end], "range {start}+{len}");
        }
        assert!(matches!(
            reader.decompress_range(10_001, 1),
            Err(SeekableError::OutOfBounds { .. })
        ));
        assert_eq!(
            reader.decompress_range(10_000, 10).expect("at eof"),
            Vec::<u8>::new()
        );
    }

    #[test]
    fn streaming_writer_matches_one_shot() {
        let input = corpus(20_000);
        let options = SeekableOptions {
            chunk_size: 4_096,
            level: ZstdLevel::Fastest,
            checksum: true,
        };
        let one_shot = compress_seekable(&input, &options).expect("one shot");
        let mut writer = SeekableWriter::new(options).expect("writer");
        for piece in input.chunks(777) {
            writer.write(piece).expect("write");
        }
        let streamed = writer.finish().expect("finish");
        assert_eq!(one_shot, streamed);
    }
}
