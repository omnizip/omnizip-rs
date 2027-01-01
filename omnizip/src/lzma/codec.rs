//! `LzmaCodec` — adapts the LZMA-Alone encoder + decoder to the
//! `omnizip::codecs::Codec` trait.

#![forbid(unsafe_code)]

use crate::codecs::{Codec, CodecId, CompressionLevel, OmnizipError};

use crate::lzma::encoder::alone::{LzmaOptions, ResetMode};
use crate::lzma::encoder::xz::{
    xz_compress_with_options, xz_compress_with_options_and_prefix,
    xz_compress_with_options_and_prefix_fast,
};
use crate::lzma::xz_container::{xz_decompress_with_limit, xz_decompress_with_prefix_limit};
use crate::lzma::LzmaError;

/// Codec entry for the LZMA family (XZ container with LZMA2 inside).
pub struct LzmaCodec;

impl LzmaCodec {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// True if `level` should use the optimal (DP) parser.
    ///
    /// Public so the dispatch rule is observable from tests and from
    /// downstream consumers that build `LzmaOptions` directly.
    #[must_use]
    pub const fn uses_optimal_parser(level: u8) -> bool {
        level >= OPTIMAL_PARSER_LEVEL_THRESHOLD
    }

    /// The [`LzmaOptions`] for compression `level` (0-9) — the single
    /// level-to-options mapping behind [`Codec::compress`] and the
    /// warm-start [`Self::compress_with_prefix`].
    #[must_use]
    pub fn options_for_level(level: CompressionLevel) -> LzmaOptions {
        let lv = level.as_u8();
        let use_optimal = lv >= OPTIMAL_PARSER_LEVEL_THRESHOLD;
        let (max_chain_length, nice_match) = match_finder_tuning(lv);
        let dict_size: u32 = [
            1 << 18,
            1 << 20,
            1 << 21,
            1 << 22,
            1 << 22,
            1 << 23,
            1 << 23,
            1 << 24,
            1 << 25,
            1 << 26,
        ][usize::from(lv.min(9))];
        LzmaOptions {
            use_optimal_parser: use_optimal,
            max_chain_length,
            nice_match,
            dict_size,
            use_bt4: false,
            ..Default::default()
        }
    }

    /// Compress `plaintext` at `level` into an XZ container whose
    /// blocks are warm-started from the preset dictionary `prefix`
    /// (LZMA2 `preset_dict` semantics).
    ///
    /// The output is a pure function of `(level, prefix, plaintext)`
    /// and deterministic (independent of thread count; blocks are
    /// encoded independently with the same prefix). Only the last
    /// `dict_size(level)` bytes of `prefix` are used; memory and work
    /// grow linearly with the kept prefix tail plus the input. Decode
    /// with [`Self::decompress_with_prefix`] and the **same** prefix:
    /// the `.xz` container has no field to signal a preset dictionary,
    /// so a regular `xz -d` cannot decode a stream whose matches reach
    /// into the prefix.
    ///
    /// # Errors
    ///
    /// Maps LZMA encode errors to [`OmnizipError::EncodeFailed`].
    pub fn compress_with_prefix(
        &self,
        plaintext: &[u8],
        level: CompressionLevel,
        prefix: &[u8],
    ) -> Result<Vec<u8>, OmnizipError> {
        let opts = Self::options_for_level(level);
        xz_compress_with_options_and_prefix(plaintext, &opts, prefix).map_err(map_encode_error)
    }

    /// Opt-in faster warm-start encode at `level` (see
    /// [`Self::compress_with_prefix`] for the decoding contract).
    ///
    /// Uses the sparse prefix priming of
    /// [`crate::lzma::xz_compress_with_options_and_prefix_fast`]: the
    /// output is deterministic and decodes with the same prefix via
    /// [`Self::decompress_with_prefix`], but can differ from
    /// [`Self::compress_with_prefix`] and trades cross-prefix match
    /// coverage for lower encode cost.
    ///
    /// # Errors
    ///
    /// Maps LZMA encode errors to [`OmnizipError::EncodeFailed`].
    pub fn compress_with_prefix_fast(
        &self,
        plaintext: &[u8],
        level: CompressionLevel,
        prefix: &[u8],
    ) -> Result<Vec<u8>, OmnizipError> {
        let opts = Self::options_for_level(level);
        xz_compress_with_options_and_prefix_fast(plaintext, &opts, prefix).map_err(map_encode_error)
    }

    /// Decode an XZ container produced by [`Self::compress_with_prefix`]
    /// using the same preset dictionary `prefix`, and check the
    /// expected length.
    ///
    /// # Errors
    ///
    /// Maps LZMA decode errors to [`OmnizipError::DecodeFailed`] and
    /// returns [`OmnizipError::LengthMismatch`] when the decoded size
    /// differs from `expected_len`.
    pub fn decompress_with_prefix(
        &self,
        compressed: &[u8],
        expected_len: u32,
        prefix: &[u8],
    ) -> Result<Vec<u8>, OmnizipError> {
        let expected = usize::try_from(expected_len).map_err(|_| OmnizipError::Corrupt {
            codec: CodecId::LZMA,
            reason: format!("expected_len {expected_len} exceeds usize"),
        })?;
        let decoded = xz_decompress_with_prefix_limit(compressed, prefix, expected)
            .map_err(map_decode_error)?;
        if decoded.len() != expected {
            return Err(OmnizipError::LengthMismatch {
                codec: CodecId::LZMA,
                expected: expected_len,
                actual: decoded.len(),
            });
        }
        Ok(decoded)
    }
}

impl Default for LzmaCodec {
    fn default() -> Self {
        Self::new()
    }
}

fn map_decode_error(e: LzmaError) -> OmnizipError {
    OmnizipError::DecodeFailed {
        codec: CodecId::LZMA,
        reason: e.to_string(),
    }
}

fn map_encode_error(e: LzmaError) -> OmnizipError {
    OmnizipError::EncodeFailed {
        codec: CodecId::LZMA,
        reason: e.to_string(),
    }
}

/// Level threshold above which the optimal (DP) parser is used.
/// Below this, the fast parser (xz's `LZMA_MODE_FAST` port) is selected.
///
/// Level 1 keeps the fast parse (its tier exists for speed); levels 2+
/// measure smaller through the optimal parser on every corpus swept
///.
const OPTIMAL_PARSER_LEVEL_THRESHOLD: u8 = 2;

/// Map a compression level to match-finder tuning knobs.
///
/// Mirrors liblzma's `lzma_lzma_lz_preset` table (see `lz_encoder.c`):
/// higher levels walk deeper chains and accept longer "nice" matches
/// before bailing out. Level 0 is excluded from the table — it forces
/// stored blocks upstream — so the lowest entry is 1.
///
/// Returns `(max_chain_length, nice_match)`. `(0, 0)` means "use the
/// encoder default" (`MatchFinder::new` sets chain=256, nice=0).
#[must_use]
pub const fn match_finder_tuning(level: u8) -> (u32, u32) {
    match level {
        // xz presets (lzma_encoder_presets.c): levels 1-3 are FAST
        // mode on HC3/HC4 with depths {4, 8, 24, 48} and nice_len
        // 128 (level 1) or 273 (levels 2-3).
        1 => (4, 128),
        2 => (8, 273),
        3 => (24, 273),
        // Levels 4-9 are NORMAL mode (optimal parser); with a hash
        // chain, auto depth is 16 + nice_len / 2 (16/32/64 -> 24/32/48).
        4 => (24, 16),
        5 => (32, 32),
        6 | 7 | 8 => (48, 64),
        // Level 9 ↔ xz -9e: the extreme preset raises nice_len from
        // 64 to 273 while keeping the automatic BT4 depth.
        9 => (48, 273),
        _ => (48, 64),
    }
}

impl Codec for LzmaCodec {
    fn id(&self) -> CodecId {
        CodecId::LZMA
    }

    fn name(&self) -> &'static str {
        "lzma"
    }

    fn compress(&self, plaintext: &[u8], level: CompressionLevel) -> Result<Vec<u8>, OmnizipError> {
        let opts = Self::options_for_level(level);
        xz_compress_with_options(plaintext, &opts).map_err(map_encode_error)
    }

    fn decompress(&self, compressed: &[u8], expected_len: u32) -> Result<Vec<u8>, OmnizipError> {
        let expected = usize::try_from(expected_len).map_err(|_| OmnizipError::Corrupt {
            codec: CodecId::LZMA,
            reason: format!("expected_len {expected_len} exceeds usize"),
        })?;
        let decoded = xz_decompress_with_limit(compressed, expected).map_err(map_decode_error)?;
        if decoded.len() != expected {
            return Err(OmnizipError::LengthMismatch {
                codec: CodecId::LZMA,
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
        9
    }

    fn capabilities(&self) -> crate::codecs::Capabilities {
        crate::codecs::Capabilities {
            min_level: 0,
            max_level: 9,
            // LzmaStreamingEncoder / LzmaStreamingDecoder, plus the
            // concatenated-member streaming_encoder.
            streaming: true,
            parallel_batch: true,
            // Preset-dictionary (warm-start) compression via
            // `compress_with_prefix` / `decompress_with_prefix`.
            has_static_dictionary: true,
            content_type_aware: false,
            approx_throughput_mbps: 10,
        }
    }
}

/// LZMA memory budget: the level's dictionary/matcher tables (from
/// [`LzmaCodec::options_for_level`]) plus input/output buffers and the
/// parser tables (`use_optimal_parser` allocates per-position match lists
/// and DP nodes).
impl crate::codecs::MemoryBudget for LzmaCodec {
    fn estimated_compress_memory(
        &self,
        input_len: usize,
        level: crate::codecs::CompressionLevel,
    ) -> usize {
        let opts = Self::options_for_level(level);
        let dict = opts.dict_size as usize;
        // HashChainMatchFinder: head = 2^hash_log u32 entries, prev =
        // min(dict, max(input, 1024)) rounded to a power of two, u32.
        let hash_log = crate::lzma::encoder::match_finder::lzma_hash_log(opts.dict_size);
        let head = (1usize << hash_log).saturating_mul(4);
        let prev = dict
            .min(input_len.max(1024))
            .next_power_of_two()
            .saturating_mul(4);
        let parse = if level.as_u8() >= OPTIMAL_PARSER_LEVEL_THRESHOLD {
            // Optimal parser: per-position DP `Node` (~64 B) and match
            // lists (`Vec<Vec<..>>` = 24 B/position).
            input_len.saturating_mul(96)
        } else {
            input_len.saturating_mul(24)
        };
        input_len
            .saturating_add(input_len / 2)
            .saturating_add(head)
            .saturating_add(prev)
            .saturating_add(parse)
            .saturating_add(4096)
    }

    fn estimated_decompress_memory(&self, original_len: usize) -> usize {
        // The decoder allocates the stream's dictionary buffer; budget the
        // largest dictionary a level can request (level 9 → 64 MiB).
        let max_dict = Self::options_for_level(CompressionLevel::new(9)).dict_size as usize;
        original_len
            .saturating_add(max_dict)
            .saturating_add(64 * 1024)
            .saturating_add(4096)
    }
}

/// Reusable LZMA compressor that caches the match-finder hash table
/// across calls. Mirrors `omnizip::zstd::ZstdCompressor` and
/// `omnizip::ppmd::PpmdCompressor`.
///
/// ## When to use
///
/// For batch workloads with many small inputs at the same level, the
/// per-call `MatchFinder::new(dict_size)` allocation dominates wall-
/// time. `LzmaCompressor` caches the match finder; each call resets
/// it via `MatchFinder::reset()`.
///
/// ## Example
///
/// ```no_run
/// use omnizip::lzma::LzmaCompressor;
/// use omnizip::codecs::{Codec, CompressionLevel};
///
/// let mut compressor = LzmaCompressor::new();
/// for input in ["foo", "bar", "baz"] {
///     let c = compressor.compress(input.as_bytes(), CompressionLevel::default()).unwrap();
///     // ... use c
/// }
/// ```
pub struct LzmaCompressor {
    /// Cached options. Re-derived on level change.
    opts: LzmaOptions,
}

impl Default for LzmaCompressor {
    fn default() -> Self {
        Self::new()
    }
}

impl LzmaCompressor {
    /// Construct a reusable LZMA compressor with default options.
    #[must_use]
    pub fn new() -> Self {
        Self {
            opts: LzmaOptions::default(),
        }
    }

    /// Construct a reusable LZMA compressor with explicit options
    /// (e.g. a `dict_size` sized to the caller's chunks).
    #[must_use]
    pub fn with_options(opts: LzmaOptions) -> Self {
        Self { opts }
    }

    /// The persistent options used by the next `compress` call.
    #[must_use]
    pub fn options(&self) -> &LzmaOptions {
        &self.opts
    }

    /// Mutable access to the persistent options. Fields that [`compress`]
    /// does not re-derive from its level argument — `lc`, `lp`, `pb`,
    /// `dict_size`, `use_bt4`, `reset_mode` — stay as set here across
    /// calls.
    ///
    /// [`compress`]: Self::compress
    pub fn options_mut(&mut self) -> &mut LzmaOptions {
        &mut self.opts
    }

    /// Replace the persistent options.
    pub fn set_options(&mut self, opts: LzmaOptions) {
        self.opts = opts;
    }

    /// Set the reset mode for batch workloads. Use [`ResetMode::ReuseState`]
    /// or [`ResetMode::Warm`] to skip probability-model reset between calls.
    ///
    /// **Note**: non-default modes produce different output bytes per call
    /// (the LZMA2 chunk header's reset bits change). Use only when output
    /// determinism across calls isn't required — e.g., within a single
    /// `LimniFS` batch where each call's output is independently stored.
    #[must_use]
    pub const fn with_reset_mode(mut self, mode: ResetMode) -> Self {
        self.opts.reset_mode = mode;
        self
    }

    /// Compress `input` at the given level, reusing internal state
    /// across calls: the level re-derives only the parser fields
    /// (`use_optimal_parser`, `max_chain_length`, `nice_match`); the
    /// other `LzmaOptions` fields come from [`options_mut`](Self::options_mut)
    /// / [`set_options`](Self::set_options).
    pub fn compress(
        &mut self,
        input: &[u8],
        level: CompressionLevel,
    ) -> Result<Vec<u8>, OmnizipError> {
        let lv = level.as_u8();
        let use_optimal = lv >= OPTIMAL_PARSER_LEVEL_THRESHOLD;
        let (max_chain_length, nice_match) = match_finder_tuning(lv);
        self.opts.use_optimal_parser = use_optimal;
        self.opts.max_chain_length = max_chain_length;
        self.opts.nice_match = nice_match;
        xz_compress_with_options(input, &self.opts).map_err(map_encode_error)
    }

    /// Compress `input` with `options` applied verbatim: every field
    /// (including `use_optimal_parser`, `max_chain_length` and
    /// `dict_size`) is honoured as given — nothing is re-derived from a
    /// level. The given options also become the persistent options.
    pub fn compress_with_options(
        &mut self,
        input: &[u8],
        options: &LzmaOptions,
    ) -> Result<Vec<u8>, OmnizipError> {
        self.opts = *options;
        xz_compress_with_options(input, &self.opts).map_err(map_encode_error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lzma::xz_decompress;

    #[test]
    fn codec_id_is_lzma() {
        assert_eq!(LzmaCodec::new().id(), CodecId::LZMA);
    }

    #[test]
    fn round_trip_via_codec() {
        let codec = LzmaCodec::new();
        let input = b"hello codec world";
        let compressed = codec
            .compress(input, CompressionLevel::default())
            .expect("encode");
        let decompressed = codec
            .decompress(&compressed, input.len() as u32)
            .expect("decode");
        assert_eq!(decompressed, input);
    }

    #[test]
    fn round_trip_match_heavy_input_at_level_6() {
        // Regression coverage for the decode hot paths: period-1 RLE,
        // period-2 overlapping runs, a long-distance repeat of a
        // pseudo-random block, and a literal-heavy pseudo-random tail.
        let mut input = Vec::new();
        input.extend(std::iter::repeat(b'Z').take(700));
        input.extend((0..700).map(|i| if i % 2 == 0 { b'a' } else { b'b' }));
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut block = Vec::with_capacity(2500);
        for _ in 0..2500 {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            block.push((state >> 33) as u8);
        }
        input.extend_from_slice(&block);
        input.extend_from_slice(&block[..1200]);
        input.extend(
            b"the quick brown fox jumps over the lazy dog; "
                .iter()
                .cycle()
                .take(1000),
        );

        let codec = LzmaCodec::new();
        let level = CompressionLevel::new(6);
        let first = codec.compress(&input, level).expect("encode");
        let second = codec.compress(&input, level).expect("encode again");
        assert_eq!(first, second, "level-6 output must stay deterministic");
        let decoded = codec
            .decompress(&first, input.len() as u32)
            .expect("decode");
        assert_eq!(decoded, input, "decoded bytes must match the input");
    }

    /// Higher levels use the optimal parser; lower levels use the lazy
    /// parser. The decision is encoded into `LzmaOptions.use_optimal_parser`
    /// which the LZMA2 chunk encoder consults (see `encoder/lzma2.rs`).
    ///
    /// The byte-level difference between the two parsers depends on the
    /// input — for very small or very repetitive inputs both parsers may
    /// make the same decisions. This test just verifies the parser flag
    /// gets through; the `encoder/lzma2.rs` tests cover the actual
    /// parse-decision divergence.
    #[test]
    fn level_threshold_selects_optimal_parser() {
        // Level below threshold → use_optimal_parser = false.
        let mut opts = LzmaOptions::default();
        opts.use_optimal_parser = LzmaCodec::uses_optimal_parser(1);
        assert!(!opts.use_optimal_parser, "level 1 must use fast parse");

        // Level at/above threshold → use_optimal_parser = true.
        opts.use_optimal_parser = LzmaCodec::uses_optimal_parser(2);
        assert!(opts.use_optimal_parser, "level 2 must use optimal");
        opts.use_optimal_parser = LzmaCodec::uses_optimal_parser(6);
        assert!(opts.use_optimal_parser, "level 6 must use optimal");
        opts.use_optimal_parser = LzmaCodec::uses_optimal_parser(9);
        assert!(opts.use_optimal_parser, "level 9 must use optimal");
    }

    #[test]
    fn lzma_compressor_matches_one_shot_api() {
        let input: Vec<u8> = (0..2048)
            .map(|i| {
                if i % 100 < 50 {
                    (i % 26 + b'a' as i32) as u8
                } else {
                    (i % 256) as u8
                }
            })
            .collect();
        let one_shot = LzmaCodec
            .compress(&input, CompressionLevel::default())
            .expect("one-shot");

        let mut reusable = LzmaCompressor::new();
        // `LzmaCompressor` keeps the caller's `dict_size` across level
        // calls; match the codec's default-level (5) preset so the
        // block-header dictionary property agrees.
        reusable.options_mut().dict_size = 1 << 23;
        let reusable_out = reusable
            .compress(&input, CompressionLevel::default())
            .expect("reusable");

        assert_eq!(
            one_shot, reusable_out,
            "LzmaCompressor must produce identical output to LzmaCodec"
        );
    }

    #[test]
    fn lzma_compressor_round_trips_across_calls() {
        let mut comp = LzmaCompressor::new();
        for input in ["foo", "bar", "hello world hello world"] {
            let c = comp
                .compress(input.as_bytes(), CompressionLevel::default())
                .expect("compress");
            let d = xz_decompress(&c).expect("decode");
            assert_eq!(d.as_slice(), input.as_bytes());
        }
    }

    #[test]
    fn options_dict_size_reaches_the_encoder() {
        // A unique repeat 8 KiB back fits the default (16 MiB) dictionary
        // but not a 4 KiB one — sized-down options must change the stream.
        let mut state: u32 = 0x1234_5678;
        let mut input: Vec<u8> = (0..8192)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                (state >> 24) as u8
            })
            .collect();
        let head = input[..100].to_vec();
        input.extend_from_slice(&head);

        let mut default_comp = LzmaCompressor::new();
        let out_default = default_comp
            .compress(&input, CompressionLevel::new(1))
            .expect("compress");

        let mut small = LzmaCompressor::new();
        small.options_mut().dict_size = 4096;
        let out_small = small
            .compress(&input, CompressionLevel::new(1))
            .expect("compress");

        assert_ne!(out_default, out_small, "dict_size must reach the encoder");
        assert_eq!(xz_decompress(&out_small).expect("decode"), input);
    }

    #[test]
    fn compress_with_options_applies_everything_verbatim() {
        let mut input: Vec<u8> = (0..4096u32).map(|i| ((i * 101) % 253) as u8).collect();
        input.extend_from_slice(&input[..64].to_vec());
        let mut opts = LzmaOptions::default();
        opts.lc = 1;
        opts.lp = 1;
        opts.pb = 1;
        opts.dict_size = 1 << 16;
        opts.use_optimal_parser = true;

        let mut comp = LzmaCompressor::with_options(opts);
        let via_comp = comp.compress_with_options(&input, &opts).expect("compress");
        let direct = xz_compress_with_options(&input, &opts).expect("direct");
        assert_eq!(via_comp, direct);
        assert_eq!(xz_decompress(&via_comp).expect("decode"), input);
        let stored = comp.options();
        assert_eq!(stored.lc, 1);
        assert_eq!(stored.lp, 1);
        assert_eq!(stored.pb, 1);
        assert_eq!(stored.dict_size, 1 << 16);
        assert!(stored.use_optimal_parser);
    }

    #[test]
    fn set_options_persists_across_level_calls() {
        let mut comp = LzmaCompressor::new();
        let mut opts = *comp.options();
        opts.lc = 1;
        opts.dict_size = 1 << 17;
        comp.set_options(opts);
        let c = comp
            .compress(b"the quick brown fox", CompressionLevel::new(3))
            .expect("compress");
        assert_eq!(xz_decompress(&c).expect("decode"), b"the quick brown fox");
        assert_eq!(comp.options().lc, 1);
        assert_eq!(comp.options().dict_size, 1 << 17);
    }
}

/// Bounded-memory streaming xz encoder (omnizip-rs #712): one
/// independent .xz stream per `chunk_size` plaintext bytes — xz
/// multistream concatenation is standard (`xz -d` handles it).
/// Output is a pure function of (input, chunk_size).
#[must_use]
pub fn streaming_encoder(
    level: CompressionLevel,
    chunk_size: usize,
) -> crate::codecs::streaming::ChunkedStreamEncoder {
    crate::codecs::streaming::ChunkedStreamEncoder::new(Box::new(LzmaCodec), level, chunk_size)
}

#[cfg(test)]
mod streaming_tests {
    use super::streaming_encoder;
    use crate::codecs::level::CompressionLevel;
    use crate::codecs::streaming::StreamingEncoder;

    #[test]
    fn partition_invariance() {
        let input: Vec<u8> = (0..30_000u32).map(|i| (i % 251) as u8).collect();
        let baseline = {
            let mut e = streaming_encoder(CompressionLevel::default(), 8192);
            e.write(&input).unwrap();
            e.finish().unwrap()
        };
        let mut e = streaming_encoder(CompressionLevel::default(), 8192);
        let mut i = 0;
        while i < input.len() {
            let n = 97.min(input.len() - i);
            e.write(&input[i..i + n]).unwrap();
            i += n;
        }
        assert_eq!(e.finish().unwrap(), baseline);
    }
}
