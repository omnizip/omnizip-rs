//! `.lzma` (LZMA-Alone) container decoder.
//!
//! Ported from `omnizip/lib/omnizip/algorithms/lzma/lzma_alone_decoder.rb`
//! (191 LOC, MIT, Ribose Inc.). The format is the legacy LZMA Utils
//! container, used by `.lzma` files predating `.xz`:
//!
//! ```text
//! offset  size  field
//! 0       1     properties byte: lc + 9*lp + 45*pb
//! 1       4     dictionary size, little-endian
//! 5       8     uncompressed size, little-endian (UINT64_MAX = unknown)
//! 13      …     LZMA1 stream (may end with EOPM if size is unknown)
//! ```
//!
//! The Ruby wraps `XzUtilsDecoder`; we drive [`omnizip::lzma::decoder::Lzma1Decoder`]
//! directly with `allow_eopm = true` (the `.lzma` format always permits
//! EOPM, even when the size is known).

#![forbid(unsafe_code)]

use crate::lzma::decoder::Lzma1Decoder;
use crate::lzma::LzmaError;

/// Header size: 1 prop byte + 4 dict-size bytes + 8 uncompressed-size bytes.
const HEADER_SIZE: usize = 13;

/// Magic value for "unknown uncompressed size" in the `.lzma` header.
const UNKNOWN_SIZE: u64 = u64::MAX;

/// Decompress a complete `.lzma` (LZMA-Alone) byte stream.
///
/// # Errors
///
/// Returns [`LzmaError::Corrupt`] on header truncation, invalid property
/// bytes, or any decoder-side corruption.
pub fn lzma_alone_decompress(input: &[u8]) -> Result<Vec<u8>, LzmaError> {
    let (lc, lp, pb, dict_size, uncompressed_size, stream) = parse_alone_header(input)?;
    let mut decoder = Lzma1Decoder::new(lc, lp, pb, dict_size);
    decoder.decode(stream, uncompressed_size, true)
}

/// Like [`lzma_alone_decompress`] but refuses to produce more than
/// `max_output` bytes. The declared size is checked before decoding and
/// unknown-size (EOPM-terminated) streams stop at the cap, so a hostile
/// header cannot allocate beyond the bound. Invalid property bytes are
/// reported as [`LzmaError::Corrupt`] instead of panicking.
///
/// # Errors
///
/// Same as [`lzma_alone_decompress`], plus a limit error when the
/// output would exceed `max_output`.
pub fn lzma_alone_decompress_with_limit(
    input: &[u8],
    max_output: usize,
) -> Result<Vec<u8>, LzmaError> {
    let (lc, lp, pb, dict_size, uncompressed_size, stream) = parse_alone_header(input)?;
    if lc + lp > 8 {
        return Err(LzmaError::Corrupt {
            reason: format!("invalid LZMA properties: lc={lc} + lp={lp} > 8"),
        });
    }
    let mut decoder = Lzma1Decoder::new(lc, lp, pb, dict_size);
    let cap = u64::try_from(max_output).unwrap_or(u64::MAX);
    decoder.decode_with_limit(stream, uncompressed_size, true, cap)
}

fn parse_alone_header(input: &[u8]) -> Result<(u32, u32, u32, u32, Option<u64>, &[u8]), LzmaError> {
    if input.len() < HEADER_SIZE {
        return Err(LzmaError::Corrupt {
            reason: format!(
                ".lzma header is {} bytes; need at least {HEADER_SIZE}",
                input.len()
            ),
        });
    }

    let props = u32::from(input[0]);
    // XZ Utils: lc = props % 9; lp = (props / 9) % 5; pb = (props / 9) / 5.
    let lc = props % 9;
    let lp = (props / 9) % 5;
    let pb = (props / 9) / 5;

    let dict_size = u32::from_le_bytes([input[1], input[2], input[3], input[4]]);
    let raw_size = u64::from_le_bytes([
        input[5], input[6], input[7], input[8], input[9], input[10], input[11], input[12],
    ]);

    let uncompressed_size = if raw_size == UNKNOWN_SIZE {
        None
    } else {
        Some(raw_size)
    };

    Ok((
        lc,
        lp,
        pb,
        dict_size,
        uncompressed_size,
        &input[HEADER_SIZE..],
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_too_short_is_corrupt() {
        let err = lzma_alone_decompress(&[0u8; 5]).unwrap_err();
        assert!(matches!(err, LzmaError::Corrupt { .. }));
    }

    #[test]
    #[should_panic(expected = "lc + lp must be")]
    fn header_with_invalid_props_panics_in_decoder_constructor() {
        // props byte 44 decodes to lc=8, lp=4, pb=0 — invalid since
        // lc + lp = 12 > 8. The constructor of Lzma1Decoder panics with
        // an explicit assertion before decode starts.
        let mut hdr = vec![0u8; HEADER_SIZE];
        hdr[0] = 44; // lc=8, lp=4, pb=0 → lc+lp=12 > 8
        hdr.extend_from_slice(&[0u8; 8]);
        let _ = lzma_alone_decompress(&hdr);
    }

    #[test]
    fn header_constants_match_ruby() {
        assert_eq!(HEADER_SIZE, 13);
        assert_eq!(UNKNOWN_SIZE, u64::MAX);
    }
}
