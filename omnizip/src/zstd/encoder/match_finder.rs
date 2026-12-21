//! ZSTD match finder — hash-table-based LZ77 matching.
//!
//! Ported from `~/src/external/zstd/lib/compress/zstd_fast.c`
//! (`ZSTD_compressBlock_fast_generic`). Produces a sequence store
//! (literal runs + match descriptors) that the block encoder feeds to
//! the literals and sequences entropy coders.
//!
//! ## Algorithm
//!
//! The fast parser uses a single hash table (no chains). At each
//! position, it hashes the next 4 bytes, looks up the hash to find a
//! candidate match, verifies the match by comparing 4 bytes, and
//! extends the match forward. Matches are also checked backward to
//! absorb preceding literal bytes.
//!
//! Repeat-offset matches (repcodes) are checked at every position:
//! if `ip[0..4] == (ip - rep)[0..4]`, emit a repcode sequence with
//! zero literal length.

#![forbid(unsafe_code)]

use crate::zstd::constants::BLOCK_MAX_SIZE;
use crate::zstd::encoder::ldm::LdmHashTable;

/// Multiplicative hash prime for 4-byte hash (matches C
/// `prime4bytes`).
const PRIME4_BYTES: u32 = 2_654_435_761;

/// Minimum match length for ZSTD fast mode.
/// Cost-effective minimum match length. The reference's optimal
/// parsers (levels 17-22) can profit from 3-4 byte matches; our
/// greedy/lazy parser cannot price them, and emitting them in bulk
/// costs more than the literals they replace (measured: level 19 at
/// min_match 3 regressed ~20% vs 5 — worse than level 1). All match
/// finders floor the configured minimum at this value.
const MIN_MATCH: usize = 5;

/// Number of repeat offsets ZSTD tracks.
pub const REP_NUM: usize = 3;

/// Hash 4 bytes at `data[pos..]` into `hBits` bits.
/// Matches C's `ZSTD_hash4Ptr`.
/// The 5/6/7-byte hash families `compress_block_fast4_with_prefix`
/// probes at min_match >= 5 (mirrors the closure's mm branch; kept
/// standalone so seeding and probing agree byte-for-byte).
pub(crate) fn hash_mls(data: &[u8], pos: usize, mm: usize, h_bits: u32) -> u32 {
    let avail = (data.len() - pos).min(mm.max(4));
    if avail < 4 {
        return 0;
    }
    // Full 8-byte load when readable: identical product for mm 5/6/7
    // (the shift drops exactly the bytes zero-padding never had); only
    // the cold tail takes the zero-padded partial path.
    if pos + 8 <= data.len() {
        let v64 = u64::from_le_bytes(data[pos..pos + 8].try_into().unwrap());
        return match mm {
            5 => {
                (((v64 << 24).wrapping_mul(889_523_592_379) >> (64 - h_bits)) as u32)
                    & ((1u32 << h_bits.min(32)) - 1)
            }
            6 => {
                (((v64 << 16).wrapping_mul(227_718_039_650_203) >> (64 - h_bits)) as u32)
                    & ((1u32 << h_bits.min(32)) - 1)
            }
            7 => {
                (((v64 << 8).wrapping_mul(58_295_818_150_454_627) >> (64 - h_bits)) as u32)
                    & ((1u32 << h_bits.min(32)) - 1)
            }
            _ => {
                return (((u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap())
                    .wrapping_mul(2_654_435_761))
                    >> (32 - h_bits.min(32))) as u32)
                    & ((1u32 << h_bits.min(32)) - 1)
            }
        };
    }
    let mut buf = [0u8; 8];
    buf[..avail].copy_from_slice(&data[pos..pos + avail]);
    let v64 = match mm {
        5 => (u64::from_le_bytes(buf) << 24).wrapping_mul(889_523_592_379),
        6 => (u64::from_le_bytes(buf) << 16).wrapping_mul(227_718_039_650_203),
        7 => (u64::from_le_bytes(buf) << 8).wrapping_mul(58_295_818_150_454_627),
        _ => {
            return (((u32::from_le_bytes(buf[..4].try_into().unwrap()).wrapping_mul(2_654_435_761))
                >> (32 - h_bits.min(32))) as u32)
                & ((1u32 << h_bits.min(32)) - 1);
        }
    };
    (((v64 >> (64 - h_bits)) as u32) & ((1u32 << h_bits) - 1)).min((1u32 << h_bits) - 1)
}

fn hash4(data: &[u8], pos: usize, h_bits: u32) -> u32 {
    let val = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap());
    val.wrapping_mul(PRIME4_BYTES) >> (32 - h_bits)
}

/// Count matching bytes between `a[pos..]` and `b[0..]`, up to `limit`.
/// Matches C's `ZSTD_count`. Word-at-a-time implementation: steps
/// through 8 bytes per iteration using `u64::from_le_bytes` and
/// `trailing_zeros` to locate the first mismatch, then a byte-tail
/// loop for the residual 0..=7 bytes. 5-8× faster than byte-by-byte
/// on typical inputs.
fn count_match(a: &[u8], a_pos: usize, b: &[u8], b_pos: usize, limit: usize) -> usize {
    // Window form: clamp once per side (preserving the old
    // stop-at-whichever-end semantics), then step equal-length chunk
    // iterators with no per-byte bounds checks — the array-of-indexed
    // bytes form kept 4+ panic checks per 8-byte step and 2 per byte
    // in the tail.
    let limit = limit.min(a.len() - a_pos).min(b.len() - b_pos);
    let x = &a[a_pos..a_pos + limit];
    let y = &b[b_pos..b_pos + limit];
    let mut xi = x.chunks_exact(8);
    let mut yi = y.chunks_exact(8);
    let mut len = 0usize;
    while let (Some(cx), Some(cy)) = (xi.next(), yi.next()) {
        let wx = u64::from_le_bytes(cx.try_into().unwrap());
        let wy = u64::from_le_bytes(cy.try_into().unwrap());
        if wx != wy {
            return len + (wx ^ wy).trailing_zeros() as usize / 8;
        }
        len += 8;
    }
    for (&ex, &ey) in xi.remainder().iter().zip(yi.remainder()) {
        if ex != ey {
            break;
        }
        len += 1;
    }
    len
}

/// A raw LZ77 sequence before entropy coding.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RawSequence {
    /// Number of literal bytes preceding this match.
    pub literal_length: u32,
    /// Match length (including the 4-byte minimum).
    pub match_length: u32,
    /// Byte distance to the match (1 = previous byte).
    pub offset: u32,
}

/// Literal buffer + sequence list produced by the match finder. The
/// block encoder consumes this to emit the literals section + sequences
/// section.
#[derive(Clone, Debug, Default)]
pub struct SeqStore {
    /// All literal bytes, concatenated.
    pub literals: Vec<u8>,
    /// Sequences (`literal_length`, `match_length`, offset) in order.
    pub sequences: Vec<RawSequence>,
    /// Repeat offsets, initialized to [1, 4, 8] per ZSTD spec. Updated
    /// by the match finder as matches are emitted.
    pub rep_offsets: [u32; REP_NUM],
}

impl SeqStore {
    /// Create a `SeqStore` with default repeat offsets [1, 4, 8].
    #[must_use]
    pub fn new() -> Self {
        Self {
            literals: Vec::new(),
            sequences: Vec::new(),
            rep_offsets: [1, 4, 8],
        }
    }

    /// Reset for a new block, carrying over repeat offsets.
    pub fn reset(&mut self, rep_offsets: [u32; REP_NUM]) {
        self.literals.clear();
        self.sequences.clear();
        self.rep_offsets = rep_offsets;
    }
}

/// Hash-table-based match state. Reused across blocks within a frame
/// to avoid re-allocating the hash table.
#[derive(Debug)]
pub struct MatchState {
    /// Hash table: `hash_table[h]` = last position with hash `h`, or 0.
    pub(crate) hash_table: Vec<u32>,
    pub(crate) hash_log: u32,
    /// Hash chain for deeper match search. Lazily allocated.
    pub(crate) chain: Vec<u32>,
    /// Max chain entries to walk (0 = single probe only).
    pub(crate) max_chain: u32,
    /// Next position to insert into the hash table.
    pub(crate) next_to_update: u32,
    /// Reference-shaped hash chain (`zstd_lazy.c`): window-masked
    /// chain table used by the lazy/greedy parser, absolute
    /// positions. Lazily allocated by [`enable_hc`](Self::enable_hc).
    pub(crate) chain_table: Vec<u32>,
    /// Mask for `chain_table` indexing (chain table size - 1).
    pub(crate) chain_mask: usize,
    /// Row-based match finder tag table (`ZSTD_RowFindBestMatch`
    /// shape): one byte per hash-table entry. Each row is
    /// `1 << row_log` bytes; byte 0 of a row holds the rotating head
    /// index and the remaining slots hold the 8-bit hash tag of the
    /// position stored in the matching `hash_table` entry. Lazily
    /// allocated by [`enable_row`](Self::enable_row).
    pub(crate) tag_table: Vec<u8>,
    /// `ms->lazySkipping`: once the step acceleration exceeds 8,
    /// catch-up inserts stop covering every position.
    pub(crate) lazy_skipping: bool,
}

impl MatchState {
    /// Create a match state for the given hash log.
    #[must_use]
    pub fn new(hash_log: u32) -> Self {
        let size = 1usize << hash_log;
        Self {
            hash_table: vec![0; size],
            hash_log,
            chain: Vec::new(),
            max_chain: 0,
            next_to_update: 0,
            chain_table: Vec::new(),
            chain_mask: 0,
            tag_table: Vec::new(),
            lazy_skipping: false,
        }
    }

    /// Allocate the reference-shaped hash chain for the lazy parser
    /// (`1 << chain_log` entries, masked indexing). Also used by the
    /// DoubleFast parser as its `hashSmall` table. Grows the table if a
    /// reused [`MatchState`] previously ran with a smaller `chain_log`
    /// (a larger table is kept; callers index within `chain_log` or the
    /// mask).
    pub fn enable_hc(&mut self, chain_log: u32) {
        let size = 1usize << chain_log;
        if self.chain_table.len() < size {
            self.chain_table = vec![0; size];
        }
        self.chain_mask = size - 1;
    }

    /// Allocate the row-based match finder's tag table for a hash
    /// table of `1 << hash_log` entries. Called once per frame when
    /// the lazy-family parser dispatches to
    /// [`omnizip::zstd::encoder::row`]; [`clear`](Self::clear) resets both
    /// tables between frames.
    pub fn enable_row(&mut self, hash_log: u32) {
        let size = 1usize << hash_log;
        if self.tag_table.len() != size {
            self.tag_table = vec![0; size];
        }
    }

    /// Enable hash chain walking. Allocates the chain table.
    pub fn enable_chain(&mut self, max_chain: u32) {
        self.max_chain = max_chain;
        if max_chain > 0 && self.chain.is_empty() {
            self.chain = vec![0; crate::zstd::constants::BLOCK_MAX_SIZE + 1];
        }
    }

    /// Disable chain walking (revert to single-probe).
    pub fn disable_chain(&mut self) {
        self.max_chain = 0;
    }

    /// Default hash log for level-1 fast mode. ZSTD uses ~hashLog 6-7
    /// for low levels, up to ~10 for level 3.
    #[must_use]
    pub fn default_hash_log() -> u32 {
        7
    }

    /// Resize the hash table for a different `hash_log`. Frees the old
    /// table only if the new size is larger (otherwise reuses the
    /// existing allocation and just tracks the new logical size).
    ///
    /// Called by [`ZstdCompressor`](omnizip::zstd::ZstdCompressor) when the
    /// input size or compression level changes between calls. After
    /// `resize_for`, callers should also call [`clear`](Self::clear) to
    /// zero out any stale entries.
    pub fn resize_for(&mut self, hash_log: u32) {
        if hash_log == self.hash_log {
            return;
        }
        let new_size = 1usize << hash_log;
        self.hash_table.resize(new_size, 0);
        self.hash_log = hash_log;
        self.next_to_update = 0;
    }

    /// Current hash log (table size = `1 << hash_log`).
    #[must_use]
    pub fn hash_log(&self) -> u32 {
        self.hash_log
    }

    /// Clear all hash entries. Call between blocks to prevent stale
    /// position references (positions are block-relative).
    pub fn clear(&mut self) {
        self.hash_table.fill(0);
        if !self.chain.is_empty() {
            self.chain.fill(0);
        }
        if !self.chain_table.is_empty() {
            self.chain_table.fill(0);
        }
        if !self.tag_table.is_empty() {
            self.tag_table.fill(0);
        }
        self.next_to_update = 0;
        self.lazy_skipping = false;
    }

    /// Seed the hash table with a dictionary prefix. Scans
    /// `buf[..prefix_len]` and inserts each 4-byte hash pointing to
    /// its absolute position within `buf`. Subsequent
    /// `compress_block_*_with_prefix` calls on slices of `buf` will
    /// find these dictionary positions as match candidates.
    ///
    /// Positions stored are absolute indices into `buf` (0-based from
    /// the start of the prefix). The block-level compressors must be
    /// told the `prefix_len` offset so their own positions stay
    /// consistent.
    /// Seed with the MLS-keyed hash family the block finders
    /// actually probe at `min_match >= 5` (`seed_prefix` uses the
    /// 4-byte hash; at mls >= 5 the fast/lazy finders hash with the
    /// 5/6/7-byte families, so a hash4-seeded table never hits).
    pub(crate) fn seed_prefix_mls(&mut self, buf: &[u8], prefix_len: usize, mls: usize) {
        let mm = mls.max(MIN_MATCH);
        if prefix_len < mm {
            return;
        }
        let limit = prefix_len - mm + 1;
        for pos in 0..limit {
            let h = hash_mls(buf, pos, mm, self.hash_log);
            self.hash_table[h as usize] = pos as u32;
        }
        self.next_to_update = prefix_len as u32;
    }

    pub(crate) fn seed_prefix(&mut self, buf: &[u8], prefix_len: usize) {
        if prefix_len < MIN_MATCH {
            return;
        }
        let limit = prefix_len - MIN_MATCH + 1;
        for pos in 0..limit {
            let h = hash4(buf, pos, self.hash_log);
            self.hash_table[h as usize] = pos as u32;
        }
        self.next_to_update = prefix_len as u32;
    }
}

/// Run the fast (greedy, single-match) parser over `src`. Appends
/// sequences and literals to `seq_store`. Returns the number of
/// trailing literal bytes (the last run that has no match).
///
/// Ported from C's `ZSTD_compressBlock_fast_generic` with `minMatch=4`,
/// simplified control flow. The `min_match` parameter controls the
/// minimum match length to accept.
pub fn compress_block_fast(src: &[u8], seq_store: &mut SeqStore, ms: &mut MatchState) -> usize {
    compress_block_with_min_match(src, seq_store, ms, MIN_MATCH)
}

/// Run the fast parser with a configurable minimum match length.
/// Lower `min_match` finds more (shorter) matches; higher values
/// skip short matches that cost more to encode than they save.
pub fn compress_block_with_min_match(
    src: &[u8],
    seq_store: &mut SeqStore,
    ms: &mut MatchState,
    min_match: usize,
) -> usize {
    if src.len() < min_match.max(MIN_MATCH) + 1 {
        // Too short for any matches; emit all as literals.
        seq_store.literals.extend_from_slice(src);
        return src.len();
    }

    let h_bits = ms.hash_log;
    let mut anchor: usize = 0;
    let mut ip: usize = 0;
    let limit = src.len().saturating_sub(min_match.max(MIN_MATCH));

    // Initial position skip: ZSTD skips the first position if it's
    // the start of the window.
    if ip == 0 {
        ip = 1;
    }

    while ip < limit {
        // Check for repcode match at current position.
        let rep0 = seq_store.rep_offsets[0];
        if ip > rep0 as usize
            && rep0 > 0
            && src[ip..ip + MIN_MATCH] == src[ip - rep0 as usize..ip - rep0 as usize + MIN_MATCH]
        {
            // Found a repcode match. Extend forward.
            let mut m_len = MIN_MATCH;
            m_len += count_match(
                src,
                ip + m_len,
                src,
                ip + m_len - rep0 as usize,
                limit + MIN_MATCH - ip - m_len,
            );

            // Backward extension: count how many preceding bytes
            // also match, without mutating ip. We track the
            // extension as a count and apply it once at the end.
            // This avoids the "backward-extend then advance" bug
            // where the acceptance check could fire with ip
            // already decremented, leaving us at the original ip
            // after `ip += 1`.
            let mut back = 0usize;
            while ip > anchor + back
                && ip > rep0 as usize + back
                && src[ip - 1 - back] == src[ip - 1 - rep0 as usize - back]
            {
                back += 1;
            }
            m_len += back;

            // Acceptance check: only use matches that meet the
            // configured minimum match length.
            if m_len < min_match {
                // Too short; treat as literal. ip is NOT modified
                // here (no backward extension was applied).
                ip += 1;
                continue;
            }

            // Apply the backward extension by shifting the match
            // start left by `back` positions. The literal length
            // is correspondingly shorter.
            ip -= back;
            let lit_len = (ip - anchor) as u32;
            seq_store.literals.extend_from_slice(&src[anchor..ip]);
            seq_store.sequences.push(RawSequence {
                literal_length: lit_len,
                match_length: m_len as u32,
                offset: rep0,
            });

            // Rotate repeat offsets.
            rotate_reps(&mut seq_store.rep_offsets, rep0);

            // Insert positions into hash table, advance.
            insert_range(ms, src, ip, m_len);
            ip += m_len;
            anchor = ip;
            continue;
        }

        // Hash current position.
        let h = hash4(src, ip, h_bits);
        let candidate = ms.hash_table[h as usize] as usize;

        // Update hash table with current position.
        ms.hash_table[h as usize] = ip as u32;

        // Check candidate: must be within window and match 4 bytes.
        if candidate > 0 && candidate < ip {
            let dist = ip - candidate;
            if dist < BLOCK_MAX_SIZE {
                // Verify 4-byte match.
                if src[ip..ip + MIN_MATCH] == src[candidate..candidate + MIN_MATCH] {
                    // Extend forward.
                    let mut m_len = MIN_MATCH;
                    m_len += count_match(
                        src,
                        ip + m_len,
                        src,
                        candidate + m_len,
                        limit + MIN_MATCH - ip - m_len,
                    );

                    // Backward extension as a count (see rep0 path).
                    let mut back = 0usize;
                    while ip > anchor + back
                        && candidate > back
                        && src[ip - 1 - back] == src[candidate - 1 - back]
                    {
                        back += 1;
                    }
                    m_len += back;

                    // Acceptance check.
                    if m_len < min_match {
                        ip += 1;
                        continue;
                    }

                    ip -= back;
                    let lit_len = (ip - anchor) as u32;
                    let offset = dist as u32;
                    seq_store.literals.extend_from_slice(&src[anchor..ip]);
                    seq_store.sequences.push(RawSequence {
                        literal_length: lit_len,
                        match_length: m_len as u32,
                        offset,
                    });

                    // Update repeat offsets.
                    rotate_reps(&mut seq_store.rep_offsets, offset);

                    // Insert positions into hash table, advance.
                    insert_range(ms, src, ip, m_len);
                    ip += m_len;
                    anchor = ip;
                    continue;
                }
            }
        }

        ip += 1;
    }

    // Emit trailing literals.
    if anchor < src.len() {
        seq_store.literals.extend_from_slice(&src[anchor..]);
    }
    src.len() - anchor
}

/// Lazy parser (look-ahead-1). At each position with a match, checks
/// if position+1 has a longer match. If so, emits a literal and defers.
///
/// Used for ZSTD levels 6-7 (Lazy strategy).
pub fn compress_block_lazy(
    src: &[u8],
    seq_store: &mut SeqStore,
    ms: &mut MatchState,
    min_match: usize,
) -> usize {
    if src.len() < min_match.max(MIN_MATCH) + 1 {
        seq_store.literals.extend_from_slice(src);
        return src.len();
    }

    let h_bits = ms.hash_log;
    let mut anchor: usize = 0;
    let mut ip: usize = 1;
    let limit = src.len().saturating_sub(min_match.max(MIN_MATCH));

    while ip < limit {
        let m1 = find_best_match(src, ip, h_bits, ms, min_match, limit);

        if let Some((dist1, len1)) = m1 {
            // Look ahead: check position ip+1 (read-only probe, no hash update).
            let m2 = if ip + 1 < limit {
                probe_match(src, ip + 1, h_bits, ms, min_match, limit)
            } else {
                None
            };

            let defer = match m2 {
                Some((_, len2)) => len2 > len1 + 1,
                None => false,
            };

            if defer {
                // Emit literal, try again at ip+1.
                ip += 1;
            } else {
                // Accept match at ip.
                let lit_len = (ip - anchor) as u32;
                seq_store.literals.extend_from_slice(&src[anchor..ip]);
                let offset = dist1 as u32;
                seq_store.sequences.push(RawSequence {
                    literal_length: lit_len,
                    match_length: len1 as u32,
                    offset,
                });
                rotate_reps(&mut seq_store.rep_offsets, offset);
                insert_range(ms, src, ip, len1);
                ip += len1;
                anchor = ip;
            }
        } else {
            ip += 1;
        }
    }

    if anchor < src.len() {
        seq_store.literals.extend_from_slice(&src[anchor..]);
    }
    src.len() - anchor
}

/// Lazy2 parser (look-ahead-2). Checks positions ip+1 AND ip+2 before
/// deciding. Used for ZSTD levels 8-12 (Lazy2 strategy) and as a
/// fallback for higher levels (Btopt/Btultra).
pub fn compress_block_lazy2(
    src: &[u8],
    seq_store: &mut SeqStore,
    ms: &mut MatchState,
    min_match: usize,
) -> usize {
    if src.len() < min_match.max(MIN_MATCH) + 1 {
        seq_store.literals.extend_from_slice(src);
        return src.len();
    }

    let h_bits = ms.hash_log;
    let mut anchor: usize = 0;
    let mut ip: usize = 1;
    let limit = src.len().saturating_sub(min_match.max(MIN_MATCH));

    while ip < limit {
        let m1 = find_best_match(src, ip, h_bits, ms, min_match, limit);

        if let Some((dist1, len1)) = m1 {
            // Look ahead 2 positions (read-only probes).
            let m2 = if ip + 1 < limit {
                probe_match(src, ip + 1, h_bits, ms, min_match, limit)
            } else {
                None
            };
            let m3 = if ip + 2 < limit {
                probe_match(src, ip + 2, h_bits, ms, min_match, limit)
            } else {
                None
            };

            // Defer if either look-ahead position has a better match.
            let defer1 = matches!(m2, Some((_, l)) if l > len1 + 1);
            let defer2 = matches!(m3, Some((_, l)) if l > len1 + 2);

            if defer1 || defer2 {
                ip += 1;
            } else {
                let lit_len = (ip - anchor) as u32;
                seq_store.literals.extend_from_slice(&src[anchor..ip]);
                let offset = dist1 as u32;
                seq_store.sequences.push(RawSequence {
                    literal_length: lit_len,
                    match_length: len1 as u32,
                    offset,
                });
                rotate_reps(&mut seq_store.rep_offsets, offset);
                insert_range(ms, src, ip, len1);
                ip += len1;
                anchor = ip;
            }
        } else {
            ip += 1;
        }
    }

    if anchor < src.len() {
        seq_store.literals.extend_from_slice(&src[anchor..]);
    }
    src.len() - anchor
}

/// Find the best match at `ip` using a single hash probe. Returns
/// `(distance, length)` or `None`.
///
/// This is the shared match-finding core used by all parsers. It:
/// 1. Hashes 4 bytes at `ip`.
/// 2. Updates the hash table.
/// 3. Checks the candidate for a valid match.
/// 4. Extends the match forward.
fn find_best_match(
    src: &[u8],
    ip: usize,
    h_bits: u32,
    ms: &mut MatchState,
    min_match: usize,
    limit: usize,
) -> Option<(usize, usize)> {
    if ip + MIN_MATCH > src.len() {
        return None;
    }

    // Chain-walking path (lazy/lazy2 strategies with max_chain > 0).
    if ms.max_chain > 0 && !ms.chain.is_empty() {
        return find_best_match_chain(src, ip, h_bits, ms, min_match, limit);
    }

    // Single-probe path (Fast/Greedy strategies — unchanged).
    // Hash probe.
    let h = hash4(src, ip, h_bits);
    let candidate = ms.hash_table[h as usize] as usize;
    ms.hash_table[h as usize] = ip as u32;

    if candidate == 0 || candidate >= ip {
        return None;
    }

    let dist = ip - candidate;
    if dist >= BLOCK_MAX_SIZE {
        return None;
    }

    if candidate + MIN_MATCH > src.len() {
        return None;
    }

    if src[ip..ip + MIN_MATCH] != src[candidate..candidate + MIN_MATCH] {
        return None;
    }

    let mut m_len = MIN_MATCH;
    m_len += count_match(
        src,
        ip + m_len,
        src,
        candidate + m_len,
        limit + MIN_MATCH - ip - m_len,
    );

    if m_len >= min_match {
        Some((dist, m_len))
    } else {
        None
    }
}

/// Chain-walking match finder. Walks up to `ms.max_chain` entries in
/// the hash chain to find the longest match at `ip`.
///
/// Called by `find_best_match` when `ms.max_chain > 0`. The
/// single-probe path (Fast/Greedy) is in `find_best_match` and is
/// completely unaffected by this function.
fn find_best_match_chain(
    src: &[u8],
    ip: usize,
    h_bits: u32,
    ms: &mut MatchState,
    min_match: usize,
    limit: usize,
) -> Option<(usize, usize)> {
    let h = hash4(src, ip, h_bits);

    // Insert into hash chain BEFORE searching so subsequent positions
    // can find this one.
    let mut candidate = ms.hash_table[h as usize] as usize;
    if ip < ms.chain.len() {
        ms.chain[ip] = ms.hash_table[h as usize];
    }
    ms.hash_table[h as usize] = ip as u32;

    // Use the SAME count_match limit as `probe_match` so lazy / lazy2
    // look-ahead comparisons aren't biased by inconsistent length
    // caps. Previously this used `limit - ip` which gave chain-found
    // matches a tighter cap than probe matches, causing the lazy2
    // deferral check to spuriously fire on long matches and stall
    // the encoder at one-position-at-a-time on highly repetitive
    // inputs (TODO: ZSTD L12+ regression).
    let max_extend = (limit + MIN_MATCH).saturating_sub(ip).min(BLOCK_MAX_SIZE);
    let mut best_len: usize = 0;
    let mut best_dist: usize = 0;
    let max_walk = ms.max_chain;

    for _ in 0..max_walk {
        if candidate == 0 || candidate >= ip {
            break;
        }
        let dist = ip - candidate;
        if dist >= BLOCK_MAX_SIZE {
            break;
        }
        if candidate + MIN_MATCH <= src.len()
            && src[ip..ip + MIN_MATCH] == src[candidate..candidate + MIN_MATCH]
        {
            let m_len = MIN_MATCH
                + count_match(
                    src,
                    ip + MIN_MATCH,
                    src,
                    candidate + MIN_MATCH,
                    max_extend.saturating_sub(MIN_MATCH),
                );
            if m_len > best_len {
                best_len = m_len;
                best_dist = dist;
            }
        }
        // Walk to previous entry in chain.
        if candidate < ms.chain.len() {
            candidate = ms.chain[candidate] as usize;
        } else {
            break;
        }
    }

    if best_len >= min_match && best_dist > 0 {
        Some((best_dist, best_len))
    } else {
        None
    }
}

/// Read-only match probe for look-ahead positions. Does NOT update
/// the hash table — used by lazy/lazy2 parsers to peek at future
/// positions without corrupting the hash state.
fn probe_match(
    src: &[u8],
    ip: usize,
    h_bits: u32,
    ms: &MatchState,
    min_match: usize,
    limit: usize,
) -> Option<(usize, usize)> {
    if ip + MIN_MATCH > src.len() {
        return None;
    }

    let h = hash4(src, ip, h_bits);
    let candidate = ms.hash_table[h as usize] as usize;

    if candidate == 0 || candidate >= ip {
        return None;
    }

    let dist = ip - candidate;
    if dist >= BLOCK_MAX_SIZE {
        return None;
    }

    if candidate + MIN_MATCH > src.len() {
        return None;
    }

    if src[ip..ip + MIN_MATCH] != src[candidate..candidate + MIN_MATCH] {
        return None;
    }

    let mut m_len = MIN_MATCH;
    m_len += count_match(
        src,
        ip + m_len,
        src,
        candidate + m_len,
        limit + MIN_MATCH - ip - m_len,
    );

    if m_len >= min_match {
        Some((dist, m_len))
    } else {
        None
    }
}

/// Insert hash entries for positions `[start, start+len)` into the hash
/// table. Matches C's post-match hash filling. Only inserts every other
/// position (the C fast parser inserts positions `ip` and `ip+2` after
/// a match, for performance).
fn insert_range(ms: &mut MatchState, src: &[u8], start: usize, len: usize) {
    // Insert hash entries for positions within a match. Also maintain
    // the hash chain if enabled, so subsequent chain walks find these.
    if start + MIN_MATCH <= src.len() {
        let h = hash4(src, start, ms.hash_log);
        if start < ms.chain.len() {
            ms.chain[start] = ms.hash_table[h as usize];
        }
        ms.hash_table[h as usize] = start as u32;
    }
    if start + len >= 2 && start + len - 2 + MIN_MATCH <= src.len() {
        let pos = start + len - 2;
        let h = hash4(src, pos, ms.hash_log);
        if pos < ms.chain.len() {
            ms.chain[pos] = ms.hash_table[h as usize];
        }
        ms.hash_table[h as usize] = pos as u32;
    }
}

/// Rotate the repeat offset array when a new offset is used.
/// The new offset becomes rep[0], the old rep[0] becomes rep[1], etc.
pub(crate) fn rotate_reps(reps: &mut [u32; REP_NUM], new_offset: u32) {
    if reps[0] == new_offset {
        // Same as rep[0] — no rotation needed.
    } else if reps[1] == new_offset {
        // Was rep[1]: swap rep[0] and rep[1].
        reps.swap(0, 1);
    } else if reps[2] == new_offset {
        // Was rep[2]: promote to rep[0], shift others down.
        reps[2] = reps[1];
        reps[1] = reps[0];
        reps[0] = new_offset;
    } else {
        // New offset: shift all down.
        reps[2] = reps[1];
        reps[1] = reps[0];
        reps[0] = new_offset;
    }
}

// ---------------------------------------------------------------------------
// Dictionary-prefix variants.
//
// These operate over `src = dict_content ++ plaintext`, with positions
// `[0, prefix_len)` being pre-seeded dictionary content (already
// inserted into the hash table via `MatchState::seed_prefix`).
//
// They iterate `[prefix_len, src.len())`, find matches that may point
// back into `[0, prefix_len)` (dictionary), and emit literals +
// sequences describing only the plaintext region. The decoder must
// prime its output window with `src[..prefix_len]` so back-references
// into the dictionary resolve.
// ---------------------------------------------------------------------------

/// Fast (greedy, single-match) parser over `src[prefix_len..]`,
/// treating `src[..prefix_len]` as pre-seeded dictionary content.
/// Faithful port of ZSTD_compressBlock_fast_noDict_generic (the
/// 1.5.x 4-position pipeline): ip0/ip1 adjacent with ip2/ip3 at the
/// step offset, repcode probing ahead at ip2, dual rep offsets with
/// the post-match rep2 chain, and kSearchStrength step acceleration.
/// Post-match table fill (current0+2 and ip0-2) plus the immediate
/// rep2 ride: while read32(ip0) == read32(ip0 - rep2), store a
/// swapped-rep sequence (the C's rep_offset2 chain after matches).
#[allow(clippy::too_many_arguments)]
fn post_match_fill_and_reps(
    src: &[u8],
    seq_store: &mut SeqStore,
    ms: &mut MatchState,
    m_start: usize,
    ip0: &mut usize,
    anchor: &mut usize,
    rep1: &mut u32,
    rep2: &mut u32,
    hash_at: &dyn Fn(usize) -> usize,
    ilimit: usize,
    iend: usize,
) -> bool {
    let _ = anchor;
    if *ip0 <= ilimit {
        // C fills TWO entries per match: match_start+2 and
        // match_end-2. The start+2 entry keeps a fresh position from
        // inside the match region visible for later lookups.
        if m_start + 2 + 4 <= src.len() {
            let p0 = m_start + 2;
            ms.hash_table[hash_at(p0)] = p0 as u32;
        }
        let p1 = (*ip0).saturating_sub(2);
        ms.hash_table[hash_at(p1)] = p1 as u32;
        while *rep2 > 0 && *ip0 + 4 <= iend && *ip0 >= *rep2 as usize {
            let r = read32_at(src, *ip0);
            if r != read32_at(src, *ip0 - *rep2 as usize) {
                break;
            }
            let mut r_length = 4 + count_match(
                src,
                *ip0 + 4,
                src,
                *ip0 + 4 - *rep2 as usize,
                iend - *ip0 - 4,
            );
            let tmp = *rep2;
            *rep2 = *rep1;
            *rep1 = tmp;
            ms.hash_table[hash_at(*ip0)] = *ip0 as u32;
            *ip0 += r_length;
            // Store a zero-literal rep1 sequence (offset = the
            // promoted rep value; rotate is a no-op since it equals
            // reps[0]).
            seq_store.sequences.push(RawSequence {
                literal_length: 0,
                match_length: r_length as u32,
                offset: tmp,
            });
            r_length = 0;
            let _ = r_length;
        }
    }
    true
}

fn read32_at(src: &[u8], p: usize) -> u32 {
    u32::from_le_bytes(src[p..p + 4].try_into().unwrap())
}

pub fn compress_block_fast4_with_prefix(
    src: &[u8],
    prefix_len: usize,
    seq_store: &mut SeqStore,
    ms: &mut MatchState,
    min_match: usize,
    max_dist: usize,
) -> usize {
    let mm = min_match.max(MIN_MATCH);
    // Pre-allocate for the whole block — the growth-doubling of the
    // literals + sequences Vecs was ~10% of encode on text L1
    // (measured: 22+10 realloc samples in a 6436-sample profile).
    let cap = src.len() - prefix_len;
    seq_store.literals.reserve(cap);
    seq_store.sequences.reserve(cap / 4 + 16);
    if src.len() < prefix_len + 16 {
        seq_store.literals.extend_from_slice(&src[prefix_len..]);
        return src.len() - prefix_len;
    }
    let h_bits = ms.hash_log;
    // C ZSTD_hashPtr keyed on mls (5/6/7 at L1-4, 4 otherwise).
    let hash_at = |p: usize| -> usize {
        // Fast path for mls=4 (L1): single u32 load + multiply — no
        // buffer fill, no avail computation, no match dispatch. mm is
        // loop-invariant so the branch is always predicted.
        if mm == 4 {
            let v = u32::from_le_bytes(src[p..p + 4].try_into().unwrap());
            return ((v.wrapping_mul(2_654_435_761) >> (32 - h_bits.min(32))) as usize)
                & ((1usize << h_bits.min(32)) - 1);
        }
        let avail = (src.len() - p).min(mm.max(4));
        if avail < 4 {
            return 0;
        }
        // Issue #710: this closure showed ~7/9 CPU samples under
        // platform_memmove — the zero-padded copy_from_slice lowered to a
        // memmove per hash. C instantiates ZSTD_fast per-mls with plain
        // fixed-width loads. For mm 5/6/7 the hash shifts left by
        // (64 - mm*8), so a full 8-byte load is bit-identical whenever
        // 8 bytes are readable; only the cold tail keeps the zero-padded
        // partial copy.
        if p + 8 <= src.len() {
            let v64 = u64::from_le_bytes(src[p..p + 8].try_into().unwrap());
            return match mm {
                5 => {
                    (((v64 << 24).wrapping_mul(889_523_592_379) >> (64 - h_bits)) as usize)
                        & ((1usize << h_bits) - 1)
                }
                6 => {
                    (((v64 << 16).wrapping_mul(227_718_039_650_203) >> (64 - h_bits)) as usize)
                        & ((1usize << h_bits) - 1)
                }
                7 => {
                    (((v64 << 8).wrapping_mul(58_295_818_150_454_627) >> (64 - h_bits)) as usize)
                        & ((1usize << h_bits) - 1)
                }
                _ => {
                    return (((u32::from_le_bytes(src[p..p + 4].try_into().unwrap())
                        .wrapping_mul(2_654_435_761))
                        >> (32 - h_bits.min(32))) as usize)
                        & ((1usize << h_bits.min(32)) - 1)
                }
            };
        }
        let mut buf = [0u8; 8];
        buf[..avail].copy_from_slice(&src[p..p + avail]);
        let v64 = match mm {
            5 => (u64::from_le_bytes(buf) << 24).wrapping_mul(889_523_592_379),
            6 => (u64::from_le_bytes(buf) << 16).wrapping_mul(227_718_039_650_203),
            7 => (u64::from_le_bytes(buf) << 8).wrapping_mul(58_295_818_150_454_627),
            _ => {
                return (((u32::from_le_bytes(buf[..4].try_into().unwrap())
                    .wrapping_mul(2_654_435_761))
                    >> (32 - h_bits.min(32))) as usize)
                    & ((1usize << h_bits.min(32)) - 1)
            }
        };
        (((v64 >> (64 - h_bits)) as usize) & ((1usize << h_bits) - 1)).min((1usize << h_bits) - 1)
    };
    let read32 = |p: usize| -> u32 { u32::from_le_bytes(src[p..p + 4].try_into().unwrap()) };

    let step_size = 2usize; // targetLength 0 at L1/L2 => 0 + !(0) + 1
    let k_step_incr = 128usize;
    let iend = src.len();
    let ilimit = iend.saturating_sub(8);
    let mut anchor = prefix_len;
    let mut ip0 = if prefix_len == 0 { 1 } else { prefix_len };
    let mut rep1 = seq_store.rep_offsets[0];
    let mut rep2 = seq_store.rep_offsets[1];
    let (offset_saved1, offset_saved2) = if prefix_len == 0 {
        // Frame start: reps are the spec defaults, never "restored".
        (rep1, rep2)
    } else {
        (rep1, rep2)
    };

    'outer: while ip0 + 3 < ilimit {
        let mut step = step_size;
        let mut next_step = ip0 + k_step_incr;
        let mut ip1 = ip0 + 1;
        let mut ip2 = ip0 + step;
        let mut ip3 = ip2 + 1;
        if ip3 >= ilimit {
            break;
        }
        let mut hash0 = hash_at(ip0);
        let mut hash1 = hash_at(ip1);
        let mut match_idx = ms.hash_table[hash0] as usize;
        let mut current0;

        loop {
            // C writes the current position into its bucket at the
            // top of every pipeline iteration (`hashTable[hash0] =
            // current0`) — match_idx already holds the previous
            // occupant read at the advance site. Without this, half
            // the visited positions never enter the table (the
            // advance-site write only covers the other half).
            ms.hash_table[hash0] = ip0 as u32;

            // Repcode probe at ip2 (reads 4 bytes at ip2 - rep1).
            if rep1 > 0
                && ip2 >= rep1 as usize
                && ip2 + 4 <= iend
                && read32(ip2) == read32(ip2 - rep1 as usize)
            {
                ip0 = ip2;
                let mut match0 = ip0 - rep1 as usize;
                // mLength = (ip0[-1] == match0[-1]) ? 5 : 4, pre-shifted.
                let back =
                    usize::from(ip0 > anchor && match0 > 0 && src[ip0 - 1] == src[match0 - 1]);
                ip0 -= back;
                match0 -= back;
                let mut m_length = 4 + back;
                m_length += count_match(
                    src,
                    ip0 + m_length,
                    src,
                    match0 + m_length,
                    iend - ip0 - m_length,
                );
                store_seq(
                    src,
                    seq_store,
                    &mut anchor,
                    ip0,
                    rep1 as u32,
                    m_length as u32,
                );
                // hash1 write: ip1 < ip2, safe pre-write.
                ms.hash_table[hash1] = ip1 as u32;
                let m_start = ip0;
                ip0 += m_length;
                // Post-match fill + immediate rep2 chain.
                if post_match_fill_and_reps(
                    src,
                    seq_store,
                    ms,
                    m_start,
                    &mut ip0,
                    &mut anchor,
                    &mut rep1,
                    &mut rep2,
                    &hash_at,
                    ilimit,
                    iend,
                ) {
                    anchor = ip0;
                    continue 'outer;
                }
                anchor = ip0;
                continue 'outer;
            }

            // Hash match at ip0 (4-byte compare like the C).
            if match_idx > 0
                && ip0 - match_idx < max_dist
                && match_idx + 4 <= iend
                && read32(ip0) == read32(match_idx)
            {
                ms.hash_table[hash1] = ip1 as u32;
                let mut m0 = match_idx;
                let new_off = (ip0 - m0) as u32;
                rep2 = rep1;
                rep1 = new_off;
                let mut m_length = 4usize;
                while ip0 > anchor && m0 > 0 && src[ip0 - 1] == src[m0 - 1] {
                    ip0 -= 1;
                    m0 -= 1;
                    m_length += 1;
                }
                m_length += count_match(
                    src,
                    ip0 + m_length,
                    src,
                    m0 + m_length,
                    iend - ip0 - m_length,
                );
                store_seq(src, seq_store, &mut anchor, ip0, new_off, m_length as u32);
                let m_start = ip0;
                ip0 += m_length;
                if post_match_fill_and_reps(
                    src,
                    seq_store,
                    ms,
                    m_start,
                    &mut ip0,
                    &mut anchor,
                    &mut rep1,
                    &mut rep2,
                    &hash_at,
                    ilimit,
                    iend,
                ) {
                    anchor = ip0;
                    continue 'outer;
                }
                anchor = ip0;
                continue 'outer;
            }

            // Advance pipeline: lookup ip1, hash ip2, shift positions.
            match_idx = ms.hash_table[hash1] as usize;
            hash0 = hash1;
            hash1 = hash_at(ip2);
            ip0 = ip1;
            ip1 = ip2;
            ip2 = ip3;
            current0 = ip0;
            ms.hash_table[hash0] = current0 as u32;

            // Hash match at the (new) ip0.
            if match_idx > 0
                && ip0 - match_idx < max_dist
                && match_idx + 4 <= iend
                && read32(ip0) == read32(match_idx)
            {
                if step <= 4 {
                    ms.hash_table[hash1] = ip1 as u32;
                }
                let mut m0 = match_idx;
                let new_off = (ip0 - m0) as u32;
                rep2 = rep1;
                rep1 = new_off;
                let mut m_length = 4usize;
                while ip0 > anchor && m0 > 0 && src[ip0 - 1] == src[m0 - 1] {
                    ip0 -= 1;
                    m0 -= 1;
                    m_length += 1;
                }
                m_length += count_match(
                    src,
                    ip0 + m_length,
                    src,
                    m0 + m_length,
                    iend - ip0 - m_length,
                );
                store_seq(src, seq_store, &mut anchor, ip0, new_off, m_length as u32);
                let m_start = ip0;
                ip0 += m_length;
                if post_match_fill_and_reps(
                    src,
                    seq_store,
                    ms,
                    m_start,
                    &mut ip0,
                    &mut anchor,
                    &mut rep1,
                    &mut rep2,
                    &hash_at,
                    ilimit,
                    iend,
                ) {
                    anchor = ip0;
                    continue 'outer;
                }
                anchor = ip0;
                continue 'outer;
            }

            match_idx = ms.hash_table[hash1] as usize;
            hash0 = hash1;
            hash1 = hash_at(ip2);
            ip0 = ip1;
            ip1 = ip2;
            ip2 = ip0 + step;
            ip3 = ip1 + step;
            if ip2 >= next_step {
                step += 1;
                next_step += k_step_incr;
            }
            if ip3 >= ilimit {
                break;
            }
        }
        break;
    }

    // Restore/propagate reps (the C's offsetSaved dance collapses to
    // carrying forward whatever is current for our block model).
    seq_store.rep_offsets[0] = if rep1 > 0 { rep1 } else { offset_saved1 };
    seq_store.rep_offsets[1] = if rep2 > 0 { rep2 } else { offset_saved2 };
    seq_store.rep_offsets[2] = 8; // unchanged by this parser
    if anchor < iend {
        seq_store.literals.extend_from_slice(&src[anchor..iend]);
    }
    static FAST_STATS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *FAST_STATS.get_or_init(|| std::env::var("ZSTD_FAST_STATS").is_ok()) {
        let mbytes: u32 = seq_store.sequences.iter().map(|s| s.match_length).sum();
        eprintln!(
            "FAST4 mm={mm} hbits={h_bits} seqs={} lits={} mbytes={mbytes}",
            seq_store.sequences.len(),
            seq_store.literals.len(),
        );
    }
    iend - anchor
}

/// `ZSTD_storeSeq` equivalent: literals [anchor..ip), sequence with
/// the real offset, rep rotation.
fn store_seq(
    src: &[u8],
    seq_store: &mut SeqStore,
    anchor: &mut usize,
    ip: usize,
    offset: u32,
    m_len: u32,
) {
    seq_store.literals.extend_from_slice(&src[*anchor..ip]);
    seq_store.sequences.push(RawSequence {
        literal_length: (ip - *anchor) as u32,
        match_length: m_len,
        offset,
    });
    rotate_reps(&mut seq_store.rep_offsets, offset);
    *anchor = ip;
}

pub fn compress_block_fast_with_prefix(
    src: &[u8],
    prefix_len: usize,
    seq_store: &mut SeqStore,
    ms: &mut MatchState,
    min_match: usize,
) -> usize {
    let mm = min_match.max(MIN_MATCH);
    if src.len() < prefix_len + mm + 1 {
        seq_store.literals.extend_from_slice(&src[prefix_len..]);
        return src.len() - prefix_len;
    }

    let h_bits = ms.hash_log;
    let mut anchor: usize = prefix_len;
    let mut ip: usize = if prefix_len == 0 { 1 } else { prefix_len };
    let limit = src.len().saturating_sub(mm);

    while ip < limit {
        // Check repcode.
        let rep0 = seq_store.rep_offsets[0];
        if rep0 > 0
            && ip > rep0 as usize
            && src[ip..ip + MIN_MATCH] == src[ip - rep0 as usize..ip - rep0 as usize + MIN_MATCH]
        {
            let mut m_len = MIN_MATCH;
            m_len += count_match(
                src,
                ip + m_len,
                src,
                ip + m_len - rep0 as usize,
                limit + MIN_MATCH - ip - m_len,
            );

            // Backward extension as a count (see
            // compress_block_with_min_match for the rationale).
            let mut back = 0usize;
            while ip > anchor + back
                && ip > rep0 as usize + back
                && src[ip - 1 - back] == src[ip - 1 - rep0 as usize - back]
            {
                back += 1;
            }
            m_len += back;

            if m_len < min_match {
                ip += 1;
                continue;
            }

            ip -= back;
            let lit_len = (ip - anchor) as u32;
            seq_store.literals.extend_from_slice(&src[anchor..ip]);
            seq_store.sequences.push(RawSequence {
                literal_length: lit_len,
                match_length: m_len as u32,
                offset: rep0,
            });
            rotate_reps(&mut seq_store.rep_offsets, rep0);
            insert_range_absolute(ms, src, ip, m_len);
            ip += m_len;
            anchor = ip;
            continue;
        }

        // Hash + candidate lookup.
        let h = hash4(src, ip, h_bits);
        let candidate = ms.hash_table[h as usize] as usize;
        ms.hash_table[h as usize] = ip as u32;

        if candidate > 0 && candidate < ip {
            let dist = ip - candidate;
            if dist < BLOCK_MAX_SIZE
                && candidate + MIN_MATCH <= src.len()
                && src[ip..ip + MIN_MATCH] == src[candidate..candidate + MIN_MATCH]
            {
                let mut m_len = MIN_MATCH;
                m_len += count_match(
                    src,
                    ip + m_len,
                    src,
                    candidate + m_len,
                    limit + MIN_MATCH - ip - m_len,
                );

                let mut back = 0usize;
                while ip > anchor + back
                    && candidate > back
                    && src[ip - 1 - back] == src[candidate - 1 - back]
                {
                    back += 1;
                }
                m_len += back;

                if m_len < min_match {
                    ip += 1;
                    continue;
                }

                ip -= back;
                let lit_len = (ip - anchor) as u32;
                let offset = dist as u32;
                seq_store.literals.extend_from_slice(&src[anchor..ip]);
                seq_store.sequences.push(RawSequence {
                    literal_length: lit_len,
                    match_length: m_len as u32,
                    offset,
                });
                rotate_reps(&mut seq_store.rep_offsets, offset);
                insert_range_absolute(ms, src, ip, m_len);
                ip += m_len;
                anchor = ip;
                continue;
            }
        }

        // Suppress unused-assignment warning when candidate is set but unused.
        let _ = candidate;
        ip += 1;
    }

    if anchor < src.len() {
        seq_store.literals.extend_from_slice(&src[anchor..]);
    }
    src.len() - anchor
}

/// Lazy parser with dictionary prefix. Same algorithm as
/// [`compress_block_lazy`] but operates over `src[prefix_len..]` with
/// `src[..prefix_len]` as pre-seeded dictionary content.
pub fn compress_block_lazy_with_prefix(
    src: &[u8],
    prefix_len: usize,
    seq_store: &mut SeqStore,
    ms: &mut MatchState,
    min_match: usize,
) -> usize {
    let mm = min_match.max(MIN_MATCH);
    if src.len() < prefix_len + mm + 1 {
        seq_store.literals.extend_from_slice(&src[prefix_len..]);
        return src.len() - prefix_len;
    }

    let h_bits = ms.hash_log;
    let mut anchor: usize = prefix_len;
    let mut ip: usize = if prefix_len == 0 { 1 } else { prefix_len };
    let limit = src.len().saturating_sub(mm);

    while ip < limit {
        let m1 = find_best_match_absolute(src, ip, h_bits, ms, min_match, limit);

        if let Some((dist1, len1)) = m1 {
            let m2 = if ip + 1 < limit {
                probe_match_absolute(src, ip + 1, h_bits, ms, min_match, limit)
            } else {
                None
            };

            let defer = match m2 {
                Some((_, len2)) => len2 > len1 + 1,
                None => false,
            };

            if defer {
                ip += 1;
            } else {
                let lit_len = (ip - anchor) as u32;
                seq_store.literals.extend_from_slice(&src[anchor..ip]);
                let offset = dist1 as u32;
                seq_store.sequences.push(RawSequence {
                    literal_length: lit_len,
                    match_length: len1 as u32,
                    offset,
                });
                rotate_reps(&mut seq_store.rep_offsets, offset);
                insert_range_absolute(ms, src, ip, len1);
                ip += len1;
                anchor = ip;
            }
        } else {
            ip += 1;
        }
    }

    if anchor < src.len() {
        seq_store.literals.extend_from_slice(&src[anchor..]);
    }
    src.len() - anchor
}

/// Lazy2 parser with dictionary prefix.
pub fn compress_block_lazy2_with_prefix(
    src: &[u8],
    prefix_len: usize,
    seq_store: &mut SeqStore,
    ms: &mut MatchState,
    min_match: usize,
) -> usize {
    let mm = min_match.max(MIN_MATCH);
    if src.len() < prefix_len + mm + 1 {
        seq_store.literals.extend_from_slice(&src[prefix_len..]);
        return src.len() - prefix_len;
    }

    let h_bits = ms.hash_log;
    let mut anchor: usize = prefix_len;
    let mut ip: usize = if prefix_len == 0 { 1 } else { prefix_len };
    let limit = src.len().saturating_sub(mm);

    while ip < limit {
        let m1 = find_best_match_absolute(src, ip, h_bits, ms, min_match, limit);

        if let Some((dist1, len1)) = m1 {
            let m2 = if ip + 1 < limit {
                probe_match_absolute(src, ip + 1, h_bits, ms, min_match, limit)
            } else {
                None
            };
            let m3 = if ip + 2 < limit {
                probe_match_absolute(src, ip + 2, h_bits, ms, min_match, limit)
            } else {
                None
            };

            let defer1 = matches!(m2, Some((_, l)) if l > len1 + 1);
            let defer2 = matches!(m3, Some((_, l)) if l > len1 + 2);

            if defer1 || defer2 {
                ip += 1;
            } else {
                let lit_len = (ip - anchor) as u32;
                seq_store.literals.extend_from_slice(&src[anchor..ip]);
                let offset = dist1 as u32;
                seq_store.sequences.push(RawSequence {
                    literal_length: lit_len,
                    match_length: len1 as u32,
                    offset,
                });
                rotate_reps(&mut seq_store.rep_offsets, offset);
                insert_range_absolute(ms, src, ip, len1);
                ip += len1;
                anchor = ip;
            }
        } else {
            ip += 1;
        }
    }

    if anchor < src.len() {
        seq_store.literals.extend_from_slice(&src[anchor..]);
    }
    src.len() - anchor
}

/// Find the best match at absolute position `ip` in `src`. Updates
/// the hash table. Same as `find_best_match` but uses absolute
/// positions (so candidates from the dictionary prefix are visible).
fn find_best_match_absolute(
    src: &[u8],
    ip: usize,
    h_bits: u32,
    ms: &mut MatchState,
    min_match: usize,
    limit: usize,
) -> Option<(usize, usize)> {
    if ip + MIN_MATCH > src.len() {
        return None;
    }
    let h = hash4(src, ip, h_bits);
    let candidate = ms.hash_table[h as usize] as usize;
    ms.hash_table[h as usize] = ip as u32;

    if candidate == 0 || candidate >= ip {
        return None;
    }
    let dist = ip - candidate;
    if dist >= BLOCK_MAX_SIZE {
        return None;
    }
    if candidate + MIN_MATCH > src.len() {
        return None;
    }
    if src[ip..ip + MIN_MATCH] != src[candidate..candidate + MIN_MATCH] {
        return None;
    }
    let mut m_len = MIN_MATCH;
    m_len += count_match(
        src,
        ip + m_len,
        src,
        candidate + m_len,
        limit + MIN_MATCH - ip - m_len,
    );
    if m_len >= min_match {
        Some((dist, m_len))
    } else {
        None
    }
}

/// Read-only match probe using absolute positions.
fn probe_match_absolute(
    src: &[u8],
    ip: usize,
    h_bits: u32,
    ms: &MatchState,
    min_match: usize,
    limit: usize,
) -> Option<(usize, usize)> {
    if ip + MIN_MATCH > src.len() {
        return None;
    }
    let h = hash4(src, ip, h_bits);
    let candidate = ms.hash_table[h as usize] as usize;
    if candidate == 0 || candidate >= ip {
        return None;
    }
    let dist = ip - candidate;
    if dist >= BLOCK_MAX_SIZE {
        return None;
    }
    if candidate + MIN_MATCH > src.len() {
        return None;
    }
    if src[ip..ip + MIN_MATCH] != src[candidate..candidate + MIN_MATCH] {
        return None;
    }
    let mut m_len = MIN_MATCH;
    m_len += count_match(
        src,
        ip + m_len,
        src,
        candidate + m_len,
        limit + MIN_MATCH - ip - m_len,
    );
    if m_len >= min_match {
        Some((dist, m_len))
    } else {
        None
    }
}

/// Insert hash entries for positions `[start, start+len)` — same as
/// `insert_range` but the function is already position-absolute.
fn insert_range_absolute(ms: &mut MatchState, src: &[u8], start: usize, len: usize) {
    if start + MIN_MATCH <= src.len() {
        let h = hash4(src, start, ms.hash_log);
        ms.hash_table[h as usize] = start as u32;
    }
    if start + len >= 2 && start + len - 2 + MIN_MATCH <= src.len() {
        let pos = start + len - 2;
        let h = hash4(src, pos, ms.hash_log);
        ms.hash_table[h as usize] = pos as u32;
    }
}
// ---------------------------------------------------------------------------
// LDM (Long-Distance Matching) parser — for ZSTD levels ≥ 19.
//
// Extends the lazy2 parser with queries to a pre-populated sparse LDM
// hash table, finding matches at distances beyond the normal block
// window (up to the full frame window size).
//
// Key differences from `compress_block_lazy2_with_prefix`:
//   - Also queries `ldm` at each position for long-distance matches.
//   - Distance cap is `max_distance` (frame window), not BLOCK_MAX_SIZE.
//   - Hash table is NOT cleared between blocks (positions are absolute).
//   - Chain walking is disabled (single-probe + LDM only).
// ---------------------------------------------------------------------------

/// Maximum LDM chain entries to walk per position.
const LDM_MAX_CHAIN: u32 = 32;

/// Lazy2 parser with LDM support. Used at levels ≥ 19 (Btultra2
/// strategy) when the input is larger than one block.
///
/// `src` is the full plaintext truncated to `[..block_end]`. The parser
/// iterates `src[block_start..src.len())` — exactly one block's worth
/// of data. The normal hash table carries entries from all previous
/// blocks (not cleared between calls), enabling cross-block
/// short-distance matches. `ldm` provides cross-block long-distance
/// matches via sparse sampling.
pub fn compress_block_lazy2_with_ldm(
    src: &[u8],
    block_start: usize,
    seq_store: &mut SeqStore,
    ms: &mut MatchState,
    ldm: &LdmHashTable,
    min_match: usize,
    max_distance: usize,
) -> usize {
    let mm = min_match.max(MIN_MATCH);
    if src.len() < block_start + mm + 1 {
        seq_store.literals.extend_from_slice(&src[block_start..]);
        return src.len() - block_start;
    }

    let h_bits = ms.hash_log;
    let mut anchor: usize = block_start;
    let mut ip: usize = if block_start == 0 { 1 } else { block_start };
    let limit = src.len().saturating_sub(mm);

    while ip < limit {
        // Repcode check.
        let rep0 = seq_store.rep_offsets[0];
        if rep0 > 0
            && ip > rep0 as usize
            && ip + MIN_MATCH <= src.len()
            && src[ip..ip + MIN_MATCH] == src[ip - rep0 as usize..ip - rep0 as usize + MIN_MATCH]
        {
            let mut m_len = MIN_MATCH;
            m_len += count_match(
                src,
                ip + m_len,
                src,
                ip + m_len - rep0 as usize,
                limit + MIN_MATCH - ip - m_len,
            );

            let mut back = 0usize;
            while ip > anchor + back
                && ip > rep0 as usize + back
                && src[ip - 1 - back] == src[ip - 1 - rep0 as usize - back]
            {
                back += 1;
            }
            m_len += back;

            if m_len < min_match {
                ip += 1;
                continue;
            }

            ip -= back;
            let lit_len = (ip - anchor) as u32;
            seq_store.literals.extend_from_slice(&src[anchor..ip]);
            seq_store.sequences.push(RawSequence {
                literal_length: lit_len,
                match_length: m_len as u32,
                offset: rep0,
            });
            rotate_reps(&mut seq_store.rep_offsets, rep0);
            insert_range_absolute(ms, src, ip, m_len);
            ip += m_len;
            anchor = ip;
            continue;
        }

        // Find best match: normal hash table + LDM.
        let m1 = find_best_match_ldm(src, ip, h_bits, ms, ldm, min_match, max_distance);

        if let Some((dist1, len1)) = m1 {
            // Look ahead 2 positions (read-only probes).
            let m2 = if ip + 1 < limit {
                probe_match_ldm(src, ip + 1, h_bits, ms, ldm, min_match, max_distance)
            } else {
                None
            };
            let m3 = if ip + 2 < limit {
                probe_match_ldm(src, ip + 2, h_bits, ms, ldm, min_match, max_distance)
            } else {
                None
            };

            let defer1 = matches!(m2, Some((_, l)) if l > len1 + 1);
            let defer2 = matches!(m3, Some((_, l)) if l > len1 + 2);

            if defer1 || defer2 {
                ip += 1;
            } else {
                let lit_len = (ip - anchor) as u32;
                seq_store.literals.extend_from_slice(&src[anchor..ip]);
                let offset = dist1 as u32;
                seq_store.sequences.push(RawSequence {
                    literal_length: lit_len,
                    match_length: len1 as u32,
                    offset,
                });
                rotate_reps(&mut seq_store.rep_offsets, offset);
                insert_range_absolute(ms, src, ip, len1);
                ip += len1;
                anchor = ip;
            }
        } else {
            ip += 1;
        }
    }

    if anchor < src.len() {
        seq_store.literals.extend_from_slice(&src[anchor..]);
    }
    src.len() - anchor
}

/// Find the best match at `ip`, checking both the normal hash table
/// (short distances ≤ `max_distance`) and the LDM table (long
/// distances). Updates the normal hash table with `ip`.
fn find_best_match_ldm(
    src: &[u8],
    ip: usize,
    h_bits: u32,
    ms: &mut MatchState,
    ldm: &LdmHashTable,
    min_match: usize,
    max_distance: usize,
) -> Option<(usize, usize)> {
    if ip + MIN_MATCH > src.len() {
        return None;
    }

    // Normal hash table lookup (updates hash table).
    let h = hash4(src, ip, h_bits);
    let candidate = ms.hash_table[h as usize] as usize;
    ms.hash_table[h as usize] = ip as u32;

    let mut best_len: usize = 0;
    let mut best_dist: usize = 0;

    if candidate > 0 && candidate < ip {
        let dist = ip - candidate;
        if dist < max_distance
            && candidate + MIN_MATCH <= src.len()
            && src[ip..ip + MIN_MATCH] == src[candidate..candidate + MIN_MATCH]
        {
            best_len = MIN_MATCH
                + count_match(
                    src,
                    ip + MIN_MATCH,
                    src,
                    candidate + MIN_MATCH,
                    src.len().saturating_sub(ip + MIN_MATCH),
                );
            best_dist = dist;
        }
    }

    // Check LDM for a potentially longer match.
    if let Some(lm) = ldm.find_match(
        src,
        ip,
        max_distance as u32,
        LDM_MAX_CHAIN,
        min_match as u32,
    ) {
        if lm.length as usize > best_len {
            best_len = lm.length as usize;
            best_dist = lm.distance as usize;
        }
    }

    if best_len >= min_match && best_dist > 0 {
        Some((best_dist, best_len))
    } else {
        None
    }
}

/// Read-only match probe with LDM support. Does NOT update the hash
/// table. Used for lazy2 look-ahead.
fn probe_match_ldm(
    src: &[u8],
    ip: usize,
    h_bits: u32,
    ms: &MatchState,
    ldm: &LdmHashTable,
    min_match: usize,
    max_distance: usize,
) -> Option<(usize, usize)> {
    if ip + MIN_MATCH > src.len() {
        return None;
    }

    let mut best_len: usize = 0;
    let mut best_dist: usize = 0;

    // Normal hash table lookup (read-only).
    let h = hash4(src, ip, h_bits);
    let candidate = ms.hash_table[h as usize] as usize;
    if candidate > 0 && candidate < ip {
        let dist = ip - candidate;
        if dist < max_distance
            && candidate + MIN_MATCH <= src.len()
            && src[ip..ip + MIN_MATCH] == src[candidate..candidate + MIN_MATCH]
        {
            best_len = MIN_MATCH
                + count_match(
                    src,
                    ip + MIN_MATCH,
                    src,
                    candidate + MIN_MATCH,
                    src.len().saturating_sub(ip + MIN_MATCH),
                );
            best_dist = dist;
        }
    }

    // Check LDM (read-only).
    if let Some(lm) = ldm.find_match(
        src,
        ip,
        max_distance as u32,
        LDM_MAX_CHAIN,
        min_match as u32,
    ) {
        if lm.length as usize > best_len {
            best_len = lm.length as usize;
            best_dist = lm.distance as usize;
        }
    }

    if best_len >= min_match && best_dist > 0 {
        Some((best_dist, best_len))
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_input_produces_no_sequences() {
        let mut ss = SeqStore::new();
        let mut ms = MatchState::new(7);
        let trailing = compress_block_fast(b"", &mut ss, &mut ms);
        assert_eq!(trailing, 0);
        assert!(ss.sequences.is_empty());
        assert!(ss.literals.is_empty());
    }

    #[test]
    fn short_input_all_literals() {
        let mut ss = SeqStore::new();
        let mut ms = MatchState::new(7);
        let input = b"abc";
        let trailing = compress_block_fast(input, &mut ss, &mut ms);
        assert_eq!(trailing, 3);
        assert!(ss.sequences.is_empty());
        assert_eq!(ss.literals, input);
    }

    #[test]
    fn repetitive_input_finds_matches() {
        // "abcdefghabcdefghabcdefgh" — 8-byte pattern repeated 3 times.
        let mut ss = SeqStore::new();
        let mut ms = MatchState::new(7);
        let input = b"abcdefghabcdefghabcdefgh";
        let _ = compress_block_fast(input, &mut ss, &mut ms);
        // Should find at least one match.
        assert!(!ss.sequences.is_empty(), "expected at least one match");
        // Reconstruct the original from literals + sequences.
        let mut reconstructed = Vec::new();
        let mut lit_pos = 0;
        for seq in &ss.sequences {
            reconstructed
                .extend_from_slice(&ss.literals[lit_pos..lit_pos + seq.literal_length as usize]);
            lit_pos += seq.literal_length as usize;
            let off = seq.offset as usize;
            let ml = seq.match_length as usize;
            let start = reconstructed.len() - off;
            for i in 0..ml {
                let b = reconstructed[start + i];
                reconstructed.push(b);
            }
        }
        // Trailing literals.
        reconstructed.extend_from_slice(&ss.literals[lit_pos..]);
        assert_eq!(&reconstructed[..], input);
    }

    #[test]
    fn hash4_is_deterministic() {
        let data = b"hello world";
        let h1 = hash4(data, 0, 7);
        let h2 = hash4(data, 0, 7);
        assert_eq!(h1, h2);
        // Different positions should usually hash differently.
        let h3 = hash4(data, 1, 7);
        assert_ne!(h1, h3);
    }

    #[test]
    fn repcode_rotation_basics() {
        let mut reps = [1u32, 4, 8];
        rotate_reps(&mut reps, 4); // existing rep[1]
        assert_eq!(reps, [4, 1, 8]); // swap 0 and 1

        let mut reps = [1u32, 4, 8];
        rotate_reps(&mut reps, 8); // existing rep[2]
        assert_eq!(reps, [8, 1, 4]); // promote, shift

        let mut reps = [1u32, 4, 8];
        rotate_reps(&mut reps, 100); // new offset
        assert_eq!(reps, [100, 1, 4]); // new at 0, shift down
    }
}
