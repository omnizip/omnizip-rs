//! LZFSE container and block decoder.
//!
//! Parses the block-framed LZFSE stream (`bvx-`, `bvx1`, `bvx2`, `bvxn`,
//! `bvx$`) and decodes compressed blocks using the FSE literal/LMD
//! tables and the LZVN sub-codec. Pure safe Rust port of the Apple
//! reference decoder (`lzfse_decode_base.c`, `lzfse_decode.c`).

#![forbid(unsafe_code)]

use super::fse::{
    build_literal_decoder, build_value_decoder, decode_freq_table, decode_literal, decode_value,
    FseIn, D_BASE_VALUE, D_EXTRA_BITS, D_STATES, D_SYMBOLS, LITERAL_STATES, LITERAL_SYMBOLS,
    L_BASE_VALUE, L_EXTRA_BITS, L_STATES, L_SYMBOLS, M_BASE_VALUE, M_EXTRA_BITS, M_STATES,
    M_SYMBOLS,
};
use super::lzvn;
use super::{
    LITERALS_PER_BLOCK, MAGIC_LZVN, MAGIC_RAW, MAGIC_V1, MAGIC_V2, MATCHES_PER_BLOCK,
    MAX_LITERAL_BUFFER,
};
use crate::codecs::{CodecId, OmnizipError};

const V1_HEADER_SIZE: usize = 772;
const V2_FIXED_HEADER_SIZE: usize = 32;

fn fail(reason: impl Into<String>) -> OmnizipError {
    OmnizipError::DecodeFailed {
        codec: CodecId::LZFSE,
        reason: reason.into(),
    }
}

fn le_u16(b: &[u8], off: usize) -> Result<u16, OmnizipError> {
    let s = b
        .get(off..off + 2)
        .ok_or_else(|| fail("truncated LZFSE header"))?;
    Ok(u16::from_le_bytes([s[0], s[1]]))
}

fn le_u32(b: &[u8], off: usize) -> Result<u32, OmnizipError> {
    let s = b
        .get(off..off + 4)
        .ok_or_else(|| fail("truncated LZFSE header"))?;
    Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn le_i32(b: &[u8], off: usize) -> Result<i32, OmnizipError> {
    Ok(le_u32(b, off)? as i32)
}

fn le_u64(b: &[u8], off: usize) -> Result<u64, OmnizipError> {
    let s = b
        .get(off..off + 8)
        .ok_or_else(|| fail("truncated LZFSE header"))?;
    let mut a = [0u8; 8];
    a.copy_from_slice(s);
    Ok(u64::from_le_bytes(a))
}

fn ensure_room(out_len: usize, add: usize, max_output: Option<usize>) -> Result<(), OmnizipError> {
    let total = out_len
        .checked_add(add)
        .ok_or_else(|| fail("LZFSE output size overflow"))?;
    if let Some(max) = max_output {
        if total > max {
            return Err(fail(format!(
                "LZFSE output exceeds limit ({total} > {max} bytes)"
            )));
        }
    }
    Ok(())
}

struct BlockHeader {
    n_raw_bytes: usize,
    n_literals: usize,
    n_matches: usize,
    n_literal_payload_bytes: usize,
    n_lmd_payload_bytes: usize,
    literal_bits: i32,
    literal_state: [u16; 4],
    lmd_bits: i32,
    l_state: u16,
    m_state: u16,
    d_state: u16,
    l_freq: Vec<u16>,
    m_freq: Vec<u16>,
    d_freq: Vec<u16>,
    literal_freq: Vec<u16>,
}

fn parse_v1_header(input: &[u8], block_start: usize) -> Result<BlockHeader, OmnizipError> {
    let end = block_start
        .checked_add(V1_HEADER_SIZE)
        .ok_or_else(|| fail("LZFSE header offset overflow"))?;
    let b = input
        .get(block_start..end)
        .ok_or_else(|| fail("truncated LZFSE V1 block header"))?;
    let mut l_freq = Vec::with_capacity(L_SYMBOLS);
    for i in 0..L_SYMBOLS {
        l_freq.push(le_u16(b, 50 + 2 * i)?);
    }
    let mut m_freq = Vec::with_capacity(M_SYMBOLS);
    for i in 0..M_SYMBOLS {
        m_freq.push(le_u16(b, 90 + 2 * i)?);
    }
    let mut d_freq = Vec::with_capacity(D_SYMBOLS);
    for i in 0..D_SYMBOLS {
        d_freq.push(le_u16(b, 130 + 2 * i)?);
    }
    let mut literal_freq = Vec::with_capacity(LITERAL_SYMBOLS);
    for i in 0..LITERAL_SYMBOLS {
        literal_freq.push(le_u16(b, 258 + 2 * i)?);
    }
    let mut literal_state = [0u16; 4];
    for (i, slot) in literal_state.iter_mut().enumerate() {
        *slot = le_u16(b, 32 + 2 * i)?;
    }
    Ok(BlockHeader {
        n_raw_bytes: le_u32(b, 4)? as usize,
        n_literals: le_u32(b, 12)? as usize,
        n_matches: le_u32(b, 16)? as usize,
        n_literal_payload_bytes: le_u32(b, 20)? as usize,
        n_lmd_payload_bytes: le_u32(b, 24)? as usize,
        literal_bits: le_i32(b, 28)?,
        literal_state,
        lmd_bits: le_i32(b, 40)?,
        l_state: le_u16(b, 44)?,
        m_state: le_u16(b, 46)?,
        d_state: le_u16(b, 48)?,
        l_freq,
        m_freq,
        d_freq,
        literal_freq,
    })
}

fn parse_v2_header(input: &[u8], block_start: usize) -> Result<(BlockHeader, usize), OmnizipError> {
    let fixed_end = block_start
        .checked_add(V2_FIXED_HEADER_SIZE)
        .ok_or_else(|| fail("LZFSE header offset overflow"))?;
    if fixed_end > input.len() {
        return Err(fail("truncated LZFSE V2 block header"));
    }
    let n_raw_bytes = le_u32(input, block_start + 4)? as usize;
    let v0 = le_u64(input, block_start + 8)?;
    let v1 = le_u64(input, block_start + 16)?;
    let v2 = le_u64(input, block_start + 24)?;
    let header_size = (v2 & 0xffff_ffff) as usize;
    if header_size < V2_FIXED_HEADER_SIZE {
        return Err(fail("LZFSE V2 header size smaller than fixed header"));
    }
    let header_end = block_start
        .checked_add(header_size)
        .ok_or_else(|| fail("LZFSE V2 header size overflow"))?;
    if header_end > input.len() {
        return Err(fail("truncated LZFSE V2 block header"));
    }
    let freq_bytes = &input[block_start + V2_FIXED_HEADER_SIZE..header_end];
    let freq = decode_freq_table(freq_bytes).map_err(fail)?;
    if freq.len() != L_SYMBOLS + M_SYMBOLS + D_SYMBOLS + LITERAL_SYMBOLS {
        return Err(fail("LZFSE frequency table has wrong length"));
    }
    let l_freq = freq[..L_SYMBOLS].to_vec();
    let m_freq = freq[L_SYMBOLS..L_SYMBOLS + M_SYMBOLS].to_vec();
    let d_start = L_SYMBOLS + M_SYMBOLS;
    let d_freq = freq[d_start..d_start + D_SYMBOLS].to_vec();
    let literal_freq = freq[d_start + D_SYMBOLS..].to_vec();
    let mut literal_state = [0u16; 4];
    for (i, slot) in literal_state.iter_mut().enumerate() {
        *slot = ((v1 >> (10 * i)) & 0x3ff) as u16;
    }
    let header = BlockHeader {
        n_raw_bytes,
        n_literals: (v0 & 0xf_ffff) as usize,
        n_literal_payload_bytes: ((v0 >> 20) & 0xf_ffff) as usize,
        n_matches: ((v0 >> 40) & 0xf_ffff) as usize,
        literal_bits: ((v0 >> 60) & 7) as i32 - 7,
        literal_state,
        n_lmd_payload_bytes: ((v1 >> 40) & 0xf_ffff) as usize,
        lmd_bits: ((v1 >> 60) & 7) as i32 - 7,
        l_state: ((v2 >> 32) & 0x3ff) as u16,
        m_state: ((v2 >> 42) & 0x3ff) as u16,
        d_state: ((v2 >> 52) & 0x3ff) as u16,
        l_freq,
        m_freq,
        d_freq,
        literal_freq,
    };
    Ok((header, header_size))
}

fn check_header(h: &BlockHeader) -> Result<(), OmnizipError> {
    if h.n_literals > LITERALS_PER_BLOCK {
        return Err(fail("LZFSE block literal count out of range"));
    }
    if h.n_matches > MATCHES_PER_BLOCK {
        return Err(fail("LZFSE block match count out of range"));
    }
    for (i, &s) in h.literal_state.iter().enumerate() {
        if usize::from(s) >= LITERAL_STATES {
            return Err(fail(format!(
                "LZFSE literal FSE initial state {i} out of range"
            )));
        }
    }
    if usize::from(h.l_state) >= L_STATES
        || usize::from(h.m_state) >= M_STATES
        || usize::from(h.d_state) >= D_STATES
    {
        return Err(fail("LZFSE L/M/D FSE initial state out of range"));
    }
    let sums = [
        (
            "L",
            h.l_freq.iter().map(|&f| usize::from(f)).sum::<usize>(),
            L_STATES,
        ),
        (
            "M",
            h.m_freq.iter().map(|&f| usize::from(f)).sum::<usize>(),
            M_STATES,
        ),
        (
            "D",
            h.d_freq.iter().map(|&f| usize::from(f)).sum::<usize>(),
            D_STATES,
        ),
        (
            "literal",
            h.literal_freq
                .iter()
                .map(|&f| usize::from(f))
                .sum::<usize>(),
            LITERAL_STATES,
        ),
    ];
    for (name, sum, states) in sums {
        if sum > states {
            return Err(fail(format!(
                "LZFSE {name} frequency table sums to {sum}, exceeding {states} states"
            )));
        }
    }
    Ok(())
}

fn decode_compressed_block(
    input: &[u8],
    block_start: usize,
    magic: u32,
    out: &mut Vec<u8>,
    max_output: Option<usize>,
) -> Result<usize, OmnizipError> {
    let (header, header_size) = if magic == MAGIC_V1 {
        (parse_v1_header(input, block_start)?, V1_HEADER_SIZE)
    } else {
        parse_v2_header(input, block_start)?
    };
    check_header(&header)?;

    let payload_start = block_start
        .checked_add(header_size)
        .ok_or_else(|| fail("LZFSE block offset overflow"))?;
    let literal_end = payload_start
        .checked_add(header.n_literal_payload_bytes)
        .ok_or_else(|| fail("LZFSE block length overflow"))?;
    let lmd_end = literal_end
        .checked_add(header.n_lmd_payload_bytes)
        .ok_or_else(|| fail("LZFSE block length overflow"))?;
    if lmd_end > input.len() {
        return Err(fail("truncated LZFSE compressed block payload"));
    }
    ensure_room(out.len(), header.n_raw_bytes, max_output)?;

    // --- Literal FSE streams (four interleaved states) ---
    let literal_table = build_literal_decoder(&header.literal_freq).map_err(fail)?;
    let mut in_lit = FseIn::init(input, header.literal_bits, literal_end, 0).map_err(fail)?;
    let mut literals = vec![0u8; MAX_LITERAL_BUFFER];
    let states = &mut header.literal_state.clone();
    let mut i = 0usize;
    while i < header.n_literals {
        in_lit.flush().map_err(fail)?;
        for k in 0..4 {
            let slot = i + k;
            if slot >= literals.len() {
                return Err(fail("LZFSE literal buffer overflow"));
            }
            literals[slot] =
                decode_literal(&mut states[k], &literal_table, &mut in_lit).map_err(fail)?;
        }
        i += 4;
    }

    // --- L/M/D FSE stream ---
    let l_base: Vec<i32> = L_BASE_VALUE.iter().map(|&v| v as i32).collect();
    let m_base: Vec<i32> = M_BASE_VALUE.iter().map(|&v| v as i32).collect();
    let d_base: Vec<i32> = D_BASE_VALUE.iter().map(|&v| v as i32).collect();
    let l_table =
        build_value_decoder(L_STATES, &header.l_freq, &L_EXTRA_BITS, &l_base).map_err(fail)?;
    let m_table =
        build_value_decoder(M_STATES, &header.m_freq, &M_EXTRA_BITS, &m_base).map_err(fail)?;
    let d_table =
        build_value_decoder(D_STATES, &header.d_freq, &D_EXTRA_BITS, &d_base).map_err(fail)?;

    let mut in_lmd = FseIn::init(input, header.lmd_bits, lmd_end, literal_end).map_err(fail)?;
    let mut l_state = header.l_state;
    let mut m_state = header.m_state;
    let mut d_state = header.d_state;
    let mut lit_pos = 0usize;
    let mut d_value: i64 = -1;
    let block_out_start = out.len();

    for _ in 0..header.n_matches {
        in_lmd.flush().map_err(fail)?;
        let l = decode_value(&mut l_state, &l_table, &mut in_lmd).map_err(fail)?;
        let m = decode_value(&mut m_state, &m_table, &mut in_lmd).map_err(fail)?;
        let new_d = decode_value(&mut d_state, &d_table, &mut in_lmd).map_err(fail)?;
        if new_d != 0 {
            d_value = i64::from(new_d);
        }
        let l_us = usize::try_from(l).map_err(|_| fail("negative L value"))?;
        let m_us = usize::try_from(m).map_err(|_| fail("negative M value"))?;
        let lit_end_pos = lit_pos
            .checked_add(l_us)
            .ok_or_else(|| fail("LZFSE literal length overflow"))?;
        if lit_end_pos > header.n_literals || lit_end_pos > literals.len() {
            return Err(fail("LZFSE literal length exceeds block literal count"));
        }
        if d_value <= 0 {
            return Err(fail("invalid LZFSE match distance"));
        }
        let d_us = usize::try_from(d_value).map_err(|_| fail("match distance out of range"))?;
        let after_lit = out
            .len()
            .checked_add(l_us)
            .ok_or_else(|| fail("LZFSE output size overflow"))?;
        if d_us > after_lit {
            return Err(fail("LZFSE match distance before output start"));
        }
        let total_add = l_us
            .checked_add(m_us)
            .ok_or_else(|| fail("LZFSE match length overflow"))?;
        ensure_room(out.len(), total_add, max_output)?;
        out.extend_from_slice(&literals[lit_pos..lit_end_pos]);
        lit_pos = lit_end_pos;
        for _ in 0..m_us {
            let src_idx = out.len() - d_us;
            let b = out[src_idx];
            out.push(b);
        }
    }

    let produced = out.len() - block_out_start;
    if produced != header.n_raw_bytes {
        return Err(fail(format!(
            "LZFSE block output size mismatch: header declares {}, decoded {produced}",
            header.n_raw_bytes
        )));
    }
    Ok(lmd_end)
}

/// Length in bytes of the block starting at `input[0]`, if the whole
/// block is present. Returns `Ok(None)` when more bytes are needed.
pub(crate) fn block_prefix_len(input: &[u8]) -> Result<Option<usize>, String> {
    if input.len() < 4 {
        return Ok(None);
    }
    let magic = u32::from_le_bytes([input[0], input[1], input[2], input[3]]);
    match magic {
        super::MAGIC_END => Ok(Some(4)),
        MAGIC_RAW => {
            if input.len() < 8 {
                return Ok(None);
            }
            let n = u32::from_le_bytes([input[4], input[5], input[6], input[7]]) as usize;
            let total = 8usize
                .checked_add(n)
                .ok_or_else(|| "LZFSE raw block length overflow".to_string())?;
            if input.len() < total {
                Ok(None)
            } else {
                Ok(Some(total))
            }
        }
        MAGIC_LZVN => {
            if input.len() < 12 {
                return Ok(None);
            }
            let n = u32::from_le_bytes([input[8], input[9], input[10], input[11]]) as usize;
            let total = 12usize
                .checked_add(n)
                .ok_or_else(|| "LZFSE LZVN block length overflow".to_string())?;
            if input.len() < total {
                Ok(None)
            } else {
                Ok(Some(total))
            }
        }
        MAGIC_V1 => {
            if input.len() < V1_HEADER_SIZE {
                return Ok(None);
            }
            let nlp = u32::from_le_bytes([input[20], input[21], input[22], input[23]]) as usize;
            let nlmd = u32::from_le_bytes([input[24], input[25], input[26], input[27]]) as usize;
            let total = V1_HEADER_SIZE
                .checked_add(nlp)
                .and_then(|v| v.checked_add(nlmd))
                .ok_or_else(|| "LZFSE V1 block length overflow".to_string())?;
            if input.len() < total {
                Ok(None)
            } else {
                Ok(Some(total))
            }
        }
        MAGIC_V2 => {
            if input.len() < V2_FIXED_HEADER_SIZE {
                return Ok(None);
            }
            let hs = u32::from_le_bytes([input[24], input[25], input[26], input[27]]) as usize;
            if hs < V2_FIXED_HEADER_SIZE {
                return Err("LZFSE V2 header size smaller than fixed header".into());
            }
            let v0 = u64::from_le_bytes([
                input[8], input[9], input[10], input[11], input[12], input[13], input[14],
                input[15],
            ]);
            let v1 = u64::from_le_bytes([
                input[16], input[17], input[18], input[19], input[20], input[21], input[22],
                input[23],
            ]);
            let nlp = ((v0 >> 20) & 0xf_ffff) as usize;
            let nlmd = ((v1 >> 40) & 0xf_ffff) as usize;
            let total = hs
                .checked_add(nlp)
                .and_then(|v| v.checked_add(nlmd))
                .ok_or_else(|| "LZFSE V2 block length overflow".to_string())?;
            if input.len() < total {
                Ok(None)
            } else {
                Ok(Some(total))
            }
        }
        other => Err(format!("invalid LZFSE block magic 0x{other:08X}")),
    }
}

/// Decode one complete block slice (starting with its magic, exactly
/// the length returned by [`block_prefix_len`]) into `out`. Returns
/// `true` when the block is the `bvx$` end-of-stream marker.
pub(crate) fn decode_block_slice(
    block: &[u8],
    out: &mut Vec<u8>,
    max_output: Option<usize>,
) -> Result<bool, OmnizipError> {
    if block.len() < 4 {
        return Err(fail("truncated LZFSE block"));
    }
    let magic = u32::from_le_bytes([block[0], block[1], block[2], block[3]]);
    match magic {
        super::MAGIC_END => Ok(true),
        MAGIC_RAW => {
            if block.len() < 8 {
                return Err(fail("truncated LZFSE uncompressed block header"));
            }
            let n_raw = le_u32(block, 4)? as usize;
            if block.len() != 8 + n_raw {
                return Err(fail("LZFSE uncompressed block length mismatch"));
            }
            ensure_room(out.len(), n_raw, max_output)?;
            out.extend_from_slice(&block[8..]);
            Ok(false)
        }
        MAGIC_LZVN => {
            if block.len() < 12 {
                return Err(fail("truncated LZFSE LZVN block header"));
            }
            let n_raw = le_u32(block, 4)? as usize;
            let n_payload = le_u32(block, 8)? as usize;
            if block.len() != 12 + n_payload {
                return Err(fail("LZFSE LZVN block length mismatch"));
            }
            ensure_room(out.len(), n_raw, max_output)?;
            lzvn::decode_block(&block[12..], n_raw, out).map_err(fail)?;
            Ok(false)
        }
        MAGIC_V1 | MAGIC_V2 => {
            let end = decode_compressed_block(block, 0, magic, out, max_output)?;
            if end != block.len() {
                return Err(fail("LZFSE compressed block length mismatch"));
            }
            Ok(false)
        }
        other => Err(fail(format!("invalid LZFSE block magic 0x{other:08X}"))),
    }
}

/// Decode a complete LZFSE stream from `input`, appending to a fresh
/// output vector. Stops at the `bvx$` end-of-stream marker (bytes after
/// it are ignored, matching the reference decoder). `max_output`, when
/// set, caps the decoded size.
pub(crate) fn decompress_stream(
    input: &[u8],
    max_output: Option<usize>,
) -> Result<Vec<u8>, OmnizipError> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    let mut saw_eos = false;
    while pos < input.len() {
        if pos + 4 > input.len() {
            return Err(fail("truncated LZFSE block magic"));
        }
        let magic =
            u32::from_le_bytes([input[pos], input[pos + 1], input[pos + 2], input[pos + 3]]);
        match magic {
            super::MAGIC_END => {
                saw_eos = true;
                break;
            }
            MAGIC_RAW => {
                let hdr_end = pos + 8;
                if hdr_end > input.len() {
                    return Err(fail("truncated LZFSE uncompressed block header"));
                }
                let n_raw = le_u32(input, pos + 4)? as usize;
                let data_end = hdr_end
                    .checked_add(n_raw)
                    .ok_or_else(|| fail("LZFSE raw block length overflow"))?;
                if data_end > input.len() {
                    return Err(fail("truncated LZFSE uncompressed block"));
                }
                ensure_room(out.len(), n_raw, max_output)?;
                out.extend_from_slice(&input[hdr_end..data_end]);
                pos = data_end;
            }
            MAGIC_LZVN => {
                let hdr_end = pos + 12;
                if hdr_end > input.len() {
                    return Err(fail("truncated LZFSE LZVN block header"));
                }
                let n_raw = le_u32(input, pos + 4)? as usize;
                let n_payload = le_u32(input, pos + 8)? as usize;
                let payload_end = hdr_end
                    .checked_add(n_payload)
                    .ok_or_else(|| fail("LZFSE LZVN payload length overflow"))?;
                if payload_end > input.len() {
                    return Err(fail("truncated LZFSE LZVN block"));
                }
                ensure_room(out.len(), n_raw, max_output)?;
                lzvn::decode_block(&input[hdr_end..payload_end], n_raw, &mut out).map_err(fail)?;
                pos = payload_end;
            }
            MAGIC_V1 | MAGIC_V2 => {
                pos = decode_compressed_block(input, pos, magic, &mut out, max_output)?;
            }
            other => {
                return Err(fail(format!("invalid LZFSE block magic 0x{other:08X}")));
            }
        }
    }
    if !saw_eos {
        return Err(fail("LZFSE stream ended without end-of-stream marker"));
    }
    Ok(out)
}
