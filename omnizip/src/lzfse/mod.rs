//! Pure-Rust LZFSE codec (Apple LZFSE container).
//!
//! LZFSE is Apple's LZ77 + Finite State Entropy compressor. A stream is
//! a sequence of blocks, each prefixed by a 4-byte little-endian magic:
//!
//! | Magic | Bytes | Meaning |
//! |---|---|---|
//! | `bvx-` | `2d 78 76 62` | uncompressed block: `n_raw_bytes` + raw bytes |
//! | `bvx1` | `31 78 76 62` | LZFSE compressed block, uncompressed (V1) frequency-table header |
//! | `bvx2` | `32 78 76 62` | LZFSE compressed block, compressed (V2) frequency-table header |
//! | `bvxn` | `6e 78 76 62` | LZVN block: `n_raw_bytes`, `n_payload_bytes`, LZVN payload |
//! | `bvx$` | `24 78 76 62` | end of stream (4 bytes, no payload) |
//!
//! Compressed LZFSE blocks (`bvx1`/`bvx2`) carry four interleaved FSE
//! literal streams and one FSE L/M/D stream (literal length, match
//! length, match distance), with a fixed 20+20+64-symbol alphabet plus
//! the 256-symbol literal alphabet. `bvxn` blocks carry an LZVN
//! payload for small inputs (a separate opcode grammar terminated by
//! an 8-byte `0x06` end-of-stream marker).
//!
//! ## Compliance
//!
//! The decoder and encoder are safe Rust ports of Apple's reference
//! implementation (`lzfse/lzfse`, BSD-3-Clause) and interoperate with
//! it byte-for-byte:
//!
//! - Decoder handles all five block types (`bvx-`, `bvx1`, `bvx2`,
//!   `bvxn`, `bvx$`), including `bvx1` V1 headers (772-byte layout)
//!   which the reference encoder never emits.
//! - Encoder emits `bvx2` blocks for inputs >= 4096 bytes, `bvxn`
//!   for 8..4095 bytes when LZVN shrinks the input, and `bvx-` when
//!   the encoded block would not be smaller than raw storage. Inputs
//!   up to one chunk (1 MiB) match the reference CLI's output bytes
//!   exactly; larger inputs are encoded as independent 1 MiB chunks
//!   (cross-chunk matches are not searched) so the streaming encoder
//!   is byte-identical to the one-shot encoder.
//! - Like the reference decoder, decoding stops at `bvx$`; bytes
//!   after the end-of-stream marker are ignored.
//!
//! ## Determinism
//!
//! Same input ⇒ byte-identical output. No time-seeded RNG, no hash-map
//! iteration, no thread-dependent boundaries.
//!
//! ## Features
//!
//! Enabled by the `lzfse` Cargo feature (included in `all`, and pulled
//! in by `zip` so ZIP method 99 IPA entries work).

#![forbid(unsafe_code)]
#![warn(clippy::pedantic)]
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_lossless
)]

mod decode;
mod encode;
mod fse;
mod lzvn;
pub mod streaming;

use crate::codecs::{Codec, CodecId, CompressionLevel, OmnizipError};

pub use streaming::{LzfseReader, LzfseStreamingDecoder, LzfseStreamingEncoder};

/// Block magic: end of stream (`bvx$`).
pub(crate) const MAGIC_END: u32 = u32::from_le_bytes(*b"bvx$");
/// Block magic: uncompressed block (`bvx-`).
pub(crate) const MAGIC_RAW: u32 = u32::from_le_bytes(*b"bvx-");
/// Block magic: LZFSE compressed block with V1 header tables (`bvx1`).
pub(crate) const MAGIC_V1: u32 = u32::from_le_bytes(*b"bvx1");
/// Block magic: LZFSE compressed block with V2 header tables (`bvx2`).
pub(crate) const MAGIC_V2: u32 = u32::from_le_bytes(*b"bvx2");
/// Block magic: LZVN compressed block (`bvxn`).
pub(crate) const MAGIC_LZVN: u32 = u32::from_le_bytes(*b"bvxn");

pub(crate) const MATCHES_PER_BLOCK: usize = 10_000;
pub(crate) const LITERALS_PER_BLOCK: usize = 40_000;
/// Literal buffer with the reference implementation's 64-byte margin.
pub(crate) const MAX_LITERAL_BUFFER: usize = LITERALS_PER_BLOCK + 64;
pub(crate) const MAX_MATCH_LENGTH: u32 = 100 * 2359;
pub(crate) const L_MAX_VALUE: u32 = 315;
pub(crate) const M_MAX_VALUE: u32 = 2359;

/// Compression-level range accepted by [`LzfseCodec`]. LZFSE has no
/// tunable levels in the reference format: every level in `0..=9`
/// produces the same output.
pub const LEVEL_MIN: u8 = 0;
/// See [`LEVEL_MIN`].
pub const LEVEL_MAX: u8 = 9;

/// Compress `input` into a complete LZFSE stream.
///
/// # Errors
///
/// Returns [`OmnizipError::EncodeFailed`] only for internal size-limit
/// violations (inputs beyond the encoder's chunking bounds).
pub fn compress(input: &[u8]) -> Result<Vec<u8>, OmnizipError> {
    encode::compress_to_vec(input)
}

/// Decompress a complete LZFSE stream, returning the plaintext.
///
/// Decoding stops at the `bvx$` end-of-stream marker, matching the
/// reference decoder; bytes after the marker are ignored. The output is
/// not size-capped: callers decoding untrusted data should prefer
/// [`decompress_with_limit`] or the `Codec` trait's `expected_len`.
///
/// # Errors
///
/// Returns [`OmnizipError::DecodeFailed`] on a malformed, truncated or
/// inconsistent stream.
pub fn decompress(compressed: &[u8]) -> Result<Vec<u8>, OmnizipError> {
    decode::decompress_stream(compressed, None)
}

/// Decompress a complete LZFSE stream, refusing to produce more than
/// `max_output` bytes.
///
/// # Errors
///
/// Same as [`decompress`], plus [`OmnizipError::DecodeFailed`] when the
/// declared or decoded output exceeds `max_output`.
pub fn decompress_with_limit(
    compressed: &[u8],
    max_output: usize,
) -> Result<Vec<u8>, OmnizipError> {
    decode::decompress_stream(compressed, Some(max_output))
}

/// LZFSE codec adapter implementing the omnizip [`Codec`] trait.
#[derive(Clone, Copy, Debug, Default)]
pub struct LzfseCodec;

impl LzfseCodec {
    /// Construct the codec.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl Codec for LzfseCodec {
    fn id(&self) -> CodecId {
        CodecId::LZFSE
    }

    fn name(&self) -> &'static str {
        "lzfse"
    }

    fn compress(&self, plaintext: &[u8], level: CompressionLevel) -> Result<Vec<u8>, OmnizipError> {
        let lvl = level.as_u8();
        if !(LEVEL_MIN..=LEVEL_MAX).contains(&lvl) {
            return Err(OmnizipError::level_out_of_range(
                CodecId::LZFSE,
                lvl,
                LEVEL_MIN,
                LEVEL_MAX,
            ));
        }
        compress(plaintext)
    }

    fn decompress(&self, compressed: &[u8], expected_len: u32) -> Result<Vec<u8>, OmnizipError> {
        if expected_len == u32::MAX {
            // Convention shared with the FFI unknown-length path.
            return decompress(compressed);
        }
        let out = decompress_with_limit(compressed, expected_len as usize)?;
        if out.len() != expected_len as usize {
            return Err(OmnizipError::LengthMismatch {
                codec: CodecId::LZFSE,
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

    fn capabilities(&self) -> crate::codecs::Capabilities {
        crate::codecs::Capabilities {
            min_level: LEVEL_MIN,
            max_level: LEVEL_MAX,
            // LzfseStreamingEncoder / LzfseStreamingDecoder.
            streaming: true,
            parallel_batch: true,
            has_static_dictionary: false,
            content_type_aware: false,
            approx_throughput_mbps: 150,
        }
    }
}

/// LZFSE encoder workspace per 1 MiB chunk: the match/literal buffers
/// (3 × 10 000 u32 + 40 000 u8) and the two 16 384 × 4 u32 hash-history
/// tables (≈ 700 KiB), plus the streaming chunk buffer.
const ENCODE_WORKSPACE_BYTES: usize = 2 * 1024 * 1024;
/// LZFSE decoder workspace: the bounded history window (256 KiB) plus the
/// max literal buffer (40 KiB) and FSE frequency tables.
const DECODE_WORKSPACE_BYTES: usize = 512 * 1024;

/// LZFSE memory budget: input + output + one 1 MiB chunk's match-finder
/// and hash-history workspace (scaled down for inputs below one chunk).
impl crate::codecs::MemoryBudget for LzfseCodec {
    fn estimated_compress_memory(&self, input_len: usize, _level: CompressionLevel) -> usize {
        let workspace =
            ENCODE_WORKSPACE_BYTES.min(input_len.saturating_div(4).saturating_add(64 * 1024));
        input_len
            .saturating_add(input_len / 2)
            .saturating_add(workspace)
            .saturating_add(4096)
    }

    fn estimated_decompress_memory(&self, original_len: usize) -> usize {
        original_len
            .saturating_add(DECODE_WORKSPACE_BYTES)
            .saturating_add(4096)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_round_trip() {
        let c = compress(b"").unwrap();
        assert_eq!(c, b"bvx$");
        assert_eq!(decompress(&c).unwrap(), b"");
    }

    #[test]
    fn tiny_input_uses_uncompressed_block() {
        let c = compress(b"hello").unwrap();
        assert_eq!(&c[..4], b"bvx-");
        assert_eq!(decompress(&c).unwrap(), b"hello");
    }

    #[test]
    fn small_input_uses_lzvn_block() {
        let text = b"The quick brown fox jumps over the lazy dog. ".repeat(12)[..500].to_vec();
        let c = compress(&text).unwrap();
        assert_eq!(&c[..4], b"bvxn");
        assert_eq!(decompress(&c).unwrap(), text);
    }

    #[test]
    fn compressed_block_round_trip() {
        let mut data = Vec::new();
        for i in 0..4000 {
            data.extend_from_slice(
                format!("line {i:04}: the quick brown fox jumps over the lazy dog\n").as_bytes(),
            );
        }
        let c = compress(&data).unwrap();
        assert_eq!(&c[..4], b"bvx2");
        assert_eq!(decompress(&c).unwrap(), data);
    }

    #[test]
    fn deterministic_and_level_identical() {
        let data = b"deterministic lzfse payload ".repeat(1000);
        let a = compress(&data).unwrap();
        let b = compress(&data).unwrap();
        assert_eq!(a, b);
        let codec = LzfseCodec;
        for level in 0..=9 {
            let out = codec.compress(&data, CompressionLevel::new(level)).unwrap();
            assert_eq!(out, a, "level {level}");
            let plain = codec
                .decompress(&out, u32::try_from(data.len()).unwrap())
                .unwrap();
            assert_eq!(plain, data);
        }
        assert!(matches!(
            codec.compress(&data, CompressionLevel::new(10)),
            Err(OmnizipError::LevelOutOfRange { .. })
        ));
    }

    #[test]
    fn malformed_inputs_are_rejected() {
        assert!(decompress(&[]).is_err());
        assert!(decompress(b"bvx$").map(|v| v.is_empty()).unwrap());
        assert!(decompress(b"nope").is_err());
        assert!(decompress(b"bvx-").is_err());
        assert!(decompress(b"bvx$\x00\x01").is_ok()); // trailing bytes ignored
        let good = compress(&b"hello world".repeat(100)).unwrap();
        assert!(decompress(&good[..good.len() - 4]).is_err());
        assert!(decompress_with_limit(&good, 10).is_err());
    }
}
