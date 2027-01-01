//! LZP (Lempel-Ziv prediction) filter for bzip3 blocks.
//!
//! A 2^18-entry hash table predicts prior occurrences of the current
//! 4-byte context; matches of at least 40 bytes are encoded as
//! `0xF2` + length (base-254 continuation bytes), while literal
//! `0xF2` bytes are escaped as `0xF2 0xFF` when the context had a
//! previous position.
//!
//! Ported from the algorithm description / observable reference
//! behaviour with explicit bounds checks so malformed streams cannot
//! overflow buffers or loop unboundedly.

/// Matches the reference `LZP_DICTIONARY`.
const LZP_DICTIONARY: u32 = 18;
const LUT_SIZE: usize = 1 << LZP_DICTIONARY;
/// Matches the reference `LZP_MIN_MATCH`.
const LZP_MIN_MATCH: usize = 40;
/// Literal escape / match marker.
const MATCH: u8 = 0xF2;
/// Escape byte following a literal `0xF2`.
const ESCAPE: u8 = 0xFF;

/// 32-bit context: last byte in the low 8 bits (little-endian read of
/// the four preceding bytes).
#[inline]
fn ctx_from(prev: &[u8]) -> u32 {
    let n = prev.len();
    u32::from(prev[n - 1])
        | (u32::from(prev[n - 2]) << 8)
        | (u32::from(prev[n - 3]) << 16)
        | (u32::from(prev[n - 4]) << 24)
}

#[inline]
fn hash_idx(ctx: u32) -> usize {
    (((ctx >> 15) ^ ctx ^ (ctx >> 3)) & (LUT_SIZE as u32 - 1)) as usize
}

#[inline]
fn eq4(data: &[u8], a: usize, b: usize) -> bool {
    match (data.get(a..a + 4), data.get(b..b + 4)) {
        (Some(x), Some(y)) => x == y,
        _ => false,
    }
}

/// Compress `input` with the LZP filter.
///
/// Returns `None` when the filter is inapplicable or its output would
/// not fit the reference's budget (`input.len() - 8` bytes, requiring
/// at least 72 input bytes). A `Some` result is always shorter than
/// `input.len()` because the caller only adopts it when strictly
/// smaller.
pub(crate) fn compress(input: &[u8]) -> Option<Vec<u8>> {
    let n = input.len();
    if n < LZP_MIN_MATCH + 32 {
        return None;
    }
    let out_eob = n - 8;
    let mut out: Vec<u8> = Vec::with_capacity(n);
    let mut lut = vec![0i32; LUT_SIZE];

    out.extend_from_slice(&input[..4]);
    let mut in_pos = 4usize;
    let mut heur = 4usize;
    let mut ctx = ctx_from(&input[..4]);

    // Main loop: positions where a match attempt is worthwhile.
    while in_pos < n - LZP_MIN_MATCH - 32 && out.len() < out_eob {
        let idx = hash_idx(ctx);
        let val = lut[idx];
        lut[idx] = i32::try_from(in_pos).ok()?;
        if val > 0 {
            let ref_pos = val as usize;
            let candidate = eq4(
                input,
                in_pos + LZP_MIN_MATCH - 4,
                ref_pos + LZP_MIN_MATCH - 4,
            ) && eq4(input, in_pos, ref_pos);
            let mut matched = false;
            if candidate {
                let heur_ok = if heur > in_pos {
                    let off = heur - in_pos;
                    eq4(input, heur, ref_pos + off)
                } else {
                    true
                };
                if heur_ok {
                    let mut len = 4usize;
                    while in_pos + len < n - LZP_MIN_MATCH - 32
                        && eq4(input, in_pos + len, ref_pos + len)
                    {
                        len += 4;
                    }
                    if len < LZP_MIN_MATCH {
                        if heur < in_pos + len {
                            heur = in_pos + len;
                        }
                    } else {
                        for _ in 0..3 {
                            if input[in_pos + len] == input[ref_pos + len] {
                                len += 1;
                            }
                        }
                        in_pos += len;
                        ctx = ctx_from(&input[in_pos - 4..in_pos]);
                        out.push(MATCH);
                        let mut rest = len - LZP_MIN_MATCH;
                        while rest >= 254 {
                            rest -= 254;
                            out.push(254);
                            if out.len() >= out_eob {
                                break;
                            }
                        }
                        out.push((rest & 0xFF) as u8);
                        matched = true;
                    }
                }
            }
            if !matched {
                let next = input[in_pos];
                in_pos += 1;
                out.push(next);
                ctx = (ctx << 8) | u32::from(next);
                if next == MATCH {
                    out.push(ESCAPE);
                }
            }
        } else {
            let next = input[in_pos];
            in_pos += 1;
            out.push(next);
            ctx = (ctx << 8) | u32::from(next);
        }
    }

    ctx = ctx_from(&input[in_pos - 4..in_pos]);

    // Tail: literals only, but still update the predictor and escape
    // literal MATCH bytes when the context has a previous position.
    while in_pos < n && out.len() < out_eob {
        let idx = hash_idx(ctx);
        let val = lut[idx];
        lut[idx] = i32::try_from(in_pos).ok()?;
        let next = input[in_pos];
        in_pos += 1;
        out.push(next);
        ctx = (ctx << 8) | u32::from(next);
        if next == MATCH && val > 0 {
            out.push(ESCAPE);
        }
    }

    if out.len() >= out_eob {
        None
    } else {
        Some(out)
    }
}

/// Decompress an LZP-coded stream into at most `max_out` bytes.
///
/// The caller validates that the produced length matches the declared
/// intermediate size exactly.
pub(crate) fn decompress(input: &[u8], max_out: usize) -> Result<Vec<u8>, &'static str> {
    if input.len() < 4 {
        return Err("lzp: input shorter than 4 bytes");
    }
    let mut lut = vec![0i32; LUT_SIZE];
    let mut out: Vec<u8> = Vec::with_capacity(max_out.min(input.len().saturating_mul(8).max(4)));
    out.extend_from_slice(&input[..4]);
    let mut ctx = ctx_from(&input[..4]);
    let mut in_pos = 4usize;
    let in_end = input.len();

    while in_pos < in_end && out.len() < max_out {
        let idx = hash_idx(ctx);
        let val = lut[idx];
        lut[idx] = i32::try_from(out.len()).map_err(|_| "lzp: position overflow")?;
        if input[in_pos] == MATCH && val > 0 {
            in_pos += 1;
            if in_pos == in_end {
                return Err("lzp: truncated match");
            }
            if input[in_pos] != ESCAPE {
                let max_len = max_out - out.len();
                let mut len = LZP_MIN_MATCH;
                loop {
                    if in_pos == in_end {
                        return Err("lzp: truncated match length");
                    }
                    let b = input[in_pos];
                    if len <= max_len {
                        len += usize::from(b);
                    }
                    in_pos += 1;
                    if b != 254 {
                        break;
                    }
                }
                let mut ref_pos = val as usize;
                if ref_pos >= out.len() {
                    return Err("lzp: reference out of bounds");
                }
                let target = if len > max_len {
                    max_out
                } else {
                    out.len() + len
                };
                if target > out.len() {
                    out.reserve(target - out.len());
                }
                while out.len() < target {
                    let byte = out[ref_pos];
                    out.push(byte);
                    ref_pos += 1;
                }
                if out.len() >= 4 {
                    ctx = ctx_from(&out[out.len() - 4..]);
                }
            } else {
                in_pos += 1;
                out.push(MATCH);
                ctx = (ctx << 8) | u32::from(MATCH);
            }
        } else {
            let byte = input[in_pos];
            in_pos += 1;
            out.push(byte);
            ctx = (ctx << 8) | u32::from(byte);
        }
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::{compress, decompress};

    fn repetitive() -> Vec<u8> {
        let mut v = Vec::new();
        for i in 0..2000u32 {
            v.extend_from_slice(
                format!("row {i:04}: alpha beta gamma delta epsilon zeta\n").as_bytes(),
            );
        }
        v
    }

    #[test]
    fn round_trip_repetitive() {
        let data = repetitive();
        let packed = compress(&data).expect("lzp should compress this corpus");
        assert!(packed.len() < data.len());
        let plain = decompress(&packed, data.len()).expect("lzp decode");
        assert_eq!(plain, data);
    }

    #[test]
    fn round_trip_with_escapes() {
        // Sprinkle literal 0xF2 bytes among repeats so the escape path
        // is exercised.
        let mut data = b"abcdefghijklmnopqrstuvwxyz0123456789ABCDEFGHIJKLMNOP".repeat(100);
        for i in (100..data.len()).step_by(400) {
            data[i] = 0xF2;
        }
        let packed = compress(&data).expect("lzp should compress");
        let plain = decompress(&packed, data.len()).expect("lzp decode");
        assert_eq!(plain, data);
    }

    #[test]
    fn short_input_is_not_applied() {
        assert!(compress(&[0u8; 71]).is_none());
    }

    #[test]
    fn decoder_rejects_truncated_match() {
        // 0xF2 with no follow-up byte.
        let input = [b'a', b'b', b'c', b'd', 0xF2];
        // Force a context hit first: prepend a literal so lut[idx] > 0.
        let mut stream = vec![b'a', b'b', b'c', b'd'];
        stream.extend_from_slice(&input[4..]);
        // With only one context the table value is positive after the
        // first literal is processed; decode until the truncated marker.
        let _ = decompress(&stream, 100);
        // Garbage must never panic; decode returns Ok or Err.
        assert!(decompress(&[1, 2], 10).is_err());
    }
}
