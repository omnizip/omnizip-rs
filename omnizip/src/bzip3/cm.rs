//! Context-mixing arithmetic coder for bzip3 blocks.
//!
//! Byte-wise adaptive model driving a 32-bit carry-less range coder:
//! an order-0 table (`C0`), an order-1 table keyed by the previous byte
//! (`C1`), and an interpolated adaptive probability map (`C2`) selected
//! by the binary-tree prefix context and a run-length flag.
//!
//! Every operation uses explicit wrapping `u32` arithmetic so the coder
//! is bit-exact across debug/release builds and platforms. The model
//! size is fixed (≈146 KiB) and all loops are bounded by the decoded
//! byte count, so malformed input cannot cause unbounded work.

const C0_INIT: u16 = 1 << 15;
const C2_ROWS: usize = 512;
const C2_COLS: usize = 17;

/// Adaptive model state. Reused across blocks with [`CmModel::reset`].
pub(crate) struct CmModel {
    c0: [u16; 256],
    c1: Vec<u16>,
    c2: Vec<u16>,
}

impl CmModel {
    pub(crate) fn new() -> Self {
        let mut model = Self {
            c0: [C0_INIT; 256],
            c1: vec![C0_INIT; 256 * 256],
            c2: vec![0; C2_ROWS * C2_COLS],
        };
        model.reset();
        model
    }

    pub(crate) fn reset(&mut self) {
        self.c0.fill(C0_INIT);
        self.c1.fill(C0_INIT);
        for k in 0..C2_COLS {
            let value = if k == C2_COLS - 1 {
                0xFFFF
            } else {
                (k as u16) << 12
            };
            for row in 0..C2_ROWS {
                self.c2[row * C2_COLS + k] = value;
            }
        }
    }
}

#[inline]
fn update0(p: &mut u16, shift: u32) {
    *p -= *p >> shift;
}

#[inline]
fn update1(p: &mut u16, shift: u32) {
    *p += (*p ^ 0xFFFF) >> shift;
}

/// Predict the probability of a 1 bit for tree context `ctx`.
#[inline]
fn predict(model: &CmModel, c1: usize, c2: usize, ctx: usize, f: usize) -> (u32, usize, usize) {
    let p0 = u32::from(model.c0[ctx]);
    let p1 = u32::from(model.c1[c1 * 256 + ctx]);
    let p2 = u32::from(model.c1[c2 * 256 + ctx]);
    let p = ((p0 + p1) * 7 + p2 + p2) >> 4;
    let j = (p >> 12) as usize;
    let row = 2 * ctx + f;
    let base = row * C2_COLS;
    let x1 = i32::from(model.c2[base + j]);
    let x2 = i32::from(model.c2[base + j + 1]);
    let ssep = x1 + (((x2 - x1) * ((p & 4095) as i32)) >> 12);
    // ssep is an interpolation between two non-negative u16 values.
    let prob = (ssep as u32) * 3 + p;
    (prob, row, j)
}

#[inline]
fn apply_update(model: &mut CmModel, c1: usize, ctx: usize, row: usize, j: usize, bit: bool) {
    let base = row * C2_COLS;
    if bit {
        update1(&mut model.c0[ctx], 2);
        update1(&mut model.c1[c1 * 256 + ctx], 4);
        update1(&mut model.c2[base + j], 6);
        update1(&mut model.c2[base + j + 1], 6);
    } else {
        update0(&mut model.c0[ctx], 2);
        update0(&mut model.c1[c1 * 256 + ctx], 4);
        update0(&mut model.c2[base + j], 6);
        update0(&mut model.c2[base + j + 1], 6);
    }
}

/// Encode `data` with the context-mixing arithmetic coder.
///
/// Output length is at most `data.len() + data.len() / 50 + 32` for
/// representable block sizes (the bzip3 block bound).
pub(crate) fn encode(data: &[u8], model: &mut CmModel) -> Vec<u8> {
    model.reset();
    let mut out = Vec::with_capacity(data.len() + 16);
    let mut high: u32 = 0xFFFF_FFFF;
    let mut low: u32 = 0;
    let mut c1: usize = 0;
    let mut c2: usize = 0;
    let mut run: u32 = 0;

    for &byte in data {
        if c1 == c2 {
            run = run.saturating_add(1);
        } else {
            run = 0;
        }
        let f = usize::from(run > 2);
        let mut ctx: usize = 1;
        let mut c = byte;
        for _ in 0..8 {
            let (prob, row, j) = predict(model, c1, c2, ctx, f);
            let bit = (c & 0x80) != 0;
            if bit {
                let delta = (((u64::from(high.wrapping_sub(low))) * u64::from(prob)) >> 18) as u32;
                high = low.wrapping_add(delta);
                while (low ^ high) < 0x0100_0000 {
                    out.push((low >> 24) as u8);
                    low <<= 8;
                    high = (high << 8) + 0xFF;
                }
                apply_update(model, c1, ctx, row, j, true);
                ctx = ctx * 2 + 1;
            } else {
                let delta = ((((u64::from(high.wrapping_sub(low))) * u64::from(prob)) >> 18)
                    as u32)
                    .wrapping_add(1);
                low = low.wrapping_add(delta);
                while (low ^ high) < 0x0100_0000 {
                    out.push((low >> 24) as u8);
                    low <<= 8;
                    high = (high << 8) + 0xFF;
                }
                apply_update(model, c1, ctx, row, j, false);
                ctx *= 2;
            }
            c <<= 1;
        }
        c2 = c1;
        c1 = ctx & 255;
    }

    // Flush the four bytes of the low interval endpoint.
    out.extend_from_slice(&low.to_be_bytes());
    out
}

/// Decode exactly `size` bytes from `input`.
///
/// Mirrors the reference decoder's out-of-input behaviour: once the
/// input cursor passes the end, each further 8-bit read contributes the
/// bit pattern `0xFFFFFFFF` (i.e. `code = (code << 8) - 1`). The loop
/// count depends only on `size`, never on input contents.
pub(crate) fn decode(input: &[u8], size: usize, model: &mut CmModel) -> Vec<u8> {
    model.reset();
    let mut out = Vec::with_capacity(size);
    let mut high: u32 = 0xFFFF_FFFF;
    let mut low: u32 = 0;
    let mut c1: usize = 0;
    let mut c2: usize = 0;
    let mut run: u32 = 0;
    let mut pos: usize = 0;

    let mut read_in = || -> u32 {
        if pos < input.len() {
            let b = u32::from(input[pos]);
            pos += 1;
            b
        } else {
            u32::MAX
        }
    };

    let mut code: u32 = 0;
    for _ in 0..4 {
        code = code.wrapping_shl(8).wrapping_add(read_in());
    }

    for _ in 0..size {
        if c1 == c2 {
            run = run.saturating_add(1);
        } else {
            run = 0;
        }
        let f = usize::from(run > 2);
        let mut ctx: usize = 1;
        while ctx < 256 {
            let (prob, row, j) = predict(model, c1, c2, ctx, f);
            let mid = low.wrapping_add(
                (((u64::from(high.wrapping_sub(low))) * u64::from(prob)) >> 18) as u32,
            );
            let bit = code <= mid;
            if bit {
                high = mid;
            } else {
                low = mid.wrapping_add(1);
            }
            while (low ^ high) < 0x0100_0000 {
                low <<= 8;
                high = (high << 8) + 0xFF;
                code = code.wrapping_shl(8).wrapping_add(read_in());
            }
            apply_update(model, c1, ctx, row, j, bit);
            ctx = if bit { ctx * 2 + 1 } else { ctx * 2 };
        }
        c2 = c1;
        let byte = (ctx & 255) as u8;
        c1 = usize::from(byte);
        out.push(byte);
    }

    out
}

#[cfg(test)]
mod tests {
    use super::{decode, encode, CmModel};

    #[test]
    fn round_trip_empty_and_short() {
        let mut model = CmModel::new();
        for data in [&b""[..], b"a", b"ab", b"banana", b"hello bzip3"] {
            let encoded = encode(data, &mut model);
            let decoded = decode(&encoded, data.len(), &mut model);
            assert_eq!(decoded, data);
        }
    }

    #[test]
    fn round_trip_compressible_and_random() {
        let mut model = CmModel::new();
        let text: Vec<u8> = b"the quick brown fox jumps over the lazy dog. ".repeat(200);
        let mut x = 0x1234_5678_9ABC_DEF0u64;
        let random: Vec<u8> = (0..4096)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                (x >> 24) as u8
            })
            .collect();
        for data in [&text, &random] {
            let encoded = encode(data, &mut model);
            let decoded = decode(&encoded, data.len(), &mut model);
            assert_eq!(decoded, *data);
        }
    }

    #[test]
    fn truncated_input_is_bounded_and_deterministic() {
        let mut model = CmModel::new();
        let a = decode(&[1, 2, 3], 64, &mut model);
        let b = decode(&[1, 2, 3], 64, &mut model);
        assert_eq!(a, b);
        assert_eq!(a.len(), 64);
    }
}
