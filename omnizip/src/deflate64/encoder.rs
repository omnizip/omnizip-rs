//! Deflate64 encoder: LZ77 match finding + Huffman coding + container framing.
//!
//! Direct port of:
//! - `omnizip/lib/omnizip/algorithms/deflate64/lz77_encoder.rb`
//! - `omnizip/lib/omnizip/algorithms/deflate64/encoder.rb`
//! - the encode half of `huffman_coder.rb`
//!
//! The container format is the Ruby reference's: a header carrying the two
//! Huffman tables, followed by the Huffman-coded token bitstream padded to a
//! byte boundary. The format is self-describing and deterministic.

#![allow(clippy::cast_possible_truncation)]

use crate::codecs::Bt4MatchFinder;
use crate::deflate64::constants::{
    END_OF_BLOCK, HASH_SHIFT, HASH_SIZE, MAX_DISTANCE, MAX_MATCH_LENGTH, MIN_MATCH_LENGTH,
};
use crate::deflate64::huffman::{distance_encode, length_encode, HuffCode, HuffTable};
use crate::deflate64::token::Token;

/// Adaptive block-splitting tuning: units of uncompressed bytes used as
/// candidate block boundaries, maximum block span in units, and the
/// estimated dynamic-header cost per block.
const SPLIT_UNIT_BYTES: usize = 4096;
const SPLIT_MAX_UNITS: usize = 32;
/// Caps the splitter's histogram memory for huge inputs by growing the
/// candidate unit size instead of the unit count.
const SPLIT_MAX_TOTAL_UNITS: usize = 2048;
/// Caps per-block DP memory to roughly 128 KiB where possible.
const SPLIT_MAX_BLOCK_BYTES: usize = 128 * 1024;
/// Estimated dynamic-header cost in Q16 bits (600 bits per block).
const SPLIT_HEADER_Q16: u64 = 600 * 65_536;
const PRICE_STRIDE: usize = 286 + 32;
const LOG_LUT_BITS: u32 = 12;
const LOG_LUT_SIZE: usize = 1 << LOG_LUT_BITS;

/// Match-finder tuning for a compression level.
#[derive(Clone, Copy)]
struct MatchConfig {
    max_chain: usize,
    nice_length: usize,
    lazy: bool,
}

fn config_for_level(level: u8) -> MatchConfig {
    // zlib-style level tuning: fast greedy at low levels, lazy
    // parsing with longer chains and a higher nice threshold at high
    // levels.
    match level {
        0 => MatchConfig {
            max_chain: 64,
            nice_length: 32,
            lazy: false,
        },
        1 => MatchConfig {
            max_chain: 4096,
            nice_length: 258,
            lazy: false,
        },
        2 => MatchConfig {
            max_chain: 4096,
            nice_length: 258,
            lazy: false,
        },
        3 => MatchConfig {
            max_chain: 4096,
            nice_length: 258,
            lazy: false,
        },
        4 => MatchConfig {
            max_chain: 1024,
            nice_length: 258,
            lazy: true,
        },
        5 => MatchConfig {
            max_chain: 1024,
            nice_length: 258,
            lazy: true,
        },
        6 => MatchConfig {
            max_chain: 1024,
            nice_length: 258,
            lazy: true,
        },
        7 => MatchConfig {
            max_chain: 1024,
            nice_length: 258,
            lazy: true,
        },
        _ => MatchConfig {
            max_chain: 1024,
            nice_length: 258,
            lazy: true,
        },
    }
}

/// LZ77 + Huffman encoder for Deflate64.
pub struct Encoder {
    /// Sliding-window size (64 KB for Deflate64).
    window_size: usize,
    config: MatchConfig,
    /// Levels 4+ use dynamic-programming optimal parsing.
    optimal: bool,
}

impl Encoder {
    /// Create an encoder with the standard 64 KB Deflate64 window
    /// (default level 6 tuning).
    #[must_use]
    pub fn new() -> Self {
        Self::with_level(6)
    }

    /// Create an encoder tuned for compression level 0..=9.
    #[must_use]
    pub fn with_level(level: u8) -> Self {
        Self {
            window_size: crate::deflate64::constants::DICTIONARY_SIZE,
            config: config_for_level(level),
            optimal: level >= 4,
        }
    }

    /// Compress `data` into the self-describing Deflate64 container.
    ///
    /// Returns `(literal_table, distance_table, compressed_bitstream_bytes)`.
    /// The caller wraps these into the final on-the-wire container.
    #[must_use]
    pub fn encode(&self, data: &[u8]) -> Encoded {
        let tokens = self.find_matches(data);
        let (lit_table, dist_table, bitstream) = Self::huffman_encode(&tokens);
        Encoded {
            literal_table: lit_table,
            distance_table: dist_table,
            bitstream,
        }
    }

    /// Tokenize for the wire encoder: returns the token stream plus token
    /// index boundaries of the adaptive blocks (empty for fixed-size
    /// splitting by the wire writer).
    pub(crate) fn tokenize_blocks(&self, data: &[u8]) -> (Vec<Token>, Vec<usize>) {
        if self.optimal {
            self.optimal_parse_blocks(data)
        } else {
            (self.find_matches_lazy(data), Vec::new())
        }
    }

    fn find_matches(&self, data: &[u8]) -> Vec<Token> {
        self.tokenize_blocks(data).0
    }

    fn find_matches_lazy(&self, data: &[u8]) -> Vec<Token> {
        let mut tokens = Vec::new();
        // Hash chain: `head[hash]` = most recent position with that hash;
        // `prev[pos % window]` = previous position in the same hash chain.
        let mut head = vec![usize::MAX; HASH_SIZE];
        let mut prev = vec![usize::MAX; self.window_size];

        let mut pos = 0usize;
        while pos < data.len() {
            let current = self
                .find_longest_match(data, pos, &head, &prev)
                .filter(|&(length, _)| length >= MIN_MATCH_LENGTH);
            if let Some((length, distance)) = current {
                // Insert `pos` before the lazy lookahead so a match at
                // pos+1 may reference it.
                if pos + MIN_MATCH_LENGTH <= data.len() {
                    insert_hash(data, pos, &mut head, &mut prev, self.window_size);
                }
                if self.config.lazy && length < self.config.nice_length && pos + 1 < data.len() {
                    if let Some((next_length, _)) =
                        self.find_longest_match(data, pos + 1, &head, &prev)
                    {
                        if next_length > length {
                            tokens.push(Token::Literal { value: data[pos] });
                            pos += 1;
                            continue;
                        }
                    }
                }
                tokens.push(Token::Match { length, distance });
                // Insert hash entries for the rest of the match so
                // future matches can reference them.
                for i in 1..length {
                    let p = pos + i;
                    if p + MIN_MATCH_LENGTH <= data.len() {
                        insert_hash(data, p, &mut head, &mut prev, self.window_size);
                    }
                }
                pos += length;
                continue;
            }
            tokens.push(Token::Literal { value: data[pos] });
            if pos + MIN_MATCH_LENGTH <= data.len() {
                insert_hash(data, pos, &mut head, &mut prev, self.window_size);
            }
            pos += 1;
        }
        tokens
    }

    fn optimal_parse_blocks(&self, data: &[u8]) -> (Vec<Token>, Vec<usize>) {
        if data.len() < MIN_MATCH_LENGTH {
            return (self.find_matches_lazy(data), Vec::new());
        }
        let seed = self.find_matches_lazy(data);
        let (blocks, seed_ranges) = split_blocks(&seed);
        let depth = u32::try_from(self.config.max_chain / 2)
            .unwrap_or(512)
            .clamp(16, 512);
        let window = u32::try_from(self.window_size).unwrap_or(65_536);
        let nice = u32::try_from(self.config.nice_length)
            .unwrap_or(258)
            .clamp(4, 273);
        let mut previous: Vec<Vec<Token>> = Vec::new();
        let mut have_previous = false;
        for _iter in 0..2 {
            let mut bt = Bt4MatchFinder::new(data, window, nice, depth);
            let mut ladder: Vec<(u32, u32)> = Vec::new();
            let mut current: Vec<Vec<Token>> = Vec::with_capacity(blocks.len());
            for (idx, (start, end)) in blocks.iter().enumerate() {
                let (lit_price, dist_price) = if have_previous {
                    price_model(&previous[idx])
                } else {
                    let (ts, te) = seed_ranges[idx];
                    price_model(&seed[ts..te])
                };
                current.push(self.dp_parse_block(
                    data,
                    *start,
                    *end,
                    &mut bt,
                    &mut ladder,
                    &lit_price,
                    &dist_price,
                ));
            }
            previous = current;
            have_previous = true;
        }
        let mut tokens: Vec<Token> = Vec::with_capacity(seed.len());
        let mut block_ends: Vec<usize> = Vec::with_capacity(blocks.len());
        for block in &previous {
            tokens.extend_from_slice(block);
            block_ends.push(tokens.len());
        }
        if tokens.is_empty() {
            return (self.find_matches_lazy(data), Vec::new());
        }
        (tokens, block_ends)
    }

    /// Dynamic-programming parse of one block `[start, end)` with the
    /// shared BT4 finder walked sequentially across blocks. Work is
    /// bounded by `(end - start) * MAX_MATCH_LENGTH` transitions.
    #[allow(clippy::too_many_arguments)]
    fn dp_parse_block(
        &self,
        data: &[u8],
        start: usize,
        end: usize,
        bt: &mut Bt4MatchFinder<'_>,
        ladder: &mut Vec<(u32, u32)>,
        lit_price: &[u32; 286],
        dist_price: &[u32; 32],
    ) -> Vec<Token> {
        const LITERAL: u32 = u32::MAX;
        const INF: u32 = u32::MAX / 2;
        let n = end - start;
        let mut cost = vec![INF; n + 1];
        let mut choice = vec![LITERAL; n + 1];
        cost[0] = 0;

        let mut len_price = [0u32; MAX_MATCH_LENGTH + 1];
        for len in MIN_MATCH_LENGTH..=MAX_MATCH_LENGTH {
            let (code, _, bits) = crate::deflate64::wire::wire_length_encode(len);
            len_price[len] = lit_price[code] + u32::from(bits);
        }

        for i in 0..n {
            let pos = start + i;
            let base = cost[i];
            let lit_cost = base + lit_price[usize::from(data[pos])];
            if lit_cost < cost[i + 1] {
                cost[i + 1] = lit_cost;
                choice[i + 1] = LITERAL;
            }
            if pos + 4 > data.len() {
                continue;
            }
            ladder.clear();
            bt.find(pos, ladder);
            let max_possible = MAX_MATCH_LENGTH.min(n - i);
            let mut prev_end = MIN_MATCH_LENGTH - 1;
            for &(match_len, dist0) in ladder.iter() {
                let match_len = match_len as usize;
                if match_len < MIN_MATCH_LENGTH {
                    continue;
                }
                let dist = dist0 as usize + 1;
                if dist > MAX_DISTANCE {
                    break;
                }
                let match_end = match_len.min(max_possible);
                if match_end < MIN_MATCH_LENGTH || match_end < prev_end + 1 {
                    continue;
                }
                let (dcode, _, dbits) = crate::deflate64::wire::wire_distance_encode(dist);
                let dist_cost = dist_price[dcode] + u32::from(dbits);
                let encoded_dist = u32::try_from(dist).unwrap_or(0) << 9;
                for len in (prev_end + 1)..=match_end {
                    let total = base + len_price[len] + dist_cost;
                    let dest = i + len;
                    if total < cost[dest] {
                        cost[dest] = total;
                        choice[dest] = encoded_dist | len as u32;
                    }
                }
                prev_end = match_end;
                if prev_end >= max_possible {
                    break;
                }
            }
        }

        let mut tokens = Vec::with_capacity(n / 2);
        let mut i = n;
        while i > 0 {
            let c = choice[i];
            if c == LITERAL {
                tokens.push(Token::Literal {
                    value: data[start + i - 1],
                });
                i -= 1;
            } else {
                let length = (c & 0x1FF) as usize;
                let distance = (c >> 9) as usize;
                tokens.push(Token::Match { length, distance });
                i -= length;
            }
        }
        tokens.reverse();
        tokens
    }

    /// Find the longest match at `pos` using the hash chain.
    ///
    /// Port of `LZ77Encoder#find_longest_match`. Returns the best
    /// `(length, distance)` or `None`.
    fn find_longest_match(
        &self,
        data: &[u8],
        pos: usize,
        head: &[usize],
        prev: &[usize],
    ) -> Option<(usize, usize)> {
        if pos + MIN_MATCH_LENGTH > data.len() {
            return None;
        }
        let hash = calculate_hash(data, pos);
        let mut candidate = head[hash];
        if candidate == usize::MAX {
            return None;
        }

        let mut best_length = MIN_MATCH_LENGTH - 1;
        let mut best_match: Option<(usize, usize)> = None;
        let max_length = (MAX_MATCH_LENGTH).min(data.len() - pos);
        let mut chain = 0usize;

        while candidate != usize::MAX && chain < self.config.max_chain {
            let distance = pos - candidate;
            if distance > MAX_DISTANCE {
                break;
            }
            // Quick reject: compare the byte at best_length to avoid wasted work.
            if best_length > 0 && data.get(pos + best_length) != data.get(candidate + best_length) {
                candidate = prev_next(prev, candidate, self.window_size);
                chain += 1;
                continue;
            }
            let length = match_length(data, pos, candidate, max_length);
            if length > best_length {
                best_length = length;
                best_match = Some((length, distance));
                if length >= self.config.nice_length {
                    break;
                }
            }
            candidate = prev_next(prev, candidate, self.window_size);
            chain += 1;
        }

        best_match
    }

    /// Build frequency tables, construct Huffman trees, emit the bitstream.
    fn huffman_encode(tokens: &[Token]) -> (HuffTable, HuffTable, Vec<u8>) {
        // Build literal/length and distance frequency tables.
        let mut lit_freqs: Vec<(u16, u64)> = Vec::new();
        let mut dist_freqs: Vec<(u16, u64)> = Vec::new();

        // Use a dense array for frequencies (symbols 0..=285), then collect.
        let mut lit_counts = vec![0u64; 286];
        let mut dist_counts = vec![0u64; 30];

        for token in tokens {
            match *token {
                Token::Literal { value } => {
                    lit_counts[usize::from(value)] += 1;
                }
                Token::Match { length, distance } => {
                    let (len_code, _, _) = length_encode(length);
                    lit_counts[usize::from(len_code)] += 1;
                    let (dist_code, _, _) = distance_encode(distance);
                    dist_counts[usize::from(dist_code)] += 1;
                }
            }
        }
        // End-of-block marker always appears once.
        lit_counts[usize::from(END_OF_BLOCK)] += 1;

        for (sym, &freq) in lit_counts.iter().enumerate() {
            if freq > 0 {
                lit_freqs.push((sym as u16, freq));
            }
        }
        for (sym, &freq) in dist_counts.iter().enumerate() {
            if freq > 0 {
                dist_freqs.push((sym as u16, freq));
            }
        }

        let lit_table = HuffTable::from_frequencies(&lit_freqs);
        let dist_table = HuffTable::from_frequencies(&dist_freqs);

        let bits = encode_tokens(tokens, &lit_table, &dist_table);
        (lit_table, dist_table, bits_to_bytes(&bits))
    }
}

impl Default for Encoder {
    fn default() -> Self {
        Self::new()
    }
}

/// Partition the seed token stream into blocks by minimizing estimated
/// per-block Huffman cost (Shannon entropy + header estimate) with a DP
/// over fixed-size byte units. Work is bounded by
/// `units * SPLIT_MAX_UNITS * 318`.
fn split_blocks(tokens: &[Token]) -> (Vec<(usize, usize)>, Vec<(usize, usize)>) {
    let total_bytes: usize = tokens
        .iter()
        .map(|t| match *t {
            Token::Literal { .. } => 1,
            Token::Match { length, .. } => length,
        })
        .sum();
    let unit_bytes = SPLIT_UNIT_BYTES.max(total_bytes / SPLIT_MAX_TOTAL_UNITS);
    let max_units = (SPLIT_MAX_BLOCK_BYTES / unit_bytes)
        .max(1)
        .min(SPLIT_MAX_UNITS);
    let mut units: Vec<(usize, usize, usize, usize)> = Vec::new();
    let mut tok_start = 0usize;
    let mut unit_start_byte = 0usize;
    let mut byte = 0usize;
    for (i, t) in tokens.iter().enumerate() {
        byte += match *t {
            Token::Literal { .. } => 1,
            Token::Match { length, .. } => length,
        };
        if byte - unit_start_byte >= unit_bytes {
            units.push((tok_start, i + 1, unit_start_byte, byte));
            tok_start = i + 1;
            unit_start_byte = byte;
        }
    }
    if tok_start < tokens.len() {
        units.push((tok_start, tokens.len(), unit_start_byte, byte));
    }
    if units.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let n = units.len();
    let mut pref = vec![0u32; (n + 1) * PRICE_STRIDE];
    let mut lit_totals = vec![0u64; n + 1];
    let mut dist_totals = vec![0u64; n + 1];
    for u in 0..n {
        let prev_off = u * PRICE_STRIDE;
        let cur_off = (u + 1) * PRICE_STRIDE;
        let (before, after) = pref.split_at_mut(cur_off);
        after[..PRICE_STRIDE].copy_from_slice(&before[prev_off..prev_off + PRICE_STRIDE]);
        lit_totals[u + 1] = lit_totals[u];
        dist_totals[u + 1] = dist_totals[u];
        for t in &tokens[units[u].0..units[u].1] {
            match *t {
                Token::Literal { value } => {
                    pref[cur_off + usize::from(value)] += 1;
                    lit_totals[u + 1] += 1;
                }
                Token::Match { length, distance } => {
                    let (lc, _, _) = crate::deflate64::wire::wire_length_encode(length);
                    pref[cur_off + lc] += 1;
                    let (dc, _, _) = crate::deflate64::wire::wire_distance_encode(distance);
                    pref[cur_off + 286 + dc] += 1;
                    lit_totals[u + 1] += 1;
                    dist_totals[u + 1] += 1;
                }
            }
        }
    }
    let log_lut = build_log_lut();
    let mut dp = vec![u64::MAX / 4; n + 1];
    let mut prev_cut = vec![0usize; n + 1];
    dp[0] = 0;
    for j in 1..=n {
        let i_min = j.saturating_sub(max_units);
        for i in i_min..j {
            let cost = range_cost(&pref, &lit_totals, &dist_totals, &log_lut, i, j);
            let cand = dp[i] + cost + SPLIT_HEADER_Q16;
            if cand < dp[j] {
                dp[j] = cand;
                prev_cut[j] = i;
            }
        }
    }
    let mut cuts = Vec::new();
    let mut j = n;
    while j > 0 {
        let i = prev_cut[j];
        cuts.push((i, j));
        j = i;
    }
    cuts.reverse();
    let mut blocks = Vec::with_capacity(cuts.len());
    let mut ranges = Vec::with_capacity(cuts.len());
    for (i, j) in cuts {
        blocks.push((units[i].2, units[j - 1].3));
        ranges.push((units[i].0, units[j - 1].1));
    }
    (blocks, ranges)
}

/// Exact integer log2 in Q16 fractional bits via repeated squaring
/// (deterministic across platforms and Rust versions).
fn log2_q16(x: u64) -> u32 {
    debug_assert!(x > 0);
    let e = 63 - x.leading_zeros();
    if e >= 62 {
        return e << 16;
    }
    let mut m: u128 = u128::from(x) << (62 - e);
    let mut frac: u32 = 0;
    for _ in 0..16 {
        m = (m * m) >> 62;
        frac <<= 1;
        if m >= (2u128 << 62) {
            frac |= 1;
            m >>= 1;
        }
    }
    (e << 16) | frac
}

fn build_log_lut() -> Vec<u32> {
    (0..LOG_LUT_SIZE)
        .map(|j| log2_q16((1u64 << LOG_LUT_BITS) + j as u64) - (LOG_LUT_BITS << 16))
        .collect()
}

#[inline]
fn log2_q16_fast(x: u64, lut: &[u32]) -> u32 {
    if x == 0 {
        return 0;
    }
    let e = 63 - x.leading_zeros();
    if e <= LOG_LUT_BITS {
        return log2_q16(x);
    }
    let shift = e - LOG_LUT_BITS;
    let idx = ((x >> shift) & ((1u64 << LOG_LUT_BITS) - 1)) as usize;
    (e << 16) | lut[idx.min(LOG_LUT_SIZE - 1)]
}

fn range_cost(
    pref: &[u32],
    lit_totals: &[u64],
    dist_totals: &[u64],
    log_lut: &[u32],
    i: usize,
    j: usize,
) -> u64 {
    let mut bits: u64 = 0;
    let a = i * PRICE_STRIDE;
    let b = j * PRICE_STRIDE;
    let lit_total = lit_totals[j] - lit_totals[i];
    if lit_total > 0 {
        let lt = log2_q16_fast(lit_total, log_lut);
        for s in 0..286 {
            let c = u64::from(pref[b + s] - pref[a + s]);
            if c > 0 {
                let lc = log2_q16_fast(c, log_lut);
                bits += c * u64::from(lt.saturating_sub(lc));
            }
        }
    }
    let dist_total = dist_totals[j] - dist_totals[i];
    if dist_total > 0 {
        let dt = log2_q16_fast(dist_total, log_lut);
        for s in 286..PRICE_STRIDE {
            let c = u64::from(pref[b + s] - pref[a + s]);
            if c > 0 {
                let lc = log2_q16_fast(c, log_lut);
                bits += c * u64::from(dt.saturating_sub(lc));
            }
        }
    }
    bits
}

fn price_model(tokens: &[Token]) -> ([u32; 286], [u32; 32]) {
    let mut lit_freq = [0u32; 286];
    let mut dist_freq = [0u32; 32];
    lit_freq[usize::from(END_OF_BLOCK)] += 1;
    for token in tokens {
        match *token {
            Token::Literal { value } => lit_freq[usize::from(value)] += 1,
            Token::Match { length, distance } => {
                let (lc, _, _) = crate::deflate64::wire::wire_length_encode(length);
                lit_freq[lc] += 1;
                let (dc, _, _) = crate::deflate64::wire::wire_distance_encode(distance);
                dist_freq[dc] += 1;
            }
        }
    }
    let lit_lengths = crate::codecs::huffman::HuffmanLengths::build(&lit_freq, 15).lengths;
    let dist_lengths = crate::codecs::huffman::HuffmanLengths::build(&dist_freq, 15).lengths;
    let mut lit_price = [15u32; 286];
    for (i, &len) in lit_lengths.iter().enumerate().take(286) {
        lit_price[i] = if len == 0 { 15 } else { u32::from(len) };
    }
    let mut dist_price = [15u32; 32];
    for (i, &len) in dist_lengths.iter().enumerate().take(32) {
        dist_price[i] = if len == 0 { 15 } else { u32::from(len) };
    }
    (lit_price, dist_price)
}

/// The output of a successful encode: the two Huffman tables and the
/// bitstream. The [`omnizip::deflate64::container`] module packs these into bytes.
pub struct Encoded {
    /// Literal/length Huffman table.
    pub literal_table: HuffTable,
    /// Distance Huffman table.
    pub distance_table: HuffTable,
    /// Huffman-coded token bitstream, padded to a byte boundary.
    pub bitstream: Vec<u8>,
}

/// Encode tokens to a `Vec<u8>` of bit values (each byte is 0 or 1).
fn encode_tokens(tokens: &[Token], lit: &HuffTable, dist: &HuffTable) -> Vec<u8> {
    let mut bits = Vec::new();
    for token in tokens {
        match *token {
            Token::Literal { value } => {
                if let Some(code) = lit.code_for(u16::from(value)) {
                    push_code(&mut bits, code);
                }
            }
            Token::Match { length, distance } => {
                let (len_code, len_extra, len_extra_bits) = length_encode(length);
                if let Some(code) = lit.code_for(len_code) {
                    push_code(&mut bits, code);
                }
                // Length extra bits: LSB-first per RFC 1951.
                push_extra(&mut bits, len_extra, len_extra_bits);
                let (dist_code, dist_extra, dist_extra_bits) = distance_encode(distance);
                if let Some(code) = dist.code_for(u16::from(dist_code)) {
                    push_code(&mut bits, code);
                }
                push_extra(&mut bits, dist_extra, dist_extra_bits);
            }
        }
    }
    if let Some(code) = lit.code_for(END_OF_BLOCK) {
        push_code(&mut bits, code);
    }
    bits
}

/// Push the bits of a [`HuffCode`] MSB-first into the bit vector.
fn push_code(bits: &mut Vec<u8>, code: HuffCode) {
    if code.len == 0 {
        return;
    }
    for i in (0..code.len).rev() {
        bits.push(((code.bits >> i) & 1) as u8);
    }
}

/// Push `count` extra-bit value LSB-first (RFC 1951 convention).
fn push_extra(bits: &mut Vec<u8>, value: u32, count: u8) {
    for i in 0..count {
        bits.push(((value >> i) & 1) as u8);
    }
}

/// Convert a flat bit vector (0/1 per byte) into packed bytes, padding the
/// final byte with zeros. Port of Ruby `bits_to_bytes`.
fn bits_to_bytes(bits: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bits.len().div_ceil(8));
    let mut i = 0;
    while i < bits.len() {
        let mut byte: u8 = 0;
        let end = (i + 8).min(bits.len());
        for (k, j) in (i..end).enumerate() {
            if bits[j] != 0 {
                byte |= 1 << (7 - k);
            }
        }
        out.push(byte);
        i = end;
    }
    out
}

/// Insert `pos` into the hash chain. Port of the bookkeeping the Ruby does
/// inside `find_longest_match` (the `@hash_table[hash] << pos` line).
fn insert_hash(data: &[u8], pos: usize, head: &mut [usize], prev: &mut [usize], window: usize) {
    let hash = calculate_hash(data, pos);
    prev[pos % window] = head[hash];
    head[hash] = pos;
}

/// Follow the hash chain backwards.
fn prev_next(prev: &[usize], candidate: usize, window: usize) -> usize {
    prev[candidate % window]
}

/// 3-byte rolling hash — port of `LZ77Encoder#calculate_hash`.
fn calculate_hash(data: &[u8], pos: usize) -> usize {
    if pos + MIN_MATCH_LENGTH > data.len() {
        return 0;
    }
    let mut hash: usize = 0;
    for i in 0..MIN_MATCH_LENGTH {
        hash = ((hash << HASH_SHIFT) ^ usize::from(data[pos + i])) & (HASH_SIZE - 1);
    }
    hash
}

/// Count matching bytes from two positions, capped at `max_length`.
fn match_length(data: &[u8], pos1: usize, pos2: usize, max_length: usize) -> usize {
    let mut length = 0;
    while length < max_length && data.get(pos1 + length) == data.get(pos2 + length) {
        length += 1;
    }
    length
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_input() {
        let enc = Encoder::new();
        let out = enc.encode(b"");
        // No tokens; bitstream is just the end-of-block marker.
        assert!(out.bitstream.len() <= 2);
    }

    #[test]
    fn literals_only() {
        let enc = Encoder::new();
        let data = b"abcdef";
        let out = enc.encode(data);
        // Should contain only literal codes + EOB; the tables exist.
        assert!(out.literal_table.code_for(u16::from(b'a')).is_some());
    }
}
