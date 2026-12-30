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

#[inline]
fn read32(src: &[u8], pos: usize) -> u32 {
    u32::from_le_bytes(src[pos..pos + 4].try_into().unwrap())
}

#[inline]
fn read64(src: &[u8], pos: usize) -> u64 {
    u64::from_le_bytes(src[pos..pos + 8].try_into().unwrap())
}

/// `ZSTD_hashPtr(p, hBits, 8)`.
#[inline]
fn hash_long(src: &[u8], pos: usize, h_bits: u32) -> usize {
    (read64(src, pos).wrapping_mul(PRIME8_BYTES) >> (64 - h_bits)) as usize
}

/// `ZSTD_hashPtr(p, hBits, mls)` for `mls` in 4..=7.
#[inline]
fn hash_small(src: &[u8], pos: usize, h_bits: u32, mls: usize) -> usize {
    match mls {
        5 => ((read64(src, pos) << 24).wrapping_mul(PRIME5_BYTES) >> (64 - h_bits)) as usize,
        6 => ((read64(src, pos) << 16).wrapping_mul(PRIME6_BYTES) >> (64 - h_bits)) as usize,
        7 => ((read64(src, pos) << 8).wrapping_mul(PRIME7_BYTES) >> (64 - h_bits)) as usize,
        _ => (read32(src, pos).wrapping_mul(PRIME4_BYTES) >> (32 - h_bits)) as usize,
    }
}

/// Concatenate the pending literals `[anchor..ip)` and push the
/// sequence. The caller updates the anchor.
fn store_sequence(
    src: &[u8],
    seq_store: &mut SeqStore,
    anchor: usize,
    ip: usize,
    offset: u32,
    match_length: usize,
) {
    seq_store.literals.extend_from_slice(&src[anchor..ip]);
    seq_store.sequences.push(RawSequence {
        literal_length: (ip - anchor) as u32,
        match_length: match_length as u32,
        offset,
    });
}

/// `_match_stored` tail of the C loop: complementary hash insertion
/// plus the immediate `offset_2` repcode chain.
///
/// `anchor` equals `ip` on entry (the match has already been stored).
#[allow(clippy::too_many_arguments)]
fn post_match(
    src: &[u8],
    seq_store: &mut SeqStore,
    ms: &mut MatchState,
    ip: &mut usize,
    anchor: &mut usize,
    offset_1: &mut u32,
    offset_2: &mut u32,
    curr: u32,
    mls: usize,
    h_bits_l: u32,
    h_bits_s: u32,
    ilimit: usize,
    iend: usize,
) {
    if *ip > ilimit {
        return;
    }
    // Complementary insertion: one position from the start of the match
    // (curr + 2) and the last two positions of the match.
    let index_to_insert = curr as usize + 2;
    ms.hash_table[hash_long(src, index_to_insert, h_bits_l)] = index_to_insert as u32;
    ms.hash_table[hash_long(src, *ip - 2, h_bits_l)] = (*ip - 2) as u32;
    ms.chain_table[hash_small(src, index_to_insert, h_bits_s, mls)] = index_to_insert as u32;
    ms.chain_table[hash_small(src, *ip - 1, h_bits_s, mls)] = (*ip - 1) as u32;

    while *ip <= ilimit && *offset_2 > 0 {
        let off = *offset_2 as usize;
        if off > *ip || read32(src, *ip) != read32(src, *ip - off) {
            break;
        }
        let r_length = 4 + count(src, *ip + 4, *ip + 4 - off, iend);
        // Swap offset_2 <=> offset_1: the promoted offset (`offset_1`
        // after the swap) is the one the repcode-1 sequence uses.
        std::mem::swap(offset_1, offset_2);
        let used = *offset_1;
        ms.chain_table[hash_small(src, *ip, h_bits_s, mls)] = *ip as u32;
        ms.hash_table[hash_long(src, *ip, h_bits_l)] = *ip as u32;
        store_sequence(src, seq_store, *anchor, *ip, used, r_length);
        *ip += r_length;
        *anchor = *ip;
    }
}

/// Run the reference `DoubleFast` parser over the block starting at
/// `block_start` in `src` (positions are absolute in the whole stream
/// prefix `src[..block_end]`). Appends literals and sequences to
/// `seq_store`; returns the number of trailing literal bytes.
#[allow(
    clippy::too_many_lines,
    clippy::cast_possible_truncation,
    clippy::too_many_arguments
)]
pub fn compress_block_double_fast_with_prefix(
    src: &[u8],
    block_start: usize,
    seq_store: &mut SeqStore,
    ms: &mut MatchState,
    params: &CompressionParams,
) -> usize {
    let iend = src.len();
    let ilimit = iend.saturating_sub(8);
    let mls = params.min_match.clamp(4, 7) as usize;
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

    'outer: loop {
        let mut step = 1usize;
        let mut next_step = ip + k_step_incr;
        let mut ip1 = ip + step;
        if ip1 > ilimit {
            break;
        }

        let mut hl0 = hash_long(src, ip, h_bits_l);
        let mut idxl0 = ms.hash_table[hl0];
        let mut matchl0 = idxl0 as usize;

        let mut curr: u32;
        loop {
            // One 8-byte window at each position serves both hashes and
            // every comparison against it.
            let here = read64(src, ip);
            let hs0 = hash_small(src, ip, h_bits_s, mls);
            let small_slot = &mut ms.chain_table[hs0];
            let idxs0 = *small_slot;
            let match_s0 = idxs0 as usize;
            curr = ip as u32;
            *small_slot = curr;
            ms.hash_table[hl0] = curr;

            // 1. noDict repcode at ip+1 (offset_1).
            if offset_1 > 0 {
                let rep_pos = ip + 1;
                let off = offset_1 as usize;
                if rep_pos >= off && read32(src, rep_pos - off) == (here >> 8) as u32 {
                    let m_length = 4 + count(src, rep_pos + 4, rep_pos + 4 - off, iend);
                    ip = rep_pos;
                    store_sequence(src, seq_store, anchor, ip, offset_1, m_length);
                    ip += m_length;
                    anchor = ip;
                    post_match(
                        src,
                        seq_store,
                        ms,
                        &mut ip,
                        &mut anchor,
                        &mut offset_1,
                        &mut offset_2,
                        curr,
                        mls,
                        h_bits_l,
                        h_bits_s,
                        ilimit,
                        iend,
                    );
                    continue 'outer;
                }
            }

            let hl1 = hash_long(src, ip1, h_bits_l);
            let idxl1 = ms.hash_table[hl1];
            let matchl1 = idxl1 as usize;

            // 2. long match at ip.
            if idxl0 > prefix_lowest_index && read64(src, matchl0) == here {
                let mut m_length = 8 + count(src, ip + 8, matchl0 + 8, iend);
                let offset = (ip - matchl0) as u32;
                while ip > anchor && matchl0 > prefix_lowest && src[ip - 1] == src[matchl0 - 1] {
                    ip -= 1;
                    matchl0 -= 1;
                    m_length += 1;
                }
                offset_2 = offset_1;
                offset_1 = offset;
                if step < 4 {
                    ms.hash_table[hl1] = ip1 as u32;
                }
                store_sequence(src, seq_store, anchor, ip, offset, m_length);
                ip += m_length;
                anchor = ip;
                post_match(
                    src,
                    seq_store,
                    ms,
                    &mut ip,
                    &mut anchor,
                    &mut offset_1,
                    &mut offset_2,
                    curr,
                    mls,
                    h_bits_l,
                    h_bits_s,
                    ilimit,
                    iend,
                );
                continue 'outer;
            }

            // 3. short match at ip.
            if idxs0 > prefix_lowest_index && read32(src, match_s0) == here as u32 {
                let mut m_length = 4 + count(src, ip + 4, match_s0 + 4, iend);
                let mut offset = (ip - match_s0) as u32;
                let mut match_pos = match_s0;
                // The long match at ip+1 may be better.
                if idxl1 > prefix_lowest_index && read64(src, matchl1) == read64(src, ip1) {
                    let l1len = 8 + count(src, ip1 + 8, matchl1 + 8, iend);
                    if l1len > m_length {
                        ip = ip1;
                        m_length = l1len;
                        offset = (ip - matchl1) as u32;
                        match_pos = matchl1;
                    }
                }
                while ip > anchor && match_pos > prefix_lowest && src[ip - 1] == src[match_pos - 1]
                {
                    ip -= 1;
                    match_pos -= 1;
                    m_length += 1;
                }
                offset_2 = offset_1;
                offset_1 = offset;
                if step < 4 {
                    ms.hash_table[hl1] = ip1 as u32;
                }
                store_sequence(src, seq_store, anchor, ip, offset, m_length);
                ip += m_length;
                anchor = ip;
                post_match(
                    src,
                    seq_store,
                    ms,
                    &mut ip,
                    &mut anchor,
                    &mut offset_1,
                    &mut offset_2,
                    curr,
                    mls,
                    h_bits_l,
                    h_bits_s,
                    ilimit,
                    iend,
                );
                continue 'outer;
            }

            // 4. advance the two-position pipeline.
            if ip1 >= next_step {
                step += 1;
                next_step += k_step_incr;
            }
            ip = ip1;
            ip1 += step;
            hl0 = hl1;
            idxl0 = idxl1;
            matchl0 = matchl1;
            if ip1 > ilimit {
                break;
            }
        }
        break;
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
            assert!(hash_long(src, pos, 12) < (1 << 12));
            for mls in [4usize, 5, 6, 7] {
                assert!(hash_small(src, pos, 12, mls) < (1 << 12));
            }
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
