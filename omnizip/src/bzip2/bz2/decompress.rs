//! `.bz2` wire-format decoder — the read side of [`super::compress`].
//!
//! Parses the real bzip2 bitstream (stream header, block headers,
//! symbol maps, MTF-coded selectors, delta-coded Huffman tables,
//! RUNA/RUNB zero runs) and drives the same inverse pipeline the
//! internal codec uses: RLE2^-1, seed-aware MTF^-1, BWT^-1, RLE1^-1,
//! verifying every block CRC and the combined stream CRC.
#![forbid(unsafe_code)]

use super::crc32::crc32;
use super::BLOCK_MAGIC;
use super::EOS_MAGIC;
use crate::bzip2::bwt::bwt_decode;
use crate::bzip2::rle::rle_decode_with_limit;
use crate::codecs::{CodecId, OmnizipError};

const GROUP_SIZE: usize = 50;
const MAX_GROUPS: usize = 6;
const RUNA: u16 = 0;
const RUNB: u16 = 1;

fn err(reason: impl Into<String>) -> OmnizipError {
    OmnizipError::DecodeFailed {
        codec: CodecId::BZIP2,
        reason: reason.into(),
    }
}

/// Largest BWT block the bzip2 format permits (level 9 =
/// `blockSize100k = 900000` bytes). Caps the symbol/MTF buffers so a
/// malformed stream that never emits EOB cannot grow them without
/// bound when decoded from an unbounded `Read` source.
const MAX_BLOCK_BYTES: usize = 900_000;

/// MSB-first bit input shared by the slice decoder ([`BitReader`]) and
/// the incremental stream decoder (`Bz2Reader`'s pull-based reader in
/// [`crate::bzip2::streaming`]).
pub(crate) trait BitInput {
    /// Peek up to `n` bits (n ≤ 56), or `None` if fewer remain.
    fn try_peek_bits(&mut self, n: u32) -> Option<u32>;

    /// Consume `n` bits previously returned by
    /// [`Self::try_peek_bits`] / [`Self::peek_bits`].
    fn drop_bits(&mut self, n: u32);

    /// Peek `n` bits, erroring at end of input.
    fn peek_bits(&mut self, n: u32) -> Result<u32, OmnizipError> {
        self.try_peek_bits(n)
            .ok_or_else(|| err("unexpected end of bitstream"))
    }

    #[inline]
    fn read_bit(&mut self) -> Result<bool, OmnizipError> {
        let v = self.peek_bits(1)?;
        self.drop_bits(1);
        Ok(v != 0)
    }

    #[inline]
    fn read_bits(&mut self, n: u32) -> Result<u32, OmnizipError> {
        let v = self.peek_bits(n)?;
        self.drop_bits(n);
        Ok(v)
    }

    fn read48(&mut self) -> Result<u64, OmnizipError> {
        Ok(u64::from(self.read_bits(24)?) << 24 | u64::from(self.read_bits(24)?))
    }
}

/// MSB-first bit reader with a 64-bit refill buffer.
struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    bits: u64,
    nbits: u32,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            bits: 0,
            nbits: 0,
        }
    }

    /// Top up the buffer to at least 57 bits (or to end of input).
    #[inline]
    fn fill(&mut self) {
        while self.nbits <= 56 && self.pos < self.data.len() {
            self.bits = (self.bits << 8) | u64::from(self.data[self.pos]);
            self.pos += 1;
            self.nbits += 8;
        }
    }

    /// Peek the next `n` bits, or `None` if the input is shorter than `n`
    /// bits. `n` must be <= 56.
    #[inline]
    fn try_peek_bits(&mut self, n: u32) -> Option<u32> {
        if n == 0 {
            return Some(0);
        }
        if self.nbits < n {
            self.fill();
            if self.nbits < n {
                return None;
            }
        }
        Some(((self.bits >> (self.nbits - n)) & ((1u64 << n) - 1)) as u32)
    }

    /// Peek the next `n` bits without consuming them (`n <= 56`).
    #[inline]
    fn peek_bits(&mut self, n: u32) -> Result<u32, OmnizipError> {
        self.try_peek_bits(n)
            .ok_or_else(|| err("unexpected end of bitstream"))
    }

    /// Consume `n` bits previously returned by [`Self::peek_bits`] or
    /// [`Self::read_bits`].
    #[inline]
    fn drop_bits(&mut self, n: u32) {
        self.nbits -= n;
    }

    #[inline]
    fn read_bit(&mut self) -> Result<bool, OmnizipError> {
        Ok(self.read_bits(1)? != 0)
    }

    #[inline]
    fn read_bits(&mut self, n: u32) -> Result<u32, OmnizipError> {
        let v = self.peek_bits(n)?;
        self.nbits -= n;
        Ok(v)
    }

    fn read48(&mut self) -> Result<u64, OmnizipError> {
        Ok(u64::from(self.read_bits(24)?) << 24 | u64::from(self.read_bits(24)?))
    }

    /// Bytes covered by the bits consumed so far, rounded up to a byte.
    ///
    /// This is the offset of the next member in a concatenated stream:
    /// the bits left in the final byte are member padding. It differs
    /// from `pos`, which may have read ahead into the next member.
    fn consumed(&self) -> usize {
        (self.pos * 8 - self.nbits as usize).div_ceil(8)
    }
}

impl BitInput for BitReader<'_> {
    fn try_peek_bits(&mut self, n: u32) -> Option<u32> {
        BitReader::try_peek_bits(self, n)
    }

    fn drop_bits(&mut self, n: u32) {
        BitReader::drop_bits(self, n);
    }
}

/// Width of the direct-mapped Huffman lookup table (bits).
const HUFF_FAST_BITS: u32 = 10;
/// Longest legal bzip2 Huffman code length (the header decoder caps at
/// 24; the format's canonical maximum is 23).
const HUFF_MAX_LEN: usize = 24;
/// Sentinel/layout of a fast-table entry: `(len << 9) | symbol`.
/// Zero means "code longer than `HUFF_FAST_BITS` — use the slow path".
/// Symbols are at most `n_in_use + 2 <= 258`, which fits in 9 bits.
const HUFF_SYM_BITS: u32 = 9;

/// One decoded Huffman table.
///
/// Built from the per-symbol code lengths into canonical code arrays: a
/// direct-mapped `HUFF_FAST_BITS`-bit prefix table resolves all short
/// codes in one lookup, and longer codes fall back to canonical
/// range-walking (`count` / `first_code` / `first_symbol`).
struct HufTable {
    fast: Vec<u16>,
    count: [u32; HUFF_MAX_LEN + 1],
    first_code: [u64; HUFF_MAX_LEN + 1],
    first_symbol: [u32; HUFF_MAX_LEN + 1],
    symbols: Vec<u16>,
}

impl HufTable {
    /// Build a decoding table from per-symbol code lengths (0 = unused).
    fn new(lengths: &[u8]) -> Result<Self, OmnizipError> {
        let max_len = usize::from(lengths.iter().copied().max().unwrap_or(0));
        if max_len == 0 || max_len > HUFF_MAX_LEN {
            return Err(err("huffman code length out of range"));
        }
        let mut count = [0u32; HUFF_MAX_LEN + 1];
        for &l in lengths {
            if usize::from(l) > HUFF_MAX_LEN {
                return Err(err("huffman code length out of range"));
            }
            if l > 0 {
                count[usize::from(l)] += 1;
            }
        }
        let mut first_code = [0u64; HUFF_MAX_LEN + 1];
        let mut first_symbol = [0u32; HUFF_MAX_LEN + 1];
        let mut code = 0u64;
        let mut sym_idx = 0u32;
        for l in 1..=max_len {
            first_code[l] = code;
            first_symbol[l] = sym_idx;
            sym_idx += count[l];
            code = (code + u64::from(count[l])) << 1;
        }
        debug_assert_eq!(sym_idx as usize, lengths.iter().filter(|&&l| l > 0).count());

        // Symbols ordered by (length, symbol index) — the order canonical
        // codes are assigned in.
        let mut symbols = vec![0u16; sym_idx as usize];
        let mut next = first_symbol;
        for (sym, &l) in lengths.iter().enumerate() {
            if l > 0 {
                let li = usize::from(l);
                symbols[next[li] as usize] = sym as u16;
                next[li] += 1;
            }
        }

        // Direct-mapped fast table. Codes that fall outside the `l`-bit
        // range (only possible with oversubscribed lengths) can never
        // match a code of length `l`; leave them out (slow path rejects
        // them exactly as the old linear scan did).
        let mut fast = vec![0u16; 1usize << HUFF_FAST_BITS];
        for l in 1..=max_len.min(HUFF_FAST_BITS as usize) {
            let span = 1usize << (HUFF_FAST_BITS as usize - l);
            for k in 0..count[l] {
                let sym = symbols[(first_symbol[l] + k) as usize];
                let code_l = first_code[l] + u64::from(k);
                let Some(idx) = usize::try_from(code_l << (HUFF_FAST_BITS as usize - l)).ok()
                else {
                    continue;
                };
                if idx + span > fast.len() {
                    continue;
                }
                let entry = ((l as u16) << HUFF_SYM_BITS) | sym;
                for slot in &mut fast[idx..idx + span] {
                    *slot = entry;
                }
            }
        }

        Ok(Self {
            fast,
            count,
            first_code,
            first_symbol,
            symbols,
        })
    }

    #[inline]
    fn decode_symbol<B: BitInput>(&self, r: &mut B) -> Result<u16, OmnizipError> {
        if let Some(bits) = r.try_peek_bits(HUFF_FAST_BITS) {
            let entry = self.fast[bits as usize];
            if entry != 0 {
                r.drop_bits(u32::from(entry >> HUFF_SYM_BITS));
                return Ok(entry & ((1 << HUFF_SYM_BITS) - 1));
            }
        }
        // Slow path: codes longer than HUFF_FAST_BITS (or a short tail
        // with fewer than HUFF_FAST_BITS bits left). Walk canonical
        // code ranges one bit at a time.
        let mut code = 0u64;
        for len in 1..=HUFF_MAX_LEN {
            code = (code << 1) | u64::from(r.read_bit()?);
            let count = u64::from(self.count[len]);
            if count != 0 {
                let first = self.first_code[len];
                if code >= first && code < first + count {
                    let idx = self.first_symbol[len] + (code - first) as u32;
                    return Ok(self.symbols[idx as usize]);
                }
            }
        }
        Err(err("huffman code longer than 24 bits"))
    }
}

/// Decompress a complete `.bz2` stream (single member; multi-stream
/// files are the caller's concatenation loop — see
/// [`decompress_multi_stream`]). Verifies block CRCs and the combined
/// stream CRC.
///
/// # Errors
///
/// [`OmnizipError::DecodeFailed`] on any malformed structure or CRC
/// mismatch.
pub fn decompress_framed(input: &[u8]) -> Result<Vec<u8>, OmnizipError> {
    decompress_one_stream(input).map(|(out, _)| out)
}

/// Like [`decompress_framed`] but also reports how many input bytes the
/// stream consumed (a following concatenated member starts there).
///
/// # Errors
///
/// [`OmnizipError::DecodeFailed`] on any malformed structure or CRC
/// mismatch.
pub fn decompress_one_stream(input: &[u8]) -> Result<(Vec<u8>, usize), OmnizipError> {
    decompress_one_stream_with_limit(input, usize::MAX)
}

/// Like [`decompress_one_stream`] but refuses to produce more than
/// `max_output` bytes: each decoded block is checked against the cap
/// before it is appended, so a decompression bomb fails without
/// growing the output past the limit (one block, at most 900 KiB, may
/// have been decoded internally before the check).
///
/// # Errors
///
/// [`OmnizipError::DecodeFailed`] on any malformed structure, CRC
/// mismatch, or output over `max_output`.
pub fn decompress_one_stream_with_limit(
    input: &[u8],
    max_output: usize,
) -> Result<(Vec<u8>, usize), OmnizipError> {
    // Stream header: "BZh" + level digit (exactly 32 bits, so the
    // body is byte-aligned at offset 4).
    if input.len() < 4 || &input[..3] != b"BZh" || !input[3].is_ascii_digit() {
        return Err(err("not a bzip2 stream (bad header)"));
    }
    let mut r = BitReader::new(&input[4..]);

    let mut out = Vec::new();
    let mut combined: u32 = 0;
    loop {
        let magic = r.read48()?;
        if magic == EOS_MAGIC {
            let stored = r.read_bits(32)?;
            if stored != combined {
                return Err(err(format!(
                    "combined CRC mismatch: stored {stored:08X}, computed {combined:08X}"
                )));
            }
            // Members are byte-aligned: the final byte's unread bits are
            // member padding, so the next member starts at the byte after
            // the last consumed bit — NOT at `r.pos`, which may have read
            // ahead into the next member.
            let consumed = 4 + r.consumed();
            return Ok((out, consumed));
        }
        if magic != BLOCK_MAGIC {
            return Err(err(format!("bad block magic {magic:012X}")));
        }

        let (data, block_crc) =
            decode_block_after_magic_with_limit(&mut r, max_output.saturating_sub(out.len()))?;
        combined = combined.rotate_left(1) ^ block_crc;
        if out.len().saturating_add(data.len()) > max_output {
            return Err(err(format!(
                "bzip2: output exceeds the {max_output}-byte limit"
            )));
        }
        out.extend_from_slice(&data);
    }
}

/// Decode one bzip2 block body (everything after the 48-bit block
/// magic) from `r`, through the inverse pipeline (`RLE2^-1` →
/// `MTF^-1` → `BWT^-1` → `RLE1^-1`) and block-CRC verification.
/// Returns the decoded block plaintext and its stored block CRC.
///
/// Shared by the slice decoder above and the incremental
/// [`Bz2Reader`](crate::bzip2::streaming::Bz2Reader).
pub(crate) fn decode_block_after_magic<B: BitInput>(
    r: &mut B,
) -> Result<(Vec<u8>, u32), OmnizipError> {
    decode_block_after_magic_with_limit(r, usize::MAX)
}

/// Like [`decode_block_after_magic`] but bounds the RLE1 output to
/// `max_output` bytes (checked before each expansion), so a
/// decompression bomb stops at the caller's ceiling.
pub(crate) fn decode_block_after_magic_with_limit<B: BitInput>(
    r: &mut B,
    max_output: usize,
) -> Result<(Vec<u8>, u32), OmnizipError> {
    let block_crc = r.read_bits(32)?;
    let randomised = r.read_bit()?;
    if randomised {
        return Err(err("randomised blocks are not supported"));
    }
    let orig_ptr = r.read_bits(24)? as usize;

    // Symbol map: 16 group-usage bits, then a 16-bit byte map per
    // used group. The active-byte sequence is byte order.
    let groups = r.read_bits(16)?;
    if groups == 0 {
        return Err(err("empty symbol map"));
    }
    let mut sequence: Vec<u8> = Vec::with_capacity(256);
    for g in 0..16 {
        if groups & (1 << (15 - g)) != 0 {
            let map = r.read_bits(16)?;
            for b in 0..16 {
                if map & (1 << (15 - b)) != 0 {
                    sequence.push((g * 16 + b) as u8);
                }
            }
        }
    }
    let n_in_use = sequence.len();

    // Huffman table group count + selector count.
    let n_groups = r.read_bits(3)? as usize;
    if !(2..=MAX_GROUPS).contains(&n_groups) {
        return Err(err(format!("invalid nGroups {n_groups}")));
    }
    let n_selectors = r.read_bits(15)? as usize;
    if n_selectors == 0 {
        return Err(err("zero selectors"));
    }

    // Selectors: unary MTF values, then MTF-decoded to table ids.
    let mut selector_mtf = Vec::with_capacity(n_selectors);
    for _ in 0..n_selectors {
        let mut j = 0u8;
        while r.read_bit()? {
            j += 1;
            if usize::from(j) > MAX_GROUPS {
                return Err(err("selector unary run too long"));
            }
        }
        selector_mtf.push(j);
    }
    let mut order: Vec<u8> = (0..n_groups as u8).collect();
    let mut selectors = Vec::with_capacity(n_selectors);
    for &j in &selector_mtf {
        let idx = usize::from(j);
        if idx >= order.len() {
            return Err(err("selector MTF index out of range"));
        }
        let table = order.remove(idx);
        order.insert(0, table);
        selectors.push(table);
    }

    // Huffman tables: 5-bit start length, then per symbol '10'
    // (+1) / '11' (-1) until '0'.
    let alphabet = n_in_use + 2;
    let mut tables = Vec::with_capacity(n_groups);
    for _ in 0..n_groups {
        let mut lengths = vec![0u8; alphabet];
        let mut cur = r.read_bits(5)? as i32;
        if !(1..=24).contains(&cur) {
            return Err(err("huffman start length out of range"));
        }
        for slot in lengths.iter_mut() {
            loop {
                if !(1..=24).contains(&cur) {
                    return Err(err("huffman length out of range"));
                }
                if !r.read_bit()? {
                    break;
                }
                cur += if r.read_bit()? { -1 } else { 1 };
            }
            *slot = cur as u8;
        }
        // Canonical codes + fast lookup table for this table.
        tables.push(HufTable::new(&lengths)?);
    }

    // Decode the symbol stream group by group until EOB. A valid block
    // holds at most `MAX_BLOCK_BYTES` BWT bytes, so the symbol count is
    // bounded too; reject an unterminated stream before it grows without
    // bound.
    let eob = n_in_use as u16 + 1;
    let mut symbols: Vec<u16> = Vec::new();
    'blocks: for &sel in &selectors {
        let table = &tables[usize::from(sel)];
        for _ in 0..GROUP_SIZE {
            if symbols.len() >= MAX_BLOCK_BYTES {
                return Err(err(format!(
                    "bzip2: block symbol stream exceeds the {MAX_BLOCK_BYTES}-byte block limit"
                )));
            }
            let sym = table.decode_symbol(r)?;
            if sym == eob {
                break 'blocks;
            }
            symbols.push(sym);
        }
    }

    // Inverse pipeline: RLE2 -> seeded MTF -> BWT -> RLE1.
    let mtf = symbols_to_mtf_with_limit(&symbols, n_in_use, MAX_BLOCK_BYTES)?;
    let bwt = mtf_decode_seeded(&mtf, &sequence);
    let block = bwt_decode(&bwt, orig_ptr as u32).map_err(|e| err(format!("bwt: {e}")))?;
    let data = rle_decode_with_limit(&block, max_output).map_err(|e| err(format!("rle1: {e}")))?;
    if crc32(&data) != block_crc {
        return Err(err(format!(
            "block CRC mismatch: stored {block_crc:08X}, computed {:08X}",
            crc32(&data)
        )));
    }
    Ok((data, block_crc))
}

/// Decode every `.bz2` member of a concatenated multi-stream file
/// (the `bzip2 -d` semantics the streaming encoder's output relies
/// on), concatenating the plaintexts. Trailing bytes that do not
/// start a new member are an error.
///
/// # Errors
///
/// [`OmnizipError::DecodeFailed`] on any malformed structure or CRC
/// mismatch, or on trailing garbage.
pub fn decompress_multi_stream(input: &[u8]) -> Result<Vec<u8>, OmnizipError> {
    decompress_multi_stream_with_limit(input, usize::MAX)
}

/// Like [`decompress_multi_stream`] but refuses to produce more than
/// `max_output` bytes across all members.
///
/// # Errors
///
/// [`OmnizipError::DecodeFailed`] on any malformed structure, CRC
/// mismatch, trailing garbage, or when the combined output would exceed
/// `max_output`.
pub fn decompress_multi_stream_with_limit(
    input: &[u8],
    max_output: usize,
) -> Result<Vec<u8>, OmnizipError> {
    let mut out = Vec::new();
    let mut rest = input;
    while !rest.is_empty() {
        let remaining = max_output.saturating_sub(out.len());
        let (part, consumed) = decompress_one_stream_with_limit(rest, remaining)?;
        if consumed == 0 || consumed > rest.len() {
            return Err(err("bzip2: multi-stream decoder made no progress"));
        }
        if out.len().saturating_add(part.len()) > max_output {
            return Err(err(format!(
                "bzip2: output exceeds the {max_output}-byte limit"
            )));
        }
        out.extend_from_slice(&part);
        rest = &rest[consumed..];
    }
    Ok(out)
}

/// Malformed RUNA/RUNB chain (run length overflowed any legal block).
fn corrupt_run() -> OmnizipError {
    err("run-length symbol chain exceeds block budget")
}

/// RUNA/RUNB + symbol stream → MTF values (RLE2 inverse).
#[cfg_attr(not(test), allow(dead_code))]
fn symbols_to_mtf(symbols: &[u16], n_in_use: usize) -> Result<Vec<u8>, OmnizipError> {
    symbols_to_mtf_with_limit(symbols, n_in_use, usize::MAX)
}

/// [`symbols_to_mtf`] with an output cap: a malformed RUNA/RUNB run
/// can expand to `1 << 24` zeros, so a stream decoding from an
/// unbounded source must bound the MTF block size (valid bzip2 blocks
/// hold at most [`MAX_BLOCK_BYTES`]).
fn symbols_to_mtf_with_limit(
    symbols: &[u16],
    n_in_use: usize,
    max_mtf: usize,
) -> Result<Vec<u8>, OmnizipError> {
    let eob = n_in_use as u16 + 1;
    let mut mtf: Vec<u8> = Vec::with_capacity(n_in_use * 2 + 8);
    let mut i = 0usize;
    while i < symbols.len() {
        let sym = symbols[i];
        if sym == RUNA || sym == RUNB {
            let mut run: u64 = 0;
            let mut bit: u64 = 1;
            while i < symbols.len() && (symbols[i] == RUNA || symbols[i] == RUNB) {
                if symbols[i] == RUNB {
                    run = run.checked_add(bit << 1).ok_or(corrupt_run())?;
                } else {
                    run = run.checked_add(bit).ok_or(corrupt_run())?;
                }
                // A legal run never exceeds the 9 * 100k block budget;
                // longer RUNA/RUNB chains come from corrupted tables.
                if bit >= 1 << 40 {
                    return Err(corrupt_run());
                }
                bit <<= 1;
                i += 1;
            }
            if mtf.len().saturating_add(run.min(1 << 24) as usize) > max_mtf {
                return Err(err(format!(
                    "bzip2: block MTF output exceeds the {max_mtf}-byte block limit"
                )));
            }
            for _ in 0..run.min(1 << 24) {
                mtf.push(0);
            }
        } else if sym == eob {
            break;
        } else {
            if mtf.len() >= max_mtf {
                return Err(err(format!(
                    "bzip2: block MTF output exceeds the {max_mtf}-byte block limit"
                )));
            }
            mtf.push((sym - 1) as u8);
            i += 1;
        }
    }
    Ok(mtf)
}

/// Seed-aware MTF inverse: the MTF list starts as `sequence` (the
/// active bytes in byte order), not the full 0..255 alphabet.
fn mtf_decode_seeded(data: &[u8], sequence: &[u8]) -> Vec<u8> {
    let n = sequence.len().min(256);
    let mut list = [0u8; 256];
    list[..n].copy_from_slice(&sequence[..n]);
    let mut out = Vec::with_capacity(data.len());
    for &v in data {
        let idx = usize::from(v);
        if idx < n {
            let b = list[idx];
            if idx != 0 {
                // Single shift instead of Vec::remove + insert (two memmoves).
                list.copy_within(0..idx, 1);
                list[0] = b;
            }
            out.push(b);
        } else {
            out.push(0);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bzip2::bz2::compress;

    /// Pack `(value, bit_length)` codes MSB-first into bytes.
    fn pack(codes: &[(u32, u32)]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut acc: u64 = 0;
        let mut nbits: u32 = 0;
        for &(value, len) in codes {
            acc = (acc << len) | u64::from(value);
            nbits += len;
            while nbits >= 8 {
                nbits -= 8;
                out.push((acc >> nbits) as u8);
            }
        }
        if nbits > 0 {
            out.push(((acc << (8 - nbits)) & 0xFF) as u8);
        }
        out
    }

    #[test]
    fn round_trips_wire_format() {
        let data = b"hello hello hello bzip2 wire format round trip".repeat(30);
        let bz = compress(&data, 9).unwrap();
        assert!(bz.starts_with(b"BZh9"));
        let back = decompress_framed(&bz).unwrap();
        assert_eq!(back, data);
    }

    #[test]
    fn huffman_fast_and_long_codes_decode() {
        // Symbols 0/1/2 at lengths 1/2/3 (fast table), symbols 3..=6 at
        // length 12 (slow canonical path): codes are 0, 2, 6 and
        // 3584..=3587 respectively.
        let mut lengths = vec![12u8; 7];
        lengths[0] = 1;
        lengths[1] = 2;
        lengths[2] = 3;
        let table = HufTable::new(&lengths).unwrap();
        let bytes = pack(&[(0, 1), (2, 2), (6, 3), (3584, 12), (3585, 12)]);
        let mut r = BitReader::new(&bytes);
        let mut got = Vec::new();
        for _ in 0..5 {
            got.push(table.decode_symbol(&mut r).unwrap());
        }
        assert_eq!(got, vec![0, 1, 2, 3, 4]);
    }

    #[test]
    fn huffman_oversubscribed_lengths_do_not_panic() {
        // An invalid table whose 1-bit codes exceed the 1-bit capacity:
        // building and decoding reachable symbols must not panic.
        let table = HufTable::new(&[1, 1, 1]).unwrap();
        let bytes = pack(&[(0, 1)]);
        let mut r = BitReader::new(&bytes);
        assert_eq!(table.decode_symbol(&mut r).unwrap(), 0);
    }

    #[test]
    fn bit_reader_rejects_truncated_input() {
        assert!(BitReader::new(&[]).peek_bits(1).is_err());
        let mut r = BitReader::new(&[0xFF]);
        assert!(r.read_bits(9).is_err());
    }

    #[test]
    fn bit_reader_reads_across_byte_boundaries() {
        let data = [0b1010_0101u8, 0b1100_0011, 0b0000_1111];
        let mut r = BitReader::new(&data);
        assert_eq!(r.read_bits(3).unwrap(), 0b101);
        assert_eq!(r.read_bits(7).unwrap(), 0b0010_111);
        assert_eq!(r.read_bits(14).unwrap(), 0b0011_0000_1111);
        assert_eq!(r.consumed(), 3);
    }
}

#[cfg(test)]
mod stage_tests {
    use super::*;
    use crate::bzip2::bwt::bwt_encode;
    use crate::bzip2::bz2::mtf::{build_seed, mtf_encode_with_seed};
    use crate::bzip2::bz2::rle2;
    use crate::bzip2::rle::rle_encode;

    #[test]
    fn inverse_pipeline_round_trips() {
        for input in [
            b"abcabcabc".as_slice(),
            b"aaaaaaaabbbbbb".as_slice(),
            (0..200u32)
                .map(|i| (i % 251) as u8)
                .collect::<Vec<_>>()
                .as_slice(),
        ] {
            let rle1 = rle_encode(input);
            let (bwt, pi) = bwt_encode(&rle1);
            let seed = build_seed(&bwt);
            let mtf = mtf_encode_with_seed(&bwt, &seed);
            let symbols = rle2::mtf_to_symbols(&mtf, seed.len());

            // reader inverse
            let n_in_use = seed.len();
            let back_mtf = super::symbols_to_mtf(&symbols[..symbols.len() - 1], n_in_use).unwrap();
            assert_eq!(back_mtf, mtf, "mtf mismatch");
            let back_bwt = super::mtf_decode_seeded(&back_mtf, &seed);
            assert_eq!(back_bwt, bwt, "bwt mismatch");
            let back_rle1 = bwt_decode(&back_bwt, pi).unwrap();
            assert_eq!(&back_rle1, &rle1, "bwt inverse mismatch");
            let back = rle_decode_with_limit(&back_rle1, usize::MAX).unwrap();
            assert_eq!(&back, input, "rle1 inverse mismatch");
        }
    }
}
