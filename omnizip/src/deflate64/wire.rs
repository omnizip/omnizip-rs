//! PKWARE Deflate64 (ZIP method 9) wire-format decoder.
//!
//! Implements real RFC-1951 block structure — BFINAL/BTYPE dispatch,
//! stored / fixed / dynamic blocks with HCLEN code-length coding —
//! with the Deflate64 extensions, using the exact tables from 7-Zip's
//! `DeflateConst.h` (the reference implementation our oracle `7zz`
//! runs): the 32-entry distance alphabet (codes 30/31 carry 14 extra
//! bits, covering the full 64 KiB window) and length code 285 with
//! 16 extra bits (base 3, lengths up to 65 538).
//!
//! The legacy Ruby-invented container (see `container.rs`) is kept
//! only for streams this codec itself produced before the wire layer
//! existed; `decompress` tries the strict container parse first and
//! falls through to this module.

#![forbid(unsafe_code)]

/// Length-code bases: `length = LEN_START[code - 257] + 3 + extra`.
/// Index 28 (wire code 285) is the Deflate64 extension — 16 extra
/// bits, base 0 (lengths 3..=65 538, 7-Zip's kLenStart64).
const LEN_START: [u32; 29] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 10, 12, 14, 16, 20, 24, 28, 32, 40, 48, 56, 64, 80, 96, 112, 128,
    160, 192, 224, 0,
];
const LEN_BITS: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 16,
];

/// Distance-code bases, 0-BASED (`wire distance = base + extra + 1`).
/// Codes 29/30/31 are the Deflate64 extension (14 extra bits each).
const DIST_START: [u32; 32] = [
    0, 1, 2, 3, 4, 6, 8, 12, 16, 24, 32, 48, 64, 96, 128, 192, 256, 384, 512, 768, 1024, 1536,
    2048, 3072, 4096, 6144, 8192, 12288, 16384, 24576, 32768, 49152,
];
const DIST_BITS: [u8; 32] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13, 14, 14,
];

const CODE_LENGTH_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

/// One canonical Huffman decoder built from code lengths (RFC 1951).
struct Huffman {
    /// For each code length, the first code value and the symbol range.
    counts: [u16; 16],
    symbols: Vec<u16>,
}

impl Huffman {
    fn new(lengths: &[u8]) -> Result<Self, String> {
        let mut counts = [0u16; 16];
        for &l in lengths {
            counts[usize::from(l)] += 1;
        }
        counts[0] = 0;
        // No strict Kraft rejection: 7-Zip's writer assigns dummy
        // lengths to unused code-length symbols (verified against its
        // own output — a table with two 1-bit codes plus deeper
        // padding), and its decoder builds them with full=false. The
        // canonical walk below never reaches unreachable codes; a
        // genuinely broken stream fails the 15-bit runaway instead.
        let mut offsets = [0u16; 16];
        for l in 1..16 {
            offsets[l] = offsets[l - 1] + counts[l - 1];
        }
        let mut symbols = vec![0u16; lengths.len()];
        for (sym, &l) in lengths.iter().enumerate() {
            if l != 0 {
                symbols[usize::from(offsets[usize::from(l)])] = sym as u16;
                offsets[usize::from(l)] += 1;
            }
        }
        Ok(Self { counts, symbols })
    }

    /// Decode one symbol. Huffman codes arrive MSB-first.
    fn decode(&self, br: &mut BitReader) -> Result<u16, String> {
        let mut code: i32 = 0;
        let mut first: i32 = 0;
        let mut index: i32 = 0;
        for len in 1..16 {
            code |= i32::from(br.bit()?);
            let count = i32::from(self.counts[len]);
            if code - count < first {
                return Ok(self.symbols[(index + (code - first)) as usize]);
            }
            index += count;
            first += count;
            first <<= 1;
            code <<= 1;
        }
        Err("invalid Huffman code (ran past 15 bits)".into())
    }
}

/// RFC 1951 bit reader: bits are packed LSB-first within bytes;
/// non-Huffman fields (headers, extra bits) also read LSB-first.
struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> BitReader<'a> {
    fn bit(&mut self) -> Result<u8, String> {
        if self.pos >= self.data.len() * 8 {
            return Err("truncated Deflate64 stream".into());
        }
        let v = (self.data[self.pos >> 3] >> (self.pos & 7)) & 1;
        self.pos += 1;
        Ok(v)
    }
    fn bits(&mut self, n: u8) -> Result<u32, String> {
        let mut v = 0u32;
        for i in 0..u32::from(n) {
            v |= u32::from(self.bit()?) << i;
        }
        Ok(v)
    }
    fn byte_align(&mut self) {
        self.pos = self.pos.div_ceil(8) * 8;
    }
    fn at_end(&self) -> bool {
        self.pos >= self.data.len() * 8
    }
}

/// Inflate a Deflate64 stream (the `expected` length is advisory; the
/// stream terminates on BFINAL).
///
/// # Errors
///
/// Returns a descriptive string on any structural violation.
pub fn inflate64(input: &[u8]) -> Result<Vec<u8>, String> {
    inflate64_with_limit(input, usize::MAX)
}

/// Like [`inflate64`] but refuses to produce more than `max_output`
/// bytes: stored blocks, literals and matches are checked before they
/// grow the output, so a decompression bomb fails before allocating
/// past the limit.
///
/// # Errors
///
/// Returns a descriptive string on any structural violation or when
/// the output would exceed `max_output`.
pub fn inflate64_with_limit(input: &[u8], max_output: usize) -> Result<Vec<u8>, String> {
    if input.is_empty() {
        return Ok(Vec::new());
    }
    let limit_err = || format!("Deflate64: output exceeds the {max_output}-byte limit");
    let mut br = BitReader {
        data: input,
        pos: 0,
    };
    let mut out: Vec<u8> = Vec::new();
    loop {
        if br.at_end() {
            return Err("truncated Deflate64 stream: no final block".into());
        }
        let bfinal = br.bit()?;
        let btype = br.bits(2)?;
        match btype {
            0 => {
                br.byte_align();
                let p = br.pos >> 3;
                if p + 4 > input.len() {
                    return Err("truncated Deflate64 stored block header".into());
                }
                let len = u16::from_le_bytes([input[p], input[p + 1]]) as usize;
                let nlen = u16::from_le_bytes([input[p + 2], input[p + 3]]);
                if nlen != !(len as u16) {
                    return Err("Deflate64 stored block LEN/NLEN mismatch".into());
                }
                let body = p + 4;
                if body + len > input.len() {
                    return Err("truncated Deflate64 stored block".into());
                }
                if out.len().saturating_add(len) > max_output {
                    return Err(limit_err());
                }
                out.extend_from_slice(&input[body..body + len]);
                br.pos = (body + len) * 8;
            }
            1 | 2 => {
                let (lit_lengths, dist_lengths): (Vec<u8>, Vec<u8>) = if btype == 1 {
                    let mut lit = vec![0u8; 288];
                    for (i, l) in lit.iter_mut().enumerate() {
                        *l = match i {
                            0..=143 => 8,
                            144..=255 => 9,
                            256..=279 => 7,
                            _ => 8,
                        };
                    }
                    (lit, vec![5u8; 32])
                } else {
                    read_dynamic_tables(&mut br)?
                };
                let lit_h = Huffman::new(&lit_lengths)?;
                let dist_h = Huffman::new(&dist_lengths)?;
                loop {
                    if br.at_end() {
                        return Err("truncated Deflate64 stream inside a block".into());
                    }
                    let sym = lit_h.decode(&mut br)?;
                    match sym {
                        0..=255 => {
                            if out.len() >= max_output {
                                return Err(limit_err());
                            }
                            out.push(sym as u8);
                        }
                        256 => break,
                        257..=285 => {
                            let i = (sym - 257) as usize;
                            let length = LEN_START[i] + 3 + br.bits(LEN_BITS[i])?;
                            let dsym = dist_h.decode(&mut br)? as usize;
                            if dsym >= 32 {
                                return Err(format!("invalid Deflate64 distance code {dsym}"));
                            }
                            let dist = DIST_START[dsym] + 1 + br.bits(DIST_BITS[dsym])?;
                            if dist as usize > out.len() {
                                return Err(format!(
                                    "Deflate64 distance {dist} exceeds output so far ({} bytes)",
                                    out.len()
                                ));
                            }
                            if out.len().saturating_add(length as usize) > max_output {
                                return Err(limit_err());
                            }
                            copy_overlap(&mut out, dist as usize, length as usize);
                        }
                        _ => return Err(format!("invalid Deflate64 length code {sym}")),
                    }
                }
            }
            _ => return Err("invalid Deflate64 block type 3 (reserved)".into()),
        }
        if bfinal == 1 {
            return Ok(out);
        }
    }
}

fn read_dynamic_tables(br: &mut BitReader) -> Result<(Vec<u8>, Vec<u8>), String> {
    let hlit = br.bits(5)? as usize + 257;
    let hdist = br.bits(5)? as usize + 1;
    let hclen = br.bits(4)? as usize + 4;
    if hlit > 288 || hdist > 32 {
        return Err(format!(
            "Deflate64 dynamic header out of range: HLIT {hlit} HDIST {hdist}"
        ));
    }
    let mut cl_lengths = [0u8; 19];
    for &ord in CODE_LENGTH_ORDER.iter().take(hclen) {
        cl_lengths[ord] = br.bits(3)? as u8;
    }
    let cl_h = Huffman::new(&cl_lengths)?;
    let total = hlit + hdist;
    let mut lengths: Vec<u8> = Vec::with_capacity(total);
    while lengths.len() < total {
        let sym = cl_h.decode(br)?;
        let (count, value) = match sym {
            0..=15 => {
                lengths.push(sym as u8);
                continue;
            }
            16 => {
                let Some(&prev) = lengths.last() else {
                    return Err("Deflate64 code-length repeat with no previous length".into());
                };
                (3 + br.bits(2)? as usize, prev)
            }
            17 => (3 + br.bits(3)? as usize, 0),
            18 => (11 + br.bits(7)? as usize, 0),
            _ => return Err(format!("invalid Deflate64 code-length symbol {sym}")),
        };
        if lengths.len() + count > total {
            return Err("Deflate64 code-length run overflows HLIT+HDIST".into());
        }
        for _ in 0..count {
            lengths.push(value);
        }
    }
    Ok((lengths[..hlit].to_vec(), lengths[hlit..].to_vec()))
}

fn copy_overlap(out: &mut Vec<u8>, distance: usize, length: usize) {
    let start = out.len() - distance;
    for i in 0..length {
        let b = out[start + i];
        out.push(b);
    }
}

// ===================== Encoder =====================

/// Canonical code assignment from code lengths (RFC 1951 §3.2.2):
/// shorter codes first, ties by symbol value.
fn canonical_codes(lengths: &[u8]) -> Vec<(u16, u8, u16)> {
    let mut len_counts = [0u16; 16];
    for &l in lengths {
        if l > 0 {
            len_counts[usize::from(l)] += 1;
        }
    }
    let mut next_code = [0u16; 16];
    let mut code = 0u16;
    for l in 1..16 {
        code = (code + len_counts[l - 1]) << 1;
        next_code[l] = code;
    }
    lengths
        .iter()
        .enumerate()
        .filter(|(_, &l)| l > 0)
        .map(|(sym, &l)| {
            (sym as u16, l, {
                let c = next_code[usize::from(l)];
                next_code[usize::from(l)] += 1;
                c
            })
        })
        .collect()
}

struct BitWriter {
    out: Vec<u8>,
    acc: u32,
    nbits: u32,
}

impl BitWriter {
    fn new() -> Self {
        Self {
            out: Vec::new(),
            acc: 0,
            nbits: 0,
        }
    }
    /// LSB-first field (headers, extra bits).
    ///
    /// `n` must be at most 24 so the shifted value fits the `u32`
    /// accumulator together with the < 8 pending bits.
    #[inline]
    fn put(&mut self, value: u32, n: u8) {
        let n = u32::from(n);
        if n == 0 {
            return;
        }
        debug_assert!(n <= 24);
        let masked = value & ((1u32 << n) - 1);
        self.acc |= masked << self.nbits;
        self.nbits += n;
        while self.nbits >= 8 {
            self.out.push((self.acc & 0xFF) as u8);
            self.acc >>= 8;
            self.nbits -= 8;
        }
    }
    /// Huffman code, MSB-first (RFC 1951).
    #[inline]
    fn put_code(&mut self, code: u16, len: u8) {
        if len == 0 {
            return;
        }
        // The MSB-first code bit sequence is the low `len` bits of
        // `code` reversed; `put` then writes them LSB-first.
        let reversed = code.reverse_bits() >> (16 - u32::from(len));
        self.put(u32::from(reversed), len);
    }
    fn finish(mut self) -> Vec<u8> {
        if self.nbits > 0 {
            self.out.push(self.acc as u8);
        }
        self.out
    }
}

/// Lookup table for [`wire_length_encode`] over the LZ77 length range
/// 3..=258: `LEN_CODE_LUT[len - 3]` is the wire code (257..=284).
const LEN_CODE_LUT: [u16; 256] = build_len_code_lut();

const fn build_len_code_lut() -> [u16; 256] {
    let mut lut = [0u16; 256];
    let mut len = 3usize;
    while len <= 258 {
        let mut idx = 0usize;
        while idx < 28 {
            let base = LEN_START[idx] as usize + 3;
            let bits = LEN_BITS[idx];
            let max = base + ((1u64 << bits) - 1) as usize;
            if len >= base && len <= max {
                lut[len - 3] = (257 + idx) as u16;
                break;
            }
            idx += 1;
        }
        len += 1;
    }
    lut
}

/// Lookup table for [`wire_distance_encode`]: `DIST_CODE_LUT[dist]` is
/// the distance code for every wire distance in 1..=65 536.
const DIST_CODE_LUT: [u8; 65_537] = build_dist_code_lut();

const fn build_dist_code_lut() -> [u8; 65_537] {
    let mut lut = [0u8; 65_537];
    let mut dist = 1usize;
    while dist <= 65_536 {
        let v = dist - 1;
        let mut idx = 0usize;
        while idx < 32 {
            let base = DIST_START[idx] as usize;
            let bits = DIST_BITS[idx];
            let max = base + ((1u64 << bits) - 1) as usize;
            if v <= max {
                lut[dist] = idx as u8;
                break;
            }
            idx += 1;
        }
        dist += 1;
    }
    lut
}

/// Wire length encoding under Deflate64 semantics: code 285 carries
/// 16 extra bits over base 3 (lengths 3..=65 538). Standard deflate's
/// fixed 258 for 285 does not apply.
pub(crate) fn wire_length_encode(length: usize) -> (usize, u32, u8) {
    if (3..=258).contains(&length) {
        let idx = usize::from(LEN_CODE_LUT[length - 3]) - 257;
        let base = LEN_START[idx] as usize + 3;
        let bits = LEN_BITS[idx];
        return (257 + idx, (length - base) as u32, bits);
    }
    wire_length_encode_slow(length)
}

fn wire_length_encode_slow(length: usize) -> (usize, u32, u8) {
    let mut idx = 0usize;
    while idx < 28 {
        // length = LEN_START + 3 + extra
        let base = usize::try_from(LEN_START[idx]).unwrap_or(0) + 3;
        let bits = LEN_BITS[idx];
        let max = base + ((1u64 << u32::from(bits)) - 1) as usize;
        if length >= base && length <= max {
            return (257 + idx, (length - base) as u32, bits);
        }
        idx += 1;
    }
    let clamped = length.clamp(3, 65_538);
    (285, (clamped - 3) as u32, 16)
}

pub(crate) fn wire_distance_encode(distance: usize) -> (usize, u32, u8) {
    if (1..=65_536).contains(&distance) {
        let idx = usize::from(DIST_CODE_LUT[distance]);
        let base0 = DIST_START[idx] as usize;
        let bits = DIST_BITS[idx];
        return (idx, (distance - 1 - base0) as u32, bits);
    }
    wire_distance_encode_slow(distance)
}

fn wire_distance_encode_slow(distance: usize) -> (usize, u32, u8) {
    // DIST_START is 0-based: wire distance = base + extra + 1.
    for (idx, &base0) in DIST_START.iter().enumerate() {
        let bits = DIST_BITS[idx];
        let max = usize::try_from(base0).unwrap_or(0) + ((1u64 << u32::from(bits)) - 1) as usize;
        if distance - 1 <= max {
            return (
                idx,
                (distance - 1 - usize::try_from(base0).unwrap_or(0)) as u32,
                bits,
            );
        }
    }
    (31, 0, 0)
}

/// Target uncompressed bytes per dynamic block. Splitting lets the
/// Huffman tables adapt to locally changing statistics while keeping
/// the 64 KiB LZ window across block boundaries.
const DEFLATE64_BLOCK_SIZE: usize = 64 * 1024;

/// Compress `data` (tokenized) into one or more dynamic Deflate64
/// blocks. `block_ends` carries token-index block boundaries chosen by
/// the adaptive splitter; when empty, blocks split at fixed byte
/// intervals. Deterministic: fixed tie-breaking throughout.
#[must_use]
pub fn deflate64_compress(
    data: &[u8],
    tokens: &[crate::deflate64::token::Token],
    block_ends: &[usize],
) -> Vec<u8> {
    let _ = data;
    let mut bw = BitWriter::new();
    if tokens.is_empty() {
        write_dynamic_block(&mut bw, &[], true);
        return bw.finish();
    }
    if !block_ends.is_empty() {
        let mut blocks: Vec<(usize, usize)> = Vec::new();
        let mut start = 0usize;
        for &raw_end in block_ends {
            let end = raw_end.min(tokens.len());
            if end > start {
                blocks.push((start, end));
                start = end;
            }
        }
        if start < tokens.len() {
            blocks.push((start, tokens.len()));
        }
        if blocks.is_empty() {
            write_dynamic_block(&mut bw, &[], true);
        } else {
            let last_idx = blocks.len() - 1;
            for (idx, (s, e)) in blocks.iter().enumerate() {
                write_dynamic_block(&mut bw, &tokens[*s..*e], idx == last_idx);
            }
        }
        return bw.finish();
    }
    let mut start = 0usize;
    let mut block_bytes = 0usize;
    for (i, token) in tokens.iter().enumerate() {
        block_bytes += match *token {
            crate::deflate64::token::Token::Literal { .. } => 1,
            crate::deflate64::token::Token::Match { length, .. } => length,
        };
        let last = i + 1 == tokens.len();
        if last || block_bytes >= DEFLATE64_BLOCK_SIZE {
            write_dynamic_block(&mut bw, &tokens[start..=i], last);
            start = i + 1;
            block_bytes = 0;
        }
    }
    bw.finish()
}

fn write_dynamic_block(
    bw: &mut BitWriter,
    tokens: &[crate::deflate64::token::Token],
    bfinal: bool,
) {
    let mut lit_freq = vec![0u32; 286];
    let mut dist_freq = vec![0u32; 32];
    lit_freq[256] = 1; // end-of-block
    for t in tokens {
        match *t {
            crate::deflate64::token::Token::Literal { value } => lit_freq[usize::from(value)] += 1,
            crate::deflate64::token::Token::Match { length, distance } => {
                let (lc, _, _) = wire_length_encode(length);
                lit_freq[lc] += 1;
                let (dc, _, _) = wire_distance_encode(distance);
                dist_freq[dc] += 1;
            }
        }
    }
    // Length-limited canonical lengths (15-bit cap).
    let mut lit_lengths = crate::codecs::huffman::HuffmanLengths::build(&lit_freq, 15).lengths;
    lit_lengths.resize(286, 0);
    let mut dist_lengths = crate::codecs::huffman::HuffmanLengths::build(&dist_freq, 15).lengths;
    dist_lengths.resize(32, 0);
    // Deflate requires at least one distance code; an all-zero table
    // (no matches) gets a dummy 1-bit code 0, mirroring zlib.
    if dist_lengths.iter().all(|&l| l == 0) {
        dist_lengths[0] = 1;
    }
    let lit_codes = canonical_codes(&lit_lengths);
    let dist_codes = canonical_codes(&dist_lengths);
    // Dense symbol -> (code length, code bits) tables. The per-token
    // emit loop is the encoder's hottest path; scanning the canonical
    // code vectors linearly per token is O(symbols) per output token.
    let mut lit_code_by_sym = [(0u8, 0u16); 286];
    for &(sym, len, code) in &lit_codes {
        if let Some(slot) = lit_code_by_sym.get_mut(usize::from(sym)) {
            *slot = (len, code);
        }
    }
    let mut dist_code_by_sym = [(0u8, 0u16); 32];
    for &(sym, len, code) in &dist_codes {
        if let Some(slot) = dist_code_by_sym.get_mut(usize::from(sym)) {
            *slot = (len, code);
        }
    }

    // Code-length (RLE) coding of lit||dist lengths.
    // Header trims must match the coded lengths EXACTLY: RLE-code
    // only the trimmed prefix (the previous full-table coding made the
    // decoder's HLIT+HDIST count overflow and fall through to the
    // legacy path, decoding garbage).
    let mut hlit = lit_lengths.len().min(286);
    while hlit > 257 && lit_lengths[hlit - 1] == 0 {
        hlit -= 1;
    }
    let hdist = 32usize; // full d64 alphabet — trailing zeros code cheaply via RLE 17/18

    // (symbol, payload) pairs — 16/17/18 carry a run-count payload
    // read as 2/3/7 extra bits; literals carry none.
    let mut cl_stream: Vec<(u8, u16)> = Vec::new();
    let mut all_lengths: Vec<u8> = lit_lengths[..hlit].to_vec();
    all_lengths.extend_from_slice(&dist_lengths[..hdist]);
    let mut i = 0usize;
    while i < all_lengths.len() {
        let v = all_lengths[i];
        let mut run = 1usize;
        while i + run < all_lengths.len() && all_lengths[i + run] == v {
            run += 1;
        }
        if v == 0 {
            while run >= 11 {
                let n = run.min(138);
                cl_stream.push((18, (n - 11) as u16));
                run -= n;
                i += n;
            }
            while run >= 3 {
                let n = run.min(10);
                cl_stream.push((17, (n - 3) as u16));
                run -= n;
                i += n;
            }
            for _ in 0..run {
                cl_stream.push((0, 0));
                i += 1;
            }
        } else {
            cl_stream.push((v, 0));
            i += 1;
            run -= 1;
            while run >= 3 {
                let n = run.min(6);
                cl_stream.push((16, (n - 3) as u16));
                run -= n;
                i += n;
            }
            for _ in 0..run {
                cl_stream.push((v, 0));
                i += 1;
            }
        }
    }

    let mut cl_freq = [0u32; 19];
    for &(s, _) in &cl_stream {
        cl_freq[usize::from(s)] += 1;
    }
    let mut cl_lengths = crate::codecs::huffman::HuffmanLengths::build(&cl_freq, 7).lengths;
    cl_lengths.resize(19, 0);
    if cl_lengths.iter().all(|&l| l == 0) {
        cl_lengths[0] = 1;
    }
    let cl_codes = canonical_codes(&cl_lengths);
    let mut cl_code_by_sym = [(0u8, 0u16); 19];
    for &(sym, len, code) in &cl_codes {
        if let Some(slot) = cl_code_by_sym.get_mut(usize::from(sym)) {
            *slot = (len, code);
        }
    }

    let mut hclen = 19usize;
    while hclen > 4 && cl_lengths[CODE_LENGTH_ORDER[hclen - 1]] == 0 {
        hclen -= 1;
    }

    bw.put(u32::from(bfinal), 1); // BFINAL
    bw.put(2, 2); // BTYPE = dynamic
    bw.put((hlit - 257) as u32, 5);
    bw.put((hdist - 1) as u32, 5);
    bw.put((hclen - 4) as u32, 4);
    for &ord in CODE_LENGTH_ORDER.iter().take(hclen) {
        bw.put(u32::from(cl_lengths[ord]), 3);
    }
    for &(sym, payload) in &cl_stream {
        let (len, code) = cl_code_by_sym[usize::from(sym)];
        bw.put_code(code, len);
        match sym {
            16 => bw.put(u32::from(payload), 2),
            17 => bw.put(u32::from(payload), 3),
            18 => bw.put(u32::from(payload), 7),
            _ => {}
        }
    }
    for t in tokens {
        match *t {
            crate::deflate64::token::Token::Literal { value } => {
                let (len, code) = lit_code_by_sym[usize::from(value)];
                bw.put_code(code, len);
            }
            crate::deflate64::token::Token::Match { length, distance } => {
                let (lc, lextra, lbits) = wire_length_encode(length);
                let (len, code) = lit_code_by_sym[lc];
                bw.put_code(code, len);
                bw.put(lextra, lbits);
                let (dc, dextra, dbits) = wire_distance_encode(distance);
                let (len, code) = dist_code_by_sym[dc];
                bw.put_code(code, len);
                bw.put(dextra, dbits);
            }
        }
    }
    let (len, code) = lit_code_by_sym[256];
    bw.put_code(code, len);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The lookup tables added for the encoder hot path must agree with
    /// the original linear scans over the full Deflate64 ranges.
    #[test]
    fn wire_luts_match_linear_scans() {
        for length in 0..=70_000usize {
            assert_eq!(
                wire_length_encode(length),
                wire_length_encode_slow(length),
                "length {length}"
            );
        }
        for distance in 1..=70_000usize {
            assert_eq!(
                wire_distance_encode(distance),
                wire_distance_encode_slow(distance),
                "distance {distance}"
            );
        }
    }

    /// The batched bit writer must emit exactly the bitstream the
    /// original bit-at-a-time loops produced.
    #[test]
    fn bit_writer_matches_bitwise_reference() {
        struct RefWriter {
            out: Vec<u8>,
            acc: u32,
            nbits: u32,
        }
        impl RefWriter {
            fn put(&mut self, value: u32, n: u8) {
                for i in 0..u32::from(n) {
                    let bit = (value >> i) & 1;
                    self.acc |= bit << self.nbits;
                    self.nbits += 1;
                    if self.nbits == 8 {
                        self.out.push(self.acc as u8);
                        self.acc = 0;
                        self.nbits = 0;
                    }
                }
            }
            fn put_code(&mut self, code: u16, len: u8) {
                for i in (0..u32::from(len)).rev() {
                    let bit = u32::from((code >> i) & 1);
                    self.acc |= bit << self.nbits;
                    self.nbits += 1;
                    if self.nbits == 8 {
                        self.out.push(self.acc as u8);
                        self.acc = 0;
                        self.nbits = 0;
                    }
                }
            }
        }
        let mut bw = BitWriter::new();
        let mut rw = RefWriter {
            out: Vec::new(),
            acc: 0,
            nbits: 0,
        };
        let mut state: u32 = 0x1234_5678;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            state
        };
        for _ in 0..5000 {
            let n = (next() % 17) as u8;
            let v = next();
            bw.put(v, n);
            rw.put(v, n);
            let len = (next() % 15) as u8;
            let code = (next() & 0x7FFF) as u16;
            bw.put_code(code, len);
            rw.put_code(code, len);
        }
        let got = bw.finish();
        if rw.nbits > 0 {
            rw.out.push(rw.acc as u8);
        }
        assert_eq!(got, rw.out);
    }
}
