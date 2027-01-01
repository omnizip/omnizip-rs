//! Pure-Rust LZ4 codec — in-house block + frame encoder + decoder.
//!
//! Two variants are registered as separate codecs:
//!
//! - [`Lz4FastCodec`] (codec id `LZ4`): port of the C reference's fast
//!   loop (`lz4 -1`); ratio within 0.4% of the reference CLI.
//! - [`Lz4HcCodec`] (codec id `LZ4_HC`): high-compression encoder with
//!   hash-chain match finder + lazy parsing (see [`hc`]). 2-3× better
//!   ratio at the cost of slower encode.
//!
//! Both use the same LZ4 block format with a 4-byte LE original-size
//! prefix. The in-house encoder + decoder are implemented from spec in
//! [`block`] and [`frame`].

#![forbid(unsafe_code)]
#![warn(clippy::pedantic)]

pub mod block;
pub mod frame;
mod hc;
pub mod streaming;

use crate::codecs::{Codec, CodecId, CompressionLevel, OmnizipError};

/// LZ4 fast codec — port of `LZ4_compress_generic` (see [`block`]).
pub struct Lz4FastCodec;

/// LZ4 high-compression codec. Uses an in-house hash-chain match
/// finder + lazy parsing (see [`hc`]). Same decode path as
/// [`Lz4FastCodec`] — produces LZ4 block-format bytes that any
/// LZ4 decoder can read.
pub struct Lz4HcCodec;

impl Codec for Lz4FastCodec {
    fn id(&self) -> CodecId {
        CodecId::LZ4
    }
    fn name(&self) -> &'static str {
        "lz4"
    }
    fn compress(
        &self,
        plaintext: &[u8],
        _level: CompressionLevel,
    ) -> Result<Vec<u8>, OmnizipError> {
        let compressed = block::compress_block(plaintext);
        let mut out = Vec::with_capacity(4 + compressed.len());
        out.extend_from_slice(&(plaintext.len() as u32).to_le_bytes());
        out.extend_from_slice(&compressed);
        Ok(out)
    }
    fn decompress(&self, compressed: &[u8], expected_len: u32) -> Result<Vec<u8>, OmnizipError> {
        decompress_lz4(compressed, expected_len, CodecId::LZ4)
    }

    fn default_fast_level(&self) -> u8 {
        1
    }
    fn default_balanced_level(&self) -> u8 {
        1
    }
    fn default_max_ratio_level(&self) -> u8 {
        1
    }

    fn capabilities(&self) -> crate::codecs::Capabilities {
        crate::codecs::Capabilities {
            min_level: 1,
            max_level: 1,
            streaming: true, // Lz4StreamingEncoder/Decoder landed
            parallel_batch: true,
            has_static_dictionary: false,
            content_type_aware: false,
            approx_throughput_mbps: 500,
        }
    }
}

/// LZ4 Fast: minimal memory — just input + output + 16 KB hash table.
impl crate::codecs::MemoryBudget for Lz4FastCodec {
    fn estimated_compress_memory(&self, input_len: usize, _level: CompressionLevel) -> usize {
        let hash_table = 16 * 1024; // 4 KB hash buckets
        input_len
            .saturating_add(input_len / 2)
            .saturating_add(hash_table)
    }

    fn estimated_decompress_memory(&self, original_len: usize) -> usize {
        // Block decoder reserves the declared (input-capped) output.
        original_len.saturating_add(4096)
    }
}

impl Codec for Lz4HcCodec {
    fn id(&self) -> CodecId {
        CodecId::LZ4_HC
    }
    fn name(&self) -> &'static str {
        "lz4-hc"
    }
    fn compress(&self, plaintext: &[u8], level: CompressionLevel) -> Result<Vec<u8>, OmnizipError> {
        let compressed = hc::compress_with_level(plaintext, level.as_u8());
        let mut out = Vec::with_capacity(4 + compressed.len());
        out.extend_from_slice(&(plaintext.len() as u32).to_le_bytes());
        out.extend_from_slice(&compressed);
        Ok(out)
    }
    fn decompress(&self, compressed: &[u8], expected_len: u32) -> Result<Vec<u8>, OmnizipError> {
        decompress_lz4(compressed, expected_len, CodecId::LZ4_HC)
    }

    fn default_fast_level(&self) -> u8 {
        4
    }
    fn default_balanced_level(&self) -> u8 {
        9
    }
    fn default_max_ratio_level(&self) -> u8 {
        12
    }

    fn capabilities(&self) -> crate::codecs::Capabilities {
        crate::codecs::Capabilities {
            min_level: 1,
            max_level: 12,
            // Lz4StreamingEncoder emits 64 KiB frames through hc::compress
            // at level >= 4 and Lz4StreamingDecoder decodes them.
            streaming: true,
            parallel_batch: true,
            has_static_dictionary: false,
            content_type_aware: false,
            approx_throughput_mbps: 75,
        }
    }
}

/// LZ4 HC: 128 KiB hash table + a `u32` chain entry per input byte
/// (`HcEncoder::new` allocates `chain: vec![SENTINEL; input_len]`), plus
/// the output buffer.
impl crate::codecs::MemoryBudget for Lz4HcCodec {
    fn estimated_compress_memory(&self, input_len: usize, _level: CompressionLevel) -> usize {
        let hash_table = 128 * 1024; // 32 768 u32 entries
        let chain = input_len.saturating_mul(4);
        input_len
            .saturating_add(input_len / 2)
            .saturating_add(chain)
            .saturating_add(hash_table)
            .saturating_add(4096)
    }

    fn estimated_decompress_memory(&self, original_len: usize) -> usize {
        original_len.saturating_add(4096)
    }
}

/// Decompress a size-prepended LZ4 block (4-byte LE size + block data).
fn decompress_lz4(
    compressed: &[u8],
    expected_len: u32,
    codec: CodecId,
) -> Result<Vec<u8>, OmnizipError> {
    if compressed.len() < 4 {
        return Err(OmnizipError::Corrupt {
            codec,
            reason: "input too short for size prefix".into(),
        });
    }
    let stored_len =
        u32::from_le_bytes([compressed[0], compressed[1], compressed[2], compressed[3]]) as usize;
    let block_data = &compressed[4..];
    let decoded = block::decompress_block(block_data, stored_len).map_err(|reason| {
        OmnizipError::DecodeFailed {
            codec,
            reason: format!("lz4 block decode failed: {reason}"),
        }
    })?;

    let expected_us = usize::try_from(expected_len).map_err(|_| OmnizipError::Corrupt {
        codec,
        reason: format!("expected_len {expected_len} exceeds usize"),
    })?;
    if decoded.len() != expected_us {
        return Err(OmnizipError::LengthMismatch {
            codec,
            expected: expected_len,
            actual: decoded.len(),
        });
    }
    Ok(decoded)
}

/// Compress using LZ4 frame format (compatible with `lz4 -d` CLI).
///
/// Uses the in-house frame encoder from [`frame`].
///
/// # Errors
///
/// Currently infallible; returns `Ok` always.
pub fn compress_frame(plaintext: &[u8]) -> Result<Vec<u8>, OmnizipError> {
    Ok(frame::compress_frame(plaintext))
}

/// Decompress an LZ4 frame (compatible with `lz4` CLI output).
///
/// # Errors
///
/// Returns [`OmnizipError::DecodeFailed`] on malformed frame.
pub fn decompress_frame(compressed: &[u8]) -> Result<Vec<u8>, OmnizipError> {
    frame::decompress_frame(compressed).map_err(|reason| OmnizipError::DecodeFailed {
        codec: CodecId::LZ4,
        reason: format!("lz4 frame decode failed: {reason}"),
    })
}

#[cfg(test)]
#[allow(clippy::cast_possible_truncation)]
mod tests {
    use super::*;

    #[test]
    fn fast_round_trips_text() {
        let data = b"Lorem ipsum dolor sit amet. ".repeat(100);
        let compressed = Lz4FastCodec
            .compress(&data, CompressionLevel::default())
            .expect("compress");
        let decompressed = Lz4FastCodec
            .decompress(&compressed, data.len() as u32)
            .expect("decompress");
        assert_eq!(decompressed, data);
    }

    #[test]
    fn hc_round_trips_text() {
        let data = b"Lorem ipsum dolor sit amet. ".repeat(100);
        let compressed = Lz4HcCodec
            .compress(&data, CompressionLevel::default())
            .expect("compress");
        let decompressed = Lz4HcCodec
            .decompress(&compressed, data.len() as u32)
            .expect("decompress");
        assert_eq!(decompressed, data);
    }

    #[test]
    fn bogus_size_prefix_is_rejected_without_a_huge_reserve() {
        // Regression for the lz4_decode fuzz finding oom-c20ac1e9…: the
        // four-byte LE prefix declares 0xC6D73B0A (~3.3 GiB) of output for
        // an empty block. The decoder must reject the block, not reserve
        // the declared length up front.
        let crash = [0x0A, 0x3B, 0xD7, 0xC6];
        let err = Lz4FastCodec
            .decompress(&crash, u32::MAX)
            .expect_err("bogus size must be rejected");
        assert!(matches!(err, OmnizipError::DecodeFailed { .. }), "{err:?}");
    }

    #[test]
    fn fast_and_hc_share_decoder_format() {
        let data = b"The quick brown fox. ".repeat(1000);
        let fast_compressed = Lz4FastCodec
            .compress(&data, CompressionLevel::default())
            .expect("fast compress");
        let hc_compressed = Lz4HcCodec
            .compress(&data, CompressionLevel::default())
            .expect("hc compress");
        let from_fast = Lz4FastCodec
            .decompress(&hc_compressed, data.len() as u32)
            .expect("cross-decode fast from hc");
        let from_hc = Lz4HcCodec
            .decompress(&fast_compressed, data.len() as u32)
            .expect("cross-decode hc from fast");
        assert_eq!(from_fast, data);
        assert_eq!(from_hc, data);
    }

    #[test]
    fn compresses_repetitive_data() {
        let data = vec![0x41u8; 10_000];
        let fast = Lz4FastCodec
            .compress(&data, CompressionLevel::default())
            .expect("fast");
        assert!(fast.len() < data.len());
    }

    #[test]
    fn hc_produces_different_output_than_fast() {
        let data: Vec<u8> = (0..10_000)
            .map(|i| {
                if i % 100 < 50 {
                    (i % 26 + b'a' as i32) as u8
                } else {
                    (i % 256) as u8
                }
            })
            .collect();
        let fast = Lz4FastCodec
            .compress(&data, CompressionLevel::default())
            .expect("fast");
        let hc = Lz4HcCodec
            .compress(&data, CompressionLevel::default())
            .expect("hc");
        assert_ne!(fast, hc, "HC must produce different output");
    }

    #[test]
    fn frame_round_trip() {
        let data = b"the quick brown fox jumps over the lazy dog. ".repeat(10);
        let compressed = compress_frame(&data).expect("frame compress");
        let decompressed = decompress_frame(&compressed).expect("frame decompress");
        assert_eq!(decompressed.as_slice(), data.as_slice());
    }
}
