//! Row-based match finder — a port of `ZSTD_RowFindBestMatch` and its
//! row update helpers from `zstd_lazy.c`.
//!
//! The reference resolves the row match finder for the lazy-family
//! strategies (greedy / lazy / lazy2) whenever `windowLog > 14`
//! (`ZSTD_resolveRowMatchFinderMode`), i.e. levels 5-12 on inputs
//! larger than 16 KiB. Instead of walking a hash chain (one pointer
//! chase per candidate), each hash row holds up to `1 << row_log`
//! slots: a rolling head index in byte 0 of the tag row, an 8-bit tag
//! per slot, and the position in the matching `hash_table` slot.
//! `row_find_best_match` compares the tag against the whole row with a
//! SWAR byte-equality mask and evaluates only the matching slots.
//!
//! Long matches skip most insertions (`kSkipThreshold`): when more than
//! 384 positions have accumulated since the last update, only the
//! first 96 and last 32 are inserted, like the reference.
//!
//! The reference salts the row hash per context reset (`hashSalt`).
//! That salt depends on the compressor's previous frames, which would
//! make output depend on call history; the determinism invariant
//! requires identical output for the same input + level, so the salt
//! is fixed at 0.

#![forbid(unsafe_code)]

use crate::encoder::cparams::CompressionParams;
use crate::encoder::lazy::{count_against, hash_ptr, read32};
use crate::encoder::match_finder::MatchState;

/// `ZSTD_ROW_HASH_TAG_BITS`.
const TAG_BITS: u32 = 8;
/// `ZSTD_ROW_HASH_TAG_MASK`.
const TAG_MASK: u32 = (1 << TAG_BITS) - 1;
/// `kSkipThreshold`.
const SKIP_THRESHOLD: u32 = 384;
/// `kMaxMatchStartPositionsToUpdate`.
const MAX_MATCH_START_UPDATES: u32 = 96;
/// `kMaxMatchEndPositionsToUpdate`.
const MAX_MATCH_END_UPDATES: u32 = 32;
/// `ZSTD_REP_NUM` — offBase of a real offset is `offset + 3`.
const REP_NUM: u32 = 3;

/// `ZSTD_row_nextIndex`: advance the row's rolling head (stored in
/// byte 0 of the tag row) and return the slot to write. Cycles
/// backwards through `1..=row_mask`, never using slot 0.
#[inline]
fn row_next_index<const ROW_ENTRIES: usize>(tag_row: &mut [u8]) -> usize {
    let row_mask = (ROW_ENTRIES as u32) - 1;
    let mut next = (u32::from(tag_row[0]).wrapping_sub(1)) & row_mask;
    if next == 0 {
        next = row_mask;
    }
    tag_row[0] = next as u8;
    next as usize
}

/// `ZSTD_row_getMatchMask` (scalar SWAR form): a bitmask where bit
/// `j` is set iff the tag at physical slot `(head + j) % row_entries`
/// equals `tag`. Slot 0 (the head byte) is compared like the
/// reference and skipped by the caller.
#[inline]
fn row_get_match_mask<const ROW_ENTRIES: usize>(tag_row: &[u8], tag: u8, head: u32) -> u64 {
    const H: u64 = 0x8080_8080_8080_8080;
    const ONE: u64 = 0x0101_0101_0101_0101;
    let row_entries = ROW_ENTRIES;
    let splat = u64::from(tag) * ONE;
    let mut mask = 0u64;
    let mut chunk_base = 0usize;
    while chunk_base < row_entries {
        let bytes: [u8; 8] = [
            tag_row[chunk_base],
            tag_row[chunk_base + 1],
            tag_row[chunk_base + 2],
            tag_row[chunk_base + 3],
            tag_row[chunk_base + 4],
            tag_row[chunk_base + 5],
            tag_row[chunk_base + 6],
            tag_row[chunk_base + 7],
        ];
        let x = u64::from_le_bytes(bytes) ^ splat;
        // Borrow-free byte-wise zero test: (x | 0x80) - 0x01 never
        // borrows across bytes because every byte of x | H is >= 0x80.
        let nz = ((x | H).wrapping_sub(ONE) | x) & H;
        let z = !nz & H;
        // Gather the eight byte high bits into bit positions 0..8.
        let byte_mask = (z >> 7).wrapping_mul(0x0102_0408_1020_4080) >> 56;
        mask |= byte_mask << chunk_base;
        chunk_base += 8;
    }
    if head == 0 {
        mask
    } else {
        let n = row_entries as u32;
        let full = if row_entries == 64 {
            u64::MAX
        } else {
            (1u64 << n) - 1
        };
        (mask >> head) | ((mask << (n - head)) & full)
    }
}

/// `ZSTD_row_update_internalImpl` (without the prefetch hash cache):
/// insert positions `start..end` into their rows.
#[inline]
fn row_update_impl<const MLS: usize, const ROW_ENTRIES: usize>(
    src: &[u8],
    ms: &mut MatchState,
    start: u32,
    end: u32,
    row_hash_log: u32,
    table_mask: usize,
) {
    let h_bits = row_hash_log + TAG_BITS;
    let row_log = ROW_ENTRIES.trailing_zeros();
    let hash_table = &mut ms.hash_table;
    let tag_table = &mut ms.tag_table;
    let mut idx = start;
    while idx < end {
        let hash = hash_ptr::<MLS>(src, idx as usize, h_bits) as u32;
        // Clamping to `table_len - ROW_ENTRIES` is a no-op for an
        // aligned row start in a power-of-two table and lets the
        // compiler drop the slice bounds checks below.
        let row_start = (((hash >> TAG_BITS) << row_log) as usize).min(table_mask);
        let tag_row = &mut tag_table[row_start..row_start + ROW_ENTRIES];
        let row = &mut hash_table[row_start..row_start + ROW_ENTRIES];
        let pos = row_next_index::<ROW_ENTRIES>(tag_row);
        tag_row[pos] = (hash & TAG_MASK) as u8;
        row[pos] = idx;
        idx += 1;
    }
}

/// `ZSTD_row_update_internal`: catch the table up to (but not
/// including) `ip`, skipping the middle of long matches the way the
/// reference does when the skipping budget is exceeded.
fn row_update_internal<const MLS: usize, const ROW_ENTRIES: usize>(
    src: &[u8],
    ms: &mut MatchState,
    ip: usize,
    row_hash_log: u32,
    table_mask: usize,
) {
    let mut idx = ms.next_to_update;
    let target = ip as u32;
    debug_assert!(idx <= target);
    if target - idx > SKIP_THRESHOLD {
        let bound = idx + MAX_MATCH_START_UPDATES;
        row_update_impl::<MLS, ROW_ENTRIES>(src, ms, idx, bound, row_hash_log, table_mask);
        idx = target - MAX_MATCH_END_UPDATES;
    }
    row_update_impl::<MLS, ROW_ENTRIES>(src, ms, idx, target, row_hash_log, table_mask);
    ms.next_to_update = target;
}

/// `ZSTD_RowFindBestMatch` (`noDict`): probe the row for `ip`,
/// evaluate the tag-matching candidates newest-first, insert `ip`,
/// and return `(match_length, off_base)` where `off_base = offset + 3`
/// (0 when no candidate reached `ml >= 4`; the caller gates on that).
pub(crate) fn row_find_best_match<const MLS: usize>(
    src: &[u8],
    ms: &mut MatchState,
    ip: usize,
    params: &CompressionParams,
) -> (usize, u32) {
    match params.search_log.clamp(4, 6) {
        4 => row_find_impl::<MLS, 16>(src, ms, ip, params),
        5 => row_find_impl::<MLS, 32>(src, ms, ip, params),
        _ => row_find_impl::<MLS, 64>(src, ms, ip, params),
    }
}

fn row_find_impl<const MLS: usize, const ROW_ENTRIES: usize>(
    src: &[u8],
    ms: &mut MatchState,
    ip: usize,
    params: &CompressionParams,
) -> (usize, u32) {
    // All callers pass the full stream prefix; using `src.len()` lets
    // the compiler pair the slice bounds with the clamped probes.
    let iend = src.len();
    if iend < 8 || ip >= iend {
        return (3, 0);
    }
    let row_entries = ROW_ENTRIES;
    let row_log = ROW_ENTRIES.trailing_zeros();
    let row_mask = (ROW_ENTRIES as u32) - 1;
    let row_hash_log = params.hash_log - row_log;
    let h_bits = row_hash_log + TAG_BITS;
    let table_len = ms.hash_table.len();
    if table_len != ms.tag_table.len() {
        return (3, 0);
    }
    if table_len < row_entries {
        return (3, 0);
    }
    let table_mask = table_len - row_entries;
    let curr = ip as u32;
    let max_distance = 1u32 << params.window_log;
    let low_limit = if curr > max_distance {
        curr - max_distance
    } else {
        0
    };
    let capped_search_log = params.search_log.min(row_log);
    let mut nb_attempts = 1u32 << capped_search_log;
    let mut ml = 3usize;
    let mut off_base = 0u32;

    // Hash for ip: catch the tables up first unless lazy skipping is
    // active (then only the searched position itself is inserted).
    let hash: u32;
    if !ms.lazy_skipping {
        row_update_internal::<MLS, ROW_ENTRIES>(src, ms, ip, row_hash_log, table_mask);
        hash = hash_ptr::<MLS>(src, ip, h_bits) as u32;
    } else {
        hash = hash_ptr::<MLS>(src, ip, h_bits) as u32;
        ms.next_to_update = curr;
    }

    let row_start = (((hash >> TAG_BITS) << row_log) as usize).min(table_mask);
    let tag = (hash & TAG_MASK) as u8;

    // Collect candidate positions: scan the tag row from the head
    // slot (newest) around the ring, stopping at the first entry
    // older than the window (`ZSTD_row_getMatchMask` order).
    let tag_row = &ms.tag_table[row_start..row_start + row_entries];
    let head = (tag_row[0] & row_mask as u8) as usize;
    let mut matches = row_get_match_mask::<ROW_ENTRIES>(tag_row, tag, head as u32);
    let mut match_buffer = [0u32; ROW_ENTRIES];
    let mut num_matches = 0usize;
    let mut prefetch_acc = 0u64;
    while matches != 0 && nb_attempts > 0 {
        let j = matches.trailing_zeros() as usize;
        matches &= matches - 1;
        let slot = (head + j) & (row_mask as usize);
        if slot == 0 {
            continue;
        }
        let match_index = ms.hash_table[row_start + slot];
        if match_index < low_limit {
            break;
        }
        // Software-prefetch surrogate: touch the candidate byte while
        // the remaining slots are scanned (the reference issues
        // PREFETCH_L1 for each match here).
        if (match_index as usize) < ip {
            prefetch_acc = prefetch_acc.wrapping_add(u64::from(src[match_index as usize]));
        } else {
            break;
        }
        match_buffer[num_matches] = match_index;
        num_matches += 1;
        nb_attempts -= 1;
    }

    std::hint::black_box(prefetch_acc);

    // Speed opt: insert the current position too, so the next search
    // does not have to catch it up.
    {
        let tag_row = &mut ms.tag_table[row_start..row_start + row_entries];
        let pos = row_next_index::<ROW_ENTRIES>(tag_row);
        tag_row[pos] = tag;
        let row = &mut ms.hash_table[row_start..row_start + row_entries];
        row[pos] = ms.next_to_update;
    }
    ms.next_to_update += 1;

    // Evaluate candidates newest-first, same quick reject and count
    // as the hash-chain finder.
    let limit = iend - ip;
    let a = &src[ip..iend];
    let last_quad = iend - 4;
    for &match_index in &match_buffer[..num_matches] {
        let m = match_index as usize;
        // Row entries always point strictly backward; establishing
        // `m < ip` lets the compiler drop the `count` window checks.
        if m >= ip {
            break;
        }
        let mut current_ml = 0usize;
        // `ml` starts at 3 and only grows, so `ml.max(3) == ml`; the
        // clamp tells the compiler `ml >= 3`, which makes the 4-byte
        // probe offsets provably non-negative. Probes are clamped to
        // the last readable quad: when `ip + ml >= iend` the match
        // cannot beat `ml` anyway (`count <= iend - ip <= ml`), so a
        // clamped probe can at worst trigger a `count` that does not
        // improve `ml`.
        let ml3 = ml.max(3);
        let delta = ml3 - 3;
        let ip_probe = (ip + delta).min(last_quad);
        let m_probe = (m + delta).min(last_quad);
        if read32(src, ip_probe) == read32(src, m_probe) {
            current_ml = count_against(a, &src[m..][..limit]);
        }
        if current_ml > ml {
            ml = current_ml;
            off_base = curr - match_index + REP_NUM;
            if ip + current_ml == iend {
                break;
            }
        }
    }

    (ml, off_base)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn match_mask_matches_naive_scan() {
        let mut rng = 0x9E37_79B9_7F4A_7C15u64;
        let mut next = move || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        fn check<const ROW_ENTRIES: usize>(next: &mut impl FnMut() -> u64) {
            let row_entries = ROW_ENTRIES;
            let mut tag_row = [0u8; ROW_ENTRIES];
            for _ in 0..200 {
                for b in tag_row.iter_mut() {
                    *b = (next() & 0xFF) as u8;
                }
                let head = (next() as u32) % (row_entries as u32);
                tag_row[0] = head as u8;
                let tag = (next() & 0x07) as u8;
                let mask = row_get_match_mask::<ROW_ENTRIES>(&tag_row, tag, head);
                for j in 0..row_entries {
                    let slot = (head as usize + j) % row_entries;
                    let expect = tag_row[slot] == tag;
                    assert_eq!(
                        (mask >> j) & 1 == 1,
                        expect,
                        "row_entries={row_entries} head={head} tag={tag} j={j}"
                    );
                }
            }
        }
        check::<16>(&mut next);
        check::<32>(&mut next);
        check::<64>(&mut next);
    }
}
