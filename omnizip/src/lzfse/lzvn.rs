//! LZVN block codec (the `bvxn` block payload format).
//!
//! LZVN is the low-latency LZ77 variant used for small LZFSE inputs.
//! This module ports the Apple reference LZVN encoder and decoder
//! (`lzvn_encode_base.c`, `lzvn_decode_base.c`) to safe Rust.
//!
//! The encoded payload is a sequence of one-byte (or two-/three-byte)
//! opcodes with inline literal bytes, terminated by an 8-byte
//! end-of-stream marker (`0x06` followed by seven zero bytes).

#![forbid(unsafe_code)]

/// Minimum source size the LZVN encoder will compress.
pub(crate) const LZVN_ENCODE_MIN_SRC_SIZE: usize = 8;

const HASH_BITS: u32 = 14;
const HASH_VALUES: usize = 1 << HASH_BITS;
const MAX_DISTANCE: usize = 0xffff;
const MIN_MARGIN: usize = 8;
const MAX_LITERAL_BACKLOG: i64 = 400;

#[derive(Clone, Copy, Debug, Default)]
struct LzvnMatch {
    m_begin: i64,
    m_end: i64,
    m_len: i64,
    d: i64,
    k: i64,
}

#[inline]
fn load4(src: &[u8], i: usize) -> Option<u32> {
    let b = src.get(i..i + 4)?;
    Some(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
}

#[inline]
fn trailing_zero_bytes(x: u32) -> i64 {
    if x == 0 {
        4
    } else {
        i64::from(x.trailing_zeros() >> 3)
    }
}

#[inline]
fn hash3i(i: u32) -> usize {
    let i = i & 0x00ff_ffff;
    let h = i.wrapping_mul(1 + (1 << 6) + (1 << 12)) >> 12;
    (h & (HASH_VALUES as u32 - 1)) as usize
}

#[inline]
fn nmatch4(src: &[u8], i: i64, j: i64) -> Option<i64> {
    let a = load4(src, i as usize)?;
    let b = load4(src, j as usize)?;
    Some(trailing_zero_bytes(a ^ b))
}

fn find_match_common(
    src: &[u8],
    m0_begin: i64,
    mut m_begin: i64,
    l_begin: i64,
    n: i64,
) -> Option<LzvnMatch> {
    if n < 3 {
        return None;
    }
    let d = m_begin - m0_begin;
    if d <= 0 || d > MAX_DISTANCE as i64 {
        return None;
    }
    let mut m0_begin = m0_begin;
    let mut n = n;
    let mut m_end = m_begin + n;
    while n == 4 && m_end + 4 < src.len() as i64 {
        n = nmatch4(src, m_end, m_end - d)?;
        m_end += n;
    }
    // Expand backwards over the preceding literal.
    while m0_begin > 0
        && m_begin > l_begin
        && src[(m_begin - 1) as usize] == src[(m0_begin - 1) as usize]
    {
        m0_begin -= 1;
        m_begin -= 1;
    }
    let m_len = m_end - m_begin;
    let k = m_len - if d < 0x600 { 2 } else { 3 };
    Some(LzvnMatch {
        m_begin,
        m_end,
        m_len,
        d,
        k,
    })
}

fn find_match(src: &[u8], l_begin: i64, m0_begin: i64, m_begin: i64) -> Option<LzvnMatch> {
    let n = nmatch4(src, m_begin, m0_begin)?;
    find_match_common(src, m0_begin, m_begin, l_begin, n)
}

fn find_match_n(
    src: &[u8],
    l_begin: i64,
    m0_begin: i64,
    m_begin: i64,
    n: i64,
) -> Option<LzvnMatch> {
    find_match_common(src, m0_begin, m_begin, l_begin, n)
}

// ---------------------------------------------------------------------------
// Encoder
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Default)]
struct HashEntry {
    indices: [i32; 4],
    values: [u32; 4],
}

/// Write cursor that mirrors the reference encoder's wide (unchecked)
/// 4/8-byte stores: bytes beyond the final cursor are overwritten by
/// later stores or truncated at the end.
struct EncOut {
    buf: Vec<u8>,
    pos: usize,
}

impl EncOut {
    fn new() -> Self {
        Self {
            buf: Vec::new(),
            pos: 0,
        }
    }

    fn write2(&mut self, v: u16) {
        let need = self.pos + 2;
        if self.buf.len() < need {
            self.buf.resize(need, 0);
        }
        self.buf[self.pos..self.pos + 2].copy_from_slice(&v.to_le_bytes());
    }

    fn write4_at(&mut self, pos: usize, v: u32) {
        let need = pos + 4;
        if self.buf.len() < need {
            self.buf.resize(need, 0);
        }
        self.buf[pos..pos + 4].copy_from_slice(&v.to_le_bytes());
    }

    fn write8_at(&mut self, pos: usize, v: u64) {
        let need = pos + 8;
        if self.buf.len() < need {
            self.buf.resize(need, 0);
        }
        self.buf[pos..pos + 8].copy_from_slice(&v.to_le_bytes());
    }

    fn push_byte(&mut self, b: u8) {
        let need = self.pos + 1;
        if self.buf.len() < need {
            self.buf.resize(need, 0);
        }
        self.buf[self.pos] = b;
        self.pos += 1;
    }

    fn write_literal(&mut self, src: &[u8], start: usize, len: usize) {
        let need = self.pos + len;
        if self.buf.len() < need {
            self.buf.resize(need, 0);
        }
        self.buf[self.pos..self.pos + len].copy_from_slice(&src[start..start + len]);
        self.pos += len;
    }

    fn finish(mut self) -> Vec<u8> {
        self.buf.truncate(self.pos);
        self.buf
    }
}

fn emit_literal(src: &[u8], p: usize, out: &mut EncOut, mut l: usize) {
    while l > 15 {
        let x = l.min(271);
        out.write2(0xE0 + (((x - 16) as u16) << 8));
        out.pos += 2;
        out.write_literal(src, p, x);
        l -= x;
    }
    if l > 0 {
        out.push_byte(0xE0 + l as u8);
        out.write_literal(src, p, l);
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_match(
    src: &[u8],
    mut p: usize,
    out: &mut EncOut,
    mut l: usize,
    mut m_len: usize,
    d: usize,
    d_prev: usize,
) {
    while l > 15 {
        let x = l.min(271);
        out.write2(0xE0 + (((x - 16) as u16) << 8));
        out.pos += 2;
        out.write_literal(src, p, x);
        p += x;
        l -= x;
    }
    if l > 3 {
        out.push_byte(0xE0 + l as u8);
        out.write_literal(src, p, l);
        p += l;
        l = 0;
    }
    let mut x = m_len.min(10 - 2 * l);
    m_len -= x;
    x -= 3;
    let literal = load4(src, p).unwrap_or(0);

    if d == d_prev {
        if l == 0 {
            out.push_byte(0xF0 + (x + 3) as u8);
        } else {
            out.push_byte(((l << 6) + (x << 3) + 6) as u8);
        }
        out.write4_at(out.pos, literal);
        out.pos += l;
    } else if d < 2048 - 2 * 256 {
        out.push_byte((((d >> 8) + (l << 6) + (x << 3)) & 0xff) as u8);
        out.push_byte((d & 0xff) as u8);
        out.write4_at(out.pos, literal);
        out.pos += l;
    } else if d >= (1 << 14) || m_len == 0 || (x + 3) + m_len > 34 {
        out.push_byte(((l << 6) + (x << 3) + 7) as u8);
        out.write2(d as u16);
        out.pos += 2;
        out.write4_at(out.pos, literal);
        out.pos += l;
    } else {
        x += m_len;
        m_len = 0;
        out.push_byte((0xA0 + (x >> 2) + (l << 3)) as u8);
        out.write2(((d << 2) | (x & 3)) as u16);
        out.pos += 2;
        out.write4_at(out.pos, literal);
        out.pos += l;
    }

    while m_len > 15 {
        let x = m_len.min(271);
        out.write2(0xF0 + (((x - 16) as u16) << 8));
        out.pos += 2;
        m_len -= x;
    }
    if m_len > 0 {
        out.push_byte(0xF0 + m_len as u8);
    }
}

struct LzvnEncoder<'a> {
    src: &'a [u8],
    src_literal: i64,
    d_prev: i64,
    pending: LzvnMatch,
    table: Vec<HashEntry>,
    out: EncOut,
}

impl<'a> LzvnEncoder<'a> {
    fn new(src: &'a [u8]) -> Self {
        let value = load4(src, 0).unwrap_or(0);
        let e = HashEntry {
            indices: [0; 4],
            values: [value; 4],
        };
        Self {
            src,
            src_literal: 0,
            d_prev: 0,
            pending: LzvnMatch::default(),
            table: vec![e; HASH_VALUES],
            out: EncOut::new(),
        }
    }

    fn emit_match(&mut self, m: LzvnMatch) {
        let l = (m.m_begin - self.src_literal) as usize;
        emit_match(
            self.src,
            self.src_literal as usize,
            &mut self.out,
            l,
            m.m_len as usize,
            m.d as usize,
            self.d_prev as usize,
        );
        self.d_prev = m.d;
        self.src_literal = m.m_end;
    }

    fn emit_literal(&mut self, n: i64) {
        emit_literal(
            self.src,
            self.src_literal as usize,
            &mut self.out,
            n as usize,
        );
        self.src_literal += n;
    }

    fn encode(&mut self) {
        let src_len = self.src.len() as i64;
        if src_len < LZVN_ENCODE_MIN_SRC_SIZE as i64 {
            return;
        }
        let src_current_end = src_len - MIN_MARGIN as i64;
        let mut src_current = 0i64;
        while src_current < src_current_end {
            let cur = src_current;
            let vi = load4(self.src, cur as usize).unwrap_or(0);
            let h = hash3i(vi);
            let e = self.table[h];
            let updated = HashEntry {
                indices: [cur as i32, e.indices[0], e.indices[1], e.indices[2]],
                values: [vi, e.values[0], e.values[1], e.values[2]],
            };
            if cur < self.src_literal {
                self.table[h] = updated;
                src_current += 1;
                continue;
            }
            let mut incoming = LzvnMatch::default();
            let check = |ik: i64, nk: i64, incoming: &mut LzvnMatch| {
                if let Some(m1) = find_match_n(self.src, self.src_literal, ik, cur, nk) {
                    if m1.k > incoming.k || (m1.k == incoming.k && m1.m_end > incoming.m_end + 1) {
                        *incoming = m1;
                    }
                }
            };
            for k in 0..4 {
                let diff = e.values[k] ^ vi;
                let nk = trailing_zero_bytes(diff);
                let ik = i64::from(e.indices[k]);
                check(ik, nk, &mut incoming);
            }
            if self.d_prev != 0 {
                if let Some(mut m1) = find_match(self.src, self.src_literal, cur - self.d_prev, cur)
                {
                    m1.k = m1.m_len - 1;
                    if m1.k > incoming.k || (m1.k == incoming.k && m1.m_end > incoming.m_end + 1) {
                        incoming = m1;
                    }
                }
            }
            if incoming.m_len == 0 {
                if cur - self.src_literal >= MAX_LITERAL_BACKLOG {
                    if self.pending.m_len != 0 {
                        let p = self.pending;
                        self.emit_match(p);
                        self.pending = LzvnMatch::default();
                    } else {
                        self.emit_literal(271);
                    }
                }
                self.table[h] = updated;
                src_current += 1;
                continue;
            }
            if self.pending.m_len == 0 {
                self.pending = incoming;
            } else if self.pending.m_end <= incoming.m_begin {
                let p = self.pending;
                self.emit_match(p);
                self.pending = incoming;
            } else {
                if incoming.k > self.pending.k {
                    self.pending = incoming;
                }
                let p = self.pending;
                self.emit_match(p);
                self.pending = LzvnMatch::default();
            }
            self.table[h] = updated;
            src_current += 1;
        }
        let remaining = src_len - self.src_literal;
        self.emit_literal(remaining);
        // 8-byte end-of-stream marker: 0x06 followed by seven zero bytes.
        let pos = self.out.pos;
        self.out.write8_at(pos, 0x06);
        self.out.pos += 8;
    }
}

/// Encode a source buffer with LZVN. Returns the payload including the
/// 8-byte end-of-stream marker. The caller decides whether the payload
/// is smaller than storing the input raw.
///
/// Note: the reference encoder fails (returns 0) if the output does not
/// fit its destination buffer; we always have room, and the caller's
/// size comparison against the raw input produces the same fallback
/// decision for compressible inputs.
pub(crate) fn encode(src: &[u8]) -> Vec<u8> {
    let mut enc = LzvnEncoder::new(src);
    enc.encode();
    enc.out.finish()
}

// ---------------------------------------------------------------------------
// Decoder
// ---------------------------------------------------------------------------

enum Op {
    LiteralAndMatch {
        opc_len: usize,
        l: usize,
        m: usize,
        d: Option<usize>,
    },
    Match {
        opc_len: usize,
        m: usize,
    },
    Literal {
        opc_len: usize,
        l: usize,
    },
    Nop,
    Eos,
    Undefined,
}

fn classify(opc: u8) -> Op {
    match opc {
        0x06 => Op::Eos,
        0x0e | 0x16 => Op::Nop,
        0x07 | 0x0f | 0x17 | 0x1f | 0x27 | 0x2f | 0x37 | 0x3f | 0x47 | 0x4f | 0x57 | 0x5f
        | 0x67 | 0x6f | 0x87 | 0x8f | 0x97 | 0x9f | 0xc7 | 0xcf => Op::LiteralAndMatch {
            opc_len: 3,
            l: usize::from((opc >> 6) & 3),
            m: usize::from((opc >> 3) & 7) + 3,
            d: Some(0), // filled by caller from payload bytes
        },
        0x46 | 0x4e | 0x56 | 0x5e | 0x66 | 0x6e | 0x86 | 0x8e | 0x96 | 0x9e | 0xc6 | 0xce => {
            Op::LiteralAndMatch {
                opc_len: 1,
                l: usize::from((opc >> 6) & 3),
                m: usize::from((opc >> 3) & 7) + 3,
                d: None,
            }
        }
        0xa0..=0xbf => Op::LiteralAndMatch {
            opc_len: 3,
            l: usize::from((opc >> 3) & 3),
            m: 0, // filled by caller
            d: None,
        },
        0xe0 => Op::Literal { opc_len: 2, l: 0 }, // filled by caller
        0xe1..=0xef => Op::Literal {
            opc_len: 1,
            l: usize::from(opc & 0x0f),
        },
        0xf0 => Op::Match { opc_len: 2, m: 0 }, // filled by caller
        0xf1..=0xff => Op::Match {
            opc_len: 1,
            m: usize::from(opc & 0x0f),
        },
        0x1e | 0x26 | 0x2e | 0x36 | 0x3e => Op::Undefined,
        0x70..=0x7f | 0xd0..=0xdf => Op::Undefined,
        // Remaining opcodes are small-distance literal+match.
        _ => Op::LiteralAndMatch {
            opc_len: 2,
            l: usize::from((opc >> 6) & 3),
            m: usize::from((opc >> 3) & 7) + 3,
            d: Some(usize::from(opc & 7) << 8), // caller adds src[1]
        },
    }
}

fn push_match(out: &mut Vec<u8>, d: usize, m: usize, dst_limit: usize) -> Result<(), String> {
    if d == 0 {
        return Err("LZVN match distance is zero".into());
    }
    if out.len().saturating_add(m) > dst_limit {
        return Err("LZVN block output exceeds declared raw size".into());
    }
    for _ in 0..m {
        let src_idx = out
            .len()
            .checked_sub(d)
            .ok_or_else(|| "LZVN match distance before output start".to_string())?;
        let b = out[src_idx];
        out.push(b);
    }
    Ok(())
}

/// Decode one `bvxn` block payload into `out`, appending exactly
/// `n_raw_bytes` bytes on success. Validates full payload consumption,
/// the end-of-stream marker and the declared raw size.
pub(crate) fn decode_block(
    payload: &[u8],
    n_raw_bytes: usize,
    out: &mut Vec<u8>,
) -> Result<(), String> {
    let block_start = out.len();
    let dst_limit = block_start
        .checked_add(n_raw_bytes)
        .ok_or_else(|| "LZVN raw size overflow".to_string())?;
    let mut sp = 0usize;
    let mut d: usize = 0;
    let mut eos = false;

    while sp < payload.len() {
        let opc = payload[sp];
        let raw_remaining = payload.len() - sp;
        match classify(opc) {
            Op::Undefined => return Err(format!("undefined LZVN opcode 0x{opc:02X}")),
            Op::Eos => {
                if raw_remaining < 8 {
                    return Err("truncated LZVN end-of-stream marker".into());
                }
                sp += 8;
                eos = true;
                break;
            }
            Op::Nop => {
                if raw_remaining <= 1 {
                    return Err("truncated LZVN nop".into());
                }
                sp += 1;
            }
            Op::Literal { opc_len, mut l } => {
                if opc == 0xe0 {
                    if raw_remaining <= 2 {
                        return Err("truncated LZVN large literal".into());
                    }
                    l = usize::from(payload[sp + 1]) + 16;
                }
                if raw_remaining <= opc_len + l {
                    return Err("truncated LZVN literal".into());
                }
                if out.len().saturating_add(l) > dst_limit {
                    return Err("LZVN block output exceeds declared raw size".into());
                }
                out.extend_from_slice(&payload[sp + opc_len..sp + opc_len + l]);
                sp += opc_len + l;
            }
            Op::Match { opc_len, mut m } => {
                if opc == 0xf0 {
                    if raw_remaining <= 2 {
                        return Err("truncated LZVN large match".into());
                    }
                    m = usize::from(payload[sp + 1]) + 16;
                }
                if raw_remaining <= opc_len {
                    return Err("truncated LZVN match".into());
                }
                sp += opc_len;
                push_match(out, d, m, dst_limit)?;
            }
            Op::LiteralAndMatch {
                opc_len,
                l,
                mut m,
                d: d_field,
            } => {
                if raw_remaining <= opc_len + l {
                    return Err("truncated LZVN literal/match".into());
                }
                let new_d = match opc {
                    0xa0..=0xbf => {
                        let opc23 = u16::from_le_bytes([payload[sp + 1], payload[sp + 2]]);
                        m = (usize::from(opc & 7) << 2 | usize::from(opc23 & 3)) + 3;
                        Some(usize::from(opc23 >> 2))
                    }
                    0x46 | 0x4e | 0x56 | 0x5e | 0x66 | 0x6e | 0x86 | 0x8e | 0x96 | 0x9e | 0xc6
                    | 0xce => None,
                    _ if opc_len == 2 => {
                        Some((d_field.unwrap_or(0)) | usize::from(payload[sp + 1]))
                    }
                    _ => Some(usize::from(u16::from_le_bytes([
                        payload[sp + 1],
                        payload[sp + 2],
                    ]))),
                };
                if let Some(nd) = new_d {
                    d = nd;
                }
                let lit_start = sp + opc_len;
                if out.len().saturating_add(l) > dst_limit {
                    return Err("LZVN block output exceeds declared raw size".into());
                }
                out.extend_from_slice(&payload[lit_start..lit_start + l]);
                sp = lit_start + l;
                if d == 0 || d > out.len() {
                    return Err("invalid LZVN match distance".into());
                }
                push_match(out, d, m, dst_limit)?;
            }
        }
    }

    if !eos {
        return Err("LZVN block ended without end-of-stream marker".into());
    }
    if sp != payload.len() {
        return Err("trailing bytes after LZVN end-of-stream marker".into());
    }
    if out.len() - block_start != n_raw_bytes {
        return Err("LZVN block output size mismatch".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_text() {
        let text = b"The quick brown fox jumps over the lazy dog. ".repeat(12);
        let payload = encode(&text);
        let mut out = Vec::new();
        decode_block(&payload, text.len(), &mut out).unwrap();
        assert_eq!(out, text);
    }

    #[test]
    fn round_trip_literals_and_matches() {
        for len in [8usize, 9, 16, 100, 500, 4095] {
            let data: Vec<u8> = (0..len).map(|i| ((i * 7) % 251) as u8).collect();
            let payload = encode(&data);
            let mut out = Vec::new();
            decode_block(&payload, data.len(), &mut out).unwrap();
            assert_eq!(out, data, "len {len}");
        }
    }

    #[test]
    fn malformed_payloads_fail() {
        // Truncated EOS marker.
        let payload = encode(b"hello world hello world hello world");
        let mut out = Vec::new();
        assert!(decode_block(&payload[..payload.len() - 3], 35, &mut out).is_err());
        // Undefined opcode.
        let mut out = Vec::new();
        assert!(decode_block(&[0x70, 0, 0, 0, 0, 0, 0, 0, 0], 0, &mut out).is_err());
        // Wrong raw size.
        let payload = encode(b"hello world hello world hello world");
        let mut out = Vec::new();
        assert!(decode_block(&payload, 34, &mut out).is_err());
    }
}
