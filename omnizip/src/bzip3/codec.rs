//! [`Codec`] implementation for bzip3.

use crate::codecs::{Capabilities, Codec, CodecId, CompressionLevel, OmnizipError};

use super::block_size_for_level;
use super::container;

/// bzip3 codec.
///
/// [`Codec::compress`] emits the CLI-compatible file format (`BZ3v1`
/// header + chunk stream) and [`Codec::decompress`] accepts either the
/// file format or the reference frame format. Levels 1..=9 select the
/// block size (see [`block_size_for_level`]); for a specific block size
/// use [`Bzip3Codec::compress_with_block_size`].
#[derive(Clone, Copy, Debug, Default)]
pub struct Bzip3Codec;

impl Bzip3Codec {
    /// Construct a new `Bzip3Codec`.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// Compress with an explicit block size in bytes (65 KiB..=511 MiB).
    ///
    /// The output is the CLI-compatible `.bz3` file format; the block
    /// size is stored in the 9-byte header and chunks are cut at that
    /// boundary, exactly like the reference `bzip3` CLI.
    ///
    /// # Errors
    ///
    /// Returns [`OmnizipError::EncodeFailed`] when `block_size` is
    /// outside the spec range, or on internal failure.
    pub fn compress_with_block_size(
        &self,
        plaintext: &[u8],
        block_size: usize,
    ) -> Result<Vec<u8>, OmnizipError> {
        container::compress_file(plaintext, block_size)
    }

    /// Compress into the reference `bz3_compress` frame format
    /// (13-byte header with an explicit block count).
    ///
    /// # Errors
    ///
    /// Same as [`Codec::compress`].
    pub fn compress_frame(
        &self,
        plaintext: &[u8],
        block_size: usize,
    ) -> Result<Vec<u8>, OmnizipError> {
        container::compress_frame(plaintext, block_size)
    }
}

impl Codec for Bzip3Codec {
    fn id(&self) -> CodecId {
        CodecId::BZIP3
    }

    fn name(&self) -> &'static str {
        "bzip3"
    }

    fn compress(&self, plaintext: &[u8], level: CompressionLevel) -> Result<Vec<u8>, OmnizipError> {
        let block_size = block_size_for_level(level)?;
        container::compress_file(plaintext, block_size)
    }

    fn decompress(&self, compressed: &[u8], expected_len: u32) -> Result<Vec<u8>, OmnizipError> {
        let known = expected_len != u32::MAX;
        let expected_us = usize::try_from(expected_len).map_err(|_| OmnizipError::Corrupt {
            codec: CodecId::BZIP3,
            reason: format!("expected_len {expected_len} exceeds usize"),
        })?;
        let limit = if known { expected_us } else { usize::MAX };
        let out = container::decompress_auto(compressed, limit)?;
        if known && out.len() != expected_us {
            return Err(OmnizipError::LengthMismatch {
                codec: CodecId::BZIP3,
                expected: expected_len,
                actual: out.len(),
            });
        }
        Ok(out)
    }

    fn default_fast_level(&self) -> u8 {
        1
    }

    fn default_balanced_level(&self) -> u8 {
        6
    }

    fn default_max_ratio_level(&self) -> u8 {
        9
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            min_level: 1,
            max_level: 9,
            streaming: true,
            parallel_batch: true,
            has_static_dictionary: false,
            content_type_aware: false,
            approx_throughput_mbps: 4,
        }
    }
}

/// bzip3 level → block size (1 MiB << (level-1), i.e. 1 MiB..=256 MiB).
fn level_block_size(level: u8) -> usize {
    let lv = level.clamp(1, 9);
    1usize << (u32::from(lv) - 1 + 20)
}

/// LZP hash table: 2^18 `i32` entries (1 MiB).
const LZP_LUT_BYTES: usize = (1 << 18) * 4;
/// Context-mixing tables: `c1` (256×256 `u16`) + `c2` (512×17 `u16`).
const CM_TABLES_BYTES: usize = 256 * 256 * 2 + 512 * 17 * 2;
/// Encoder working bytes per block byte: SA-IS suffix-array arrays and
/// recursion (~40 B/byte) plus the RLE/LZP/BWT/CM intermediate buffers.
const COMPRESS_BYTES_PER_BLOCK_BYTE: usize = 48;
/// Decoder working bytes per block byte: LF-mapping table (4 B/byte),
/// inverse BWT output, LZP/RLE expansion scratch and CM payload.
const DECOMPRESS_BYTES_PER_BLOCK_BYTE: usize = 16;
/// Largest block a level (1..=9) selects (256 MiB at level 9).
const MAX_LEVEL_BLOCK_SIZE: usize = 256 * 1024 * 1024;

impl crate::codecs::MemoryBudget for Bzip3Codec {
    fn estimated_compress_memory(&self, input_len: usize, level: CompressionLevel) -> usize {
        // Blocks are processed sequentially; the working set is sized by
        // the block that holds `min(input_len, block_size)` bytes.
        let block = level_block_size(level.as_u8());
        let working = input_len.min(block);
        input_len
            .saturating_add(input_len / 2)
            .saturating_add(COMPRESS_BYTES_PER_BLOCK_BYTE.saturating_mul(working))
            .saturating_add(LZP_LUT_BYTES)
            .saturating_add(CM_TABLES_BYTES)
            .saturating_add(4096)
    }

    fn estimated_decompress_memory(&self, original_len: usize) -> usize {
        // The block size is read from the stream header; bound the working
        // set by the largest block a level can select, or the decoded size.
        let working = original_len.min(MAX_LEVEL_BLOCK_SIZE);
        original_len
            .saturating_add(DECOMPRESS_BYTES_PER_BLOCK_BYTE.saturating_mul(working))
            .saturating_add(LZP_LUT_BYTES)
            .saturating_add(CM_TABLES_BYTES)
            .saturating_add(4096)
    }
}

#[cfg(test)]
mod tests {
    use super::Bzip3Codec;
    use crate::codecs::{Codec, CodecId, CompressionLevel, OmnizipError};

    #[test]
    fn codec_id_and_name() {
        let codec = Bzip3Codec::new();
        assert_eq!(codec.id(), CodecId::BZIP3);
        assert_eq!(codec.id().as_u16(), 0x0016);
        assert_eq!(codec.name(), "bzip3");
    }

    #[test]
    fn round_trip_via_codec() {
        let codec = Bzip3Codec::default();
        let data: Vec<u8> = b"bzip3 via the omnizip codec trait. ".repeat(400);
        for level in 1..=9u8 {
            let compressed = codec
                .compress(&data, CompressionLevel::new(level))
                .expect("compress");
            let plain = codec
                .decompress(&compressed, u32::try_from(data.len()).unwrap())
                .expect("decompress");
            assert_eq!(plain, data, "level {level}");
        }
    }

    #[test]
    fn empty_round_trip() {
        let codec = Bzip3Codec::default();
        let compressed = codec
            .compress(&[], CompressionLevel::default())
            .expect("compress empty");
        assert_eq!(compressed.len(), 9);
        let plain = codec.decompress(&compressed, 0).expect("decompress empty");
        assert!(plain.is_empty());
    }

    #[test]
    fn rejects_out_of_range_level() {
        let codec = Bzip3Codec::default();
        for level in [0u8, 10, 255] {
            let err = codec
                .compress(b"data", CompressionLevel::new(level))
                .unwrap_err();
            assert!(matches!(err, OmnizipError::LevelOutOfRange { .. }));
        }
    }

    #[test]
    fn length_mismatch_is_reported() {
        let codec = Bzip3Codec::default();
        let compressed = codec
            .compress(b"hello", CompressionLevel::default())
            .unwrap();
        let err = codec.decompress(&compressed, 6).unwrap_err();
        assert!(matches!(err, OmnizipError::LengthMismatch { .. }));
    }

    #[test]
    fn unknown_length_sentinel_accepts() {
        let codec = Bzip3Codec::default();
        let compressed = codec
            .compress(b"hello unknown length", CompressionLevel::default())
            .unwrap();
        let plain = codec.decompress(&compressed, u32::MAX).unwrap();
        assert_eq!(plain, b"hello unknown length");
    }
}
