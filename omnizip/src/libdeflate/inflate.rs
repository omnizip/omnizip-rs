//! Pure-Rust RFC 1951 DEFLATE inflate.
//!
//! Phase 2 of TODO 104: in-house decoder that replaces the `miniz_oxide`
//! delegation. Wire format is RFC 1951 (raw DEFLATE); callers that
//! have zlib or gzip framing around it must strip the wrapper first.
//!
//! ## Algorithm
//!
//! 1. Read 3-bit block header: `BFINAL` + `BTYPE`.
//!    - `BTYPE=00`: stored (uncompressed) — copy raw bytes.
//!    - `BTYPE=01`: fixed Huffman codes — pre-defined tables.
//!    - `BTYPE=10`: dynamic Huffman — code tables in the stream.
//!    - `BTYPE=11`: reserved (error).
//! 2. Decode literals/lengths/distances using the block's Huffman
//!    tables. Drive the LZ77 back-reference loop until end-of-block.
//! 3. Repeat until the final block (`BFINAL=1`).

#![forbid(unsafe_code)]
#![allow(clippy::cast_possible_truncation, clippy::needless_range_loop)]

use crate::codecs::{CodecId, OmnizipError};

/// Convenience alias for the crate's error type.
type Error = OmnizipError;

/// Build a `Corrupt` error scoped to libdeflate.
fn corrupt(reason: impl Into<String>) -> Error {
    OmnizipError::Corrupt {
        codec: CodecId::LIBDEFLATE,
        reason: reason.into(),
    }
}

/// Inflate a raw RFC 1951 DEFLATE stream into a byte vector.
///
/// `expected_len` hints the initial output capacity; the decoder
/// stops as soon as it reaches the final block (BFINAL=1).
///
/// # Errors
///
/// Returns [`OmnizipError::Corrupt`] on malformed input.
pub fn inflate(input: &[u8], expected_len: usize) -> Result<Vec<u8>, Error> {
    inflate_with_consumed(input, expected_len).map(|(out, _)| out)
}

/// Like [`inflate`] but refuses to produce more than `max_output`
/// bytes.  Used by archive readers that enforce a bounded read
/// contract (per-entry size caps, cumulative budgets); a stream whose
/// output would exceed the cap fails with a `Corrupt` error naming the
/// limit instead of allocating past it.
///
/// `expected_len` still only sizes the initial allocation (clamped by
/// both the caller cap and the DEFLATE expansion bound).
///
/// # Errors
///
/// Returns [`Error`] on malformed/truncated input, or when the output
/// would exceed `max_output` (or the internal 1032× expansion safety
/// bound when that is tighter).
pub fn inflate_with_limit(
    input: &[u8],
    expected_len: usize,
    max_output: usize,
) -> Result<Vec<u8>, Error> {
    inflate_with_consumed_limit(input, expected_len, Some(max_output)).map(|(out, _)| out)
}

/// Like [`inflate`] but also reports how many input bytes the DEFLATE
/// stream consumed (the caller's trailer/next-member starts there;
/// bits already read from the final byte are not re-consumed).
///
/// `expected_len` only sizes the initial allocation; it is untrusted
/// (archive headers lie) and is capped at the ratio bound.
///
/// # Errors
///
/// Returns [`Error`] on malformed/truncated input, or when the output
/// exceeds the DEFLATE expansion bound (1032× the input — the cheapest
/// possible match is 2 bits for 258 bytes, so valid streams can never
/// reach it; only bombs and corrupt streams do).
pub fn inflate_with_consumed(input: &[u8], expected_len: usize) -> Result<(Vec<u8>, usize), Error> {
    inflate_with_consumed_limit(input, expected_len, None)
}

/// Like [`inflate_with_limit`] but also reports how many input bytes the
/// DEFLATE stream consumed. `max_output` of `None` applies only the
/// internal 1032× expansion safety bound.
///
/// # Errors
///
/// Returns [`Error`] on malformed/truncated input, or when the output
/// would exceed `max_output` (or the internal safety bound).
pub fn inflate_with_consumed_limit(
    input: &[u8],
    expected_len: usize,
    max_output: Option<usize>,
) -> Result<(Vec<u8>, usize), Error> {
    let mut reader = BitReader::new(input);
    // Safety cap: a valid stream cannot expand beyond 1032× its input
    // (1-bit length code + 1-bit distance code buys at most 258 output
    // bytes; stored blocks are 1:1). The slack covers alignment
    // rounding. Unlike a caller-supplied bound this one cannot be
    // scaled by a lying archive header.
    let safety = input.len().saturating_mul(1032).saturating_add(4096);
    let max_out = max_output.map_or(safety, |cap| cap.min(safety));
    // When the caller's cap is the binding limit, report it in errors
    // so bounded archive reads surface a clear "N-byte limit" message.
    let caller_cap = max_output.filter(|&cap| cap < safety);
    // `expected_len` is an untrusted header hint: cap the initial
    // reserve so a lying archive cannot force a large allocation
    // before a single byte is decoded. The Vec grows as real output
    // is produced.
    const MAX_INITIAL_CAPACITY: usize = 1 << 20;
    let mut out = Vec::with_capacity(expected_len.min(max_out).min(MAX_INITIAL_CAPACITY));

    loop {
        let bfinal = reader.read_bits(1)?;
        let btype = reader.read_bits(2)?;
        match btype {
            0 => inflate_stored(&mut reader, &mut out, max_out, caller_cap)?,
            1 => {
                let lit = fixed_lit_table();
                let dist = fixed_dist_table();
                inflate_block(&mut reader, &mut out, lit, dist, max_out, caller_cap)?;
            }
            2 => {
                let (lit, dist) = read_dynamic_tables(&mut reader)?;
                inflate_block(&mut reader, &mut out, &lit, &dist, max_out, caller_cap)?;
            }
            _ => return Err(corrupt("DEFLATE: invalid BTYPE 3 (reserved)")),
        }
        if bfinal == 1 {
            break;
        }
    }
    let consumed = reader.consumed_bytes();
    Ok((out, consumed))
}

fn output_limit_error(max_out: usize, caller_cap: Option<usize>) -> Error {
    match caller_cap {
        Some(cap) => corrupt(format!("DEFLATE: output exceeds the {cap}-byte limit")),
        None => corrupt(format!(
            "DEFLATE: output exceeds safety cap ({max_out} bytes) — likely corrupt stream"
        )),
    }
}

// ---------------------------------------------------------------------------
// Bit reader (LSB-first).
// ---------------------------------------------------------------------------

pub(crate) struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    bits: u64,
    nbits: u32,
    /// Where the real bits end once the buffer has been zero-extended
    /// past end-of-input (`None` while every buffered bit is real).
    /// Bits above this mark are phantom padding: peeking at them is
    /// fine (the lookup needs a fixed window), consuming them is
    /// truncation.
    real_nbits: Option<u32>,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            bits: 0,
            nbits: 0,
            real_nbits: None,
        }
    }

    /// Refill the bit buffer to at least `n` bits.
    ///
    /// Fast path: when the input still has at least 8 bytes and no
    /// phantom zero bits have been inserted yet, load as many whole
    /// bytes as fit in the 64-bit window in one go. That is up to
    /// `(64 - nbits) / 8` bytes (6-8 for the `n <= 15` calls this
    /// decoder makes), so one load feeds several symbols instead of
    /// one or two byte loads per symbol. The slow path below keeps
    /// the original byte-at-a-time behaviour, including the
    /// `real_nbits` phantom-bit bookkeeping at end of input.
    #[inline]
    fn refill(&mut self, n: u32) -> Result<(), Error> {
        if self.nbits >= n {
            return Ok(());
        }
        if self.real_nbits.is_none() {
            let room = ((64 - self.nbits) / 8) as usize;
            if self.pos + room <= self.data.len() {
                let chunk = if self.pos + 8 <= self.data.len() {
                    let bytes: [u8; 8] = self.data[self.pos..self.pos + 8]
                        .try_into()
                        .expect("8-byte slice");
                    u64::from_le_bytes(bytes)
                } else {
                    let mut c = 0u64;
                    for i in 0..room {
                        c |= u64::from(self.data[self.pos + i]) << (8 * i);
                    }
                    c
                };
                let mask = if room == 8 {
                    u64::MAX
                } else {
                    (1u64 << (room * 8)) - 1
                };
                self.bits |= (chunk & mask) << self.nbits;
                self.pos += room;
                self.nbits += (room as u32) * 8;
                return Ok(());
            }
        }
        while self.nbits < n {
            if self.pos >= self.data.len() {
                // Not enough input bytes. Zero-extend so a Huffman
                // lookup can still probe short codes near the end;
                // consuming beyond the real bits is rejected in
                // read_bits/decode, so phantom zeros can never turn
                // into output (the old behavior of decoding an
                // endless zero-stream was a decompression bomb).
                self.real_nbits.get_or_insert(self.nbits);
                self.nbits = n;
                return Ok(());
            }
            let byte = u64::from(self.data[self.pos]);
            self.pos += 1;
            self.bits |= byte << self.nbits;
            self.nbits += 8;
        }
        Ok(())
    }

    /// Real (non-phantom) bits currently consumable.
    #[inline]
    fn available_real(&self) -> u32 {
        match self.real_nbits {
            Some(real) => self.nbits.min(real),
            None => self.nbits,
        }
    }

    #[inline]
    /// Whole bytes consumed so far: the read cursor minus any whole
    /// byte still buffered in `bits` (the LSB-first buffer holds up to
    /// 8 unread bits belonging to earlier-loaded bytes).
    fn consumed_bytes(&self) -> usize {
        self.pos - (self.nbits / 8) as usize
    }

    #[inline(always)]
    fn read_bits(&mut self, n: u32) -> Result<u32, Error> {
        if n == 0 {
            return Ok(0);
        }
        self.refill(n)?;
        if self.real_nbits.is_some() && n > self.available_real() {
            return Err(corrupt("DEFLATE: unexpected end of input"));
        }
        let mask = (1u64 << n) - 1;
        let value = (self.bits & mask) as u32;
        self.bits >>= n;
        self.nbits -= n;
        Ok(value)
    }

    #[cfg(test)]
    #[inline]
    fn peek_bits(&mut self, n: u32) -> Result<u32, Error> {
        if n == 0 {
            return Ok(0);
        }
        self.refill(n)?;
        let mask = (1u64 << n) - 1;
        Ok((self.bits & mask) as u32)
    }

    fn align_to_byte(&mut self) {
        let drop = self.nbits & 7;
        self.bits >>= drop;
        self.nbits -= drop;
    }

    fn read_byte(&mut self) -> Result<u8, Error> {
        // Whole bytes may already sit in the bit buffer (bulk refill
        // and `align_to_byte` leave byte-aligned data there). Drain
        // them first; only real bits are eligible (no phantom zeros
        // from end-of-input zero extension).
        if self.real_nbits.is_none() && self.nbits >= 8 {
            let b = (self.bits & 0xFF) as u8;
            self.bits >>= 8;
            self.nbits -= 8;
            return Ok(b);
        }
        if self.pos >= self.data.len() {
            return Err(corrupt("DEFLATE: byte read past end of input"));
        }
        let b = self.data[self.pos];
        self.pos += 1;
        Ok(b)
    }
}

// ---------------------------------------------------------------------------
// Block types.
// ---------------------------------------------------------------------------

fn inflate_stored(
    reader: &mut BitReader<'_>,
    out: &mut Vec<u8>,
    max_out: usize,
    caller_cap: Option<usize>,
) -> Result<(), Error> {
    reader.align_to_byte();
    let len_lo = reader.read_byte()?;
    let len_hi = reader.read_byte()?;
    let nlen_lo = reader.read_byte()?;
    let nlen_hi = reader.read_byte()?;
    let len = u16::from(len_lo) | (u16::from(len_hi) << 8);
    let nlen = u16::from(nlen_lo) | (u16::from(nlen_hi) << 8);
    if nlen != !len {
        return Err(corrupt(format!(
            "DEFLATE: stored-block NLEN ({nlen}) != ~LEN ({})",
            !len
        )));
    }
    if out.len().saturating_add(usize::from(len)) > max_out {
        return Err(output_limit_error(max_out, caller_cap));
    }
    for _ in 0..len {
        out.push(reader.read_byte()?);
    }
    Ok(())
}

fn inflate_block(
    reader: &mut BitReader<'_>,
    out: &mut Vec<u8>,
    lit_table: &HuffmanTable,
    dist_table: &HuffmanTable,
    max_out: usize,
    caller_cap: Option<usize>,
) -> Result<(), Error> {
    loop {
        let sym = u32::from(lit_table.decode(reader)?);
        match sym {
            0..=255 => {
                if out.len() >= max_out {
                    return Err(output_limit_error(max_out, caller_cap));
                }
                out.push(sym as u8);
            }
            256 => return Ok(()),
            257..=285 => {
                let idx = (sym - 257) as usize;
                let (base_len, extra_bits) = LENGTH_BASE_EXTRA[idx];
                let extra = if extra_bits > 0 {
                    reader.read_bits(extra_bits)?
                } else {
                    0
                };
                let length = base_len + extra;

                let dist_sym = dist_table.decode(reader)? as usize;
                if dist_sym >= DIST_BASE_EXTRA.len() {
                    return Err(corrupt(format!(
                        "DEFLATE: distance symbol {dist_sym} out of range"
                    )));
                }
                let (base_dist, extra_d) = DIST_BASE_EXTRA[dist_sym];
                let extra = if extra_d > 0 {
                    reader.read_bits(extra_d)?
                } else {
                    0
                };
                let distance = (base_dist + extra) as usize;

                let start = out.len().checked_sub(distance).ok_or_else(|| {
                    corrupt(format!(
                        "DEFLATE: distance {distance} exceeds output length {}",
                        out.len()
                    ))
                })?;
                if out.len().saturating_add(length as usize) > max_out {
                    return Err(output_limit_error(max_out, caller_cap));
                }
                copy_match(out, start, distance, length as usize);
            }
            _ => return Err(corrupt(format!("DEFLATE: invalid symbol {sym} (>285)"))),
        }
    }
}

/// Append a back-reference of `length` bytes starting `distance` bytes
/// before the current end of `out` (`start == out.len() - distance`).
///
/// Overlapping matches (distance < length) repeat the period: copy it
/// once, then double the filled run. This replaces the byte-at-a-time
/// push loop with slice copies, producing the same bytes.
#[inline]
fn copy_match(out: &mut Vec<u8>, start: usize, distance: usize, length: usize) {
    debug_assert_eq!(start + distance, out.len());
    if distance == 0 || distance >= length {
        out.extend_from_within(start..start + length);
        return;
    }
    let end = out.len();
    out.reserve(length);
    // Copy the period once (its source lies wholly before `end`).
    out.extend_from_within(start..end);
    let mut done = distance;
    while done < length {
        let take = done.min(length - done);
        out.extend_from_within(end..end + take);
        done += take;
    }
}

// ---------------------------------------------------------------------------
// Length/distance base+extra tables (RFC 1951 §3.2.5).
// ---------------------------------------------------------------------------

const LENGTH_BASE_EXTRA: [(u32, u32); 29] = [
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

const DIST_BASE_EXTRA: [(u32, u32); 30] = [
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

// ---------------------------------------------------------------------------
// Canonical Huffman decode table.
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct HuffmanTable {
    /// Lookup: `(symbol, code_length)` indexed by the reversed next
    /// `max_bits` bits. Short codes are duplicated across all
    /// extensions.
    table: Vec<(u16, u8)>,
    max_bits: u32,
    /// `(1 << max_bits) - 1`, precomputed for the hot decode path.
    peek_mask: u64,
}

impl HuffmanTable {
    /// Build from per-symbol code lengths.
    ///
    /// # Errors
    ///
    /// Returns [`OmnizipError::Corrupt`] if the lengths don't form a
    /// valid Huffman tree.
    pub fn from_lengths(code_lengths: &[u8]) -> Result<Self, Error> {
        let max_bits = code_lengths.iter().copied().max().unwrap_or(0) as usize;
        if max_bits == 0 {
            return Err(corrupt(
                "DEFLATE: empty Huffman table (all code lengths are 0)",
            ));
        }

        let mut bl_count = vec![0u32; max_bits + 1];
        for &len in code_lengths {
            if len > 0 {
                bl_count[len as usize] += 1;
            }
        }

        let mut next_code = vec![0u32; max_bits + 1];
        let mut code: u32 = 0;
        for bits in 1..=max_bits {
            code = (code + bl_count[bits - 1]) << 1;
            next_code[bits] = code;
        }

        let table_size = 1usize << max_bits;
        let mut table = vec![(0u16, 0u8); table_size];
        for (sym, &len) in code_lengths.iter().enumerate() {
            if len == 0 {
                continue;
            }
            let len_u = len as usize;
            let canonical = next_code[len_u];
            next_code[len_u] += 1;
            let reversed = reverse_bits(canonical, len);
            let extensions = table_size >> len_u;
            let start = reversed as usize;
            for ext in 0..extensions {
                let idx = start + (ext << len_u);
                if idx >= table_size {
                    return Err(corrupt(format!(
                        "DEFLATE: Huffman table overflow at symbol {sym} (idx {idx})"
                    )));
                }
                table[idx] = (sym as u16, len);
            }
        }

        Ok(Self {
            table,
            max_bits: max_bits as u32,
            peek_mask: (1u64 << max_bits) - 1,
        })
    }

    /// Decode one symbol from the bit reader.
    #[inline(always)]
    pub(crate) fn decode(&self, reader: &mut BitReader<'_>) -> Result<u16, Error> {
        reader.refill(self.max_bits)?;
        let peek = (reader.bits & self.peek_mask) as usize;
        let (sym, len) = self.table[peek];
        if len == 0 {
            return Err(corrupt(format!(
                "DEFLATE: Huffman lookup miss (peek={peek:#012b})"
            )));
        }
        // With no phantom zero-extension every buffered bit is real,
        // and `refill` guarantees `nbits >= max_bits >= len`. Only
        // near end of input can the code overlap zero padding.
        if reader.real_nbits.is_some() && u32::from(len) > reader.available_real() {
            return Err(corrupt(
                "DEFLATE: unexpected end of input (truncated Huffman code)",
            ));
        }
        let len = u32::from(len);
        reader.bits >>= len;
        reader.nbits -= len;
        Ok(sym)
    }
}

/// Reverse the low `n` bits of `value`. Canonical Huffman codes are
/// MSB-first; the LSB-first bit reader indexes the lookup table by
/// reversed bits.
fn reverse_bits(value: u32, n: u8) -> u32 {
    let mut v = value;
    let mut r = 0u32;
    for _ in 0..n {
        r = (r << 1) | (v & 1);
        v >>= 1;
    }
    r
}

// ---------------------------------------------------------------------------
// Fixed Huffman tables (RFC 1951 §3.2.6).
// ---------------------------------------------------------------------------

use std::sync::OnceLock;

static FIXED_LIT: OnceLock<HuffmanTable> = OnceLock::new();
static FIXED_DIST: OnceLock<HuffmanTable> = OnceLock::new();

fn fixed_lit_table() -> &'static HuffmanTable {
    FIXED_LIT.get_or_init(|| {
        let mut lens = [0u8; 288];
        for i in 0..144 {
            lens[i] = 8;
        }
        for i in 144..256 {
            lens[i] = 9;
        }
        for i in 256..280 {
            lens[i] = 7;
        }
        for i in 280..288 {
            lens[i] = 8;
        }
        HuffmanTable::from_lengths(&lens)
            .expect("fixed literal/length table is valid by construction")
    })
}

fn fixed_dist_table() -> &'static HuffmanTable {
    FIXED_DIST.get_or_init(|| {
        let lens = [5u8; 30];
        HuffmanTable::from_lengths(&lens).expect("fixed distance table is valid by construction")
    })
}

// ---------------------------------------------------------------------------
// Dynamic Huffman tables (RFC 1951 §3.2.7).
// ---------------------------------------------------------------------------

const CL_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

fn read_dynamic_tables(reader: &mut BitReader<'_>) -> Result<(HuffmanTable, HuffmanTable), Error> {
    let hlit = reader.read_bits(5)? + 257;
    let hdist = reader.read_bits(5)? + 1;
    let hclen = reader.read_bits(4)? + 4;

    let mut cl_lens = [0u8; 19];
    for i in 0..hclen as usize {
        cl_lens[CL_ORDER[i]] = reader.read_bits(3)? as u8;
    }
    let cl_table = HuffmanTable::from_lengths(&cl_lens)?;

    let total = (hlit + hdist) as usize;
    let mut lengths = Vec::with_capacity(total);
    while lengths.len() < total {
        let sym = cl_table.decode(reader)?;
        match sym {
            0..=15 => lengths.push(sym as u8),
            16 => {
                let repeat = 3 + reader.read_bits(2)?;
                let prev = *lengths
                    .last()
                    .ok_or_else(|| corrupt("DEFLATE: code-length symbol 16 has no predecessor"))?;
                for _ in 0..repeat {
                    lengths.push(prev);
                }
            }
            17 => {
                let repeat = 3 + reader.read_bits(3)?;
                lengths.resize(lengths.len() + repeat as usize, 0u8);
            }
            18 => {
                let repeat = 11 + reader.read_bits(7)?;
                lengths.resize(lengths.len() + repeat as usize, 0u8);
            }
            _ => {
                return Err(corrupt(format!(
                    "DEFLATE: invalid code-length symbol {sym}"
                )))
            }
        }
    }
    if lengths.len() > total {
        return Err(corrupt(format!(
            "DEFLATE: code-length expansion overshot ({} > {total})",
            lengths.len()
        )));
    }
    let lit_lens = &lengths[..hlit as usize];
    let dist_lens = &lengths[hlit as usize..total];
    let lit = HuffmanTable::from_lengths(lit_lens)?;
    let dist = HuffmanTable::from_lengths(dist_lens)?;
    Ok((lit, dist))
}

// ---------------------------------------------------------------------------
// Resumable raw-DEFLATE decoder (zran-style checkpoints).
// ---------------------------------------------------------------------------

/// Maximum DEFLATE history window (RFC 1951 maximum match distance).
pub const DEFLATE_WINDOW_SIZE: usize = 32 * 1024;

/// Rolling window of the last [`DEFLATE_WINDOW_SIZE`] output bytes.
///
/// Matches only ever reach back this far, so keeping exactly one window
/// (plus the current bit position and block tables) is enough to resume
/// decoding anywhere in a stream.
#[derive(Clone)]
struct HistoryWindow {
    buf: Box<[u8]>,
    pos: usize,
    len: usize,
}

impl HistoryWindow {
    fn new() -> Self {
        Self {
            buf: vec![0u8; DEFLATE_WINDOW_SIZE].into_boxed_slice(),
            pos: 0,
            len: 0,
        }
    }

    #[inline]
    fn push(&mut self, byte: u8) {
        self.buf[self.pos] = byte;
        self.pos = (self.pos + 1) % DEFLATE_WINDOW_SIZE;
        if self.len < DEFLATE_WINDOW_SIZE {
            self.len += 1;
        }
    }

    /// Byte `distance` positions back (1-based); `None` if the distance
    /// exceeds the output produced so far.
    #[inline]
    fn byte_at_distance(&self, distance: usize) -> Option<u8> {
        if distance == 0 || distance > self.len {
            return None;
        }
        let index = (self.pos + DEFLATE_WINDOW_SIZE - distance) % DEFLATE_WINDOW_SIZE;
        Some(self.buf[index])
    }

    /// Copy of the window in oldest-to-newest order.
    fn ordered(&self) -> Vec<u8> {
        if self.len < DEFLATE_WINDOW_SIZE {
            self.buf[..self.len].to_vec()
        } else {
            let mut out = Vec::with_capacity(DEFLATE_WINDOW_SIZE);
            out.extend_from_slice(&self.buf[self.pos..]);
            out.extend_from_slice(&self.buf[..self.pos]);
            out
        }
    }
}

#[derive(Clone)]
enum DecodeStage {
    /// Expecting a 3-bit block header.
    BlockHeader,
    /// Copying `remaining` raw bytes of a stored block.
    Stored { remaining: usize, bfinal: bool },
    /// Decoding symbols of a Huffman block.
    Huffman {
        lit: HuffmanTable,
        dist: HuffmanTable,
        bfinal: bool,
    },
    /// Final block fully decoded.
    Finished,
}

#[derive(Clone, Copy)]
struct PendingMatch {
    length: u32,
    distance: u32,
}

/// Result of one [`RawDeflateDecoder::decode`] call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DecodeProgress {
    /// Compressed bytes accepted from the call's input slice. Advance the
    /// caller's compressed cursor by this many bytes; any remaining bytes
    /// must be passed again on the next call.
    pub bytes_consumed: usize,
    /// Uncompressed bytes written into the call's output slice.
    pub bytes_written: usize,
    /// True once the final block (BFINAL=1) has been fully decoded.
    pub finished: bool,
}

/// Cloneable, resumable raw RFC 1951 DEFLATE decoder.
///
/// Unlike [`inflate`], which consumes a complete stream in one call, this
/// decoder is an incremental state machine: feed compressed chunks with
/// [`decode`](Self::decode), write into bounded output buffers, and take
/// [`snapshot`](Self::snapshot) checkpoints at any call boundary. A
/// snapshot carries the exact bit position, block/Huffman state, any
/// pending match, and the 32 KiB history window, so
/// [`from_snapshot`](Self::from_snapshot) can resume from that point with
/// the compressed bytes starting at [`input_offset`](Self::input_offset).
///
/// This is the zran pattern used for random access into gzip streams:
/// checkpoint every N decompressed bytes during a scan, then restore the
/// nearest checkpoint and decode forward to the requested offset.
#[derive(Clone)]
pub struct RawDeflateDecoder {
    bits: u64,
    nbits: u32,
    input_offset: u64,
    output_offset: u64,
    window: HistoryWindow,
    stage: DecodeStage,
    pending_match: Option<PendingMatch>,
}

impl Default for RawDeflateDecoder {
    fn default() -> Self {
        Self::new()
    }
}

/// Snapshot of a [`RawDeflateDecoder`] at a chosen input/output offset.
#[derive(Clone)]
pub struct RawDeflateSnapshot(RawDeflateDecoder);

impl RawDeflateSnapshot {
    /// Compressed byte offset to resume the input at.
    #[must_use]
    pub fn input_offset(&self) -> u64 {
        self.0.input_offset
    }

    /// Uncompressed byte offset already produced.
    #[must_use]
    pub fn output_offset(&self) -> u64 {
        self.0.output_offset
    }

    /// Exact bit position (bits consumed from the compressed stream start).
    #[must_use]
    pub fn bit_position(&self) -> u64 {
        self.0.bit_position()
    }

    /// Copy of the last 32 KiB of output (oldest to newest).
    #[must_use]
    pub fn history_window(&self) -> Vec<u8> {
        self.0.window.ordered()
    }
}

impl RawDeflateDecoder {
    /// Create a decoder at the start of a raw DEFLATE stream.
    #[must_use]
    pub fn new() -> Self {
        Self {
            bits: 0,
            nbits: 0,
            input_offset: 0,
            output_offset: 0,
            window: HistoryWindow::new(),
            stage: DecodeStage::BlockHeader,
            pending_match: None,
        }
    }

    /// Total compressed bytes accepted into decoder state. Resume input
    /// slices at this offset (bits already buffered from those bytes are
    /// retained in the state).
    #[must_use]
    pub fn input_offset(&self) -> u64 {
        self.input_offset
    }

    /// Total uncompressed bytes produced.
    #[must_use]
    pub fn output_offset(&self) -> u64 {
        self.output_offset
    }

    /// Number of compressed bits consumed from the stream start.
    #[must_use]
    pub fn bit_position(&self) -> u64 {
        self.input_offset
            .saturating_mul(8)
            .saturating_sub(u64::from(self.nbits))
    }

    /// Byte offset where whole-byte consumed input ends: uses the same
    /// definition as [`inflate_with_consumed`] (whole bytes still buffered
    /// in the bit reader are not counted). For stream-end offsets, use
    /// this after [`is_finished`](Self::is_finished).
    #[must_use]
    pub fn consumed_input_offset(&self) -> u64 {
        self.input_offset.saturating_sub(u64::from(self.nbits / 8))
    }

    /// Copy of the last 32 KiB of output (oldest to newest).
    #[must_use]
    pub fn history_window(&self) -> Vec<u8> {
        self.window.ordered()
    }

    /// Whether the final block has been fully decoded.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        matches!(self.stage, DecodeStage::Finished)
    }

    /// Validate that the stream reached its end; returns a `Corrupt`
    /// error when the decoder is still waiting for input.
    ///
    /// # Errors
    ///
    /// Returns [`OmnizipError::Corrupt`] if the final block has not been
    /// decoded (truncated stream).
    pub fn finish(&self) -> Result<(), Error> {
        if self.is_finished() {
            Ok(())
        } else {
            Err(corrupt("DEFLATE: unexpected end of input"))
        }
    }

    /// Capture the complete resumable state at the current offsets.
    #[must_use]
    pub fn snapshot(&self) -> RawDeflateSnapshot {
        RawDeflateSnapshot(self.clone())
    }

    /// Construct a decoder resumed from a snapshot. Feed compressed input
    /// starting at [`RawDeflateSnapshot::input_offset`].
    #[must_use]
    pub fn from_snapshot(snapshot: &RawDeflateSnapshot) -> Self {
        snapshot.0.clone()
    }

    /// Decode as much as possible from `input` into `output`.
    ///
    /// Stops when `output` is full, the final block completes, or more
    /// compressed input is needed. A symbol or block header that does not
    /// fit in the remaining input is not partially applied: its bytes stay
    /// unaccepted (`bytes_consumed` excludes them) and the caller retries
    /// with a larger slice.
    ///
    /// # Errors
    ///
    /// Returns [`OmnizipError::Corrupt`] on malformed stream data or an
    /// expansion beyond the DEFLATE ratio safety bound.
    #[allow(clippy::too_many_lines)]
    pub fn decode(&mut self, input: &[u8], output: &mut [u8]) -> Result<DecodeProgress, Error> {
        let mut pos = 0usize;
        let mut written = 0usize;

        loop {
            if self.is_finished() {
                break;
            }
            if self.pending_match.is_some() {
                if written >= output.len() {
                    break;
                }
                self.emit_pending_match(output, &mut written, pos)?;
                continue;
            }
            if written >= output.len() {
                break;
            }

            // Bomb guard, relative to all compressed bytes accepted so far.
            let accepted_bits = self.input_offset + pos as u64;
            let max_out = accepted_bits.saturating_mul(1032).saturating_add(4096);
            if self.output_offset > max_out {
                return Err(corrupt(format!(
                    "DEFLATE: output exceeds safety cap ({max_out} bytes) — likely corrupt stream"
                )));
            }

            match std::mem::replace(&mut self.stage, DecodeStage::BlockHeader) {
                DecodeStage::Finished => {
                    self.stage = DecodeStage::Finished;
                    break;
                }
                DecodeStage::BlockHeader => {
                    let mut cursor = BitCursor::new(input, pos, self.bits, self.nbits);
                    if let Some(stage) = parse_block_header(&mut cursor)? {
                        self.bits = cursor.bits;
                        self.nbits = cursor.nbits;
                        pos = cursor.pos;
                        self.stage = stage;
                    } else {
                        self.stage = DecodeStage::BlockHeader;
                        break;
                    }
                }
                DecodeStage::Stored {
                    mut remaining,
                    bfinal,
                } => {
                    while remaining > 0 && written < output.len() {
                        if self.nbits >= 8 {
                            let byte = (self.bits & 0xFF) as u8;
                            self.bits >>= 8;
                            self.nbits -= 8;
                            output[written] = byte;
                            written += 1;
                            self.window.push(byte);
                            self.output_offset += 1;
                            remaining -= 1;
                        } else if pos < input.len() {
                            let take = remaining.min(output.len() - written).min(input.len() - pos);
                            for &byte in &input[pos..pos + take] {
                                output[written] = byte;
                                written += 1;
                                self.window.push(byte);
                                self.output_offset += 1;
                            }
                            pos += take;
                            remaining -= take;
                        } else {
                            break;
                        }
                    }
                    if remaining == 0 {
                        self.stage = if bfinal {
                            DecodeStage::Finished
                        } else {
                            DecodeStage::BlockHeader
                        };
                        continue;
                    }
                    self.stage = DecodeStage::Stored { remaining, bfinal };
                    break;
                }
                DecodeStage::Huffman { lit, dist, bfinal } => {
                    let mut cursor = BitCursor::new(input, pos, self.bits, self.nbits);
                    let symbol = parse_huffman_symbol(&mut cursor, &lit, &dist)?;
                    let Some(symbol) = symbol else {
                        self.stage = DecodeStage::Huffman { lit, dist, bfinal };
                        break;
                    };
                    match symbol {
                        DecodedSymbol::Literal(byte) => {
                            self.bits = cursor.bits;
                            self.nbits = cursor.nbits;
                            pos = cursor.pos;
                            self.stage = DecodeStage::Huffman { lit, dist, bfinal };
                            output[written] = byte;
                            written += 1;
                            self.window.push(byte);
                            self.output_offset += 1;
                        }
                        DecodedSymbol::EndOfBlock => {
                            self.bits = cursor.bits;
                            self.nbits = cursor.nbits;
                            pos = cursor.pos;
                            self.stage = if bfinal {
                                DecodeStage::Finished
                            } else {
                                DecodeStage::BlockHeader
                            };
                        }
                        DecodedSymbol::Match { length, distance } => {
                            if self.window.byte_at_distance(distance as usize).is_none() {
                                return Err(corrupt(format!(
                                    "DEFLATE: distance {distance} exceeds output length {}",
                                    self.output_offset
                                )));
                            }
                            self.bits = cursor.bits;
                            self.nbits = cursor.nbits;
                            pos = cursor.pos;
                            self.stage = DecodeStage::Huffman { lit, dist, bfinal };
                            self.pending_match = Some(PendingMatch { length, distance });
                        }
                    }
                }
            }
        }

        self.input_offset += pos as u64;
        Ok(DecodeProgress {
            bytes_consumed: pos,
            bytes_written: written,
            finished: self.is_finished(),
        })
    }

    fn emit_pending_match(
        &mut self,
        output: &mut [u8],
        written: &mut usize,
        pos: usize,
    ) -> Result<(), Error> {
        let accepted = self.input_offset + pos as u64;
        let max_out = accepted.saturating_mul(1032).saturating_add(4096);
        if self.output_offset > max_out {
            return Err(corrupt(format!(
                "DEFLATE: output exceeds safety cap ({max_out} bytes) — likely corrupt stream"
            )));
        }
        if let Some(pending) = self.pending_match.as_mut() {
            while pending.length > 0 && *written < output.len() {
                let byte = self
                    .window
                    .byte_at_distance(pending.distance as usize)
                    .ok_or_else(|| {
                        corrupt(format!(
                            "DEFLATE: distance {} exceeds output length {}",
                            pending.distance, self.output_offset
                        ))
                    })?;
                output[*written] = byte;
                *written += 1;
                self.window.push(byte);
                self.output_offset += 1;
                pending.length -= 1;
            }
            if pending.length == 0 {
                self.pending_match = None;
            }
        }
        Ok(())
    }
}

/// Local bit cursor layered over the decoder's persistent bit buffer.
/// Transactional uses copy `(bits, nbits, pos)` and only commit when a
/// whole block header/symbol parsed, so short input never corrupts state.
struct BitCursor<'a> {
    data: &'a [u8],
    pos: usize,
    bits: u64,
    nbits: u32,
}

impl<'a> BitCursor<'a> {
    fn new(data: &'a [u8], pos: usize, bits: u64, nbits: u32) -> Self {
        Self {
            data,
            pos,
            bits,
            nbits,
        }
    }

    #[inline]
    fn ensure(&mut self, n: u32) -> bool {
        while self.nbits < n {
            if self.pos >= self.data.len() {
                return false;
            }
            self.bits |= u64::from(self.data[self.pos]) << self.nbits;
            self.pos += 1;
            self.nbits += 8;
        }
        true
    }

    #[inline]
    fn read_bits(&mut self, n: u32) -> Option<u32> {
        if n == 0 {
            return Some(0);
        }
        if !self.ensure(n) {
            return None;
        }
        let mask = (1u64 << n) - 1;
        let value = (self.bits & mask) as u32;
        self.bits >>= n;
        self.nbits -= n;
        Some(value)
    }

    fn align_to_byte(&mut self) {
        let drop = self.nbits & 7;
        self.bits >>= drop;
        self.nbits -= drop;
    }

    fn decode_symbol(&mut self, table: &HuffmanTable) -> Result<Option<u16>, Error> {
        self.ensure(table.max_bits);
        let mask = (1u64 << table.max_bits) - 1;
        let peek = (self.bits & mask) as usize;
        let (sym, len) = table.table[peek];
        if len == 0 {
            if self.nbits < table.max_bits {
                return Ok(None);
            }
            return Err(corrupt(format!(
                "DEFLATE: Huffman lookup miss (peek={peek:#012b})"
            )));
        }
        let len = u32::from(len);
        if len > self.nbits {
            return Ok(None);
        }
        self.bits >>= len;
        self.nbits -= len;
        Ok(Some(sym))
    }
}

enum DecodedSymbol {
    Literal(u8),
    Match { length: u32, distance: u32 },
    EndOfBlock,
}

fn parse_block_header(cursor: &mut BitCursor<'_>) -> Result<Option<DecodeStage>, Error> {
    let Some(bfinal) = cursor.read_bits(1) else {
        return Ok(None);
    };
    let Some(btype) = cursor.read_bits(2) else {
        return Ok(None);
    };
    let bfinal = bfinal == 1;
    match btype {
        0 => {
            cursor.align_to_byte();
            let Some(len_lo) = cursor.read_bits(8) else {
                return Ok(None);
            };
            let Some(len_hi) = cursor.read_bits(8) else {
                return Ok(None);
            };
            let Some(nlen_lo) = cursor.read_bits(8) else {
                return Ok(None);
            };
            let Some(nlen_hi) = cursor.read_bits(8) else {
                return Ok(None);
            };
            let len = u16::from(len_lo as u8) | (u16::from(len_hi as u8) << 8);
            let nlen = u16::from(nlen_lo as u8) | (u16::from(nlen_hi as u8) << 8);
            if nlen != !len {
                return Err(corrupt(format!(
                    "DEFLATE: stored-block NLEN ({nlen}) != ~LEN ({})",
                    !len
                )));
            }
            Ok(Some(DecodeStage::Stored {
                remaining: len as usize,
                bfinal,
            }))
        }
        1 => Ok(Some(DecodeStage::Huffman {
            lit: fixed_lit_table().clone(),
            dist: fixed_dist_table().clone(),
            bfinal,
        })),
        2 => match read_dynamic_tables_cursor(cursor)? {
            Some((lit, dist)) => Ok(Some(DecodeStage::Huffman { lit, dist, bfinal })),
            None => Ok(None),
        },
        _ => Err(corrupt("DEFLATE: invalid BTYPE 3 (reserved)")),
    }
}

fn read_dynamic_tables_cursor(
    cursor: &mut BitCursor<'_>,
) -> Result<Option<(HuffmanTable, HuffmanTable)>, Error> {
    let Some(hlit_bits) = cursor.read_bits(5) else {
        return Ok(None);
    };
    let Some(hdist_bits) = cursor.read_bits(5) else {
        return Ok(None);
    };
    let Some(hclen_bits) = cursor.read_bits(4) else {
        return Ok(None);
    };
    let hlit = hlit_bits + 257;
    let hdist = hdist_bits + 1;
    let hclen = hclen_bits + 4;

    let mut cl_lens = [0u8; 19];
    for i in 0..hclen as usize {
        let Some(v) = cursor.read_bits(3) else {
            return Ok(None);
        };
        cl_lens[CL_ORDER[i]] = v as u8;
    }
    let cl_table = HuffmanTable::from_lengths(&cl_lens)?;

    let total = (hlit + hdist) as usize;
    let mut lengths = Vec::with_capacity(total);
    while lengths.len() < total {
        let Some(sym) = cursor.decode_symbol(&cl_table)? else {
            return Ok(None);
        };
        match sym {
            0..=15 => lengths.push(sym as u8),
            16 => {
                let Some(extra) = cursor.read_bits(2) else {
                    return Ok(None);
                };
                let repeat = 3 + extra;
                let prev = *lengths
                    .last()
                    .ok_or_else(|| corrupt("DEFLATE: code-length symbol 16 has no predecessor"))?;
                for _ in 0..repeat {
                    lengths.push(prev);
                }
            }
            17 => {
                let Some(extra) = cursor.read_bits(3) else {
                    return Ok(None);
                };
                let repeat = 3 + extra;
                lengths.resize(lengths.len() + repeat as usize, 0u8);
            }
            18 => {
                let Some(extra) = cursor.read_bits(7) else {
                    return Ok(None);
                };
                let repeat = 11 + extra;
                lengths.resize(lengths.len() + repeat as usize, 0u8);
            }
            _ => {
                return Err(corrupt(format!(
                    "DEFLATE: invalid code-length symbol {sym}"
                )))
            }
        }
    }
    if lengths.len() > total {
        return Err(corrupt(format!(
            "DEFLATE: code-length expansion overshot ({} > {total})",
            lengths.len()
        )));
    }
    let lit_lens = &lengths[..hlit as usize];
    let dist_lens = &lengths[hlit as usize..total];
    let lit = HuffmanTable::from_lengths(lit_lens)?;
    let dist = HuffmanTable::from_lengths(dist_lens)?;
    Ok(Some((lit, dist)))
}

fn parse_huffman_symbol(
    cursor: &mut BitCursor<'_>,
    lit_table: &HuffmanTable,
    dist_table: &HuffmanTable,
) -> Result<Option<DecodedSymbol>, Error> {
    let Some(sym) = cursor.decode_symbol(lit_table)? else {
        return Ok(None);
    };
    match sym {
        0..=255 => Ok(Some(DecodedSymbol::Literal(sym as u8))),
        256 => Ok(Some(DecodedSymbol::EndOfBlock)),
        257..=285 => {
            let idx = (sym - 257) as usize;
            let (base_len, extra_bits) = LENGTH_BASE_EXTRA[idx];
            let extra = if extra_bits > 0 {
                let Some(v) = cursor.read_bits(extra_bits) else {
                    return Ok(None);
                };
                v
            } else {
                0
            };
            let length = base_len + extra;

            let Some(dist_sym) = cursor.decode_symbol(dist_table)? else {
                return Ok(None);
            };
            let dist_sym = dist_sym as usize;
            if dist_sym >= DIST_BASE_EXTRA.len() {
                return Err(corrupt(format!(
                    "DEFLATE: distance symbol {dist_sym} out of range"
                )));
            }
            let (base_dist, extra_d) = DIST_BASE_EXTRA[dist_sym];
            let extra = if extra_d > 0 {
                let Some(v) = cursor.read_bits(extra_d) else {
                    return Ok(None);
                };
                v
            } else {
                0
            };
            let distance = base_dist + extra;
            Ok(Some(DecodedSymbol::Match { length, distance }))
        }
        _ => Err(corrupt(format!("DEFLATE: invalid symbol {sym} (>285)"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reverse_bits_basic() {
        assert_eq!(reverse_bits(0b1101, 4), 0b1011);
        assert_eq!(reverse_bits(0b1, 1), 1);
        assert_eq!(reverse_bits(0b10, 2), 0b01);
    }

    #[test]
    fn fixed_tables_build() {
        let _ = fixed_lit_table();
        let _ = fixed_dist_table();
    }

    #[test]
    fn from_lengths_simple() {
        let lens = [2u8, 2, 2, 2];
        let table = HuffmanTable::from_lengths(&lens).expect("valid");
        assert_eq!(table.max_bits, 2);
        assert_eq!(table.table.len(), 4);
    }

    #[test]
    fn empty_lengths_error() {
        let lens = [0u8; 4];
        let err = HuffmanTable::from_lengths(&lens).unwrap_err();
        let _ = err;
    }

    #[test]
    fn bit_reader_lsb_first() {
        let data = [0b10110011u8, 0b11110000];
        let mut br = BitReader::new(&data);
        // First 3 bits LSB-first from 0b10110011 = 011
        assert_eq!(br.read_bits(3).unwrap(), 0b011);
        // Next 3 bits = 110
        assert_eq!(br.read_bits(3).unwrap(), 0b110);
    }

    #[test]
    fn bit_reader_rejects_phantom_bits() {
        // Reading past the end must error, not invent zero bits —
        // the phantom zero-stream was the decompression-bomb root
        // cause (2026-09-21 archive FFI fuzz).
        let data = [0b11111111u8];
        let mut br = BitReader::new(&data);
        assert_eq!(br.read_bits(8).unwrap(), 0xff);
        assert!(br.read_bits(1).is_err());
        // Peeking is still allowed (fixed lookup window)…
        assert!(br.peek_bits(9).is_ok());
        // …but every real bit is gone.
        assert_eq!(br.available_real(), 0);
    }

    /// Truncated streams must fail fast, not decode an endless
    /// zero-extension into gigabytes of output. This is the pinned
    /// shape of the fuzz hang: a mutated zip's deflate payload cut
    /// mid-stream.
    #[test]
    fn truncated_stream_errors_instead_of_bombing() {
        let plain = vec![b'a'; 300_000];
        let deflated = crate::libdeflate::deflate_wire(&plain, 6).expect("deflate");
        // Cut the stream well before its end (an end-of-block symbol
        // lives at the tail): every length must be an error, quickly.
        for cut in [deflated.len() / 2, deflated.len() / 4, 10] {
            let started = std::time::Instant::now();
            let res = inflate(&deflated[..cut], 1 << 40);
            assert!(res.is_err(), "cut at {cut} should error");
            assert!(
                started.elapsed() < std::time::Duration::from_secs(2),
                "cut at {cut} took too long — bomb behavior is back"
            );
        }
    }

    /// The expansion cap is 1032× the input + slack: no valid stream
    /// can reach it (cheapest match = 2 bits per 258 bytes), and it
    /// must not false-positive on highly compressible data either.
    #[test]
    fn ratio_cap_bounds_bombs_without_false_positives() {
        // False-positive check: all-zeros is near the theoretical
        // max ratio a real encoder produces.
        let plain = vec![0u8; 1 << 20];
        let deflated = crate::libdeflate::deflate_wire(&plain, 6).expect("deflate");
        let ratio = plain.len() / deflated.len().max(1);
        assert!(ratio < 1032, "test premise: encoder stays under the bound");
        let out = inflate(&deflated, 0).expect("valid max-ratio stream decodes");
        assert_eq!(out, plain);

        // Bomb check: same stream, header claiming a gigantic size —
        // the claim must not scale the allocation or the cap.
        let huge_hint = usize::MAX;
        let out = inflate(&deflated, huge_hint).expect("declared size is only a hint");
        assert_eq!(out.len(), plain.len());
    }

    fn sample_plain(len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        let mut seed = 0x1234_5678u32;
        while out.len() < len {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let line = format!(
                "record {} {} {}\n",
                out.len() / 7,
                seed % 97,
                "the quick brown fox jumps over the lazy dog"
            );
            out.extend_from_slice(line.as_bytes());
        }
        out.truncate(len);
        out
    }

    /// Decode with bounded input/output slices, accumulating input only
    /// when the decoder needs more. Returns the decoded bytes and the
    /// decoder state.
    fn stream_decode(
        compressed: &[u8],
        in_chunk: usize,
        out_chunk: usize,
    ) -> (Vec<u8>, RawDeflateDecoder) {
        let mut decoder = RawDeflateDecoder::new();
        let mut output = Vec::new();
        let mut buffer = vec![0u8; out_chunk.max(1)];
        let mut in_pos = 0usize;
        let mut fed_end = 0usize;
        loop {
            if fed_end == in_pos && fed_end < compressed.len() {
                fed_end = (fed_end + in_chunk.max(1)).min(compressed.len());
            }
            let progress = decoder
                .decode(&compressed[in_pos..fed_end], &mut buffer)
                .expect("decode");
            output.extend_from_slice(&buffer[..progress.bytes_written]);
            in_pos += progress.bytes_consumed;
            if progress.finished {
                break;
            }
            if progress.bytes_consumed == 0 && progress.bytes_written == 0 {
                if fed_end < compressed.len() {
                    fed_end = (fed_end + in_chunk.max(1)).min(compressed.len());
                } else {
                    decoder
                        .finish()
                        .expect_err("truncated input must not report finished");
                    break;
                }
            }
        }
        (output, decoder)
    }

    #[test]
    fn resumable_decoder_matches_whole_stream_inflate() {
        let plain = sample_plain(40_000);
        let mut streams = Vec::new();
        for level in [1u8, 6, 9] {
            streams.push(crate::libdeflate::deflate_wire(&plain, level).expect("deflate"));
        }
        streams.push(crate::libdeflate::deflate::deflate_stored(&plain).expect("stored"));
        streams.push(crate::libdeflate::deflate_wire(b"hello", 6).expect("tiny"));
        streams.push(crate::libdeflate::deflate_wire(&[], 6).expect("empty"));

        for compressed in &streams {
            let (reference, consumed) =
                inflate_with_consumed(compressed, plain.len()).expect("whole-stream inflate");
            let expected = reference;
            for &(in_chunk, out_chunk) in
                &[(1usize, 1usize), (7, 3), (4096, 64), (1 << 20, 1 << 20)]
            {
                let (decoded, state) = stream_decode(compressed, in_chunk, out_chunk);
                assert_eq!(
                    decoded, expected,
                    "chunking in={in_chunk} out={out_chunk} changed output"
                );
                assert!(state.is_finished());
                assert_eq!(
                    state.consumed_input_offset() as usize,
                    consumed,
                    "chunking in={in_chunk} out={out_chunk} changed consumed bytes"
                );
            }
        }
    }

    #[test]
    fn resumable_decoder_snapshot_resume_matches_whole_stream() {
        let plain = {
            let mut v = sample_plain(20_000);
            // Seed a long-range repeat so matches cross the window near
            // the snapshot points.
            let head: Vec<u8> = v[..4096].to_vec();
            v.extend_from_slice(&head);
            v
        };
        for compressed in [
            crate::libdeflate::deflate_wire(&plain, 6).expect("deflate"),
            crate::libdeflate::deflate::deflate_stored(&plain).expect("stored"),
        ] {
            let reference = inflate(&compressed, plain.len()).expect("whole-stream inflate");
            let mut decoder = RawDeflateDecoder::new();
            let mut full = Vec::new();
            let mut buffer = vec![0u8; 7];
            let mut snapshots = Vec::new();
            let mut next_capture = 0u64;
            loop {
                let in_pos = decoder.input_offset() as usize;
                let progress = decoder
                    .decode(&compressed[in_pos..], &mut buffer)
                    .expect("decode");
                full.extend_from_slice(&buffer[..progress.bytes_written]);
                if decoder.output_offset() >= next_capture {
                    snapshots.push(decoder.snapshot());
                    next_capture = decoder.output_offset() + 1_000;
                }
                if progress.finished {
                    break;
                }
            }
            assert_eq!(full, reference);
            assert!(snapshots.len() >= 20, "expected many checkpoint points");

            for snapshot in &snapshots {
                let out_off = snapshot.output_offset() as usize;
                assert_eq!(snapshot.input_offset(), {
                    // Resume construction preserves the exact offsets.
                    RawDeflateDecoder::from_snapshot(snapshot).input_offset()
                });
                let history = snapshot.history_window();
                let expected_history = &full[out_off.saturating_sub(DEFLATE_WINDOW_SIZE)..out_off];
                assert_eq!(
                    history, expected_history,
                    "history window mismatch at output {out_off}"
                );
                assert!(snapshot.bit_position() <= snapshot.input_offset() * 8);

                let mut resumed = RawDeflateDecoder::from_snapshot(snapshot);
                let mut suffix = Vec::new();
                let mut out_buf = vec![0u8; 11];
                loop {
                    let in_pos = resumed.input_offset() as usize;
                    let progress = resumed
                        .decode(&compressed[in_pos..], &mut out_buf)
                        .expect("resumed decode");
                    suffix.extend_from_slice(&out_buf[..progress.bytes_written]);
                    if progress.finished {
                        break;
                    }
                    assert!(progress.bytes_consumed > 0 || progress.bytes_written > 0);
                }
                assert!(resumed.is_finished());
                assert_eq!(
                    suffix,
                    &full[out_off..],
                    "resumed suffix mismatch from output {out_off}"
                );
            }
        }
    }

    #[test]
    fn resumable_decoder_reports_truncation_and_corruption() {
        let plain = sample_plain(10_000);
        let compressed = crate::libdeflate::deflate_wire(&plain, 6).expect("deflate");
        let cut = &compressed[..compressed.len() / 2];
        let mut decoder = RawDeflateDecoder::new();
        let mut out = vec![0u8; 1024];
        let mut pos = 0usize;
        loop {
            let progress = decoder.decode(&cut[pos..], &mut out).expect("decode");
            pos += progress.bytes_consumed;
            if progress.finished || (progress.bytes_consumed == 0 && progress.bytes_written == 0) {
                break;
            }
        }
        assert!(!decoder.is_finished());
        assert!(decoder.finish().is_err());

        // BFINAL=1, BTYPE=3 (reserved) in the first three bits.
        let mut corrupt = RawDeflateDecoder::new();
        let err = corrupt.decode(&[0b0000_0111], &mut out).unwrap_err();
        assert!(format!("{err}").contains("BTYPE"));
    }

    /// `copy_match` must reproduce the byte-at-a-time overlap semantics
    /// for every distance/length shape, including the doubling path.
    #[test]
    fn copy_match_matches_bytewise_reference() {
        let mut prefix = Vec::new();
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        for i in 0..400u32 {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            prefix.push((seed >> 56) as u8 ^ (i as u8));
        }
        for &distance in &[1usize, 2, 3, 7, 16, 32, 100, 257, 400] {
            for &length in &[3usize, 4, 15, 16, 17, 63, 64, 65, 130, 258] {
                let mut expected = prefix.clone();
                let start = expected.len() - distance;
                for i in 0..length {
                    let b = expected[start + i];
                    expected.push(b);
                }
                let mut actual = prefix.clone();
                let start = actual.len() - distance;
                copy_match(&mut actual, start, distance, length);
                assert_eq!(actual, expected, "distance={distance} length={length}");
            }
        }
    }

    /// Bulk-refilled bits must not hide buffered whole bytes from
    /// `read_byte` after byte alignment.
    #[test]
    fn read_byte_drains_bulk_refilled_bits() {
        let data = [0xA5u8, 0x3C, 0x7E, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77];
        let mut br = BitReader::new(&data);
        assert_eq!(br.read_bits(3).unwrap(), u32::from(data[0]) & 7);
        br.align_to_byte();
        // The bulk refill loaded all 8 leading bytes into the bit
        // buffer; the next aligned byte is data[1].
        assert_eq!(br.read_byte().unwrap(), data[1]);
        assert_eq!(br.read_byte().unwrap(), data[2]);
        assert_eq!(br.consumed_bytes(), 3);
    }

    /// Minimal LSB-first bit writer used to craft raw DEFLATE streams.
    struct TestBitWriter {
        bytes: Vec<u8>,
        acc: u64,
        nbits: u32,
    }

    impl TestBitWriter {
        fn new() -> Self {
            Self {
                bytes: Vec::new(),
                acc: 0,
                nbits: 0,
            }
        }

        fn write(&mut self, value: u32, count: u32) {
            self.acc |= u64::from(value) << self.nbits;
            self.nbits += count;
            while self.nbits >= 8 {
                self.bytes.push(self.acc as u8);
                self.acc >>= 8;
                self.nbits -= 8;
            }
        }

        fn write_code(&mut self, code: u32, len: u32) {
            let mut reversed = 0u32;
            for i in 0..len {
                reversed |= ((code >> (len - 1 - i)) & 1) << i;
            }
            self.write(reversed, len);
        }

        fn align(&mut self) {
            if self.nbits > 0 {
                self.bytes.push(self.acc as u8);
                self.acc = 0;
                self.nbits = 0;
            }
        }

        fn finish(mut self) -> Vec<u8> {
            self.align();
            self.bytes
        }
    }

    /// A stored block following a fixed-Huffman block must copy the
    /// right bytes even when the bit buffer already holds several
    /// whole bytes of the stored block (bulk refill).
    #[test]
    fn stored_block_after_huffman_block_roundtrips() {
        let payload = b"hello stored";
        let mut w = TestBitWriter::new();
        // Block 1: BFINAL=0, BTYPE=01 (fixed Huffman).
        w.write(0, 1);
        w.write(1, 2);
        // Literal 'A' (65): 8-bit code 0x30 + 65.
        w.write_code(0x30 + 65, 8);
        // End of block (256): 7-bit code 0.
        w.write_code(0, 7);
        // Block 2: BFINAL=1, BTYPE=00 (stored). The header follows
        // immediately in the bit stream; only LEN/NLEN are byte-aligned.
        w.write(1, 1);
        w.write(0, 2);
        w.align();
        let len = payload.len() as u16;
        w.bytes.extend_from_slice(&len.to_le_bytes());
        w.bytes.extend_from_slice(&(!len).to_le_bytes());
        w.bytes.extend_from_slice(payload);
        let stream = w.finish();

        let expected = b"Ahello stored";
        let out = inflate(&stream, expected.len()).expect("decode mixed blocks");
        assert_eq!(out, expected);
        let (out2, consumed) =
            inflate_with_consumed(&stream, expected.len()).expect("decode with consumed");
        assert_eq!(out2, expected);
        assert_eq!(consumed, stream.len());

        // Trailing bytes must not be counted as consumed even though a
        // bulk refill may have loaded them into the bit buffer.
        let mut with_trailer = stream.clone();
        with_trailer.extend_from_slice(b"TRAILING");
        let (out3, consumed3) =
            inflate_with_consumed(&with_trailer, expected.len()).expect("decode with trailer");
        assert_eq!(out3, expected);
        assert_eq!(consumed3, stream.len());
    }

    /// Truncated stored blocks still report the original error rather
    /// than returning phantom zero bytes from the bulk refill.
    #[test]
    fn truncated_stored_block_errors() {
        let mut w = TestBitWriter::new();
        w.write(1, 1); // BFINAL
        w.write(0, 2); // stored
        w.align();
        w.bytes.extend_from_slice(&8u16.to_le_bytes());
        w.bytes.extend_from_slice(&(!8u16).to_le_bytes());
        w.bytes.extend_from_slice(b"abc");
        let stream = w.finish();
        let err = inflate(&stream, 8).unwrap_err();
        assert!(format!("{err}").contains("byte read past end of input"));
    }

    /// A length-258 match at distance 1 must repeat one literal 258
    /// times through the overlapping doubling copy path.
    #[test]
    fn overlapping_match_run_decodes() {
        let mut w = TestBitWriter::new();
        w.write(1, 1); // BFINAL=1
        w.write(1, 2); // BTYPE=01 fixed Huffman
        w.write_code(0x30 + 65, 8); // literal 'A'
        w.write_code(0xC0 + (285 - 280), 8); // length symbol 285 = 258 bytes
        w.write_code(0, 5); // distance symbol 0 = distance 1
        w.write_code(0, 7); // end of block (256)
        let stream = w.finish();
        let out = inflate(&stream, 259).expect("decode run-length match");
        assert_eq!(out, vec![b'A'; 259]);
    }
}
