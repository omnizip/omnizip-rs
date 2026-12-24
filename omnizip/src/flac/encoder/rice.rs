//! Partitioned Rice residual encoder.
//!
//! Residuals (after FIXED or LPC prediction) are stored using
//! partitioned Rice coding: the array is split into `1 << order`
//! partitions, each with its own Rice parameter `k`.
//!
//! Wire format (must match `rice::decode_residual`):
//! ```text
//! coding_method (2 bits)  = 0 (RICE, 4-bit parameter)
//! partition_order (4 bits)
//! for each partition:
//!   rice_parameter (4 bits, 0..=14, or 15 = escape)
//!   if escape:
//!     escape_bps (5 bits, raw storage bit depth)
//!     raw_residuals (n × escape_bps bits, signed)
//!   else:
//!     for each residual:
//!       unary(q) + binary(r, k)
//! ```
//! where `q` is encoded as `q` one-bits followed by a zero-bit
//! (matching the FLAC convention used by libFLAC).

#![forbid(unsafe_code)]

use crate::flac::encoder::bitwriter::BitWriter;

/// Coding method 0: RICE with 4-bit parameters.
const RICE_METHOD: u64 = 0;

/// Escape parameter value for RICE (4-bit): signals raw storage.
const RICE_ESCAPE: u64 = 0b1111;

/// Maximum partition order tried by [`best_partition_order`].
///
/// libFLAC's default is 6 (== 64 partitions). Higher orders rarely
/// help on real audio and increase per-partition k-header overhead.
pub const MAX_PARTITION_ORDER: u8 = 6;

/// Pick the partition order (0..=[`MAX_PARTITION_ORDER`]) that yields
/// the smallest encoded bit count for `residuals`.
///
/// `block_size` is the subframe's block size in samples
/// (= `residuals.len() + predictor_order`); `predictor_order` is the
/// predictor order (FIXED or LPC). Only orders whose partition count
/// divides `block_size` are considered (FLAC partition size is
/// `block_size >> order`), and the cost estimation uses the libFLAC
/// partition layout (`predictor_order` subtraction in partition 0).
///
/// Returns `(order, total_bits_including_header)`.
#[must_use]
pub fn best_partition_order(
    residuals: &[i32],
    block_size: usize,
    predictor_order: u32,
) -> (u8, u64) {
    let n = residuals.len();
    if n == 0 {
        return (0, 10);
    }

    // Largest legal order; checks are monotone in `order`, so stop at
    // the first failure exactly like the old ascending sweep.
    let mut max_order = 0u8;
    for order in 0..=MAX_PARTITION_ORDER {
        let n_parts = 1usize << order;
        if n_parts > block_size || block_size % n_parts != 0 {
            break;
        }
        if (block_size >> order) <= predictor_order as usize {
            break;
        }
        max_order = order;
    }

    // Per-partition shifted-sum vectors at the finest legal order.
    // `t[k] = sum(m >> k)` is additive across partitions, so coarser
    // orders are obtained by pairwise-summing child vectors instead of
    // rescanning the residuals once per order (O(15·N) total, not
    // O(15·N·log N)).
    let n_parts = 1usize << max_order;
    let samples_per_partition = block_size >> max_order;
    let mut level: Vec<[u64; 15]> = Vec::with_capacity(n_parts);
    let mut offset = 0usize;
    for idx in 0..n_parts {
        let len = if idx == 0 {
            samples_per_partition - predictor_order as usize
        } else {
            samples_per_partition
        };
        level.push(sums15(&residuals[offset..offset + len]));
        offset += len;
    }

    let mut best_order = 0u8;
    let mut best_bits = u64::MAX;
    let mut order = max_order;
    loop {
        let sp = block_size >> order;
        let mut total: u64 = 10; // method (2) + partition_order (4) + reserved
        for (idx, sums) in level.iter().enumerate() {
            let len = if idx == 0 {
                sp - predictor_order as usize
            } else {
                sp
            };
            let (k, cost) = best_rice_from_sums(sums, len as u64);
            total += 4; // k parameter field
            if k >= 15 {
                // Escape: 5-bit bps field + bps bits per residual.
                total += 5;
                total += 32 * len as u64;
            } else {
                total += cost;
            }
        }
        // Sweeping from the finest order downward with `<=` makes ties
        // prefer the lower order, matching the old ascending sweep's
        // strict `<` update.
        if total <= best_bits {
            best_bits = total;
            best_order = order;
        }
        if order == 0 {
            break;
        }
        order -= 1;
        let mut merged: Vec<[u64; 15]> = Vec::with_capacity(level.len() / 2);
        for pair in level.chunks_exact(2) {
            let mut t = [0u64; 15];
            for k in 0..15 {
                t[k] = pair[0][k] + pair[1][k];
            }
            merged.push(t);
        }
        level = merged;
    }
    (best_order, best_bits)
}

/// Accumulate `t[k] = sum(map_to_unsigned(r) >> k)` for `k = 0..15`.
#[inline]
fn sums15(part: &[i32]) -> [u64; 15] {
    let mut t = [0u64; 15];
    for &r in part {
        let mut q = u64::from(map_to_unsigned(r));
        for slot in &mut t {
            *slot += q;
            q >>= 1;
        }
    }
    t
}

/// Pick the optimal Rice parameter and residual cost from precomputed
/// shifted sums for a partition of `n` residuals. Empty partitions
/// return `(15, 0)` (escape).
#[inline]
fn best_rice_from_sums(t: &[u64; 15], n: u64) -> (u8, u64) {
    if n == 0 {
        return (15, 0);
    }
    let mut best_k = 0u8;
    let mut best_cost = u64::MAX;
    for (k, &tk) in t.iter().enumerate() {
        let cost = tk.saturating_add(n.saturating_mul(1 + k as u64));
        if cost < best_cost {
            best_cost = cost;
            best_k = k as u8;
        }
    }
    (best_k, best_cost)
}

/// Encode a partitioned Rice residual block.
///
/// `residuals` is the full residual array (across all partitions).
/// `block_size` is the subframe's block size in samples
/// (= `residuals.len() + predictor_order`). The decoder computes
/// `partition_samples = block_size >> partition_order` and reads
/// `partition_samples - predictor_order` residuals from partition 0,
/// then `partition_samples` from each subsequent partition.
/// `predictor_order` is the subframe's predictor order.
/// `bps` is the sample bit depth — used for the escape code path.
///
/// # Errors
///
/// Returns `String` on invalid parameter combinations.
pub fn encode_residuals(
    writer: &mut BitWriter,
    residuals: &[i32],
    block_size: usize,
    predictor_order: u32,
    partition_order: u8,
    bps: u8,
) -> Result<(), String> {
    let n_parts = 1usize << partition_order;
    if residuals.is_empty() {
        return Err("residuals must be non-empty".into());
    }
    if n_parts > block_size || block_size % n_parts != 0 {
        return Err(format!(
            "partition count {n_parts} does not divide block size {block_size}"
        ));
    }
    let samples_per_partition = block_size >> partition_order;
    if samples_per_partition <= predictor_order as usize {
        return Err(format!(
            "partition size {samples_per_partition} must exceed predictor order {predictor_order}"
        ));
    }
    if residuals.len() != block_size - predictor_order as usize {
        return Err(format!(
            "residual count {} does not match block size {block_size} minus predictor order {predictor_order}",
            residuals.len()
        ));
    }

    // Write 2-bit coding method + 4-bit partition order.
    writer.write_bits(RICE_METHOD, 2);
    writer.write_bits(u64::from(partition_order), 4);

    // Sample count per partition. This is `block_size >> partition_order`,
    // NOT `residuals.len() >> partition_order`. The libFLAC spec subtracts
    // `predictor_order` from partition 0's residual count separately,
    // so the partition sizing is based on the full block size.
    let mut offset = 0usize;
    for part_idx in 0..n_parts {
        let part_size = if part_idx == 0 {
            samples_per_partition - predictor_order as usize
        } else {
            samples_per_partition
        };
        let part_end = offset + part_size;
        let part = &residuals[offset..part_end];
        offset = part_end;

        let k = best_rice_parameter(part);
        if k >= 15 {
            // Escape: 4-bit param = 15, 5-bit bps, then raw signed values.
            writer.write_bits(RICE_ESCAPE, 4);
            writer.write_bits(u64::from(bps), 5);
            for &r in part {
                writer.write_signed(i64::from(r), bps);
            }
        } else {
            writer.write_bits(u64::from(k), 4);
            for &r in part {
                write_rice_quotient(writer, r, k);
            }
        }
    }

    Ok(())
}

/// Convenience: pick the best partition order and encode in one call.
///
/// Used by FIXED and LPC subframe encoders that don't have a reason
/// to force a specific partition order. Returns the order that was
/// used, for cost-estimation by the caller.
///
/// # Errors
///
/// See [`encode_residuals`].
pub fn encode_residuals_best(
    writer: &mut BitWriter,
    residuals: &[i32],
    block_size: usize,
    predictor_order: u32,
    bps: u8,
) -> Result<u8, String> {
    let (order, _) = best_partition_order(residuals, block_size, predictor_order);
    encode_residuals(writer, residuals, block_size, predictor_order, order, bps)?;
    Ok(order)
}

/// Choose the optimal Rice parameter `k` (0..=14) for a partition.
///
/// For each mapped value `m`, `cost(k) = (m >> k) + 1 + k`. Summing
/// over the partition gives `T[k] + N × (1 + k)` where `T[k] = Σ(m >> k)`.
/// Empty partitions return 15 (escape).
fn best_rice_parameter(partition: &[i32]) -> u8 {
    best_rice_from_sums(&sums15(partition), partition.len() as u64).0
}

/// FLAC's signed-to-unsigned mapping:
///   r = 0  → 0
///   r > 0  → 2*r (even)
///   r < 0  → 2*|r| - 1 (odd)
fn map_to_unsigned(r: i32) -> u32 {
    ((r as u32) << 1) ^ ((r >> 31) as u32)
}

/// Fast ranking proxy for the Rice-coded bit cost of `residuals`:
/// closed-form optimal parameter from the mean mapped magnitude, then
/// `T(k) + N + N*k`. Positive-correlated with the exact partitioned
/// cost; used to shortlist candidates before bit-accurate evaluation.
pub(crate) fn proxy_bits(residuals: &[i32]) -> u64 {
    let n = residuals.len() as u64;
    if n == 0 {
        return 0;
    }
    let sum: u64 = residuals
        .iter()
        .map(|&r| u64::from(map_to_unsigned(r)))
        .sum();
    let mean = sum / n;
    let k = if mean == 0 {
        0
    } else {
        (64 - mean.leading_zeros() as u64 - 1).min(14)
    };
    (sum >> k)
        .saturating_add(n)
        .saturating_add(n.saturating_mul(k))
}

/// Write one Rice-coded residual: `unary(q) + binary(r_low, k)`.
#[inline]
fn write_rice_quotient(writer: &mut BitWriter, residual: i32, k: u8) {
    let mapped = map_to_unsigned(residual);
    let q = mapped >> k;
    let r_low = mapped & ((1u32 << k) - 1);
    // Terminator 1-bit followed by the k remainder bits.
    writer.write_unary_bits(q, u64::from((1u32 << k) | r_low), k + 1);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::flac::bitreader::BitReader;
    use crate::flac::rice;

    #[test]
    fn map_to_unsigned_positive() {
        assert_eq!(map_to_unsigned(0), 0);
        assert_eq!(map_to_unsigned(1), 2);
        assert_eq!(map_to_unsigned(-1), 1);
        assert_eq!(map_to_unsigned(2), 4);
        assert_eq!(map_to_unsigned(-2), 3);
    }

    #[test]
    fn zero_residuals_uses_k0() {
        let mut w = BitWriter::new();
        let residuals = vec![0i32; 16];
        encode_residuals(&mut w, &residuals, 16, 0, 0, 16).expect("encode");
        let bytes = w.finish();
        // method=0 (2 bits), order=0 (4 bits), k=0 (4 bits) → first byte 0x00.
        // Each residual = 0 → unary(0) = just "0" (zero ones, then terminator 0).
        // Wait — unary(0) = 0 one-bits then 0-bit terminator = just "0".
        // So 16 residuals × 1 bit each = 16 bits = 2 bytes.
        // Total: 10 bits header + 16 bits data = 26 bits → 4 bytes (padded).
        assert!(bytes.len() <= 4);
        assert_eq!(bytes[0] & 0xFC, 0x00); // top 6 bits = method + order + k
    }

    #[test]
    fn large_residuals_choose_higher_k() {
        let part: Vec<i32> = (0..64).map(|i| i * 100).collect();
        let k = best_rice_parameter(&part);
        assert!(k > 0, "expected k > 0, got {k}");
    }

    #[test]
    fn escape_for_empty_partition() {
        let part: Vec<i32> = vec![];
        let k = best_rice_parameter(&part);
        assert_eq!(k, 15);
    }

    #[test]
    fn round_trip_via_decoder() {
        let residuals: Vec<i32> = vec![0, 1, -1, 2, -2, 3, -3, 100, -100, 0, 0, 0, 5, -5, 10, -10];
        let mut w = BitWriter::new();
        encode_residuals(&mut w, &residuals, 16, 0, 0, 16).expect("encode");
        w.flush_byte_aligned();
        let bytes = w.finish();

        let mut reader = BitReader::new(&bytes);
        let decoded = rice::decode_residual(&mut reader, residuals.len(), 0).expect("decode");
        assert_eq!(decoded, residuals);
    }

    #[test]
    fn round_trip_multi_partition() {
        let residuals: Vec<i32> = (0..256).map(|i| (i - 128) * 3).collect();
        let mut w = BitWriter::new();
        encode_residuals(&mut w, &residuals, 256, 0, 2, 16).expect("encode");
        w.flush_byte_aligned();
        let bytes = w.finish();

        let mut reader = BitReader::new(&bytes);
        let decoded = rice::decode_residual(&mut reader, residuals.len(), 0).expect("decode");
        assert_eq!(decoded, residuals);
    }

    #[test]
    fn best_partition_order_only_picks_divisors() {
        // 235 residuals from a 235-sample block: the quiet first half and
        // loud second half make higher partition orders look cheaper, but
        // 235 is odd so only partition order 0 is legal (issue #831).
        let residuals: Vec<i32> = (0..235).map(|i| if i < 117 { 0 } else { i * 7 }).collect();
        let (order, _) = best_partition_order(&residuals, 235, 0);
        assert_eq!(order, 0);

        let mut w = BitWriter::new();
        encode_residuals(&mut w, &residuals, 235, 0, order, 16).expect("encode");
        w.flush_byte_aligned();
        let bytes = w.finish();

        let mut reader = BitReader::new(&bytes);
        let decoded = rice::decode_residual(&mut reader, 235, 0).expect("decode");
        assert_eq!(decoded, residuals);
    }

    #[test]
    fn best_partition_order_skips_non_divisible_orders() {
        // 250 = 2 × 125: partition orders 1 is legal, 2..7 are not.
        let residuals: Vec<i32> = (0..250).map(|i| if i < 125 { 0 } else { i * 5 }).collect();
        let (order, _) = best_partition_order(&residuals, 250, 0);
        assert!(order <= 1, "picked illegal partition order {order}");
        let mut w = BitWriter::new();
        encode_residuals(&mut w, &residuals, 250, 0, order, 16).expect("encode");
        w.flush_byte_aligned();
        let bytes = w.finish();

        let mut reader = BitReader::new(&bytes);
        let decoded = rice::decode_residual(&mut reader, 250, 0).expect("decode");
        assert_eq!(decoded, residuals);
    }

    #[test]
    fn encode_residuals_rejects_nondivisible_partition_order() {
        let residuals = vec![0i32; 235];
        let mut w = BitWriter::new();
        let err = encode_residuals(&mut w, &residuals, 235, 0, 2, 16);
        assert!(err.is_err());
    }

    #[test]
    fn decode_residual_rejects_nondivisible_partition_order() {
        // method 0, partition order 2 (4 partitions), rice param 0.
        let mut w = BitWriter::new();
        w.write_bits(0, 2);
        w.write_bits(2, 4);
        w.write_bits(0, 4);
        w.flush_byte_aligned();
        let bytes = w.finish();

        let mut reader = BitReader::new(&bytes);
        let result = rice::decode_residual(&mut reader, 235, 0);
        assert!(result.is_err());
    }

    /// Reference implementation of `best_rice_parameter` using the
    /// naive O(15 × N) algorithm. Used to validate the
    /// bit-histogram recurrence.
    fn best_rice_parameter_bruteforce(partition: &[i32]) -> u8 {
        if partition.is_empty() {
            return 15;
        }
        let mapped: Vec<u32> = partition.iter().map(|&r| map_to_unsigned(r)).collect();
        let mut best_k = 0u8;
        let mut best_cost = u64::MAX;
        for k in 0..=14u8 {
            let mut cost: u64 = 0;
            for &m in &mapped {
                let q = m >> k;
                cost += u64::from(q) + 1 + u64::from(k);
            }
            if cost < best_cost {
                best_cost = cost;
                best_k = k;
            }
        }
        best_k
    }

    #[test]
    fn fast_rice_matches_bruteforce_on_random_inputs() {
        // Use a deterministic PRNG so failures are reproducible.
        let mut seed: u64 = 0xC0FFEE_1234_5678;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _case in 0..200 {
            let len = 1 + (next() as usize % 512);
            let partition: Vec<i32> = (0..len)
                .map(|i| {
                    let r = next() as i64;
                    let r = (r % 2000) as i32;
                    let _ = i;
                    r
                })
                .collect();
            let fast = best_rice_parameter(&partition);
            let brute = best_rice_parameter_bruteforce(&partition);
            assert_eq!(
                fast, brute,
                "fast k={fast} != brute k={brute} on partition of len {len}"
            );
        }
    }

    #[test]
    fn fast_rice_matches_bruteforce_on_extreme_residuals() {
        // Edge cases: all-zero, very large, all-identical.
        let cases: Vec<Vec<i32>> = vec![
            vec![0; 256],
            vec![i32::MAX; 64],
            vec![i32::MIN; 64],
            vec![1, -1, 1, -1],
            (0..1024)
                .map(|i| (i as i32).wrapping_mul(0x10_0000))
                .collect(),
        ];
        for partition in &cases {
            let fast = best_rice_parameter(partition);
            let brute = best_rice_parameter_bruteforce(partition);
            assert_eq!(
                fast,
                brute,
                "mismatch on partition of len {}",
                partition.len()
            );
        }
    }

    fn naive_best_partition_order(
        residuals: &[i32],
        block_size: usize,
        predictor_order: u32,
    ) -> (u8, u64) {
        let mut best_order = 0u8;
        let mut best_bits = u64::MAX;
        for order in 0..=MAX_PARTITION_ORDER {
            let n_parts = 1usize << order;
            if n_parts > block_size || block_size % n_parts != 0 {
                break;
            }
            let sp = block_size >> order;
            if sp <= predictor_order as usize {
                break;
            }
            let mut total = 10u64;
            let mut offset = 0usize;
            for idx in 0..n_parts {
                let len = if idx == 0 {
                    sp - predictor_order as usize
                } else {
                    sp
                };
                let part = &residuals[offset..offset + len];
                offset += len;
                let (k, cost) = best_rice_from_sums(&sums15(part), len as u64);
                total += 4;
                if k >= 15 {
                    total += 5 + 32 * len as u64;
                } else {
                    total += cost;
                }
            }
            if total < best_bits {
                best_bits = total;
                best_order = order;
            }
        }
        (best_order, best_bits)
    }

    #[test]
    fn partition_order_matches_naive_reference() {
        let mut seed: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for &block_size in &[64usize, 256, 512, 1024, 4608] {
            for &predictor_order in &[0u32, 1, 2, 7, 16] {
                if predictor_order as usize >= 64 {
                    continue;
                }
                let n = block_size - predictor_order as usize;
                let mut residuals: Vec<i32> = (0..n)
                    .map(|i| {
                        let r = next() as i64 % 5000;
                        let v = r as i32 - 2500;
                        // Mix small and large magnitudes across cases.
                        if i % 3 == 0 {
                            v
                        } else {
                            v.wrapping_mul(97)
                        }
                    })
                    .collect();
                if predictor_order as usize >= block_size {
                    residuals.clear();
                    continue;
                }
                let fast = best_partition_order(&residuals, block_size, predictor_order);
                let naive = naive_best_partition_order(&residuals, block_size, predictor_order);
                assert_eq!(
                    fast, naive,
                    "tree result {fast:?} != naive {naive:?} for block {block_size} order {predictor_order}"
                );
            }
        }
    }
}
