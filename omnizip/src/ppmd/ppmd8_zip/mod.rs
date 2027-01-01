//! PPMd8 (PPMdI rev. 1) wire-compatible coder for ZIP method 98.
//!
//! The implementation is a Rust port of 7-Zip's public-domain Ppmd8 codec
//! (`C/Ppmd8.c`, `Ppmd8Dec.c`, `Ppmd8Enc.c` — itself based on PPMd var. I
//! by Dmitry Shkarin and Subbotin's carryless range coder). The port is
//! adapted from the `ppmd-rust` crate (CC0-1.0 OR MIT-0), trimmed to the
//! PPMd8 variant and wired to the workspace's error type.
//!
//! ZIP method 98 stores a 2-byte parameter word immediately before the
//! compressed stream (APPNOTE 5.10):
//!
//! ```text
//! wPPMd = (Model order - 1) + ((Sub-allocator size - 1) << 4)
//!         + (Model restoration method << 12)
//! ```
//!
//! The distance from this module's [`crate::ppmd::ppmd8`] is deliberate:
//! `ppmd8` is omnizip's own PPMd8 container codec (`PPD8\0` magic), while
//! this module matches the byte layout 7-Zip and ZIP method 98 use (4-byte
//! carryless range decoder init, 12-byte context units, end marker).
#![forbid(unsafe_code)]

mod memory;
mod ppmd;

use memory::{CtxRef, Memory, StateRef, Successor, UnitRef, STATE_SIZE, UNIT_SIZE};

/// Minimal order accepted by PPMd8.
pub(crate) const MIN_ORDER: u32 = 2;
/// Maximal order accepted by PPMd8.
pub(crate) const MAX_ORDER: u32 = 16;
/// Minimal arena size accepted by PPMd8 (7-Zip's ZIP codec uses MiB units).
pub(crate) const MIN_MEM_SIZE: u32 = 2064;
/// Maximal arena size accepted by PPMd8.
pub(crate) const MAX_MEM_SIZE: u32 = u32::MAX;

const SYM_END: i32 = -1;
const SYM_ERROR: i32 = -2;

const PPMD_INT_BITS: u32 = 7;
const PPMD_PERIOD_BITS: u32 = 7;
const PPMD_BIN_SCALE: u32 = 1 << (PPMD_INT_BITS + PPMD_PERIOD_BITS);

const fn ppmd_get_mean_spec(summ: u32, shift: u32, round: u32) -> u32 {
    (summ + (1 << (shift - round))) >> shift
}

const fn ppmd_get_mean(summ: u32) -> u32 {
    ppmd_get_mean_spec(summ, PPMD_PERIOD_BITS, 2)
}

const fn ppmd_update_prob_1(prob: u32) -> u32 {
    prob - ppmd_get_mean(prob)
}

const PPMD_N1: u32 = 4;
const PPMD_N2: u32 = 4;
const PPMD_N3: u32 = 4;
const PPMD_N4: u32 = (128 + 3 - PPMD_N1 - 2 * PPMD_N2 - 3 * PPMD_N3) / 4;
const PPMD_NUM_INDEXES: u32 = PPMD_N1 + PPMD_N2 + PPMD_N3 + PPMD_N4;

enum SeeSource {
    Dummy,
    Table(usize, usize),
}

#[derive(Copy, Clone, Default)]
#[repr(C, packed)]
struct See {
    summ: u16,
    shift: u8,
    count: u8,
}

impl See {
    fn update(&mut self) {
        if (self.shift as i32) < 7 && {
            self.count = self.count.wrapping_sub(1);
            self.count as i32 == 0
        } {
            self.summ = ((self.summ as i32) << 1) as u16;
            let fresh = self.shift;
            self.shift = self.shift.wrapping_add(1);
            self.count = (3 << fresh as i32) as u8;
        }
    }
}

/// The restore method selected by the parameter word's top nibble.
#[derive(Debug, Copy, Clone, Ord, PartialOrd, Eq, PartialEq, Hash)]
pub(crate) enum RestoreMethod {
    Restart = 0,
    CutOff = 1,
    Unsupported = 2,
}

impl From<u8> for RestoreMethod {
    fn from(value: u8) -> Self {
        match value {
            0 => Self::Restart,
            1 => Self::CutOff,
            _ => Self::Unsupported,
        }
    }
}

impl From<u32> for RestoreMethod {
    fn from(value: u32) -> Self {
        match value {
            0 => Self::Restart,
            1 => Self::CutOff,
            _ => Self::Unsupported,
        }
    }
}

/// Errors from the PPMd8 wire coder.
#[derive(Debug)]
pub(crate) enum Error {
    /// The range decoder header was invalid (all-ones code).
    RangeDecoderInitialization,
    /// Invalid order, memory size, or restore method.
    InvalidParameter,
    /// Underlying reader/writer failure (including truncated input).
    IoError(std::io::Error),
    /// The arena allocation failed.
    MemoryAllocation,
    /// The compressed stream ended with an error symbol or end marker
    /// before the declared output length was produced.
    Decode,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RangeDecoderInitialization => {
                write!(f, "could not initialize the PPMd8 range decoder")
            }
            Self::InvalidParameter => write!(f, "invalid PPMd8 parameter"),
            Self::IoError(err) => write!(f, "PPMd8 stream ended early: {err}"),
            Self::MemoryAllocation => write!(f, "PPMd8 memory allocation failed"),
            Self::Decode => write!(f, "corrupt PPMd8 stream"),
        }
    }
}

impl std::error::Error for Error {}

fn validate(order: u32, mem_size: u32, restore: RestoreMethod) -> Result<(), Error> {
    if !(MIN_ORDER..=MAX_ORDER).contains(&order)
        || !(MIN_MEM_SIZE..=MAX_MEM_SIZE).contains(&mem_size)
        || restore == RestoreMethod::Unsupported
    {
        return Err(Error::InvalidParameter);
    }
    Ok(())
}

/// Encode `data` into a bare PPMd8 stream, including the end marker and
/// range-coder flush (the bytes ZIP method 98 stores after its 2-byte
/// parameter word).
pub(crate) fn compress(
    data: &[u8],
    order: u32,
    mem_size: u32,
    restore: RestoreMethod,
) -> Result<Vec<u8>, Error> {
    validate(order, mem_size, restore)?;
    let mut encoder = ppmd::PPMd8::new_encoder(Vec::new(), order, mem_size, restore)?;
    for &byte in data {
        encoder
            .encode_symbol(i32::from(byte))
            .map_err(Error::IoError)?;
    }
    encoder.encode_symbol(SYM_END).map_err(Error::IoError)?;
    encoder.flush_range_encoder().map_err(Error::IoError)?;
    Ok(encoder.into_inner())
}

/// Decode exactly `out_len` bytes from a bare PPMd8 stream (the bytes
/// following the ZIP method 98 parameter word).
pub(crate) fn decompress(
    data: &[u8],
    order: u32,
    mem_size: u32,
    restore: RestoreMethod,
    out_len: usize,
) -> Result<Vec<u8>, Error> {
    validate(order, mem_size, restore)?;
    let mut decoder = ppmd::PPMd8::new_decoder(data, order, mem_size, restore)?;
    // `out_len` is a declared size from the header: reserve a bounded
    // starter capacity rather than trusting it up front.
    let mut out = Vec::with_capacity(out_len.min(1 << 20));
    for _ in 0..out_len {
        let sym = decoder.decode_symbol().map_err(Error::IoError)?;
        if sym < 0 {
            return Err(Error::Decode);
        }
        out.push(sym as u8);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_matches_7zip_parameters() {
        let data = b"ppmdi wire format round trip\n".repeat(300);
        for (order, mem_mb, restore) in [
            (8, 1, RestoreMethod::Restart),
            (12, 1, RestoreMethod::CutOff),
            (16, 2, RestoreMethod::Restart),
        ] {
            let mem = mem_mb << 20;
            let encoded = compress(&data, order, mem, restore).unwrap();
            let decoded = decompress(&encoded, order, mem, restore, data.len()).unwrap();
            assert_eq!(decoded, data, "order {order} mem {mem_mb} {restore:?}");
        }
    }

    #[test]
    fn rejects_invalid_parameters() {
        assert!(matches!(
            compress(b"x", 1, 1 << 20, RestoreMethod::Restart),
            Err(Error::InvalidParameter)
        ));
        assert!(matches!(
            compress(b"x", 17, 1 << 20, RestoreMethod::Restart),
            Err(Error::InvalidParameter)
        ));
        assert!(matches!(
            compress(b"x", 8, 1 << 20, RestoreMethod::Unsupported),
            Err(Error::InvalidParameter)
        ));
    }

    #[test]
    fn truncated_stream_fails() {
        let data = b"truncated ppmd8 stream\n".repeat(100);
        let mut encoded = compress(&data, 8, 1 << 20, RestoreMethod::Restart).unwrap();
        encoded.truncate(8);
        assert!(decompress(&encoded, 8, 1 << 20, RestoreMethod::Restart, data.len()).is_err());
    }
}
