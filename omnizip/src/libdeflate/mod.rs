//! omnizip-libdeflate — pure-Rust libdeflate-compatible DEFLATE codec.
//!
//! Full in-house implementation of RFC 1951 (DEFLATE) encode + decode.
//! No delegation to `miniz_oxide` — the encoder and decoder are both
//! pure Rust, built from the spec.
//!
//! ## Components
//!
//! - **Encoder** ([`deflate`]): stored blocks (BTYPE=0) for small
//!   inputs, LZ77 + fixed-Huffman (BTYPE=1) for inputs ≥ 128 bytes.
//!   Hash-chain match finder with lazy look-ahead.
//! - **Decoder** ([`inflate`]): full RFC 1951 inflate supporting
//!   stored, fixed-Huffman, and dynamic-Huffman block types.
//!   Canonical Huffman table builder, LSB-first bit reader with
//!   zero-padded refill.
//! - **Wire format**: output wrapped in zlib (RFC 1950) header +
//!   adler32 trailer. Decodable by `gzip -d`, `zlib.decompress`,
//!   and any other zlib-aware tool.
//!
//! ## Why a separate crate?
//!
//! `omnizip-deflate` wraps `miniz_oxide`. `omnizip-libdeflate`
//! exists as a separate crate because:
//!
//! 1. **Different codec id.** `DeflateCodec = 0x0005`,
//!    `LibdeflateCodec = 0x000B`.
//! 2. **Different optimisation target.** `miniz_oxide` prioritises
//!    small binary size; this crate prioritises implementation
//!    independence and correctness-by-construction.
//! 3. **OCP.** Adding a new codec = new crate + one `register()`.
//!
//! ## Wire format
//!
//! Standard RFC 1951 DEFLATE. The codec is byte-compatible with
//! `gzip -d`, `zlib.decompress`, and any other DEFLATE decoder. The
//! "libdeflate-compatible" label refers to the implementation
//! strategy (faster Huffman, refill-heavy bit reader), not a new
//! wire format.
//!
//! ## Why a separate crate?
//!
//! `omnizip-deflate` wraps `miniz_oxide` and exposes its own
//! `DeflateCodec`. `omnizip-libdeflate` exists as a separate crate
//! because:
//!
//! 1. **Different codec id.** `DeflateCodec = 0x0005`,
//!    `LibdeflateCodec = 0x000B`. `LimniFS` uses the id to route
//!    decode traffic to the fastest available implementation.
//! 2. **Different optimisation target.** `miniz_oxide` prioritises
//!    small binary size; libdeflate prioritises decode speed. The
//!    two have different trade-offs and shouldn't share an
//!    implementation.
//! 3. **OCP.** Adding a new codec should be a new crate + one
//!    `register()` call, not edits to an existing crate.

#![forbid(unsafe_code)]
#![warn(clippy::pedantic)]

pub mod deflate;
pub mod deflate_dynamic;
pub mod deflate_lz77;
pub mod inflate;
pub mod streaming;

pub use streaming::{raw_deflate_reader, RawDeflateReader, RawDeflateStreamingDecoder};

use crate::codecs::{Codec, CodecId, CompressionLevel, OmnizipError};

/// Libdeflate-compatible DEFLATE codec.
///
/// Currently delegates to `miniz_oxide` (Phase 1 skeleton). See the
/// [crate-level docs](self) for the roadmap.
#[derive(Clone, Copy, Debug, Default)]
pub struct LibdeflateCodec;

impl LibdeflateCodec {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl Codec for LibdeflateCodec {
    fn id(&self) -> CodecId {
        CodecId::LIBDEFLATE
    }

    fn name(&self) -> &'static str {
        "libdeflate"
    }

    /// Reads/writes the DEFLATE wire format (RFC 1951) — an
    /// alternative implementation of `CodecId::DEFLATE`, selectable
    /// via [`CodecRegistry::codec_for_format`](omnizip::codecs::CodecRegistry::codec_for_format).
    fn wire_format(&self) -> CodecId {
        CodecId::DEFLATE
    }

    fn impl_name(&self) -> &'static str {
        "libdeflate"
    }

    fn compress(&self, plaintext: &[u8], level: CompressionLevel) -> Result<Vec<u8>, OmnizipError> {
        // Level 0 is zlib's "no compression": stored blocks only.
        if level.as_u8() == 0 {
            let stream = deflate::deflate_stored(plaintext)?;
            let mut out = wrap_zlib_raw(&stream);
            out.extend_from_slice(&adler32(plaintext).to_be_bytes());
            return Ok(out);
        }
        // The zlib trailer is the ADLER-32 OF THE UNCOMPRESSED DATA
        // (RFC 1950 §2.2) — adler over the compressed stream made
        // every strict decoder reject our output.
        let plaintext_adler = adler32(plaintext);
        let stream = deflate_wire(plaintext, level.as_u8())?;
        let mut out = wrap_zlib_raw(&stream);
        out.extend_from_slice(&plaintext_adler.to_be_bytes());
        Ok(out)
    }

    fn decompress(&self, compressed: &[u8], expected_len: u32) -> Result<Vec<u8>, OmnizipError> {
        let expected_us = usize::try_from(expected_len).map_err(|_| OmnizipError::Corrupt {
            codec: CodecId::LIBDEFLATE,
            reason: format!("expected_len {expected_len} exceeds usize"),
        })?;

        // Strip zlib wrapper if present (2-byte header + 4-byte adler32
        // trailer), then run the in-house RFC 1951 inflate. The
        // miniz_oxide fallback was removed once the in-house decoder
        // round-tripped every fixture (TODO 136).
        let raw = strip_zlib_wrapper(compressed);
        let decoded =
            inflate::inflate(raw, expected_us).map_err(|e| OmnizipError::DecodeFailed {
                codec: CodecId::LIBDEFLATE,
                reason: format!("inflate failed: {e}"),
            })?;
        if decoded.len() != expected_us {
            return Err(OmnizipError::LengthMismatch {
                codec: CodecId::LIBDEFLATE,
                expected: expected_len,
                actual: decoded.len(),
            });
        }
        Ok(decoded)
    }

    fn capabilities(&self) -> crate::codecs::Capabilities {
        crate::codecs::Capabilities {
            min_level: 0,
            max_level: 9,
            // RawDeflateStreamingDecoder + DeflateStreamingEncoder.
            streaming: true,
            parallel_batch: true,
            has_static_dictionary: false,
            content_type_aware: false,
            approx_throughput_mbps: 120,
        }
    }
}

/// Estimated peak memory for a one-shot libdeflate encode of `input_len`
/// bytes at `level`, shared with [`crate::deflate::DeflateCodec`].
///
/// `deflate_wire` holds the LZ77 token stream (≤ 1 token/byte at 4 B), the
/// match-finder chain table (4 B/input byte), hash-head tables (128 KiB
/// for the hash-chain finder; 384 KiB for the HC hash3/hash4 tables at
/// levels ≥ 5), and up to three candidate outputs (dynamic, fixed and
/// stored, ≈ 3 × input). Level 0 emits stored blocks only.
pub(crate) fn estimated_compress_memory(input_len: usize, level: u8) -> usize {
    if level == 0 {
        return input_len
            .saturating_add(input_len / 128)
            .saturating_add(4096);
    }
    let tables = if level.min(9) >= 5 {
        384 * 1024
    } else {
        128 * 1024
    };
    input_len
        .saturating_mul(11)
        .saturating_add(tables)
        .saturating_add(4096)
}

/// Estimated peak memory for a libdeflate inflate of `original_len` bytes:
/// the output buffer plus the 32 KiB history window and Huffman tables.
pub(crate) fn estimated_decompress_memory(original_len: usize) -> usize {
    original_len.saturating_add(64 * 1024).saturating_add(4096)
}

impl crate::codecs::MemoryBudget for LibdeflateCodec {
    fn estimated_compress_memory(&self, input_len: usize, level: CompressionLevel) -> usize {
        estimated_compress_memory(input_len, level.as_u8())
    }

    fn estimated_decompress_memory(&self, original_len: usize) -> usize {
        estimated_decompress_memory(original_len)
    }
}

/// Strip a zlib wrapper (RFC 1950) if present, returning a slice
/// containing just the raw DEFLATE stream.
///
/// Zlib wrapper layout:
/// - 2-byte header: CMF + FLG (CM=8, CINFO=7 typical).
/// - 4-byte adler32 trailer.
fn strip_zlib_wrapper(data: &[u8]) -> &[u8] {
    // Zlib header is 2 bytes; CMF & 0x0F should be 8 (deflate).
    // CMF & 0xF0 = CINFO << 4; CINFO ≤ 7 for window size ≤ 32K.
    if data.len() >= 6 {
        let cmf = data[0];
        let flg = data[1];
        let cm = cmf & 0x0F;
        let cinfo = (cmf >> 4) & 0x0F;
        if cm == 8 && cinfo <= 7 {
            // Verify CMF + FLG is a multiple of 31 (RFC 1950 §2.2).
            if (u16::from(cmf) * 256 + u16::from(flg)) % 31 == 0 {
                return &data[2..data.len() - 4];
            }
        }
    }
    // Not zlib; assume raw DEFLATE.
    data
}

/// Wrap a raw DEFLATE stream in a zlib header + adler32 trailer
/// (RFC 1950). The result is decodable by `gzip -d`, Python's
/// `zlib.decompress`, and any other zlib-aware tool.
/// The raw RFC 1951 wire pick shared by every entry point: levels 1-4
/// use the zlib-style greedy/lazy tiers, levels 5-9 use libdeflate's
/// lazy / lazy2 parser (hash3 singleton + hash4 chains, per-block
/// minimum match length); the dynamic writer splits blocks with
/// libdeflate's observation-based heuristic. The smallest of dynamic /
/// fixed / stored emission wins.
fn deflate_wire(plaintext: &[u8], level: u8) -> Result<Vec<u8>, OmnizipError> {
    let tier = level.min(9);
    let mut best: Option<Vec<u8>> = None;
    let mut pick = |candidate: Option<Vec<u8>>| {
        if let Some(c) = candidate {
            match &best {
                None => best = Some(c),
                Some(prev) if c.len() < prev.len() => best = Some(c),
                _ => {}
            }
        }
    };
    // One LZ77 parse feeds both the dynamic- and fixed-Huffman
    // candidates (previously each re-ran the match finder).
    let mut observed_blocks: Option<Vec<usize>> = None;
    let tokens = if plaintext.len() >= 32 {
        if tier >= 5 {
            let (tokens, ends) = deflate_lz77::collect_tokens_libdeflate_with_blocks(
                plaintext,
                &deflate_lz77::libdeflate_params_for_level(tier),
            );
            observed_blocks = Some(ends);
            tokens
        } else {
            deflate_lz77::collect_tokens_with(plaintext, &deflate_lz77::params_for_level(tier))
        }
    } else {
        Vec::new()
    };
    pick(if let Some(ends) = observed_blocks.as_deref() {
        deflate_dynamic::deflate_dynamic_huffman_from_tokens_with_blocks(&tokens, ends)?
    } else {
        deflate_dynamic::deflate_dynamic_huffman_from_tokens(&tokens)?
    });
    pick(if plaintext.len() >= deflate_lz77::LZ77_MIN_INPUT {
        Some(deflate_lz77::deflate_fixed_huffman_from_tokens(
            plaintext.len(),
            &tokens,
        )?)
    } else {
        None
    });
    pick(Some(deflate::deflate_stored(plaintext)?));
    best.ok_or_else(|| OmnizipError::EncodeFailed {
        codec: CodecId::LIBDEFLATE,
        reason: "no wire candidate".into(),
    })
}

/// Compress to a RAW RFC 1951 stream (no zlib wrapper) — the format
/// the Ruby gem's Deflate algorithm and the ZIP/GZIP containers use.
///
/// # Errors
///
/// See [`LibdeflateCodec::compress`].
pub fn compress_raw(plaintext: &[u8], level: u8) -> Result<Vec<u8>, OmnizipError> {
    deflate_wire(plaintext, level)
}

/// Inflate a RAW RFC 1951 stream of unknown length.
///
/// The hint only sizes the first allocation; inflate's expansion cap
/// (1032× the input) is unreachable by valid streams, so there is no
/// retry ladder to grow through.
///
/// # Errors
///
/// [`omnizip::codecs::OmnizipError::Corrupt`] on malformed input.
pub fn decompress_raw_unknown_len(compressed: &[u8]) -> Result<Vec<u8>, OmnizipError> {
    let hint = (compressed.len() * 6).max(64);
    inflate::inflate(compressed, hint)
}

/// Inflate a possibly-zlib-wrapped stream of unknown length (the
/// wrapper is stripped when present, raw streams pass through).
///
/// # Errors
///
/// [`omnizip::codecs::OmnizipError::Corrupt`] on malformed input.
pub fn decompress_zlib_unknown_len(compressed: &[u8]) -> Result<Vec<u8>, OmnizipError> {
    decompress_raw_unknown_len(strip_zlib_wrapper(compressed))
}

/// Zlib wrapper: 2-byte header + the RAW deflate stream (the caller
/// appends the adler32 of the UNCOMPRESSED data).
fn wrap_zlib_raw(deflate_stream: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(deflate_stream.len() + 6);
    // CMF: CM=8 (deflate), CINFO=7 (32K window) → 0x78.
    // FLG: 0x9C = (CMF * 256 + FLG) % 31 == 0 with FCHECK.
    out.push(0x78);
    out.push(0x9C);
    out.extend_from_slice(deflate_stream);
    out
}

/// Compute the Adler-32 checksum of `data` (RFC 1950 §9).
fn adler32(data: &[u8]) -> u32 {
    const MOD_ADLER: u32 = 65521;
    let mut a: u32 = 1;
    let mut b: u32 = 0;
    for &byte in data {
        a = (a + u32::from(byte)) % MOD_ADLER;
        b = (b + a) % MOD_ADLER;
    }
    (b << 16) | a
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_basic() {
        let input = b"the quick brown fox jumps over the lazy dog ".to_vec();
        let compressed = LibdeflateCodec
            .compress(&input, CompressionLevel::default())
            .expect("compress");
        let decompressed = LibdeflateCodec
            .decompress(&compressed, input.len() as u32)
            .expect("decompress");
        assert_eq!(decompressed, input);
    }

    #[test]
    fn codec_id_is_reserved_slot() {
        assert_eq!(LibdeflateCodec.id(), CodecId::LIBDEFLATE);
        assert_eq!(LibdeflateCodec.name(), "libdeflate");
    }

    /// Levels 1/6/9 must produce distinct, size-monotone outputs that
    /// all round-trip (zlib's tier structure: 1-3 greedy, 4-9 lazy).
    #[test]
    fn level_tiers_are_distinct_monotone_and_round_trip() {
        // Mixed corpus-in-miniature: text, long runs, binary noise —
        // gives every tier something different to find.
        let mut input: Vec<u8> = b"the quick brown fox jumps over the lazy dog. "
            .iter()
            .cycle()
            .take(20_000)
            .copied()
            .collect();
        input.extend_from_slice(&vec![0u8; 5_000]);
        input.extend((0..10_000u32).map(|i| i.wrapping_mul(2_654_435_761) as u8));

        let mut sizes = Vec::new();
        for lv in [1u8, 6, 9] {
            let c = LibdeflateCodec
                .compress(&input, CompressionLevel::new(lv))
                .expect("compress");
            let d = LibdeflateCodec
                .decompress(&c, input.len() as u32)
                .unwrap_or_else(|e| panic!("decompress at level {lv}: {e:?}"));
            assert_eq!(d, input, "round trip at level {lv}");
            sizes.push((lv, c.len()));
        }
        assert!(
            sizes[0].1 > sizes[2].1,
            "level 1 must compress worse than level 9: {sizes:?}"
        );
        assert!(
            sizes[0].1 >= sizes[1].1 && sizes[1].1 >= sizes[2].1,
            "sizes must be monotone: {sizes:?}"
        );
        // Distinct parse tiers, not just distinct emission.
        let t1 = deflate_lz77::collect_tokens_with(&input, &deflate_lz77::params_for_level(1));
        let t9 = deflate_lz77::collect_tokens_with(&input, &deflate_lz77::params_for_level(9));
        assert_ne!(t1, t9, "greedy and lazy tiers must parse differently");
    }

    /// Level 0 is zlib's stored tier: valid stream, zero LZ77.
    #[test]
    fn level_zero_is_stored() {
        let input = b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_vec();
        let c0 = LibdeflateCodec
            .compress(&input, CompressionLevel::new(0))
            .expect("compress");
        let d = LibdeflateCodec
            .decompress(&c0, input.len() as u32)
            .expect("decompress");
        assert_eq!(d, input);
        // Stored never beats LZ77 on compressible input.
        let c1 = LibdeflateCodec
            .compress(&input, CompressionLevel::new(1))
            .expect("compress");
        assert!(c1.len() < c0.len());
    }

    #[test]
    fn round_trip_empty() {
        let compressed = LibdeflateCodec
            .compress(b"", CompressionLevel::default())
            .expect("compress empty");
        let decompressed = LibdeflateCodec
            .decompress(&compressed, 0)
            .expect("decompress empty");
        assert!(decompressed.is_empty());
    }

    /// Nightly-fuzz artifact `crash-bd732f6...` (deflate_round_trip):
    /// level-6 compress of these bytes must decode back.
    #[test]
    fn round_trip_fuzz_artifact_bd732f6() {
        #[rustfmt::skip]
        let input: &[u8] = &[
            0x01,0x00,0x08,0x00,0x7e,0x00,0x4f,0x00,0xff,0xfe,0xfa,0x00,0x87,0xff,0x00,0x28,
            0x00,0x00,0x7a,0x00,0x4f,0x78,0x00,0x00,0xff,0x00,0xfb,0x7a,0xff,0x3b,0x80,0xfe,
            0x51,
        ];
        let compressed = LibdeflateCodec
            .compress(input, CompressionLevel::new(6))
            .expect("compress");
        let decompressed = LibdeflateCodec
            .decompress(&compressed, input.len() as u32)
            .expect("decompress");
        assert_eq!(decompressed, input);
    }
}
