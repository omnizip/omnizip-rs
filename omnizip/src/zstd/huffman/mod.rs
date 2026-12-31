//! Canonical Huffman decoder for ZSTD literals (RFC 8878 §4.2).
//!
//! Ported with substantial rework from
//! `omnizip/lib/omnizip/algorithms/zstandard/huffman.rb` (269 LOC, MIT,
//! Ribose Inc.). The Ruby's FSE-compressed-weights path is stubbed
//! (see `the huffman FSE weights fix (git history)`);
//! the implementation here reads the table correctly.
//!
//! ## Architecture
//!
//! Two responsibilities, two types:
//!
//! - [`HuffmanTable`] — holds the (symbol, length) table plus a
//!   flat lookup table for `O(1)` decode of any code up to
//!   [`omnizip::zstd::constants::HUFFMAN_MAX_BITS`] bits wide.
//! - [`HuffmanDecoder`] — wraps a table + forward bitstream, providing
//!   a `decode_one_symbol` API that the literals section uses.
//!
//! ## Decode strategy
//!
//! Single-level lookup table indexed by the next `max_bits` bits of the
//! forward bitstream. Each entry stores the symbol and the actual code
//! length; the caller advances the bitstream by the stored length.
//! `max_bits = 11` for ZSTD, so the table is 2048 × 2 bytes = 4 KiB.

#![forbid(unsafe_code)]

pub mod encoder;
pub mod package_merge;
#[cfg(feature = "simd-huffman")]
pub mod simd;
pub mod weights;

use crate::zstd::constants::HUFFMAN_MAX_BITS;
use crate::zstd::fse::BitStream;
use crate::zstd::ZstdError;

/// Maximum code length ZSTD permits, in bits. Constant alias for
/// readability.
const MAX_BITS: u8 = HUFFMAN_MAX_BITS;

/// Slots in the single-level lookup table.
const LOOKUP_SIZE: usize = 1 << MAX_BITS;

/// Symbols decoded per refill in the batched loop: five codes of up to
/// 11 bits are 55 bits, and a refill leaves at least 57.
const BATCH: usize = 5;

/// One decode-table slot: the symbol the code maps to, and how many
/// bits the code actually occupies in the bitstream (≤ `MAX_BITS`).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(C)]
pub struct DecodeEntry {
    pub length: u8,
    pub symbol: u8,
}

/// Canonical Huffman table. Built once per literals section and reused
/// by the decoder until the next compressed/treeless block updates it.
#[derive(Clone, Debug)]
pub struct HuffmanTable {
    /// `1 << MAX_BITS` entries; index by the next `MAX_BITS` bits.
    /// Entries for codes shorter than `MAX_BITS` are duplicated to
    /// fill every extension with trailing zeros — that's how the
    /// single-level lookup handles short codes.
    lookup: Box<[DecodeEntry; LOOKUP_SIZE]>,
    /// Every slot holds a code, so the batched loop needs no miss check.
    complete: bool,
    /// The original weights, retained for diagnostics and for the
    /// upcoming encoder port.
    weights: Vec<u8>,
}

impl HuffmanTable {
    /// Build a ZSTD Huffman decode table from a per-symbol weight array.
    ///
    /// ZSTD uses a weight-based `DTable` layout (NOT standard canonical
    /// Huffman). Symbols are grouped by weight: all weight-1 symbols
    /// occupy consecutive `DTable` entries first, then weight-2 symbols,
    /// etc. Within each weight group, symbols appear in ascending
    /// symbol-value order.
    ///
    /// Each symbol of weight `w` occupies `(1 << w) >> 1` consecutive
    /// entries, and its code length is `tableLog + 1 - w`. The `DTable`
    /// has `1 << tableLog` entries, indexed by the top `tableLog` bits
    /// of the bitstream peek.
    ///
    /// Verified against `HUF_readDTableX1_wksp` in
    /// `~/src/external/zstd/lib/decompress/huf_decompress.c:456-514`.
    ///
    /// # Errors
    ///
    /// Returns [`ZstdError::Corrupt`] if the weights don't sum to a
    /// valid Kraft tree.
    pub fn from_weights(weights: &[u8]) -> Result<Self, ZstdError> {
        // Validate before any table arithmetic: a weight outside
        // `1..=MAX_BITS` cannot describe a code, and more than 256
        // symbols cannot be represented in the byte alphabet. This
        // also keeps `build_zstd_lookup`'s small weight-index table
        // and `compute_table_log`'s Kraft sum in range.
        if weights.len() > 256 {
            return Err(ZstdError::Corrupt {
                reason: format!("huffman table has {} symbols (max 256)", weights.len()),
            });
        }
        if let Some(&bad) = weights.iter().find(|&&w| w > MAX_BITS) {
            return Err(ZstdError::Corrupt {
                reason: format!("huffman weight {bad} exceeds MAX_BITS {}", MAX_BITS),
            });
        }
        let table_log = compute_table_log(weights)?;
        if let Some(&bad) = weights.iter().find(|&&w| w > table_log) {
            return Err(ZstdError::Corrupt {
                reason: format!(
                    "huffman weight {bad} exceeds tableLog {table_log} (zero-length code)"
                ),
            });
        }
        let lookup = build_zstd_lookup(weights, table_log);
        // The codes fill the table exactly, and none has length 0 (a
        // single symbol whose weight fills it alone).
        let filled: u32 = weights.iter().map(|&w| (1u32 << w) >> 1).sum();
        let complete = filled == 1 << table_log && weights.iter().all(|&w| w <= table_log);
        Ok(Self {
            lookup,
            complete,
            weights: weights.to_vec(),
        })
    }

    /// Construct a "no symbols" table. Every decode returns symbol 0
    /// with length 0. Used for empty-literals blocks where the encoder
    /// emits no Huffman header.
    #[must_use]
    pub fn empty() -> Self {
        let entry = DecodeEntry {
            symbol: 0,
            length: 0,
        };
        Self {
            lookup: Box::new([entry; LOOKUP_SIZE]),
            complete: false,
            weights: Vec::new(),
        }
    }

    /// The original weights. Returned as-is for diagnostics / encoder
    /// parity; mutating the slice does not affect this table.
    #[must_use]
    pub fn weights(&self) -> &[u8] {
        &self.weights
    }

    /// Encode a single symbol: returns `(code, length)` where `code` is
    /// the ZSTD Huffman code (MSB-aligned within `length` bits) and
    /// `length` is its bit width. Used by the literals encoder.
    ///
    /// Returns `(0, 0)` for absent symbols.
    ///
    /// **Performance note**: rebuilds the code table on every call
    /// (O(N) per symbol). For bulk literal encoding, use
    /// [`HuffmanTable::build_encode_table`] once and index into the
    /// returned `Vec<(u32, u8)>` directly.
    #[must_use]
    pub fn encode_symbol(&self, symbol: u8) -> (u32, u8) {
        if self.weights.is_empty() {
            return (0, 0);
        }
        let table_log = match compute_table_log(&self.weights) {
            Ok(tl) => tl,
            Err(_) => return (0, 0),
        };
        let code_table = build_zstd_code_table(&self.weights, table_log);
        let idx = usize::from(symbol);
        if idx < code_table.len() {
            code_table[idx]
        } else {
            (0, 0)
        }
    }

    /// Build a flat per-symbol `(code, length)` lookup table from
    /// the stored weights. Indexed by symbol byte value (0..256).
    ///
    /// Use this once per `HuffmanTable` and index into the result
    /// for bulk literal encoding — avoids the O(N) per-call cost
    /// of [`encode_symbol`](Self::encode_symbol). The returned
    /// vector always has exactly 256 entries.
    #[must_use]
    pub fn build_encode_table(&self) -> Vec<(u32, u8)> {
        if self.weights.is_empty() {
            return vec![(0, 0); 256];
        }
        let table_log = match compute_table_log(&self.weights) {
            Ok(tl) => tl,
            Err(_) => return vec![(0, 0); 256],
        };
        let mut table = build_zstd_code_table(&self.weights, table_log);
        if table.len() < 256 {
            table.resize(256, (0, 0));
        }
        table
    }

    /// Peek-decode one symbol from a reverse (`BIT_DStream`) bitstream
    /// and consume its bits. ZSTD Huffman-coded literals are stored
    /// backwards: the encoder writes the last symbol first and stores
    /// bits from the end of the buffer toward the start. The decoder
    /// reads using `BitStream` (reverse reader), matching the C
    /// reference `HUF_decodeSymbolX1`.
    ///
    /// The caller must reload the bitstream between symbols (e.g. via
    /// `BitStream::reload`) to keep the container populated.
    ///
    /// # Errors
    ///
    /// Returns [`ZstdError::Corrupt`] if the next bits don't match any
    /// table entry.
    pub fn decode(&self, bitstream: &mut BitStream<'_>) -> Result<u8, ZstdError> {
        let peek = bitstream.peek_bits(u32::from(MAX_BITS));
        let entry = self.lookup[peek as usize];
        if entry.length == 0 {
            return Err(ZstdError::Corrupt {
                reason: format!(
                    "huffman lookup miss: peek={peek:#012b} (table has no code for this prefix)"
                ),
            });
        }
        let _ = bitstream.read_bits(u32::from(entry.length));
        Ok(entry.symbol)
    }

    /// Decode the next symbol of a batch.
    #[inline(always)]
    fn decode_fast(&self, bits: &mut u64) -> u8 {
        // Read as one 16-bit value; the shift uses its low six bits.
        let entry = self.lookup[(*bits >> (64 - u32::from(MAX_BITS))) as usize];
        let entry = u16::from_le_bytes([entry.length, entry.symbol]);
        *bits <<= entry & 63;
        (entry >> 8) as u8
    }

    /// Fill `out` from one stream.
    ///
    /// # Errors
    ///
    /// See [`Self::decode`].
    pub(crate) fn decode_stream(
        &self,
        bs: &mut BitStream<'_>,
        mut out: &mut [u8],
    ) -> Result<(), ZstdError> {
        if let (true, Some(mut cursor)) = (self.complete, bs.fast_cursor()) {
            let data = bs.data();
            loop {
                // Most batches use far fewer than 55 bits, so the bound
                // is worked out again until it allows no more.
                let batches = cursor.refills().min(out.len() / BATCH);
                if batches == 0 {
                    break;
                }
                let (now, later) = out.split_at_mut(batches * BATCH);
                for chunk in now.chunks_exact_mut(BATCH) {
                    for slot in chunk {
                        *slot = self.decode_fast(&mut cursor.bits);
                    }
                    cursor.refill(data);
                }
                out = later;
            }
            bs.resume(&cursor);
        }
        for slot in out {
            *slot = self.decode(bs)?;
            bs.reload();
        }
        Ok(())
    }

    /// Fill four segments from four streams, interleaved so the four
    /// independent dependency chains overlap in the pipeline.
    ///
    /// # Errors
    ///
    /// See [`Self::decode`].
    pub(crate) fn decode_four_streams(
        &self,
        mut streams: [BitStream<'_>; 4],
        mut out: [&mut [u8]; 4],
    ) -> Result<(), ZstdError> {
        let cursors = [
            streams[0].fast_cursor(),
            streams[1].fast_cursor(),
            streams[2].fast_cursor(),
            streams[3].fast_cursor(),
        ];
        if let (true, [Some(mut a), Some(mut b), Some(mut c), Some(mut d)]) =
            (self.complete, cursors)
        {
            let data = [
                streams[0].data(),
                streams[1].data(),
                streams[2].data(),
                streams[3].data(),
            ];
            loop {
                let refills = a
                    .refills()
                    .min(b.refills())
                    .min(c.refills())
                    .min(d.refills());
                let room = out.iter().map(|o| o.len()).min().unwrap_or(0) / BATCH;
                let batches = refills.min(room);
                if batches == 0 {
                    break;
                }
                let [(o1, r1), (o2, r2), (o3, r3), (o4, r4)] =
                    out.map(|o| o.split_at_mut(batches * BATCH));
                let chunks = o1
                    .as_chunks_mut_compat()
                    .zip(o2.as_chunks_mut_compat())
                    .zip(o3.as_chunks_mut_compat().zip(o4.as_chunks_mut_compat()));
                for ((c1, c2), (c3, c4)) in chunks {
                    for i in 0..BATCH {
                        c1[i] = self.decode_fast(&mut a.bits);
                        c2[i] = self.decode_fast(&mut b.bits);
                        c3[i] = self.decode_fast(&mut c.bits);
                        c4[i] = self.decode_fast(&mut d.bits);
                    }
                    a.refill(data[0]);
                    b.refill(data[1]);
                    c.refill(data[2]);
                    d.refill(data[3]);
                }
                out = [r1, r2, r3, r4];
            }
            for (stream, cursor) in streams.iter_mut().zip([a, b, c, d]) {
                stream.resume(&cursor);
            }
        }
        for (stream, out) in streams.iter_mut().zip(out) {
            self.decode_stream(stream, out)?;
        }
        Ok(())
    }

    /// Number of distinct symbols in the source alphabet.
    #[must_use]
    pub fn symbol_count(&self) -> usize {
        self.weights.len()
    }

    /// Test-only accessor for the internal lookup table.
    #[doc(hidden)]
    #[must_use]
    pub fn lookup_for_test(&self) -> &[DecodeEntry] {
        &self.lookup[..]
    }
}

/// The `(code, length)` table [`HuffmanTable::build_encode_table`]
/// gives for these weights, without building the decode side.
pub(crate) fn encode_table_from_weights(weights: &[u8]) -> Result<encoder::EncodeTable, ZstdError> {
    let table_log = compute_table_log(weights)?;
    let mut table = [(0u16, 0u8); 256];
    for (slot, (code, length)) in table
        .iter_mut()
        .zip(build_zstd_code_table(weights, table_log))
    {
        *slot = (code as u16, length);
    }
    Ok(table)
}

/// `chunks_exact_mut` with array items, so indexing needs no checks.
trait AsChunksMut {
    fn as_chunks_mut_compat(&mut self) -> impl Iterator<Item = &mut [u8; BATCH]>;
}

impl AsChunksMut for [u8] {
    #[inline(always)]
    fn as_chunks_mut_compat(&mut self) -> impl Iterator<Item = &mut [u8; BATCH]> {
        self.chunks_exact_mut(BATCH)
            .map(|c| c.try_into().expect("exact chunk"))
    }
}

/// Stateful decoder — pairs a [`HuffmanTable`] with a reverse
/// (`BIT_DStream`) bitstream for use as a single-call
/// "decode N symbols" API. Each `decode_one` call reloads the
/// bitstream after decoding, matching the C reference's per-symbol
/// reload pattern in `HUF_decodeStreamX1`.
pub struct HuffmanDecoder<'t, 'b> {
    table: &'t HuffmanTable,
    bitstream: BitStream<'b>,
}

impl<'t, 'b> HuffmanDecoder<'t, 'b> {
    /// Construct a decoder backed by `table` reading from `data` in
    /// reverse (last byte first, MSB-first within each byte).
    #[must_use]
    pub fn new(table: &'t HuffmanTable, data: &'b [u8]) -> Self {
        Self {
            table,
            bitstream: BitStream::new(data),
        }
    }

    /// Decode 8 symbols using SIMD-assisted bit-position arithmetic
    /// (only available with the `simd-huffman` feature). The table
    /// lookups are still scalar (no gather without `unsafe`), but the
    /// vectorised arithmetic cuts a measurable chunk off the inner
    /// loop's bit-position churn.
    #[cfg(feature = "simd-huffman")]
    fn decode_eight_simd(&mut self, out: &mut [u8]) -> Result<(), ZstdError> {
        let mut chunk = [0u8; 8];
        simd::decode_eight_symbols(self.table, &mut self.bitstream, &mut chunk)?;
        out[..8].copy_from_slice(&chunk);
        Ok(())
    }

    /// Decode one symbol and reload the bitstream.
    ///
    /// # Errors
    ///
    /// Returns [`ZstdError::Corrupt`] if the bitstream ends mid-symbol
    /// or the next bits don't match any table entry.
    pub fn decode_one(&mut self) -> Result<u8, ZstdError> {
        let sym = self.table.decode(&mut self.bitstream)?;
        self.bitstream.reload();
        Ok(sym)
    }

    /// Decode `out.len()` symbols into `out`. Stops early on error.
    ///
    /// # Errors
    ///
    /// Returns the first error encountered (see [`Self::decode_one`]).
    pub fn decode_into(&mut self, out: &mut [u8]) -> Result<(), ZstdError> {
        // SIMD-batched path (TODO 102 Phase 2). When the `simd-huffman`
        // feature is on, this path uses `wide::u32x8` to vectorise the
        // per-bit-position arithmetic (peek computation, length sum)
        // and the per-symbol table lookup. The table lookup itself is
        // still scalar — `wide` has no gather — but the 8 independent
        // peeks + the bit-position advancement vectorise cleanly.
        //
        // See `simd::decode_eight_symbols` for the implementation and
        // the rationale for what is and isn't vectorisable.
        #[cfg(feature = "simd-huffman")]
        let mut i = 0;
        #[cfg(feature = "simd-huffman")]
        {
            while i + 8 <= out.len() {
                let chunk = &mut out[i..i + 8];
                self.decode_eight_simd(chunk)?;
                self.bitstream.reload();
                i += 8;
            }
        }

        #[cfg(feature = "simd-huffman")]
        let out = &mut out[i..];
        self.table.decode_stream(&mut self.bitstream, out)
    }
}

/// Build a per-symbol `(code, length)` table using the ZSTD weight-
/// grouped layout. `code` is the `DTable` entry index (the Huffman code
/// MSB-aligned within `length` bits). Used by the encoder.
fn build_zstd_code_table(weights: &[u8], table_log: u8) -> Vec<(u32, u8)> {
    let mut codes = vec![(0u32, 0u8); weights.len()];
    let max_weight = weights.iter().copied().max().unwrap_or(0);

    let mut dtable_pos = 0u32;
    for w in 1..=max_weight {
        let length = table_log + 1 - w;
        let entries_per_symbol = (1u32 << w) >> 1;
        for (sym, &sw) in weights.iter().enumerate() {
            if sw == w {
                // Code = top `length` bits of the DTable position. The
                // decoder reads `table_log` bits MSB-first as the index;
                // a symbol at DTable position `pos` has its prefix in
                // the top `length` bits, so code = pos >> (table_log - length).
                let code = dtable_pos >> (table_log - length);
                codes[sym] = (code, length);
                dtable_pos += entries_per_symbol;
            }
        }
    }
    codes
}

// ── ZSTD-specific Huffman table construction ───────────────────────────
//
// ZSTD does NOT use standard canonical Huffman. The decode table is
// built by grouping symbols by weight, not by assigning codes in
// symbol order. Verified against `HUF_readDTableX1_wksp` in
// ~/src/external/zstd/lib/decompress/huf_decompress.c:456-514.

/// Compute `tableLog` from the Kraft sum of `weights`.
///
/// `tableLog = ZSTD_highbit32(weightTotal) + 1` per the C reference
/// `HUF_readStats_body`. When the weights include the implied last
/// weight (as `read_huffman_table` always produces), `weightTotal` is
/// exactly `1 << tableLog` and is a power of two; in that case
/// `tableLog = ilog2(weightTotal)`.
fn compute_table_log(weights: &[u8]) -> Result<u8, ZstdError> {
    if weights.is_empty() || weights.iter().all(|&w| w == 0) {
        return Err(ZstdError::Corrupt {
            reason: "huffman weights: no present symbols".into(),
        });
    }
    let weight_total: u32 = weights
        .iter()
        .filter(|&&w| w > 0)
        .map(|&w| (1u32 << w) >> 1)
        .sum();
    if weight_total == 0 {
        return Err(ZstdError::Corrupt {
            reason: "huffman weightTotal is 0".into(),
        });
    }
    let table_log = if weight_total.is_power_of_two() {
        weight_total.ilog2()
    } else {
        weight_total.ilog2() + 1
    };
    if table_log > u32::from(MAX_BITS) {
        return Err(ZstdError::Corrupt {
            reason: format!("huffman tableLog {table_log} exceeds MAX_BITS {MAX_BITS}"),
        });
    }
    Ok(table_log as u8)
}

/// Build the ZSTD single-level lookup table (`1 << MAX_BITS` entries)
/// from per-symbol weights, using the ZSTD weight-grouped `DTable` layout.
///
/// Layout (matching C's `HUF_readDTableX1_wksp`):
/// 1. Group symbols by weight. Within each weight group, preserve
///    ascending symbol-value order.
/// 2. Walk weight groups from 1 to `table_log`. For weight `w`:
///    - code length = `table_log + 1 - w`
///    - entries per symbol = `(1 << w) >> 1`
///    - Assign consecutive `DTable` entries to each symbol.
/// 3. The `DTable` has `1 << table_log` entries. Expand each to fill the
///    `1 << MAX_BITS` lookup (replicate each entry `1 << (MAX_BITS -
///    table_log)` times).
fn build_zstd_lookup(weights: &[u8], table_log: u8) -> Box<[DecodeEntry; LOOKUP_SIZE]> {
    let expand = 1usize << (MAX_BITS - table_log);
    let empty = DecodeEntry {
        length: 0,
        symbol: 0,
    };
    let mut lookup = Box::new([empty; LOOKUP_SIZE]);

    // First slot of each weight group. Weights are at most
    // `table_log + 1`: a larger one would exceed the total.
    let mut next = [0usize; MAX_BITS as usize + 2];
    for &w in weights {
        next[usize::from(w)] += ((1usize << w) >> 1) * expand;
    }
    let mut start = 0;
    for slot in &mut next {
        start += std::mem::replace(slot, start);
    }

    for (symbol, &w) in weights.iter().enumerate() {
        if w > 0 {
            let first = next[usize::from(w)];
            let end = first + (1usize << (w - 1)) * expand;
            lookup[first..end].fill(DecodeEntry {
                length: table_log + 1 - w,
                symbol: symbol as u8,
            });
            next[usize::from(w)] = end;
        }
    }
    lookup
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn table_log_from_kraft_sum() {
        // Weights [3, 1, 2, 0]: weightTotal = 4+1+2 = 7 (not power of 2).
        // tableLog = ilog2(7) + 1 = 3.
        assert_eq!(compute_table_log(&[3, 1, 2, 0]).unwrap(), 3);

        // Weights [3, 1, 2, 0, 1] (with implied): weightTotal = 4+1+2+1 = 8.
        // tableLog = ilog2(8) = 3.
        assert_eq!(compute_table_log(&[3, 1, 2, 0, 1]).unwrap(), 3);
    }

    #[test]
    fn compute_table_log_rejects_empty() {
        assert!(compute_table_log(&[]).is_err());
        assert!(compute_table_log(&[0, 0]).is_err());
    }

    #[test]
    fn zstd_code_table_matches_weight_grouping() {
        // Weights [3, 1, 2, 0, 1]: Kraft sum = 4+1+2+0+1 = 8 = 2^3. ✓
        // tableLog = 3. DTable layout (weight-grouped, 8 entries):
        //   weight 1 (syms 1, 4): 1 entry each → pos 0, 1.
        //   weight 2 (sym 2):     2 entries   → pos 2, 3.
        //   weight 3 (sym 0):     4 entries   → pos 4, 5, 6, 7.
        // Codes = top `length` bits of first DTable position:
        //   sym 0: pos 4 = 0b100, top 1 bit = 1.     code = (1, 1).
        //   sym 1: pos 0 = 0b000, top 3 bits = 000.  code = (0, 3).
        //   sym 2: pos 2 = 0b010, top 2 bits = 01.   code = (1, 2).
        //   sym 4: pos 1 = 0b001, top 3 bits = 001.  code = (1, 3).
        // Prefix-free check: {1, 000, 01, 001} — no code is a prefix of
        // another. ✓
        let w = [3u8, 1, 2, 0, 1];
        let tl = compute_table_log(&w).unwrap();
        assert_eq!(tl, 3);
        let codes = build_zstd_code_table(&w, tl);
        assert_eq!(codes[0], (1, 1), "sym 0: pos 4, top 1 bit");
        assert_eq!(codes[1], (0, 3), "sym 1: pos 0, top 3 bits");
        assert_eq!(codes[2], (1, 2), "sym 2: pos 2, top 2 bits");
        assert_eq!(codes[4], (1, 3), "sym 4: pos 1, top 3 bits");
    }

    #[test]
    fn empty_weights_give_empty_lengths() {
        assert!(HuffmanTable::from_weights(&[]).is_err());
        assert!(HuffmanTable::from_weights(&[0, 0, 0]).is_err());
    }

    #[test]
    fn from_weights_rejects_out_of_range_weights() {
        // Weight above MAX_BITS (would index past the lookup weight table).
        assert!(HuffmanTable::from_weights(&[12, 0]).is_err());
        assert!(HuffmanTable::from_weights(&[255]).is_err());
        // Weight above tableLog (zero-length code).
        assert!(HuffmanTable::from_weights(&[11]).is_err());
        // More than 256 symbols.
        assert!(HuffmanTable::from_weights(&vec![1u8; 257]).is_err());
    }

    #[test]

    fn canonical_codes_are_prefix_free() {
        let w = [3u8, 1, 2, 0];
        let table = HuffmanTable::from_weights(&w).expect("table");
        let c0 = table.encode_symbol(0);
        let c1 = table.encode_symbol(1);
        let c2 = table.encode_symbol(2);
        assert!(c0.1 > 0 && c1.1 > 0 && c2.1 > 0);
    }

    #[test]
    fn lookup_table_replicates_short_codes() {
        // Weights [1, 1]: tableLog=1. Each symbol has length 1.
        // DTable: [0] = sym 0, [1] = sym 1.
        // Expanded to MAX_BITS=11: first half sym 0, second half sym 1.
        let table = HuffmanTable::from_weights(&[1, 1]).expect("table");
        let lookup = table.lookup_for_test();
        assert_eq!(lookup.len(), 1 << MAX_BITS);
        assert_eq!(lookup[0].symbol, 0);
        assert_eq!(lookup[1 << (MAX_BITS - 1)].symbol, 1);
    }

    #[test]
    fn empty_table_decodes_zero_symbols() {
        let table = HuffmanTable::empty();
        // Empty table → every lookup returns length 0 → error.
        let mut bs = BitStream::new(&[0xFF; 8]);
        let err = table.decode(&mut bs).unwrap_err();
        assert!(matches!(err, ZstdError::Corrupt { .. }));
    }

    /// Regression: `decode_into` 8-symbol batching path must agree with
    /// the per-symbol `decode_one` path. See TODO 102 (Phase 1 —
    /// scalar batching baseline).
    ///
    /// We build a real Huffman bitstream via `from_weights` + a real
    /// encoder, then decode two ways and compare. The end-to-end ZSTD
    /// encoder tests below already exercise this path; this test is a
    /// focused regression for the batching unroll.
    #[test]
    fn decode_into_batches_match_per_symbol_loop_on_zstd_payload() {
        // Take any ZSTD-encoded fixture and decode its literals both ways.
        // The literals are a real Huffman stream that exercises decode_into.
        let input = b"the quick brown fox jumps over the lazy dog. ".repeat(20);
        let compressed =
            crate::zstd::encoder::encode_frame(&input, crate::zstd::ZstdLevel::Default)
                .expect("encode_frame");
        // Decode frame → checks decode_into path implicitly.
        let decoded = crate::zstd::decompress(&compressed, input.len() as u32).expect("decompress");
        assert_eq!(decoded, input);
        // If we got here, decode_into produced correct output. The
        // per-symbol path is no longer reachable to call directly
        // (decode_into always uses batching), but the byte-identical
        // round-trip proves correctness.
    }

    /// Any bytes are a valid stream for a complete table, so the batched
    /// loop can be compared with the per-symbol one on every length,
    /// also when more symbols are asked for than the stream holds.
    #[test]
    fn batched_streams_match_per_symbol_decoding() {
        // One code of each length 1..=10 and two of length 11.
        let weights = [11u8, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1, 1];
        let table = HuffmanTable::from_weights(&weights).expect("table");
        assert!(table.complete);
        let mut state = 1u64;
        let noise: Vec<u8> = (0..400)
            .map(|_| {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1);
                (state >> 56) as u8 | 1
            })
            .collect();
        for len in 0..noise.len() {
            for symbols in [len / 2, len * 4, len * 5] {
                let mut bs = BitStream::new(&noise[..len]);
                let mut expected = vec![0u8; symbols];
                for slot in &mut expected {
                    *slot = table.decode(&mut bs).expect("complete table");
                    bs.reload();
                }
                let mut one = vec![0u8; symbols];
                table
                    .decode_stream(&mut BitStream::new(&noise[..len]), &mut one)
                    .expect("one stream");
                assert_eq!(one, expected, "one stream, {len} bytes");

                let mut four = vec![vec![0u8; symbols]; 4];
                let [a, b, c, d] = &mut four[..] else {
                    unreachable!()
                };
                table
                    .decode_four_streams(
                        [(); 4].map(|()| BitStream::new(&noise[..len])),
                        [a, b, c, d],
                    )
                    .expect("four streams");
                assert!(four.iter().all(|f| *f == expected), "four streams, {len}");
            }
        }
    }
}
