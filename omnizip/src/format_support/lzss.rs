//! LZSS (SZDD/KWAJ family), ported from the Ruby
//! `lib/omnizip/formats/decompressors/lzss.rb` and `lib/omnizip/formats/compressors/lzss.rb`.
//!
//! 4 KiB window filled with `0x20`; a control byte selects literals
//! (bit 1) and 12-bit offset / 4-bit length matches (bit 0) for up to
//! eight operations per control byte.

use crate::format_support::error::Result;

/// Sliding-window size.
pub const WINDOW_SIZE: usize = 4096;
const WINDOW_FILL: u8 = 0x20;
const MIN_MATCH: usize = 3;
const MAX_MATCH: usize = 18;

/// LZSS bit-order variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LzssMode {
    /// MS-DOS EXPAND.EXE (`MODE_EXPAND`).
    Expand,
    /// MS Help variant (`MODE_MSHELP`): control bytes inverted.
    MsHelp,
    /// QBasic/KWAJ variant (`MODE_QBASIC`): window starts 18 bytes earlier.
    QBasic,
}

impl LzssMode {
    const fn window_offset(self) -> usize {
        match self {
            Self::QBasic => 18,
            Self::Expand | Self::MsHelp => 16,
        }
    }

    const fn invert(self) -> u8 {
        match self {
            Self::MsHelp => 0xFF,
            Self::Expand | Self::QBasic => 0x00,
        }
    }
}

/// Decompress `input`. `limit` = `Some(n)` stops after `n` output bytes
/// when `n > 0`; `None` (or zero) reads until input exhaustion.
///
/// # Errors
///
/// Infallible today; the `Result` mirrors the crate's other decoders.
pub fn decompress(input: &[u8], mode: LzssMode, limit: Option<usize>) -> Result<Vec<u8>> {
    let mut window = vec![WINDOW_FILL; WINDOW_SIZE];
    let mut window_pos = WINDOW_SIZE - mode.window_offset();
    let invert = mode.invert();
    let limit = limit.filter(|n| *n > 0);
    let mut out = Vec::new();
    let mut pos = 0usize;

    'outer: while pos < input.len() {
        if limit.is_some_and(|l| out.len() >= l) {
            break;
        }
        let control = input[pos] ^ invert;
        pos += 1;
        for bit in 0..8u8 {
            if limit.is_some_and(|l| out.len() >= l) {
                break 'outer;
            }
            if control & (1 << bit) != 0 {
                let Some(&literal) = input.get(pos) else {
                    break 'outer;
                };
                pos += 1;
                window[window_pos] = literal;
                out.push(literal);
                window_pos = (window_pos + 1) & (WINDOW_SIZE - 1);
            } else {
                let (Some(&low), Some(&high)) = (input.get(pos), input.get(pos + 1)) else {
                    break 'outer;
                };
                pos += 2;
                let mut match_pos = usize::from(low) | (usize::from(high & 0xF0) << 4);
                let length = usize::from(high & 0x0F) + 3;
                for _ in 0..length {
                    if limit.is_some_and(|l| out.len() >= l) {
                        break 'outer;
                    }
                    let byte = window[match_pos];
                    window[window_pos] = byte;
                    out.push(byte);
                    window_pos = (window_pos + 1) & (WINDOW_SIZE - 1);
                    match_pos = (match_pos + 1) & (WINDOW_SIZE - 1);
                }
            }
        }
    }
    Ok(out)
}

enum Op {
    Literal(u8),
    Match { offset: usize, length: usize },
}

/// Compress `data` exactly as the Ruby `Compressors::LZSS` does: scan the
/// whole window in ascending offset order, taking the first longest match.
#[must_use]
pub fn compress(data: &[u8], mode: LzssMode) -> Vec<u8> {
    let mut window = vec![WINDOW_FILL; WINDOW_SIZE];
    let mut window_pos = WINDOW_SIZE - mode.window_offset();
    let invert = mode.invert();
    let mut out = Vec::new();
    let mut pos = 0usize;

    while pos < data.len() {
        let mut control = 0u8;
        let mut ops: Vec<Op> = Vec::new();
        for bit in 0..8u8 {
            if pos >= data.len() {
                break;
            }
            if let Some((offset, length)) = find_match(data, pos, &window) {
                ops.push(Op::Match { offset, length });
                for i in 0..length {
                    window[window_pos] = data[pos + i];
                    window_pos = (window_pos + 1) & (WINDOW_SIZE - 1);
                }
                pos += length;
            } else {
                control |= 1 << bit;
                let byte = data[pos];
                window[window_pos] = byte;
                window_pos = (window_pos + 1) & (WINDOW_SIZE - 1);
                ops.push(Op::Literal(byte));
                pos += 1;
            }
        }
        out.push(control ^ invert);
        for op in ops {
            match op {
                Op::Literal(byte) => out.push(byte),
                Op::Match { offset, length } => {
                    let low = (offset & 0xFF) as u8;
                    let high =
                        ((((offset >> 8) & 0x0F) as u8) << 4) | (((length - 3) & 0x0F) as u8);
                    out.push(low);
                    out.push(high);
                }
            }
        }
    }
    out
}

fn find_match(data: &[u8], pos: usize, window: &[u8]) -> Option<(usize, usize)> {
    let remaining = data.len() - pos;
    let max_length = MAX_MATCH.min(remaining);
    if max_length < MIN_MATCH {
        return None;
    }
    let mut best: Option<(usize, usize)> = None;
    for offset in 0..WINDOW_SIZE {
        let mut length = 0;
        while length < max_length
            && data[pos + length] == window[(offset + length) & (WINDOW_SIZE - 1)]
        {
            length += 1;
        }
        if length >= MIN_MATCH && best.map_or(true, |(_, best_len)| length > best_len) {
            best = Some((offset, length));
            if length == MAX_MATCH {
                break;
            }
        }
    }
    best
}
