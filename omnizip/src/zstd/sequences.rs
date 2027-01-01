//! Sequences section decoder + LZ77 executor (RFC 8878 §3.1.1.3.2 +
//! §3.1.2.2.3).
//!
//! Verified against the C reference `ZSTD_decodeSequence` in
//! `~/src/external/zstd/lib/decompress/zstd_decompress_block.c:1235-1447`.
//! Key invariants the C source imposes:
//!
//! - **State init order**: LL, OF, ML (C lines 1527–1529).
//! - **Per-sequence decode**: look up LL/OF/ML symbols (no bits consumed),
//!   then read extra bits in order **OF, ML, LL** (C lines 1393, 1417,
//!   1427), then update FSE states in order **LL, ML, OF** (C lines
//!   1437–1440). State updates are skipped for the last sequence.
//! - **Offset resolution**: depends on `ofBits` (the table entry's
//!   `nb_add_bits`) and `ll0 = (ll_base == 0)`:
//!   - `ofBits > 1`: `offset = ofBase + read(ofBits)`; rotate normally.
//!   - `ofBits == 0`: `offset = prevOffset[ll0]`; conditional slot 1
//!     shuffle when `ll0 == 1`.
//!   - `ofBits == 1`: `offset = ofBase + ll0 + read(1)`; complex
//!     repeat-offset rotation with `prevOffset[0] - 1` special case.
//!
//! ## Section layout
//!
//! ```text
//! byte 0..2   number_of_sequences (1-3 bytes; 0 means "no sequences")
//! byte 3      symbol_compression_modes:
//!               bits 6-7 LL mode, bits 4-5 OF mode, bits 2-3 ML mode
//! …           per-mode table data (for FSE / RLE modes)
//! …           bitstream (consumed in reverse, contains the FSE-coded
//!             LL / ML / OF symbols + their extra bits)
//! ```

#![forbid(unsafe_code)]

use crate::zstd::constants::{
    DEFAULT_REPEAT_OFFSETS, MODE_FSE, MODE_PREDEFINED, MODE_REPEAT, MODE_RLE,
};
use crate::zstd::fse::BitStream;
use crate::zstd::predef_tables::{
    PredefEntry, LL_ACCURACY_LOG, LL_PREDEF, ML_ACCURACY_LOG, ML_PREDEF, OF_ACCURACY_LOG, OF_PREDEF,
};
use crate::zstd::ZstdError;

/// Code-to-base-value and code-to-extra-bits lookup tables for FSE mode.
const LL_BASE: [u32; 36] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 18, 20, 22, 24, 28, 32, 40, 48, 64,
    128, 256, 512, 1024, 2048, 4096, 8192, 16384, 32768, 65536,
];
const LL_BITS: [u8; 36] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 3, 3, 4, 6, 7, 8, 9, 10, 11,
    12, 13, 14, 15, 16,
];
const ML_BASE: [u32; 53] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27,
    28, 29, 30, 31, 32, 33, 34, 35, 37, 39, 41, 43, 47, 51, 59, 67, 83, 99, 131, 259, 515, 1027,
    2051, 4099, 8195, 16387, 32771, 65539,
];
const ML_BITS: [u8; 53] = [
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    1, 1, 1, 1, 2, 2, 3, 3, 4, 4, 5, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16,
];
// C reference (zstd_decompress_internal.h): OF_base / OF_bits.
// Codes 0-1 are the repeat-offset specials (handled in resolve_offset);
// codes >= 2 carry real distances: distance = OF_BASE[code] + extra.
const OF_BASE: [u32; 32] = [
    0, 1, 1, 5, 13, 29, 61, 125, 253, 509, 1021, 2045, 4093, 8189, 16381, 32765, 65533, 131069,
    262141, 524285, 1048573, 2097149, 4194301, 8388605, 16777213, 33554429, 67108861, 134217725,
    268435453, 536870909, 1073741821, 2147483645,
];
const OF_BITS: [u8; 32] = [
    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25,
    26, 27, 28, 29, 30, 31,
];

/// One decoded sequence. `offset` is the resolved byte distance (the
/// repeat-offset rotation has already been applied by the decoder).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Sequence {
    pub literal_length: u32,
    pub match_length: u32,
    pub offset: u32,
}

/// The decoded sequences section. `sequences[i].offset` carries the
/// resolved byte distance; the executor applies them directly.
#[derive(Debug)]
pub struct SequencesSection {
    pub sequences: Vec<Sequence>,
    pub consumed: usize,
}

/// Decode the sequences section. `previous_tables` carries the FSE
/// table state from the previous compressed block in the same frame
/// (for `MODE_REPEAT`) and is updated in place for the next block.
/// `executor` supplies the repeat-offset state and is updated in
/// place as each sequence resolves its offset.
///
/// Per RFC 8878 §3.1.1.3.2, a block with `Number_of_Sequences == 0`
/// returns before touching `previous_tables`, so a later
/// `MODE_REPEAT` still refers to the last block that had sequences.
///
/// # Errors
///
/// Returns [`ZstdError::Corrupt`] on any structural problem
///
pub fn decode_sequences_section(
    input: &[u8],
    previous_tables: &mut SeqTableState,
    executor: &mut SequenceExecutor,
) -> Result<SequencesSection, ZstdError> {
    if input.is_empty() {
        return Err(ZstdError::Corrupt {
            reason: "empty sequences section".into(),
        });
    }

    // 1. Sequence count (1-3 bytes).
    let (num_sequences, after_count) = read_sequence_count(input)?;

    if num_sequences == 0 {
        return Ok(SequencesSection {
            sequences: Vec::new(),
            consumed: input.len() - after_count.len(),
        });
    }

    // 2. Symbol-compression modes (1 byte).
    if after_count.is_empty() {
        return Err(ZstdError::Corrupt {
            reason: "truncated sequences section: missing modes byte".into(),
        });
    }
    let modes = after_count[0];
    let ll_mode = (modes >> 6) & 0x03;
    let of_mode = (modes >> 4) & 0x03;
    let ml_mode = (modes >> 2) & 0x03;
    let mut cursor = &after_count[1..];

    // 3. Per-mode table, built in place so Repeat_Mode costs nothing.
    let ll_tbl = get_table(
        ll_mode,
        &LL_PREDEF,
        LL_ACCURACY_LOG,
        &mut cursor,
        &LL_BASE,
        &LL_BITS,
        &mut previous_tables.ll,
    )?;
    let of_tbl = get_table(
        of_mode,
        &OF_PREDEF,
        OF_ACCURACY_LOG,
        &mut cursor,
        &OF_BASE,
        &OF_BITS,
        &mut previous_tables.of,
    )?;
    let ml_tbl = get_table(
        ml_mode,
        &ML_PREDEF,
        ML_ACCURACY_LOG,
        &mut cursor,
        &ML_BASE,
        &ML_BITS,
        &mut previous_tables.ml,
    )?;

    // 4. Bitstream: everything left in `cursor` is the FSE bitstream.
    let mut bs = BitStream::new(cursor);

    // 5. Init FSE states in C source order: LL, OF, ML
    //    (zstd_decompress_block.c:1527-1529). Each init reads bits
    //    and reloads the container, matching ZSTD_initFseState.
    let mut ll_state = bs.read_bits(u32::from(ll_tbl.log));
    bs.reload();
    let mut of_state = bs.read_bits(u32::from(of_tbl.log));
    bs.reload();
    let mut ml_state = bs.read_bits(u32::from(ml_tbl.log));
    bs.reload();

    // 6. Decode sequences following ZSTD_decodeSequence exactly. The
    //    repeat offsets live in a local copy so they stay in registers.
    let mut local = executor.clone();
    let mut step = |is_last: bool| {
        // (a) Symbol lookups — no bits consumed.
        let ll_e = ll_tbl.entries[ll_state as usize & SEQ_TABLE_MASK];
        let of_e = of_tbl.entries[of_state as usize & SEQ_TABLE_MASK];
        let ml_e = ml_tbl.entries[ml_state as usize & SEQ_TABLE_MASK];

        // (b) Resolve the offset using the C reference's ofBits/ll0 logic.
        //     This may read 0, 1, or `nb_add_bits` extra bits from the
        //     bitstream and updates the executor's repeat-offset slots.
        let ll0 = ll_e.base_val == 0;
        let offset = local.resolve_offset(of_e.base_val, of_e.nb_add_bits, ll0, &mut bs);

        // (c) Read ML extra bits, then LL extra bits (C: mlBits before llBits).
        let match_length = ml_e.base_val + bs.read_bits(u32::from(ml_e.nb_add_bits));
        // C's ZSTD_decodeSequence reloads the container between the ML and LL
        // extra reads when this sequence's extra bits could exhaust it:
        // `totalBits >= STREAM_ACCUMULATOR_MIN_64 - (LLFSELog + MLFSELog + OffFSELog)`
        // (57 - (9 + 9 + 8) = 31). Without the reload a large OF extra read
        // (e.g. 21 bits) runs past the 64-bit window and the LL extra bits
        // read stale data.
        let total_bits =
            u32::from(ll_e.nb_add_bits) + u32::from(ml_e.nb_add_bits) + u32::from(of_e.nb_add_bits);
        if total_bits >= 31 {
            bs.reload();
        }
        let literal_length = ll_e.base_val + bs.read_bits(u32::from(ll_e.nb_add_bits));

        // (d) State updates — order LL, ML, OF. Skipped for the last
        //     sequence (no more symbols to decode).
        if !is_last {
            ll_state = u32::from(ll_e.next_state) + bs.read_bits(u32::from(ll_e.nb_bits));
            ml_state = u32::from(ml_e.next_state) + bs.read_bits(u32::from(ml_e.nb_bits));
            of_state = u32::from(of_e.next_state) + bs.read_bits(u32::from(of_e.nb_bits));
            // Reload the bitstream container after each sequence, matching
            // C's `BIT_reloadDStream` at the end of ZSTD_decodeSequence.
            bs.reload();
        }

        Sequence {
            literal_length,
            match_length,
            offset,
        }
    };
    let mut sequences = Vec::with_capacity(num_sequences as usize);
    sequences.extend((1..num_sequences).map(|_| step(false)));
    sequences.push(step(true));
    *executor = local;

    if crate::zstd::debug_flag!("ZSTD_SEQ_STATS") {
        use std::sync::atomic::{AtomicU64, Ordering};
        static N: AtomicU64 = AtomicU64::new(0);
        static LITS: AtomicU64 = AtomicU64::new(0);
        static MBYTES: AtomicU64 = AtomicU64::new(0);
        static MAXML: AtomicU64 = AtomicU64::new(0);
        static MAXOFF: AtomicU64 = AtomicU64::new(0);
        static OFF1K: AtomicU64 = AtomicU64::new(0);
        static OFF127K: AtomicU64 = AtomicU64::new(0);
        N.fetch_add(
            u64::try_from(sequences.len()).unwrap_or(0),
            Ordering::Relaxed,
        );
        for s2 in &sequences {
            LITS.fetch_add(u64::from(s2.literal_length), Ordering::Relaxed);
            MBYTES.fetch_add(u64::from(s2.match_length), Ordering::Relaxed);
            MAXML.fetch_max(u64::from(s2.match_length), Ordering::Relaxed);
            MAXOFF.fetch_max(u64::from(s2.offset), Ordering::Relaxed);
            if s2.offset > 1024 {
                OFF1K.fetch_add(1, Ordering::Relaxed);
            }
            if s2.offset > 127 * 1024 {
                OFF127K.fetch_add(1, Ordering::Relaxed);
            }
        }
        eprintln!(
            "SEQ_STATS total: seqs={} lits={} mbytes={} max_ml={} max_off={} off>1K={} off>127K={}",
            N.load(Ordering::Relaxed),
            LITS.load(Ordering::Relaxed),
            MBYTES.load(Ordering::Relaxed),
            MAXML.load(Ordering::Relaxed),
            MAXOFF.load(Ordering::Relaxed),
            OFF1K.load(Ordering::Relaxed),
            OFF127K.load(Ordering::Relaxed)
        );
    }

    Ok(SequencesSection {
        sequences,
        consumed: input.len(),
    })
}

/// Slots in a sequence decode table: the largest accuracy log is 9, so
/// every table fits and a masked state needs no bounds check.
const SEQ_TABLE_SIZE: usize = 1 << crate::zstd::constants::FSE_MAX_ACCURACY_LOG;
const SEQ_TABLE_MASK: usize = SEQ_TABLE_SIZE - 1;

/// Sequence decode table. Predefined and custom FSE tables fill the
/// first `1 << log` slots; an RLE table is one entry with `log == 0`.
#[derive(Clone, Debug)]
struct SeqTable {
    entries: [PredefEntry; SEQ_TABLE_SIZE],
    log: u8,
}

const EMPTY_ENTRY: PredefEntry = PredefEntry {
    next_state: 0,
    nb_add_bits: 0,
    nb_bits: 0,
    base_val: 0,
};

/// Per-frame sequence-table state for `Repeat_Mode` (RFC 8878
/// §3.1.1.3.2): the last table each symbol type used in a compressed
/// block with sequences. `Predefined` and `RLE` tables count too —
/// repeating them reproduces the same outcome. Reset at frame start;
/// no dictionary support, so a first-block `Repeat_Mode` is corrupt.
#[derive(Debug, Clone, Default)]
pub struct SeqTableState {
    ll: Option<Box<SeqTable>>,
    of: Option<Box<SeqTable>>,
    ml: Option<Box<SeqTable>>,
}

/// Build a table for the given mode, recording it in `previous` for
/// a later `MODE_REPEAT`.
#[allow(clippy::too_many_arguments)]
fn get_table<'t>(
    mode: u8,
    predef: &[PredefEntry],
    accuracy_log: u8,
    cursor: &mut &[u8],
    base_table: &[u32],
    bits_table: &[u8],
    previous: &'t mut Option<Box<SeqTable>>,
) -> Result<&'t SeqTable, ZstdError> {
    if mode == MODE_REPEAT {
        return previous.as_deref().ok_or_else(|| ZstdError::Corrupt {
            reason: "repeat mode without a previous sequence table".into(),
        });
    }
    let table = previous.get_or_insert_with(|| {
        Box::new(SeqTable {
            entries: [EMPTY_ENTRY; SEQ_TABLE_SIZE],
            log: 0,
        })
    });
    match mode {
        MODE_PREDEFINED => {
            table.entries[..predef.len()].copy_from_slice(predef);
            table.log = accuracy_log;
        }
        MODE_RLE => {
            if cursor.is_empty() {
                return Err(ZstdError::Corrupt {
                    reason: "RLE mode: missing symbol byte".into(),
                });
            }
            let symbol = cursor[0];
            *cursor = &cursor[1..];
            // The symbol selects a code from the caller's table
            // (literals/offsets/match-lengths have different
            // alphabets); a mutated stream can carry any byte.
            if symbol as usize >= base_table.len() || symbol as usize >= bits_table.len() {
                return Err(ZstdError::Corrupt {
                    reason: format!("RLE mode: symbol {symbol} out of range"),
                });
            }
            table.entries[0] = PredefEntry {
                next_state: 0,
                nb_add_bits: bits_table[symbol as usize],
                nb_bits: 0,
                base_val: base_table[symbol as usize],
            };
            table.log = 0;
        }
        MODE_FSE => {
            // Read the custom FSE table header into stack storage and
            // fill the sequence entries directly — no intermediate
            // heap-allocated `fse::Table` (each compressed block builds
            // up to three of these).
            let mut counts = [0i16; 256];
            let header = crate::zstd::fse::read_ncount(cursor, &mut counts)?;
            let mut states = [crate::zstd::fse::FseState {
                symbol: 0,
                num_bits: 0,
                baseline: 0,
            }; crate::zstd::fse::MAX_TABLE_ENTRIES];
            let size = crate::zstd::fse::build_states(
                &counts[..header.len],
                header.table_log,
                &mut states,
            )?;
            if crate::zstd::debug_flag!("ZSTD_FSE_DUMP") {
                let mut sym_cells = vec![0u32; 256];
                for i in 0..size {
                    sym_cells[usize::from(states[i].symbol)] += 1;
                }
                let nz: Vec<u32> = sym_cells.iter().filter(|&&c| c > 0).copied().collect();
                eprintln!(
                    "FSETBL log={} size={} hdr_bytes={} nonzero={:?}",
                    header.table_log,
                    size,
                    header.consumed,
                    &nz[..nz.len().min(40)]
                );
            }
            *cursor = &cursor[header.consumed..];

            // Convert the generic FSE states into ZSTD sequence symbol
            // entries. For each state, the FSE `symbol` maps to a code
            // whose base/bits come from the code tables.
            for (slot, fs) in table.entries.iter_mut().take(size).zip(&states) {
                let sym = usize::from(fs.symbol);
                let base_val = if sym < base_table.len() {
                    base_table[sym]
                } else {
                    0
                };
                let nb_add_bits = if sym < bits_table.len() {
                    bits_table[sym]
                } else {
                    0
                };
                *slot = PredefEntry {
                    next_state: fs.baseline as u16,
                    nb_add_bits,
                    nb_bits: fs.num_bits,
                    base_val,
                };
            }
            table.log = header.table_log;
        }
        _ => {
            return Err(ZstdError::Corrupt {
                reason: format!("invalid sequence table mode: {mode}"),
            });
        }
    }
    Ok(table)
}

/// Decode the sequence count (1-3 bytes per RFC §3.1.1.3.2.1).
///
/// Matches the C reference (`zstd_decompress_block.c)`:
/// - `b0 < 0x80` → 1-byte: `nbSeq = b0`
/// - `b0 == 0xFF` → 3-byte: `nbSeq = LE16(b1, b2) + LONGNBSEQ (0x7F00)`
/// - otherwise → 2-byte: `nbSeq = ((b0 - 0x80) << 8) + b1`
fn read_sequence_count(input: &[u8]) -> Result<(u32, &[u8]), ZstdError> {
    if input.is_empty() {
        return Err(ZstdError::Corrupt {
            reason: "empty sequences section".into(),
        });
    }
    let b0 = u32::from(input[0]);
    if b0 < 0x80 {
        return Ok((b0, &input[1..]));
    }
    if b0 == 0xFF {
        if input.len() < 3 {
            return Err(ZstdError::Corrupt {
                reason: "truncated 3-byte sequence count".into(),
            });
        }
        let n = u32::from(u16::from_le_bytes([input[1], input[2]])) + 0x7F00;
        return Ok((n, &input[3..]));
    }
    if input.len() < 2 {
        return Err(ZstdError::Corrupt {
            reason: "truncated 2-byte sequence count".into(),
        });
    }
    let b1 = u32::from(input[1]);
    Ok((((b0 - 0x80) << 8) + b1, &input[2..]))
}

// ── Sequence executor (RFC 8878 §3.1.2.2.3) ─────────────────────────────

/// Stateful LZ77 sequence executor. Tracks the three repeat-offset
/// slots across the entire frame (reset on each new frame).
#[derive(Debug, Clone)]
pub struct SequenceExecutor {
    /// Repeat-offset slots, indexed as `prevOffset[0..=2]` in the C
    /// reference. Defaults to `[1, 4, 8]` at frame start.
    pub repeat_offsets: [u32; 3],
}

impl Default for SequenceExecutor {
    fn default() -> Self {
        Self::new()
    }
}

impl SequenceExecutor {
    /// Construct an executor with the ZSTD default repeat offsets
    /// `[1, 4, 8]`.
    #[must_use]
    pub fn new() -> Self {
        Self {
            repeat_offsets: DEFAULT_REPEAT_OFFSETS,
        }
    }

    /// Reset to the default repeat offsets. Called at frame start.
    pub fn reset(&mut self) {
        self.repeat_offsets = DEFAULT_REPEAT_OFFSETS;
    }

    /// Resolve an offset using the C reference's `ofBits`/`ll0` logic.
    /// Updates `self.repeat_offsets` in place.
    ///
    /// - `of_base`: the FSE table entry's `base_val`.
    /// - `of_bits`: the FSE table entry's `nb_add_bits`.
    /// - `ll_base_is_zero`: `true` iff the LL base value is 0 (i.e. the
    ///   sequence emits no literals before the match).
    /// - `bs`: the FSE bitstream, used when `of_bits > 0`.
    #[allow(clippy::similar_names)]
    #[inline(always)]
    pub fn resolve_offset(
        &mut self,
        of_base: u32,
        of_bits: u8,
        ll_base_is_zero: bool,
        bs: &mut BitStream<'_>,
    ) -> u32 {
        let ll0 = u32::from(ll_base_is_zero);
        let prev = &mut self.repeat_offsets;

        if of_bits > 1 {
            // C: offset = ofBase + read(ofBits); rotate normally.
            let offset = of_base + bs.read_bits(u32::from(of_bits));
            prev[2] = prev[1];
            prev[1] = prev[0];
            prev[0] = offset;
            offset
        } else if of_bits == 0 {
            // C: offset = prevOffset[ll0]; conditional slot-1 shuffle.
            let offset = prev[ll0 as usize];
            if ll0 == 1 {
                prev[1] = prev[0];
                prev[0] = offset;
            }
            offset
        } else {
            // of_bits == 1: offset = ofBase + ll0 + read(1).
            let mut offset = of_base + ll0 + bs.read_bits(1);
            let mut temp = match offset {
                1 => prev[1],
                3 => prev[0].saturating_sub(1),
                _ if offset >= 2 => prev[2],
                _ => prev[0],
            };
            if temp == 0 {
                // C: `temp -= !temp` forces 0 → underflow → caught by executor.
                temp = u32::MAX;
            }
            if offset != 1 {
                prev[2] = prev[1];
            }
            prev[1] = prev[0];
            prev[0] = temp;
            offset = temp;
            offset
        }
    }

    /// Execute `sequences` against the literal buffer, appending the
    /// decoded output to `output`. Returns the number of bytes appended.
    ///
    /// Each `Sequence.offset` is already the resolved byte distance
    /// (the decoder applied repeat-offset rotation during decode).
    ///
    /// # Errors
    ///
    /// Returns [`ZstdError::Corrupt`] if a match references an offset
    /// larger than the current output (the stream is corrupt).
    pub fn execute(
        &mut self,
        literals: &[u8],
        sequences: &[Sequence],
        output: &mut Vec<u8>,
    ) -> Result<usize, ZstdError> {
        self.execute_limited(literals, sequences, output, usize::MAX)
    }

    /// [`execute`](Self::execute) with a cap on the bytes this block may
    /// append. Fails before copying a match that would push the block
    /// past `max_new_bytes` (RFC 8878 Block_Maximum_Size).
    pub fn execute_limited(
        &mut self,
        literals: &[u8],
        sequences: &[Sequence],
        output: &mut Vec<u8>,
        max_new_bytes: usize,
    ) -> Result<usize, ZstdError> {
        // The block's size is known before any copy: every literal once,
        // plus every match. Work in a slice of exactly that size plus
        // slack for fixed-size copies.
        let start_len = output.len();
        let match_bytes: u64 = sequences.iter().map(|s| u64::from(s.match_length)).sum();
        let new_bytes = usize::try_from(match_bytes)
            .ok()
            .and_then(|m| m.checked_add(literals.len()))
            .filter(|&n| n <= max_new_bytes);
        if let Some(new_bytes) = new_bytes {
            if let Some(end) = start_len.checked_add(new_bytes) {
                if let Some(padded) = end.checked_add(COPY_SLACK) {
                    output.resize(padded, 0);
                    if copy_sequences(literals, sequences, output, start_len).is_some() {
                        output.truncate(end);
                        return Ok(new_bytes);
                    }
                    output.truncate(start_len);
                }
            }
        }
        append_sequences(literals, sequences, output, max_new_bytes)
    }
}

/// The plain form of [`SequenceExecutor::execute_limited`], for a block
/// that is corrupt or too long: it finds the error, and leaves in
/// `output` what came before it.
#[cold]
fn append_sequences(
    mut literals: &[u8],
    sequences: &[Sequence],
    output: &mut Vec<u8>,
    max_new_bytes: usize,
) -> Result<usize, ZstdError> {
    let start_len = output.len();
    let too_long = || ZstdError::Corrupt {
        reason: format!("block output exceeds Block_Maximum_Size ({max_new_bytes})"),
    };
    for seq in sequences {
        let (run, rest) = literals.split_at(literals.len().min(seq.literal_length as usize));
        output.extend_from_slice(run);
        literals = rest;
        let room = max_new_bytes
            .checked_sub(output.len() - start_len)
            .ok_or_else(too_long)?;

        let distance = seq.offset;
        if distance == 0 || distance == u32::MAX {
            return Err(ZstdError::Corrupt {
                reason: format!("invalid match distance {distance}"),
            });
        }
        let from =
            output
                .len()
                .checked_sub(distance as usize)
                .ok_or_else(|| ZstdError::Corrupt {
                    reason: format!(
                        "match distance {distance} exceeds output length {}",
                        output.len()
                    ),
                })?;
        if seq.match_length as usize > room {
            return Err(too_long());
        }
        for i in from..from + seq.match_length as usize {
            output.push(output[i]);
        }
    }
    output.extend_from_slice(literals);
    let new_bytes = output.len() - start_len;
    if new_bytes > max_new_bytes {
        return Err(too_long());
    }
    Ok(new_bytes)
}

/// Bytes past a block's end that the fixed-size copies may touch; they
/// are cut off again when the block is done.
pub(crate) const COPY_SLACK: usize = 32;

/// Copy 16 bytes within `buf`.
#[inline(always)]
fn copy16(buf: &mut [u8], from: usize, to: usize) {
    let chunk: [u8; 16] = buf[from..from + 16].try_into().expect("16-byte slice");
    buf[to..to + 16].copy_from_slice(&chunk);
}

/// The copy loop of [`SequenceExecutor::execute_limited`]. `buf` ends
/// [`COPY_SLACK`] bytes after the block's last byte, so a 16-byte copy
/// that starts inside the block stays in bounds. `None` on a match that
/// starts before the output.
fn copy_sequences(
    literals: &[u8],
    sequences: &[Sequence],
    buf: &mut [u8],
    start: usize,
) -> Option<()> {
    let dump = crate::zstd::debug_flag!("ZSTD_SEQ_DUMP");
    let mut at = start;
    let mut lit_pos = 0usize;
    for seq in sequences {
        if dump {
            eprintln!(
                "S {at} {} {} {}",
                seq.literal_length, seq.match_length, seq.offset
            );
        }
        // 1. Literals. Short runs are one fixed 16-byte copy.
        let ll = seq.literal_length as usize;
        if ll <= 16 && lit_pos + 16 <= literals.len() {
            buf[at..at + 16].copy_from_slice(&literals[lit_pos..lit_pos + 16]);
            at += ll;
            lit_pos += ll;
        } else {
            let take = ll.min(literals.len() - lit_pos);
            buf[at..at + take].copy_from_slice(&literals[lit_pos..lit_pos + take]);
            at += take;
            lit_pos += take;
        }

        // 2. Validate the resolved offset against the output so far.
        let distance = seq.offset as usize;
        if distance == 0 || distance > at {
            return None;
        }

        // 3. Match. A source at least 16 bytes back never overlaps its
        //    own 16-byte copy.
        let ml = seq.match_length as usize;
        let from = at - distance;
        if distance >= 16 && ml <= 64 {
            copy16(buf, from, at);
            let mut done = 16;
            while done < ml {
                // `done < ml` keeps the start inside the block.
                copy16(buf, from + done, at + done);
                done += 16;
            }
        } else if distance >= ml {
            buf.copy_within(from..from + ml, at);
        } else {
            // Overlapping: copy the period once, then double the run.
            // Every source lies entirely before its destination.
            let mut done = distance;
            buf.copy_within(from..at, at);
            while done < ml {
                let take = done.min(ml - done);
                buf.copy_within(at..at + take, at + done);
                done += take;
            }
        }
        at += ml;
    }

    // 4. Remaining literals (the last sequence has no match).
    let rest = &literals[lit_pos..];
    buf[at..at + rest.len()].copy_from_slice(rest);
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_sequence_count_one_byte() {
        let (n, rest) = read_sequence_count(&[0x05]).unwrap();
        assert_eq!(n, 5);
        assert!(rest.is_empty());
    }

    #[test]
    fn read_sequence_count_two_byte() {
        // 0x80 0x01 → ((0x80 - 0x80) << 8) + 1 = 0 + 1 = 1
        let (n, _) = read_sequence_count(&[0x80, 0x01]).unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn read_sequence_count_zero_two_byte() {
        // 0x80 0x00 → ((0x80 - 0x80) << 8) + 0 = 0 (the zeroSeq_2B case)
        let (n, _) = read_sequence_count(&[0x80, 0x00]).unwrap();
        assert_eq!(n, 0);
    }

    #[test]
    fn read_sequence_count_three_byte() {
        // 0xFF 0x00 0x80 → LE16(0x00, 0x80) + 0x7F00 = 0x8000 + 0x7F00 = 0xFF00 = 65280
        let (n, _) = read_sequence_count(&[0xFF, 0x00, 0x80]).unwrap();
        assert_eq!(n, 0x8000 + 0x7F00);
    }

    #[test]
    fn empty_section_errors() {
        let mut e = SequenceExecutor::new();
        assert!(decode_sequences_section(&[], &mut SeqTableState::default(), &mut e).is_err());
    }

    #[test]
    fn zero_sequences_returns_empty() {
        let mut e = SequenceExecutor::new();
        let s = decode_sequences_section(&[0x00], &mut SeqTableState::default(), &mut e)
            .expect("decode");
        assert!(s.sequences.is_empty());
    }

    #[test]
    fn executor_default_repeat_offsets() {
        let e = SequenceExecutor::new();
        assert_eq!(e.repeat_offsets, [1, 4, 8]);
    }

    #[test]
    fn executor_copies_literals_only_when_no_sequences() {
        let mut e = SequenceExecutor::new();
        let mut out = Vec::new();
        let n = e.execute(b"abcde", &[], &mut out).unwrap();
        assert_eq!(n, 5);
        assert_eq!(out, b"abcde");
    }

    #[test]
    fn resolve_offset_ofbits_zero_uses_prev_offset_zero() {
        // Default repeat offsets [1, 4, 8]. With ll_base_is_zero=false
        // (ll0=0), of_bits=0 → offset = prev[0] = 1.
        let mut e = SequenceExecutor::new();
        let mut bs = BitStream::new(&[]);
        let off = e.resolve_offset(0, 0, false, &mut bs);
        assert_eq!(off, 1);
        // No rotation when ll0=0.
        assert_eq!(e.repeat_offsets, [1, 4, 8]);
    }

    #[test]
    fn resolve_offset_ofbits_zero_ll0_swaps_slot_0_and_1() {
        // With ll_base_is_zero=true (ll0=1), of_bits=0 → offset = prev[1];
        // then prev[1] = prev[0]; prev[0] = offset.
        let mut e = SequenceExecutor::new();
        let mut bs = BitStream::new(&[]);
        let off = e.resolve_offset(0, 0, true, &mut bs);
        assert_eq!(off, 4); // prev[1]
        assert_eq!(e.repeat_offsets, [4, 1, 8]); // slot 0 ← 4, slot 1 ← old slot 0
    }

    #[test]
    fn resolve_offset_ofbits_two_reads_two_bits_and_rotates() {
        // of_bits=2, of_base=5. Bitstream value 0b11 → offset = 5+3 = 8.
        // After: prev = [8, 1, 4] (rotation pushes slot 0→1, slot 1→2).
        let mut e = SequenceExecutor::new();
        // Two-byte input with high bits set; we'll read 2 bits.
        let mut bs = BitStream::new(&[0xFF, 0xFF]);
        let off = e.resolve_offset(5, 2, false, &mut bs);
        assert_eq!(off, 8);
        assert_eq!(e.repeat_offsets, [8, 1, 4]);
    }

    #[test]
    fn executor_rejects_zero_distance() {
        let mut e = SequenceExecutor::new();
        let mut out: Vec<u8> = Vec::new();
        let seq = Sequence {
            literal_length: 0,
            match_length: 1,
            offset: 0,
        };
        let err = e
            .execute(&[], std::slice::from_ref(&seq), &mut out)
            .unwrap_err();
        assert!(matches!(err, ZstdError::Corrupt { .. }));
    }

    #[test]
    fn of_predef_has_one_zero_addbits_and_one_one_addbits_entry() {
        // C reference: ofBits==0 (pure repeat) appears once, ofBits==1
        // (1-bit special) appears once; all other entries have ofBits>1.
        let zeros = OF_PREDEF.iter().filter(|e| e.nb_add_bits == 0).count();
        let ones = OF_PREDEF.iter().filter(|e| e.nb_add_bits == 1).count();
        assert_eq!(zeros, 1, "exactly one ofBits=0 entry");
        assert_eq!(ones, 1, "exactly one ofBits=1 entry");
    }

    #[test]
    fn ll_predef_entry_0_has_base_val_0() {
        assert_eq!(crate::zstd::predef_tables::LL_PREDEF[0].base_val, 0);
    }

    #[test]
    fn ml_predef_entry_0_has_base_val_3() {
        // ML base starts at 3 (MATCH_LEN_MIN).
        assert_eq!(crate::zstd::predef_tables::ML_PREDEF[0].base_val, 3);
    }

    /// Regression for the missing mid-sequence bitstream reload
    /// (omnizip-rs#778). C's `ZSTD_decodeSequence` reloads the container
    /// between the ML and LL extra-bit reads when the sequence's extra
    /// bits could exhaust the 64-bit window:
    /// `totalBits >= STREAM_ACCUMULATOR_MIN_64 - (LLFSELog + MLFSELog + OffFSELog)`
    /// (`57 - 26 = 31`). Without it a sequence carrying a 21-bit offset
    /// extra plus a 15-bit literal extra runs past the window, the state
    /// update reads zeros, and the next sequence decodes a wrong OF symbol.
    #[test]
    fn large_extra_bits_sequence_round_trips() {
        use crate::zstd::encoder::match_finder::RawSequence;
        use crate::zstd::encoder::sequences::encode_section;

        struct Rng(u64);
        impl Rng {
            fn next(&mut self) -> u64 {
                self.0 ^= self.0 << 13;
                self.0 ^= self.0 >> 7;
                self.0 ^= self.0 << 17;
                self.0
            }
        }
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let n = 1400usize;
        let mut seqs = Vec::with_capacity(n);
        for _ in 0..n {
            let r = rng.next();
            seqs.push(RawSequence {
                literal_length: (r % 100) as u32,
                match_length: 4 + ((r >> 8) % 50) as u32,
                offset: 1 + ((r >> 16) % 2000) as u32,
            });
        }
        for k in 0..6 {
            let idx = ((rng.next() as usize) % (n - 1)).max(1);
            seqs[idx] = match k % 3 {
                0 => RawSequence {
                    literal_length: 40000 + (rng.next() % 20000) as u32,
                    match_length: 100 + (rng.next() % 500) as u32,
                    offset: 500000 + (rng.next() % 1500000) as u32,
                },
                1 => RawSequence {
                    literal_length: 10,
                    match_length: 500 + (rng.next() % 2000) as u32,
                    offset: 2500000 + (rng.next() % 1500000) as u32,
                },
                _ => RawSequence {
                    literal_length: 30000 + (rng.next() % 30000) as u32,
                    match_length: 10,
                    offset: 100000 + (rng.next() % 500000) as u32,
                },
            };
        }

        let mut out = Vec::new();
        let mut tables = None;
        let initial = [1u32, 4, 8];
        encode_section(&mut out, &seqs, initial, &mut tables).expect("encode");
        // 1400 sequences use the 2-byte count, so the modes byte follows.
        let modes = out[2];
        let modes_used = [(modes >> 6) & 3, (modes >> 4) & 3, (modes >> 2) & 3];
        assert!(
            modes_used.contains(&crate::zstd::constants::MODE_FSE),
            "expected a custom FSE table in modes {modes:#04x}"
        );
        let mut state = SeqTableState::default();
        let mut ex = SequenceExecutor::new();
        ex.repeat_offsets = initial;
        let sec = decode_sequences_section(&out, &mut state, &mut ex).expect("decode");
        assert_eq!(sec.sequences.len(), seqs.len());
        for (i, (dec, enc)) in sec.sequences.iter().zip(seqs.iter()).enumerate() {
            assert_eq!(
                (dec.literal_length, dec.match_length, dec.offset),
                (enc.literal_length, enc.match_length, enc.offset),
                "sequence {i}"
            );
        }
    }
}
