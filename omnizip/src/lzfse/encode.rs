//! LZFSE encoder: V2 FSE compressed blocks (`bvx2`), LZVN blocks
//! (`bvxn`) for small inputs, and uncompressed blocks (`bvx-`).
//!
//! Pure-Rust port of the Apple reference encoder
//! (`lzfse_encode_base.c`, `lzfse_encode.c`, `lzvn_encode_base.c`).
//! The match finder, block-splitting rules, FSE normalization and
//! header packing are identical to the reference at its default
//! tunables, so for inputs up to one chunk the emitted blocks are
//! byte-identical to the reference CLI's output (when the reference
//! destination buffer is large enough).

#![forbid(unsafe_code)]

use super::fse::{
    build_encoder_table, d_symbol, encode_freq_table, encode_symbol, l_symbol, m_symbol,
    normalize_freq, FseOut, D_BASE_VALUE, D_EXTRA_BITS, D_MAX_ENCODE_VALUE, D_STATES, D_SYMBOLS,
    LITERAL_STATES, LITERAL_SYMBOLS, L_BASE_VALUE, L_EXTRA_BITS, L_STATES, L_SYMBOLS, M_BASE_VALUE,
    M_EXTRA_BITS, M_STATES, M_SYMBOLS,
};
use super::lzvn;
use super::{
    LITERALS_PER_BLOCK, MAGIC_END, MAGIC_LZVN, MAGIC_RAW, MAGIC_V2, MATCHES_PER_BLOCK,
    MAX_MATCH_LENGTH,
};
use crate::codecs::{CodecId, OmnizipError};

/// Inputs are encoded in independent chunks of at most this many
/// bytes. The one-shot and streaming encoders share the chunking, so
/// streaming output is byte-identical regardless of write partition.
/// Inputs up to one chunk match the reference encoder's single-pass
/// output exactly.
pub(crate) const CHUNK_SIZE: usize = 1 << 20;

const HASH_BITS: u32 = 14;
const HASH_VALUES: usize = 1 << HASH_BITS;
const HASH_WIDTH: usize = 4;
const GOOD_MATCH: u32 = 40;
const LZVN_THRESHOLD: usize = 4096;
const LZVN_MIN_SRC_SIZE: usize = 8;
const INVALID_POS: i32 = -4 * (D_MAX_ENCODE_VALUE as i32);

fn fail(reason: impl Into<String>) -> OmnizipError {
    OmnizipError::EncodeFailed {
        codec: CodecId::LZFSE,
        reason: reason.into(),
    }
}

fn map_err(reason: String) -> OmnizipError {
    OmnizipError::EncodeFailed {
        codec: CodecId::LZFSE,
        reason,
    }
}

#[inline]
fn rd4(src: &[u8], i: usize) -> u32 {
    u32::from_le_bytes([src[i], src[i + 1], src[i + 2], src[i + 3]])
}

#[inline]
fn rd8(src: &[u8], i: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&src[i..i + 8]);
    u64::from_le_bytes(a)
}

#[inline]
fn hash_x(x: u32) -> usize {
    (x.wrapping_mul(2_654_435_761) >> (32 - HASH_BITS)) as usize
}

#[derive(Clone, Copy, Debug, Default)]
struct Match {
    pos: i64,
    ref_: i64,
    length: u32,
}

struct Encoder<'a, 'b> {
    src: &'a [u8],
    out: &'b mut Vec<u8>,
    src_literal: i64,
    src_encode_i: i64,
    pending: Match,
    n_matches: u32,
    n_literals: u32,
    l_values: Vec<u32>,
    m_values: Vec<u32>,
    d_values: Vec<u32>,
    literals: Vec<u8>,
    hist_pos: Vec<[i32; HASH_WIDTH]>,
    hist_val: Vec<[u32; HASH_WIDTH]>,
}

impl<'a, 'b> Encoder<'a, 'b> {
    fn new(src: &'a [u8], out: &'b mut Vec<u8>) -> Self {
        Self {
            src,
            out,
            src_literal: 0,
            src_encode_i: 0,
            pending: Match::default(),
            n_matches: 0,
            n_literals: 0,
            l_values: vec![0; MATCHES_PER_BLOCK],
            m_values: vec![0; MATCHES_PER_BLOCK],
            d_values: vec![0; MATCHES_PER_BLOCK],
            literals: vec![0; LITERALS_PER_BLOCK],
            hist_pos: vec![[INVALID_POS; HASH_WIDTH]; HASH_VALUES],
            hist_val: vec![[0u32; HASH_WIDTH]; HASH_VALUES],
        }
    }

    fn push_lmd(&mut self, l: u32, m: u32, d: u32) -> bool {
        if self.n_matches as usize + 1 + 8 > MATCHES_PER_BLOCK {
            return false;
        }
        if self.n_literals as usize + l as usize + 16 > LITERALS_PER_BLOCK {
            return false;
        }
        let n = self.n_matches as usize;
        self.l_values[n] = l;
        self.m_values[n] = m;
        self.d_values[n] = d;
        self.n_matches += 1;
        let l_us = l as usize;
        let start = self.src_literal as usize;
        let dst_start = self.n_literals as usize;
        self.literals[dst_start..dst_start + l_us].copy_from_slice(&self.src[start..start + l_us]);
        self.n_literals += l;
        self.src_literal += i64::from(l) + i64::from(m);
        true
    }

    fn push_match(&mut self, m: &Match) -> bool {
        let n_matches0 = self.n_matches;
        let n_literals0 = self.n_literals;
        let src_literal0 = self.src_literal;

        let mut l = (m.pos - self.src_literal) as u32;
        let mut m_len = m.length;
        let d = (m.pos - m.ref_) as u32;
        let mut ok = true;
        while l > super::L_MAX_VALUE {
            if !self.push_lmd(super::L_MAX_VALUE, 0, 1) {
                ok = false;
                break;
            }
            l -= super::L_MAX_VALUE;
        }
        if ok {
            while m_len > super::M_MAX_VALUE {
                if !self.push_lmd(l, super::M_MAX_VALUE, d) {
                    ok = false;
                    break;
                }
                l = 0;
                m_len -= super::M_MAX_VALUE;
            }
        }
        if ok && (l > 0 || m_len > 0) && !self.push_lmd(l, m_len, d) {
            ok = false;
        }
        if !ok {
            self.n_matches = n_matches0;
            self.n_literals = n_literals0;
            self.src_literal = src_literal0;
            return false;
        }
        true
    }

    fn backend_match(&mut self, m: &Match) -> Result<(), OmnizipError> {
        if self.push_match(m) {
            return Ok(());
        }
        self.encode_matches().map_err(map_err)?;
        if self.push_match(m) {
            Ok(())
        } else {
            Err(fail(
                "internal LZFSE encoder error: match did not fit after block flush",
            ))
        }
    }

    fn backend_literals(&mut self, l: i64) -> Result<(), OmnizipError> {
        let pos = self.src_literal + l;
        let m = Match {
            pos,
            ref_: pos - 1,
            length: 0,
        };
        self.backend_match(&m)
    }

    fn encode_matches(&mut self) -> Result<(), String> {
        if self.n_literals == 0 && self.n_matches == 0 {
            return Ok(());
        }
        // Pad literals to a multiple of 4 (four interleaved literal streams).
        while self.n_literals & 3 != 0 {
            let n = self.n_literals as usize;
            if n >= self.literals.len() {
                return Err("LZFSE literal buffer overflow while padding".into());
            }
            self.literals[n] = 0;
            self.n_literals += 1;
        }
        let n_matches = self.n_matches as usize;
        let n_literals = self.n_literals as usize;

        // Encode "same distance as previous" as zero.
        let mut d_prev = 0u32;
        for i in 0..n_matches {
            let d = self.d_values[i];
            if d == d_prev {
                self.d_values[i] = 0;
            } else {
                d_prev = d;
            }
        }

        let n = n_matches;
        let mut l_occ = [0u32; L_SYMBOLS];
        let mut m_occ = [0u32; M_SYMBOLS];
        let mut d_occ = [0u32; D_SYMBOLS];
        let mut literal_occ = [0u32; LITERAL_SYMBOLS];
        let mut l_sum = 0u32;
        let mut m_sum = 0u32;
        for i in 0..n {
            let l = self.l_values[i];
            l_sum += l;
            l_occ[l_symbol(l)] += 1;
        }
        for i in 0..n {
            let m = self.m_values[i];
            m_sum += m;
            m_occ[m_symbol(m)] += 1;
        }
        for i in 0..n {
            d_occ[d_symbol(self.d_values[i])] += 1;
        }
        for i in 0..n_literals {
            literal_occ[usize::from(self.literals[i])] += 1;
        }

        let mut l_freq = [0u16; L_SYMBOLS];
        let mut m_freq = [0u16; M_SYMBOLS];
        let mut d_freq = [0u16; D_SYMBOLS];
        let mut literal_freq = [0u16; LITERAL_SYMBOLS];
        normalize_freq(L_STATES, &l_occ, &mut l_freq);
        normalize_freq(M_STATES, &m_occ, &mut m_freq);
        normalize_freq(D_STATES, &d_occ, &mut d_freq);
        normalize_freq(LITERAL_STATES, &literal_occ, &mut literal_freq);

        let mut freq_all = Vec::with_capacity(L_SYMBOLS + M_SYMBOLS + D_SYMBOLS + LITERAL_SYMBOLS);
        freq_all.extend_from_slice(&l_freq);
        freq_all.extend_from_slice(&m_freq);
        freq_all.extend_from_slice(&d_freq);
        freq_all.extend_from_slice(&literal_freq);
        let freq_bytes = encode_freq_table(&freq_all);

        let block_start = self.out.len();
        let header_size = 32 + freq_bytes.len();
        self.out.resize(block_start + header_size, 0);
        self.out[block_start + 32..block_start + header_size].copy_from_slice(&freq_bytes);

        let l_enc = build_encoder_table(L_STATES, &l_freq);
        let m_enc = build_encoder_table(M_STATES, &m_freq);
        let d_enc = build_encoder_table(D_STATES, &d_freq);
        let lit_enc = build_encoder_table(LITERAL_STATES, &literal_freq);

        // --- Literal streams ---
        let mut out_bits = FseOut::new();
        let mut states = [0u16; 4];
        let mut i = n_literals;
        while i > 0 {
            i -= 4;
            encode_symbol(
                &mut states[3],
                &lit_enc,
                &mut out_bits,
                self.literals[i + 3],
            )?;
            encode_symbol(
                &mut states[2],
                &lit_enc,
                &mut out_bits,
                self.literals[i + 2],
            )?;
            encode_symbol(
                &mut states[1],
                &lit_enc,
                &mut out_bits,
                self.literals[i + 1],
            )?;
            encode_symbol(&mut states[0], &lit_enc, &mut out_bits, self.literals[i])?;
            out_bits.flush();
        }
        let (lit_payload, literal_bits) = out_bits.finish();
        let nlp = lit_payload.len();
        self.out.extend_from_slice(&lit_payload);

        // --- L/M/D stream ---
        let mut out_bits = FseOut::new();
        let mut l_state = 0u16;
        let mut m_state = 0u16;
        let mut d_state = 0u16;
        let mut i = n_matches;
        while i > 0 {
            i -= 1;
            let d_value = self.d_values[i];
            let ds = d_symbol(d_value);
            let d_nbits = i32::from(D_EXTRA_BITS[ds]);
            let d_bits = u64::from(d_value - D_BASE_VALUE[ds]);
            out_bits.push(d_nbits, d_bits)?;
            encode_symbol(&mut d_state, &d_enc, &mut out_bits, ds as u8)?;

            let m_value = self.m_values[i];
            let ms = m_symbol(m_value);
            let m_nbits = i32::from(M_EXTRA_BITS[ms]);
            let m_bits = u64::from(m_value - M_BASE_VALUE[ms]);
            out_bits.push(m_nbits, m_bits)?;
            encode_symbol(&mut m_state, &m_enc, &mut out_bits, ms as u8)?;

            let l_value = self.l_values[i];
            let ls = l_symbol(l_value);
            let l_nbits = i32::from(L_EXTRA_BITS[ls]);
            let l_bits = u64::from(l_value - L_BASE_VALUE[ls]);
            out_bits.push(l_nbits, l_bits)?;
            encode_symbol(&mut l_state, &l_enc, &mut out_bits, ls as u8)?;

            out_bits.flush();
        }
        let (lmd_bits_payload, lmd_bits) = out_bits.finish();
        let lm = 8 + lmd_bits_payload.len();
        self.out.extend_from_slice(&[0u8; 8]);
        self.out.extend_from_slice(&lmd_bits_payload);

        // --- Pack the V2 header over the placeholder ---
        let n_raw_bytes = m_sum
            .checked_add(l_sum)
            .ok_or_else(|| "LZFSE raw block size overflow".to_string())?;
        let lit_field = u64::try_from(7 + literal_bits)
            .ok()
            .filter(|&v| v <= 7)
            .ok_or_else(|| "LZFSE literal bit count out of range".to_string())?;
        let lmd_field = u64::try_from(7 + lmd_bits)
            .ok()
            .filter(|&v| v <= 7)
            .ok_or_else(|| "LZFSE LMD bit count out of range".to_string())?;
        if nlp >= 1 << 20 || lm >= 1 << 20 || n_literals >= 1 << 20 || n >= 1 << 20 {
            return Err("LZFSE block field exceeds 20-bit header encoding".into());
        }
        let v0 =
            (n_literals as u64) | ((nlp as u64) << 20) | ((n as u64) << 40) | (lit_field << 60);
        let v1 = u64::from(states[0])
            | (u64::from(states[1]) << 10)
            | (u64::from(states[2]) << 20)
            | (u64::from(states[3]) << 30)
            | ((lm as u64) << 40)
            | (lmd_field << 60);
        let v2 = (header_size as u64)
            | (u64::from(l_state) << 32)
            | (u64::from(m_state) << 42)
            | (u64::from(d_state) << 52);
        let hb = &mut self.out[block_start..block_start + 32];
        hb[0..4].copy_from_slice(&MAGIC_V2.to_le_bytes());
        hb[4..8].copy_from_slice(&n_raw_bytes.to_le_bytes());
        hb[8..16].copy_from_slice(&v0.to_le_bytes());
        hb[16..24].copy_from_slice(&v1.to_le_bytes());
        hb[24..32].copy_from_slice(&v2.to_le_bytes());

        self.n_literals = 0;
        self.n_matches = 0;
        Ok(())
    }

    fn encode_base(&mut self) -> Result<(), OmnizipError> {
        let src_end = self.src.len() as i64;
        let src_encode_end = src_end - 8;
        while self.src_encode_i < src_encode_end {
            let pos = self.src_encode_i;
            let pos_us = pos as usize;
            let x = rd4(self.src, pos_us);
            let hash = hash_x(x);
            let h_pos = self.hist_pos[hash];
            let h_val = self.hist_val[hash];
            let new_pos = [pos as i32, h_pos[0], h_pos[1], h_pos[2]];
            let new_val = [x, h_val[0], h_val[1], h_val[2]];

            if pos < self.src_literal {
                self.hist_pos[hash] = new_pos;
                self.hist_val[hash] = new_val;
                self.src_encode_i += 1;
                continue;
            }

            let mut incoming = Match {
                pos,
                ref_: 0,
                length: 0,
            };
            let max_length = (src_end - pos - 8) as u32;
            for k in 0..HASH_WIDTH {
                if h_val[k] ^ x != 0 {
                    continue;
                }
                let refp = i64::from(h_pos[k]);
                if refp + i64::from(D_MAX_ENCODE_VALUE) < pos || refp < 0 {
                    continue;
                }
                let src_ref = refp as usize;
                let src_pos = pos_us;
                let mut length = 4u32;
                while length < max_length {
                    let d = rd8(self.src, src_ref + length as usize)
                        ^ rd8(self.src, src_pos + length as usize);
                    if d == 0 {
                        length += 8;
                        continue;
                    }
                    length += d.trailing_zeros() >> 3;
                    break;
                }
                if length > incoming.length {
                    incoming.length = length;
                    incoming.ref_ = refp;
                }
            }

            if incoming.length == 0 {
                let n_literals = pos - self.src_literal;
                if n_literals > 8 * i64::from(super::L_MAX_VALUE) {
                    if self.pending.length > 0 {
                        let p = self.pending;
                        self.backend_match(&p)?;
                        self.pending = Match::default();
                    } else {
                        self.backend_literals(i64::from(super::L_MAX_VALUE))?;
                    }
                }
                self.hist_pos[hash] = new_pos;
                self.hist_val[hash] = new_val;
                self.src_encode_i += 1;
                continue;
            }

            if incoming.length > MAX_MATCH_LENGTH {
                incoming.length = MAX_MATCH_LENGTH;
            }
            // Expand backwards into the preceding literal run.
            while incoming.pos > self.src_literal
                && incoming.ref_ > 0
                && self.src[(incoming.ref_ - 1) as usize] == self.src[(incoming.pos - 1) as usize]
            {
                incoming.pos -= 1;
                incoming.ref_ -= 1;
            }
            incoming.length += (pos - incoming.pos) as u32;

            if incoming.length >= GOOD_MATCH {
                self.backend_match(&incoming)?;
                self.pending = Match::default();
            } else if self.pending.length == 0 {
                self.pending = incoming;
            } else if self.pending.pos + i64::from(self.pending.length) <= incoming.pos {
                let p = self.pending;
                self.backend_match(&p)?;
                self.pending = incoming;
            } else {
                if incoming.length > self.pending.length {
                    self.backend_match(&incoming)?;
                } else {
                    let p = self.pending;
                    self.backend_match(&p)?;
                }
                self.pending = Match::default();
            }

            self.hist_pos[hash] = new_pos;
            self.hist_val[hash] = new_val;
            self.src_encode_i += 1;
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<(), OmnizipError> {
        if self.pending.length > 0 {
            let p = self.pending;
            self.backend_match(&p)?;
            self.pending = Match::default();
        }
        let l = self.src.len() as i64 - self.src_literal;
        if l > 0 {
            self.backend_literals(l)?;
        }
        self.encode_matches().map_err(map_err)?;
        Ok(())
    }
}

fn emit_raw_block(input: &[u8], out: &mut Vec<u8>) -> Result<(), OmnizipError> {
    let n = u32::try_from(input.len()).map_err(|_| fail("input too large for LZFSE block"))?;
    out.extend_from_slice(&MAGIC_RAW.to_le_bytes());
    out.extend_from_slice(&n.to_le_bytes());
    out.extend_from_slice(input);
    Ok(())
}

fn encode_lzfse_blocks(input: &[u8], out: &mut Vec<u8>) -> Result<(), OmnizipError> {
    let mut encoder = Encoder::new(input, out);
    encoder.encode_base()?;
    encoder.finish()
}

/// Encode one chunk (at most `CHUNK_SIZE` bytes) as LZFSE blocks
/// without the end-of-stream marker.
pub(crate) fn encode_chunk(input: &[u8], out: &mut Vec<u8>) -> Result<(), OmnizipError> {
    if input.is_empty() {
        return Ok(());
    }
    if input.len() < LZVN_MIN_SRC_SIZE {
        return emit_raw_block(input, out);
    }
    if input.len() < LZVN_THRESHOLD {
        let payload = lzvn::encode(input);
        if payload.len() >= input.len() {
            return emit_raw_block(input, out);
        }
        let n_raw = u32::try_from(input.len()).map_err(|_| fail("LZVN raw size overflow"))?;
        let n_payload =
            u32::try_from(payload.len()).map_err(|_| fail("LZVN payload size overflow"))?;
        out.extend_from_slice(&MAGIC_LZVN.to_le_bytes());
        out.extend_from_slice(&n_raw.to_le_bytes());
        out.extend_from_slice(&n_payload.to_le_bytes());
        out.extend_from_slice(&payload);
        return Ok(());
    }
    let mut encoded = Vec::new();
    encode_lzfse_blocks(input, &mut encoded)?;
    // Prefer the compressed block unless it is larger than storing the
    // input uncompressed (8-byte header).
    if encoded.len() >= input.len() + 8 {
        return emit_raw_block(input, out);
    }
    out.extend_from_slice(&encoded);
    Ok(())
}

/// Append the end-of-stream marker.
pub(crate) fn append_eos(out: &mut Vec<u8>) {
    out.extend_from_slice(&MAGIC_END.to_le_bytes());
}

/// Compress a whole input buffer to a complete LZFSE stream.
pub(crate) fn compress_to_vec(input: &[u8]) -> Result<Vec<u8>, OmnizipError> {
    let mut out = Vec::new();
    if !input.is_empty() {
        for chunk in input.chunks(CHUNK_SIZE) {
            encode_chunk(chunk, &mut out)?;
        }
    }
    append_eos(&mut out);
    Ok(out)
}
