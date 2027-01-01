//! omnizip-zpaq — omnizip's ZPAQ context-mixing archival codec.
//!
//! Four prediction models (order-0, order-1, order-2 byte-context, and a
//! match model) are combined via an adaptive logistic mixer
//! ([`mixer::Mixer`]) that drives the binary arithmetic coder. The
//! container format wraps the coded bitstream with an 11-byte header
//! carrying the magic, version, model configuration id, and
//! uncompressed size.
//!
//! This is omnizip's own codec and wire format (`ZPAQ\0` container): it
//! is **not** wire-compatible with the third-party `zpaq` 7.15 CLI
//! format (`zPQ` streams / journaling archives) and does not read or
//! emit those streams. Interop with the reference zpaq tool is out of
//! scope (omnizip#900): omnizip's `zpaq` is the format this crate
//! defines and ships.
//!
//! ## Public API
//!
//! - [`compress`] / [`decompress`] — free functions operating on byte slices.
//! - [`ZpaqCodec`] — implements the [`omnizip::codecs::Codec`] trait so the
//!   codec can be registered with a `CodecRegistry`.
//!
//! ## Determinism
//!
//! The codec is fully deterministic: identical inputs produce byte-
//! identical outputs, regardless of machine, Rust version, or run order.
//! This is required by omnizip-rs's content-addressed-storage consumer
//! (`LimniFS`, where `DropId = BLAKE3(plaintext)`).
//!
//! ## Compression level
//!
//! The codec accepts levels 0..=9 and maps them to model portfolios:
//!
//! | Level | Portfolio | Models                                            |
//! |-------|-----------|---------------------------------------------------|
//! | 0..=2 | `Fast`    | order-0, order-1, match (3 models)                |
//! | 3..=5 | `Default` | + order-2, run-length (5 models)                  |
//! | 6..=9 | `Best`    | + order-3 (6 models, the legacy configuration)    |
//!
//! Higher levels trade encode speed for ratio. Decode reconstructs
//! the same portfolio from the container header.

#![forbid(unsafe_code)]
#![warn(clippy::pedantic)]

pub mod arithmetic;
pub mod container;
pub mod mixer;
pub mod model;

use crate::codecs::{Codec, CodecId, CompressionLevel, OmnizipError};

pub use container::{
    compress_container, compress_container_with_portfolio, decompress_container,
    decompress_container_with_limit,
};
pub use model::Portfolio;

/// Errors specific to the omnizip-zpaq codec.
#[derive(Debug)]
pub enum ZpaqError {
    /// Container header is malformed.
    Container(container::ContainerError),
}

impl std::fmt::Display for ZpaqError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Container(e) => write!(f, "zpaq container error: {e}"),
        }
    }
}

impl std::error::Error for ZpaqError {}

/// Compress `input` into a ZPAQ container.
///
/// Deterministic and allocation-bounded by the input size.
#[must_use]
pub fn compress(input: &[u8]) -> Vec<u8> {
    compress_container(input)
}

/// Decompress a ZPAQ container produced by [`compress`].
///
/// This entry point has no output ceiling; callers decoding untrusted
/// data should prefer [`decompress_with_limit`] (or the `Codec` trait's
/// `expected_len`, which is enforced as a hard ceiling).
///
/// # Errors
///
/// Returns [`ZpaqError::Container`] on malformed input.
pub fn decompress(compressed: &[u8]) -> Result<Vec<u8>, ZpaqError> {
    decompress_container(compressed).map_err(ZpaqError::Container)
}

/// Decompress a ZPAQ container produced by [`compress`], refusing to
/// produce more than `max_output` bytes.
///
/// The container header records the exact uncompressed size. It is
/// checked before any decoding or output allocation, so a stream that
/// declares more than `max_output` bytes is rejected immediately with
/// [`container::ContainerError::OutputLimitExceeded`] and cannot grow an
/// unbounded output buffer.
///
/// # Errors
///
/// Returns [`ZpaqError::Container`] on malformed input or when the
/// declared output would exceed `max_output`.
pub fn decompress_with_limit(compressed: &[u8], max_output: usize) -> Result<Vec<u8>, ZpaqError> {
    decompress_container_with_limit(compressed, max_output).map_err(ZpaqError::Container)
}

/// ZPAQ codec implementing [`Codec`].
///
/// # Codec id
///
/// The task specification requested id `0x0B`, but that value is already
/// assigned to `LIBDEFLATE` in `omnizip-codecs::CodecId`. We use the next
/// free id `0x000D` to avoid a collision. Update the `CodecId` constant
/// here (and in `omnizip-codecs`) if a different assignment is desired.
pub struct ZpaqCodec;

/// ZPAQ codec identifier. See [`ZpaqCodec`] for the rationale.
///
/// Note: this is defined locally because `omnizip-codecs` does not yet
/// export a `ZPAQ` constant. When the constant is added upstream, replace
/// this with `CodecId::ZPAQ`.

/// Supported compression-level range for Phase 2. The single model
/// portfolio produces identical output for any level in this range; future
/// phases may select between portfolios.
const LEVEL_MIN: u8 = 0;
const LEVEL_MAX: u8 = 9;

impl Codec for ZpaqCodec {
    fn id(&self) -> CodecId {
        CodecId::ZPAQ
    }

    fn name(&self) -> &'static str {
        "zpaq"
    }

    fn compress(&self, plaintext: &[u8], level: CompressionLevel) -> Result<Vec<u8>, OmnizipError> {
        let lvl = level.as_u8();
        if lvl > LEVEL_MAX {
            return Err(OmnizipError::LevelOutOfRange {
                codec: CodecId::ZPAQ,
                level: lvl,
                min: LEVEL_MIN,
                max: LEVEL_MAX,
            });
        }
        // Map level → portfolio. Higher levels use more sub-models.
        let portfolio = Portfolio::from_level(lvl);
        Ok(compress_container_with_portfolio(plaintext, portfolio))
    }

    fn decompress(&self, compressed: &[u8], expected_len: u32) -> Result<Vec<u8>, OmnizipError> {
        let expected_us = usize::try_from(expected_len).map_err(|_| OmnizipError::Corrupt {
            codec: CodecId::ZPAQ,
            reason: format!("expected_len {expected_len} exceeds usize"),
        })?;
        // `expected_len` is a hard output ceiling: the container's
        // declared size is rejected before decoding when it would exceed
        // it. The declared size is the exact output length the decoder
        // would produce, so surface it as the historical LengthMismatch.
        let out =
            decompress_container_with_limit(compressed, expected_us).map_err(|e| match e {
                container::ContainerError::OutputLimitExceeded { declared, limit: _ } => {
                    OmnizipError::LengthMismatch {
                        codec: CodecId::ZPAQ,
                        expected: expected_len,
                        actual: usize::try_from(declared).unwrap_or(usize::MAX),
                    }
                }
                other => OmnizipError::DecodeFailed {
                    codec: CodecId::ZPAQ,
                    reason: other.to_string(),
                },
            })?;
        if out.len() != expected_us {
            return Err(OmnizipError::LengthMismatch {
                codec: CodecId::ZPAQ,
                expected: expected_len,
                actual: out.len(),
            });
        }
        Ok(out)
    }

    fn capabilities(&self) -> crate::codecs::Capabilities {
        crate::codecs::Capabilities {
            min_level: LEVEL_MIN,
            max_level: LEVEL_MAX,
            streaming: false,
            parallel_batch: true,
            has_static_dictionary: false,
            content_type_aware: false,
            approx_throughput_mbps: 1,
        }
    }
}

/// ZPAQ memory budget: the context-model tables plus the input and output
/// buffers. `Fast` keeps only the dense order-0/1 counters (≈ 8 KiB);
/// `Default` adds the order-2 `HashMap` and `Best` the order-3 + word
/// maps, whose entries grow with distinct contexts (~32/64 B per input
/// byte respectively before the mixer).
impl crate::codecs::MemoryBudget for ZpaqCodec {
    fn estimated_compress_memory(&self, input_len: usize, level: CompressionLevel) -> usize {
        let per_input = match level.as_u8() {
            0..=2 => 4,
            3..=5 => 32,
            _ => 64,
        };
        input_len
            .saturating_add(input_len / 2)
            .saturating_add(input_len.saturating_mul(per_input))
            .saturating_add(256 * 1024)
    }

    fn estimated_decompress_memory(&self, original_len: usize) -> usize {
        original_len
            .saturating_add(original_len.saturating_mul(32))
            .saturating_add(256 * 1024)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_empty() {
        let c = compress(b"");
        let d = decompress(&c).expect("decompress");
        assert_eq!(d, b"");
    }

    #[test]
    fn round_trip_single_byte() {
        let c = compress(b"X");
        let d = decompress(&c).expect("decompress");
        assert_eq!(d, b"X");
    }

    #[test]
    fn round_trip_text() {
        let text = b"The quick brown fox jumps over the lazy dog. ".repeat(50);
        let c = compress(&text);
        let d = decompress(&c).expect("decompress");
        assert_eq!(d, text);
        assert!(c.len() < text.len(), "expected compression");
    }

    #[test]
    fn round_trip_binary() {
        let data: Vec<u8> = (0..1024).map(|i| (i * 7) as u8).collect();
        let c = compress(&data);
        let d = decompress(&c).expect("decompress");
        assert_eq!(d, data);
    }

    #[test]
    fn round_trip_ff_runs() {
        // Carry stress: long runs of 0xFF and 0x00 alternating.
        let mut data = Vec::new();
        for _ in 0..10 {
            data.extend_from_slice(&[0xFF; 256]);
            data.extend_from_slice(&[0x00; 256]);
            data.extend_from_slice(&[0xFF; 128]);
        }
        let c = compress(&data);
        let d = decompress(&c).expect("decompress");
        assert_eq!(d, data);
    }

    #[test]
    fn compresses_text_smaller_than_input() {
        let text = b"all good coders write tests, and all good tests cover code. ".repeat(40);
        let c = compress(&text);
        assert!(
            c.len() < text.len(),
            "ratio {:.3}: {} -> {}",
            c.len() as f64 / text.len() as f64,
            text.len(),
            c.len()
        );
    }

    #[test]
    fn round_trip_source_code_snippet() {
        // Real source code: varied byte distribution with mild repetition.
        let code = b"// Diverse source code stresses order-0/order-1 models.\n\
fn quicksort<T: Ord>(slice: &mut [T]) {\n    if slice.len() <= 1 { return; }\n    let pivot = partition(slice);\n    let (left, right) = slice.split_at_mut(pivot);\n    quicksort(left);\n    quicksort(&mut right[1..]);\n}\n\
fn partition<T: Ord>(slice: &mut [T]) -> usize {\n    let len = slice.len();\n    let pivot = len - 1;\n    let mut i = 0;\n    for j in 0..pivot {\n        if slice[j] <= slice[pivot] {\n            slice.swap(i, j);\n            i += 1;\n        }\n    }\n    slice.swap(i, pivot);\n    i\n}\n".repeat(4);
        let c = compress(&code);
        let d = decompress(&c).expect("decompress");
        assert_eq!(d, code);
        // Should achieve meaningful compression on real source code.
        assert!(
            c.len() < code.len(),
            "expected compression, got ratio {:.3}",
            c.len() as f64 / code.len() as f64
        );
    }

    #[test]
    fn round_trip_diverse_prose() {
        // Non-repetitive English prose — the regime Phase 2 targets.
        let prose = b"The art of compression lies in exploiting redundancy. \
Where bytes repeat, simple dictionary coders excel. Where statistical \
structure dominates, context models predict the next symbol from its \
neighbours. Arithmetic coding then converts each prediction into a \
fraction of a bit, approaching the entropy bound. Mixing several \
models, each sensitive to a different kind of regularity, sharpens \
the prediction further: an order-0 model captures marginal frequencies, \
order-1 captures bigram structure, and a match model exploits long \
repetitions. Logistic combination in the log-odds domain lets these \
diverse estimates add constructively.";
        let c = compress(prose);
        let d = decompress(&c).expect("decompress");
        assert_eq!(d, prose);
        assert!(
            c.len() < prose.len(),
            "phase2 should still compress diverse prose"
        );
    }

    #[test]
    fn determinism_same_input_same_output() {
        let text = b"deterministic compression is required for content addressing";
        let c1 = compress(text);
        let c2 = compress(text);
        assert_eq!(c1, c2, "non-deterministic output");
    }

    /// Sanity: Phase 2 ratio on the standard test text should beat the
    /// Phase 1 ratio (single order-2 model). The acceptance target is
    /// "better than ~53%" as called out in the task brief.
    #[test]
    fn phase2_ratio_beats_phase1_baseline_on_source_code() {
        // Real source code is the failure mode for Phase 1 (~53% reported).
        let code = b"fn main() {\n    let data = vec![1, 2, 3, 4, 5];\n    for x in &data {\n        println!(\"{}\", x);\n    }\n}\n\
struct Point { x: i32, y: i32 }\n\
impl Point {\n    fn new(x: i32, y: i32) -> Self { Self { x, y } }\n    fn distance(&self, other: &Self) -> f64 {\n        let dx = (self.x - other.x) as f64;\n        let dy = (self.y - other.y) as f64;\n        (dx * dx + dy * dy).sqrt()\n    }\n}\n".repeat(6);

        let c = compress(&code);
        let _ = decompress(&c).expect("decompress"); // round-trip sanity

        // Phase 1 baseline (reproduced here for direct comparison).
        let mut enc = crate::zpaq::arithmetic::ArithmeticEncoder::new();
        let mut m1 = crate::zpaq::model::Order2Model::new();
        for &b in &code {
            m1.encode_byte(b, &mut enc);
        }
        let phase1_bytes = enc.finish();

        let ratio_p1 = phase1_bytes.len() as f64 / code.len() as f64;
        let ratio_p2 = (c.len() - crate::zpaq::container::HEADER_LEN) as f64 / code.len() as f64;
        eprintln!(
            "source code: phase1 ratio {:.4} ({} payload bytes); \
phase2 ratio {:.4} ({} payload bytes, {} total)",
            ratio_p1,
            phase1_bytes.len(),
            ratio_p2,
            c.len() - crate::zpaq::container::HEADER_LEN,
            c.len()
        );
        assert!(
            ratio_p2 < ratio_p1,
            "phase2 ({ratio_p2:.4}) should beat phase1 ({ratio_p1:.4}) on source code"
        );
    }

    #[test]
    fn codec_trait_round_trip() {
        let codec = ZpaqCodec;
        let data = b"codec trait round trip".repeat(20);
        let compressed = codec
            .compress(&data, CompressionLevel::default())
            .expect("compress");
        let decompressed = codec
            .decompress(&compressed, data.len() as u32)
            .expect("decompress");
        assert_eq!(decompressed, data);
    }

    #[test]
    fn codec_trait_rejects_out_of_range_level() {
        let codec = ZpaqCodec;
        let result = codec.compress(b"x", CompressionLevel::new(LEVEL_MAX + 1));
        assert!(matches!(
            result,
            Err(OmnizipError::LevelOutOfRange { level, .. }) if level == LEVEL_MAX + 1
        ));
    }

    #[test]
    fn codec_trait_rejects_truncated_input() {
        let codec = ZpaqCodec;
        let result = codec.decompress(b"ZPA", 10);
        assert!(result.is_err());
    }

    #[test]
    fn codec_trait_rejects_length_mismatch() {
        let codec = ZpaqCodec;
        let data = b"hello";
        let compressed = codec
            .compress(data, CompressionLevel::default())
            .expect("compress");
        let wrong_len = data.len() as u32 + 1;
        let result = codec.decompress(&compressed, wrong_len);
        assert!(matches!(
            result,
            Err(OmnizipError::LengthMismatch { expected, actual, .. })
                if expected == wrong_len && actual == data.len()
        ));
    }

    /// Higher levels must use more sub-models and produce different
    /// (smaller-or-equal) output than lower levels. See proposal
    /// `zpaq-level-portfolios.md`.
    #[test]
    fn higher_levels_use_more_models() {
        let codec = ZpaqCodec;
        let data = b"The quick brown fox jumps over the lazy dog. ".repeat(50);
        let fast = codec
            .compress(&data, CompressionLevel::new(1))
            .expect("level 1 (Fast)");
        let best = codec
            .compress(&data, CompressionLevel::new(9))
            .expect("level 9 (Best)");
        // Output must differ — different portfolios produce different bits.
        assert_ne!(
            fast, best,
            "Fast and Best portfolios must produce different output"
        );
        // Both must round-trip via the matching decoder.
        let dec_fast = codec
            .decompress(&fast, data.len() as u32)
            .expect("decode fast");
        let dec_best = codec
            .decompress(&best, data.len() as u32)
            .expect("decode best");
        assert_eq!(dec_fast, data);
        assert_eq!(dec_best, data);
    }

    /// Portfolio config ids round-trip through the container header.
    #[test]
    fn portfolio_config_ids_round_trip() {
        let data = b"portfolio round trip test";
        for portfolio in [Portfolio::Fast, Portfolio::Default, Portfolio::Best] {
            let c = compress_container_with_portfolio(data, portfolio);
            let d = decompress_container(&c).expect("decompress");
            assert_eq!(d, data, "portfolio {:?} round-trip failed", portfolio);
        }
    }

    /// Best portfolio should compress repetitive text at least as well
    /// as Fast (more models never hurt on long inputs).
    #[test]
    fn best_beats_fast_on_repetitive_text() {
        let data = b"the quick brown fox jumps over the lazy dog ".repeat(200);
        let fast = compress_container_with_portfolio(&data, Portfolio::Fast);
        let best = compress_container_with_portfolio(&data, Portfolio::Best);
        assert!(
            best.len() <= fast.len(),
            "Best ({} B) should beat or match Fast ({} B) on repetitive text",
            best.len(),
            fast.len()
        );
    }

    #[test]
    fn decompress_with_limit_exact_limit_succeeds() {
        let data = b"bounded zpaq decode payload ".repeat(20);
        let compressed = compress(&data);
        assert_eq!(
            decompress_with_limit(&compressed, data.len()).expect("exact limit"),
            data
        );
        assert_eq!(
            decompress_container_with_limit(&compressed, data.len()).expect("exact limit"),
            data
        );
    }

    #[test]
    fn decompress_with_limit_one_below_fails_early() {
        let data = b"bounded zpaq decode payload ".repeat(20);
        let compressed = compress(&data);
        let err = decompress_with_limit(&compressed, data.len() - 1).unwrap_err();
        assert!(
            matches!(
                err,
                ZpaqError::Container(container::ContainerError::OutputLimitExceeded {
                    declared,
                    limit,
                }) if declared == data.len() as u32 && limit == data.len() - 1
            ),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn hostile_declared_size_rejected_before_decode() {
        // Header claims 1 GiB of output with a 1-byte body. With the
        // declared-size guard the bounded decoder rejects it immediately
        // instead of pre-allocating or decoding toward the claimed size.
        let mut hostile = Vec::new();
        hostile.extend_from_slice(container::MAGIC);
        hostile.push(container::VERSION);
        hostile.push(container::CONFIG_ID_MULTIMODEL);
        hostile.extend_from_slice(&(1u32 << 30).to_le_bytes());
        hostile.push(0);
        let err = decompress_with_limit(&hostile, 4096).unwrap_err();
        assert!(
            matches!(
                err,
                ZpaqError::Container(container::ContainerError::OutputLimitExceeded {
                    declared,
                    limit,
                }) if declared == 1 << 30 && limit == 4096
            ),
            "unexpected error: {err:?}"
        );
        // A 1-byte body with a ceiling at the declared size must still
        // abort once the body is exhausted rather than decode 1 MiB of
        // phantom zeros inside the cap.
        let mut short_body = Vec::new();
        short_body.extend_from_slice(container::MAGIC);
        short_body.push(container::VERSION);
        short_body.push(container::CONFIG_ID_MULTIMODEL);
        short_body.extend_from_slice(&(1u32 << 20).to_le_bytes());
        short_body.push(0);
        let err = decompress_with_limit(&short_body, 1 << 20).unwrap_err();
        assert!(
            matches!(
                err,
                ZpaqError::Container(container::ContainerError::TruncatedBody)
            ),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn codec_trait_expected_len_is_hard_ceiling() {
        let codec = ZpaqCodec;
        let data = vec![b'A'; 8 * 1024];
        let compressed = codec
            .compress(&data, CompressionLevel::default())
            .expect("compress");
        // Smaller ceiling: rejected from the declared size, not after
        // decoding 8 KiB.
        let err = codec.decompress(&compressed, 1024).unwrap_err();
        assert!(
            matches!(
                err,
                OmnizipError::LengthMismatch {
                    expected: 1024,
                    actual: 8192,
                    ..
                }
            ),
            "unexpected error: {err:?}"
        );
        // Larger ceiling: decode succeeds bounded, then reports mismatch.
        let err = codec
            .decompress(&compressed, data.len() as u32 + 1)
            .unwrap_err();
        assert!(
            matches!(
                err,
                OmnizipError::LengthMismatch {
                    expected,
                    actual: 8192,
                    ..
                } if expected == data.len() as u32 + 1
            ),
            "unexpected error: {err:?}"
        );
    }
}
