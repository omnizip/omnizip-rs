//! DEFLATE encoder with LZ77 + fixed Huffman codes.
//!
//! Implements RFC 1951 §3.2.6 (fixed Huffman codes) on top of an
//! in-house LZ77 match finder. This is the second-pass encoder
//! layered on top of [`super::deflate_stored`] (which produces stored
//! blocks only). The codec uses this encoder when the input is large
//! enough for LZ77 to pay off; small inputs go through stored blocks.
//!
//! ## Algorithm
//!
//! 1. **LZ77 parse** (hash chains, greedy with lazy look-ahead):
//!    - At each position, hash the next 3 bytes.
//!    - Walk the hash chain backward to find the longest match
//!      (up to 258 bytes) within the 32 KB sliding window.
//!    - Lazy look-ahead: if pos+1 has a strictly longer match, emit
//!      a literal at pos and take the deferred match.
//!
//! 2. **Symbol emission** (fixed Huffman):
//!    - Literals (0-255): fixed 8/9-bit codes (RFC 1951 §3.2.6).
//!    - Lengths (257-285): fixed 7/8-bit codes + extra bits.
//!    - Distances (0-29): 5-bit codes + extra bits.
//!    - End of block (256): 7-bit code.
//!
//! 3. **Bit packing**: LSB-first into bytes, with Huffman codes
//!    written MSB-first (per RFC 1951 convention).

#![forbid(unsafe_code)]
#![allow(clippy::cast_possible_truncation)]

use crate::codecs::{CodecId, OmnizipError};

/// Minimum match length for LZ77 (RFC 1951 spec).
pub const MIN_MATCH: usize = 3;
/// Maximum match length for LZ77 (RFC 1951 spec).
pub const MAX_MATCH: usize = 258;
/// Sliding window size (RFC 1951 spec).
pub const WINDOW_SIZE: usize = 32 * 1024;
/// Hash table size (16-bit hash, 64K entries).
const HASH_BITS: u32 = 15;
const HASH_SIZE: usize = 1 << HASH_BITS;
/// zlib's `TOO_FAR`: a 3-byte match this far back costs more than
/// the token it saves.
const TOO_FAR: usize = 4096;
/// Threshold: inputs below this go through stored blocks instead.
pub const LZ77_MIN_INPUT: usize = 128;

/// Search-tier parameters, mirroring zlib's `configuration_table`
/// (good_length, max_lazy, nice_length, max_chain) and its two
/// strategy variants: levels 1-3 run `deflate_fast` (greedy), 4-9
/// run `deflate_slow` (lazy matching).
#[derive(Clone, Copy, Debug)]
pub struct Lz77Params {
    /// Reduce the chain budget to 1/4 once the pending match reaches
    /// this length (it is already good enough).
    pub good_len: usize,
    /// zlib's `max_lazy_match`: matches longer than this skip
    /// re-inserting their covered positions (stale entries).
    pub max_lazy: usize,
    /// Stop the chain walk once a match reaches this length.
    pub nice_len: usize,
    /// Maximum hash-chain walks per match attempt.
    pub max_chain: usize,
    /// Greedy variant (zlib `deflate_fast`) — take the first match.
    pub greedy: bool,
}

/// Tier parameters for a zlib level (1..=9; higher clamps to 9).
#[must_use]
pub const fn params_for_level(level: u8) -> Lz77Params {
    match level {
        1 => Lz77Params {
            good_len: 4,
            max_lazy: 4,
            nice_len: 8,
            max_chain: 4,
            greedy: true,
        },
        2 => Lz77Params {
            good_len: 4,
            max_lazy: 5,
            nice_len: 16,
            max_chain: 8,
            greedy: true,
        },
        3 => Lz77Params {
            good_len: 4,
            max_lazy: 6,
            nice_len: 32,
            max_chain: 32,
            greedy: true,
        },
        4 => Lz77Params {
            good_len: 4,
            max_lazy: 4,
            nice_len: 16,
            max_chain: 16,
            greedy: false,
        },
        5 => Lz77Params {
            good_len: 8,
            max_lazy: 16,
            nice_len: 32,
            max_chain: 32,
            greedy: false,
        },
        6 => Lz77Params {
            good_len: 8,
            max_lazy: 16,
            nice_len: 128,
            max_chain: 128,
            greedy: false,
        },
        7 => Lz77Params {
            good_len: 8,
            max_lazy: 32,
            nice_len: 128,
            max_chain: 256,
            greedy: false,
        },
        8 => Lz77Params {
            good_len: 32,
            max_lazy: 128,
            nice_len: 258,
            max_chain: 1024,
            greedy: false,
        },
        _ => Lz77Params {
            good_len: 32,
            max_lazy: 258,
            nice_len: 258,
            max_chain: 4096,
            greedy: false,
        },
    }
}

/// One LZ77 token — literal or back-reference. Codec-agnostic; the
/// dynamic-Huffman and fixed-Huffman encoders consume the same token
/// stream so the match-finder logic isn't duplicated.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Lz77Token {
    /// A single literal byte.
    Literal(u8),
    /// A back-reference (length, distance).
    Match { length: u16, distance: u16 },
}

/// [`collect_tokens_with`] at zlib level-6 parameters.
#[must_use]
pub fn collect_tokens(input: &[u8]) -> Vec<Lz77Token> {
    collect_tokens_with(input, &params_for_level(6))
}

/// Run the LZ77 match finder under a zlib strategy tier and return
/// the token stream. Used by both the fixed-Huffman and
/// dynamic-Huffman block writers so the match-finder logic stays in
/// one place.
///
/// `greedy` tiers port zlib's `deflate_fast` (take the first match,
/// no deferral); lazy tiers port `deflate_slow`: the previous
/// position's match is carried and emitted unless the current
/// position finds something strictly longer, in which case the
/// previous byte falls back to a literal.
///
/// # Panics
///
/// Never for well-formed input; slice indexing is the only panic
/// source and the caller-provided slice drives every index.
#[must_use]
pub fn collect_tokens_with(input: &[u8], params: &Lz77Params) -> Vec<Lz77Token> {
    if input.is_empty() {
        return Vec::new();
    }
    let mut mf = MatchFinder::new(input.len());
    let mut out = Vec::with_capacity(input.len() / 2);
    let mut i = 0;

    if params.greedy {
        while i < input.len() {
            let m = mf.find_match(input, i, params.max_chain, params.nice_len, 0);
            mf.insert(input, i);
            if let Some((dist, len)) = m {
                out.push(Lz77Token::Match {
                    length: len.min(u16::MAX as usize) as u16,
                    distance: dist.min(u16::MAX as usize) as u16,
                });
                // zlib deflate_fast skips re-inserting covered
                // positions when the match exceeds max_lazy.
                if len <= params.max_lazy {
                    for k in (i + 1)..(i + len) {
                        if k < input.len() {
                            mf.insert(input, k);
                        }
                    }
                }
                i += len;
            } else {
                out.push(Lz77Token::Literal(input[i]));
                i += 1;
            }
        }
        return out;
    }

    // deflate_slow: `pending_match` is the best match at i-1;
    // `pending_byte` marks that i-1's byte is still unresolved
    // (zlib's `match_available`).
    let mut pending_match: Option<(usize, usize)> = None;
    let mut pending_byte = false;
    while i < input.len() {
        let chain = if pending_match.map_or(0, |m| m.1) >= params.good_len {
            params.max_chain / 4
        } else {
            params.max_chain
        };
        // zlib skips the search when the pending match already
        // reached max_lazy: it cannot be beaten cheaply enough.
        let min_len = pending_match.map_or(0, |m| m.1);
        let cur = if min_len >= params.max_lazy {
            None
        } else {
            mf.find_match(input, i, chain, params.nice_len, min_len)
        };
        mf.insert(input, i);

        let prev_wins = pending_byte
            && match (pending_match, cur) {
                (Some((_, pl)), Some((_, cl))) => cl <= pl,
                (Some(_), None) => true,
                (None, _) => false,
            };
        if let (true, Some((pd, pl))) = (prev_wins, pending_match) {
            out.push(Lz77Token::Match {
                length: pl.min(u16::MAX as usize) as u16,
                distance: pd.min(u16::MAX as usize) as u16,
            });
            // Insert the match's covered positions (zlib: "strstart-1
            // and strstart are already inserted"). Both i-1 (examined)
            // and i (inserted at the top of this iteration) are in the
            // table — re-inserting i would chain it to itself and
            // self-loop the next walk through this bucket, burning the
            // whole chain budget on one candidate.
            let end = i - 1 + pl;
            for k in (i + 1)..end.min(input.len()) {
                mf.insert(input, k);
            }
            i = end;
            pending_match = None;
            pending_byte = false;
        } else {
            // The pending position's match was beaten (or there was
            // none): its byte becomes a literal — unless it was
            // already covered by the match just emitted.
            if pending_byte {
                out.push(Lz77Token::Literal(input[i - 1]));
            }
            pending_match = cur;
            pending_byte = true;
            i += 1;
        }
    }
    if pending_byte {
        out.push(Lz77Token::Literal(input[input.len() - 1]));
    }
    out
}

/// Look-ahead the streaming tokenizer needs before it decides the
/// token at a position: a match reads up to [`MAX_MATCH`] bytes forward
/// and the covered-position inserts read three bytes past the match end.
pub const STREAM_LOOKAHEAD: usize = MAX_MATCH + MIN_MATCH;

/// Slots in the streaming hash-chain ring: a power of two larger than
/// the window, so every in-window position owns a distinct slot.
const STREAM_CHAIN_RING: u64 = 1 << 16;
const NO_POS: u64 = u64::MAX;

/// Streaming LZ77 tokenizer (omnizip-rs #924).
///
/// Feed plaintext chunks with [`push`](Self::push), then
/// [`finish`](Self::finish) at end of input. The tokens produced for
/// the concatenation of every chunk are identical to
/// [`collect_tokens_with`] over the whole input — when the bytes
/// arrive never changes the token stream. Memory is bounded by the
/// 32 KiB window, [`STREAM_LOOKAHEAD`] bytes and the hash tables.
///
/// Positions are absolute stream offsets; the chain is a ring indexed
/// by `position % STREAM_CHAIN_RING`, so entries older than the window
/// are overwritten only after they can no longer be a candidate.
pub struct Lz77Tokenizer {
    params: Lz77Params,
    /// `buf[0]` is absolute position `base`; history before the window
    /// is dropped between pushes.
    buf: Vec<u8>,
    base: u64,
    /// Absolute position of the first undecided input byte.
    next: u64,
    pending_match: Option<(usize, usize)>,
    pending_byte: bool,
    head: Vec<u64>,
    chain: Vec<u64>,
    done: bool,
}

impl Lz77Tokenizer {
    /// Tokenize under the given zlib strategy tier.
    #[must_use]
    pub fn new(params: Lz77Params) -> Self {
        Self {
            params,
            buf: Vec::new(),
            base: 0,
            next: 0,
            pending_match: None,
            pending_byte: false,
            head: vec![NO_POS; HASH_SIZE],
            chain: vec![NO_POS; STREAM_CHAIN_RING as usize],
            done: false,
        }
    }

    /// Total plaintext bytes seen so far.
    #[must_use]
    pub fn total_in(&self) -> u64 {
        self.base + self.buf.len() as u64
    }

    fn end(&self) -> u64 {
        self.base + self.buf.len() as u64
    }

    /// Feed plaintext; returns every token decidable from the bytes
    /// seen so far.
    pub fn push(&mut self, input: &[u8]) -> Vec<Lz77Token> {
        let mut out = Vec::new();
        if self.done {
            return out;
        }
        self.buf.extend_from_slice(input);
        let end = self.end();
        while self.next + STREAM_LOOKAHEAD as u64 <= end {
            self.step(&mut out);
        }
        self.trim();
        out
    }

    /// End of input: decide every remaining position and flush the last
    /// literal deferred by lazy matching. Later pushes yield nothing.
    pub fn finish(&mut self) -> Vec<Lz77Token> {
        let mut out = Vec::new();
        if self.done {
            return out;
        }
        let end = self.end();
        while self.next < end {
            self.step(&mut out);
        }
        if self.pending_byte {
            let last = (end - 1 - self.base) as usize;
            out.push(Lz77Token::Literal(self.buf[last]));
            self.pending_byte = false;
        }
        self.done = true;
        out
    }

    /// One iteration of the [`collect_tokens_with`] loop at `self.next`.
    /// `end` (`self.end()`) stands in for the one-shot's `input.len()`;
    /// callers guarantee the look-ahead that makes the two agree.
    fn step(&mut self, out: &mut Vec<Lz77Token>) {
        let end = self.end();
        let pos = self.next;
        if self.params.greedy {
            let m = self.find_match(pos, self.params.max_chain, self.params.nice_len, 0, end);
            self.insert(pos, end);
            if let Some((dist, len)) = m {
                out.push(Lz77Token::Match {
                    length: len.min(u16::MAX as usize) as u16,
                    distance: dist.min(u16::MAX as usize) as u16,
                });
                if len <= self.params.max_lazy {
                    for k in (pos + 1)..(pos + len as u64) {
                        if k < end {
                            self.insert(k, end);
                        }
                    }
                }
                self.next += len as u64;
            } else {
                out.push(Lz77Token::Literal(self.buf[(pos - self.base) as usize]));
                self.next += 1;
            }
            return;
        }

        let chain = if self.pending_match.map_or(0, |m| m.1) >= self.params.good_len {
            self.params.max_chain / 4
        } else {
            self.params.max_chain
        };
        let min_len = self.pending_match.map_or(0, |m| m.1);
        let cur = if min_len >= self.params.max_lazy {
            None
        } else {
            self.find_match(pos, chain, self.params.nice_len, min_len, end)
        };
        self.insert(pos, end);

        let prev_wins = self.pending_byte
            && match (self.pending_match, cur) {
                (Some((_, pl)), Some((_, cl))) => cl <= pl,
                (Some(_), None) => true,
                (None, _) => false,
            };
        if let (true, Some((pd, pl))) = (prev_wins, self.pending_match) {
            out.push(Lz77Token::Match {
                length: pl.min(u16::MAX as usize) as u16,
                distance: pd.min(u16::MAX as usize) as u16,
            });
            // Covered positions up to the match end (see the
            // self-insert note in `collect_tokens_with`).
            let match_end = pos - 1 + pl as u64;
            for k in (pos + 1)..match_end.min(end) {
                self.insert(k, end);
            }
            self.next = match_end;
            self.pending_match = None;
            self.pending_byte = false;
        } else {
            if self.pending_byte {
                out.push(Lz77Token::Literal(self.buf[(pos - 1 - self.base) as usize]));
            }
            self.pending_match = cur;
            self.pending_byte = true;
            self.next += 1;
        }
    }

    fn insert(&mut self, pos: u64, end: u64) {
        if pos + MIN_MATCH as u64 > end {
            return;
        }
        let idx = (pos - self.base) as usize;
        let h = hash(&self.buf, idx);
        let slot = (pos % STREAM_CHAIN_RING) as usize;
        self.chain[slot] = self.head[h];
        self.head[h] = pos;
    }

    /// [`MatchFinder::find_match`] over absolute positions; `end` plays
    /// `input.len()`.
    fn find_match(
        &self,
        pos: u64,
        max_chain: usize,
        nice_len: usize,
        min_len: usize,
        end: u64,
    ) -> Option<(usize, usize)> {
        if pos + MIN_MATCH as u64 > end {
            return None;
        }
        let buf = &self.buf;
        let pos_idx = (pos - self.base) as usize;
        let h = hash(buf, pos_idx);
        let mut candidate = self.head[h];
        let mut best_len = min_len;
        let mut best_dist = 0usize;
        let max_len = (end - pos).min(MAX_MATCH as u64) as usize;

        let mut attempts = max_chain;
        while attempts > 0 && candidate != NO_POS {
            // Candidates are listed newest first; the first one beyond
            // the window ends the walk. dist == 0 cannot occur (inserts
            // only lag `pos`); the reject is kept for parity with the
            // one-shot finder.
            let dist = pos.wrapping_sub(candidate);
            if dist == 0 || dist > WINDOW_SIZE as u64 {
                break;
            }
            let cand_idx = (candidate - self.base) as usize;
            if buf[cand_idx..cand_idx + MIN_MATCH] == buf[pos_idx..pos_idx + MIN_MATCH] {
                let len = MIN_MATCH
                    + common_prefix_len(
                        buf,
                        cand_idx + MIN_MATCH,
                        pos_idx + MIN_MATCH,
                        max_len - MIN_MATCH,
                    );
                if len > best_len {
                    best_len = len;
                    best_dist = dist as usize;
                }
                if best_len >= nice_len {
                    break;
                }
            }
            candidate = self.chain[(candidate % STREAM_CHAIN_RING) as usize];
            attempts -= 1;
        }

        if best_len >= MIN_MATCH && !(best_len == MIN_MATCH && best_dist > TOO_FAR) {
            Some((best_dist, best_len))
        } else {
            None
        }
    }

    /// Drop history before the window once it exceeds a window's worth.
    fn trim(&mut self) {
        let keep_from = self.next.saturating_sub(WINDOW_SIZE as u64);
        let drop = keep_from.saturating_sub(self.base);
        if drop >= WINDOW_SIZE as u64 {
            self.buf.drain(..drop as usize);
            self.base = keep_from;
        }
    }
}

/// Encode `input` as a single RFC 1951 fixed-Huffman block. The
/// output is raw DEFLATE (no zlib wrapper).
///
/// Returns `None` if the LZ77 path isn't worth it (tiny input); the
/// caller should fall back to `deflate_stored`.
///
/// # Errors
///
/// Returns [`OmnizipError::Corrupt`] only on arithmetic overflow
/// (shouldn't happen for any plausible input).
pub fn deflate_fixed_huffman(input: &[u8]) -> Result<Option<Vec<u8>>, OmnizipError> {
    deflate_fixed_huffman_at(input, 6)
}

/// [`deflate_fixed_huffman`] under an explicit zlib level tier.
///
/// # Errors
///
/// Returns [`OmnizipError::Corrupt`] only on arithmetic overflow
/// (shouldn't happen for any plausible input).
pub fn deflate_fixed_huffman_at(input: &[u8], level: u8) -> Result<Option<Vec<u8>>, OmnizipError> {
    if input.len() < LZ77_MIN_INPUT {
        return Ok(None);
    }
    let tokens = collect_tokens_with(input, &params_for_level(level));
    Ok(Some(deflate_fixed_huffman_from_tokens(
        input.len(),
        &tokens,
    )?))
}

/// Encode a precomputed token stream as a fixed-Huffman block. Lets
/// callers reuse one LZ77 pass for the fixed and dynamic candidates.
///
/// # Errors
///
/// Returns [`OmnizipError::Corrupt`] only on arithmetic overflow
/// (shouldn't happen for any plausible input).
pub fn deflate_fixed_huffman_from_tokens(
    input_len: usize,
    tokens: &[Lz77Token],
) -> Result<Vec<u8>, OmnizipError> {
    let mut encoder = Lz77Encoder::new(input_len + 32);
    encoder.encode_tokens(tokens)?;
    Ok(encoder.finish())
}

struct Lz77Encoder {
    out: Vec<u8>,
    /// Bit accumulator: Huffman codes go in MSB-first, extra bits
    /// go in LSB-first. We pack bits LSB-first into bytes, but
    /// reverse Huffman codes before pushing.
    bits: u64,
    nbits: u32,
}

impl Lz77Encoder {
    fn new(cap: usize) -> Self {
        Self {
            out: Vec::with_capacity(cap),
            bits: 0,
            nbits: 0,
        }
    }

    fn finish(mut self) -> Vec<u8> {
        // End-of-block symbol (256) — 7-bit fixed code.
        let (code, len) = FIXED_LIT[256];
        self.write_huffman_code(code, len);

        // Flush remaining bits (padded with zeros in the high bits).
        if self.nbits > 0 {
            self.out.push((self.bits & 0xFF) as u8);
        }
        self.out
    }

    /// Emit one full block: header bits, then the token stream from
    /// [`collect_tokens_with`] (the single LZ77 parse both block
    /// writers share).
    fn encode_tokens(&mut self, tokens: &[Lz77Token]) -> Result<(), OmnizipError> {
        // BFINAL=1, BTYPE=01 (fixed Huffman) → 3 bits: 0b011 (LSB-first).
        self.write_bits(3, 3);
        for tok in tokens {
            match *tok {
                Lz77Token::Literal(b) => self.emit_literal(b),
                Lz77Token::Match { length, distance } => {
                    self.emit_match(usize::from(distance), usize::from(length))?;
                }
            }
        }
        Ok(())
    }

    fn emit_literal(&mut self, byte: u8) {
        let (code, len) = FIXED_LIT[byte as usize];
        self.write_huffman_code(code, len);
    }

    fn emit_match(&mut self, distance: usize, length: usize) -> Result<(), OmnizipError> {
        // Length symbol 257..=285.
        let len_sym = length_to_sym(length).ok_or_else(|| OmnizipError::Corrupt {
            codec: CodecId::LIBDEFLATE,
            reason: format!("LZ77 length {length} out of range (3..=258)"),
        })?;
        let (len_base, len_extra_bits) = LENGTH_TABLE[(len_sym - 257) as usize];
        let (lit_code, lit_len) = FIXED_LIT[len_sym as usize];
        self.write_huffman_code(lit_code, lit_len);
        if len_extra_bits > 0 {
            let extra_value = (length as u32).saturating_sub(len_base);
            self.write_bits(extra_value, len_extra_bits);
        }

        // Distance symbol 0..=29.
        let dist_sym = distance_to_sym(distance).ok_or_else(|| OmnizipError::Corrupt {
            codec: CodecId::LIBDEFLATE,
            reason: format!("LZ77 distance {distance} out of range (1..=32768)"),
        })?;
        let (dist_base, dist_extra_bits) = DIST_TABLE[dist_sym];
        // Pass the distance symbol directly — write_huffman_code
        // reverses the bits internally. Don't pre-reverse.
        self.write_huffman_code(dist_sym as u16, 5);
        if dist_extra_bits > 0 {
            let extra_value = (distance as u32).saturating_sub(dist_base);
            self.write_bits(extra_value, dist_extra_bits);
        }
        Ok(())
    }

    /// Write a Huffman code MSB-first. The code itself is stored
    /// MSB-first in the table; we reverse it before pushing into the
    /// LSB-first bit accumulator.
    fn write_huffman_code(&mut self, code: u16, len: u8) {
        if len == 0 {
            return;
        }
        let reversed = reverse_bits(u32::from(code), len);
        self.write_bits(reversed, u32::from(len));
    }

    /// Write `n` bits LSB-first into the accumulator.
    fn write_bits(&mut self, value: u32, n: u32) {
        if n == 0 {
            return;
        }
        self.bits |= u64::from(value) << self.nbits;
        self.nbits += n;
        while self.nbits >= 8 {
            self.out.push((self.bits & 0xFF) as u8);
            self.bits >>= 8;
            self.nbits -= 8;
        }
    }
}

/// Hash-chain match finder (similar to my LZ4 HC encoder).
struct MatchFinder {
    head: Vec<i32>,
    /// `chain[pos]` = previous position with the same hash, or -1.
    /// Preallocated to the input length so inserts are a single
    /// indexed write.
    chain: Vec<i32>,
}

impl MatchFinder {
    fn new(input_len: usize) -> Self {
        Self {
            head: vec![-1; HASH_SIZE],
            chain: vec![-1; input_len],
        }
    }

    fn insert(&mut self, input: &[u8], pos: usize) {
        if pos + MIN_MATCH > input.len() {
            return;
        }
        let h = hash(input, pos);
        self.chain[pos] = self.head[h];
        self.head[h] = pos as i32;
    }

    fn find_match(
        &self,
        input: &[u8],
        pos: usize,
        max_chain: usize,
        nice_len: usize,
        min_len: usize,
    ) -> Option<(usize, usize)> {
        if pos + MIN_MATCH > input.len() {
            return None;
        }
        let h = hash(input, pos);
        let mut candidate = self.head[h];
        let mut best_len = min_len;
        let mut best_dist = 0usize;
        let max_len = (input.len() - pos).min(MAX_MATCH);

        let mut attempts = max_chain;
        while attempts > 0 && candidate >= 0 {
            let cand = candidate as usize;
            // `insert` only records positions with MIN_MATCH readable
            // bytes, so every candidate satisfies
            // `cand + MIN_MATCH <= input.len()`. Distances are
            // positive by construction; the wrapping `- 1` folds the
            // `dist == 0` and `dist > WINDOW_SIZE` rejects into one
            // compare.
            let dist = pos.wrapping_sub(cand);
            if dist.wrapping_sub(1) >= WINDOW_SIZE {
                break;
            }
            if input[cand..cand + MIN_MATCH] == input[pos..pos + MIN_MATCH] {
                let len = MIN_MATCH
                    + common_prefix_len(
                        input,
                        cand + MIN_MATCH,
                        pos + MIN_MATCH,
                        max_len - MIN_MATCH,
                    );
                if len > best_len {
                    best_len = len;
                    best_dist = dist;
                }
                if best_len >= nice_len {
                    break;
                }
            }
            candidate = self.chain[cand];
            attempts -= 1;
        }

        // zlib rejects 3-byte matches beyond TOO_FAR: the token costs
        // more than three literals.
        if best_len >= MIN_MATCH && !(best_len == MIN_MATCH && best_dist > TOO_FAR) {
            Some((best_dist, best_len))
        } else {
            None
        }
    }
}

/// Length of the common prefix of `input[a..]` and `input[b..]`,
/// capped at `max_len`. Compares eight bytes at a time, then 4/2/1
/// on the tail; both windows are sliced once so the loop carries no
/// per-iteration bounds checks.
#[inline]
fn common_prefix_len(input: &[u8], a: usize, b: usize, max_len: usize) -> usize {
    let xa = &input[a..a + max_len];
    let xb = &input[b..b + max_len];
    let mut i = 0usize;
    while i + 8 <= max_len {
        let wa = u64::from_le_bytes(xa[i..i + 8].try_into().expect("8 bytes in bounds"));
        let wb = u64::from_le_bytes(xb[i..i + 8].try_into().expect("8 bytes in bounds"));
        let diff = wa ^ wb;
        if diff != 0 {
            return i + ((diff.trailing_zeros() as usize) >> 3);
        }
        i += 8;
    }
    if i + 4 <= max_len {
        let wa = u32::from_le_bytes(xa[i..i + 4].try_into().expect("4 bytes in bounds"));
        let wb = u32::from_le_bytes(xb[i..i + 4].try_into().expect("4 bytes in bounds"));
        let diff = wa ^ wb;
        if diff != 0 {
            return i + ((diff.trailing_zeros() as usize) >> 3);
        }
        i += 4;
    }
    if i + 2 <= max_len {
        let wa = u16::from_le_bytes(xa[i..i + 2].try_into().expect("2 bytes in bounds"));
        let wb = u16::from_le_bytes(xb[i..i + 2].try_into().expect("2 bytes in bounds"));
        let diff = wa ^ wb;
        if diff != 0 {
            return i + usize::from((diff & 0xFF) == 0);
        }
        i += 2;
    }
    if i < max_len && xa[i] == xb[i] {
        i += 1;
    }
    i
}

/// 15-bit hash of 3 bytes (DEFLATE minimum match), mirroring zlib's
/// `UPDATE_HASH`: h = (h << 5) ^ c over the 3 bytes.
fn hash(input: &[u8], pos: usize) -> usize {
    let v = (u32::from(input[pos]) << 10)
        ^ (u32::from(input[pos + 1]) << 5)
        ^ u32::from(input[pos + 2]);
    (v & ((HASH_SIZE - 1) as u32)) as usize
}

/// 8-bit bit-reversal table.
const REV8: [u8; 256] = build_rev8();

const fn build_rev8() -> [u8; 256] {
    let mut table = [0u8; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut v = i as u8;
        let mut r = 0u8;
        let mut bit = 0;
        while bit < 8 {
            r = (r << 1) | (v & 1);
            v >>= 1;
            bit += 1;
        }
        table[i] = r;
        i += 1;
    }
    table
}

/// Reverse the low `n` bits of `v` (`n` is 1..=15 for Huffman codes).
#[inline]
pub(crate) fn reverse_bits(v: u32, n: u8) -> u32 {
    if n <= 8 {
        u32::from(REV8[(v & 0xFF) as usize]) >> (8 - n)
    } else {
        let lo = u32::from(REV8[(v & 0xFF) as usize]);
        let hi = u32::from(REV8[((v >> 8) & 0xFF) as usize]);
        ((lo << 8) | hi) >> (16 - n)
    }
}

/// Map a match length (3..=258) to a length symbol (257..=285).
fn length_to_sym(length: usize) -> Option<u16> {
    if !(3..=258).contains(&length) {
        return None;
    }
    let l = length - 3;
    // Length symbols 257..=285 (29 entries).
    // RFC 1951 §3.2.5 length table:
    //   sym  extra  base
    //   257  0      3
    //   258  0      4
    //   259  0      5
    //   260  0      6
    //   261  0      7
    //   262  0      8
    //   263  0      9
    //   264  0      10
    //   265  1      11-12
    //   266  1      13-14
    //   267  1      15-16
    //   268  1      17-18
    //   269  2      19-22
    //   270  2      23-26
    //   271  2      27-30
    //   272  2      31-34
    //   273  3      35-42
    //   274  3      43-50
    //   275  3      51-58
    //   276  3      59-66
    //   277  4      67-82
    //   278  4      83-98
    //   279  4      99-114
    //   280  4      115-130
    //   281  5      131-162
    //   282  5      163-194
    //   283  5      195-226
    //   284  5      227-257
    //   285  0      258
    if length <= 10 {
        Some(257 + l as u16)
    } else if length == 258 {
        Some(285)
    } else {
        // length 11..=257
        // Find the slot whose range covers length.
        let mut sym = 265u16;
        let mut base = 11usize;
        let mut extra_bits = 1u32;
        loop {
            let range = 1usize << extra_bits;
            if length < base + range {
                return Some(sym);
            }
            sym += 1;
            base += range;
            if sym >= 285 {
                return Some(285);
            }
            // Extra bits increase every 4 slots.
            if (sym - 261) % 4 == 0 && sym <= 284 {
                extra_bits += 1;
            }
        }
    }
}

/// Map a match distance (1..=32768) to a distance symbol (0..=29).
fn distance_to_sym(distance: usize) -> Option<usize> {
    if distance == 0 || distance > 32768 {
        return None;
    }
    let d = distance - 1;
    if d < 4 {
        return Some(d);
    }
    // Distance symbols 4..=29.
    // Each slot covers 2^(extra_bits) values where extra_bits = (slot-2)/2.
    let bits = (d as u32).ilog2();
    let slot = (bits as usize) * 2 + ((d >> (bits - 1)) & 1);
    Some(slot.min(29))
}

/// Fixed literal/length Huffman codes (RFC 1951 §3.2.6).
/// `(code, length)` for each symbol 0..=287.
static FIXED_LIT: [(u16, u8); 288] = build_fixed_lit_table();

const fn build_fixed_lit_table() -> [(u16, u8); 288] {
    let mut t = [(0u16, 0u8); 288];
    // Symbols 0-143: 8-bit codes 0b00110000..=0b10111111.
    let mut i = 0;
    while i < 144 {
        t[i] = (0b00110000 + i as u16, 8);
        i += 1;
    }
    // Symbols 144-255: 9-bit codes 0b110010000..=0b111111111.
    while i < 256 {
        t[i] = (0b110010000 + (i - 144) as u16, 9);
        i += 1;
    }
    // Symbols 256-279: 7-bit codes 0b0000000..=0b0010111.
    while i < 280 {
        t[i] = (((i - 256) as u16), 7);
        i += 1;
    }
    // Symbols 280-287: 8-bit codes 0b11000000..=0b11000111.
    while i < 288 {
        t[i] = (0b11000000 + (i - 280) as u16, 8);
        i += 1;
    }
    t
}

/// Length symbol table per RFC 1951 §3.2.5.
/// `(base_length, extra_bits_count)` indexed by `length_sym - 257`.
/// The formula is `length = base + extra_value` where `extra_value` is
/// `extra_bits_count` bits read from the stream.
static LENGTH_TABLE: [(u32, u32); 29] = [
    (3, 0),
    (4, 0),
    (5, 0),
    (6, 0),
    (7, 0),
    (8, 0),
    (9, 0),
    (10, 0),
    (11, 1),
    (13, 1),
    (15, 1),
    (17, 1),
    (19, 2),
    (23, 2),
    (27, 2),
    (31, 2),
    (35, 3),
    (43, 3),
    (51, 3),
    (59, 3),
    (67, 4),
    (83, 4),
    (99, 4),
    (115, 4),
    (131, 5),
    (163, 5),
    (195, 5),
    (227, 5),
    (258, 0),
];

/// Distance symbol table per RFC 1951 §3.2.5.
/// `(base_distance, extra_bits_count)` indexed by `distance_sym`.
/// Formula: `distance = base + extra_value`.
static DIST_TABLE: [(u32, u32); 30] = [
    (1, 0),
    (2, 0),
    (3, 0),
    (4, 0),
    (5, 1),
    (7, 1),
    (9, 2),
    (13, 2),
    (17, 3),
    (25, 3),
    (33, 4),
    (49, 4),
    (65, 5),
    (97, 5),
    (129, 6),
    (193, 6),
    (257, 7),
    (385, 7),
    (513, 8),
    (769, 8),
    (1025, 9),
    (1537, 9),
    (2049, 10),
    (3073, 10),
    (4097, 11),
    (6145, 11),
    (8193, 12),
    (12289, 12),
    (16385, 13),
    (24577, 13),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_input_returns_none() {
        let input = b"abc";
        assert!(deflate_fixed_huffman(input).unwrap().is_none());
    }

    #[test]
    fn length_to_sym_basic() {
        assert_eq!(length_to_sym(3), Some(257));
        assert_eq!(length_to_sym(4), Some(258));
        assert_eq!(length_to_sym(10), Some(264));
        assert_eq!(length_to_sym(258), Some(285));
        assert_eq!(length_to_sym(2), None);
        assert_eq!(length_to_sym(259), None);
    }

    #[test]
    fn distance_to_sym_basic() {
        assert_eq!(distance_to_sym(1), Some(0));
        assert_eq!(distance_to_sym(4), Some(3));
        assert_eq!(distance_to_sym(32768), Some(29));
    }

    #[test]
    fn fixed_lit_table_correct_for_known_symbols() {
        // Symbol 256 (end of block): 7-bit code 0b0000000.
        assert_eq!(FIXED_LIT[256], (0, 7));
        // Symbol 0: 8-bit code 0b00110000 = 48.
        assert_eq!(FIXED_LIT[0], (48, 8));
        // Symbol 144: 9-bit code 0b110010000 = 400.
        assert_eq!(FIXED_LIT[144], (400, 9));
        // Symbol 280: 8-bit code 0b11000000 = 192.
        assert_eq!(FIXED_LIT[280], (192, 8));
    }

    #[test]
    fn round_trips_simple_repetitive() {
        let input: Vec<u8> = vec![b'A'; 200];
        let compressed = deflate_fixed_huffman(&input).unwrap().expect("encode");
        let decoded =
            crate::libdeflate::inflate::inflate(&compressed, input.len()).expect("decode");
        assert_eq!(decoded, input);
    }

    #[test]
    fn round_trips_text_input_through_inflate() {
        let input = b"the quick brown fox jumps over the lazy dog ".repeat(20);
        let compressed = deflate_fixed_huffman(&input)
            .unwrap()
            .expect("non-trivial output");
        let decoded =
            crate::libdeflate::inflate::inflate(&compressed, input.len()).unwrap_or_else(|e| {
                panic!("inflate error: {e}");
            });
        if decoded != input {
            // Find the first divergence point for diagnostics.
            let diverge = decoded.iter().zip(input.iter()).position(|(a, b)| a != b);
            let dlen = decoded.len();
            let ilen = input.len();
            panic!(
                "round-trip mismatch: decoded {dlen} bytes vs input {ilen} bytes; \
                 first divergence at {:?}",
                diverge
            );
        }
    }

    #[test]
    fn compresses_repetitive_better_than_stored() {
        let input: Vec<u8> = (0..50_000).map(|i| (i % 251) as u8).collect();
        let huffman = deflate_fixed_huffman(&input).unwrap().expect("huffman");
        let stored = super::super::deflate::deflate_stored(&input).unwrap();
        assert!(
            huffman.len() < stored.len(),
            "Huffman ({} B) should beat stored ({} B) on repetitive input",
            huffman.len(),
            stored.len()
        );
    }

    fn lcg_bytes(seed: u64, len: usize) -> Vec<u8> {
        let mut s = seed;
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            s = s
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            out.push((s >> 33) as u8);
        }
        out
    }

    fn mixed_payload(len: usize) -> Vec<u8> {
        let words = [
            b"the ".as_slice(),
            b"quick ",
            b"brown ",
            b"fox ",
            b"jumps ",
            b"over ",
            b"lazy ",
            b"dog ",
            b"0123456789 ",
        ];
        let mut out = Vec::with_capacity(len);
        let mut s = 0x9E37_79B9_7F4A_7C15u64;
        while out.len() < len {
            s = s.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            let pick = ((s >> 33) as usize) % (words.len() + 1);
            if pick == words.len() {
                out.push((s >> 41) as u8);
            } else {
                out.extend_from_slice(words[pick]);
            }
        }
        out.truncate(len);
        out
    }

    fn streaming_tokens(input: &[u8], chunk: usize, level: u8) -> Vec<Lz77Token> {
        let mut tok = Lz77Tokenizer::new(params_for_level(level));
        let mut out = Vec::new();
        for piece in input.chunks(chunk.max(1)) {
            out.extend(tok.push(piece));
        }
        out.extend(tok.finish());
        out
    }

    #[test]
    fn streaming_tokenizer_matches_one_shot_across_chunk_sizes() {
        let payloads = [
            Vec::new(),
            b"a".to_vec(),
            b"abcabcabc".to_vec(),
            vec![b'z'; 40_000],
            lcg_bytes(7, 50_000),
            mixed_payload(70_000),
        ];
        for payload in &payloads {
            for level in [1u8, 3, 4, 6, 9] {
                let expected = collect_tokens_with(payload, &params_for_level(level));
                for chunk in [1usize, 2, 3, 7, 64, 4096, 70_000] {
                    assert_eq!(
                        streaming_tokens(payload, chunk, level),
                        expected,
                        "payload {} bytes, level {level}, chunk {chunk}",
                        payload.len()
                    );
                }
            }
        }
    }

    #[test]
    fn streaming_tokenizer_spans_window_boundary() {
        // Longer than the 32 KiB window so trimming and the chain ring
        // are exercised; the tail repeats an early segment at maximum
        // distance.
        let mut payload = lcg_bytes(11, 100_000);
        let head_start = 1000;
        let dist = 32_768;
        let copy = payload[head_start..head_start + 2000].to_vec();
        payload[head_start + dist..head_start + dist + 2000].copy_from_slice(&copy);
        for level in [1u8, 6, 9] {
            let expected = collect_tokens_with(&payload, &params_for_level(level));
            for chunk in [13usize, 1024, 40_000] {
                assert_eq!(
                    streaming_tokens(&payload, chunk, level),
                    expected,
                    "level {level}, chunk {chunk}"
                );
            }
        }
    }
}
