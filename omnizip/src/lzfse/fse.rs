//! Finite State Entropy (FSE) primitives for the LZFSE format.
//!
//! LZFSE uses a tANS/FSE coder with four interleaved literal streams and
//! one L/M/D stream. The bitstreams are read backwards by the decoder
//! (the encoder writes bits LSB-first forward, and decoding runs from
//! the last byte to the first). This is a pure-Rust port of the
//! bitstream, table-construction and frequency-table routines of the
//! Apple LZFSE reference implementation (`lzfse_fse.[ch]`), matching
//! its exact state transitions and byte output.

#![forbid(unsafe_code)]

/// Number of states / symbols for each FSE stream (format constants).
pub(crate) const LITERAL_STATES: usize = 1024;
pub(crate) const LITERAL_SYMBOLS: usize = 256;
pub(crate) const L_STATES: usize = 64;
pub(crate) const L_SYMBOLS: usize = 20;
pub(crate) const M_STATES: usize = 64;
pub(crate) const M_SYMBOLS: usize = 20;
pub(crate) const D_STATES: usize = 256;
pub(crate) const D_SYMBOLS: usize = 64;

/// Extra low-order bits carried alongside each L symbol.
pub(crate) const L_EXTRA_BITS: [u8; L_SYMBOLS] =
    [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 3, 5, 8];
/// Base value for each L symbol.
pub(crate) const L_BASE_VALUE: [u32; L_SYMBOLS] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 20, 28, 60,
];

/// Extra low-order bits carried alongside each M symbol.
pub(crate) const M_EXTRA_BITS: [u8; M_SYMBOLS] =
    [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3, 5, 8, 11];
/// Base value for each M symbol.
pub(crate) const M_BASE_VALUE: [u32; M_SYMBOLS] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 24, 56, 312,
];

/// Extra low-order bits carried alongside each D symbol.
pub(crate) const D_EXTRA_BITS: [u8; D_SYMBOLS] = [
    0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 6, 6, 6, 6, 7, 7, 7, 7,
    8, 8, 8, 8, 9, 9, 9, 9, 10, 10, 10, 10, 11, 11, 11, 11, 12, 12, 12, 12, 13, 13, 13, 13, 14, 14,
    14, 14, 15, 15, 15, 15,
];
/// Base value for each D symbol.
pub(crate) const D_BASE_VALUE: [u32; D_SYMBOLS] = [
    0, 1, 2, 3, 4, 6, 8, 10, 12, 16, 20, 24, 28, 36, 44, 52, 60, 76, 92, 108, 124, 156, 188, 220,
    252, 316, 380, 444, 508, 636, 764, 892, 1020, 1276, 1532, 1788, 2044, 2556, 3068, 3580, 4092,
    5116, 6140, 7164, 8188, 10236, 12284, 14332, 16380, 20476, 24572, 28668, 32764, 40956, 49148,
    57340, 65532, 81916, 98300, 114684, 131068, 163836, 196604, 229372,
];
/// Largest D value the reference encoder emits (`LZFSE_ENCODE_MAX_D_VALUE`).
pub(crate) const D_MAX_ENCODE_VALUE: u32 = 262139;

/// Map an L value to its symbol (inverse of `L_BASE_VALUE`).
pub(crate) fn l_symbol(value: u32) -> usize {
    symbol_for(value, &L_BASE_VALUE)
}

/// Map an M value to its symbol (inverse of `M_BASE_VALUE`).
pub(crate) fn m_symbol(value: u32) -> usize {
    symbol_for(value, &M_BASE_VALUE)
}

/// Map a D value to its symbol (inverse of `D_BASE_VALUE`).
pub(crate) fn d_symbol(value: u32) -> usize {
    symbol_for(value, &D_BASE_VALUE)
}

fn symbol_for(value: u32, bases: &[u32]) -> usize {
    // Bases are strictly increasing. The highest base <= value selects
    // the symbol; the low bits of the value are stored as extra bits.
    bases.iter().rposition(|&base| base <= value).unwrap_or(0)
}

/// Low-`nbits` mask (0 <= nbits <= 64).
#[inline]
pub(crate) fn lsb_mask(nbits: i32) -> u64 {
    debug_assert!((0..=64).contains(&nbits));
    if nbits <= 0 {
        0
    } else if nbits >= 64 {
        u64::MAX
    } else {
        (1u64 << nbits) - 1
    }
}

/// Mask the lowest `nbits` bits of `x` (0 <= nbits <= 64).
#[inline]
pub(crate) fn mask_lsb(x: u64, nbits: i32) -> u64 {
    x & lsb_mask(nbits)
}

#[inline]
fn lsb_mask_u32(nbits: i32) -> u32 {
    debug_assert!((0..=32).contains(&nbits));
    if nbits <= 0 {
        0
    } else if nbits >= 32 {
        u32::MAX
    } else {
        (1u32 << nbits) - 1
    }
}

#[inline]
pub(crate) fn mask_lsb_u32(x: u32, nbits: i32) -> u32 {
    x & lsb_mask_u32(nbits)
}

#[inline]
fn load8(data: &[u8], pos: usize) -> Result<u64, String> {
    let bytes = data
        .get(pos..pos + 8)
        .ok_or_else(|| "FSE bitstream out of bounds".to_string())?;
    let mut a = [0u8; 8];
    a.copy_from_slice(bytes);
    Ok(u64::from_le_bytes(a))
}

/// Backwards FSE input bitstream (the 64-bit decoder stream of the
/// reference implementation).
pub(crate) struct FseIn<'a> {
    data: &'a [u8],
    /// Index one-past the next byte to read backwards (cursor).
    pos: usize,
    /// Lowest readable index for this stream.
    start: usize,
    accum: u64,
    accum_nbits: i32,
}

impl<'a> FseIn<'a> {
    /// Initialize the input stream so that `accum` holds between 56 and
    /// 63 bits. `nbits` is the header's bit-count field in `[-7, 0]`;
    /// `end` is the index one past the payload's last byte and `start`
    /// the lowest index the backwards reader may touch.
    pub(crate) fn init(
        data: &'a [u8],
        nbits: i32,
        end: usize,
        start: usize,
    ) -> Result<Self, String> {
        let (pos, accum) = if nbits != 0 {
            let min = start
                .checked_add(8)
                .ok_or_else(|| "FSE start overflow".to_string())?;
            if end < min {
                return Err("FSE input out of range".into());
            }
            let pos = end - 8;
            (pos, load8(data, pos)?)
        } else {
            let min = start
                .checked_add(7)
                .ok_or_else(|| "FSE start overflow".to_string())?;
            if end < min {
                return Err("FSE input out of range".into());
            }
            let pos = end - 7;
            let bytes = data
                .get(pos..pos + 7)
                .ok_or_else(|| "FSE bitstream out of bounds".to_string())?;
            let mut a = [0u8; 8];
            a[..7].copy_from_slice(bytes);
            (pos, u64::from_le_bytes(a))
        };
        let accum_nbits = if nbits != 0 { nbits + 64 } else { 56 };
        let accum = if nbits != 0 {
            accum
        } else {
            accum & 0x00ff_ffff_ffff_ffff
        };
        if !(56..64).contains(&accum_nbits) || (accum >> accum_nbits) != 0 {
            return Err("invalid FSE initial bit count".into());
        }
        Ok(Self {
            data,
            pos,
            start,
            accum,
            accum_nbits,
        })
    }

    /// Refill the accumulator to between 56 and 63 bits.
    pub(crate) fn flush(&mut self) -> Result<(), String> {
        let nbits = (63 - self.accum_nbits) & !7;
        let bytes = (nbits >> 3) as usize;
        let buf = self
            .pos
            .checked_sub(bytes)
            .ok_or_else(|| "FSE input out of range".to_string())?;
        if buf < self.start {
            return Err("FSE input out of range".into());
        }
        self.pos = buf;
        if nbits > 0 {
            let incoming = load8(self.data, buf)?;
            self.accum = (self.accum << nbits) | mask_lsb(incoming, nbits);
            self.accum_nbits += nbits;
        }
        if !(56..64).contains(&self.accum_nbits) {
            return Err("invalid FSE accumulator state".into());
        }
        Ok(())
    }

    /// Pull `n` bits from the top of the accumulator.
    pub(crate) fn pull(&mut self, n: i32) -> Result<u64, String> {
        if n < 0 || n > self.accum_nbits {
            return Err("FSE input exhausted".into());
        }
        self.accum_nbits -= n;
        let result = self.accum >> self.accum_nbits;
        self.accum &= lsb_mask(self.accum_nbits);
        Ok(result)
    }
}

// ---------------------------------------------------------------------------
// Decoder tables
// ---------------------------------------------------------------------------

/// One entry of the literal FSE decoder table.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct LiteralEntry {
    /// Number of bits to pull for the next state.
    pub(crate) k: u8,
    /// Emitted literal byte.
    pub(crate) symbol: u8,
    /// Next-state base.
    pub(crate) delta: i16,
    /// False for table slots not covered by the frequency table.
    pub(crate) valid: bool,
}

/// One entry of an L/M/D value FSE decoder table.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct ValueEntry {
    /// State bits plus extra value bits.
    pub(crate) total_bits: u8,
    /// Extra value bits.
    pub(crate) value_bits: u8,
    /// Next-state base.
    pub(crate) delta: i16,
    /// Base value added to the extra bits.
    pub(crate) vbase: i32,
    /// False for table slots not covered by the frequency table.
    pub(crate) valid: bool,
}

fn check_freq(freq: &[u16], nstates: usize) -> Result<(), String> {
    let sum: usize = freq.iter().map(|&f| usize::from(f)).sum();
    if sum > nstates {
        return Err(format!(
            "FSE frequency table sums to {sum}, exceeding {nstates} states"
        ));
    }
    Ok(())
}

/// Build the literal FSE decoder table (nstates = 1024).
pub(crate) fn build_literal_decoder(freq: &[u16]) -> Result<Vec<LiteralEntry>, String> {
    if freq.len() != LITERAL_SYMBOLS {
        return Err("literal frequency table has wrong length".into());
    }
    check_freq(freq, LITERAL_STATES)?;
    let n_clz = (LITERAL_STATES as u32).leading_zeros();
    let mut table = vec![LiteralEntry::default(); LITERAL_STATES];
    let mut sum = 0usize;
    let mut t = 0usize;
    for (sym, &f16) in freq.iter().enumerate() {
        let f = u32::from(f16);
        if f == 0 {
            continue;
        }
        sum += f as usize;
        if sum > LITERAL_STATES {
            return Err("FSE literal frequency table overflow".into());
        }
        let k = f.leading_zeros() - n_clz;
        let j0 = ((2 * LITERAL_STATES as u32) >> k) - f;
        for j in 0..f {
            let (kk, delta) = if j < j0 {
                (k, ((f + j) << k) as i32 - LITERAL_STATES as i32)
            } else {
                (k - 1, ((j - j0) << (k - 1)) as i32)
            };
            if t >= table.len() {
                return Err("FSE literal table overflow".into());
            }
            table[t] = LiteralEntry {
                k: u8::try_from(kk).map_err(|_| "FSE k overflow".to_string())?,
                symbol: u8::try_from(sym).map_err(|_| "FSE symbol overflow".to_string())?,
                delta: i16::try_from(delta).map_err(|_| "FSE delta overflow".to_string())?,
                valid: true,
            };
            t += 1;
        }
    }
    Ok(table)
}

/// Build a value FSE decoder table (used for the L, M and D streams).
pub(crate) fn build_value_decoder(
    nstates: usize,
    freq: &[u16],
    value_bits: &[u8],
    value_base: &[i32],
) -> Result<Vec<ValueEntry>, String> {
    if freq.len() != value_bits.len() || freq.len() != value_base.len() {
        return Err("FSE value table dimension mismatch".into());
    }
    if nstates == 0 || !nstates.is_power_of_two() {
        return Err("FSE state count must be a power of two".into());
    }
    check_freq(freq, nstates)?;
    let n_clz = (nstates as u32).leading_zeros();
    let mut table = vec![ValueEntry::default(); nstates];
    let mut sum = 0usize;
    let mut t = 0usize;
    for (sym, &f16) in freq.iter().enumerate() {
        let f = u32::from(f16);
        if f == 0 {
            continue;
        }
        sum += f as usize;
        if sum > nstates {
            return Err("FSE value frequency table overflow".into());
        }
        let k = f.leading_zeros() - n_clz;
        let j0 = ((2 * nstates as u32) >> k) - f;
        for j in 0..f {
            let (total_bits, delta) = if j < j0 {
                (
                    k + u32::from(value_bits[sym]),
                    ((f + j) << k) as i32 - nstates as i32,
                )
            } else {
                (
                    (k - 1) + u32::from(value_bits[sym]),
                    ((j - j0) << (k - 1)) as i32,
                )
            };
            if t >= table.len() {
                return Err("FSE value table overflow".into());
            }
            table[t] = ValueEntry {
                total_bits: u8::try_from(total_bits)
                    .map_err(|_| "FSE total bits overflow".to_string())?,
                value_bits: value_bits[sym],
                delta: i16::try_from(delta).map_err(|_| "FSE delta overflow".to_string())?,
                vbase: value_base[sym],
                valid: true,
            };
            t += 1;
        }
    }
    Ok(table)
}

/// Decode one literal symbol and advance the state.
pub(crate) fn decode_literal(
    state: &mut u16,
    table: &[LiteralEntry],
    input: &mut FseIn<'_>,
) -> Result<u8, String> {
    let entry = *table
        .get(usize::from(*state))
        .ok_or_else(|| "FSE literal state out of range".to_string())?;
    if !entry.valid {
        return Err("FSE literal state is uninitialised".into());
    }
    let bits = input.pull(i32::from(entry.k))?;
    let next = i32::from(entry.delta) + bits as i32;
    if next < 0 || next as usize >= table.len() {
        return Err("FSE literal transition out of range".into());
    }
    *state = next as u16;
    Ok(entry.symbol)
}

/// Decode one L/M/D value and advance the state.
pub(crate) fn decode_value(
    state: &mut u16,
    table: &[ValueEntry],
    input: &mut FseIn<'_>,
) -> Result<i32, String> {
    let entry = *table
        .get(usize::from(*state))
        .ok_or_else(|| "FSE value state out of range".to_string())?;
    if !entry.valid {
        return Err("FSE value state is uninitialised".into());
    }
    let bits = input.pull(i32::from(entry.total_bits))? as u32;
    let next = i32::from(entry.delta) + (bits >> entry.value_bits) as i32;
    if next < 0 || next as usize >= table.len() {
        return Err("FSE value transition out of range".into());
    }
    *state = next as u16;
    let value = entry.vbase + mask_lsb_u32(bits, i32::from(entry.value_bits)) as i32;
    Ok(value)
}

// ---------------------------------------------------------------------------
// Encoder tables and FSE output stream
// ---------------------------------------------------------------------------

/// One symbol's entry in the FSE encoder table.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct EncoderEntry {
    /// First state requiring a `k`-bit shift.
    pub(crate) s0: i16,
    /// Bits shifted for states >= `s0` (states below use `k - 1`).
    pub(crate) k: i16,
    /// Relative increment for states >= `s0`.
    pub(crate) delta0: i16,
    /// Relative increment for states < `s0`.
    pub(crate) delta1: i16,
}

/// Build the FSE encoder table from a normalized frequency table.
pub(crate) fn build_encoder_table(nstates: usize, freq: &[u16]) -> Vec<EncoderEntry> {
    let n_clz = (nstates as u32).leading_zeros() as i32;
    let mut table = vec![EncoderEntry::default(); freq.len()];
    let mut offset: i32 = 0;
    for (i, &f16) in freq.iter().enumerate() {
        let f = i32::from(f16);
        if f == 0 {
            continue;
        }
        let k = (f as u32).leading_zeros() as i32 - n_clz;
        // k == 0 only when f == nstates; delta1 is never used then
        // (s0 == 0 makes every state take the delta0 branch).
        let delta1 = if k >= 1 {
            offset - f + (nstates as i32 >> (k - 1))
        } else {
            0
        };
        table[i] = EncoderEntry {
            s0: ((f << k) - nstates as i32) as i16,
            k: k as i16,
            delta0: (offset - f + (nstates as i32 >> k)) as i16,
            delta1: delta1 as i16,
        };
        offset += f;
    }
    table
}

/// Encode one symbol and update the state.
pub(crate) fn encode_symbol(
    state: &mut u16,
    table: &[EncoderEntry],
    out: &mut FseOut,
    symbol: u8,
) -> Result<(), String> {
    let e = *table
        .get(usize::from(symbol))
        .ok_or_else(|| "FSE encode symbol out of range".to_string())?;
    let s = i32::from(*state);
    let hi = s >= i32::from(e.s0);
    let nbits = if hi {
        i32::from(e.k)
    } else {
        i32::from(e.k) - 1
    };
    let delta = if hi {
        i32::from(e.delta0)
    } else {
        i32::from(e.delta1)
    };
    if nbits < 0 {
        return Err("FSE encode negative bit count".into());
    }
    let bits = mask_lsb(s as u64, nbits);
    out.push(nbits, bits)?;
    let next = delta + (s >> nbits);
    if !(0..=u16::MAX as i32).contains(&next) {
        return Err("FSE encoder state out of range".into());
    }
    *state = next as u16;
    Ok(())
}

/// Forward FSE output bitstream (writes bits LSB-first, bytes forward).
///
/// The encoder writes eight bytes at the current cursor on every flush
/// and then advances by a whole number of bytes; later flushes overwrite
/// the surplus. The byte vector mirrors that write cursor so the emitted
/// bytes are identical to the reference implementation's.
pub(crate) struct FseOut {
    buf: Vec<u8>,
    pos: usize,
    accum: u64,
    accum_nbits: i32,
}

impl FseOut {
    pub(crate) fn new() -> Self {
        Self {
            buf: Vec::new(),
            pos: 0,
            accum: 0,
            accum_nbits: 0,
        }
    }

    fn write_at(&mut self, pos: usize, value: u64) {
        let need = pos + 8;
        if self.buf.len() < need {
            self.buf.resize(need, 0);
        }
        self.buf[pos..pos + 8].copy_from_slice(&value.to_le_bytes());
    }

    /// Push `n` bits (`bits`, already masked).
    pub(crate) fn push(&mut self, n: i32, bits: u64) -> Result<(), String> {
        if n < 0 || n > 64 || self.accum_nbits + n > 64 {
            return Err("FSE output accumulator overflow".into());
        }
        if self.accum_nbits >= 64 {
            return Err("FSE output accumulator full".into());
        }
        self.accum |= mask_lsb(bits, n) << self.accum_nbits;
        self.accum_nbits += n;
        Ok(())
    }

    /// Flush whole bytes from the accumulator.
    pub(crate) fn flush(&mut self) {
        let nbits = self.accum_nbits & !7;
        self.write_at(self.pos, self.accum);
        self.pos += (nbits >> 3) as usize;
        self.accum >>= nbits;
        self.accum_nbits -= nbits;
    }

    /// Flush the final partial byte, returning the payload and the final
    /// bit count in `[-7, 0]`.
    pub(crate) fn finish(mut self) -> (Vec<u8>, i32) {
        let nbits = (self.accum_nbits + 7) & !7;
        self.write_at(self.pos, self.accum);
        self.pos += (nbits >> 3) as usize;
        self.accum = 0;
        self.accum_nbits -= nbits;
        self.buf.truncate(self.pos);
        (self.buf, self.accum_nbits)
    }
}

// ---------------------------------------------------------------------------
// Frequency-table normalization and V2 header frequency codec
// ---------------------------------------------------------------------------

fn adjust_freqs(freq: &mut [u16], mut overrun: i32) {
    let mut shift = 3i32;
    while overrun > 0 && shift >= 0 {
        for f in freq.iter_mut() {
            if *f > 1 {
                let mut n = (i32::from(*f) - 1) >> shift;
                if n > overrun {
                    n = overrun;
                }
                *f = (i32::from(*f) - n) as u16;
                overrun -= n;
                if overrun == 0 {
                    break;
                }
            }
        }
        shift -= 1;
    }
    // Defensive cleanup: the reference loop always terminates with a
    // valid table for encoder-produced histograms. If a pathological
    // histogram ever left overrun, trim the largest frequencies so the
    // table still sums to nstates.
    while overrun > 0 {
        let (idx, &max) = freq
            .iter()
            .enumerate()
            .max_by_key(|(_, &f)| f)
            .unwrap_or((0, &0));
        if max <= 1 {
            break;
        }
        freq[idx] -= 1;
        overrun -= 1;
    }
}

/// Normalize occurrence counts to a frequency table summing to `nstates`.
/// Port of `fse_normalize_freq`.
pub(crate) fn normalize_freq(nstates: usize, occ: &[u32], freq: &mut [u16]) {
    debug_assert_eq!(occ.len(), freq.len());
    let s_count: u32 = occ.iter().copied().sum();
    let highprec_step: u32 = if s_count == 0 {
        0
    } else {
        (1u32 << 31) / s_count
    };
    let mut remaining = nstates as i32;
    let mut max_freq = 0i32;
    let mut max_freq_sym = 0usize;
    let shift = (nstates as u32).leading_zeros() as i32 - 1;
    for i in 0..occ.len() {
        let mut f = ((((u64::from(occ[i]) * u64::from(highprec_step)) >> shift) + 1) >> 1) as i32;
        if f == 0 && occ[i] != 0 {
            f = 1;
        }
        freq[i] = f as u16;
        remaining -= f;
        if f > max_freq {
            max_freq = f;
            max_freq_sym = i;
        }
    }
    if -remaining < (max_freq >> 2) {
        freq[max_freq_sym] = (i32::from(freq[max_freq_sym]) + remaining) as u16;
    } else if remaining < 0 {
        adjust_freqs(freq, -remaining);
    } else if remaining > 0 {
        // Assign leftover states to the most frequent symbol (mirrors
        // the reference's `freq[max_freq_sym] += remaining` branch,
        // which is also taken here because -remaining < max_freq/4).
        freq[max_freq_sym] = (i32::from(freq[max_freq_sym]) + remaining) as u16;
    }
}

/// Decode one frequency-table entry from the V2 header fixed code.
fn decode_freq_value(bits: u32, nbits: &mut i32) -> i32 {
    const NBITS: [i8; 32] = [
        2, 3, 2, 5, 2, 3, 2, 8, 2, 3, 2, 5, 2, 3, 2, 14, 2, 3, 2, 5, 2, 3, 2, 8, 2, 3, 2, 5, 2, 3,
        2, 14,
    ];
    const VALUE: [i8; 32] = [
        0, 2, 1, 4, 0, 3, 1, -1, 0, 2, 1, 5, 0, 3, 1, -1, 0, 2, 1, 6, 0, 3, 1, -1, 0, 2, 1, 7, 0,
        3, 1, -1,
    ];
    let b = (bits & 31) as usize;
    let n = i32::from(NBITS[b]);
    *nbits = n;
    if n == 8 {
        8 + ((bits >> 4) & 0xf) as i32
    } else if n == 14 {
        24 + ((bits >> 4) & 0x3ff) as i32
    } else {
        i32::from(VALUE[b])
    }
}

/// Decode the V2 header frequency table (360 values in L, M, D, literal
/// order) from the header's trailing bytes.
pub(crate) fn decode_freq_table(bytes: &[u8]) -> Result<Vec<u16>, String> {
    const TOTAL: usize = L_SYMBOLS + M_SYMBOLS + D_SYMBOLS + LITERAL_SYMBOLS;
    let mut out = Vec::with_capacity(TOTAL);
    let mut accum: u32 = 0;
    let mut accum_nbits: i32 = 0;
    let mut pos = 0usize;
    for _ in 0..TOTAL {
        while pos < bytes.len() && accum_nbits + 8 <= 32 {
            accum |= u32::from(bytes[pos]) << accum_nbits;
            accum_nbits += 8;
            pos += 1;
        }
        let mut nbits = 0i32;
        let value = decode_freq_value(accum, &mut nbits);
        if nbits > accum_nbits {
            return Err("truncated LZFSE frequency table".into());
        }
        // Note: the reference casts to uint16_t before storing.
        out.push(value as u16);
        accum >>= nbits;
        accum_nbits -= nbits;
    }
    if accum_nbits >= 8 || pos != bytes.len() {
        return Err("malformed LZFSE frequency table".into());
    }
    Ok(out)
}

/// Encode one frequency value using the V2 header fixed code. Returns
/// `(bits, nbits)`.
fn encode_freq_value(value: u16) -> (u32, i32) {
    let v = u32::from(value);
    match v {
        0 => (0, 2),
        1 => (2, 2),
        2 => (1, 3),
        3 => (5, 3),
        4 => (3, 5),
        5 => (11, 5),
        6 => (19, 5),
        7 => (27, 5),
        _ if v < 24 => (7 + ((v - 8) << 4), 8),
        _ => (((v - 24) << 4) + 15, 14),
    }
}

/// Encode the V2 header frequency table bytes.
pub(crate) fn encode_freq_table(freq: &[u16]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut accum: u32 = 0;
    let mut accum_nbits: i32 = 0;
    for &f in freq {
        let (bits, nbits) = encode_freq_value(f);
        accum |= bits << accum_nbits;
        accum_nbits += nbits;
        while accum_nbits >= 8 {
            out.push((accum & 0xff) as u8);
            accum >>= 8;
            accum_nbits -= 8;
        }
    }
    if accum_nbits > 0 {
        out.push((accum & 0xff) as u8);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lzfse::{L_MAX_VALUE, M_MAX_VALUE};

    #[test]
    fn symbol_inverse_tables_round_trip() {
        for v in 0..=L_MAX_VALUE {
            let s = l_symbol(v);
            let lo = L_BASE_VALUE[s];
            let hi = lo + (1u32 << L_EXTRA_BITS[s]) - 1;
            assert!(lo <= v && v <= hi, "L {v} -> sym {s}");
        }
        for v in 0..=M_MAX_VALUE {
            let s = m_symbol(v);
            let lo = M_BASE_VALUE[s];
            let hi = lo + (1u32 << M_EXTRA_BITS[s]) - 1;
            assert!(lo <= v && v <= hi, "M {v} -> sym {s}");
        }
        for v in 0..=D_MAX_ENCODE_VALUE {
            let s = d_symbol(v);
            let lo = D_BASE_VALUE[s];
            assert!(lo <= v, "D {v} -> sym {s}");
        }
    }

    #[test]
    fn normalize_sums_to_states() {
        for (nstates, nsym) in [(64usize, 20usize), (256, 64), (1024, 256)] {
            let mut occ = vec![0u32; nsym];
            for (i, slot) in occ.iter_mut().enumerate() {
                *slot = (i as u32 * 37 % 11) + 1;
            }
            let mut freq = vec![0u16; nsym];
            normalize_freq(nstates, &occ, &mut freq);
            let sum: usize = freq.iter().map(|&f| usize::from(f)).sum();
            assert_eq!(sum, nstates, "nstates={nstates} nsym={nsym}");
        }
        // Single-symbol histogram: k == 0 in the encoder table.
        let occ = [0u32; 256];
        let mut occ = occ;
        occ[65] = 1024;
        let mut freq = vec![0u16; 256];
        normalize_freq(1024, &occ, &mut freq);
        assert_eq!(freq[65], 1024);
        let enc = build_encoder_table(1024, &freq);
        assert_eq!(enc[65].k, 0);
        let mut state = 0u16;
        let mut out = FseOut::new();
        encode_symbol(&mut state, &enc, &mut out, 65).unwrap();
        let (payload, bits) = out.finish();
        assert!(payload.is_empty());
        assert_eq!(bits, 0);
    }

    #[test]
    fn frequency_table_codec_round_trips() {
        let mut freq = Vec::new();
        for i in 0..360u16 {
            freq.push((i * 37) % 1024);
        }
        let bytes = encode_freq_table(&freq);
        let back = decode_freq_table(&bytes).unwrap();
        assert_eq!(back, freq);
    }
}
