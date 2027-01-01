//! Pure-Rust Deflate64 codec — port of omnizip's Ruby reference at
//! `omnizip/lib/omnizip/algorithms/deflate64/` (5 files, 783 LOC).
//!
//! Deflate64 is an extended variant of DEFLATE (ZIP method 9) with a 64 KiB window.
//! The defining differences from RFC 1951 DEFLATE:
//!
//! - **64 KB sliding window** (vs 32 KB)
//! - **Larger match distances** — up to 65 536 (vs 32 768)
//! - Distance code 29 absorbs the entire 32 KB+1 ..= 64 KB range
//!
//! Everything else — canonical Huffman coding, LZ77, the block structure —
//! is shared with standard DEFLATE.
//!
//! This crate implements the [`omnizip::codecs::Codec`] trait so it drops
//! into the omnizip-rs registry. The Phase 1 container format is the Ruby
//! reference's: two serialised Huffman tables followed by the coded
//! bitstream. Standard DEFLATE / zlib compatibility lands in a later phase.
//!
//! # Determinism
//!
//! Identical input + level always produces byte-identical output. The
//! Huffman construction uses stable sort with deterministic tie-breaking;
//! the hash chain is walked in insertion order.

#![forbid(unsafe_code)]
#![warn(clippy::pedantic)]

pub mod constants;
mod container;
pub mod decoder;
pub mod encoder;
pub mod huffman;
pub mod token;
pub mod wire;

pub use decoder::{DecodeError, Decoder};
pub use encoder::{Encoded, Encoder};
pub use huffman::{HuffCode, HuffTable, InverseTable};
pub use token::Token;
pub use wire::{inflate64, inflate64_with_limit};

use crate::codecs::{Codec, CodecId, CompressionLevel, OmnizipError};

/// Minimum supported compression level.
pub const MIN_LEVEL: u8 = 0;
/// Maximum supported compression level.
pub const MAX_LEVEL: u8 = 9;

/// Deflate64 codec. Levels 0–9 are accepted; in Phase 1 the level only
/// selects the match-search aggressiveness indirectly via the encoder's
/// fixed chain length.
pub struct Deflate64Codec;

impl Codec for Deflate64Codec {
    fn id(&self) -> CodecId {
        CodecId::DEFLATE64
    }
    fn name(&self) -> &'static str {
        "deflate64"
    }
    fn compress(&self, plaintext: &[u8], level: CompressionLevel) -> Result<Vec<u8>, OmnizipError> {
        let raw = level.as_u8();
        if !(MIN_LEVEL..=MAX_LEVEL).contains(&raw) {
            return Err(OmnizipError::LevelOutOfRange {
                codec: CodecId::DEFLATE64,
                level: raw,
                min: MIN_LEVEL,
                max: MAX_LEVEL,
            });
        }
        let enc = encoder::Encoder::with_level(raw);
        // Wire emission (task 24): real Deflate64 dynamic block that
        // any reference tool extracts. The legacy container's own
        // streams remain readable via the decompress fallback.
        let (tokens, block_ends) = enc.tokenize_blocks(plaintext);
        Ok(wire::deflate64_compress(plaintext, &tokens, &block_ends))
    }
    fn decompress(&self, compressed: &[u8], expected_len: u32) -> Result<Vec<u8>, OmnizipError> {
        if expected_len == u32::MAX {
            // Convention shared with the FFI unknown-length path.
            return self.decompress_with_limit(compressed, expected_len, usize::MAX);
        }
        let expected_us = usize::try_from(expected_len).map_err(|_| {
            OmnizipError::corrupt(
                CodecId::DEFLATE64,
                format!("expected_len {expected_len} exceeds usize"),
            )
        })?;
        // Expected length is a hard ceiling during decode. Give a
        // zero-byte expectation one byte of headroom: the legacy
        // diagnostics call `decompress(stream, 0)` on malformed streams
        // and expect the structural error (e.g. an invalid length code
        // after a literal) instead of a 0-byte ceiling error. Output
        // remains bounded to one byte.
        let ceiling = expected_us.max(1);
        let out = self.decompress_with_limit(compressed, expected_len, ceiling)?;
        if out.len() != expected_us {
            return Err(OmnizipError::LengthMismatch {
                codec: CodecId::DEFLATE64,
                expected: expected_len,
                actual: out.len(),
            });
        }
        Ok(out)
    }

    fn capabilities(&self) -> crate::codecs::Capabilities {
        crate::codecs::Capabilities {
            min_level: MIN_LEVEL,
            max_level: MAX_LEVEL,
            // No streaming encoder/decoder implementation.
            streaming: false,
            parallel_batch: true,
            has_static_dictionary: false,
            content_type_aware: false,
            approx_throughput_mbps: 40,
        }
    }
}

/// Decode a Deflate64 wire stream, refusing to produce more than
/// `max_output` bytes.
///
/// Stored blocks, literals and matches are checked against the cap
/// before they grow the output, so a decompression bomb fails before
/// allocating past the limit. The `Codec` entry point
/// ([`Deflate64Codec::decompress_with_limit`]) additionally handles the
/// legacy container fallback.
///
/// # Errors
///
/// Returns [`OmnizipError::Corrupt`] on any structural violation or
/// when the output would exceed `max_output`.
pub fn decompress_with_limit(input: &[u8], max_output: usize) -> Result<Vec<u8>, OmnizipError> {
    wire::inflate64_with_limit(input, max_output)
        .map_err(|reason| OmnizipError::corrupt(CodecId::DEFLATE64, reason))
}

/// Deflate64 memory budget: the token stream (8 B/token worst case), the
/// 64 KiB hash-chain / BT4 match-finder tables, the optimal-parse DP
/// arrays per 128 KiB block, and the wire output buffer.
impl crate::codecs::MemoryBudget for Deflate64Codec {
    fn estimated_compress_memory(&self, input_len: usize, _level: CompressionLevel) -> usize {
        input_len.saturating_mul(10).saturating_add(4 * 1024 * 1024)
    }

    fn estimated_decompress_memory(&self, original_len: usize) -> usize {
        // inflate64 output buffer + Huffman tables / 64 KiB history window.
        original_len.saturating_add(128 * 1024).saturating_add(4096)
    }
}

impl Deflate64Codec {
    /// Decode a Deflate64 stream, refusing to produce more than
    /// `max_output` bytes. The wire-format path checks the cap on
    /// every stored block, literal and match; the legacy container
    /// fallback bounds reconstruction to the same cap.
    ///
    /// # Errors
    ///
    /// Same as [`Codec::decompress`], plus an error naming the
    /// `max_output` limit when the stream would exceed it.
    pub fn decompress_with_limit(
        &self,
        compressed: &[u8],
        expected_len: u32,
        max_output: usize,
    ) -> Result<Vec<u8>, OmnizipError> {
        match wire::inflate64_with_limit(compressed, max_output) {
            Ok(out) => Ok(out),
            Err(reason) => {
                if reason.contains("output exceeds the") {
                    return Err(OmnizipError::corrupt(CodecId::DEFLATE64, reason));
                }
                let expected_us = usize::try_from(expected_len).map_err(|_| {
                    OmnizipError::corrupt(
                        CodecId::DEFLATE64,
                        format!("expected_len {expected_len} exceeds usize"),
                    )
                })?;
                if expected_us > max_output {
                    return Err(OmnizipError::corrupt(
                        CodecId::DEFLATE64,
                        format!("output exceeds the {max_output}-byte limit"),
                    ));
                }
                // Legacy container fallback for streams produced before
                // the wire layer existed.
                let (lit_table, dist_table, bitstream) =
                    container::unpack(compressed).map_err(|_| OmnizipError::Corrupt {
                        codec: CodecId::DEFLATE64,
                        reason,
                    })?;
                decoder::Decoder::decode_with_limit(
                    &lit_table,
                    &dist_table,
                    bitstream,
                    expected_us,
                    max_output,
                )
                .map_err(|e| OmnizipError::DecodeFailed {
                    codec: CodecId::DEFLATE64,
                    reason: format!("{e:?}"),
                })
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::cast_possible_truncation)]
mod tests {
    use super::*;

    fn round_trip(data: &[u8]) {
        let compressed = Deflate64Codec
            .compress(data, CompressionLevel::default())
            .expect("compress");
        let decompressed = Deflate64Codec
            .decompress(&compressed, data.len() as u32)
            .expect("decompress");
        assert_eq!(
            decompressed,
            data,
            "round-trip mismatch for input of {} bytes",
            data.len()
        );
    }

    #[test]
    fn round_trip_empty() {
        round_trip(b"");
    }

    #[test]
    fn round_trip_short_text() {
        round_trip(b"Hello, World!");
    }

    #[test]
    fn round_trip_long_text() {
        let data = b"The quick brown fox jumps over the lazy dog. ".repeat(500);
        round_trip(&data);
    }

    #[test]
    fn round_trip_repetitive_pattern() {
        let data = b"Hello, World! ".repeat(100);
        round_trip(&data);
    }

    #[test]
    fn round_trip_binary() {
        let data: Vec<u8> = (0..1024u32).map(|i| (i * 7) as u8).collect();
        round_trip(&data);
    }

    #[test]
    fn round_trip_random_incompressible() {
        // Pseudo-random but deterministic so the test is reproducible.
        // LZ77 rarely finds 3-byte matches in random data, so this exercises
        // the literal-heavy code path.
        let mut state: u32 = 0x1234_5678;
        let data: Vec<u8> = (0..2000)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                (state & 0xFF) as u8
            })
            .collect();
        round_trip(&data);
    }

    #[test]
    fn compresses_repetitive_data() {
        let data = vec![0x41u8; 10_000];
        let compressed = Deflate64Codec
            .compress(&data, CompressionLevel::default())
            .expect("compress");
        assert!(
            compressed.len() < data.len(),
            "expected compression, got {} -> {}",
            data.len(),
            compressed.len()
        );
    }

    #[test]
    fn deterministic_output() {
        let data = b"Lorem ipsum dolor sit amet. ".repeat(200);
        let a = Deflate64Codec
            .compress(&data, CompressionLevel::default())
            .expect("compress");
        let b = Deflate64Codec
            .compress(&data, CompressionLevel::default())
            .expect("compress");
        assert_eq!(a, b, "two compress calls produced different output");
    }

    #[test]
    fn rejects_out_of_range_level() {
        let result = Deflate64Codec.compress(b"x", CompressionLevel::new(10));
        assert!(matches!(
            result,
            Err(OmnizipError::LevelOutOfRange {
                codec: CodecId::DEFLATE64,
                level: 10,
                min: 0,
                max: 9
            })
        ));
    }

    #[test]
    fn rejects_truncated_container() {
        let result = Deflate64Codec.decompress(b"\x00\x00\x00\x01", 100);
        assert!(result.is_err());
    }

    #[test]
    fn decodes_length_code_285_fixture() {
        // 7-Zip oracle: literal 'A' followed by a 65_538-byte match
        // encoded with length code 285 (16 extra bits over base 3).
        let stream = [0x73, 0x1c, 0xfd, 0xff, 0x07, 0x00];
        let out = Deflate64Codec
            .decompress(&stream, 65_539)
            .expect("length 285 decodes");
        assert_eq!(out.len(), 65_539);
        assert!(out.iter().all(|&b| b == b'A'));
    }

    #[test]
    fn malformed_wire_streams_match_ruby_errors() {
        let cases: [(&[u8], &str); 5] = [
            (b"\x07", "block type 3"),
            (b"\x03", "truncated Deflate64 stream"),
            (b"\x01\x01\x00\x00\x00", "LEN/NLEN"),
            (&[0x03, 0x02, 0x00], "distance 1 exceeds"),
            (
                &[0x73, 0x1c, 0x03, 0x00],
                "invalid Deflate64 length code 286",
            ),
        ];
        for (stream, needle) in cases {
            let err = Deflate64Codec.decompress(stream, 0).expect_err(needle);
            assert!(
                err.to_string().contains(needle),
                "expected {needle:?} in {err}"
            );
        }
    }

    #[test]
    fn level_range_accepted() {
        let data = b"round and round and round we go. ".repeat(50);
        for lvl in MIN_LEVEL..=MAX_LEVEL {
            let compressed = Deflate64Codec
                .compress(&data, CompressionLevel::new(lvl))
                .expect("compress");
            let decompressed = Deflate64Codec
                .decompress(&compressed, data.len() as u32)
                .expect("decompress");
            assert_eq!(decompressed, data, "level {lvl} round-trip");
        }
    }

    #[test]
    fn optimal_parse_handles_pathological_inputs() {
        let mut state: u32 = 0x9E37_79B9;
        let random: Vec<u8> = (0..100_000)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                (state & 0xFF) as u8
            })
            .collect();
        let cases: Vec<(&str, Vec<u8>)> = vec![
            ("zeros", vec![0u8; 100_000]),
            (
                "periodic",
                b"abcd".iter().copied().cycle().take(100_000).collect(),
            ),
            (
                "text",
                b"the quick brown fox jumps over the lazy dog. "
                    .iter()
                    .copied()
                    .cycle()
                    .take(100_000)
                    .collect(),
            ),
            ("random", random),
        ];
        for (name, data) in &cases {
            for lvl in [1u8, 6, 9] {
                let compressed = Deflate64Codec
                    .compress(data, CompressionLevel::new(lvl))
                    .expect("compress");
                let out = Deflate64Codec
                    .decompress(&compressed, data.len() as u32)
                    .expect("decompress");
                assert_eq!(&out, data, "{name} level {lvl}");
            }
        }
    }

    #[test]
    fn optimal_levels_are_monotonic_and_deterministic() {
        let mut data = Vec::new();
        data.extend_from_slice(&b"alpha beta gamma delta epsilon.\n".repeat(1000));
        data.extend_from_slice(&vec![0u8; 20_000]);
        data.extend_from_slice(&(0..20_000u32).map(|i| (i % 251) as u8).collect::<Vec<u8>>());
        let l1 = Deflate64Codec
            .compress(&data, CompressionLevel::new(1))
            .unwrap();
        let l6 = Deflate64Codec
            .compress(&data, CompressionLevel::new(6))
            .unwrap();
        let l9 = Deflate64Codec
            .compress(&data, CompressionLevel::new(9))
            .unwrap();
        assert!(l6.len() <= l1.len(), "L6 {} > L1 {}", l6.len(), l1.len());
        assert!(l9.len() <= l6.len(), "L9 {} > L6 {}", l9.len(), l6.len());
        assert_eq!(l6, l9);
        assert_eq!(
            Deflate64Codec.decompress(&l9, data.len() as u32).unwrap(),
            data
        );
    }
}

#[test]
fn decodes_real_deflate64_wire_stream() {
    // Ground truth produced by 7-Zip (`7zz a -mm=Deflate64`), a
    // 172-byte input compressed to 44 bytes — the standing guard for
    // the wire-format layer after the interop probe found the legacy
    // container never matched real Deflate64.
    let member = [
        0xc5, 0xca, 0x49, 0x0d, 0x00, 0x20, 0x0c, 0x04, 0x40, 0x2b, 0xab, 0x03, 0x37, 0x2c, 0xe9,
        0xa3, 0x09, 0x57, 0x68, 0x79, 0xe0, 0x1e, 0x01, 0x15, 0xd0, 0xcc, 0x77, 0x5c, 0xe7, 0x03,
        0xaf, 0xa3, 0xad, 0xb1, 0x8f, 0x98, 0x29, 0xbb, 0x14, 0x54, 0x46, 0xe9, 0xf5, 0x03,
    ];
    let want: Vec<u8> = b"tiny but compressible: abababababababababab"
        .iter()
        .copied()
        .cycle()
        .take(172)
        .collect();
    let out = Deflate64Codec
        .decompress(&member, want.len() as u32)
        .expect("wire stream decodes");
    assert_eq!(out, want);
}
