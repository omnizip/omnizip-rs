//! FSE decoding table + decoder.
//!
//! Ported from the C reference `FSE_buildDTable_internal` in
//! `lib/common/entropy_common.c` (facebook/zstd, BSD-3-Clause).
//!
//! ## Algorithm
//!
//! 1. **Spread**: symbols with positive count spread from position 0
//!    using step `(table_size >> 1) + (table_size >> 3) + 3`. Symbols
//!    with count `-1` (low-probability) are placed at `highThreshold`
//!    from the top of the table. Collision detection skips occupied
//!    cells.
//!
//! 2. **State values**: for each cell `u` in table order:
//!    - `nextState = symbolNext[symbol]++` (initialised to 1 for
//!      `-1`/`1` counts, to `count` for higher counts)
//!    - `nbBits = tableLog - highbit(nextState)`
//!    - `baseline = (nextState << nbBits) - tableSize`
//!
//! The `baseline + extra_bits` formula distributes each symbol's
//! cells across equal-sized ranges of the next-state space.

#![forbid(unsafe_code)]

use super::bitstream::BitStream;
use crate::zstd::constants::{FSE_MAX_ACCURACY_LOG, FSE_MIN_ACCURACY_LOG};
use crate::zstd::ZstdError;

/// One FSE table entry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FseState {
    pub symbol: u8,
    pub num_bits: u8,
    pub baseline: u32,
}

/// FSE decoding table built from a normalised probability distribution.
#[derive(Clone, Debug)]
pub struct Table {
    states: Vec<FseState>,
    accuracy_log: u8,
}

/// Largest FSE decode table (`1 << FSE_MAX_ACCURACY_LOG`).
pub(crate) const MAX_TABLE_ENTRIES: usize = 1 << FSE_MAX_ACCURACY_LOG;

/// Largest FSE alphabet.
const MAX_SYMBOLS: usize = 256;

/// Build the FSE decode states for `distribution` into `states`,
/// returning the table size (`1 << accuracy_log`). Performs the same
/// validation and spread as [`Table::build`] without allocating.
pub(crate) fn build_states(
    distribution: &[i16],
    accuracy_log: u8,
    states: &mut [FseState; MAX_TABLE_ENTRIES],
) -> Result<usize, ZstdError> {
    if !(FSE_MIN_ACCURACY_LOG..=FSE_MAX_ACCURACY_LOG).contains(&accuracy_log) {
        return Err(ZstdError::Corrupt {
            reason: format!(
                "FSE accuracy log {accuracy_log} outside {}..={}",
                FSE_MIN_ACCURACY_LOG, FSE_MAX_ACCURACY_LOG
            ),
        });
    }
    if distribution.len() > MAX_SYMBOLS {
        return Err(ZstdError::Corrupt {
            reason: format!("FSE alphabet has {} symbols (max 256)", distribution.len()),
        });
    }
    let table_size = 1usize << accuracy_log;
    // The distribution must fill the table exactly: positive counts
    // contribute that many cells, `-1` sentinels one cell each.
    // Without this check a malformed distribution could leave
    // holes (uninitialized symbol 0xFFFF) or make the spread loop
    // spin forever.
    let mut cells = 0usize;
    for &freq in distribution {
        let contribution = match freq {
            -1 => 1usize,
            f if f >= 0 => usize::try_from(f).map_err(|_| ZstdError::Corrupt {
                reason: format!("FSE count {f} out of range"),
            })?,
            other => {
                return Err(ZstdError::Corrupt {
                    reason: format!("FSE count {other} below -1"),
                });
            }
        };
        cells = cells.saturating_add(contribution);
        if cells > table_size {
            return Err(ZstdError::Corrupt {
                reason: format!("FSE distribution fills more than the {table_size}-entry table"),
            });
        }
    }
    if cells != table_size {
        return Err(ZstdError::Corrupt {
            reason: format!("FSE distribution fills {cells} of {table_size} table entries"),
        });
    }
    let step = (table_size >> 1) + (table_size >> 3) + 3;
    let mask = table_size - 1;

    // Phase 1a: Place low-probability (-1) symbols FIRST at the
    // top of the table. The C reference does this before spreading
    // positive-count symbols so the spread can skip the reserved area.
    let mut table_symbol = [0xFFFFu16; MAX_TABLE_ENTRIES];
    let mut high_threshold = table_size - 1;
    for (symbol, &freq) in distribution.iter().enumerate() {
        if freq == -1 {
            let symbol_u16 = u16::try_from(symbol).map_err(|_| ZstdError::Corrupt {
                reason: format!("FSE symbol {symbol} exceeds u16"),
            })?;
            table_symbol[high_threshold] = symbol_u16;
            if high_threshold == 0 {
                return Err(ZstdError::Corrupt {
                    reason: "FSE high_threshold underflow".into(),
                });
            }
            high_threshold -= 1;
        }
    }

    // Phase 1b: Spread positive-count symbols. Matches C reference
    // FSE_buildDTable_internal slow path exactly: place at position,
    // then advance by step, skipping positions above high_threshold
    // (reserved for low-probability symbols).
    let mut position = 0usize;
    for (symbol, &freq) in distribution.iter().enumerate() {
        if freq <= 0 {
            continue;
        }
        let symbol_u16 = u16::try_from(symbol).map_err(|_| ZstdError::Corrupt {
            reason: format!("FSE symbol {symbol} exceeds u16"),
        })?;
        for _ in 0..freq {
            table_symbol[position] = symbol_u16;
            position = (position + step) & mask;
            while position > high_threshold {
                position = (position + step) & mask;
            }
        }
    }

    // Phase 2: Initialize symbolNext.
    // For freq -1 or 1: start at 1. For freq >= 2: start at freq.
    let mut symbol_next = [0u32; MAX_SYMBOLS];
    for (symbol, &freq) in distribution.iter().enumerate() {
        if freq == 0 {
            continue;
        }
        symbol_next[symbol] = if freq == -1 || freq == 1 {
            1
        } else {
            u32::try_from(freq).unwrap_or(0)
        };
    }

    // Phase 3: Build decode table.
    for (slot, &symbol_u16) in states.iter_mut().zip(&table_symbol[..table_size]) {
        let symbol = u8::try_from(symbol_u16).map_err(|_| ZstdError::Corrupt {
            reason: "FSE table: symbol slot left unfilled".into(),
        })?;
        let next_state = symbol_next[usize::from(symbol)];
        symbol_next[usize::from(symbol)] += 1;

        let nb_bits = u32::from(accuracy_log)
            .checked_sub(highbit(next_state))
            .ok_or_else(|| ZstdError::Corrupt {
                reason: format!(
                    "FSE table: next_state {next_state} exceeds accuracy log {accuracy_log}"
                ),
            })?;
        let baseline = (next_state << nb_bits)
            .checked_sub(table_size as u32)
            .ok_or_else(|| ZstdError::Corrupt {
                reason: format!("FSE table: baseline underflow for state {next_state}"),
            })?;

        *slot = FseState {
            symbol,
            num_bits: nb_bits as u8,
            baseline,
        };
    }

    Ok(table_size)
}

impl Table {
    /// Build a table from a distribution. Positive entries give the
    /// cell count for each symbol. `-1` entries mark low-probability
    /// symbols that each get exactly one cell at the top of the table.
    /// `0` entries mean the symbol is absent.
    ///
    /// The total `sum(positive) + count(-1)` must equal `1 << accuracy_log`.
    ///
    /// # Errors
    ///
    /// Returns [`ZstdError::Corrupt`] if the distribution doesn't fill
    /// the table exactly.
    pub fn build(distribution: &[i16], accuracy_log: u8) -> Result<Self, ZstdError> {
        let mut states = [FseState {
            symbol: 0,
            num_bits: 0,
            baseline: 0,
        }; MAX_TABLE_ENTRIES];
        let size = build_states(distribution, accuracy_log, &mut states)?;
        Ok(Self {
            states: states[..size].to_vec(),
            accuracy_log,
        })
    }

    /// Build from one of the RFC 8878 §4.1.3 predefined distributions.
    /// Normalizes the raw distribution to sum to `1 << accuracy_log`
    /// before building the table.
    ///
    /// # Errors
    ///
    /// Returns [`ZstdError::Corrupt`] if the normalised distribution
    /// fails to fill the table exactly (delegates to [`Self::build`]).
    pub fn build_predefined(distribution: &[i16], accuracy_log: u8) -> Result<Self, ZstdError> {
        let normalized = normalize_distribution(distribution, accuracy_log);
        Self::build(&normalized, accuracy_log)
    }

    /// Construct a single-symbol RLE table.
    #[must_use]
    pub fn build_rle(symbol: u8, accuracy_log: u8) -> Self {
        let table_size = 1usize << accuracy_log;
        let state = FseState {
            symbol,
            num_bits: 0,
            baseline: 0,
        };
        Self {
            states: vec![state; table_size],
            accuracy_log,
        }
    }

    #[must_use]
    pub fn state(&self, index: usize) -> FseState {
        self.states[index]
    }

    #[must_use]
    pub fn size(&self) -> usize {
        self.states.len()
    }

    #[must_use]
    pub const fn accuracy_log(&self) -> u8 {
        self.accuracy_log
    }
}

/// `floor(log2(x))` for x > 0. Returns 0 for x == 1.
fn highbit(x: u32) -> u32 {
    if x == 0 {
        return 0;
    }
    x.ilog2()
}

/// Stateful FSE decoder.
#[derive(Debug)]
pub struct FseDecoder<'t> {
    table: &'t Table,
    state: u32,
}

impl<'t> FseDecoder<'t> {
    #[must_use]
    pub fn new(table: &'t Table) -> Self {
        Self { table, state: 0 }
    }

    pub fn init_state(&mut self, bitstream: &mut BitStream<'_>) {
        self.state = bitstream.read_bits(u32::from(self.table.accuracy_log()));
    }

    #[must_use]
    pub const fn state(&self) -> u32 {
        self.state
    }

    pub fn decode(&mut self, bitstream: &mut BitStream<'_>) -> u8 {
        let entry = self.table.state(usize::try_from(self.state).unwrap_or(0));
        if entry.num_bits > 0 {
            let extra = bitstream.read_bits(u32::from(entry.num_bits));
            self.state = entry.baseline + extra;
        } else {
            self.state = entry.baseline;
        }
        entry.symbol
    }
}

/// Normalize a raw probability distribution to sum to `1 << accuracy_log`.
///
/// Ported from the C reference `FSE_normalizeCount` (`lib/common/entropy_common.c`).
/// The algorithm:
/// 1. Compute scale = (1 << 62) / `raw_sum`.
/// 2. For each entry: scaled = (entry * scale) >> (62 - tableLog).
/// 3. Distribute the remainder (tableSize - sum(scaled)) one per entry
///    to those with the largest rounding error, breaking ties by symbol order.
///
/// Entries with value `-1` (low-probability sentinels) and `0` (absent)
/// are passed through unchanged.
fn normalize_distribution(raw: &[i16], accuracy_log: u8) -> Vec<i16> {
    let table_size = 1usize << accuracy_log;
    let sentinel_count = raw.iter().filter(|&&x| x == -1).count();
    let target = table_size - sentinel_count; // positive entries fill this many cells

    let raw_sum: u64 = raw.iter().filter(|&&x| x > 0).map(|&x| x as u64).sum();

    if raw_sum == 0 || raw_sum == target as u64 {
        return raw.to_vec();
    }

    let scale = (1u64 << 62) / raw_sum;
    let shift = 62u32 - u32::from(accuracy_log);

    // Scale each positive entry.
    let mut normalized: Vec<i16> = raw
        .iter()
        .map(|&x| {
            if x <= 0 {
                x
            } else {
                ((x as u64 * scale) >> shift) as i16
            }
        })
        .collect();

    // Compute remainder and distribute.
    let current_sum: i32 = normalized
        .iter()
        .filter(|&&x| x > 0)
        .map(|&x| x as i32)
        .sum();
    let remainder = target as i32 - current_sum;

    if remainder > 0 {
        // Sort positive entries by rounding error (descending), ties by index.
        let mut errors: Vec<(usize, u64)> = raw
            .iter()
            .enumerate()
            .filter(|(_, &x)| x > 0)
            .map(|(i, &x)| {
                let scaled = (x as u64 * scale) >> shift;
                let error = (x as u64 * scale) - (scaled << shift);
                (i, error)
            })
            .collect();
        errors.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));

        for (k, &(idx, _)) in errors.iter().enumerate() {
            if k >= remainder as usize {
                break;
            }
            normalized[idx] += 1;
        }
    } else if remainder < 0 {
        // Overfull: remove from entries with smallest error.
        let mut errors: Vec<(usize, u64)> = raw
            .iter()
            .enumerate()
            .filter(|(_, &x)| x > 0)
            .map(|(i, &x)| {
                let scaled_val = normalized[i] as u64;
                let error = (x as u64 * scale) - (scaled_val << shift);
                (i, error)
            })
            .collect();
        errors.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(&b.0)));

        for (k, &(idx, _)) in errors.iter().enumerate() {
            if k >= (-remainder) as usize {
                break;
            }
            normalized[idx] -= 1;
        }
    }

    normalized
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn highbit_zero_returns_zero() {
        assert_eq!(highbit(0), 0);
    }

    #[test]
    fn highbit_powers_of_two() {
        assert_eq!(highbit(1), 0);
        assert_eq!(highbit(2), 1);
        assert_eq!(highbit(4), 2);
        assert_eq!(highbit(8), 3);
        assert_eq!(highbit(16), 4);
        assert_eq!(highbit(32), 5);
    }

    #[test]
    fn rle_table_always_returns_same_symbol() {
        let table = Table::build_rle(7, 5);
        for i in 0..table.size() {
            assert_eq!(table.state(i).symbol, 7);
        }
    }

    #[test]
    fn build_rejects_invalid_distributions_and_logs() {
        // Does not fill the 32-entry table.
        assert!(Table::build(&[31], 5).is_err());
        // Overfills the table.
        assert!(Table::build(&[33], 5).is_err());
        // Accuracy log outside the FSE range.
        assert!(Table::build(&[16], 4).is_err());
        assert!(Table::build(&[512], 10).is_err());
        // Count below the -1 sentinel.
        assert!(Table::build(&[-2, 34], 5).is_err());
        // More than 256 symbols in the alphabet.
        assert!(Table::build(&[1; 257], 9).is_err());
    }

    #[test]
    fn build_states_matches_table_build() {
        // The allocation-free builder used by the sequence-table path
        // must produce exactly the states `Table::build` does.
        let distributions: [(&[i16], u8); 3] = [
            (&[8, 8, 8, 8], 5),
            (&[10, 10, 9, -1, -1, -1], 5),
            (
                &[
                    1, 1, 1, 1, 1, 1, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, -1, -1,
                    -1, -1, -1, 0, 0, 0,
                ],
                5,
            ),
        ];
        for (dist, log) in distributions {
            let table = Table::build(dist, log).expect("table");
            let mut states = [FseState {
                symbol: 0,
                num_bits: 0,
                baseline: 0,
            }; MAX_TABLE_ENTRIES];
            let size = build_states(dist, log, &mut states).expect("build_states");
            assert_eq!(size, table.size());
            for (i, slot) in states[..size].iter().enumerate() {
                assert_eq!(*slot, table.state(i), "state {i}");
            }
        }
    }

    #[test]
    fn build_uniform_distribution() {
        // 4 symbols, each with count 8, table_size=32.
        let dist: [i16; 4] = [8, 8, 8, 8];
        let table = Table::build(&dist, 5).expect("build");
        assert_eq!(table.size(), 32);
        let mut counts = [0u32; 4];
        for i in 0..table.size() {
            counts[table.state(i).symbol as usize] += 1;
        }
        assert_eq!(counts, [8, 8, 8, 8]);
    }

    #[test]
    fn build_with_low_probability_sentinels() {
        // 3 positive symbols (sum=29) + 3 low-probability (-1) = 32.
        let dist: [i16; 6] = [10, 10, 9, -1, -1, -1];
        let table = Table::build(&dist, 5).expect("build");
        assert_eq!(table.size(), 32);
        // Every symbol 0-5 should appear at least once.
        let mut seen = [false; 6];
        for i in 0..table.size() {
            seen[table.state(i).symbol as usize] = true;
        }
        for (idx, &present) in seen.iter().enumerate() {
            assert!(present, "symbol {idx} not found in table");
        }
    }

    #[test]
    fn build_predefined_offset_distribution_sums_correctly() {
        // The C reference offset distribution: 27 positive + 5 sentinels = 32.
        let dist: [i16; 32] = [
            1, 1, 1, 1, 1, 1, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, -1, -1, -1, -1,
            -1, 0, 0, 0,
        ];
        let positive_sum: i32 = dist.iter().filter(|&&x| x > 0).map(|&x| x as i32).sum();
        let sentinel_count = dist.iter().filter(|&&x| x == -1).count();
        assert_eq!(positive_sum + sentinel_count as i32, 32);

        let table = Table::build(&dist, 5).expect("build");
        assert_eq!(table.size(), 32);
        // Verify every cell has a valid symbol.
        for i in 0..table.size() {
            let s = table.state(i).symbol;
            assert!(s < 29, "symbol {s} at cell {i} exceeds maxSV=28");
        }
    }
}
