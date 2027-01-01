//! Burrows-Wheeler transform for bzip3 blocks.
//!
//! The wire convention is the one produced by the reference
//! `libsais_bwt`: for input `T` of length `n`, suffixes are ordered
//! lexicographically (shorter prefix first, equivalent to a unique
//! sentinel smaller than every byte). Let `r0` be the rank of suffix
//! `T[0..]` in that order. The output `U` has length `n`:
//!
//! ```text
//!   U[0] = T[n-1]
//!   U[1 + r] = T[sa[r] - 1]   for r < r0
//!   U[r]     = T[sa[r] - 1]   for r > r0
//! ```
//!
//! and the primary index is `r0 + 1` (so it is always in `1..=n`).
//! This is exactly the BWT of `T + '$'` with the sentinel removed.
//!
//! The suffix array is built with an O(n) SA-IS implementation; the
//! inverse is the standard LF-mapping reconstruction, which is O(n)
//! time and bounded by the block size.

/// SA-IS suffix array construction over integers `s` with values in
/// `0..=upper`. Returns the suffix array of `s`.
fn suffix_array(s: &[u32], upper: u32) -> Vec<u32> {
    let n = s.len();
    if n == 0 {
        return Vec::new();
    }
    if n == 1 {
        return vec![0];
    }
    if n == 2 {
        return if s[0] < s[1] { vec![0, 1] } else { vec![1, 0] };
    }
    if n < 10 {
        return suffix_array_naive(s);
    }
    suffix_array_sais(s, upper)
}

fn suffix_array_naive(s: &[u32]) -> Vec<u32> {
    let mut sa: Vec<u32> = (0..s.len() as u32).collect();
    sa.sort_by(|&a, &b| s[a as usize..].cmp(&s[b as usize..]));
    sa
}

fn suffix_array_sais(s: &[u32], upper: u32) -> Vec<u32> {
    let n = s.len();
    let n_u32 = n as u32;
    let upper_us = upper as usize;

    // true = S-type, false = L-type. The last position is L-type by
    // convention and placed explicitly in the induced sort.
    let mut ls = vec![false; n];
    for i in (0..n - 1).rev() {
        ls[i] = if s[i] == s[i + 1] {
            ls[i + 1]
        } else {
            s[i] < s[i + 1]
        };
    }

    let mut sum_l = vec![0u32; upper_us + 2];
    let mut sum_s = vec![0u32; upper_us + 2];
    for i in 0..n {
        let c = s[i] as usize;
        if !ls[i] {
            sum_s[c] += 1;
        } else {
            sum_l[c + 1] += 1;
        }
    }
    for i in 0..=upper_us {
        sum_s[i] += sum_l[i];
        if i < upper_us {
            sum_l[i + 1] += sum_s[i];
        }
    }

    let mut sa = vec![u32::MAX; n];

    let induce = |sa: &mut Vec<u32>, lms: &[u32]| {
        sa.fill(u32::MAX);

        let mut buf = sum_s.clone();
        for &d in lms {
            if d == n_u32 {
                continue;
            }
            let c = s[d as usize] as usize;
            let pos = buf[c] as usize;
            sa[pos] = d;
            buf[c] += 1;
        }

        buf.clone_from(&sum_l);
        let last = n - 1;
        let last_c = s[last] as usize;
        sa[buf[last_c] as usize] = last as u32;
        buf[last_c] += 1;
        for i in 0..n {
            let v = sa[i];
            if v != u32::MAX && v >= 1 {
                let j = (v - 1) as usize;
                if !ls[j] {
                    let c = s[j] as usize;
                    sa[buf[c] as usize] = j as u32;
                    buf[c] += 1;
                }
            }
        }

        buf.clone_from(&sum_l);
        for i in (0..n).rev() {
            let v = sa[i];
            if v != u32::MAX && v >= 1 {
                let j = (v - 1) as usize;
                if ls[j] {
                    let c = s[j] as usize + 1;
                    buf[c] -= 1;
                    sa[buf[c] as usize] = j as u32;
                }
            }
        }
    };

    // LMS positions and their index in text order.
    let mut lms_map = vec![-1i32; n + 1];
    let mut m = 0usize;
    for i in 1..n {
        if !ls[i - 1] && ls[i] {
            lms_map[i] = m as i32;
            m += 1;
        }
    }
    let lms: Vec<u32> = (0..n)
        .filter(|&i| lms_map[i] != -1)
        .map(|i| i as u32)
        .collect();

    induce(&mut sa, &lms);

    if m > 0 {
        let mut sorted_lms = Vec::with_capacity(m);
        for &v in &sa {
            if v != u32::MAX && lms_map[v as usize] != -1 {
                sorted_lms.push(v);
            }
        }
        debug_assert_eq!(sorted_lms.len(), m);

        let mut rec_s = vec![0u32; m];
        let mut rec_upper = 0u32;
        rec_s[lms_map[sorted_lms[0] as usize] as usize] = 0;
        for i in 1..m {
            let l = sorted_lms[i - 1] as usize;
            let r = sorted_lms[i] as usize;
            let li = lms_map[l] as usize;
            let ri = lms_map[r] as usize;
            let end_l = if li + 1 < m { lms[li + 1] as usize } else { n };
            let end_r = if ri + 1 < m { lms[ri + 1] as usize } else { n };
            let same = if end_l - l != end_r - r {
                false
            } else {
                let mut lp = l;
                let mut rp = r;
                while lp < end_l {
                    if s[lp] != s[rp] {
                        break;
                    }
                    lp += 1;
                    rp += 1;
                }
                if lp == n || s[lp] != s[rp] {
                    false
                } else {
                    true
                }
            };
            if !same {
                rec_upper += 1;
            }
            rec_s[ri] = rec_upper;
        }

        let rec_sa = suffix_array(&rec_s, rec_upper);
        for i in 0..m {
            sorted_lms[i] = lms[rec_sa[i] as usize];
        }
        induce(&mut sa, &sorted_lms);
    }

    debug_assert!(
        sa.iter().all(|&v| v != u32::MAX),
        "SA-IS left a slot unfilled"
    );
    sa
}

/// Forward BWT using the libsais layout convention.
///
/// Returns `(transformed_bytes, primary_index)`.
pub(crate) fn encode(input: &[u8]) -> (Vec<u8>, u32) {
    let n = input.len();
    if n == 0 {
        return (Vec::new(), 0);
    }
    if n == 1 {
        return (vec![input[0]], 1);
    }
    let s: Vec<u32> = input.iter().map(|&b| u32::from(b)).collect();
    let upper = u32::from(*input.iter().max().unwrap_or(&0));
    let sa = suffix_array(&s, upper);
    debug_assert_eq!(sa.len(), n);

    let mut r0 = 0usize;
    for (r, &p) in sa.iter().enumerate() {
        if p == 0 {
            r0 = r;
            break;
        }
    }

    let mut out = vec![0u8; n];
    out[0] = input[n - 1];
    for (r, &p) in sa.iter().enumerate() {
        if r == r0 {
            continue;
        }
        let p = p as usize;
        debug_assert!(p > 0 && p < n);
        if p == 0 || p >= n {
            continue;
        }
        let pred = input[p - 1];
        let pos = if r < r0 { r + 1 } else { r };
        out[pos] = pred;
    }

    (out, (r0 + 1) as u32)
}

/// Inverse BWT for the libsais layout convention.
pub(crate) fn decode(u: &[u8], index: u32) -> Result<Vec<u8>, &'static str> {
    let n = u.len();
    if n == 0 {
        if index != 0 {
            return Err("bwt: index must be 0 for an empty block");
        }
        return Ok(Vec::new());
    }
    if n == 1 {
        if index != 1 {
            return Err("bwt: index must be 1 for a one-byte block");
        }
        return Ok(u.to_vec());
    }
    let idx = index as usize;
    if idx < 1 || idx > n {
        return Err("bwt: primary index out of range");
    }

    // L is U with the virtual sentinel inserted at `idx`.
    let mut counts = [0u32; 256];
    for &b in u {
        counts[usize::from(b)] += 1;
    }
    let mut starts = [0u32; 256];
    let mut acc: u32 = 1; // row 0 of F is the sentinel
    for (c, &count) in counts.iter().enumerate() {
        starts[c] = acc;
        acc += count;
    }

    let mut lf = vec![0u32; n + 1];
    let mut seen = [0u32; 256];
    for row in 0..=n {
        if row == idx {
            lf[row] = 0;
        } else {
            let c = if row < idx { u[row] } else { u[row - 1] };
            let ci = usize::from(c);
            lf[row] = starts[ci] + seen[ci];
            seen[ci] += 1;
        }
    }

    let mut out = vec![0u8; n];
    let mut row = 0usize;
    for k in (0..n).rev() {
        // L[row]; row==idx (the sentinel) is only reached after the
        // final iteration.
        let c = if row < idx { u[row] } else { u[row - 1] };
        out[k] = c;
        row = lf[row] as usize;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::{decode, encode, suffix_array, suffix_array_naive};

    fn xorshift(n: usize, seed: u64) -> Vec<u8> {
        let mut x = seed;
        let mut out = Vec::with_capacity(n);
        while out.len() < n {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            out.push((x >> 24) as u8);
        }
        out
    }

    #[test]
    fn sais_matches_naive_on_random_alphabets() {
        for &(len, alphabet, seed) in &[
            (1usize, 2u32, 1u64),
            (2, 2, 2),
            (10, 3, 3),
            (33, 4, 4),
            (100, 8, 5),
            (257, 2, 6),
            (500, 256, 7),
            (64, 1, 8),
        ] {
            let mut x = seed;
            let s: Vec<u32> = (0..len)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    (x % u64::from(alphabet)) as u32
                })
                .collect();
            let upper = *s.iter().max().unwrap();
            if len < 10 {
                // The public path uses the naive sort under 10 entries.
                assert_eq!(suffix_array(&s, upper), suffix_array_naive(&s));
            } else {
                assert_eq!(
                    suffix_array(&s, upper),
                    suffix_array_naive(&s),
                    "len={len} alphabet={alphabet}"
                );
            }
        }
    }

    #[test]
    fn bwt_round_trips() {
        let cases: [&[u8]; 6] = [
            b"",
            b"a",
            b"ab",
            b"banana",
            b"mississippi",
            b"the quick brown fox jumps over the lazy dog",
        ];
        for case in cases {
            let (transformed, index) = encode(case);
            let back = decode(&transformed, index).expect("inverse");
            assert_eq!(back, *case, "case {case:?}");
        }
        for len in [2usize, 3, 7, 63, 64, 65, 255, 256, 1000] {
            let data = xorshift(len, 0xB173_0000 + len as u64);
            let (transformed, index) = encode(&data);
            let back = decode(&transformed, index).expect("inverse");
            assert_eq!(back, data, "len {len}");
        }
    }

    #[test]
    fn banana_matches_libsais_layout() {
        // Known layout: suffix array [5,3,1,0,4,2], r0=3, index=4,
        // output "annbaa".
        let (transformed, index) = encode(b"banana");
        assert_eq!(transformed, b"annbaa");
        assert_eq!(index, 4);
    }

    #[test]
    fn decode_rejects_bad_index() {
        assert!(decode(b"abc", 0).is_err());
        assert!(decode(b"abc", 4).is_err());
        assert!(decode(b"", 1).is_err());
        assert!(decode(b"a", 0).is_err());
    }
}
