//! omnizip-bzip2 — pure-Rust `BZip2` compression codec.
//!
//! Port of omnizip's Ruby `BZip2` implementation
//! (`omnizip/lib/omnizip/algorithms/bzip2/`). The classic 4-stage pipeline:
//!
//! 1. **RLE1** — collapse runs of 4+ identical bytes.
//! 2. **BWT** — Burrows-Wheeler Transform (block sorting).
//! 3. **MTF** — Move-to-Front transform.
//! 4. **Huffman** — canonical Huffman coding of the MTF output.
//!
//! The container format mirrors the Ruby reference: each block carries a
//! 4-byte CRC32, the BWT primary index, the original length, the RLE1 length,
//! a Huffman code-length table, and the Huffman bit stream. See
//! [`codec::Bzip2Codec`] for the [`Codec`] implementation.
//!
//! ## Determinism
//!
//! Same input + level always produces byte-identical output (no RNG, no
//! `HashSet` iteration in encode paths). Required by `LimniFS` content
//! addressing.

#![forbid(unsafe_code)]
#![warn(clippy::pedantic)]
// Casts in this crate are always on values bounded by block sizes (<= 900 KB)
// or alphabet sizes (<= 256). They cannot overflow in practice; the pedantic
// cast lints would just add noise.
#![allow(clippy::cast_possible_truncation)]
#![allow(clippy::cast_lossless)]

mod bwt;
mod bz2;
pub mod codec;
mod crc32;
mod huffman;
mod mtf;
mod rle;
pub mod streaming;

pub use codec::{Bzip2Codec, Bzip2Compressor};
pub use streaming::{Bz2Reader, Bzip2StreamingDecoder};

/// Re-exported wire-format member decoders: single-member, multi-stream
/// (concatenated `.bz2` members), and their bounded variants. All
/// report how many input bytes the decoded member consumed.
pub use bz2::decompress::{
    decompress_multi_stream, decompress_multi_stream_with_limit, decompress_one_stream,
    decompress_one_stream_with_limit,
};

/// Decompress a `.bz2` wire-format stream (single member) produced by
/// [`compress_framed`] or any bzip2 tool.
///
/// Multi-member (concatenated) files are decoded by
/// [`decompress_multi_stream`].
///
/// # Errors
///
/// Returns [`omnizip::codecs::OmnizipError`] on malformed structure or
/// CRC mismatch.
pub fn decompress_framed(input: &[u8]) -> Result<Vec<u8>, crate::codecs::OmnizipError> {
    bz2::decompress::decompress_framed(input)
}

/// Like [`decompress_framed`] but refuses to produce more than
/// `max_output` bytes. The cap is enforced while each block decodes
/// (RLE1 expansion is checked before it grows), so a bomb fails without
/// materializing past the limit.
///
/// # Errors
///
/// Returns [`omnizip::codecs::OmnizipError`] on malformed structure,
/// CRC mismatch, or when the output would exceed `max_output`.
pub fn decompress_framed_with_limit(
    input: &[u8],
    max_output: usize,
) -> Result<Vec<u8>, crate::codecs::OmnizipError> {
    bz2::decompress::decompress_one_stream_with_limit(input, max_output).map(|(out, _)| out)
}

/// Decompress a legacy (pre-wire-format, Ruby-compatible) bzip2
/// container with no caller-side length ceiling.
///
/// Standard `.bz2` streams are decoded by [`decompress_framed`] /
/// [`decompress_multi_stream`]; this entry point exists for the legacy
/// block container emitted by [`Bzip2Codec::compress_with_block_size`].
///
/// # Errors
///
/// Returns [`omnizip::codecs::OmnizipError`] on malformed blocks or CRC
/// mismatch.
pub fn decompress_unknown_len(compressed: &[u8]) -> Result<Vec<u8>, crate::codecs::OmnizipError> {
    codec::decompress_all_blocks(compressed)
}

/// Like [`decompress_unknown_len`] but refuses to produce more than
/// `max_output` bytes across all blocks. Each block header is checked
/// before allocation and RLE1 expansion is capped during decode.
///
/// # Errors
///
/// Returns [`omnizip::codecs::OmnizipError`] on malformed blocks, CRC
/// mismatch, or when the output would exceed `max_output`.
pub fn decompress_unknown_len_with_limit(
    compressed: &[u8],
    max_output: usize,
) -> Result<Vec<u8>, crate::codecs::OmnizipError> {
    codec::decompress_all_blocks_with_limit(compressed, max_output)
}

// Re-export the pipeline stages so downstream crates/tests can exercise them
// in isolation (matching the Ruby class layout).
pub use bwt::{bwt_decode, bwt_encode};
pub use bz2::compress as compress_framed;
pub use huffman::{huffman_decode, huffman_encode};
pub use mtf::{mtf_decode, mtf_encode};
pub use rle::{rle_decode, rle_encode};
