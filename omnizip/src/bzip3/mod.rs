//! Pure-Rust bzip3 codec (decode and encode).
//!
//! bzip3 blocks combine an optional run-length filter, an LZP filter, a
//! Burrows-Wheeler transform, and a context-mixing arithmetic coder.
//! This module implements both directions from the published format
//! description and observable reference behaviour, with no external
//! tools and no `unsafe` code.
//!
//! ## Wire formats
//!
//! * **File format** (CLI-compatible `.bz3`): 5-byte signature `BZ3v1`,
//!   `u32` little-endian max block size, then chunks
//!   (`u32 compressed_size`, `u32 orig_size`, block payload). Produced
//!   by [`compress`], [`compress_with_block_size`], [`Bzip3Codec`] and
//!   [`Bzip3StreamingEncoder`]; read by [`decompress_file`] and
//!   [`Bzip3StreamingDecoder`].
//! * **Frame format** (reference `bz3_compress` API): same header plus
//!   a `u32` block count. Produced/read by [`compress_frame`] /
//!   [`decompress_frame`].
//!
//! [`decompress`] / [`decompress_auto`] accept either container.
//!
//! ## Determinism
//!
//! Identical input + level (or explicit block size) always produces
//! byte-identical output: the suffix array, filters, context model and
//! block splitting contain no randomness, no hash-map iteration and no
//! thread-dependent scheduling.
//!
//! ## Safety and resource bounds
//!
//! Decoding never trusts declared sizes for allocation: each block's
//! filter intermediates are bounded by `bz3_bound(orig_size)` and the
//! stream's block bound, the BWT primary index is range-checked before
//! any work, and every loop is bounded by validated lengths. Callers
//! decoding unknown-length streams can pass an explicit output cap via
//! [`decompress_file_with_limit`] and [`decompress_frame_with_limit`].
//! Malformed input returns [`OmnizipError`] rather than panicking.
//!
//! ## Compression levels
//!
//! Levels 1..=9 select the block size:
//!
//! | Level | Block size |
//! |-------|------------|
//! | 1     | 1 MiB      |
//! | 2     | 2 MiB      |
//! | 3     | 4 MiB      |
//! | 4     | 8 MiB      |
//! | 5     | 16 MiB     |
//! | 6     | 32 MiB     |
//! | 7     | 64 MiB     |
//! | 8     | 128 MiB    |
//! | 9     | 256 MiB    |
//!
//! The reference CLI default is 16 MiB (level 5 here); use
//! [`compress_with_block_size`] or [`Bzip3Codec::compress_with_block_size`]
//! for an explicit size.

#![forbid(unsafe_code)]
#![warn(clippy::pedantic)]
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_lossless
)]

mod block;
mod bwt;
mod cm;
mod codec;
mod container;
mod crc32;
mod lzp;
mod rle;

use crate::codecs::{CodecId, CompressionLevel, OmnizipError};

pub use block::{decode_block, encode_block};
pub use codec::Bzip3Codec;
pub use container::{Bzip3StreamingDecoder, Bzip3StreamingEncoder};

/// bzip3 file/frame signature.
pub const SIGNATURE: &[u8; 5] = b"BZ3v1";

/// Minimum legal block size: 65 KiB (`66560` bytes).
pub const MIN_BLOCK_SIZE: usize = 65 * 1024;

/// Maximum legal block size: 511 MiB (`535822336` bytes).
pub const MAX_BLOCK_SIZE: usize = 511 * 1024 * 1024;

/// Reference CLI default block size: 16 MiB.
pub const DEFAULT_BLOCK_SIZE: usize = 16 * 1024 * 1024;

/// Reference `bz3_bound`: maximum encoded size for an input of `size`
/// bytes (`size + size/50 + 32`).
#[must_use]
pub const fn bz3_bound(size: usize) -> usize {
    size + size / 50 + 32
}

/// Map a compression level (1..=9) to a block size in bytes.
///
/// Levels 1..=9 map to 1, 2, 4, 8, 16, 32, 64, 128 and 256 MiB.
///
/// # Errors
///
/// Returns [`OmnizipError::LevelOutOfRange`] for levels outside 1..=9.
pub fn block_size_for_level(level: CompressionLevel) -> Result<usize, OmnizipError> {
    let lv = level.as_u8();
    if !(1..=9).contains(&lv) {
        return Err(OmnizipError::LevelOutOfRange {
            codec: CodecId::BZIP3,
            level: lv,
            min: 1,
            max: 9,
        });
    }
    let mib = 1usize << (u32::from(lv) - 1);
    Ok(mib * 1024 * 1024)
}

/// Compress `input` into the CLI-compatible `.bz3` file format using
/// the reference default 16 MiB block size.
///
/// # Errors
///
/// Returns [`OmnizipError::EncodeFailed`] on internal failure.
pub fn compress(input: &[u8]) -> Result<Vec<u8>, OmnizipError> {
    container::compress_file(input, DEFAULT_BLOCK_SIZE)
}

/// Compress `input` into the CLI-compatible `.bz3` file format with an
/// explicit block size (65 KiB..=511 MiB).
///
/// # Errors
///
/// Returns [`OmnizipError::EncodeFailed`] when `block_size` is outside
/// the spec range or encoding fails.
pub fn compress_with_block_size(input: &[u8], block_size: usize) -> Result<Vec<u8>, OmnizipError> {
    container::compress_file(input, block_size)
}

/// Compress into the reference `bz3_compress` frame format.
///
/// Mirrors the reference clamps: a `block_size` larger than `input` is
/// replaced by `bz3_bound(input.len())`, and sizes at or below 65 KiB
/// are raised to 65 KiB.
///
/// # Errors
///
/// Returns [`OmnizipError::EncodeFailed`] when the effective block size
/// exceeds the spec maximum or encoding fails.
pub fn compress_frame(input: &[u8], block_size: usize) -> Result<Vec<u8>, OmnizipError> {
    container::compress_frame(input, block_size)
}

/// Decompress the CLI-compatible `.bz3` file format.
///
/// # Errors
///
/// Returns [`OmnizipError::DecodeFailed`] on malformed input, size
/// violations or checksum mismatch.
pub fn decompress_file(input: &[u8]) -> Result<Vec<u8>, OmnizipError> {
    container::decompress_file(input, usize::MAX)
}

/// Decompress the CLI-compatible `.bz3` file format with a cap on the
/// total decoded size.
///
/// # Errors
///
/// As [`decompress_file`], plus a decode error when the output would
/// exceed `max_output`.
pub fn decompress_file_with_limit(
    input: &[u8],
    max_output: usize,
) -> Result<Vec<u8>, OmnizipError> {
    container::decompress_file(input, max_output)
}

/// Decompress the reference `bz3_compress` frame format.
///
/// # Errors
///
/// Returns [`OmnizipError::DecodeFailed`] on malformed input, size
/// violations or checksum mismatch.
pub fn decompress_frame(input: &[u8]) -> Result<Vec<u8>, OmnizipError> {
    container::decompress_frame(input, usize::MAX)
}

/// Decompress a frame format stream with a cap on the total decoded
/// size.
///
/// # Errors
///
/// As [`decompress_frame`], plus a decode error when the output would
/// exceed `max_output`.
pub fn decompress_frame_with_limit(
    input: &[u8],
    max_output: usize,
) -> Result<Vec<u8>, OmnizipError> {
    container::decompress_frame(input, max_output)
}

/// Decompress either the CLI file format or the API frame format.
///
/// Tries the file format first and falls back to the frame format.
///
/// # Errors
///
/// Returns [`OmnizipError::DecodeFailed`] when neither container
/// validates.
pub fn decompress_auto(input: &[u8]) -> Result<Vec<u8>, OmnizipError> {
    container::decompress_auto(input, usize::MAX)
}

/// Decompress either container with a total decoded-size cap.
///
/// # Errors
///
/// As [`decompress_auto`], plus a decode error when the output would
/// exceed `max_output`.
pub fn decompress_auto_with_limit(
    input: &[u8],
    max_output: usize,
) -> Result<Vec<u8>, OmnizipError> {
    container::decompress_auto(input, max_output)
}

/// Decompress either container (file format preferred). Alias for
/// [`decompress_file`] compatibility with the module-level one-shot
/// convention, extended to accept frames as well.
///
/// # Errors
///
/// Returns [`OmnizipError::DecodeFailed`] on malformed input.
pub fn decompress(input: &[u8]) -> Result<Vec<u8>, OmnizipError> {
    container::decompress_auto(input, usize::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constants_match_spec() {
        assert_eq!(MIN_BLOCK_SIZE, 66_560);
        assert_eq!(MAX_BLOCK_SIZE, 535_822_336);
        assert_eq!(bz3_bound(0), 32);
        assert_eq!(bz3_bound(50), 83);
    }

    #[test]
    fn codec_id_assigned() {
        assert_eq!(CodecId::BZIP3.as_u16(), 0x0016);
    }

    #[test]
    fn level_block_sizes() {
        for (level, expected) in [
            (1u8, 1usize),
            (2, 2),
            (3, 4),
            (4, 8),
            (5, 16),
            (6, 32),
            (7, 64),
            (8, 128),
            (9, 256),
        ] {
            assert_eq!(
                block_size_for_level(CompressionLevel::new(level)).unwrap(),
                expected * 1024 * 1024
            );
        }
        assert!(block_size_for_level(CompressionLevel::new(0)).is_err());
        assert!(block_size_for_level(CompressionLevel::new(10)).is_err());
    }
}
