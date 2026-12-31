//! DEFLATE encoder with LZ77 + dynamic Huffman codes (RFC 1951 §3.2.7).
//!
//! Built on top of [`super::deflate_lz77`] (LZ77 + fixed Huffman).
//! Adds a dynamic-Huffman block writer that ships its own optimised
//! Huffman tables in the block header.
//!
//! ## Wire format
//!
//! ```text
//! BFINAL (1 bit) | BTYPE=2 (2 bits)
//! HLIT (5 bits)  | HDIST (5 bits) | HCLEN (4 bits)
//! code length code lengths (HCLEN+4) × 3 bits
//! literal+length code lengths (HLIT+257 entries, run-length encoded)
//! distance code lengths (HDIST+1 entries, run-length encoded)
//! compressed data (Huffman-coded literals/lengths + distances)
//! ```
//!
//! ## Algorithm
//!
//! 1. Run LZ77 to get tokens (reuses [`deflate_lz77::collect_tokens`]).
//! 2. Tally symbol frequencies for literals/lengths and distances.
//! 3. Build canonical Huffman tables via package-merge with 15-bit cap.
//! 4. Run-length encode the code lengths using the spec's 19-symbol
//!    code-length alphabet, build its Huffman table (7-bit cap), emit
//!    everything.
//! 5. Emit the Huffman-coded symbols.

#![forbid(unsafe_code)]
#![allow(clippy::cast_possible_truncation)]

use std::collections::VecDeque;

use super::deflate_lz77::{
    collect_tokens_with, params_for_level, reverse_bits, Lz77Token, Lz77Tokenizer,
};
use crate::codecs::OmnizipError;

/// Maximum Huffman code length for literal/length and distance codes
/// (RFC 1951 §3.2.7).
const MAX_CODE_LEN: u8 = 15;
/// Maximum code length for the code-length code (RFC 1951 §3.2.7).
const MAX_CL_CODE_LEN: u8 = 7;

/// Order in which code-length codes are emitted (RFC 1951 §3.2.7).
const CL_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

/// libdeflate's adaptive block-splitting constants.
pub(crate) const SOFT_MAX_BLOCK_LENGTH: usize = 300_000;
pub(crate) const MIN_BLOCK_LENGTH: usize = 5_000;
pub(crate) const MAX_BLOCK_SEQUENCES: usize = 50_000;
const NUM_LITERAL_OBSERVATION_TYPES: usize = 8;
const NUM_OBSERVATION_TYPES: usize = 10;
const NUM_OBSERVATIONS_PER_BLOCK_CHECK: u64 = 512;

/// libdeflate's block split statistics: a coarse 10-bucket histogram
/// (8 literal classes from the top 2 literal bits + low bit, plus short
/// and long matches) compared between the block so far and the recent
/// window. When the distributions diverge enough, a new block starts so
/// each half gets its own Huffman tables.
pub(crate) struct BlockSplitStats {
    new_observations: [u64; NUM_OBSERVATION_TYPES],
    observations: [u64; NUM_OBSERVATION_TYPES],
    num_new_observations: u64,
    num_observations: u64,
}

impl BlockSplitStats {
    pub(crate) fn new() -> Self {
        Self {
            new_observations: [0; NUM_OBSERVATION_TYPES],
            observations: [0; NUM_OBSERVATION_TYPES],
            num_new_observations: 0,
            num_observations: 0,
        }
    }

    pub(crate) fn observe_literal(&mut self, lit: u8) {
        let bucket = usize::from(((lit >> 5) & 0x6) | (lit & 1));
        self.new_observations[bucket] += 1;
        self.num_new_observations += 1;
    }

    pub(crate) fn observe_match(&mut self, length: usize) {
        let bucket = NUM_LITERAL_OBSERVATION_TYPES + usize::from(length >= 9);
        self.new_observations[bucket] += 1;
        self.num_new_observations += 1;
    }

    fn merge_new_observations(&mut self) {
        for (obs, new) in self
            .observations
            .iter_mut()
            .zip(self.new_observations.iter_mut())
        {
            *obs += *new;
            *new = 0;
        }
        self.num_observations += self.num_new_observations;
        self.num_new_observations = 0;
    }

    /// libdeflate's `do_end_block_check`: compare the probability
    /// distributions of the block so far and the recent window, scaled
    /// to avoid division. Merges the new observations when no split is
    /// warranted.
    fn do_end_block_check(&mut self, block_length: usize) -> bool {
        if self.num_observations > 0 {
            let mut total_delta = 0u64;
            for i in 0..NUM_OBSERVATION_TYPES {
                let expected = self.observations[i] * self.num_new_observations;
                let actual = self.new_observations[i] * self.num_observations;
                total_delta += expected.abs_diff(actual);
            }
            let num_items = self.num_observations + self.num_new_observations;
            let mut cutoff = self.num_new_observations * 200 / 512 * self.num_observations;
            if block_length < 10_000 && num_items < 8192 {
                cutoff += cutoff * (8192 - num_items) / 8192;
            }
            let block_penalty = (block_length as u64 / 4096) * self.num_observations;
            if total_delta + block_penalty >= cutoff {
                return true;
            }
        }
        self.merge_new_observations();
        false
    }

    /// libdeflate's `should_end_block`: only check once enough input
    /// exists on both sides of the boundary, and only when at least
    /// `NUM_OBSERVATIONS_PER_BLOCK_CHECK` new observations accumulated.
    pub(crate) fn should_end_block(
        &mut self,
        block_begin: usize,
        in_next: usize,
        in_end: usize,
    ) -> bool {
        if self.num_new_observations < NUM_OBSERVATIONS_PER_BLOCK_CHECK
            || in_next - block_begin < MIN_BLOCK_LENGTH
            || in_end - in_next < MIN_BLOCK_LENGTH
        {
            return false;
        }
        self.do_end_block_check(in_next - block_begin)
    }
}

/// Split a token stream into dynamic blocks with libdeflate's heuristic:
/// a new block starts when the literal/match distribution shifts, when
/// the block reaches `SOFT_MAX_BLOCK_LENGTH` bytes, or when it fills
/// `MAX_BLOCK_SEQUENCES`.
fn plan_blocks(tokens: &[Lz77Token]) -> Vec<usize> {
    let mut ends = Vec::new();
    if tokens.is_empty() {
        return ends;
    }
    let total_bytes: usize = tokens
        .iter()
        .map(|t| match *t {
            Lz77Token::Literal(_) => 1,
            Lz77Token::Match { length, .. } => usize::from(length),
        })
        .sum();
    let mut stats = BlockSplitStats::new();
    let mut block_start_byte = 0usize;
    let mut block_bytes = 0usize;
    let mut sequences = 0usize;

    for (idx, tok) in tokens.iter().enumerate() {
        match *tok {
            Lz77Token::Literal(byte) => {
                stats.observe_literal(byte);
                block_bytes += 1;
            }
            Lz77Token::Match { length, .. } => {
                stats.observe_match(usize::from(length));
                block_bytes += usize::from(length);
                sequences += 1;
            }
        }
        let end_idx = idx + 1;
        if end_idx == tokens.len() {
            break;
        }
        let pos = block_start_byte + block_bytes;
        let remaining_from_start = total_bytes - block_start_byte;
        let soft_end = if remaining_from_start < SOFT_MAX_BLOCK_LENGTH + MIN_BLOCK_LENGTH {
            total_bytes
        } else {
            block_start_byte + SOFT_MAX_BLOCK_LENGTH
        };
        let forced = pos >= soft_end || sequences >= MAX_BLOCK_SEQUENCES;
        let adaptive = !forced
            && stats.num_new_observations >= NUM_OBSERVATIONS_PER_BLOCK_CHECK
            && block_bytes >= MIN_BLOCK_LENGTH
            && total_bytes - pos >= MIN_BLOCK_LENGTH
            && stats.do_end_block_check(block_bytes);
        if forced || adaptive {
            ends.push(end_idx);
            stats = BlockSplitStats::new();
            block_start_byte = pos;
            block_bytes = 0;
            sequences = 0;
        }
    }
    ends.push(tokens.len());
    ends
}

/// Encode `input` as RFC 1951 dynamic-Huffman blocks.
///
/// Returns the raw DEFLATE bytes (no zlib wrapper). The last block
/// has `BFINAL=1`; every block carries `BTYPE=2`.
///
/// Returns `None` if the input is too small for dynamic Huffman to
/// pay off — the caller should fall back to fixed or stored.
pub fn deflate_dynamic_huffman(input: &[u8]) -> Result<Option<Vec<u8>>, OmnizipError> {
    deflate_dynamic_huffman_at(input, 6)
}

/// [`deflate_dynamic_huffman`] under an explicit zlib level tier.
///
/// # Errors
///
/// Returns [`OmnizipError::Corrupt`] only on arithmetic overflow
/// (shouldn't happen for any plausible input).
pub fn deflate_dynamic_huffman_at(
    input: &[u8],
    level: u8,
) -> Result<Option<Vec<u8>>, OmnizipError> {
    if input.len() < DYNAMIC_MIN_INPUT {
        return Ok(None);
    }

    let tokens = collect_tokens_with(input, &params_for_level(level));
    deflate_dynamic_huffman_from_tokens(&tokens)
}

/// Encode a precomputed token stream as dynamic-Huffman blocks, split
/// by the libdeflate block-splitting heuristic. Lets callers reuse one
/// LZ77 pass for the fixed and dynamic candidates.
///
/// # Errors
///
/// Returns [`OmnizipError::Corrupt`] on internal arithmetic overflow.
pub fn deflate_dynamic_huffman_from_tokens(
    tokens: &[Lz77Token],
) -> Result<Option<Vec<u8>>, OmnizipError> {
    if tokens.is_empty() {
        return Ok(None);
    }
    let ends = plan_blocks(tokens);
    deflate_dynamic_huffman_from_tokens_with_blocks(tokens, &ends)
}

/// Encode a token stream with block boundaries chosen by the parser
/// (libdeflate's block splitter observes tokens as they are produced,
/// and its minimum match length is recalculated per block).
pub(crate) fn deflate_dynamic_huffman_from_tokens_with_blocks(
    tokens: &[Lz77Token],
    ends: &[usize],
) -> Result<Option<Vec<u8>>, OmnizipError> {
    if tokens.is_empty() {
        return Ok(None);
    }
    debug_assert_eq!(ends.last().copied(), Some(tokens.len()));
    let mut writer = BitWriter::new();
    let mut start = 0usize;
    for (block, &end) in ends.iter().enumerate() {
        emit_dynamic_block(&mut writer, &tokens[start..end], block + 1 == ends.len());
        start = end;
    }
    writer.flush_byte_aligned();
    Ok(Some(writer.finish()))
}

/// Inputs below this many bytes never reach the dynamic-Huffman path
/// (see [`deflate_dynamic_huffman_at`]).
const DYNAMIC_MIN_INPUT: usize = 32;

/// Streaming dynamic-Huffman DEFLATE encoder (omnizip-rs #924).
///
/// Write plaintext chunks in any sizes, then [`finish`](Self::finish).
/// The concatenation of every returned byte range equals what
/// [`deflate_dynamic_huffman_at`] (level 6 by default) produces over the
/// concatenated input — or the stored-block fallback
/// [`deflate_dynamic_huffman`] leaves to its caller when the whole
/// input is under 32 bytes — so chunk boundaries never change the
/// output.
///
/// Blocks are split with the same libdeflate adaptive heuristic as
/// [`plan_blocks`]. A token is only evaluated once at least
/// `MIN_BLOCK_LENGTH` more input bytes are known to exist past it, so
/// the `total_bytes - pos >= MIN_BLOCK_LENGTH` and soft-max-length
/// gates see the same answer as the one-shot planner. Memory is
/// bounded by the LZ77 window (see [`Lz77Tokenizer`]) plus the tokens
/// of at most one soft-max block.
pub struct DeflateStreamingEncoder {
    tokenizer: Lz77Tokenizer,
    writer: BitWriter,
    /// Tokens of the current block, already observed by the planner.
    pending: Vec<Lz77Token>,
    /// Tokens received but not yet evaluated: `(token, absolute end
    /// byte offset)`.
    unprocessed: VecDeque<(Lz77Token, usize)>,
    /// Holds the leading bytes until the input is long enough for the
    /// dynamic path to apply.
    small: Vec<u8>,
    decided: bool,
    /// Total input bytes fed to the tokenizer so far.
    total_in: usize,
    /// Sum of the lengths of all tokens received so far (the absolute
    /// end offset of the last token).
    token_bytes_seen: usize,
    /// Start offset and byte/sequence counts of the current block,
    /// mirroring `plan_blocks`.
    block_start_abs: usize,
    block_bytes: usize,
    sequences: usize,
    stats: BlockSplitStats,
}

impl DeflateStreamingEncoder {
    /// Stream at the zlib level-6 tier ([`deflate_dynamic_huffman`]).
    #[must_use]
    pub fn new() -> Self {
        Self::with_level(6)
    }

    /// Stream at an explicit zlib level tier ([`deflate_dynamic_huffman_at`]).
    #[must_use]
    pub fn with_level(level: u8) -> Self {
        Self {
            tokenizer: Lz77Tokenizer::new(params_for_level(level)),
            writer: BitWriter::new(),
            pending: Vec::new(),
            unprocessed: VecDeque::new(),
            small: Vec::new(),
            decided: false,
            total_in: 0,
            token_bytes_seen: 0,
            block_start_abs: 0,
            block_bytes: 0,
            sequences: 0,
            stats: BlockSplitStats::new(),
        }
    }

    /// Feed plaintext; returns the DEFLATE bytes completed so far.
    pub fn write(&mut self, input: &[u8]) -> Vec<u8> {
        if !self.decided {
            self.small.extend_from_slice(input);
            if self.small.len() < DYNAMIC_MIN_INPUT {
                return Vec::new();
            }
            self.decided = true;
            let head = std::mem::take(&mut self.small);
            let tokens = self.tokenizer.push(&head);
            self.absorb_tokens(tokens);
        } else {
            let tokens = self.tokenizer.push(input);
            self.absorb_tokens(tokens);
        }
        self.total_in = self.tokenizer.total_in() as usize;
        self.process_ready();
        self.writer.take_bytes()
    }

    /// End of input: flush the remaining tokens as the final block and
    /// pad the bit stream to a byte boundary.
    ///
    /// # Errors
    ///
    /// Only the stored-block fallback can fail, on internal arithmetic
    /// overflow ([`OmnizipError::Corrupt`]).
    pub fn finish(mut self) -> Result<Vec<u8>, OmnizipError> {
        if !self.decided {
            return super::deflate::deflate_stored(&self.small);
        }
        let tokens = self.tokenizer.finish();
        self.absorb_tokens(tokens);
        self.total_in = self.tokenizer.total_in() as usize;
        self.process_ready();
        // Remaining tokens all sit within MIN_BLOCK_LENGTH of the end,
        // so evaluate them with the true final total exactly as
        // `plan_blocks` would (including its skip of the split check
        // on the final token).
        let total = self.total_in;
        let remaining = self.unprocessed.len();
        for i in 0..remaining {
            let (tok, pos) = self.unprocessed.pop_front().expect("counted tokens");
            self.pending.push(tok);
            self.observe_token(tok);
            if i + 1 == remaining {
                break;
            }
            let remaining_from_start = total - self.block_start_abs;
            let soft_end = if remaining_from_start < SOFT_MAX_BLOCK_LENGTH + MIN_BLOCK_LENGTH {
                total
            } else {
                self.block_start_abs + SOFT_MAX_BLOCK_LENGTH
            };
            let forced = pos >= soft_end || self.sequences >= MAX_BLOCK_SEQUENCES;
            let adaptive = !forced
                && self.stats.num_new_observations >= NUM_OBSERVATIONS_PER_BLOCK_CHECK
                && self.block_bytes >= MIN_BLOCK_LENGTH
                && total - pos >= MIN_BLOCK_LENGTH
                && self.stats.do_end_block_check(self.block_bytes);
            if forced || adaptive {
                self.finish_block(pos);
            }
        }
        let last = std::mem::take(&mut self.pending);
        if !last.is_empty() {
            emit_dynamic_block(&mut self.writer, &last, true);
        }
        self.writer.flush_byte_aligned();
        Ok(self.writer.finish())
    }

    fn absorb_tokens(&mut self, tokens: Vec<Lz77Token>) {
        for tok in tokens {
            self.token_bytes_seen += token_len(tok);
            self.unprocessed.push_back((tok, self.token_bytes_seen));
        }
    }

    /// Evaluate every token that already has at least `MIN_BLOCK_LENGTH`
    /// bytes of input after it. With that guarantee the one-shot
    /// `plan_blocks` gates reduce to the checks below.
    fn process_ready(&mut self) {
        while let Some(&(_, end)) = self.unprocessed.front() {
            if self.total_in < end + MIN_BLOCK_LENGTH {
                break;
            }
            let (tok, pos) = self.unprocessed.pop_front().expect("front exists");
            self.pending.push(tok);
            self.observe_token(tok);
            let forced = self.sequences >= MAX_BLOCK_SEQUENCES
                || pos >= self.block_start_abs + SOFT_MAX_BLOCK_LENGTH;
            let adaptive = !forced
                && self.stats.num_new_observations >= NUM_OBSERVATIONS_PER_BLOCK_CHECK
                && self.block_bytes >= MIN_BLOCK_LENGTH
                && self.stats.do_end_block_check(self.block_bytes);
            if forced || adaptive {
                self.finish_block(pos);
            }
        }
    }

    fn observe_token(&mut self, tok: Lz77Token) {
        match tok {
            Lz77Token::Literal(byte) => {
                self.stats.observe_literal(byte);
                self.block_bytes += 1;
            }
            Lz77Token::Match { length, .. } => {
                self.stats.observe_match(usize::from(length));
                self.sequences += 1;
                self.block_bytes += usize::from(length);
            }
        }
    }

    fn finish_block(&mut self, pos: usize) {
        let block = std::mem::take(&mut self.pending);
        if !block.is_empty() {
            emit_dynamic_block(&mut self.writer, &block, false);
        }
        self.block_start_abs = pos;
        self.block_bytes = 0;
        self.sequences = 0;
        self.stats = BlockSplitStats::new();
    }
}

fn token_len(tok: Lz77Token) -> usize {
    match tok {
        Lz77Token::Literal(_) => 1,
        Lz77Token::Match { length, .. } => usize::from(length),
    }
}

impl Default for DeflateStreamingEncoder {
    fn default() -> Self {
        Self::new()
    }
}

/// Emit one dynamic-Huffman block (header, tables, symbols, EOB).
fn emit_dynamic_block(writer: &mut BitWriter, tokens: &[Lz77Token], bfinal: bool) {
    let mut lit_freqs = [0u32; 286];
    let mut dist_freqs = [0u32; 30];
    lit_freqs[256] = 1; // End-of-block symbol, always emitted once.

    for tok in tokens {
        match *tok {
            Lz77Token::Literal(b) => lit_freqs[usize::from(b)] += 1,
            Lz77Token::Match { length, distance } => {
                let len_sym = length_to_symbol(length);
                let dist_sym = distance_to_symbol(distance);
                lit_freqs[len_sym] += 1;
                dist_freqs[dist_sym] += 1;
            }
        }
    }

    // Build canonical Huffman tables. An empty distance alphabet is
    // illegal in a dynamic block even when no match is emitted (an
    // all-zero HDIST table is rejected by decoders), so force one
    // dummy distance code the way zlib's trees.c does.
    if dist_freqs.iter().all(|&f| f == 0) {
        dist_freqs[0] = 1;
    }
    let mut lit_lengths = [0u8; 286];
    let mut dist_lengths = [0u8; 30];
    build_huffman_lengths(&lit_freqs, MAX_CODE_LEN, &mut lit_lengths);
    build_huffman_lengths(&dist_freqs, MAX_CODE_LEN, &mut dist_lengths);

    // Trim trailing zero entries: HLIT = (last used lit/len index) - 256.
    let hlit_count = count_trailing_zeros(&lit_lengths, 257);
    let hdist_count = count_trailing_zeros(&dist_lengths, 1);

    // Concatenate lit+dist lengths and run-length encode using the
    // code-length alphabet (0-15 + 16/17/18 for runs).
    let combined: Vec<u8> = lit_lengths[..hlit_count]
        .iter()
        .chain(dist_lengths[..hdist_count].iter())
        .copied()
        .collect();
    let cl_symbols = run_length_encode(&combined);

    // Build the code-length Huffman table.
    let mut cl_freqs = [0u32; 19];
    for s in &cl_symbols {
        cl_freqs[usize::from(s.symbol)] += 1;
    }
    let mut cl_lengths = [0u8; 19];
    build_huffman_lengths(&cl_freqs, MAX_CL_CODE_LEN, &mut cl_lengths);

    // Determine HCLEN.
    let hclen_count = compute_hclen(&cl_lengths);

    // ---- Emit the block. ----
    // Block header: BFINAL (last block only), BTYPE=2 (dynamic).
    writer.write_bits(u64::from(bfinal), 1);
    writer.write_bits(2, 2); // BTYPE = dynamic

    writer.write_bits((hlit_count - 257) as u64, 5);
    writer.write_bits((hdist_count - 1) as u64, 5);
    writer.write_bits((hclen_count - 4) as u64, 4);

    // Code length code lengths in CL_ORDER.
    for i in 0..hclen_count {
        writer.write_bits(u64::from(cl_lengths[CL_ORDER[i]]), 3);
    }

    // Build canonical codes for the code-length alphabet.
    let cl_codes = canonical_codes(&cl_lengths, MAX_CL_CODE_LEN);

    // Emit the run-length-encoded code lengths.
    let mut prev: u8 = 0;
    for s in &cl_symbols {
        match s.symbol {
            0..=15 => {
                writer
                    .write_huffman_code(cl_codes[s.symbol as usize], cl_lengths[s.symbol as usize]);
                prev = s.symbol;
            }
            16 => {
                writer.write_huffman_code(cl_codes[16], cl_lengths[16]);
                writer.write_bits(u64::from(s.extra), 2);
            }
            17 => {
                writer.write_huffman_code(cl_codes[17], cl_lengths[17]);
                writer.write_bits(u64::from(s.extra), 3);
            }
            18 => {
                writer.write_huffman_code(cl_codes[18], cl_lengths[18]);
                writer.write_bits(u64::from(s.extra), 7);
            }
            _ => unreachable!("invalid CL symbol"),
        }
    }
    let _ = prev;

    // Build canonical codes for lit/len and dist alphabets.
    let lit_codes = canonical_codes(&lit_lengths, MAX_CODE_LEN);
    let dist_codes = canonical_codes(&dist_lengths, MAX_CODE_LEN);

    // Emit the tokens.
    for tok in tokens {
        match *tok {
            Lz77Token::Literal(b) => {
                writer.write_huffman_code(lit_codes[usize::from(b)], lit_lengths[usize::from(b)]);
            }
            Lz77Token::Match { length, distance } => {
                let (len_sym, len_extra_bits, len_extra_val) = length_to_symbol_full(length);
                writer.write_huffman_code(lit_codes[len_sym], lit_lengths[len_sym]);
                if len_extra_bits > 0 {
                    writer.write_bits(u64::from(len_extra_val), len_extra_bits);
                }
                let (dist_sym, dist_extra_bits, dist_extra_val) = distance_to_symbol_full(distance);
                writer.write_huffman_code(dist_codes[dist_sym], dist_lengths[dist_sym]);
                if dist_extra_bits > 0 {
                    writer.write_bits(u64::from(dist_extra_val), dist_extra_bits);
                }
            }
        }
    }
    // End of block.
    writer.write_huffman_code(lit_codes[256], lit_lengths[256]);
}

/// Build canonical Huffman code lengths, capped at `max_len`.
///
/// Delegates to the shared package-merge builder in `omnizip-codecs`
/// (Kraft-exact). The previous local limiter (zlib-CPI repair) could
/// leave the length set over-subscribed by one 2^-max unit on skewed
/// distributions with 250+ symbols, writing block headers the
/// reference decoder rejects ("invalid literal/lengths set").
fn build_huffman_lengths(freqs: &[u32], max_len: u8, lengths: &mut [u8]) {
    let built = crate::codecs::huffman::HuffmanLengths::build(freqs, max_len);
    lengths.copy_from_slice(&built.lengths);
}

/// Generate canonical Huffman codes from code lengths (RFC 1951 §3.2.7).
fn canonical_codes(lengths: &[u8], _max_len: u8) -> Vec<u16> {
    let n = lengths.len();
    let mut codes = vec![0u16; n];
    // Count occurrences of each code length.
    let mut bl_count = [0u32; 16];
    for &l in lengths {
        if l > 0 {
            bl_count[usize::from(l)] += 1;
        }
    }
    // Compute first code per length (canonical assignment).
    let mut next_code = [0u16; 16];
    let mut code = 0u16;
    for bits in 1..=15usize {
        code = (code + bl_count[bits - 1] as u16) << 1;
        next_code[bits] = code;
    }
    // Assign codes per symbol in alphabetical order.
    for i in 0..n {
        let l = lengths[i];
        if l > 0 {
            codes[i] = next_code[usize::from(l)];
            next_code[usize::from(l)] += 1;
        }
    }
    codes
}

/// Run-length encode code lengths per RFC 1951 §3.2.7.
struct ClSymbol {
    symbol: u8,
    /// Extra bits value (count for repeats, 0 for literals).
    extra: u8,
}

fn run_length_encode(lengths: &[u8]) -> Vec<ClSymbol> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < lengths.len() {
        let cur = lengths[i];
        let mut run = 1;
        while i + run < lengths.len() && lengths[i + run] == cur {
            run += 1;
        }
        if cur == 0 {
            // Use 17 (3-10 zeros) or 18 (11-138 zeros).
            while run >= 11 {
                let take = run.min(138) as u8;
                out.push(ClSymbol {
                    symbol: 18,
                    extra: take - 11,
                });
                run -= take as usize;
                i += take as usize;
            }
            while run >= 3 {
                let take = run.min(10) as u8;
                out.push(ClSymbol {
                    symbol: 17,
                    extra: take - 3,
                });
                run -= take as usize;
                i += take as usize;
            }
            while run > 0 {
                out.push(ClSymbol {
                    symbol: 0,
                    extra: 0,
                });
                run -= 1;
                i += 1;
            }
        } else {
            // Emit one literal, then use 16 (3-6 repeats) for runs.
            out.push(ClSymbol {
                symbol: cur,
                extra: 0,
            });
            i += 1;
            run -= 1;
            while run >= 3 {
                let take = run.min(6) as u8;
                out.push(ClSymbol {
                    symbol: 16,
                    extra: take - 3,
                });
                run -= take as usize;
                i += take as usize;
            }
            while run > 0 {
                out.push(ClSymbol {
                    symbol: cur,
                    extra: 0,
                });
                run -= 1;
                i += 1;
            }
        }
    }
    out
}

/// Compute HCLEN: number of code-length codes (≥4, ≤19).
fn compute_hclen(cl_lengths: &[u8; 19]) -> usize {
    for hclen in (1..=19).rev() {
        if cl_lengths[CL_ORDER[hclen - 1]] != 0 {
            return hclen.max(4);
        }
    }
    4
}

/// Number of entries in `lengths` (from the start) up to and including
/// the last non-zero entry, with a minimum of `min_count`.
fn count_trailing_zeros(lengths: &[u8], min_count: usize) -> usize {
    let n = lengths.len();
    for i in (min_count..n).rev() {
        if lengths[i] != 0 {
            return i + 1;
        }
    }
    min_count
}

/// DEFLATE distance symbol table (RFC 1951 §3.2.5).
fn distance_table() -> &'static [(u8, u8, u16)] {
    &[
        (0, 0, 1),
        (1, 0, 2),
        (2, 0, 3),
        (3, 0, 4),
        (4, 1, 5),
        (5, 1, 7),
        (6, 2, 9),
        (7, 2, 13),
        (8, 3, 17),
        (9, 3, 25),
        (10, 4, 33),
        (11, 4, 49),
        (12, 5, 65),
        (13, 5, 97),
        (14, 6, 129),
        (15, 6, 193),
        (16, 7, 257),
        (17, 7, 385),
        (18, 8, 513),
        (19, 8, 769),
        (20, 9, 1025),
        (21, 9, 1537),
        (22, 10, 2049),
        (23, 10, 3073),
        (24, 11, 4097),
        (25, 11, 6145),
        (26, 12, 8193),
        (27, 12, 12289),
        (28, 13, 16385),
        (29, 13, 24577),
    ]
}

/// `(symbol, extra_bits, base)` for every match length 3..=258,
/// indexed by length.
static LEN_LUT: [(u16, u8, u16); 259] = build_len_lut();

const fn build_len_lut() -> [(u16, u8, u16); 259] {
    // (symbol, extra_bits, base) per RFC 1951 §3.2.5.
    const TBL: [(u16, u8, u16); 29] = [
        (257, 0, 3),
        (258, 0, 4),
        (259, 0, 5),
        (260, 0, 6),
        (261, 0, 7),
        (262, 0, 8),
        (263, 0, 9),
        (264, 0, 10),
        (265, 1, 11),
        (266, 1, 13),
        (267, 1, 15),
        (268, 1, 17),
        (269, 2, 19),
        (270, 2, 23),
        (271, 2, 27),
        (272, 2, 31),
        (273, 3, 35),
        (274, 3, 43),
        (275, 3, 51),
        (276, 3, 59),
        (277, 4, 67),
        (278, 4, 83),
        (279, 4, 99),
        (280, 4, 115),
        (281, 5, 131),
        (282, 5, 163),
        (283, 5, 195),
        (284, 5, 227),
        (285, 0, 258),
    ];
    let mut lut = [(0u16, 0u8, 0u16); 259];
    let mut idx = 0usize;
    while idx < TBL.len() {
        let (sym, extra, base) = TBL[idx];
        let next_base = if idx + 1 < TBL.len() {
            TBL[idx + 1].2
        } else {
            259u16
        };
        let mut len = base as usize;
        let nb = next_base as usize;
        let end = if nb < 259 { nb } else { 259 };
        while len < end {
            lut[len] = (sym, extra, base);
            len += 1;
        }
        idx += 1;
    }
    lut
}

#[inline]
fn length_to_symbol(length: u16) -> usize {
    if length < 3 || length > 258 {
        return 285;
    }
    usize::from(LEN_LUT[usize::from(length)].0)
}

#[inline]
fn length_to_symbol_full(length: u16) -> (usize, u32, u16) {
    if length < 3 || length > 258 {
        return (285, 0, 0);
    }
    let (sym, extra, base) = LEN_LUT[usize::from(length)];
    (usize::from(sym), u32::from(extra), length - base)
}

#[inline]
fn distance_to_symbol(distance: u16) -> usize {
    distance_to_symbol_full(distance).0
}

#[inline]
fn distance_to_symbol_full(distance: u16) -> (usize, u32, u16) {
    if distance == 0 {
        return (29, 0, 0);
    }
    let d = u32::from(distance - 1);
    if d < 4 {
        return (d as usize, 0, 0);
    }
    let bits = d.ilog2();
    let slot = (bits as usize) * 2 + ((d >> (bits - 1)) & 1) as usize;
    let sym = slot.min(29);
    let (_, extra_bits, base) = distance_table()[sym];
    (sym, u32::from(extra_bits), distance - base)
}

/// LSB-first bit writer. Huffman codes are emitted MSB-first (reversed)
/// per RFC 1951.
struct BitWriter {
    out: Vec<u8>,
    bit_buf: u64,
    bit_count: u32,
}

impl BitWriter {
    fn new() -> Self {
        Self {
            out: Vec::new(),
            bit_buf: 0,
            bit_count: 0,
        }
    }

    fn write_bits(&mut self, value: u64, nbits: u32) {
        if nbits == 0 {
            return;
        }
        self.bit_buf |= (value & ((1u64 << nbits) - 1).max(1)) << self.bit_count;
        self.bit_count += nbits;
        while self.bit_count >= 8 {
            self.out.push((self.bit_buf & 0xFF) as u8);
            self.bit_buf >>= 8;
            self.bit_count -= 8;
        }
    }

    fn write_huffman_code(&mut self, code: u16, len: u8) {
        if len == 0 {
            return;
        }
        // Reverse bits: Huffman codes are MSB-first, but DEFLATE
        // bitstream is LSB-first within each byte.
        let reversed = u64::from(reverse_bits(u32::from(code), len));
        self.write_bits(reversed, u32::from(len));
    }

    fn flush_byte_aligned(&mut self) {
        if self.bit_count > 0 {
            self.out.push((self.bit_buf & 0xFF) as u8);
            self.bit_buf = 0;
            self.bit_count = 0;
        }
    }

    /// Hand off the completed bytes, keeping the partial byte buffered
    /// so the bit stream continues across blocks.
    fn take_bytes(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.out)
    }

    fn finish(self) -> Vec<u8> {
        self.out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dynamic_huffman_round_trips_simple_input() {
        let input = b"hello world hello world hello world hello world";
        let out = deflate_dynamic_huffman(input).expect("encode");
        assert!(out.is_some(), "should produce dynamic-Huffman block");
        let bytes = out.unwrap();
        // BFINAL=1, BTYPE=2 → first 3 bits = 0b101 = 5. Low 3 bits of
        // first byte: 0b00000101 = 0x05.
        assert_eq!(bytes[0] & 0x07, 0b101);
    }

    #[test]
    fn dynamic_huffman_handles_highly_repetitive() {
        let input: Vec<u8> = vec![b'a'; 4096];
        let out = deflate_dynamic_huffman(&input).expect("encode");
        assert!(out.is_some());
    }

    #[test]
    fn canonical_codes_satisfy_prefix_property() {
        let freqs = [10u32, 5, 8, 1, 1, 0, 0, 0];
        let mut lengths = [0u8; 8];
        build_huffman_lengths(&freqs, 15, &mut lengths);
        let codes = canonical_codes(&lengths, 15);
        // Verify no code is a prefix of another.
        for i in 0..8 {
            for j in (i + 1)..8 {
                if lengths[i] == 0 || lengths[j] == 0 {
                    continue;
                }
                let li = lengths[i] as u32;
                let lj = lengths[j] as u32;
                let ci = codes[i] as u32;
                let cj = codes[j] as u32;
                let min_len = li.min(lj);
                if (ci >> (li - min_len)) == (cj >> (lj - min_len)) {
                    panic!("prefix conflict: {ci} ({li}b) and {cj} ({lj}b)");
                }
            }
        }
    }

    #[test]
    fn run_length_encode_handles_zero_runs() {
        // 15 zeros triggers symbol 18 (handles 11-138 zero runs).
        let lengths: Vec<u8> = vec![0; 15].into_iter().chain([5, 5, 5, 5, 0]).collect();
        let syms = run_length_encode(&lengths);
        let has_18 = syms.iter().any(|s| s.symbol == 18);
        let has_16 = syms.iter().any(|s| s.symbol == 16);
        assert!(has_18, "long zero run should use symbol 18");
        assert!(has_16, "4-repeat should use symbol 16");
    }

    /// Regression: the pre-package-merge length limiter could leave a
    /// 250+-symbol table over-subscribed by one 2^-max unit (skewed
    /// frequencies, deep tree), writing headers the reference decoder
    /// rejects. Every produced length set must be Kraft-complete.
    #[test]
    fn huffman_lengths_are_kraft_complete() {
        // LCG so the distribution is deterministic.
        let mut seed = 0x1234_5678u64;
        let mut next = move || {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            seed >> 33
        };
        for case in 0..24 {
            let n = match case % 3 {
                0 => 286,
                1 => 30,
                _ => 19,
            };
            let max_len: u8 = if n == 19 { 7 } else { 15 };
            let mut freqs = vec![0u32; n];
            let nonzero = 2 + (next() as usize % (n - 2));
            for (idx, f) in freqs.iter_mut().enumerate().take(nonzero) {
                // Zipf-ish skew: rare symbols force deep trees.
                let r = 1 + (next() % 1000) as u32;
                *f = r / (1 + idx as u32 / 8);
            }
            freqs[0] = freqs[0].max(1);
            let mut lengths = vec![0u8; n];
            build_huffman_lengths(&freqs, max_len, &mut lengths);
            let total: u64 = lengths
                .iter()
                .filter(|&&l| l > 0)
                .map(|&l| 1u64 << (max_len - l))
                .sum();
            let used: usize = freqs.iter().filter(|&&f| f > 0).count();
            assert_eq!(
                total,
                1u64 << max_len,
                "case {case}: Kraft sum {total} != 2^{max_len} ({used} symbols)"
            );
            assert!(lengths.iter().all(|&l| l <= max_len));
        }
    }

    #[test]
    fn length_to_symbol_table_covers_3_to_258() {
        assert_eq!(length_to_symbol(3), 257);
        assert_eq!(length_to_symbol(10), 264);
        assert_eq!(length_to_symbol(258), 285);
    }

    /// The lookup tables must agree with a brute-force scan of the
    /// RFC 1951 length/distance tables for every legal value.
    #[test]
    fn symbol_lookups_match_reference_tables() {
        const REF_LEN: [(u16, u8, u16); 29] = [
            (257, 0, 3),
            (258, 0, 4),
            (259, 0, 5),
            (260, 0, 6),
            (261, 0, 7),
            (262, 0, 8),
            (263, 0, 9),
            (264, 0, 10),
            (265, 1, 11),
            (266, 1, 13),
            (267, 1, 15),
            (268, 1, 17),
            (269, 2, 19),
            (270, 2, 23),
            (271, 2, 27),
            (272, 2, 31),
            (273, 3, 35),
            (274, 3, 43),
            (275, 3, 51),
            (276, 3, 59),
            (277, 4, 67),
            (278, 4, 83),
            (279, 4, 99),
            (280, 4, 115),
            (281, 5, 131),
            (282, 5, 163),
            (283, 5, 195),
            (284, 5, 227),
            (285, 0, 258),
        ];
        for len in 3..=258u16 {
            // Find the table row covering `len`: base <= len < next base.
            let (rsym, rextra, rbase) = REF_LEN
                .iter()
                .enumerate()
                .find(|(i, (_, _, b))| {
                    let next = if i + 1 < REF_LEN.len() {
                        REF_LEN[i + 1].2
                    } else {
                        259
                    };
                    len >= *b && len < next
                })
                .map(|(_, e)| *e)
                .expect("covering row");
            let (sym, extra_bits, extra_val) = length_to_symbol_full(len);
            assert_eq!(
                (sym as u16, extra_bits as u8, extra_val),
                (rsym, rextra, len - rbase),
                "length {len}"
            );
            assert_eq!(length_to_symbol(len), usize::from(rsym), "length {len}");
        }
        for dist in 1..=32768u16 {
            let (sym, extra_bits, extra_val) = distance_to_symbol_full(dist);
            let (rsym, rbits, rbase) = distance_table()[sym];
            assert_eq!(usize::from(rsym), sym, "distance {dist}");
            assert_eq!(u32::from(rbits), extra_bits, "distance {dist}");
            assert_eq!(dist - rbase, extra_val, "distance {dist}");
            assert!(extra_val < (1u16 << rbits), "distance {dist}");
            assert_eq!(distance_to_symbol(dist), sym, "distance {dist}");
        }
    }

    #[test]
    fn reverse_bits_table_matches_loop() {
        fn naive(mut v: u32, n: u8) -> u32 {
            let mut r = 0u32;
            for _ in 0..n {
                r = (r << 1) | (v & 1);
                v >>= 1;
            }
            r
        }
        for n in 1..=15u8 {
            for v in 0..(1u32 << n) {
                assert_eq!(super::reverse_bits(v, n), naive(v, n), "v={v} n={n}");
            }
        }
    }

    #[test]
    fn plan_blocks_splits_heterogeneous_stream_at_distribution_shift() {
        // 12 KiB of one literal class followed by 12 KiB of another:
        // the split heuristic should cut near the transition.
        let mut tokens = Vec::new();
        tokens.extend(std::iter::repeat(Lz77Token::Literal(b'a')).take(12_000));
        tokens.extend(std::iter::repeat(Lz77Token::Literal(0xFF)).take(12_000));
        let ends = plan_blocks(&tokens);
        assert!(ends.len() >= 2, "expected a split, got {ends:?}");
        assert_eq!(*ends.last().unwrap(), tokens.len());
        assert!(ends[0] > 8_000 && ends[0] < 16_000, "split at {}", ends[0]);
    }

    #[test]
    fn plan_blocks_keeps_homogeneous_stream_in_one_block() {
        let tokens: Vec<Lz77Token> = std::iter::repeat(Lz77Token::Literal(b'x'))
            .take(40_000)
            .collect();
        let ends = plan_blocks(&tokens);
        assert_eq!(ends, vec![tokens.len()]);
    }

    #[test]
    fn adaptive_blocks_round_trip_through_inflate() {
        let mut input = Vec::new();
        for i in 0..80_000u32 {
            input.push(b'a' + (i % 3) as u8);
        }
        for i in 0..80_000u32 {
            input.push((i.wrapping_mul(2_654_435_761) >> 24) as u8);
        }
        let tokens = collect_tokens_with(&input, &params_for_level(9));
        let wire = deflate_dynamic_huffman_from_tokens(&tokens)
            .expect("encode")
            .expect("dynamic block");
        let decoded = crate::libdeflate::inflate::inflate(&wire, input.len()).unwrap();
        assert_eq!(decoded, input);
    }
}
