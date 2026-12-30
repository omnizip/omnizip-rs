//! Reference-shaped `DoubleFast` parser — port of
//! `ZSTD_compressBlock_doubleFast_noDict_generic`
//! (`zstd_double_fast.c`), the parse shape zstd runs at levels 2-4
//! where the level tables select `Strategy::DoubleFast`.
//!
//! Two hash tables: `hashLong` (8-byte hash, `hash_log`, stored in
//! `MatchState::hash_table`) and `hashSmall` (`min_match`-byte hash,
//! `chain_log`, stored in `MatchState::chain_table`). Positions are
//! ABSOLUTE stream positions (the caller passes
//! `src = &stream[..block_end]`), so both tables persist across blocks
//! exactly like the C match state.
//!
//! The pipeline runs two adjacent positions per iteration (the "double"
//! in DoubleFast): a long 8-byte hash probe at `ip` and a short
//! `min_match`-byte probe, with a repcode check ahead at `ip+1` and a
//! step counter that accelerates over incompressible regions. Only the
//! two primary repeat offsets are tracked (`offset_1`/`offset_2`); the
//! third repeats its wire state through the sequence encoder.

#![forbid(unsafe_code)]
// Variable names mirror the C reference (`idxl0`/`idxs0`, `matchl0`/
// `match_s0`, `hl0`/`hl1`), which clippy's similar-names heuristic flags.
#![allow(clippy::similar_names)]

use crate::zstd::encoder::cparams::CompressionParams;
use crate::zstd::encoder::lazy::count;
use crate::zstd::encoder::match_finder::{MatchState, RawSequence, SeqStore};

/// `kSearchStrength` (`zstd_compress_internal.h`).
const K_SEARCH_STRENGTH: usize = 8;

const PRIME4_BYTES: u32 = 2_654_435_761;
const PRIME5_BYTES: u64 = 889_523_592_379;
const PRIME6_BYTES: u64 = 227_718_039_650_203;
const PRIME7_BYTES: u64 = 58_295_818_150_454_627;
const PRIME8_BYTES: u64 = 0xCF1B_BCDC_B7A5_6463;

#[inline(always)]
fn read32(src: &[u8], pos: usize) -> u32 {
    u32::from_le_bytes(src[pos..][..4].try_into().unwrap())
}

#[inline(always)]
fn read64(src: &[u8], pos: usize) -> u64 {
    u64::from_le_bytes(src[pos..][..8].try_into().unwrap())
}

/// `ZSTD_hashPtr(p, hBits, 8)` of the 8 bytes `v`.
#[inline(always)]
fn hash_long(v: u64, h_bits: u32) -> usize {
    (v.wrapping_mul(PRIME8_BYTES) >> (64 - h_bits)) as usize
}

/// `ZSTD_hashPtr(p, hBits, MLS)` of the first `MLS` (4..=7) bytes of `v`.
#[inline(always)]
fn hash_small<const MLS: usize>(v: u64, h_bits: u32) -> usize {
    match MLS {
        5 => ((v << 24).wrapping_mul(PRIME5_BYTES) >> (64 - h_bits)) as usize,
        6 => ((v << 16).wrapping_mul(PRIME6_BYTES) >> (64 - h_bits)) as usize,
        7 => ((v << 8).wrapping_mul(PRIME7_BYTES) >> (64 - h_bits)) as usize,
        _ => ((v as u32).wrapping_mul(PRIME4_BYTES) >> (32 - h_bits)) as usize,
    }
}

/// Concatenate the pending literals `[anchor..ip)` and push the
/// sequence. The caller updates the anchor.
#[inline(always)]
fn store_sequence(
    src: &[u8],
    seq_store: &mut SeqStore,
    anchor: usize,
    ip: usize,
    offset: u32,
    match_length: usize,
) {
    let run = ip - anchor;
    let literals = &mut seq_store.literals;
    match src.get(anchor..anchor + 16) {
        // Most runs are short: append a fixed 16 bytes and cut back.
        Some(chunk) if run <= 16 => {
            let end = literals.len() + run;
            literals.extend_from_slice(chunk);
            literals.truncate(end);
        }
        _ => literals.extend_from_slice(&src[anchor..ip]),
    }
    seq_store.sequences.push(RawSequence {
        literal_length: run as u32,
        match_length: match_length as u32,
        offset,
    });
}

/// Run the reference `DoubleFast` parser over the block starting at
/// `block_start` in `src` (positions are absolute in the whole stream
/// prefix `src[..block_end]`). Appends literals and sequences to
/// `seq_store`; returns the number of trailing literal bytes.
pub fn compress_block_double_fast_with_prefix(
    src: &[u8],
    block_start: usize,
    seq_store: &mut SeqStore,
    ms: &mut MatchState,
    params: &CompressionParams,
) -> usize {
    // One copy of the loop per hash width, as in the C reference.
    let parse = match params.min_match {
        5 => parse_block::<5>,
        6 => parse_block::<6>,
        0..=4 => parse_block::<4>,
        _ => parse_block::<7>,
    };
    parse(src, block_start, seq_store, ms, params)
}

#[allow(clippy::too_many_lines, clippy::cast_possible_truncation)]
fn parse_block<const MLS: usize>(
    src: &[u8],
    block_start: usize,
    seq_store: &mut SeqStore,
    ms: &mut MatchState,
    params: &CompressionParams,
) -> usize {
    let iend = src.len();
    let ilimit = iend.saturating_sub(8);
    let max_distance = 1u32 << params.window_log;
    let h_bits_l = ms.hash_log;
    let h_bits_s = params.chain_log;
    let k_step_incr = 1usize << K_SEARCH_STRENGTH;

    let mut anchor = block_start;
    let mut ip = block_start + usize::from(block_start == 0);
    let mut offset_1 = seq_store.rep_offsets[0];
    let mut offset_2 = seq_store.rep_offsets[1];
    let mut offset_saved1 = 0u32;
    let mut offset_saved2 = 0u32;

    if ip >= ilimit {
        seq_store
            .literals
            .extend_from_slice(&src[block_start..iend]);
        return iend - block_start;
    }
    seq_store.literals.reserve(iend - block_start + 16);

    // noDict rep clamping: an offset older than the window is unusable.
    {
        let curr = ip as u32;
        let window_low = curr.saturating_sub(max_distance);
        let max_rep = curr - window_low;
        if offset_2 > max_rep {
            offset_saved2 = offset_2;
            offset_2 = 0;
        }
        if offset_1 > max_rep {
            offset_saved1 = offset_1;
            offset_1 = 0;
        }
    }

    // C computes the lowest match index from the block end, so the whole
    // block shares one window bound; matches must be strictly above it.
    let prefix_lowest_index = if (iend as u64) > u64::from(max_distance) {
        (iend as u64 - u64::from(max_distance)) as u32
    } else {
        0
    };
    let prefix_lowest = prefix_lowest_index as usize;

    let long_table = &mut ms.hash_table[..1usize << h_bits_l];
    let small_table = &mut ms.chain_table[..1usize << h_bits_s];

    'outer: loop {
        let mut step = 1usize;
        let mut next_step = ip + k_step_incr;
        let mut ip1 = ip + step;
        if ip1 > ilimit {
            break;
        }

        // The 8 bytes at `ip` serve both hashes and every comparison.
        let mut here = read64(src, ip);
        let mut hl0 = hash_long(here, h_bits_l);
        let mut idxl0 = long_table[hl0];

        // Search until a match is found: (its position, length, and the
        // position it was found from).
        let (match_ip, m_length, curr) = loop {
            let hs0 = hash_small::<MLS>(here, h_bits_s);
            let idxs0 = std::mem::replace(&mut small_table[hs0], ip as u32);
            long_table[hl0] = ip as u32;

            // A table entry is a position already passed, so reading at
            // it is always in bounds. The window check and the compare
            // are therefore one branch.

            // 1. noDict repcode at ip+1 (offset_1).
            let rep_at = ip + 1 - offset_1 as usize;
            if (offset_1 > 0) & (read32(src, rep_at) == (here >> 8) as u32) {
                let length = 4 + count(src, ip + 5, rep_at + 4, iend);
                break (ip + 1, length, ip);
            }

            let next = read64(src, ip1);
            let hl1 = hash_long(next, h_bits_l);
            let idxl1 = long_table[hl1];

            // 2. long match at ip.
            // 3. short match at ip, or a longer long match at ip+1.
            let long_hit = (idxl0 > prefix_lowest_index) & (read64(src, idxl0 as usize) == here);
            if long_hit
                || (idxs0 > prefix_lowest_index) & (read32(src, idxs0 as usize) == here as u32)
            {
                let mut start = ip;
                let mut match_pos;
                let mut length;
                if long_hit {
                    match_pos = idxl0 as usize;
                    length = 8 + count(src, ip + 8, match_pos + 8, iend);
                } else {
                    match_pos = idxs0 as usize;
                    length = 4 + count(src, ip + 4, match_pos + 4, iend);
                    let matchl1 = idxl1 as usize;
                    if idxl1 > prefix_lowest_index && read64(src, matchl1) == next {
                        let l1len = 8 + count(src, ip1 + 8, matchl1 + 8, iend);
                        if l1len > length {
                            start = ip1;
                            length = l1len;
                            match_pos = matchl1;
                        }
                    }
                }
                offset_2 = offset_1;
                offset_1 = (start - match_pos) as u32;
                while start > anchor
                    && match_pos > prefix_lowest
                    && src[start - 1] == src[match_pos - 1]
                {
                    start -= 1;
                    match_pos -= 1;
                    length += 1;
                }
                if step < 4 {
                    long_table[hl1] = ip1 as u32;
                }
                break (start, length, ip);
            }

            // 4. advance the two-position pipeline.
            if ip1 >= next_step {
                step += 1;
                next_step += k_step_incr;
            }
            ip = ip1;
            ip1 += step;
            here = next;
            hl0 = hl1;
            idxl0 = idxl1;
            if ip1 > ilimit {
                break 'outer;
            }
        };

        store_sequence(src, seq_store, anchor, match_ip, offset_1, m_length);
        ip = match_ip + m_length;
        anchor = ip;
        if ip > ilimit {
            continue;
        }

        // Complementary insertion: one position from the start of the
        // match (curr + 2) and the last two positions of the match.
        let early = curr + 2;
        let early_bytes = read64(src, early);
        long_table[hash_long(early_bytes, h_bits_l)] = early as u32;
        long_table[hash_long(read64(src, ip - 2), h_bits_l)] = (ip - 2) as u32;
        small_table[hash_small::<MLS>(early_bytes, h_bits_s)] = early as u32;
        small_table[hash_small::<MLS>(read64(src, ip - 1), h_bits_s)] = (ip - 1) as u32;

        // Immediate `offset_2` repcode chain.
        while ip <= ilimit && offset_2 > 0 {
            let bytes = read64(src, ip);
            let rep_at = ip - offset_2 as usize;
            if read32(src, rep_at) != bytes as u32 {
                break;
            }
            let r_length = 4 + count(src, ip + 4, rep_at + 4, iend);
            // The promoted offset (`offset_1` after the swap) is the one
            // the repcode-1 sequence uses.
            std::mem::swap(&mut offset_1, &mut offset_2);
            small_table[hash_small::<MLS>(bytes, h_bits_s)] = ip as u32;
            long_table[hash_long(bytes, h_bits_l)] = ip as u32;
            store_sequence(src, seq_store, anchor, ip, offset_1, r_length);
            ip += r_length;
            anchor = ip;
        }
    }

    // Cleanup: restore saved offsets (C's `_cleanup`).
    offset_saved2 = if offset_saved1 != 0 && offset_1 != 0 {
        offset_saved1
    } else {
        offset_saved2
    };
    seq_store.rep_offsets[0] = if offset_1 != 0 {
        offset_1
    } else {
        offset_saved1
    };
    seq_store.rep_offsets[1] = if offset_2 != 0 {
        offset_2
    } else {
        offset_saved2
    };

    if anchor < iend {
        seq_store.literals.extend_from_slice(&src[anchor..iend]);
    }
    iend - anchor
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hashes_stay_in_range() {
        let src = b"abcdefgh12345678";
        for pos in 0..8 {
            let v = read64(src, pos);
            assert!(hash_long(v, 12) < (1 << 12));
            assert!(hash_small::<4>(v, 12) < (1 << 12));
            assert!(hash_small::<5>(v, 12) < (1 << 12));
            assert!(hash_small::<6>(v, 12) < (1 << 12));
            assert!(hash_small::<7>(v, 12) < (1 << 12));
        }
    }

    fn roundtrip(data: &[u8], level: u8) {
        let z = crate::zstd::encoder::block::encode_frame_compressed(data, level).unwrap();
        let back = crate::zstd::decompress(&z, 0).unwrap();
        assert_eq!(back, data, "level {level}");
    }

    #[test]
    fn double_fast_levels_roundtrip() {
        for level in [2u8, 3, 4] {
            roundtrip(
                &b"hello hello hello hello world world world 1234567890".repeat(50),
                level,
            );
        }
    }

    #[test]
    fn double_fast_handles_bounded_work_fixtures() {
        // Bounded-work fixtures (CLAUDE.md Invariant 1): all-zero and
        // long-period periodic content must terminate quickly.
        for level in [3u8, 4] {
            roundtrip(&vec![0u8; 300_000], level);
            let period: Vec<u8> = (0..7000u32).map(|i| (i % 251) as u8).collect();
            let periodic = period.repeat(50);
            roundtrip(&periodic, level);
        }
    }
}
