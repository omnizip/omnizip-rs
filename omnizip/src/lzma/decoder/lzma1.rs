//! LZMA1 packet decoder — the core decode engine shared by every LZMA
//! container format (`.lzma`, `.xz`, `.lz`, LZMA2 chunks).
//!
//! Ported from the decode side of
//! `omnizip/lib/omnizip/algorithms/lzma/xz_utils_decoder.rb` (1,311 LOC).
//! This file implements the single-stream subset: one input slice, one
//! growing output buffer, no LZMA2 multi-chunk state preservation.
//!
//! ## What's simplified vs. the Ruby
//!
//! - **No circular buffer.** The Ruby pre-allocates `dict_size + 576`
//!   bytes and uses `dict_index(pos)` to map a monotonic position into
//!   the ring. We grow a `Vec<u8>` instead — simpler, same result for
//!   single-stream use, and we can switch to a ring later if memory
//!   becomes a concern.
//! - **No LZMA2 multi-chunk.** `prepare_state_reset`, `set_input`,
//!   `add_to_dictionary`, `compact_buffer` are absent; the LZMA2 chunk
//!   manager (future `decoder/lzma2.rs`) will drive `Lzma1Decoder`
//!   per-chunk to recover multi-chunk behaviour.
//! - **No `validate_size` strictness.** We trust `uncompressed_size`
//!   when given; the Ruby's `check_rc_finished` / EOPM-after-data checks
//!   land with the strict-mode port.
//!
//! ## Algorithm (matches XZ Utils `lzma_decoder.c`)
//!
//! ```text
//! loop:
//!   pos_state = output.len() & pb_mask
//!   if decode_bit(is_match[state*pos_states + pos_state]) == 0:
//!     decode_literal()
//!   else:
//!     if decode_bit(is_rep[state]) == 0:
//!       decode_regular_match(pos_state)   # may be EOS marker
//!     else:
//!       decode_rep_match(pos_state)
//!   stop when output.len() == uncompressed_size or EOS seen
//! ```

#![forbid(unsafe_code)]

use crate::lzma::bit_model::BitModel;
use crate::lzma::coder::{DistanceDecoder, LengthDecoder};
use crate::lzma::constants::{MATCH_LEN_MAX, MATCH_LEN_MIN, NUM_LEN_TO_POS_STATES, NUM_STATES};
use crate::lzma::range_coder::RangeDecoder;
use crate::lzma::state::LzmaState;
use crate::lzma::LzmaError;

/// Sentinel distance value indicating the LZMA end-of-payload marker
/// (EOPM). The encoder emits this when the uncompressed size is unknown.
const EOPM_DISTANCE: u32 = 0xFFFF_FFFF;

/// LZMA1 decoder — single stream. Holds all mutable state across the
/// decode: probability models, the 12-state machine, the four rep
/// distances, and the growing output buffer.
#[derive(Debug)]
pub struct Lzma1Decoder {
    lc: u32,
    lp: u32,
    pb: u32,
    pb_mask: u32,
    pb_shift: usize,
    literal_mask: u32,

    state: LzmaState,
    rep0: u32,
    rep1: u32,
    rep2: u32,
    rep3: u32,

    is_match: Vec<BitModel>,
    is_rep: Vec<BitModel>,
    is_rep0: Vec<BitModel>,
    is_rep1: Vec<BitModel>,
    is_rep2: Vec<BitModel>,
    is_rep0_long: Vec<BitModel>,

    literal_models: Vec<BitModel>,

    length_coder: LengthDecoder,
    rep_length_coder: LengthDecoder,
    distance_coder: DistanceDecoder,
    dict_size: u64,
}

/// Per-decode configuration. Owned by [`Lzma1Decoder::decode`] so the
/// engine itself can be reused across streams with different parameters.
#[derive(Clone, Copy, Debug)]
struct DecodeConfig {
    uncompressed_size: Option<u64>,
    allow_eopm: bool,
    /// Output buffer length at the start of this decode call. The size
    /// limit check uses `(output.len() - start_output_len)` so that
    /// LZMA2 continuation chunks measure their per-chunk output, not
    /// the cumulative total across all chunks.
    start_output_len: usize,
    /// Hard cap on bytes produced by this call. Exceeding it is an
    /// error (never a silent truncation); bounded reads pass the
    /// remaining policy allowance here so a lying size header or an
    /// unknown-size EOPM stream cannot expand past it.
    max_output: Option<u64>,
}

impl Lzma1Decoder {
    /// Construct a decoder for the given LZMA parameters. The Ruby
    /// validates `lc ∈ [0, 8]`, `lp ∈ [0, 4]`, `pb ∈ [0, 4]`; the Rust
    /// port asserts the same ranges.
    ///
    /// The decoder uses a growing `Vec<u8>` for output while enforcing
    /// the declared dictionary window: a match whose distance does not
    /// fit `dict_size` (or the bytes decoded so far) is rejected.
    ///
    /// # Panics
    ///
    /// Panics if any parameter is out of range.
    #[must_use]
    pub fn new(lc: u32, lp: u32, pb: u32, dict_size: u32) -> Self {
        assert!(lc <= 8, "lc must be 0..=8, got {lc}");
        assert!(lp <= 4, "lp must be 0..=4, got {lp}");
        assert!(pb <= 4, "pb must be 0..=4, got {pb}");
        // Ruby parity: the Ruby decoder derives lc/lp/pb from the props
        // byte without an lc+lp cap — the ≤ 4 sum is a compressor-side
        // convention, and Ruby-toolchain archives (e.g. BCJ2 sub-streams
        // with lc = 7) decode fine with more literal contexts.
        assert!(
            lc + lp <= 8,
            "lc + lp must be ≤ 8 (got {lc} + {lp} = {})",
            lc + lp,
        );

        let pos_states = 1usize << pb;
        let pb_mask = pos_states as u32 - 1;
        let pb_shift = pos_states;
        // XZ Utils: literal_mask = (0x100 << lp) - (0x100 >> lc)
        let literal_mask = (0x100u32 << lp).wrapping_sub(0x100u32 >> lc);

        Self {
            lc,
            lp,
            pb,
            pb_mask,
            pb_shift,
            literal_mask,
            state: LzmaState::initial(),
            rep0: 0,
            rep1: 0,
            rep2: 0,
            rep3: 0,
            is_match: vec![BitModel::new(); NUM_STATES * pos_states],
            is_rep: vec![BitModel::new(); NUM_STATES],
            is_rep0: vec![BitModel::new(); NUM_STATES],
            is_rep1: vec![BitModel::new(); NUM_STATES],
            is_rep2: vec![BitModel::new(); NUM_STATES],
            is_rep0_long: vec![BitModel::new(); NUM_STATES * pos_states],
            literal_models: {
                // Size the literal table to fit the maximum model index
                // the unmatched + matched sub-coders can produce:
                //   base_offset = 3 * (max_context_value << lc)
                //   max_index = base_offset + 0x300  (matched mode)
                let max_context_value = literal_mask;
                let max_base_offset = (max_context_value * 3) << lc;
                let max_index = max_base_offset + 0x300;
                vec![BitModel::new(); (max_index as usize) + 1]
            },
            length_coder: LengthDecoder::new(pos_states),
            rep_length_coder: LengthDecoder::new(pos_states),
            distance_coder: DistanceDecoder::new(NUM_LEN_TO_POS_STATES as usize),
            dict_size: u64::from(dict_size),
        }
    }

    /// Read-only access to the LZMA `lc` parameter.
    #[must_use]
    pub const fn lc(&self) -> u32 {
        self.lc
    }

    /// Read-only access to the LZMA `lp` parameter.
    #[must_use]
    pub const fn lp(&self) -> u32 {
        self.lp
    }

    /// Read-only access to the LZMA `pb` parameter.
    #[must_use]
    pub const fn pb(&self) -> u32 {
        self.pb
    }

    /// Decode `input` as an LZMA1 stream, producing the original bytes.
    ///
    /// - `uncompressed_size = Some(n)` — stop after producing `n` bytes.
    /// - `uncompressed_size = None` — decode until the encoder's EOPM.
    /// - `allow_eopm = true` — accept EOPM even when size is known
    ///   (LZMA-Alone allows this; LZMA2 does not).
    ///
    /// # Errors
    ///
    /// Returns [`LzmaError::Corrupt`] on truncation, invalid distance,
    /// or EOPM-where-not-allowed.
    /// Reset the LZMA state machine, rep distances, and all probability
    /// models to their initial values. Output buffer is NOT touched.
    ///
    /// Used by LZMA2 for "reset state" chunks (control bits 5-6 ≥ 1)
    /// where probability models must be reinitialised but the output
    /// buffer persists.
    pub fn reset_state(&mut self) {
        self.state = LzmaState::initial();
        self.rep0 = 0;
        self.rep1 = 0;
        self.rep2 = 0;
        self.rep3 = 0;
        self.reset_all_models();
    }

    /// Decode a chunk **without resetting state**. Appends to `output`.
    ///
    /// This is the LZMA2 continuation path: the LZMA state machine,
    /// probability models, and rep distances carry over from the
    /// previous chunk. Only the range decoder is created fresh (every
    /// LZMA2 chunk has its own range-coder initialisation).
    ///
    /// # Errors
    ///
    /// Returns [`LzmaError::Corrupt`] on truncation, invalid distance,
    /// or any decoder-side corruption.
    pub fn decode_continuation(
        &mut self,
        input: &[u8],
        output: &mut Vec<u8>,
        uncompressed_size: u64,
    ) -> Result<(), LzmaError> {
        self.decode_continuation_with_consumed(input, output, uncompressed_size)
            .map(|_| ())
    }

    /// Like [`decode_continuation`] but reports how many input bytes
    /// the range decoder consumed — the LZMA2 driver validates that a
    /// size-delimited chunk leaves no unconsumed compressed bytes
    /// beyond the coder's 5-byte lookahead slack.
    pub fn decode_continuation_with_consumed(
        &mut self,
        input: &[u8],
        output: &mut Vec<u8>,
        uncompressed_size: u64,
    ) -> Result<usize, LzmaError> {
        let cfg = DecodeConfig {
            uncompressed_size: Some(uncompressed_size),
            allow_eopm: false,
            start_output_len: output.len(),
            max_output: None,
        };
        let mut range_decoder = RangeDecoder::new(input)?;
        self.run_decode_loop(&mut range_decoder, output, cfg)?;
        Ok(range_decoder.position())
    }

    /// Decode `input` as an LZMA1 stream, producing the original bytes.
    ///
    /// - `uncompressed_size = Some(n)` — stop after producing `n` bytes.
    /// - `uncompressed_size = None` — decode until the encoder's EOPM.
    /// - `allow_eopm = true` — accept EOPM even when size is known
    ///   (LZMA-Alone allows this; LZMA2 does not).
    ///
    /// # Errors
    ///
    /// Returns [`LzmaError::Corrupt`] on truncation, invalid distance,
    /// or EOPM-where-not-allowed.
    pub fn decode(
        &mut self,
        input: &[u8],
        uncompressed_size: Option<u64>,
        allow_eopm: bool,
    ) -> Result<Vec<u8>, LzmaError> {
        self.decode_with_consumed(input, uncompressed_size, allow_eopm)
            .map(|(output, _consumed)| output)
    }

    /// Like [`decode`](Self::decode) but also reports how many input
    /// bytes the range decoder consumed. EOPM-terminated containers
    /// without a member-size field (lzip v0) need the exact stream
    /// boundary to locate the trailer that follows.
    ///
    /// # Errors
    ///
    /// Returns [`LzmaError::Corrupt`] on truncation, invalid distance,
    /// EOPM-where-not-allowed, or a known-size mismatch.
    pub fn decode_with_consumed(
        &mut self,
        input: &[u8],
        uncompressed_size: Option<u64>,
        allow_eopm: bool,
    ) -> Result<(Vec<u8>, usize), LzmaError> {
        // Special-case: empty input.
        if let Some(0) = uncompressed_size {
            return Ok((Vec::new(), 0));
        }

        let cfg = DecodeConfig {
            uncompressed_size,
            allow_eopm,
            start_output_len: 0,
            max_output: None,
        };

        // Fresh per-decode state.
        self.reset_state();

        let mut range_decoder = RangeDecoder::new(input)?;
        let mut output: Vec<u8> = Vec::new();

        self.run_decode_loop(&mut range_decoder, &mut output, cfg)?;
        let consumed = range_decoder.position();

        // Verify final size if known.
        if let Some(target) = cfg.uncompressed_size {
            let actual = output.len() as u64;
            if actual != target {
                return Err(LzmaError::Corrupt {
                    reason: format!("decoded size mismatch: expected {target}, got {actual}"),
                });
            }
        }

        Ok((output, consumed))
    }

    /// Decode `input` as an LZMA1 stream with a hard output cap.
    ///
    /// - A declared `uncompressed_size` above `max_output` is rejected
    ///   before decoding.
    /// - An unknown-size (EOPM) stream is decoded until EOPM but fails
    ///   as soon as output would exceed `max_output` (at most one match
    ///   length of overshoot, never unbounded growth).
    ///
    /// # Errors
    ///
    /// Returns [`LzmaError::Corrupt`] on truncation, invalid distance,
    /// EOPM-where-not-allowed, a known-size mismatch, or when the
    /// output would exceed `max_output`.
    pub fn decode_with_limit(
        &mut self,
        input: &[u8],
        uncompressed_size: Option<u64>,
        allow_eopm: bool,
        max_output: u64,
    ) -> Result<Vec<u8>, LzmaError> {
        if let Some(target) = uncompressed_size {
            if target > max_output {
                return Err(LzmaError::Corrupt {
                    reason: format!(
                        "LZMA declared size {target} exceeds the {max_output}-byte limit"
                    ),
                });
            }
        }
        if let Some(0) = uncompressed_size {
            return Ok(Vec::new());
        }

        let cfg = DecodeConfig {
            uncompressed_size,
            allow_eopm,
            start_output_len: 0,
            max_output: Some(max_output),
        };
        self.reset_state();
        let mut range_decoder = RangeDecoder::new(input)?;
        let mut output: Vec<u8> = Vec::new();
        self.run_decode_loop(&mut range_decoder, &mut output, cfg)?;

        if let Some(target) = cfg.uncompressed_size {
            let actual = output.len() as u64;
            if actual != target {
                return Err(LzmaError::Corrupt {
                    reason: format!("decoded size mismatch: expected {target}, got {actual}"),
                });
            }
        }
        Ok(output)
    }

    /// The inner decode loop, shared by [`Self::decode`] (standalone)
    /// and [`Self::decode_continuation`] (LZMA2 chunk with persistent
    /// state).
    fn run_decode_loop(
        &mut self,
        range_decoder: &mut RangeDecoder<'_>,
        output: &mut Vec<u8>,
        cfg: DecodeConfig,
    ) -> Result<(), LzmaError> {
        loop {
            // Check size limit — per-chunk, not cumulative.
            if let Some(target) = cfg.uncompressed_size {
                let produced = output.len() - cfg.start_output_len;
                if produced as u64 >= target {
                    break;
                }
            }

            let pos_state = (output.len() as u32) & self.pb_mask;
            let model_idx = (usize::from(self.state.as_u8()) * self.pb_shift)
                + usize::try_from(pos_state).unwrap_or(0);
            let is_match = range_decoder.decode_bit(&mut self.is_match[model_idx])?;

            if is_match == 0 {
                self.decode_literal(range_decoder, output)?;
                Self::check_max_output(output, cfg)?;
            } else {
                let eos = self.decode_match(range_decoder, output, pos_state, cfg)?;
                if eos {
                    break;
                }
                Self::check_max_output(output, cfg)?;
            }
        }

        Ok(())
    }

    /// Reject output that grew past the call's hard `max_output` cap.
    fn check_max_output(output: &[u8], cfg: DecodeConfig) -> Result<(), LzmaError> {
        if let Some(cap) = cfg.max_output {
            let produced = (output.len() - cfg.start_output_len) as u64;
            if produced > cap {
                return Err(LzmaError::Corrupt {
                    reason: format!("LZMA output exceeds the {cap}-byte limit"),
                });
            }
        }
        Ok(())
    }

    /// Reset every probability model — done at the start of each decode.
    fn reset_all_models(&mut self) {
        for m in &mut self.is_match {
            m.reset();
        }
        for m in &mut self.is_rep {
            m.reset();
        }
        for m in &mut self.is_rep0 {
            m.reset();
        }
        for m in &mut self.is_rep1 {
            m.reset();
        }
        for m in &mut self.is_rep2 {
            m.reset();
        }
        for m in &mut self.is_rep0_long {
            m.reset();
        }
        for m in &mut self.literal_models {
            m.reset();
        }
        self.length_coder.reset_models();
        self.rep_length_coder.reset_models();
        self.distance_coder.reset_models();
    }

    /// Compute the literal context value used to key the literal models.
    /// Matches XZ Utils `literal_subcoder`: `((pos << 8) + prev_byte) & literal_mask`.
    fn literal_state(&self, output: &[u8]) -> u32 {
        let prev_byte = output.last().copied().unwrap_or(0);
        let pos = output.len() as u32;
        ((pos << 8) | u32::from(prev_byte)) & self.literal_mask
    }

    /// Decode a literal byte (matched or unmatched mode depending on state).
    fn decode_literal(
        &mut self,
        range_decoder: &mut RangeDecoder<'_>,
        output: &mut Vec<u8>,
    ) -> Result<(), LzmaError> {
        let lit_state = self.literal_state(output);

        let byte: u8 = if self.state.is_match_context() && !output.is_empty() {
            // Matched mode: use the byte at distance rep0+1 back.
            let back_idx = output
                .len()
                .saturating_sub(usize::try_from(self.rep0).unwrap_or(0) + 1);
            let match_byte = output.get(back_idx).copied().unwrap_or(0);
            self.decode_matched_literal(lit_state, match_byte, range_decoder)?
        } else {
            self.decode_unmatched_literal(lit_state, range_decoder)?
        };

        self.state.on_literal();
        output.push(byte);
        Ok(())
    }

    /// Decode a literal in unmatched mode (direct 8-bit tree walk).
    /// Delegates to the range decoder's local-state bit loop so the
    /// range/code/position values stay in registers for all eight bits.
    fn decode_unmatched_literal(
        &mut self,
        lit_state: u32,
        range_decoder: &mut RangeDecoder<'_>,
    ) -> Result<u8, LzmaError> {
        let base_offset = (3 * (lit_state << self.lc)) as usize;
        range_decoder
            .decode_unmatched_literal(&mut self.literal_models[base_offset..base_offset + 0x300])
    }

    /// Decode a literal in matched mode (uses `match_byte` for context).
    fn decode_matched_literal(
        &mut self,
        lit_state: u32,
        match_byte: u8,
        range_decoder: &mut RangeDecoder<'_>,
    ) -> Result<u8, LzmaError> {
        let base_offset = (3 * (lit_state << self.lc)) as usize;
        range_decoder.decode_matched_literal(
            &mut self.literal_models[base_offset..base_offset + 0x300],
            match_byte,
        )
    }

    /// Decode a match packet. Returns `Ok(true)` if the EOS marker was
    /// consumed; `Ok(false)` to continue the loop.
    fn decode_match(
        &mut self,
        range_decoder: &mut RangeDecoder<'_>,
        output: &mut Vec<u8>,
        pos_state: u32,
        cfg: DecodeConfig,
    ) -> Result<bool, LzmaError> {
        let state_idx = usize::from(self.state.as_u8());
        let is_rep = range_decoder.decode_bit(&mut self.is_rep[state_idx])?;

        if is_rep == 0 {
            self.decode_regular_match(range_decoder, output, pos_state, cfg)
        } else {
            self.decode_rep_match(range_decoder, output, pos_state, cfg)?;
            Ok(false)
        }
    }

    /// Decode a regular (non-rep) match. May consume the EOPM and
    /// return `Ok(true)`.
    fn decode_regular_match(
        &mut self,
        range_decoder: &mut RangeDecoder<'_>,
        output: &mut Vec<u8>,
        pos_state: u32,
        cfg: DecodeConfig,
    ) -> Result<bool, LzmaError> {
        let length_encoded = self
            .length_coder
            .decode(range_decoder, usize::try_from(pos_state).unwrap_or(0))?;
        let mut length = length_encoded + MATCH_LEN_MIN;

        // Length-state for the distance coder (XZ Utils get_dist_state).
        let len_state = if length < NUM_LEN_TO_POS_STATES + MATCH_LEN_MIN {
            length - MATCH_LEN_MIN
        } else {
            NUM_LEN_TO_POS_STATES - 1
        };

        let distance = self
            .distance_coder
            .decode(range_decoder, len_state as usize)?;

        // EOPM detection.
        if distance == EOPM_DISTANCE {
            if !cfg.allow_eopm && cfg.uncompressed_size.is_some() {
                return Err(LzmaError::Corrupt {
                    reason: "EOPM encountered but not allowed".into(),
                });
            }
            range_decoder.normalise()?;
            if range_decoder.code() != 0 {
                return Err(LzmaError::Corrupt {
                    reason: format!(
                        "EOPM detected but range decoder not finished (code={})",
                        range_decoder.code()
                    ),
                });
            }
            return Ok(true);
        }

        // Validate distance against the retained dictionary window.
        let dist_us = usize::try_from(distance).map_err(|_| LzmaError::Corrupt {
            reason: format!("match distance {distance} exceeds usize"),
        })?;
        let holds = (output.len() as u64).min(self.dict_size);
        if u64::from(distance) >= holds {
            return Err(LzmaError::Corrupt {
                reason: format!("Invalid distance: {distance} (dictionary holds {holds} bytes)"),
            });
        }

        length = Self::clamp_length(length, output.len(), cfg);

        Self::copy_match(output, dist_us, length);

        self.state.on_match();
        // Rotate rep distances: rep3 ← rep2 ← rep1 ← rep0; rep0 = distance
        self.rep3 = self.rep2;
        self.rep2 = self.rep1;
        self.rep1 = self.rep0;
        self.rep0 = distance;

        Ok(false)
    }

    /// Decode a rep match (reuses one of rep0/1/2/3).
    fn decode_rep_match(
        &mut self,
        range_decoder: &mut RangeDecoder<'_>,
        output: &mut Vec<u8>,
        pos_state: u32,
        cfg: DecodeConfig,
    ) -> Result<(), LzmaError> {
        let state_idx = usize::from(self.state.as_u8());
        let is_rep0_bit = range_decoder.decode_bit(&mut self.is_rep0[state_idx])?;

        let length: u32;
        let distance: u32;

        if is_rep0_bit == 0 {
            // Rep0 path.
            let long_model_idx =
                (state_idx * self.pb_shift) + usize::try_from(pos_state).unwrap_or(0);
            let is_rep0_long = range_decoder.decode_bit(&mut self.is_rep0_long[long_model_idx])?;
            if is_rep0_long == 0 {
                // Short rep: length 1, no rotation.
                length = 1;
                self.state.on_short_rep();
            } else {
                length = self
                    .rep_length_coder
                    .decode(range_decoder, usize::try_from(pos_state).unwrap_or(0))?
                    + MATCH_LEN_MIN;
                self.state.on_rep();
            }
            distance = self.rep0;
        } else {
            let is_rep1_bit = range_decoder.decode_bit(&mut self.is_rep1[state_idx])?;
            if is_rep1_bit == 0 {
                // Use rep1: swap rep0 ↔ rep1.
                distance = self.rep1;
                self.rep1 = self.rep0;
                self.rep0 = distance;
            } else {
                let is_rep2_bit = range_decoder.decode_bit(&mut self.is_rep2[state_idx])?;
                if is_rep2_bit == 0 {
                    // Use rep2: rotate rep2 → rep0.
                    distance = self.rep2;
                    self.rep2 = self.rep1;
                    self.rep1 = self.rep0;
                    self.rep0 = distance;
                } else {
                    // Use rep3: rotate rep3 → rep0.
                    distance = self.rep3;
                    self.rep3 = self.rep2;
                    self.rep2 = self.rep1;
                    self.rep1 = self.rep0;
                    self.rep0 = distance;
                }
            }
            length = self
                .rep_length_coder
                .decode(range_decoder, usize::try_from(pos_state).unwrap_or(0))?
                + MATCH_LEN_MIN;
            self.state.on_rep();
        }

        // Validate.
        let dist_us = usize::try_from(distance).map_err(|_| LzmaError::Corrupt {
            reason: format!("rep distance {distance} exceeds usize"),
        })?;
        let holds = (output.len() as u64).min(self.dict_size);
        if u64::from(distance) >= holds {
            return Err(LzmaError::Corrupt {
                reason: format!(
                    "Invalid rep distance: {distance} (dictionary holds {holds} bytes)"
                ),
            });
        }
        let _ = dist_us;

        let length = Self::clamp_length(length, output.len(), cfg);
        Self::copy_match(output, dist_us, length);
        // Position-state changes already applied above.
        let _ = MATCH_LEN_MAX; // pin the import; future clamp may use it.

        Ok(())
    }

    /// Cap `length` so it doesn't overshoot the declared uncompressed size.
    fn clamp_length(length: u32, current_len: usize, cfg: DecodeConfig) -> u32 {
        if let Some(target) = cfg.uncompressed_size {
            let produced = current_len - cfg.start_output_len;
            let remaining = target.saturating_sub(u64::try_from(produced).unwrap_or(u64::MAX));
            if u64::from(length) > remaining {
                return remaining as u32;
            }
        }
        length.min(MATCH_LEN_MAX)
    }

    /// Copy `length` bytes from `distance+1` back in the output. Handles
    /// overlapping ranges (RLE-style).
    ///
    /// Bytes are appended in exponentially growing chunks: the first
    /// chunk copies at most one period (`distance + 1` bytes) from the
    /// existing dictionary, after which the already-appended pattern
    /// itself is a valid source for the next chunk. This reproduces the
    /// byte-at-a-time push loop exactly while letting
    /// [`Vec::extend_from_within`] use a bulk copy for each chunk.
    fn copy_match(output: &mut Vec<u8>, distance: usize, length: u32) {
        let len = length as usize;
        if len == 0 {
            return;
        }
        let period = distance + 1;
        let start = output.len() - period;
        output.reserve(len);

        let mut copied = len.min(period);
        output.extend_from_within(start..start + copied);
        while copied < len {
            // All bytes in `start..start + period + copied` form the
            // repeating pattern, so up to that many can be appended.
            let chunk = (len - copied).min(period + copied);
            output.extend_from_within(start..start + chunk);
            copied += chunk;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constructor_validates_parameters() {
        let _ = Lzma1Decoder::new(3, 0, 2, 4096);
        // lc + lp = 5 is valid (Ruby parity: Ruby-toolchain archives,
        // e.g. BCJ2 sub-streams, carry lc = 7).
        let _ = Lzma1Decoder::new(3, 2, 0, 4096);
        assert!(std::panic::catch_unwind(|| Lzma1Decoder::new(9, 0, 0, 4096)).is_err());
        assert!(std::panic::catch_unwind(|| Lzma1Decoder::new(0, 5, 0, 4096)).is_err());
        assert!(std::panic::catch_unwind(|| Lzma1Decoder::new(0, 0, 5, 4096)).is_err());
        assert!(std::panic::catch_unwind(|| Lzma1Decoder::new(8, 4, 0, 4096)).is_err());
    }

    #[test]
    fn empty_input_with_known_zero_size_returns_empty() {
        // Range decoder still needs 5 init bytes, but the early return
        // for `uncompressed_size == 0` skips decode entirely.
        let mut d = Lzma1Decoder::new(3, 0, 2, 4096);
        let out = d.decode(&[0u8; 5], Some(0), true).expect("decode");
        assert!(out.is_empty());
    }

    /// Byte-at-a-time reference implementation of `copy_match`,
    /// preserving the original push-loop semantics.
    fn copy_match_reference(output: &mut Vec<u8>, distance: usize, length: u32) {
        let len = length as usize;
        let src_start = output.len() - distance - 1;
        for i in 0..len {
            let byte = output[src_start + i];
            output.push(byte);
        }
    }

    #[test]
    fn copy_match_matches_reference_for_all_shapes() {
        let seeds: &[&[u8]] = &[
            b"a",
            b"ab",
            b"abc",
            b"abcabcabc",
            b"the quick brown fox jumps over the lazy dog",
        ];
        for seed in seeds {
            for distance in 0..seed.len() {
                for length in [0u32, 1, 2, 3, 4, 7, 8, 15, 16, 31, 32, 64, 100, 273] {
                    let mut expected = seed.to_vec();
                    let mut actual = seed.to_vec();
                    copy_match_reference(&mut expected, distance, length);
                    Lzma1Decoder::copy_match(&mut actual, distance, length);
                    assert_eq!(
                        actual, expected,
                        "seed={seed:?} distance={distance} length={length}"
                    );
                }
            }
        }
    }

    #[test]
    fn copy_match_rle_and_long_distance_runs() {
        // Period 1 (distance 0) and period 2 (distance 1) RLE plus a
        // distance longer than the match itself.
        let mut out = vec![b'z'];
        Lzma1Decoder::copy_match(&mut out, 0, 300);
        assert_eq!(out.len(), 301);
        assert!(out.iter().all(|&b| b == b'z'));

        let mut out = b"ab".to_vec();
        Lzma1Decoder::copy_match(&mut out, 1, 16);
        assert_eq!(out, b"ababababababababab");

        let mut out = b"0123456789".to_vec();
        Lzma1Decoder::copy_match(&mut out, 9, 4);
        assert_eq!(out, b"01234567890123");
    }
}
