//! Canonical Huffman decoding (RFC 1951 "puff" algorithm).
//!
//! The Ruby Omnizip::Formats reference uses libmspack's two-level table; the
//! canonical counts/first-symbol decode below reads the same wire format
//! and is simpler to prove correct (the Ruby LSB long-code path has an
//! out-of-bounds trap in the neighborhood of omnizip-rs#34).

use crate::format_support::error::{Error, Result};

pub const MAX_BITS: usize = 16;

/// Canonical Huffman decode structure built from code lengths.
pub struct DecodeTable {
    /// Number of codes of each length (1..=MAX_BITS).
    pub counts: [usize; MAX_BITS + 1],
    /// Symbols ordered by (code length, symbol value).
    pub symbols: Vec<u16>,
}

impl DecodeTable {
    /// Build from per-symbol code lengths (0 = unused).
    pub fn build(lengths: &[usize]) -> Self {
        let mut counts = [0usize; MAX_BITS + 1];
        for &len in lengths {
            if len > 0 && len <= MAX_BITS {
                counts[len] += 1;
            }
        }
        let mut offsets = [0usize; MAX_BITS + 2];
        for len in 1..=MAX_BITS {
            offsets[len + 1] = offsets[len] + counts[len];
        }
        let mut symbols = vec![0u16; lengths.len()];
        for (sym, &len) in lengths.iter().enumerate() {
            if len > 0 && len <= MAX_BITS {
                symbols[offsets[len]] = sym as u16;
                offsets[len] += 1;
            }
        }
        Self { counts, symbols }
    }

    /// Decode one symbol. `next_bit` yields the next stream bit; canonical
    /// codes accumulate LSB-read bits into an MSB-first code per RFC 1951.
    pub fn decode<F>(&self, next_bit: &mut F) -> Result<u16>
    where
        F: FnMut() -> Result<bool>,
    {
        let mut code = 0usize;
        let mut first = 0usize;
        let mut index = 0usize;
        for len in 1..=MAX_BITS {
            code |= usize::from(next_bit()?);
            let count = self.counts[len];
            if code < first + count {
                return Ok(self.symbols[index + (code - first)]);
            }
            index += count;
            first = (first + count) << 1;
            code <<= 1;
        }
        Err(Error::InvalidField {
            field: "huffman code length",
            value: MAX_BITS as u32,
        })
    }
}
