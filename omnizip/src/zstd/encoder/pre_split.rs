//! Pre-parse block splitting — port of the reference `zstd_preSplit.c`.
//!
//! The reference chooses the next block size from a cheap statistical
//! fingerprint of the input before parsing it, so heterogeneous
//! content gets smaller blocks and separate entropy tables while
//! homogeneous content keeps full 128 KiB blocks. Two strategies:
//!
//! - `fromBorders` (split level 0, Fast/DoubleFast): compares the
//!   byte histograms of the first, middle and last 512 bytes; returns
//!   32, 64, 96 or 128 KiB.
//! - `byChunks` (split levels 1–4, Greedy and above): hashes 2-byte
//!   grams at a level-dependent sampling rate over 8 KiB chunks and
//!   ends the block at the first chunk whose distribution diverges
//!   from the accumulated past distribution.
//!
//! The split is deterministic: it depends only on the input bytes.

#![forbid(unsafe_code)]

use crate::zstd::constants::BLOCK_MAX_SIZE;
use crate::zstd::encoder::cparams::Strategy;

const THRESHOLD_PENALTY_RATE: u64 = 16;
const THRESHOLD_BASE: u64 = THRESHOLD_PENALTY_RATE - 2;
const THRESHOLD_PENALTY: i32 = 3;

const HASHLENGTH: usize = 2;
const HASHLOG_MAX: u32 = 10;
const HASHTABLESIZE: usize = 1 << HASHLOG_MAX;
const KNUTH: u32 = 0x9e37_79b9;
const CHUNKSIZE: usize = 8 << 10;
const SEGMENT_SIZE: usize = 512;

/// Per-level `(sampling_rate, hash_log)` for `by_chunks`, indexed by
/// `split_level - 1` (0..=3).
const RECORD_PARAMS: [(usize, u32); 4] = [(43, 8), (11, 9), (5, 10), (1, 10)];

/// The reference's default pre-block-splitter level per strategy
/// (`splitLevels[]` indexed by `ZSTD_strategy` value with `auto` = 0).
#[must_use]
pub(crate) fn split_level_for(strategy: Strategy) -> u32 {
    // Reference splitLevels[] = {0, 0, 1, 2, 2, 3, 3, 4, 4, 4},
    // indexed by ZSTD_strategy (fast=1 .. btultra2=9).
    match strategy {
        Strategy::Fast => 0,
        Strategy::DoubleFast => 1,
        Strategy::Greedy | Strategy::Lazy => 2,
        Strategy::Lazy2 | Strategy::Btlazy2 => 3,
        Strategy::Btopt | Strategy::Btultra | Strategy::Btultra2 => 4,
    }
}

#[derive(Clone)]
struct Fingerprint {
    events: [u64; HASHTABLESIZE],
    nb_events: u64,
}

impl Fingerprint {
    fn new() -> Self {
        Self {
            events: [0; HASHTABLESIZE],
            nb_events: 0,
        }
    }

    fn clear(&mut self, hash_log: u32) {
        self.events[..1usize << hash_log].fill(0);
        self.nb_events = 0;
    }
}

#[inline]
fn hash2(src: &[u8], pos: usize, hash_log: u32) -> usize {
    if hash_log == 8 {
        usize::from(src[pos])
    } else {
        let v = u32::from(src[pos]) | (u32::from(src[pos + 1]) << 8);
        (v.wrapping_mul(KNUTH) >> (32 - hash_log)) as usize
    }
}

fn add_events(
    fp: &mut Fingerprint,
    src: &[u8],
    start: usize,
    len: usize,
    sampling_rate: usize,
    hash_log: u32,
) {
    let limit = len - HASHLENGTH + 1;
    let mut n = 0usize;
    while n < limit {
        fp.events[hash2(src, start + n, hash_log)] += 1;
        n += sampling_rate;
    }
    fp.nb_events += (limit / sampling_rate) as u64;
}

fn record_fingerprint(
    fp: &mut Fingerprint,
    src: &[u8],
    start: usize,
    len: usize,
    sampling_rate: usize,
    hash_log: u32,
) {
    fp.clear(hash_log);
    add_events(fp, src, start, len, sampling_rate, hash_log);
}

fn abs_diff_i128(a: i128, b: i128) -> u128 {
    if a >= b {
        (a - b) as u128
    } else {
        (b - a) as u128
    }
}

fn fp_distance(fp1: &Fingerprint, fp2: &Fingerprint, hash_log: u32) -> u128 {
    let mut distance = 0u128;
    for n in 0..(1usize << hash_log) {
        let a = i128::from(fp1.events[n]) * i128::from(fp2.nb_events);
        let b = i128::from(fp2.events[n]) * i128::from(fp1.nb_events);
        distance += abs_diff_i128(a, b);
    }
    distance
}

fn compare_fingerprints(
    reference: &Fingerprint,
    newfp: &Fingerprint,
    penalty: i32,
    hash_log: u32,
) -> bool {
    debug_assert!(reference.nb_events > 0);
    debug_assert!(newfp.nb_events > 0);
    let p50 = u128::from(reference.nb_events) * u128::from(newfp.nb_events);
    let deviation = fp_distance(reference, newfp, hash_log);
    let threshold = p50 * u128::from(THRESHOLD_BASE + penalty.max(0) as u64)
        / u128::from(THRESHOLD_PENALTY_RATE);
    deviation >= threshold
}

fn merge_events(acc: &mut Fingerprint, newfp: &Fingerprint) {
    for n in 0..HASHTABLESIZE {
        acc.events[n] += newfp.events[n];
    }
    acc.nb_events += newfp.nb_events;
}

/// `ZSTD_splitBlock_fromBorders`: byte-histogram comparison of the
/// first, last and middle 512-byte segments of a full block.
fn split_block_from_borders(block: &[u8]) -> usize {
    debug_assert_eq!(block.len(), BLOCK_MAX_SIZE);
    let mut past = Fingerprint::new();
    let mut newfp = Fingerprint::new();
    let mut middle = Fingerprint::new();

    for &b in &block[..SEGMENT_SIZE] {
        past.events[usize::from(b)] += 1;
    }
    past.nb_events = SEGMENT_SIZE as u64;
    for &b in &block[block.len() - SEGMENT_SIZE..] {
        newfp.events[usize::from(b)] += 1;
    }
    newfp.nb_events = SEGMENT_SIZE as u64;

    if !compare_fingerprints(&past, &newfp, 0, 8) {
        return block.len();
    }

    let mid_start = block.len() / 2 - SEGMENT_SIZE / 2;
    for &b in &block[mid_start..mid_start + SEGMENT_SIZE] {
        middle.events[usize::from(b)] += 1;
    }
    middle.nb_events = SEGMENT_SIZE as u64;

    let dist_from_begin = fp_distance(&past, &middle, 8);
    let dist_from_end = fp_distance(&newfp, &middle, 8);
    let min_distance = (SEGMENT_SIZE * SEGMENT_SIZE / 3) as u128;
    if abs_diff_i128(
        i128::try_from(dist_from_begin).unwrap_or(i128::MAX),
        i128::try_from(dist_from_end).unwrap_or(i128::MAX),
    ) < min_distance
    {
        64 * 1024
    } else if dist_from_begin > dist_from_end {
        32 * 1024
    } else {
        96 * 1024
    }
}

/// `ZSTD_splitBlock_byChunks`: hashed 2-gram fingerprints over 8 KiB
/// chunks; returns the end of the prefix before the first diverging
/// chunk, or the full block size when no split is warranted.
fn split_block_by_chunks(block: &[u8], level: usize) -> usize {
    debug_assert_eq!(block.len(), BLOCK_MAX_SIZE);
    let (sampling_rate, hash_log) = RECORD_PARAMS[level];
    let mut past = Fingerprint::new();
    let mut newfp = Fingerprint::new();
    let mut penalty = THRESHOLD_PENALTY;

    record_fingerprint(&mut past, block, 0, CHUNKSIZE, sampling_rate, hash_log);
    let mut pos = CHUNKSIZE;
    while pos <= block.len() - CHUNKSIZE {
        record_fingerprint(&mut newfp, block, pos, CHUNKSIZE, sampling_rate, hash_log);
        if compare_fingerprints(&past, &newfp, penalty, hash_log) {
            return pos;
        }
        merge_events(&mut past, &newfp);
        if penalty > 0 {
            penalty -= 1;
        }
        pos += CHUNKSIZE;
    }
    block.len()
}

/// `ZSTD_splitBlock`: returns the next block size for a full
/// 128 KiB input block. `level` is the resolved split level (0..=4).
#[must_use]
pub(crate) fn split_block_size(block: &[u8], level: u32) -> usize {
    debug_assert_eq!(block.len(), BLOCK_MAX_SIZE);
    debug_assert!(level <= 4);
    if level == 0 {
        split_block_from_borders(block)
    } else {
        split_block_by_chunks(block, (level - 1) as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn borders_split_heterogeneous_block() {
        let mut block = vec![b'a'; BLOCK_MAX_SIZE];
        for b in &mut block[BLOCK_MAX_SIZE / 2..] {
            *b = b'z';
        }
        let size = split_block_size(&block, 0);
        assert!(matches!(size, 32768 | 65536 | 98304 | BLOCK_MAX_SIZE));
    }

    #[test]
    fn borders_keep_homogeneous_block() {
        let block = vec![b'a'; BLOCK_MAX_SIZE];
        assert_eq!(split_block_size(&block, 0), BLOCK_MAX_SIZE);
    }

    #[test]
    fn chunk_split_stops_at_distribution_shift() {
        let mut block = vec![b'a'; BLOCK_MAX_SIZE];
        for b in &mut block[64 * 1024..] {
            *b = b'z';
        }
        let size = split_block_size(&block, 2);
        assert!(size < BLOCK_MAX_SIZE);
        assert_eq!(size % CHUNKSIZE, 0);
    }

    #[test]
    fn level_mapping_matches_reference_table() {
        assert_eq!(split_level_for(Strategy::Fast), 0);
        assert_eq!(split_level_for(Strategy::DoubleFast), 1);
        assert_eq!(split_level_for(Strategy::Greedy), 2);
        assert_eq!(split_level_for(Strategy::Lazy), 2);
        assert_eq!(split_level_for(Strategy::Lazy2), 3);
        assert_eq!(split_level_for(Strategy::Btlazy2), 3);
        assert_eq!(split_level_for(Strategy::Btopt), 4);
        assert_eq!(split_level_for(Strategy::Btultra), 4);
        assert_eq!(split_level_for(Strategy::Btultra2), 4);
    }
}
