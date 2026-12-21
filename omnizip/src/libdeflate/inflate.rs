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
    let mut reader = BitReader::new(input);
    // Safety cap: a valid stream cannot expand beyond 1032× its input
    // (1-bit length code + 1-bit distance code buys at most 258 output
    // bytes; stored blocks are 1:1). The slack covers alignment
    // rounding. Unlike a caller-supplied bound this one cannot be
    // scaled by a lying archive header.
    let max_out = input.len().saturating_mul(1032).saturating_add(4096);
    let mut out = Vec::with_capacity(expected_len.min(max_out));

    loop {
        let bfinal = reader.read_bits(1)?;
        let btype = reader.read_bits(2)?;
        match btype {
            0 => inflate_stored(&mut reader, &mut out)?,
            1 => {
                let lit = fixed_lit_table();
                let dist = fixed_dist_table();
                inflate_block(&mut reader, &mut out, lit, dist, max_out)?;
            }
            2 => {
                let (lit, dist) = read_dynamic_tables(&mut reader)?;
                inflate_block(&mut reader, &mut out, &lit, &dist, max_out)?;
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

    #[inline]
    fn refill(&mut self, n: u32) -> Result<(), Error> {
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

    fn read_bits(&mut self, n: u32) -> Result<u32, Error> {
        if n == 0 {
            return Ok(0);
        }
        self.refill(n)?;
        if n > self.available_real() {
            return Err(corrupt("DEFLATE: unexpected end of input"));
        }
        let mask = (1u64 << n) - 1;
        let value = (self.bits & mask) as u32;
        self.bits >>= n;
        self.nbits -= n;
        Ok(value)
    }

    #[inline]
    fn peek_bits(&mut self, n: u32) -> Result<u32, Error> {
        if n == 0 {
            return Ok(0);
        }
        self.refill(n)?;
        let mask = (1u64 << n) - 1;
        Ok((self.bits & mask) as u32)
    }

    #[inline]
    fn consume(&mut self, n: u32) {
        self.bits >>= n;
        self.nbits -= n;
    }

    fn align_to_byte(&mut self) {
        let drop = self.nbits & 7;
        self.bits >>= drop;
        self.nbits -= drop;
    }

    fn read_byte(&mut self) -> Result<u8, Error> {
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

fn inflate_stored(reader: &mut BitReader<'_>, out: &mut Vec<u8>) -> Result<(), Error> {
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
) -> Result<(), Error> {
    loop {
        if out.len() > max_out {
            return Err(corrupt(format!(
                "DEFLATE: output exceeds safety cap ({max_out} bytes) — likely corrupt stream"
            )));
        }
        let sym = u32::from(lit_table.decode(reader)?);
        match sym {
            0..=255 => out.push(sym as u8),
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
                for i in 0..length as usize {
                    let b = out[start + i];
                    out.push(b);
                }
            }
            _ => return Err(corrupt(format!("DEFLATE: invalid symbol {sym} (>285)"))),
        }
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
        })
    }

    /// Decode one symbol from the bit reader.
    #[inline]
    pub(crate) fn decode(&self, reader: &mut BitReader<'_>) -> Result<u16, Error> {
        let peek = reader.peek_bits(self.max_bits)?;
        let (sym, len) = self.table[peek as usize];
        if len == 0 {
            return Err(corrupt(format!(
                "DEFLATE: Huffman lookup miss (peek={peek:#012b})"
            )));
        }
        if u32::from(len) > reader.available_real() {
            return Err(corrupt(
                "DEFLATE: unexpected end of input (truncated Huffman code)",
            ));
        }
        reader.consume(u32::from(len));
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

fn read_dynamic_tables(reader: &mut BitReader<'_>) -> Result<(HuffmanTable, HuffmanTable), Error> {
    let hlit = reader.read_bits(5)? + 257;
    let hdist = reader.read_bits(5)? + 1;
    let hclen = reader.read_bits(4)? + 4;

    const CL_ORDER: [usize; 19] = [
        16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
    ];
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
                for _ in 0..repeat {
                    lengths.push(0u8);
                }
            }
            18 => {
                let repeat = 11 + reader.read_bits(7)?;
                for _ in 0..repeat {
                    lengths.push(0u8);
                }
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
}
