//! MSB-first bit reader for FLAC bitstreams.
//!
//! FLAC encodes all bit-level data MSB-first (the first bit is in the
//! most-significant position of the first byte). This is the opposite
//! of ZSTD's LSB-first `BitStream`.
//!
//! The reader keeps a 64-bit window of upcoming bits refilled a byte at
//! a time, so small reads (`read_bits`, unary/Rice symbols) are a few
//! shifts instead of per-bit loops.

#![forbid(unsafe_code)]

/// MSB-first bit reader over a byte slice.
#[derive(Debug)]
pub struct BitReader<'a> {
    data: &'a [u8],
    /// Next byte to load into `buf`.
    next_byte: usize,
    /// Low `nbits` bits of `buf` are the upcoming bit stream; the next
    /// bit to read is at bit position `nbits - 1`.
    buf: u64,
    /// Number of valid bits in `buf` (0..=64).
    nbits: u32,
    /// Set when a read went past the end of the buffer. Reads past the
    /// end still return zero bits, but callers can reject truncated
    /// streams by checking [`BitReader::overread`].
    overread: bool,
}

#[inline]
fn mask_bits(n: u32) -> u64 {
    if n >= 64 {
        u64::MAX
    } else {
        (1u64 << n) - 1
    }
}

impl<'a> BitReader<'a> {
    #[must_use]
    pub fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            next_byte: 0,
            buf: 0,
            nbits: 0,
            overread: false,
        }
    }

    /// Whether any read consumed bits past the end of the buffer.
    #[must_use]
    pub fn overread(&self) -> bool {
        self.overread
    }

    /// Fill the bit window from the input. Leaves at least 57 bits
    /// available whenever enough input bytes remain.
    #[inline]
    fn refill(&mut self) {
        while self.nbits <= 56 && self.next_byte < self.data.len() {
            self.buf = (self.buf << 8) | u64::from(self.data[self.next_byte]);
            self.next_byte += 1;
            self.nbits += 8;
        }
    }

    /// Total bits consumed from the start of the input.
    #[inline]
    fn bits_consumed(&self) -> usize {
        self.next_byte * 8 - self.nbits as usize
    }

    /// Read `n` bits MSB-first. Returns 0 if `n == 0`.
    /// Returns the available bits for reads past the end of the buffer.
    #[inline]
    #[must_use]
    pub fn read_bits(&mut self, n: u32) -> u32 {
        if n == 0 {
            return 0;
        }
        if n > 56 {
            let mut result = 0u32;
            let mut remaining = n;
            while remaining > 0 {
                let take = remaining.min(32);
                let part = self.read_bits(take);
                result = result.wrapping_shl(take) | part;
                remaining -= take;
            }
            return result;
        }
        self.refill();
        if self.nbits >= n {
            let shift = self.nbits - n;
            let result = ((self.buf >> shift) & ((1u64 << n) - 1)) as u32;
            self.nbits = shift;
            self.buf &= mask_bits(shift);
            result
        } else {
            let result = (self.buf & mask_bits(self.nbits)) as u32;
            self.nbits = 0;
            self.buf = 0;
            self.overread = true;
            result
        }
    }

    /// Read a unary-coded value: count the number of leading ZERO-bits
    /// until a single ONE-bit terminator is read. Used for Rice residual
    /// coding per the FLAC spec.
    ///
    /// Counts in whole-window chunks via `leading_zeros`, so long
    /// quotients cost one iteration per 64 bits instead of one per bit.
    #[inline]
    #[must_use]
    pub fn read_unary(&mut self) -> u32 {
        let mut count = 0u32;
        loop {
            if self.nbits == 0 {
                self.refill();
                if self.nbits == 0 {
                    self.overread = true;
                    return count;
                }
            }
            // Left-align the valid bits so leading_zeros counts the
            // zero run at the head of the stream.
            let shifted = self.buf << (64 - self.nbits);
            let leading = shifted.leading_zeros();
            if leading >= self.nbits {
                count = count.saturating_add(self.nbits);
                self.nbits = 0;
                self.buf = 0;
                continue;
            }
            let consume = leading + 1;
            self.nbits -= consume;
            self.buf &= mask_bits(self.nbits);
            return count + leading;
        }
    }

    /// Fast Rice-symbol decode from the current 64-bit window, if the
    /// quotient, terminator and `k` remainder bits all fit.
    #[allow(clippy::inline_always)]
    #[inline(always)]
    fn try_rice_fast(&mut self, k: u32) -> Option<i32> {
        if self.nbits <= k {
            return None;
        }
        let shifted = self.buf << (64 - self.nbits);
        let leading = shifted.leading_zeros();
        let need = leading + 1 + k;
        if need > self.nbits {
            return None;
        }
        let remainder = if k == 0 {
            0
        } else {
            let shift = self.nbits - leading - 1 - k;
            ((self.buf >> shift) & ((1u64 << k) - 1)) as u32
        };
        self.nbits -= need;
        self.buf &= mask_bits(self.nbits);
        let value = leading.wrapping_shl(k) | remainder;
        Some(if value & 1 != 0 {
            -((value >> 1) as i32) - 1
        } else {
            (value >> 1) as i32
        })
    }

    /// Read a signed value using Rice coding with parameter `k`.
    ///
    /// Fast path: when the unary quotient, terminator and `k` remainder
    /// bits all fit in the current 64-bit window, the symbol is decoded
    /// with one `leading_zeros` plus shifts, with no refill/branch
    /// churn. One refill is tried before falling back to the general
    /// path for long quotients or truncated input.
    #[allow(clippy::inline_always)]
    #[inline(always)]
    #[must_use]
    pub fn read_rice_signed(&mut self, k: u32) -> i32 {
        if let Some(value) = self.try_rice_fast(k) {
            return value;
        }
        self.refill();
        if let Some(value) = self.try_rice_fast(k) {
            return value;
        }
        let quotient = self.read_unary();
        let remainder = if k == 0 { 0 } else { self.read_bits(k) };
        let value = quotient.wrapping_shl(k) | remainder;
        // Zigzag decode.
        if value & 1 != 0 {
            -((value >> 1) as i32) - 1
        } else {
            (value >> 1) as i32
        }
    }

    /// Align to the next byte boundary.
    pub fn align_byte(&mut self) {
        let consumed = self.bits_consumed();
        let rem = consumed & 7;
        if rem != 0 {
            let skip = (8 - rem) as u32;
            self.refill();
            if self.nbits >= skip {
                self.nbits -= skip;
                self.buf &= mask_bits(self.nbits);
            } else {
                self.nbits = 0;
                self.buf = 0;
            }
        }
    }

    /// Current position in bytes (after alignment), rounding up from
    /// any partially consumed byte.
    #[must_use]
    pub fn byte_position(&self) -> usize {
        self.bits_consumed().div_ceil(8)
    }

    /// Remaining bytes from the current byte position.
    #[must_use]
    pub fn remaining_bytes(&self) -> usize {
        self.data.len().saturating_sub(self.bits_consumed() / 8)
    }

    /// Peek at the next byte without consuming.
    #[must_use]
    pub fn peek_byte(&self) -> Option<u8> {
        self.data.get(self.bits_consumed() / 8).copied()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_msb_first() {
        // 0xB5 = 1011_0101. Reading 4 bits MSB-first: 1011 = 11.
        let mut br = BitReader::new(&[0xB5]);
        assert_eq!(br.read_bits(4), 0b1011);
        // Next 4 bits: 0101 = 5.
        assert_eq!(br.read_bits(4), 0b0101);
    }

    #[test]
    fn read_across_bytes() {
        // [0x12, 0x34] = 0001_0010 0011_0100.
        let mut br = BitReader::new(&[0x12, 0x34]);
        assert_eq!(br.read_bits(8), 0x12);
        assert_eq!(br.read_bits(8), 0x34);
    }

    #[test]
    fn read_unary_zeros() {
        // Per FLAC spec: 0b0001_0000 = 3 zeros then a one.
        let mut br = BitReader::new(&[0x10]);
        assert_eq!(br.read_unary(), 3);
    }

    #[test]
    fn read_rice_signed() {
        // Per FLAC spec: unary = "value zeros followed by 1".
        // Rice(k=2): value 5 → quotient 1, remainder 1.
        // Unary(1) = "01" (1 zero then 1). Remainder 1 in 2 bits = "01".
        // Byte: 01_01_0000 = 0x50.
        let mut br = BitReader::new(&[0x50]);
        let val = br.read_rice_signed(2);
        // (1 << 2) | 1 = 5. Zigzag: 5 is odd → -(5>>1)-1 = -2-1 = -3.
        // Rice maps unsigned to signed: 0→0, 1→-1, 2→1, 3→-2, 4→2, 5→-3.
        assert_eq!(val, -3);
    }

    #[test]
    fn align_to_byte() {
        let mut br = BitReader::new(&[0xFF, 0xAA]);
        let _ = br.read_bits(3);
        br.align_byte();
        assert_eq!(br.byte_position(), 1);
        assert_eq!(br.read_bits(8), 0xAA);
    }

    #[test]
    fn read_unary_spanning_multiple_bytes() {
        // 23 zero bits followed by a one.
        let mut br = BitReader::new(&[0x00, 0x00, 0x01]);
        assert_eq!(br.read_unary(), 23);
    }

    #[test]
    fn read_bits_matches_reference_over_odd_sizes() {
        let data: Vec<u8> = (0u8..64).map(|i| i.wrapping_mul(37) ^ 0x5A).collect();
        let mut br = BitReader::new(&data);
        let mut expected_bits: Vec<u8> = Vec::new();
        for &b in &data {
            for i in (0..8).rev() {
                expected_bits.push((b >> i) & 1);
            }
        }
        let mut cursor = 0usize;
        for n in [1u32, 3, 7, 11, 16, 5, 23, 32, 1, 8, 13] {
            let mut expected = 0u32;
            for _ in 0..n {
                expected = (expected << 1) | u32::from(expected_bits[cursor]);
                cursor += 1;
            }
            assert_eq!(br.read_bits(n), expected, "n={n}");
        }
    }

    #[test]
    fn overread_sets_flag() {
        let mut br = BitReader::new(&[0xAB]);
        assert_eq!(br.read_bits(8), 0xAB);
        assert!(!br.overread());
        let _ = br.read_bits(4);
        assert!(br.overread());
    }
}
