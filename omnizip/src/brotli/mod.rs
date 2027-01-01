//! Pure-Rust Brotli codec (RFC 7932) — no external dependencies.
//!
//! Encoder: vendored from upstream brotli crate (BSD-3-Clause),
//! adapted to use our own alloc module. Produces Huffman-coded
//! Brotli streams at quality 0-11.
//!
//! Decoder: from-scratch implementation handling uncompressed
//! metablocks. Huffman-coded decode is being extended incrementally.

#![forbid(unsafe_code)]
#![warn(clippy::pedantic)]

// Active modules (used by the Codec trait implementation).
pub mod compress_fragment;
pub mod decoder;
pub mod decoder_full;
pub mod dict_encoder;
pub mod dictionary;
pub mod encoder;
pub mod fast_encoder;
pub mod from_spec_encoder;
pub mod prefix;
pub mod static_codes;
pub(crate) mod window;

// Archived modules: the original from-scratch encoder (encoder.rs,
// huffman.rs, commands.rs, encoder_error.rs) and the table-based
// Huffman port (huffman_lookup.rs) are superseded by fast_encoder.rs
// (q=0/1 two-pass) and compress_fragment.rs (q=2..6 one-pass).
// The files are retained as reference but not compiled.
// To re-enable: add `pub mod encoder;` etc.

use crate::codecs::{Capabilities, Codec, CodecId, CompressionLevel, OmnizipError};

/// Error returned when a bounded Brotli decode would exceed `max_output`.
pub(crate) const OUTPUT_LIMIT_ERROR: &str = "brotli: output exceeds the max_output limit";

/// Decode a Brotli stream (RFC 7932) without an output ceiling.
pub use decoder::{decode, decode_with_limit};

/// Decode a Brotli stream, mapping malformed-input failures to
/// [`OmnizipError`].
///
/// # Errors
///
/// Returns [`OmnizipError::DecodeFailed`] on malformed or truncated input.
pub fn decompress(compressed: &[u8]) -> Result<Vec<u8>, OmnizipError> {
    decompress_inner(compressed, None)
}

/// Decode a Brotli stream, refusing to produce more than `max_output`
/// bytes. Decoding aborts as soon as the next metablock or copy would
/// exceed the cap, before it allocates or appends past the limit.
///
/// # Errors
///
/// Returns [`OmnizipError::DecodeFailed`] on malformed or truncated
/// input, or when the output would exceed `max_output`.
pub fn decompress_with_limit(
    compressed: &[u8],
    max_output: usize,
) -> Result<Vec<u8>, OmnizipError> {
    decompress_inner(compressed, Some(max_output))
}

fn decompress_inner(compressed: &[u8], max_output: Option<usize>) -> Result<Vec<u8>, OmnizipError> {
    let decoded = match max_output {
        Some(cap) => decoder::decode_with_limit(compressed, cap),
        None => decoder::decode(compressed),
    }
    .map_err(|e| OmnizipError::DecodeFailed {
        codec: CodecId::BROTLI,
        reason: format!("brotli decode failed: {e}"),
    })?;
    Ok(decoded)
}

/// Brotli quality 11 (the reference encoder's maximum).
const DEFAULT_QUALITY: i32 = 11;

/// Default window size hint (4 MiB, the brotli CLI default). The
/// from-spec encoder emits WBITS=24 when `window_size` is omitted.
pub const DEFAULT_WINDOW_SIZE: u8 = 22;

/// Minimum legal Brotli window size (per RFC 7932).
pub const MIN_WINDOW_SIZE: u8 = 10; // 1 KB

/// Maximum supported window size: RFC 7932 streams use WBITS <= 24
/// (16 MiB); 25..=30 use the RFC 7932 large-window extension.
pub const MAX_WINDOW_SIZE: u8 = 30; // 1 GiB (large-window extension)

/// Brotli input mode: hints the encoder about content type. Different
/// modes use different prefix-code tables.
///
/// Currently a no-op since our encoder only emits uncompressed
/// metablocks. Once Huffman coding lands, the mode will select
/// which prefix-code tables to use.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BrotliMode {
    /// Generic content (default).
    #[default]
    Generic,
    /// UTF-8 text — favours context-model assignments for ASCII.
    Text,
    /// Font data — optimised for OTF/TTF byte patterns.
    Font,
}

/// User-tunable Brotli encoder options.
///
/// All fields are optional; `Default` produces the same output as
/// [`BrotliCodec::compress`] at `CompressionLevel::default()`.
///
/// The from-spec encoder emits WBITS=24 (16 MiB) by default for every
/// quality. `window_size` 25..=30 selects the RFC 7932 large-window
/// extension (14-bit WBITS header with the large-window flag, full
/// `(1 << window_size) - 16` backward-distance window, and the
/// large-window distance-code alphabet, decodable by standard
/// `brotli -d`). Option combinations the encoder cannot honour are
/// rejected with an explicit error rather than silently ignored:
///
/// - `window_size`: rejected with `LevelOutOfRange` outside 10..=30,
///   and with `Unsupported` for 10..=23 (only 24 and the large-window
///   values 25..=30 are emitted).
/// - `mode`: `Text`/`Font` are rejected with `Unsupported` (the encoder
///   uses a single generic context model).
/// - `custom_dictionary`: rejected with `Unsupported`.
///
/// ```rust
/// use omnizip::brotli::{BrotliCodec, BrotliOptions};
/// use omnizip::codecs::Codec;
///
/// let opts = BrotliOptions {
///     quality: Some(11),
///     window_size: Some(24),       // the encoder's emitted window
///     ..BrotliOptions::default()
/// };
/// let input = b"hello world".repeat(1000);
/// let bytes = BrotliCodec::new().compress_with_options(&input, opts).unwrap();
/// ```
#[derive(Debug, Clone, Copy, Default)]
pub struct BrotliOptions<'a> {
    /// Quality 0..=11. `None` uses level from `CompressionLevel` (default 11).
    /// `Some(1)` is the two-pass fast tier; `BROTLI_TP_BAND=1` extends the
    /// fast q1-class band to q2–q9 (q1-class speed at q1-class ratio).
    pub quality: Option<i32>,
    /// Window size as `log2(bytes)` (24, or 25..=30 for the RFC 7932
    /// large-window extension). `None` emits WBITS=24 (16 MiB).
    pub window_size: Option<u8>,
    /// Input content hint. `Default` is `Generic`.
    pub mode: BrotliMode,
    /// Custom dictionary (a.k.a. shared dictionary). The encoder will
    /// treat `dictionary` as already-decoded history at position 0,
    /// allowing matches against its content. Caller and decoder must
    /// agree on the same dictionary or decompression will fail.
    pub custom_dictionary: Option<&'a [u8]>,
}

/// Brotli codec.
///
/// Maps `CompressionLevel` (0–22) to Brotli quality (0–11) via
/// `level.as_u8().min(11)`. Callers that want a specific Brotli
/// quality should pass `CompressionLevel::new(quality)`.
///
/// ## Level mapping
///
/// | CompressionLevel | Brotli quality | Use case |
/// |------------------|----------------|----------|
/// | 1 (= `fastest`)  | 1              | max speed |
/// | 5                | 5              | competitive (LimniFS profile) |
/// | 6 (= `default`)  | 6              | balanced |
/// | 11               | 11             | max ratio |
/// | 22 (= `best`)    | 11 (clamped)   | max ratio |
pub struct BrotliCodec;

impl BrotliCodec {
    /// Construct a `BrotliCodec`.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// Compress using the from-spec encoder (RFC 7932 from scratch, no
    /// vendored code). Produces Huffman-coded metablocks for inputs that
    /// benefit from compression, falling back to an uncompressed metablock
    /// when Huffman coding would be larger. Useful when callers need a
    /// guaranteed from-spec output path.
    #[must_use]
    pub fn compress_from_spec(&self, plaintext: &[u8]) -> Vec<u8> {
        from_spec_encoder::compress(plaintext)
    }

    /// Compress with explicit user-tunable options.
    ///
    /// # Errors
    ///
    /// Returns [`OmnizipError::LevelOutOfRange`] for an out-of-range quality
    /// or window size, and [`OmnizipError::Unsupported`] for options the
    /// from-spec encoder cannot honour (non-24 window sizes, non-generic
    /// modes, custom dictionaries).
    pub fn compress_with_options(
        &self,
        plaintext: &[u8],
        options: BrotliOptions<'_>,
    ) -> Result<Vec<u8>, OmnizipError> {
        let quality = options.quality.unwrap_or(DEFAULT_QUALITY);
        if !(0..=11).contains(&quality) {
            return Err(OmnizipError::LevelOutOfRange {
                codec: CodecId::BROTLI,
                level: u8::try_from(quality).unwrap_or(u8::MAX),
                min: 0,
                max: 11,
            });
        }
        if let Some(window_size) = options.window_size {
            if !(MIN_WINDOW_SIZE..=MAX_WINDOW_SIZE).contains(&window_size) {
                return Err(OmnizipError::LevelOutOfRange {
                    codec: CodecId::BROTLI,
                    level: window_size,
                    min: MIN_WINDOW_SIZE,
                    max: MAX_WINDOW_SIZE,
                });
            }
            if window_size != from_spec_encoder::WINDOW_BITS && !(25..=30).contains(&window_size) {
                return Err(OmnizipError::unsupported(
                    CodecId::BROTLI,
                    format!(
                        "window_size {window_size} is not emitted by the from-spec encoder (it emits 24 or large-window 25..=30)"
                    ),
                ));
            }
        }
        if options.mode != BrotliMode::Generic {
            return Err(OmnizipError::unsupported(
                CodecId::BROTLI,
                format!(
                    "mode {:?} context/prefix selection is not implemented; use BrotliMode::Generic",
                    options.mode
                ),
            ));
        }
        if options.custom_dictionary.is_some() {
            return Err(OmnizipError::unsupported(
                CodecId::BROTLI,
                "custom_dictionary history is not implemented by the encoder",
            ));
        }
        let window_bits = options
            .window_size
            .unwrap_or(from_spec_encoder::WINDOW_BITS);
        Ok(from_spec_encoder::compress_with_quality_and_window(
            plaintext,
            quality,
            window_bits,
        ))
    }
}

impl Codec for BrotliCodec {
    fn id(&self) -> CodecId {
        CodecId::BROTLI
    }
    fn name(&self) -> &'static str {
        "brotli"
    }
    fn compress(&self, plaintext: &[u8], level: CompressionLevel) -> Result<Vec<u8>, OmnizipError> {
        let q = i32::from(level.as_u8().min(11));
        Ok(from_spec_encoder::compress_with_quality(plaintext, q))
    }
    fn decompress(&self, compressed: &[u8], expected_len: u32) -> Result<Vec<u8>, OmnizipError> {
        let expected_us = usize::try_from(expected_len).map_err(|_| OmnizipError::Corrupt {
            codec: CodecId::BROTLI,
            reason: format!("expected_len {expected_len} exceeds usize"),
        })?;
        let decoded = decoder::decode_with_limit(compressed, expected_us).map_err(|e| {
            // A stream that expands past `expected_len` is a length mismatch
            // (the historical post-decode behaviour); the limit stopped it
            // early before the full expansion was materialised.
            if e.contains("max_output limit") {
                OmnizipError::LengthMismatch {
                    codec: CodecId::BROTLI,
                    expected: expected_len,
                    actual: expected_us.saturating_add(1),
                }
            } else {
                OmnizipError::DecodeFailed {
                    codec: CodecId::BROTLI,
                    reason: format!("brotli decode failed: {e}"),
                }
            }
        })?;
        if decoded.len() != expected_us {
            return Err(OmnizipError::LengthMismatch {
                codec: CodecId::BROTLI,
                expected: expected_len,
                actual: decoded.len(),
            });
        }
        Ok(decoded)
    }

    fn default_fast_level(&self) -> u8 {
        1
    }
    fn default_balanced_level(&self) -> u8 {
        5
    }
    fn default_max_ratio_level(&self) -> u8 {
        11
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            min_level: 0,
            max_level: 11,
            streaming: false, // TODO 251: streaming impl pending
            parallel_batch: true,
            has_static_dictionary: true,
            content_type_aware: true,
            approx_throughput_mbps: 50,
        }
    }
}

/// Brotli memory budget: input + output + match-finder hash tables.
/// Match finder uses `dict_size` (~16 MB at WBITS=24) + chain of
/// 4 bytes per position + 1<<hash_log hash table.
impl crate::codecs::MemoryBudget for BrotliCodec {
    fn estimated_compress_memory(
        &self,
        input_len: usize,
        level: crate::codecs::CompressionLevel,
    ) -> usize {
        let q = level.as_u8().min(11);
        // hash_log scales with quality.
        let hash_log: u32 = if q <= 1 {
            15
        } else if q <= 5 {
            17
        } else {
            18
        };
        let hash_table = (1usize << hash_log) * 4;
        // Match-finder prev array: dict_size u32 entries.
        let prev_array = 16 * 1024 * 1024;
        // Dictionary hash table (one-time init, ~3 MB shared via OnceLock).
        // We count it once per call conservatively.
        let dict_hash = 3 * 1024 * 1024;
        input_len
            .saturating_add(input_len / 2)
            .saturating_add(hash_table)
            .saturating_add(prev_array)
            .saturating_add(dict_hash)
    }

    fn estimated_decompress_memory(&self, original_len: usize) -> usize {
        // Decode writes into one output buffer; Huffman tables and the
        // distance ring are KB-scale.
        original_len.saturating_add(64 * 1024).saturating_add(4096)
    }
}

/// The default quality used when callers don't specify one.
#[must_use]
pub fn default_quality() -> i32 {
    DEFAULT_QUALITY
}

#[cfg(test)]
#[allow(clippy::cast_possible_truncation)]
mod tests {
    use super::*;

    #[test]
    fn compress_produces_output() {
        let data = b"The quick brown fox jumps over the lazy dog. ".repeat(200);
        let compressed = BrotliCodec
            .compress(&data, CompressionLevel::new(11))
            .expect("compress");
        // Verify output is smaller than input (actual compression)
        assert!(
            compressed.len() < data.len(),
            "compressed {} should be < input {}",
            compressed.len(),
            data.len()
        );
    }

    #[test]
    fn compress_is_deterministic() {
        let data = b"deterministic brotli round-trip".repeat(50);
        let a = BrotliCodec
            .compress(&data, CompressionLevel::new(11))
            .expect("first");
        let b = BrotliCodec
            .compress(&data, CompressionLevel::new(11))
            .expect("second");
        assert_eq!(a, b, "compression must be deterministic");
    }

    #[test]
    fn options_validate_and_affect_output() {
        let data = b"The quick brown fox jumps over the lazy dog. ".repeat(50);
        let default = BrotliCodec
            .compress_with_options(&data, BrotliOptions::default())
            .expect("default options");
        let explicit = BrotliCodec
            .compress_with_options(
                &data,
                BrotliOptions {
                    quality: Some(11),
                    window_size: Some(24),
                    ..BrotliOptions::default()
                },
            )
            .expect("explicit defaults");
        assert_eq!(default, explicit);
        assert_eq!(decoder::decode(&explicit).unwrap(), data);

        let q5 = BrotliCodec
            .compress_with_options(
                &data,
                BrotliOptions {
                    quality: Some(5),
                    ..BrotliOptions::default()
                },
            )
            .expect("q5");
        assert_eq!(decoder::decode(&q5).unwrap(), data);
        assert_ne!(q5, default, "quality must affect output");

        let out_of_range = BrotliCodec.compress_with_options(
            &data,
            BrotliOptions {
                quality: Some(12),
                ..BrotliOptions::default()
            },
        );
        assert!(matches!(
            out_of_range,
            Err(OmnizipError::LevelOutOfRange { .. })
        ));
        let bad_window = BrotliCodec.compress_with_options(
            &data,
            BrotliOptions {
                window_size: Some(9),
                ..BrotliOptions::default()
            },
        );
        assert!(matches!(
            bad_window,
            Err(OmnizipError::LevelOutOfRange { .. })
        ));
        let unsupported_window = BrotliCodec.compress_with_options(
            &data,
            BrotliOptions {
                window_size: Some(20),
                ..BrotliOptions::default()
            },
        );
        assert!(matches!(
            unsupported_window,
            Err(OmnizipError::Unsupported { .. })
        ));
        let text_mode = BrotliCodec.compress_with_options(
            &data,
            BrotliOptions {
                mode: BrotliMode::Text,
                ..BrotliOptions::default()
            },
        );
        assert!(matches!(text_mode, Err(OmnizipError::Unsupported { .. })));
        let dict = BrotliCodec.compress_with_options(
            &data,
            BrotliOptions {
                custom_dictionary: Some(b"dictionary"),
                ..BrotliOptions::default()
            },
        );
        assert!(matches!(dict, Err(OmnizipError::Unsupported { .. })));
    }

    #[test]
    fn large_window_options_emit_extension_header() {
        let data = b"The quick brown fox jumps over the lazy dog. ".repeat(120);
        for window_size in [25u8, 26, 30] {
            let opts = BrotliOptions {
                quality: Some(11),
                window_size: Some(window_size),
                ..BrotliOptions::default()
            };
            let out = BrotliCodec
                .compress_with_options(&data, opts)
                .expect("large-window encode");
            let (hdr, _) = decoder::parse_frame_header(&out, 0).expect("header");
            assert_eq!(hdr.window_bits, window_size);
            assert!(hdr.large_window);
            assert_eq!(decoder::decode(&out).expect("decode"), data);
            assert_eq!(
                out,
                BrotliCodec
                    .compress_with_options(&data, opts)
                    .expect("deterministic")
            );
        }
        let too_big = BrotliCodec.compress_with_options(
            &data,
            BrotliOptions {
                window_size: Some(31),
                ..BrotliOptions::default()
            },
        );
        assert!(matches!(too_big, Err(OmnizipError::LevelOutOfRange { .. })));
    }

    #[test]
    fn rejects_truncated_input() {
        let result = BrotliCodec.decompress(b"\x00\x00\x00", 100);
        assert!(result.is_err());
    }

    #[test]
    fn rejects_huffman_coded_metablock() {
        // A byte stream with the Huffman-coded flag pattern (not
        // uncompressed) should be rejected by the decoder until the
        // Huffman-coded path lands with TODO 151.
        // ISLAST=0, MNIBBLES=0, MLEN=1 (16 bits), IS_UNCOMPRESSED=0.
        // Bit layout LSB-first:
        //   bit 0 = WBITS=0
        //   bit 1 = ISLAST=0
        //   bits 2,3 = MNIBBLES=0,0
        //   bits 4-19 = MLEN=0 (16 bits LSB first: 0)
        //   bit 20 = IS_UNCOMPRESSED=0
        //   bit 21 = reserved=0
        // = byte 0 = 0, byte 1 = 0, byte 2 bits 0-5 = 0
        let stream = [0u8; 4];
        let result = BrotliCodec.decompress(&stream, 100);
        assert!(result.is_err());
    }

    #[test]
    fn rejects_truncated_stream_instead_of_spinning() {
        // Nightly fuzz timeout artifact (issue #908): a truncated
        // Huffman metablock declaring mlen=45057 whose commands keep
        // emitting zero-length dictionary transforms must error out
        // once the bitstream is exhausted, not spin forever.
        let input = [
            0x00u8, 0x00, 0x0b, 0x00, 0x54, 0x7a, 0x52, 0x0c, 0x12, 0x2c, 0x2c,
        ];
        let decoded = decoder::decode(&input);
        assert!(decoded.is_err(), "truncated stream must not decode");
        let result = BrotliCodec.decompress(&input, 65536);
        assert!(result.is_err());
    }
}
