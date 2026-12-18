//! Burrows-Wheeler Transform (BWT) — forward and inverse.
//!
//! Port of `omnizip/lib/omnizip/algorithms/bzip2/bwt.rb`.
//!
//! The BWT sorts all rotations of the input block and emits the last column
//! plus a primary index (the row at which the unrotated string sits in the
//! sorted order). Inverse BWT reconstructs the original via the LF mapping.
//!
//! ## Implementation note
//!
//! The Ruby reference sorts rotations with a naive O(n^2) per-comparison
//! routine. That is correct but quadratic; for production use the forward
//! transform here builds the suffix array with the Manber-Myers prefix-
//! doubling algorithm (O(n log n) with a counting-sort radix pass per
//! round), which is `unsafe`-free and produces the same lexicographic
//! ordering as the naive sort.

/// Forward BWT.
///
/// Returns `(last_column, primary_index)`. For empty input returns
/// `(empty, 0)`.
#[must_use]
pub fn bwt_encode(data: &[u8]) -> (Vec<u8>, u32) {
    if data.is_empty() {
        return (Vec::new(), 0);
    }

    let sa = build_suffix_array(data);
    let n = data.len();

    // Primary index: rank of rotation starting at offset 0.
    let mut primary_index = 0u32;
    for (rank, &start) in sa.iter().enumerate() {
        if start == 0 {
            primary_index = rank as u32;
            break;
        }
    }

    // Last column: byte preceding each rotation start.
    let last_col: Vec<u8> = sa
        .iter()
        .map(|&start| {
            let prev = if start == 0 { n - 1 } else { start - 1 };
            data[prev]
        })
        .collect();

    (last_col, primary_index)
}

/// Inverse BWT.
///
/// Given the last column and the primary index, reconstruct the original
/// bytes. For empty input returns an empty vec.
///
/// # Errors
///
/// Returns an error message string if `primary_index` is out of range.
pub fn bwt_decode(last_column: &[u8], primary_index: u32) -> Result<Vec<u8>, String> {
    if last_column.is_empty() {
        return Ok(Vec::new());
    }
    let n = last_column.len();
    let primary = primary_index as usize;
    if primary >= n {
        return Err(format!(
            "BWT primary index {primary_index} out of range for length {n}"
        ));
    }

    let mut counts = [0usize; 256];
    for &b in last_column {
        counts[b as usize] += 1;
    }
    let mut cumulative = [0usize; 256];
    let mut sum = 0usize;
    for i in 0..256 {
        cumulative[i] = sum;
        sum += counts[i];
    }

    let mut result = Vec::with_capacity(n);
    let mut idx = primary;

    // Combined LF-mapping table: `tt[p] = (lf[p] << 8) | first_column[p]`.
    // Each LF-walk step is then a single cache miss instead of two arrays.
    // `lf[p]` is the row index in the last column for sorted position `p`;
    // `first_column[p]` is the byte of last-column entry `p`, which is
    // exactly the sorted first-column byte at `p`.
    if n < (1 << 24) {
        let mut tt = vec![0u32; n];
        let mut occurrence = [0usize; 256];
        for (i, &byte) in last_column.iter().enumerate() {
            let bi = byte as usize;
            let pos = cumulative[bi] + occurrence[bi];
            occurrence[bi] += 1;
            tt[pos] = ((i as u32) << 8) | u32::from(byte);
        }
        for _ in 0..n {
            let t = tt[idx];
            result.push((t & 0xFF) as u8);
            idx = (t >> 8) as usize;
        }
    } else {
        // Blocks this large exceed bzip2's 900 KiB limit; keep a 64-bit
        // table so the public helper still handles arbitrary input.
        let mut tt = vec![0u64; n];
        let mut occurrence = [0usize; 256];
        for (i, &byte) in last_column.iter().enumerate() {
            let bi = byte as usize;
            let pos = cumulative[bi] + occurrence[bi];
            occurrence[bi] += 1;
            tt[pos] = ((i as u64) << 8) | u64::from(byte);
        }
        for _ in 0..n {
            let t = tt[idx];
            result.push((t & 0xFF) as u8);
            idx = (t >> 8) as usize;
        }
    }
    Ok(result)
}

/// Build the suffix array of `data` treating it as a cyclic string (i.e.
/// sorting rotations, not suffixes). Uses Manber-Myers prefix doubling:
/// O(n log n) time with an LSD counting sort on the (rank, rank+k) pair
/// per round.
fn build_suffix_array(data: &[u8]) -> Vec<usize> {
    let n = data.len();
    if n == 0 {
        return Vec::new();
    }
    // Counting-sort the single-byte rotations.
    let mut counts = [0u32; 256];
    for &b in data {
        counts[b as usize] += 1;
    }
    let mut offsets = [0u32; 256];
    let mut sum = 0u32;
    for i in 0..256 {
        offsets[i] = sum;
        sum += counts[i];
    }
    let mut sa = vec![0u32; n];
    let mut cursor = offsets;
    for (i, &b) in data.iter().enumerate() {
        let slot = cursor[b as usize] as usize;
        sa[slot] = i as u32;
        cursor[b as usize] += 1;
    }
    let mut classes = vec![0u32; n];
    let mut num_classes = 1u32;
    classes[sa[0] as usize] = 0;
    for i in 1..n {
        if data[sa[i] as usize] != data[sa[i - 1] as usize] {
            num_classes += 1;
        }
        classes[sa[i] as usize] = num_classes - 1;
    }

    let mut shifted = vec![0u32; n];
    let mut new_classes = vec![0u32; n];
    let mut k = 1usize;
    while k < n && (num_classes as usize) < n {
        // `sa` is sorted by the first half class; subtracting k gives the
        // order by the second half class, so one stable counting sort on
        // the first class yields the sorted (class[i], class[i+k]) pairs.
        for i in 0..n {
            let pos = sa[i] as usize;
            shifted[i] = if pos >= k {
                (pos - k) as u32
            } else {
                (pos + n - k) as u32
            };
        }
        let class_count = num_classes as usize;
        let mut counts = vec![0u32; class_count];
        for &p in &shifted {
            counts[classes[p as usize] as usize] += 1;
        }
        let mut sum = 0u32;
        for c in &mut counts {
            let v = *c;
            *c = sum;
            sum += v;
        }
        for &p in &shifted {
            let c = classes[p as usize] as usize;
            sa[counts[c] as usize] = p;
            counts[c] += 1;
        }

        // Recompute classes.
        new_classes[sa[0] as usize] = 0;
        let mut next_classes = 1u32;
        for i in 1..n {
            let prev = sa[i - 1] as usize;
            let cur = sa[i] as usize;
            let prev_second = if prev + k >= n {
                prev + k - n
            } else {
                prev + k
            };
            let cur_second = if cur + k >= n { cur + k - n } else { cur + k };
            if classes[prev] != classes[cur] || classes[prev_second] != classes[cur_second] {
                next_classes += 1;
            }
            new_classes[cur] = next_classes - 1;
        }
        std::mem::swap(&mut classes, &mut new_classes);
        num_classes = next_classes;
        k *= 2;
    }

    // Identical rotations (periodic data) tie on every key; restore the
    // stable ascending start-index order the previous radix sort produced.
    if (num_classes as usize) < n {
        let mut start = 0usize;
        while start < n {
            let class = classes[sa[start] as usize];
            let mut end = start + 1;
            while end < n && classes[sa[end] as usize] == class {
                end += 1;
            }
            if end - start > 1 {
                sa[start..end].sort_unstable();
            }
            start = end;
        }
    }

    sa.into_iter().map(|v| v as usize).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_round_trips() {
        let (enc, idx) = bwt_encode(b"");
        assert!(enc.is_empty());
        let dec = bwt_decode(&enc, idx).unwrap();
        assert!(dec.is_empty());
    }

    #[test]
    fn single_byte() {
        let (enc, idx) = bwt_encode(b"A");
        let dec = bwt_decode(&enc, idx).unwrap();
        assert_eq!(dec, b"A");
    }

    #[test]
    fn banana_classic() {
        // "banana" is the canonical BWT example.
        let data = b"banana";
        let (enc, idx) = bwt_encode(data);
        let dec = bwt_decode(&enc, idx).unwrap();
        assert_eq!(dec, data);
    }

    #[test]
    fn round_trip_text() {
        let data = b"The quick brown fox jumps over the lazy dog.";
        let (enc, idx) = bwt_encode(data);
        let dec = bwt_decode(&enc, idx).unwrap();
        assert_eq!(dec, data);
    }

    #[test]
    fn round_trip_repetitive() {
        let data: Vec<u8> = std::iter::repeat(b'a')
            .take(500)
            .chain(std::iter::repeat(b'b').take(500))
            .collect();
        let (enc, idx) = bwt_encode(&data);
        let dec = bwt_decode(&enc, idx).unwrap();
        assert_eq!(dec, data);
    }

    #[test]
    fn round_trip_large_block() {
        // Exercises prefix-doubling on a block big enough to require several
        // doubling passes. Must complete in well under a second.
        let data: Vec<u8> = (0..20_000u32).map(|i| (i % 251) as u8).collect();
        let (enc, idx) = bwt_encode(&data);
        let dec = bwt_decode(&enc, idx).unwrap();
        assert_eq!(dec, data);
    }

    #[test]
    fn rejects_bad_primary_index() {
        let enc = vec![1u8, 2, 3];
        assert!(bwt_decode(&enc, 5).is_err());
    }

    #[test]
    fn matches_naive_rotation_sort() {
        for data in [
            b"banana".as_slice(),
            b"mississippi",
            b"abracadabra",
            b"aaaa",
            b"abab",
            b"cabacaba",
        ] {
            let n = data.len();
            let mut rotations: Vec<usize> = (0..n).collect();
            let rot = |start: usize| (0..n).map(move |i| data[(start + i) % n]);
            rotations.sort_by(|&a, &b| rot(a).cmp(rot(b)));

            let (last_col, primary) = bwt_encode(data);
            let expected: Vec<u8> = rotations.iter().map(|&s| data[(s + n - 1) % n]).collect();
            assert_eq!(last_col, expected, "last column for {data:?}");
            let chosen = rotations[primary as usize];
            assert!(
                rot(chosen).eq(rot(0)),
                "primary index must point at rotation 0's row for {data:?}"
            );
        }
    }
}
