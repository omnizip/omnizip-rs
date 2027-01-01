//! PPMd7 codec: the 7-Zip-compatible PPMdH model in a container format,
//! implementing the `Codec` trait.
//!
//! ## Container format
//!
//! ```text
//! +--------------------+  5 bytes: b"PPMD\0"
//! | magic              |
//! +--------------------+  1 byte:  max_order (2..=16)
//! | max_order          |
//! +--------------------+  4 bytes LE: arena size in bytes (u32)
//! | mem_size           |
//! +--------------------+  4 bytes LE: uncompressed size (u32)
//! | uncompressed_size  |
//! +--------------------+  variable: 7z-Ppmd7z range-coded bitstream
//! | bitstream          |
//! +--------------------+
//! ```
//!
//! The bitstream is the 7-Zip `Ppmd7z` stream (the 7z PPMd method): for
//! the same order and arena size it is byte-identical to 7-Zip's Ppmd7
//! encoder, and 7-Zip's `Ppmd7z_DecodeSymbol` decodes it directly (the
//! magic distinguishes PPMd7 streams from PPMd8's `b"PPD8\0"`). The arena
//! is sized from the input length the way 7-Zip's Ppmd encoder does it
//! (see [`mem_size_for`]).

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_lossless,
    clippy::cast_precision_loss,
    clippy::doc_markdown
)]

use crate::codecs::{Codec, CodecId, CompressionLevel, OmnizipError};

use super::ppmdh::{Ppmd7, Ppmd7zRangeDec, Ppmd7zRangeEnc, PPMD7_MAX_MEM_SIZE, PPMD7_MIN_MEM_SIZE};
use super::{Ppmd7Error, PPMD7_CODEC_ID, PPMD7_MAGIC};

/// Minimum context order (PPMdH requires at least order 2).
pub const MIN_ORDER: u8 = 2;
/// Maximum context order.
pub const MAX_ORDER: u8 = 16;
/// Default context order when none specified.
pub const DEFAULT_ORDER: u8 = 4;

/// Default memory budget (~80 MB) used by [`compress`] and [`compress_default`].
/// Override with [`compress_with_budget`].
pub const DEFAULT_MEMORY_BUDGET_BYTES: usize = 80 * 1024 * 1024;

/// Header length: magic (5) + order (1) + arena size (4) + size (4).
const HEADER_LEN: usize = 14;

/// Arena size (bytes) for an input of `input_len` bytes under `budget`:
/// the 7-Zip `PpmdEncoder` rule — start from the budget, and when a
/// sixteenth of it exceeds the input, shrink to the smallest power of
/// two `2^i` (`i` in `16..32`) whose sixteenth covers the input. The
/// result is clamped to [`PPMD7_MIN_MEM_SIZE`]`..=`[`PPMD7_MAX_MEM_SIZE`]
/// and rounded down to a multiple of 4.
#[must_use]
pub fn mem_size_for(input_len: usize, budget: usize) -> u32 {
    let max = PPMD7_MAX_MEM_SIZE as usize;
    let mut mem = budget.clamp(PPMD7_MIN_MEM_SIZE as usize, max);
    if mem / 16 > input_len {
        for i in 16..32u32 {
            let m = 1usize << i;
            if input_len <= m / 16 {
                if mem > m {
                    mem = m;
                }
                break;
            }
        }
    }
    (mem & !3) as u32
}

/// Compress `input` with the given `max_order`. Returns the container
/// bytes (magic + order + arena size + size + 7z-Ppmd7 stream).
///
/// Uses the default memory budget ([`DEFAULT_MEMORY_BUDGET_BYTES`]).
/// Call [`compress_with_budget`] to override.
///
/// # Errors
///
/// Returns [`Ppmd7Error::InvalidOrder`] if `max_order` is outside `[2, 16]`.
pub fn compress(input: &[u8], max_order: u8) -> Result<Vec<u8>, Ppmd7Error> {
    compress_with_budget(input, max_order, DEFAULT_MEMORY_BUDGET_BYTES)
}

/// Compress `input` with an explicit memory budget in bytes. The arena
/// actually used is recorded in the container header, so any decoder
/// reproduces it without knowing the budget.
///
/// # Errors
///
/// Returns [`Ppmd7Error::InvalidOrder`] if `max_order` is outside `[2, 16]`.
pub fn compress_with_budget(
    input: &[u8],
    max_order: u8,
    memory_budget_bytes: usize,
) -> Result<Vec<u8>, Ppmd7Error> {
    validate_order(max_order)?;

    let mem = mem_size_for(input.len(), memory_budget_bytes);
    let mut model = Ppmd7::new(u32::from(max_order), mem)
        .ok_or_else(|| Ppmd7Error::Corrupt("cannot allocate the Ppmd7 arena".into()))?;

    let mut out = Vec::with_capacity(HEADER_LEN + input.len() / 2 + 16);
    out.extend_from_slice(PPMD7_MAGIC);
    out.push(max_order);
    out.extend_from_slice(&mem.to_le_bytes());
    let uncompressed_size =
        u32::try_from(input.len()).map_err(|_| Ppmd7Error::TooLarge(input.len()))?;
    out.extend_from_slice(&uncompressed_size.to_le_bytes());

    let mut rc = Ppmd7zRangeEnc::new();
    model.encode(&mut rc, input);
    rc.flush();
    out.extend_from_slice(&rc.finish());
    Ok(out)
}

/// Decompress a container produced by [`compress`] or [`compress_with_budget`].
/// `expected_len` is a cross-check: the container carries its own size
/// field, and this function verifies both agree and that the decoded
/// length matches.
///
/// # Errors
///
/// Returns [`Ppmd7Error::BadMagic`], [`Ppmd7Error::Corrupt`], or
/// [`Ppmd7Error::InvalidOrder`] on structural problems.
pub fn decompress(compressed: &[u8], expected_len: usize) -> Result<Vec<u8>, Ppmd7Error> {
    decompress_with_budget(compressed, expected_len, DEFAULT_MEMORY_BUDGET_BYTES)
}

/// Decompress a container. The arena size travels in the header, so the
/// `memory_budget_bytes` argument is only a compatibility shim and is
/// ignored.
///
/// # Errors
///
/// Same as [`decompress`].
pub fn decompress_with_budget(
    compressed: &[u8],
    expected_len: usize,
    _memory_budget_bytes: usize,
) -> Result<Vec<u8>, Ppmd7Error> {
    if compressed.len() < HEADER_LEN {
        return Err(Ppmd7Error::Corrupt("header too short".into()));
    }
    if &compressed[0..5] != PPMD7_MAGIC {
        return Err(Ppmd7Error::BadMagic);
    }
    let max_order = compressed[5];
    validate_order(max_order)?;

    let mem = u32::from_le_bytes([compressed[6], compressed[7], compressed[8], compressed[9]]);
    if !(PPMD7_MIN_MEM_SIZE..=PPMD7_MAX_MEM_SIZE).contains(&mem) {
        return Err(Ppmd7Error::Corrupt(format!(
            "invalid Ppmd7 arena size {mem}"
        )));
    }
    let size = u32::from_le_bytes([
        compressed[10],
        compressed[11],
        compressed[12],
        compressed[13],
    ]);
    let size = usize::try_from(size).map_err(|_| Ppmd7Error::Corrupt("size overflow".into()))?;
    if size != expected_len {
        return Err(Ppmd7Error::Corrupt(format!(
            "size mismatch: header says {size}, caller expects {expected_len}"
        )));
    }

    let mut model = Ppmd7::new(u32::from(max_order), mem)
        .ok_or_else(|| Ppmd7Error::Corrupt("cannot allocate the Ppmd7 arena".into()))?;
    let mut rc = Ppmd7zRangeDec::new(&compressed[HEADER_LEN..]);
    if !rc.init() {
        return Err(Ppmd7Error::Corrupt("bad Ppmd7 range-coder header".into()));
    }
    let out = model.decode(&mut rc, size).map_err(Ppmd7Error::Corrupt)?;
    Ok(out)
}

fn validate_order(max_order: u8) -> Result<(), Ppmd7Error> {
    if max_order < MIN_ORDER || max_order > MAX_ORDER {
        Err(Ppmd7Error::InvalidOrder(max_order))
    } else {
        Ok(())
    }
}

/// Backwards-compat alias for the default order.
pub const DEFAULT_MAX_ORDER: u8 = DEFAULT_ORDER;

/// Compress with the default order-4 model.
///
/// # Errors
///
/// Only fails on internal error (the default order is always valid).
pub fn compress_default(input: &[u8]) -> Result<Vec<u8>, Ppmd7Error> {
    compress(input, DEFAULT_ORDER)
}

/// PPMd7 codec struct, implementing [`Codec`].
///
/// The [`CompressionLevel`] is mapped to a `max_order`:
/// level 0 ⇒ order 2, level 6 (default) ⇒ order 4, level 22 (best) ⇒
/// order 8. This is a heuristic; PPMd's quality scales weakly with order
/// beyond ~6 but memory grows fast.
#[derive(Clone, Copy, Debug, Default)]
pub struct Ppmd7Codec;

impl Ppmd7Codec {
    /// Create a `Ppmd7Codec`.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }

    /// Map a compression level to a max order.
    fn level_to_order(level: CompressionLevel) -> u8 {
        let l = level.as_u8();
        if l <= 2 {
            2
        } else if l <= 6 {
            4
        } else if l <= 12 {
            6
        } else {
            8
        }
    }
}

impl Codec for Ppmd7Codec {
    fn id(&self) -> CodecId {
        PPMD7_CODEC_ID
    }

    fn name(&self) -> &'static str {
        "ppmd7"
    }

    fn compress(&self, plaintext: &[u8], level: CompressionLevel) -> Result<Vec<u8>, OmnizipError> {
        let order = Self::level_to_order(level);
        compress(plaintext, order).map_err(|e| OmnizipError::EncodeFailed {
            codec: self.id(),
            reason: e.to_string(),
        })
    }

    fn decompress(&self, compressed: &[u8], expected_len: u32) -> Result<Vec<u8>, OmnizipError> {
        let expected = usize::try_from(expected_len).map_err(|_| OmnizipError::Corrupt {
            codec: self.id(),
            reason: format!("expected_len {expected_len} overflows usize"),
        })?;
        decompress(compressed, expected).map_err(|e| OmnizipError::Corrupt {
            codec: self.id(),
            reason: e.to_string(),
        })
    }

    fn capabilities(&self) -> crate::codecs::Capabilities {
        crate::codecs::Capabilities {
            min_level: 0,
            max_level: 22,
            streaming: false,
            parallel_batch: true,
            has_static_dictionary: false,
            content_type_aware: false,
            approx_throughput_mbps: 5,
        }
    }
}

/// PPMd7 memory budget: the arena selected by [`mem_size_for`] under the
/// default 80 MiB budget (shrunk to a power of two sized to the input when
/// the input is small), plus the input and compressed-output buffers.
impl crate::codecs::MemoryBudget for Ppmd7Codec {
    fn estimated_compress_memory(&self, input_len: usize, _level: CompressionLevel) -> usize {
        let arena = mem_size_for(input_len, DEFAULT_MEMORY_BUDGET_BYTES) as usize;
        input_len
            .saturating_add(input_len / 2)
            .saturating_add(arena)
            .saturating_add(4096)
    }

    fn estimated_decompress_memory(&self, original_len: usize) -> usize {
        // The arena size travels in the container header; budget the
        // default-budget selection for an input of this size.
        let arena = mem_size_for(original_len, DEFAULT_MEMORY_BUDGET_BYTES) as usize;
        original_len.saturating_add(arena).saturating_add(4096)
    }
}

/// Reusable PPMd7 compressor that caches the Ppmd7 arena across calls.
/// Mirrors `omnizip::zstd::ZstdCompressor`.
///
/// Each call restarts the model on the cached arena (`Ppmd7::reset`);
/// the arena is rebuilt only when the input's arena size class changes.
/// Output is byte-identical to [`Ppmd7Codec::compress`].
pub struct PpmdCompressor {
    model: Option<Ppmd7>,
    last_order: u8,
    mem: u32,
}

impl Default for PpmdCompressor {
    fn default() -> Self {
        Self::new()
    }
}

impl PpmdCompressor {
    /// Construct a reusable PPMd7 compressor with the default memory
    /// budget (`DEFAULT_MEMORY_BUDGET_BYTES`).
    #[must_use]
    pub fn new() -> Self {
        Self::with_order(DEFAULT_ORDER)
    }

    /// Construct with a specific `max_order`. Subsequent calls can use
    /// a different order — the model restarts at the level's order.
    #[must_use]
    pub fn with_order(max_order: u8) -> Self {
        Self {
            model: None,
            last_order: max_order.clamp(MIN_ORDER, MAX_ORDER),
            mem: 0,
        }
    }

    /// Compress `input` with the given level, reusing the cached arena.
    pub fn compress(
        &mut self,
        input: &[u8],
        level: CompressionLevel,
    ) -> Result<Vec<u8>, OmnizipError> {
        let order = Ppmd7Codec::level_to_order(level);
        let mem = mem_size_for(input.len(), DEFAULT_MEMORY_BUDGET_BYTES);
        let reuse = matches!(&self.model, Some(_)) && self.mem == mem;
        if reuse {
            if let Some(model) = &mut self.model {
                model.reset(u32::from(order));
            }
        } else {
            self.model = Ppmd7::new(u32::from(order), mem);
            self.mem = mem;
        }
        self.last_order = order;
        let model = self
            .model
            .as_mut()
            .ok_or_else(|| OmnizipError::EncodeFailed {
                codec: PPMD7_CODEC_ID,
                reason: "cannot allocate the Ppmd7 arena".into(),
            })?;

        let mut out = Vec::with_capacity(HEADER_LEN + input.len() / 2 + 16);
        out.extend_from_slice(PPMD7_MAGIC);
        out.push(order);
        out.extend_from_slice(&mem.to_le_bytes());
        let uncompressed_size = u32::try_from(input.len()).map_err(|_| OmnizipError::Corrupt {
            codec: PPMD7_CODEC_ID,
            reason: format!("input len {} overflows u32", input.len()),
        })?;
        out.extend_from_slice(&uncompressed_size.to_le_bytes());

        let mut rc = Ppmd7zRangeEnc::new();
        model.encode(&mut rc, input);
        rc.flush();
        out.extend_from_slice(&rc.finish());
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEXT: &str = "The quick brown fox jumps over the lazy dog. \
        Pack my box with five dozen liquor jugs. \
        She sells seashells by the seashore. \
        Peter Piper picked a peck of pickled peppers. \
        How much wood would a woodchuck chuck if a woodchuck could chuck wood?";

    fn round_trip(input: &[u8], order: u8) {
        let compressed = compress(input, order).expect("compress");
        let decompressed = decompress(&compressed, input.len()).expect("decompress");
        assert_eq!(decompressed, input, "round-trip failed at order {order}");
    }

    /// Wire interop pin: the 7-Zip `Ppmd7z` stream for `TEXT` at order 4
    /// and a 64 KiB arena, as produced by 7-Zip's public-domain
    /// `C/Ppmd7Enc.c` (`Ppmd7z_Init_RangeEnc` + `Ppmd7z_EncodeSymbols` +
    /// `Ppmd7z_Flush_RangeEnc`). Our container must carry exactly that
    /// stream, and our decoder must accept it.
    #[test]
    fn matches_the_7zip_reference_stream() {
        const REF: &str = "0054163bb6bc00c0541692710e586ff4e03c4f0e407b81e77d99bf58b26e386e6a2046c714784a73d902f634f2e7c74f4151f9cbc52a3a1414dc7e30e85e1c4584554bd1ea167a84f81f89f928fa013c850cfaae1e3f360fb9129836331ba1a3392af1ae4db29ca720c3dcd392fbd34dc32e5258b4a3429b59b285c3e8d28c4556376deb320294fe251bac5b67eedc00";
        let mut expected = Vec::new();
        expected.extend_from_slice(PPMD7_MAGIC);
        expected.push(4);
        expected.extend_from_slice(&65536u32.to_le_bytes());
        expected.extend_from_slice(&(TEXT.len() as u32).to_le_bytes());
        for i in 0..REF.len() / 2 {
            let byte = u8::from_str_radix(&REF[2 * i..2 * i + 2], 16).expect("hex");
            expected.push(byte);
        }
        let compressed = compress(TEXT.as_bytes(), 4).expect("compress");
        assert_eq!(
            compressed, expected,
            "container must carry the 7-Zip Ppmd7z stream byte for byte"
        );
        assert_eq!(
            decompress(&compressed, TEXT.len()).expect("decode"),
            TEXT.as_bytes()
        );
    }

    #[test]
    fn round_trip_text_order4() {
        round_trip(TEXT.as_bytes(), 4);
    }
    #[test]
    fn round_trip_text_order2() {
        round_trip(TEXT.as_bytes(), 2);
    }
    #[test]
    fn round_trip_text_order6() {
        round_trip(TEXT.as_bytes(), 6);
    }
    #[test]
    fn round_trip_empty() {
        let compressed = compress(b"", 4).expect("compress empty");
        // 14-byte header + the 5-byte flushed range-coder state.
        assert_eq!(compressed.len(), HEADER_LEN + 5);
        let decompressed = decompress(&compressed, 0).expect("decompress empty");
        assert!(decompressed.is_empty());
    }
    #[test]
    fn round_trip_single_byte() {
        round_trip(b"X", 4);
    }
    #[test]
    fn round_trip_all_256_byte_values() {
        let bytes: Vec<u8> = (0..=255).collect();
        round_trip(&bytes, 4);
    }
    #[test]
    fn round_trip_repeated_byte() {
        let bytes = vec![b'A'; 1000];
        round_trip(&bytes, 4);
    }
    #[test]
    fn round_trip_long_text() {
        let big: Vec<u8> = TEXT.bytes().cycle().take(20_000).collect();
        round_trip(&big, 4);
    }

    #[test]
    fn ppmd_compressor_matches_one_shot_api() {
        // Same input + same level → byte-identical output between the
        // reusable `PpmdCompressor` and the one-shot `Ppmd7Codec`.
        let input: Vec<u8> = TEXT.bytes().cycle().take(2048).collect();
        let one_shot = Ppmd7Codec
            .compress(&input, CompressionLevel::default())
            .expect("one-shot");

        let mut comp = PpmdCompressor::new();
        let reusable = comp
            .compress(&input, CompressionLevel::default())
            .expect("reusable");

        assert_eq!(
            one_shot, reusable,
            "PpmdCompressor must produce identical output to Ppmd7Codec"
        );
    }

    #[test]
    fn ppmd_compressor_round_trips_across_calls() {
        // Multiple calls in sequence should each round-trip cleanly.
        let mut comp = PpmdCompressor::new();
        for input in ["foo", "bar", "baz", "the quick brown fox"] {
            let c = comp
                .compress(input.as_bytes(), CompressionLevel::default())
                .expect("compress");
            let d = decompress(&c, input.len()).expect("decompress");
            assert_eq!(d.as_slice(), input.as_bytes());
        }
    }
    #[test]
    fn round_trip_binary_zero_inclusive() {
        let mut data = Vec::new();
        for _ in 0..50 {
            data.extend_from_slice(&[0u8; 5]);
            data.push(255);
        }
        round_trip(&data, 4);
    }
    #[test]
    fn compressed_text_is_smaller() {
        let big: Vec<u8> = TEXT.bytes().cycle().take(10_000).collect();
        let compressed = compress(&big, 4).expect("compress");
        assert!(compressed.len() < big.len());
    }
    #[test]
    fn determinism_same_input_same_output() {
        let input = TEXT.as_bytes();
        let a = compress(input, 4).expect("a");
        let b = compress(input, 4).expect("b");
        assert_eq!(a, b);
    }
    #[test]
    fn codec_trait_round_trip() {
        let codec = Ppmd7Codec::new();
        let input = TEXT.as_bytes();
        let compressed = codec
            .compress(input, CompressionLevel::default())
            .expect("compress");
        let decompressed = codec
            .decompress(&compressed, u32::try_from(input.len()).unwrap())
            .expect("decompress");
        assert_eq!(decompressed, input);
    }
    #[test]
    fn codec_id_is_ppmd7() {
        let codec = Ppmd7Codec::new();
        assert_eq!(codec.id(), CodecId::PPMD7);
        assert_eq!(codec.id().as_u16(), 0x0008);
        assert_eq!(codec.name(), "ppmd7");
    }
    #[test]
    fn rejects_invalid_order() {
        assert!(compress(b"hi", 0).is_err());
        assert!(compress(b"hi", 1).is_err());
        assert!(compress(b"hi", 17).is_err());
        assert!(compress(b"hi", 2).is_ok());
        assert!(compress(b"hi", 16).is_ok());
    }
    #[test]
    fn rejects_bad_magic() {
        let mut bad = vec![0u8; 20];
        bad[0..5].copy_from_slice(b"XXXXX");
        assert!(decompress(&bad, 5).is_err());
    }
    #[test]
    fn rejects_size_mismatch() {
        let compressed = compress(b"hello", 4).expect("compress");
        assert!(decompress(&compressed, 10).is_err());
    }
    #[test]
    fn level_mapping_is_monotonic() {
        let o0 = Ppmd7Codec::level_to_order(CompressionLevel::new(0));
        let o6 = Ppmd7Codec::level_to_order(CompressionLevel::new(6));
        let o22 = Ppmd7Codec::level_to_order(CompressionLevel::new(22));
        assert!(o0 <= o6);
        assert!(o6 <= o22);
    }
    #[test]
    fn round_trip_large_input() {
        let input: Vec<u8> = (0..100_000u64).map(|i| ((i * 7919) % 251) as u8).collect();
        let compressed = compress(&input, 4).expect("compress");
        let out = decompress(&compressed, input.len()).expect("decompress");
        assert_eq!(out, input);
    }

    #[test]
    fn compress_with_budget_scales_the_arena_to_the_input() {
        // A large budget must not allocate more arena than the input can
        // use: both budgets land in the same arena size class and emit
        // identical containers.
        let input: Vec<u8> = TEXT.bytes().cycle().take(64 * 1024).collect();
        let big = compress_with_budget(&input, 8, 256 * 1024 * 1024).expect("compress");
        let default = compress(&input, 8).expect("compress");
        assert_eq!(big, default);
        assert_eq!(decompress(&big, input.len()).expect("decompress"), input);
        assert_eq!(mem_size_for(input.len(), 256 * 1024 * 1024), 1 << 20);
        assert_eq!(mem_size_for(100, 80 * 1024 * 1024), 1 << 16);
        assert_eq!(mem_size_for(3_000_000, 80 * 1024 * 1024), 1 << 26);
        // Tiny budgets clamp to the Ppmd7 minimum arena.
        assert_eq!(mem_size_for(100, 16), PPMD7_MIN_MEM_SIZE);
    }
}
