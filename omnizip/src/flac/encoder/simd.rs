//! SIMD-accelerated inner loops for the LPC encoder.
//!
//! Behind the `simd-lpc` cargo feature (default off). Uses [`wide`]
//! for portable 256-bit SIMD on stable Rust.
//!
//! ## What's vectorised
//!
//! - [`residuals_i32x8`]: the per-sample prediction loop
//!   `sum += qlpc[j] * samples[i-1-j]` is the hottest single loop
//!   in LPC encoding. We unroll it 8 samples at a time using
//!   `i32x8` multiply-add.
//!
//! - [`autocorrelation_lag`]: the lag-`k` inner product
//!   `sum += samples[i] * samples[i-k]` is the second-hottest.
//!   We vectorise the inner-product step (not the outer lag loop,
//!   since lags are sequential by data dependency).
//!
//! Both fall back to the scalar paths when the feature is disabled —
//! the API is identical so callers don't need to branch.

#![forbid(unsafe_code)]

#[cfg(feature = "simd-lpc")]
use wide::i32x8;

/// Compute `samples[i] - predict(qlpc, samples, i, shift)` for every
/// `i` in `order..samples.len()`. Result has length `samples.len() - order`.
///
/// `qlpc` has length `order`; `qlpc[j]` multiplies `samples[i-1-j]`.
/// Wrapping arithmetic — mirrors libFLAC's decoder exactly.
#[cfg(feature = "simd-lpc")]
pub(crate) fn residuals_i32x8(qlpc: &[i32], shift: i8, samples: &[i32], order: usize) -> Vec<i32> {
    let n_out = samples.len() - order;
    let mut out = vec![0i32; n_out];
    let lanes = 8usize;

    let mut i = 0usize;
    while i + lanes <= n_out {
        let pos = i + order;
        // Load 8 consecutive samples using `new([T; N])`.
        let cur = i32x8::new([
            samples[pos],
            samples[pos + 1],
            samples[pos + 2],
            samples[pos + 3],
            samples[pos + 4],
            samples[pos + 5],
            samples[pos + 6],
            samples[pos + 7],
        ]);

        let mut predicted = i32x8::splat(0);
        for j in 0..order {
            let hist_start = pos - 1 - j;
            let hist = i32x8::new([
                samples[hist_start],
                samples[hist_start + 1],
                samples[hist_start + 2],
                samples[hist_start + 3],
                samples[hist_start + 4],
                samples[hist_start + 5],
                samples[hist_start + 6],
                samples[hist_start + 7],
            ]);
            let coeff = i32x8::splat(qlpc[j]);
            predicted += coeff * hist;
        }

        let predicted_shifted = if shift >= 0 {
            predicted >> i32x8::splat(i32::from(shift))
        } else {
            predicted << i32x8::splat(i32::from(-shift))
        };
        let residual = cur - predicted_shifted;
        let res_arr = residual.to_array();
        out[i..i + lanes].copy_from_slice(&res_arr);
        i += lanes;
    }

    // Tail: scalar.
    while i < n_out {
        let pos = i + order;
        let mut predicted: i32 = 0;
        for j in 0..order {
            predicted = predicted.wrapping_add(qlpc[j].wrapping_mul(samples[pos - 1 - j]));
        }
        let predicted_shifted = if shift >= 0 {
            predicted >> shift
        } else {
            predicted << (-shift)
        };
        out[i] = samples[pos].wrapping_sub(predicted_shifted);
        i += 1;
    }

    out
}

/// Scalar LPC prediction at sample position `pos`:
/// `sum(coeffs[j] * samples[pos - 1 - j])` with wrapping i32
/// arithmetic. Unrolled across independent accumulators so the
/// multiply-add latency chain is broken (sum modulo 2^32 is
/// associative, so the result is bit-identical).
#[inline]
pub(crate) fn predict_at(coeffs: &[i32], samples: &[i32], pos: usize) -> i32 {
    let order = coeffs.len();
    let mut a0 = 0i32;
    let mut a1 = 0i32;
    let mut a2 = 0i32;
    let mut a3 = 0i32;
    let mut a4 = 0i32;
    let mut a5 = 0i32;
    let mut a6 = 0i32;
    let mut a7 = 0i32;
    let mut j = 0usize;
    while j + 8 <= order {
        let c: &[i32; 8] = coeffs[j..j + 8].try_into().unwrap();
        let s: &[i32; 8] = samples[pos - j - 8..pos - j].try_into().unwrap();
        a0 = a0.wrapping_add(c[0].wrapping_mul(s[7]));
        a1 = a1.wrapping_add(c[1].wrapping_mul(s[6]));
        a2 = a2.wrapping_add(c[2].wrapping_mul(s[5]));
        a3 = a3.wrapping_add(c[3].wrapping_mul(s[4]));
        a4 = a4.wrapping_add(c[4].wrapping_mul(s[3]));
        a5 = a5.wrapping_add(c[5].wrapping_mul(s[2]));
        a6 = a6.wrapping_add(c[6].wrapping_mul(s[1]));
        a7 = a7.wrapping_add(c[7].wrapping_mul(s[0]));
        j += 8;
    }
    while j + 4 <= order {
        let c: &[i32; 4] = coeffs[j..j + 4].try_into().unwrap();
        let s: &[i32; 4] = samples[pos - j - 4..pos - j].try_into().unwrap();
        a0 = a0.wrapping_add(c[0].wrapping_mul(s[3]));
        a1 = a1.wrapping_add(c[1].wrapping_mul(s[2]));
        a2 = a2.wrapping_add(c[2].wrapping_mul(s[1]));
        a3 = a3.wrapping_add(c[3].wrapping_mul(s[0]));
        j += 4;
    }
    let mut predicted = a0
        .wrapping_add(a1)
        .wrapping_add(a2)
        .wrapping_add(a3)
        .wrapping_add(a4.wrapping_add(a5).wrapping_add(a6.wrapping_add(a7)));
    while j < order {
        predicted = predicted.wrapping_add(coeffs[j].wrapping_mul(samples[pos - 1 - j]));
        j += 1;
    }
    predicted
}

/// Scalar fallback used when `simd-lpc` is disabled. Identical
/// arithmetic semantics to the SIMD path so callers don't need to
/// branch on the feature.
#[cfg(not(feature = "simd-lpc"))]
pub(crate) fn residuals_i32x8(qlpc: &[i32], shift: i8, samples: &[i32], order: usize) -> Vec<i32> {
    let n_out = samples.len() - order;
    let mut out = vec![0i32; n_out];
    let shift_fn = |p: i32| {
        if shift >= 0 {
            p >> shift
        } else {
            p << (-shift)
        }
    };
    let mut i = 0usize;
    // Four consecutive outputs share one coefficient load; the four
    // independent accumulator chains hide the multiply-add latency.
    while i + 4 <= n_out {
        let pos = i + order;
        let mut p0 = 0i32;
        let mut p1 = 0i32;
        let mut p2 = 0i32;
        let mut p3 = 0i32;
        for j in 0..order {
            let c = qlpc[j];
            let base = pos + 1 - j;
            let w = &samples[base - 2..base + 2];
            p0 = p0.wrapping_add(c.wrapping_mul(w[0]));
            p1 = p1.wrapping_add(c.wrapping_mul(w[1]));
            p2 = p2.wrapping_add(c.wrapping_mul(w[2]));
            p3 = p3.wrapping_add(c.wrapping_mul(w[3]));
        }
        out[i] = samples[pos].wrapping_sub(shift_fn(p0));
        out[i + 1] = samples[pos + 1].wrapping_sub(shift_fn(p1));
        out[i + 2] = samples[pos + 2].wrapping_sub(shift_fn(p2));
        out[i + 3] = samples[pos + 3].wrapping_sub(shift_fn(p3));
        i += 4;
    }
    while i < n_out {
        let pos = i + order;
        let predicted = predict_at(qlpc, samples, pos);
        out[i] = samples[pos].wrapping_sub(shift_fn(predicted));
        i += 1;
    }
    out
}

/// Compute `sum(samples[i] * samples[i-lag]) for i in lag..n` on
/// windowed f64 samples.
///
/// The outer lag loop is sequential (each lag's result is needed for
/// Levinson-Durbin), but the inner product can be split into
/// independent accumulators.
#[cfg(feature = "simd-lpc")]
pub(crate) fn autocorrelation_lag(samples: &[f64], lag: usize) -> f64 {
    let n = samples.len();
    if lag >= n {
        return 0.0;
    }
    let count = n - lag;
    let lanes = 4usize;
    let mut acc = [0.0f64; 4];
    let mut i = 0usize;
    while i + lanes <= count {
        for k in 0..lanes {
            acc[k] += samples[i + lag + k] * samples[i + k];
        }
        i += lanes;
    }
    let mut sum = acc[0] + acc[1] + acc[2] + acc[3];
    while i < count {
        sum += samples[i + lag] * samples[i];
        i += 1;
    }
    sum
}

/// Scalar fallback for [`autocorrelation_lag`].
#[cfg(not(feature = "simd-lpc"))]
pub(crate) fn autocorrelation_lag(samples: &[f64], lag: usize) -> f64 {
    let n = samples.len();
    if lag >= n {
        return 0.0;
    }
    let mut sum: f64 = 0.0;
    for i in lag..n {
        sum += samples[i] * samples[i - lag];
    }
    sum
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn residuals_simd_matches_scalar() {
        // Same input, both paths — verify identical output.
        let samples: Vec<i32> = (0..200)
            .map(|i| ((i as f64 * 0.1).sin() * 1000.0) as i32)
            .collect();
        let qlpc: Vec<i32> = vec![100, -200, 150, -50, 75, -25, 10, -5];
        let order = qlpc.len();
        let shift: i8 = 3;

        let got = residuals_i32x8(&qlpc, shift, &samples, order);

        // Reference scalar computation.
        let mut want = Vec::with_capacity(samples.len() - order);
        for k in 0..samples.len() - order {
            let pos = k + order;
            let mut predicted: i32 = 0;
            for j in 0..order {
                predicted = predicted.wrapping_add(qlpc[j].wrapping_mul(samples[pos - 1 - j]));
            }
            let predicted_shifted = predicted >> shift;
            want.push(samples[pos].wrapping_sub(predicted_shifted));
        }

        assert_eq!(got, want, "SIMD residual != scalar residual");
    }

    #[test]
    fn autocorrelation_simd_matches_scalar() {
        let samples: Vec<f64> = (0..300)
            .map(|i| ((i as f64 * 0.07).sin() * 5000.0) as f64)
            .collect();
        for lag in 0..16 {
            let got = autocorrelation_lag(&samples, lag);
            let mut want = 0.0;
            for i in lag..samples.len() {
                want += samples[i] * samples[i - lag];
            }
            let rel_err = (got - want).abs() / want.abs().max(1.0);
            assert!(
                rel_err < 1e-9,
                "lag {lag}: SIMD {got} != scalar {want} (rel_err {rel_err})"
            );
        }
    }

    #[test]
    fn residuals_handles_short_input() {
        // Input shorter than 8 samples — exercises the tail path.
        let samples = vec![100, 200, 300, 400, 500];
        let qlpc = vec![10, -20];
        let order = qlpc.len();
        let got = residuals_i32x8(&qlpc, 0, &samples, order);
        assert_eq!(got.len(), samples.len() - order);
    }
}
