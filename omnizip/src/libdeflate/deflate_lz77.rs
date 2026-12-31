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

/// Search-tier parameters for the libdeflate lazy / lazy2 parsers:
/// libdeflate's level table for levels 5–9. Higher levels clamp to the
/// level-9 tier (the near-optimal parser libdeflate uses for levels
/// 10–12 is not ported).
#[derive(Clone, Copy, Debug)]
pub struct DeflateParams {
    /// Maximum hash-chain nodes examined per position.
    pub max_search_depth: usize,
    /// Stop the chain walk once a match of this length is found.
    pub nice_match_length: usize,
    /// Look two positions ahead instead of one (`lazy2`).
    pub lazy2: bool,
}

/// Parameters for the libdeflate lazy / lazy2 parse at a zlib level.
#[must_use]
pub const fn libdeflate_params_for_level(level: u8) -> DeflateParams {
    match level {
        0..=5 => DeflateParams {
            max_search_depth: 16,
            nice_match_length: 30,
            lazy2: false,
        },
        6 => DeflateParams {
            max_search_depth: 35,
            nice_match_length: 65,
            lazy2: false,
        },
        7 => DeflateParams {
            max_search_depth: 100,
            nice_match_length: 130,
            lazy2: false,
        },
        8 => DeflateParams {
            max_search_depth: 300,
            nice_match_length: MAX_MATCH,
            lazy2: true,
        },
        _ => DeflateParams {
            max_search_depth: 600,
            nice_match_length: MAX_MATCH,
            lazy2: true,
        },
    }
}

/// Run the libdeflate lazy / lazy2 LZ77 parser (levels 5–9 of its level
/// table) and return the token stream.
///
/// The match finder is a port of libdeflate's `hc_matchfinder`: a
/// single-entry hash table for length-3 matches plus hash chains over
/// 4-byte sequences, so every chain node is a real 4-byte candidate.
/// The parser defers a match when a sufficiently better one starts at
/// the next position (lazy) or two positions ahead (lazy2), scoring the
/// trade-off by length gain against offset magnitude exactly as
/// libdeflate does.
#[must_use]
pub fn collect_tokens_libdeflate(input: &[u8], params: &DeflateParams) -> Vec<Lz77Token> {
    collect_tokens_libdeflate_with_blocks(input, params).0
}

/// The libdeflate parser plus the dynamic block boundaries it observes
/// while parsing (libdeflate ends blocks during the parse loop, resets
/// its literal frequencies at each boundary, and recalculates the
/// minimum match length every ~10 KiB from the block's running literal
/// distribution).
pub(crate) fn collect_tokens_libdeflate_with_blocks(
    input: &[u8],
    params: &DeflateParams,
) -> (Vec<Lz77Token>, Vec<usize>) {
    use crate::libdeflate::deflate_dynamic::{
        BlockSplitStats, MAX_BLOCK_SEQUENCES, MIN_BLOCK_LENGTH, SOFT_MAX_BLOCK_LENGTH,
    };

    fn choose_max_block_end(block_begin: usize, in_end: usize) -> usize {
        if in_end - block_begin < SOFT_MAX_BLOCK_LENGTH + MIN_BLOCK_LENGTH {
            in_end
        } else {
            block_begin + SOFT_MAX_BLOCK_LENGTH
        }
    }

    let n = input.len();
    if n == 0 {
        return (Vec::new(), Vec::new());
    }
    let mut mf = HcMatchFinder::new(n);
    let mut out = Vec::with_capacity(n / 2);
    let mut block_ends = Vec::new();
    let mut in_next = 0usize;

    while in_next < n {
        let in_block_begin = in_next;
        let in_max_block_end = choose_max_block_end(in_block_begin, n);
        let mut stats = BlockSplitStats::new();
        let mut lit_freq = [0u32; 256];
        let mut sequences = 0usize;
        let mut min_len = calculate_min_match_len(
            input,
            in_block_begin,
            in_max_block_end - in_block_begin,
            params.max_search_depth,
        );
        let mut next_recalc_min_len = in_next + (n - in_next).min(10_000);

        loop {
            if in_next >= next_recalc_min_len {
                min_len = recalculate_min_match_len(&lit_freq, params.max_search_depth);
                let remaining = n.saturating_sub(next_recalc_min_len);
                let elapsed = in_next - in_block_begin;
                next_recalc_min_len += remaining.min(elapsed);
            }

            let max_len = MAX_MATCH.min(n - in_next);
            let nice_len = params.nice_match_length.min(max_len);
            let (mut cur_len, mut cur_off) = mf.longest_match(
                input,
                in_next,
                min_len - 1,
                max_len,
                nice_len,
                params.max_search_depth,
            );
            if cur_len < min_len || (cur_len == MIN_MATCH && cur_off > 8192) {
                // No match found.  Choose a literal.
                let literal = input[in_next];
                out.push(Lz77Token::Literal(literal));
                lit_freq[usize::from(literal)] += 1;
                stats.observe_literal(literal);
                in_next += 1;
            } else {
                in_next += 1;

                // We have a match starting at `in_next - 1`.
                loop {
                    let match_start = in_next - 1;
                    let max_len = MAX_MATCH.min(n - match_start);
                    let nice_len = params.nice_match_length.min(max_len);
                    if cur_len >= nice_len {
                        // Very long match: choose it immediately.
                        out.push(match_token(cur_len, cur_off));
                        stats.observe_match(cur_len);
                        sequences += 1;
                        mf.skip_bytes(input, in_next, cur_len - 1);
                        in_next += cur_len - 1;
                        break;
                    }

                    // Try to find a better match at the next position, with
                    // half the search depth.
                    let next_max = MAX_MATCH.min(n - in_next);
                    let next_nice = params.nice_match_length.min(next_max);
                    let (next_len, next_off) = mf.longest_match(
                        input,
                        in_next,
                        cur_len - 1,
                        next_max,
                        next_nice,
                        params.max_search_depth / 2,
                    );
                    in_next += 1;
                    if next_len >= cur_len
                        && 4 * (next_len - cur_len) as i64 + i64::from(bsr32(cur_off))
                            - i64::from(bsr32(next_off))
                            > 2
                    {
                        // Much better match at the next position: output a
                        // literal, then the next match becomes the current one.
                        let literal = input[in_next - 2];
                        out.push(Lz77Token::Literal(literal));
                        lit_freq[usize::from(literal)] += 1;
                        stats.observe_literal(literal);
                        cur_len = next_len;
                        cur_off = next_off;
                        continue;
                    }

                    if params.lazy2 {
                        // Look ahead another position, with a quarter of the
                        // search depth.
                        let next2_max = MAX_MATCH.min(n - in_next);
                        let next2_nice = params.nice_match_length.min(next2_max);
                        let (next2_len, next2_off) = mf.longest_match(
                            input,
                            in_next,
                            cur_len - 1,
                            next2_max,
                            next2_nice,
                            params.max_search_depth / 4,
                        );
                        in_next += 1;
                        if next2_len >= cur_len
                            && 4 * (next2_len - cur_len) as i64 + i64::from(bsr32(cur_off))
                                - i64::from(bsr32(next2_off))
                                > 6
                        {
                            // Much better match two positions ahead: two literals.
                            for literal in [input[in_next - 3], input[in_next - 2]] {
                                out.push(Lz77Token::Literal(literal));
                                lit_freq[usize::from(literal)] += 1;
                                stats.observe_literal(literal);
                            }
                            cur_len = next2_len;
                            cur_off = next2_off;
                            continue;
                        }
                        // No better match at either of the next two positions.
                        out.push(match_token(cur_len, cur_off));
                        stats.observe_match(cur_len);
                        sequences += 1;
                        if cur_len > 3 {
                            mf.skip_bytes(input, in_next, cur_len - 3);
                            in_next += cur_len - 3;
                        }
                    } else {
                        // No better match at the next position.
                        out.push(match_token(cur_len, cur_off));
                        stats.observe_match(cur_len);
                        sequences += 1;
                        mf.skip_bytes(input, in_next, cur_len - 2);
                        in_next += cur_len - 2;
                    }
                    break;
                }
            }

            if in_next < in_max_block_end
                && sequences < MAX_BLOCK_SEQUENCES
                && !stats.should_end_block(in_block_begin, in_next, n)
            {
                continue;
            }
            block_ends.push(out.len());
            break;
        }
    }
    (out, block_ends)
}

fn match_token(len: usize, off: usize) -> Lz77Token {
    Lz77Token::Match {
        length: len as u16,
        distance: off as u16,
    }
}

/// libdeflate's `choose_min_match_len`: make the minimum match length
/// depend on how many distinct literals the data uses (cheap literals
/// make short matches worthless), and on the search depth.
fn choose_min_match_len(num_used_literals: usize, max_search_depth: usize) -> usize {
    const MIN_LENS: [u8; 80] = [
        9, 9, 9, 9, 9, 9, 8, 8, 7, 7, 6, 6, 6, 6, 6, 6, //
        5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, //
        5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 5, 4, 4, 4, //
        4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, //
        4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, 4, //
    ];
    let mut min_len = if num_used_literals >= MIN_LENS.len() {
        3
    } else {
        usize::from(MIN_LENS[num_used_literals])
    };
    // With a low max_search_depth it may be too hard to find long matches.
    if max_search_depth < 16 {
        if max_search_depth < 5 {
            min_len = min_len.min(4);
        } else if max_search_depth < 10 {
            min_len = min_len.min(5);
        } else {
            min_len = min_len.min(7);
        }
    }
    min_len
}

/// libdeflate's `calculate_min_match_len`: scan the first 4 KiB of the
/// upcoming block (or the whole block if shorter) for distinct literals.
fn calculate_min_match_len(
    input: &[u8],
    start: usize,
    data_len: usize,
    max_search_depth: usize,
) -> usize {
    if data_len < 512 {
        return MIN_MATCH;
    }
    let scan_len = data_len.min(4096);
    let scan = &input[start..start + scan_len];
    let mut used = [false; 256];
    let mut num_used = 0usize;
    for &b in scan {
        let slot = usize::from(b);
        if !used[slot] {
            used[slot] = true;
            num_used += 1;
        }
    }
    choose_min_match_len(num_used, max_search_depth)
}

/// libdeflate's `recalculate_min_match_len`: update the minimum match
/// length from the literals actually chosen in the current block,
/// ignoring literals that occur less than 1/1024 of the time.
fn recalculate_min_match_len(lit_freq: &[u32; 256], max_search_depth: usize) -> usize {
    let literal_freq: u32 = lit_freq.iter().sum();
    let cutoff = literal_freq >> 10;
    let num_used = lit_freq.iter().filter(|&&freq| freq > cutoff).count();
    choose_min_match_len(num_used, max_search_depth)
}

/// Index of the highest set bit (`bsr32`).
fn bsr32(v: usize) -> u32 {
    if v == 0 {
        0
    } else {
        usize::BITS - 1 - v.leading_zeros()
    }
}

/// libdeflate's hash: the top `num_bits` bits of a multiplicative hash.
#[inline]
fn lz_hash(seq: u32, num_bits: u32) -> usize {
    (seq.wrapping_mul(0x1E35_A7BD) >> (32 - num_bits)) as usize
}

#[inline]
fn read_u32_at(input: &[u8], pos: usize) -> u32 {
    u32::from_le_bytes([input[pos], input[pos + 1], input[pos + 2], input[pos + 3]])
}

/// libdeflate's `lz_extend`: length of the common prefix of
/// `input[a..a + max_len]` and `input[b..]`, starting from `start_len`.
#[inline]
fn lz_extend(input: &[u8], a: usize, b: usize, start_len: usize, max_len: usize) -> usize {
    let mut len = start_len;
    while len + 8 <= max_len {
        let wa = u64::from_le_bytes(input[a + len..a + len + 8].try_into().expect("8 bytes"));
        let wb = u64::from_le_bytes(input[b + len..b + len + 8].try_into().expect("8 bytes"));
        let diff = wa ^ wb;
        if diff != 0 {
            return len + ((diff.trailing_zeros() as usize) >> 3);
        }
        len += 8;
    }
    while len + 4 <= max_len {
        let wa = u32::from_le_bytes(input[a + len..a + len + 4].try_into().expect("4 bytes"));
        let wb = u32::from_le_bytes(input[b + len..b + len + 4].try_into().expect("4 bytes"));
        let diff = wa ^ wb;
        if diff != 0 {
            return len + ((diff.trailing_zeros() as usize) >> 3);
        }
        len += 4;
    }
    while len < max_len && input[a + len] == input[b + len] {
        len += 1;
    }
    len
}

const HC_HASH3_ORDER: u32 = 15;
const HC_HASH4_ORDER: u32 = 16;
/// Positions further back than this are unreachable.
const HC_WINDOW: usize = 32_768;
const HC_NO_POS: u32 = u32::MAX;

/// Port of libdeflate's `hc_matchfinder`: a single-entry hash table for
/// length-3 matches plus hash chains over 4-byte sequences.
struct HcMatchFinder {
    hash3_tab: Vec<u32>,
    hash4_tab: Vec<u32>,
    /// `next_tab[pos]` = previous position with the same 4-byte hash.
    next_tab: Vec<u32>,
}

impl HcMatchFinder {
    fn new(input_len: usize) -> Self {
        Self {
            hash3_tab: vec![HC_NO_POS; 1 << HC_HASH3_ORDER],
            hash4_tab: vec![HC_NO_POS; 1 << HC_HASH4_ORDER],
            next_tab: vec![HC_NO_POS; input_len],
        }
    }

    /// Insert `pos` into both tables.
    fn insert(&mut self, input: &[u8], pos: usize) {
        let seq = read_u32_at(input, pos);
        self.hash3_tab[lz_hash(seq & 0x00FF_FFFF, HC_HASH3_ORDER)] = pos as u32;
        let h4 = lz_hash(seq, HC_HASH4_ORDER);
        self.next_tab[pos] = self.hash4_tab[h4];
        self.hash4_tab[h4] = pos as u32;
    }

    /// libdeflate's `hc_matchfinder_skip_bytes`: advance the matchfinder
    /// over `count` positions without searching. Near the end of the
    /// input (fewer than `count + 5` bytes left) nothing is inserted,
    /// matching the reference.
    fn skip_bytes(&mut self, input: &[u8], pos: usize, count: usize) {
        if pos >= input.len() || count + 5 > input.len() - pos {
            return;
        }
        for p in pos..pos + count {
            self.insert(input, p);
        }
    }

    /// libdeflate's `hc_matchfinder_longest_match`: find the longest
    /// match at `pos` longer than `best_len`, walking at most
    /// `max_search_depth` chain nodes. Returns `(length, offset)`; the
    /// length equals `best_len` when nothing longer was found.
    fn longest_match(
        &mut self,
        input: &[u8],
        pos: usize,
        best_len: usize,
        max_len: usize,
        nice_len: usize,
        max_search_depth: usize,
    ) -> (usize, usize) {
        if max_len < 5 {
            return (best_len, 0);
        }
        let seq4 = read_u32_at(input, pos);
        let node3 = self.hash3_tab[lz_hash(seq4 & 0x00FF_FFFF, HC_HASH3_ORDER)];
        let h4 = lz_hash(seq4, HC_HASH4_ORDER);
        let mut node4 = self.hash4_tab[h4];

        // Update for length 3 matches (single entry) and length 4+
        // matches (prepend to the chain).
        self.hash3_tab[lz_hash(seq4 & 0x00FF_FFFF, HC_HASH3_ORDER)] = pos as u32;
        self.next_tab[pos] = node4;
        self.hash4_tab[h4] = pos as u32;

        let cutoff = pos as isize - HC_WINDOW as isize;
        let valid = |node: u32| node != HC_NO_POS && (node as isize) > cutoff;

        let mut best_len = best_len;
        let mut best_pos = pos;
        let mut depth = max_search_depth;

        // Guarded form of the reference's "last 4 bytes and first 4
        // bytes" pre-check for a longer match.
        let fast_check = |input: &[u8], mp: usize, best_len: usize| -> bool {
            if mp + best_len + 1 <= input.len() && pos + best_len + 1 <= input.len() {
                read_u32_at(input, mp + best_len - 3) == read_u32_at(input, pos + best_len - 3)
                    && read_u32_at(input, mp) == seq4
            } else {
                input[mp + best_len] == input[pos + best_len]
            }
        };

        if best_len < 4 {
            // No match of length >= 4 found yet: check for a length 3
            // match, then a length 4 match.
            if !valid(node3) {
                return (best_len, pos - best_pos);
            }
            if best_len < 3
                && read_u32_at(input, node3 as usize) & 0x00FF_FFFF == seq4 & 0x00FF_FFFF
            {
                best_len = 3;
                best_pos = node3 as usize;
            }

            if !valid(node4) {
                return (best_len, pos - best_pos);
            }
            loop {
                let mp = node4 as usize;
                if read_u32_at(input, mp) == seq4 {
                    best_pos = mp;
                    break;
                }
                node4 = self.next_tab[mp];
                if !valid(node4) {
                    return (best_len, pos - best_pos);
                }
                depth -= 1;
                if depth == 0 {
                    return (best_len, pos - best_pos);
                }
            }
            // Found a match of length >= 4.  Extend it to its full length.
            best_len = lz_extend(input, pos, best_pos, 4, max_len);
            if best_len >= nice_len {
                return (best_len, pos - best_pos);
            }
            node4 = self.next_tab[best_pos];
            if !valid(node4) {
                return (best_len, pos - best_pos);
            }
            depth -= 1;
            if depth == 0 {
                return (best_len, pos - best_pos);
            }
        } else if !valid(node4) || best_len >= nice_len {
            return (best_len, pos - best_pos);
        }

        // Check for matches of length >= 5.
        loop {
            let mp;
            loop {
                let cand = node4 as usize;
                if fast_check(input, cand, best_len) {
                    mp = cand;
                    break;
                }
                node4 = self.next_tab[cand];
                if !valid(node4) {
                    return (best_len, pos - best_pos);
                }
                depth -= 1;
                if depth == 0 {
                    return (best_len, pos - best_pos);
                }
            }
            let len = lz_extend(input, pos, mp, 4, max_len);
            if len > best_len {
                best_len = len;
                best_pos = mp;
                if best_len >= nice_len {
                    return (best_len, pos - best_pos);
                }
            }
            node4 = self.next_tab[mp];
            if !valid(node4) {
                return (best_len, pos - best_pos);
            }
            depth -= 1;
            if depth == 0 {
                return (best_len, pos - best_pos);
            }
        }
    }
}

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

    #[test]
    fn libdeflate_parser_emits_valid_tokens_at_every_level() {
        let payloads = [
            lcg_bytes(5, 40_000),
            mixed_payload(70_000),
            b"abcabcabc".repeat(4000),
        ];
        for payload in &payloads {
            for level in 5u8..=9 {
                let params = libdeflate_params_for_level(level);
                let tokens = collect_tokens_libdeflate(payload, &params);
                let covered: usize = tokens
                    .iter()
                    .map(|t| match *t {
                        Lz77Token::Literal(_) => 1,
                        Lz77Token::Match { length, .. } => usize::from(length),
                    })
                    .sum();
                assert_eq!(covered, payload.len(), "level {level}");
                for tok in &tokens {
                    if let Lz77Token::Match { length, distance } = *tok {
                        assert!((length as usize) >= MIN_MATCH && (length as usize) <= MAX_MATCH);
                        assert!(distance >= 1 && usize::from(distance) <= WINDOW_SIZE);
                    }
                }
                let wire = deflate_fixed_huffman_from_tokens(payload.len(), &tokens).unwrap();
                let decoded = crate::libdeflate::inflate::inflate(&wire, payload.len()).unwrap();
                assert_eq!(&decoded, payload, "level {level}");
            }
        }
    }

    #[test]
    fn min_match_len_heuristic_matches_libdeflate_table() {
        assert_eq!(choose_min_match_len(0, 600), 9);
        assert_eq!(choose_min_match_len(6, 600), 8);
        assert_eq!(choose_min_match_len(16, 600), 5);
        assert_eq!(choose_min_match_len(45, 600), 4);
        assert_eq!(choose_min_match_len(80, 600), 3);
        // Low search depths cap the heuristic.
        assert_eq!(choose_min_match_len(0, 4), 4);
        assert_eq!(choose_min_match_len(0, 8), 5);
        assert_eq!(choose_min_match_len(0, 12), 7);
    }

    #[test]
    fn recalc_min_match_len_ignores_rare_literals() {
        let mut freqs = [0u32; 256];
        // 5000 literals spread evenly across 100 symbols: each is above
        // the 1/1024 cutoff, so all 100 count -> min_len 3.
        for byte in 0..100u8 {
            freqs[usize::from(byte)] = 50;
        }
        assert_eq!(recalculate_min_match_len(&freqs, 600), 3);
        // Concentrate the mass in 6 symbols: only those exceed cutoff.
        let mut freqs = [0u32; 256];
        for byte in 0..5u8 {
            freqs[usize::from(byte)] = 1000;
        }
        freqs[200] = 1; // below cutoff (5001 >> 10), ignored
        assert_eq!(recalculate_min_match_len(&freqs, 600), 9);
    }

    #[test]
    fn initial_single_literal_open_does_not_lock_min_len_for_later_blocks() {
        // The first 4 KiB contain one distinct byte, so the block-start
        // estimate picks min_len 9.  Once the parser reaches the mixed
        // region and recalculates from the block's chosen literals, the
        // minimum length must drop and short matches become available.
        let mut payload = vec![0u8; 5_000];
        payload.extend_from_slice(&mixed_payload(80_000));
        let params = libdeflate_params_for_level(9);
        let (tokens, block_ends) = collect_tokens_libdeflate_with_blocks(&payload, &params);
        assert_eq!(block_ends.last().copied(), Some(tokens.len()));
        let mut pos = 0usize;
        let mut short_after_transition = 0usize;
        for tok in &tokens {
            match *tok {
                Lz77Token::Literal(_) => pos += 1,
                Lz77Token::Match { length, .. } => {
                    if pos >= 10_000 && (4..9).contains(&usize::from(length)) {
                        short_after_transition += 1;
                    }
                    pos += usize::from(length);
                }
            }
        }
        assert_eq!(pos, payload.len());
        assert!(
            short_after_transition > 0,
            "recalculated min_len never took effect"
        );
    }
}
