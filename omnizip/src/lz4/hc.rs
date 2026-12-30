//! Pure-Rust LZ4 HC encoder.
//!
//! Port of the hash-chain strategy of liblz4's `LZ4HC_compress_hashChain`
//! (levels 3–9). Positions are indexed by a 4-byte hash into a chain of
//! earlier positions; each match search walks the chain up to the level's
//! attempt budget. A match only replaces the current best when strictly
//! longer, so closer offsets win ties.
//!
//! The parser looks ahead for wider matches that start before the end of
//! the current match (`_Search2` / `_Search3` in the reference), allows
//! matches to extend backwards into the previous literals, and splits
//! overlapping matches the same way the reference parser does.
//!
//! Output is the standard LZ4 block wire format, decoded transparently by
//! the fast decoder ([`crate::lz4::block::decompress_block`]).

#![forbid(unsafe_code)]
#![allow(clippy::cast_possible_truncation)]

/// Minimum match length (LZ4 spec constant).
const MIN_MATCH: usize = 4;
/// Inputs shorter than this are emitted as a single literal run
/// (`LZ4_minLength` = `MFLIMIT` + 1).
const MIN_LENGTH: usize = 13;
/// Hash log: 15-bit hash → 32K-entry table (liblz4's LZ4HC setting).
const HASH_LOG: u32 = 15;
/// Hash table size.
const HASH_SIZE: usize = 1 << HASH_LOG;
/// Maximum match offset (`LZ4_DISTANCE_MAX`).
const MAX_DISTANCE: usize = 65_535;
/// Last 5 bytes of input must be literals (no match may cover them).
const LAST_LITERALS: usize = 5;
/// A match must start at least this many bytes before the end.
const MF_LIMIT: usize = 12;
/// A match cut short of `MIN_MATCH` after splitting is shifted instead
/// when the gap is narrower than this (the match length nibble's max 15
/// plus `MIN_MATCH`: `OPTIMAL_ML` = 18).
const OPTIMAL_ML: usize = 18;
/// Sentinel value indicating "no chain entry".
const SENTINEL: u32 = u32::MAX;

/// Compress `input` into an LZ4 block using the default HC level (9).
/// The output is byte-compatible with the fast LZ4 decoder.
#[must_use]
pub fn compress(input: &[u8]) -> Vec<u8> {
    compress_with_level(input, 9)
}

/// Compress `input` at an LZ4 HC level (1–12; the hash-chain attempt
/// budget follows liblz4's level table for 3–9 and clamps at 9's 256
/// attempts above that).
#[must_use]
pub fn compress_with_level(input: &[u8], level: u8) -> Vec<u8> {
    let attempts = match level {
        0..=2 => 2,
        3 => 4,
        4 => 8,
        5 => 16,
        6 => 32,
        7 => 64,
        8 => 128,
        _ => 256,
    };
    HcEncoder::new(input.len()).encode(input, attempts)
}

/// A match found by [`HcEncoder::wider_match`].
#[derive(Clone, Copy, Debug)]
struct Match {
    /// Match length in bytes (including any backward extension).
    len: usize,
    /// Offset from the search position to the matched sequence.
    off: usize,
    /// Bytes the match extends backwards before the search position.
    back: usize,
}

const NO_MATCH: Match = Match {
    len: 0,
    off: 0,
    back: 0,
};

struct HcEncoder {
    out: Vec<u8>,
    /// Hash table: hash → latest position with that 4-byte hash, or `SENTINEL`.
    hash_table: Vec<u32>,
    /// Chain: position → previous position with the same hash, or `SENTINEL`.
    chain: Vec<u32>,
    /// First position not yet inserted into the hash table / chain.
    next_to_update: usize,
}

impl HcEncoder {
    fn new(input_len: usize) -> Self {
        Self {
            out: Vec::new(),
            hash_table: vec![SENTINEL; HASH_SIZE],
            chain: vec![SENTINEL; input_len],
            next_to_update: 0,
        }
    }

    fn encode(mut self, input: &[u8], max_attempts: usize) -> Vec<u8> {
        let n = input.len();
        if n < MIN_LENGTH {
            self.emit_last_literals(input, 0);
            return self.out;
        }
        let mf_limit = n - MF_LIMIT;
        let match_limit = n - LAST_LITERALS;
        let mut anchor = 0usize;
        let mut ip = 0usize;

        while ip <= mf_limit {
            let mut m1 = self.wider_match(input, ip, ip, match_limit, MIN_MATCH - 1, max_attempts);
            if m1.len < MIN_MATCH {
                ip += 1;
                continue;
            }
            let mut start0 = ip;
            let mut m0 = m1;

            'search2: loop {
                let (mut start2, mut m2) = if ip + m1.len <= mf_limit {
                    let s2 = ip + m1.len - 2;
                    let m2 = self.wider_match(input, s2, ip, match_limit, m1.len, max_attempts);
                    (s2 - m2.back, m2)
                } else {
                    (ip, NO_MATCH)
                };

                if m2.len <= m1.len {
                    self.emit_sequence(input, &mut ip, &mut anchor, m1.len, m1.off);
                    break 'search2;
                }

                if start0 < ip && start2 < ip + m0.len {
                    ip = start0;
                    m1 = m0;
                }

                if start2 < ip + 3 {
                    ip = start2;
                    m1 = m2;
                    continue 'search2;
                }

                loop {
                    if start2 - ip < OPTIMAL_ML {
                        let gap = start2 - ip;
                        let mut new_ml = m1.len.min(OPTIMAL_ML);
                        let max_new = gap + m2.len - MIN_MATCH;
                        if new_ml > max_new {
                            new_ml = max_new;
                        }
                        if new_ml > gap {
                            let shift = new_ml - gap;
                            start2 += shift;
                            m2.len -= shift;
                        }
                    }

                    let (start3, m3) = if start2 + m2.len <= mf_limit {
                        let s3 = start2 + m2.len - 3;
                        let m3 =
                            self.wider_match(input, s3, start2, match_limit, m2.len, max_attempts);
                        (s3 - m3.back, m3)
                    } else {
                        (start2, NO_MATCH)
                    };

                    if m3.len > m2.len && start3 < ip + m1.len + 3 {
                        if start3 >= ip + m1.len {
                            if start2 < ip + m1.len {
                                let correction = ip + m1.len - start2;
                                start2 += correction;
                                m2.len = m2.len.saturating_sub(correction);
                                if m2.len < MIN_MATCH {
                                    start2 = start3;
                                    m2 = m3;
                                }
                            }

                            self.emit_sequence(input, &mut ip, &mut anchor, m1.len, m1.off);
                            ip = start3;
                            m1 = m3;
                            start0 = start2;
                            m0 = m2;
                            continue 'search2;
                        }

                        start2 = start3;
                        m2 = m3;
                        continue;
                    }

                    // Encode m1, cut where m2 starts.
                    if start2 < ip + m1.len {
                        m1.len = start2 - ip;
                    }
                    self.emit_sequence(input, &mut ip, &mut anchor, m1.len, m1.off);

                    // m2 becomes m1.
                    ip = start2;
                    m1 = m2;

                    if m3.len <= m1.len {
                        self.emit_sequence(input, &mut ip, &mut anchor, m1.len, m1.off);
                        break 'search2;
                    }

                    // m3 becomes m2.
                    start2 = start3;
                    m2 = m3;
                }
            }
        }

        self.emit_last_literals(input, anchor);
        self.out
    }

    /// Insert every position before `target` into the hash table and chain.
    /// Matches the reference's lazy `LZ4HC_Insert` catch-up.
    fn insert_up_to(&mut self, input: &[u8], target: usize) {
        while self.next_to_update < target {
            let pos = self.next_to_update;
            if pos + MIN_MATCH > input.len() {
                break;
            }
            let hash = hash4(input, pos);
            self.chain[pos] = self.hash_table[hash];
            self.hash_table[hash] = pos as u32;
            self.next_to_update += 1;
        }
    }

    /// Find the longest match starting at `ip` (possibly extending back to
    /// `i_low`) that is strictly longer than `longest`, walking at most
    /// `max_attempts` chain entries.
    fn wider_match(
        &mut self,
        input: &[u8],
        ip: usize,
        i_low: usize,
        i_high: usize,
        longest: usize,
        max_attempts: usize,
    ) -> Match {
        self.insert_up_to(input, ip);
        if ip + MIN_MATCH > input.len() || i_high <= ip {
            return Match {
                len: longest,
                off: 0,
                back: 0,
            };
        }

        let look_back = ip - i_low;
        let max_length = i_high - i_low;
        let pattern = read_u32(input, ip);
        let hash = hash4(input, ip);
        let lowest = ip.saturating_sub(MAX_DISTANCE);
        let mut candidate = self.hash_table[hash];
        let mut longest = longest;
        let mut offset = 0usize;
        let mut back_bytes = 0usize;
        let mut attempts = max_attempts;

        while candidate != SENTINEL
            && (candidate as usize) >= lowest
            && attempts > 0
            && longest < max_length
        {
            attempts -= 1;
            let cand = candidate as usize;
            if cand >= ip {
                break;
            }
            if read_u32(input, cand) == pattern {
                let back = if look_back > 0 && cand > 0 {
                    count_back(input, ip, cand, look_back)
                } else {
                    0
                };
                let forward = count_forward(input, ip + MIN_MATCH, cand + MIN_MATCH, i_high);
                let length = MIN_MATCH + forward + back;
                if length > longest {
                    longest = length;
                    offset = ip - cand;
                    back_bytes = back;
                }
            }
            candidate = self.chain[cand];
        }

        Match {
            len: longest,
            off: offset,
            back: back_bytes,
        }
    }

    /// Emit one sequence: pending literals `[anchor, ip)` plus a match of
    /// `len` bytes at `off`. Advances `ip` past the match and resets
    /// `anchor` to the new `ip` (the reference's `LZ4HC_encodeSequence`).
    fn emit_sequence(
        &mut self,
        input: &[u8],
        ip: &mut usize,
        anchor: &mut usize,
        len: usize,
        off: usize,
    ) {
        let lit_len = *ip - *anchor;
        let match_code = (len - MIN_MATCH).min(15) as u8;
        let token_lit = lit_len.min(15) as u8;
        self.out.push((token_lit << 4) | match_code);
        if lit_len >= 15 {
            write_length_extension(&mut self.out, lit_len - 15);
        }
        self.out.extend_from_slice(&input[*anchor..*ip]);
        let off16 = off as u16;
        self.out.extend_from_slice(&off16.to_le_bytes());
        let m_ext = len - MIN_MATCH;
        if m_ext >= 15 {
            write_length_extension(&mut self.out, m_ext - 15);
        }
        *ip += len;
        *anchor = *ip;
    }

    /// Emit the trailing literal run `[anchor, input.len())`.
    fn emit_last_literals(&mut self, input: &[u8], anchor: usize) {
        let lit_len = input.len() - anchor;
        let token_lit = lit_len.min(15) as u8;
        self.out.push(token_lit << 4);
        if lit_len >= 15 {
            write_length_extension(&mut self.out, lit_len - 15);
        }
        self.out.extend_from_slice(&input[anchor..]);
    }
}

/// Count backwards from `ip` / `cand`, at most `max_back` bytes.
fn count_back(input: &[u8], ip: usize, cand: usize, max_back: usize) -> usize {
    let mut back = 0usize;
    while back < max_back && back < cand && input[ip - back - 1] == input[cand - back - 1] {
        back += 1;
    }
    back
}

/// Length of the common prefix of `input[a..]` and `input[b..]`, capped
/// at `limit - a`.
#[inline]
fn count_forward(input: &[u8], a: usize, b: usize, limit: usize) -> usize {
    let max_len = limit - a;
    if max_len == 0 {
        return 0;
    }
    let xa = &input[a..a + max_len];
    let xb = &input[b..b + max_len];
    let mut i = 0usize;
    while i + 8 <= max_len {
        let wa = u64::from_le_bytes(xa[i..i + 8].try_into().expect("8 bytes in bounds"));
        let wb = u64::from_le_bytes(xb[i..i + 8].try_into().expect("8 bytes in bounds"));
        let diff = wa ^ wb;
        if diff != 0 {
            return i + ((diff.trailing_zeros() as usize) >> 3);
        }
        i += 8;
    }
    if i + 4 <= max_len {
        let wa = u32::from_le_bytes(xa[i..i + 4].try_into().expect("4 bytes in bounds"));
        let wb = u32::from_le_bytes(xb[i..i + 4].try_into().expect("4 bytes in bounds"));
        let diff = wa ^ wb;
        if diff != 0 {
            return i + ((diff.trailing_zeros() as usize) >> 3);
        }
        i += 4;
    }
    while i < max_len && xa[i] == xb[i] {
        i += 1;
    }
    i
}

#[inline]
fn read_u32(input: &[u8], pos: usize) -> u32 {
    u32::from_le_bytes([input[pos], input[pos + 1], input[pos + 2], input[pos + 3]])
}

/// Hash 4 bytes into a 15-bit value (liblz4's `LZ4HC_hashPtr`).
#[inline]
fn hash4(input: &[u8], pos: usize) -> usize {
    (read_u32(input, pos).wrapping_mul(2_654_435_761) >> (32 - HASH_LOG)) as usize
}

/// Write the LZ4 variable-length extension: each byte's value adds to
/// the length; the last byte must be < 255.
fn write_length_extension(out: &mut Vec<u8>, mut remaining: usize) {
    while remaining >= 255 {
        out.push(255);
        remaining -= 255;
    }
    out.push(remaining as u8);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(input: &[u8]) {
        let compressed = compress(input);
        let decoded =
            crate::lz4::block::decompress_block(&compressed, input.len()).expect("decode");
        assert_eq!(decoded, input);
    }

    #[test]
    fn empty_input_round_trips() {
        let compressed = compress(b"");
        assert!(compressed.is_empty() || compressed.len() <= 2);
    }

    #[test]
    fn short_input_round_trips() {
        round_trip(b"a");
        round_trip(b"ab");
        round_trip(b"abcdef");
        round_trip(b"abcdefghijklm");
    }

    #[test]
    fn long_run_round_trips() {
        round_trip(&vec![0x41u8; 1000]);
        round_trip(&vec![0u8; 200_000]);
    }

    #[test]
    fn repetitive_text_round_trips() {
        let data = b"the quick brown fox ".repeat(100);
        round_trip(&data);
    }

    #[test]
    fn mixed_payload_round_trips() {
        let mut data: Vec<u8> = b"hello world ".repeat(50);
        data.extend_from_slice(&(0..256u32).map(|i| (i & 0xFF) as u8).collect::<Vec<_>>());
        data.extend_from_slice(&b"hello world ".repeat(50));
        round_trip(&data);
    }

    #[test]
    fn large_repetitive_round_trips() {
        let data: Vec<u8> = (0..50_000).map(|i| (i % 251) as u8).collect();
        round_trip(&data);
    }

    #[test]
    fn pseudo_random_round_trips_at_all_levels() {
        let mut state = 0x1234_5678_9abc_def0u64;
        let mut data = Vec::with_capacity(70_000);
        for _ in 0..70_000 {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            // Mix runs, text-like repeats, and noise.
            let byte = match (state >> 60) & 0x7 {
                0..=2 => (state >> 24) as u8 & 0x0F,
                3..=4 => b"the quick brown fox "[((state >> 16) & 0xFF) as usize % 20],
                _ => (state >> 32) as u8,
            };
            data.push(byte);
        }
        for level in 1..=12 {
            let compressed = compress_with_level(&data, level);
            let decoded =
                crate::lz4::block::decompress_block(&compressed, data.len()).expect("decode");
            assert_eq!(decoded, data, "level {level}");
        }
    }

    #[test]
    fn higher_levels_do_not_expand() {
        let data = b"abcabcabcabcabcabcabcabcabcabc".repeat(200);
        let low = compress_with_level(&data, 3);
        let high = compress_with_level(&data, 9);
        assert!(high.len() <= low.len());
    }

    #[test]
    fn hash_function_is_in_table_range() {
        let input = b"abcd";
        let h = hash4(input, 0);
        assert!(h < HASH_SIZE);
    }
}
