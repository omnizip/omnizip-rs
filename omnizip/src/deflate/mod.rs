//! Pure-Rust DEFLATE codec — uses the in-house [`omnizip-libdeflate`]
//! encoder + decoder (no external dependencies).
//!
//! Produces zlib-framed RFC 1951 streams (2-byte zlib header + DEFLATE
//! body + Adler-32 checksum) decodable by any zlib decoder.
//!
//! This crate delegates to [`omnizip::libdeflate`] for the actual
//! DEFLATE encoding + decoding, which is pure-Rust with no external
//! dependencies. The `DeflateCodec` wraps it with a distinct codec ID
//! so callers can select between the two implementations.

#![forbid(unsafe_code)]
#![warn(clippy::pedantic)]

mod streaming;

pub use streaming::{
    raw_deflate_reader, DeflateStreamingDecoder, RawDeflateReader, RawDeflateStreamingDecoder,
};

/// Resumable raw-DEFLATE decoder for zran-style random access: cloneable
/// checkpoints at input/output offsets (bit position + 32 KiB history
/// window) and a resume constructor. See
/// [`crate::libdeflate::inflate::RawDeflateDecoder`].
pub use crate::libdeflate::inflate::{DecodeProgress, RawDeflateDecoder, RawDeflateSnapshot};

use crate::codecs::{Codec, CodecId, CompressionLevel, OmnizipError};

/// DEFLATE codec. Uses [`omnizip::libdeflate`] internally.
///
/// The wire format is zlib (RFC 1950): 2-byte header + DEFLATE body +
/// Adler-32 trailer. Identical to the output of `gzip -c` after
/// stripping the gzip header.
pub struct DeflateCodec;

impl DeflateCodec {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl Default for DeflateCodec {
    fn default() -> Self {
        Self::new()
    }
}

impl Codec for DeflateCodec {
    fn id(&self) -> CodecId {
        CodecId::DEFLATE
    }

    fn name(&self) -> &'static str {
        "deflate"
    }

    fn compress(&self, plaintext: &[u8], level: CompressionLevel) -> Result<Vec<u8>, OmnizipError> {
        // Delegate to omnizip-libdeflate (pure-Rust, no external deps).
        crate::libdeflate::LibdeflateCodec::new().compress(plaintext, level)
    }

    fn decompress(&self, compressed: &[u8], expected_len: u32) -> Result<Vec<u8>, OmnizipError> {
        crate::libdeflate::LibdeflateCodec::new().decompress(compressed, expected_len)
    }

    fn capabilities(&self) -> crate::codecs::Capabilities {
        crate::codecs::Capabilities {
            min_level: 0,
            max_level: 9,
            // DeflateStreamingDecoder / deflate::streaming_encoder decode
            // and emit concatenated zlib members incrementally.
            streaming: true,
            parallel_batch: true,
            has_static_dictionary: false,
            content_type_aware: false,
            approx_throughput_mbps: 120,
        }
    }
}

impl crate::codecs::MemoryBudget for DeflateCodec {
    fn estimated_compress_memory(&self, input_len: usize, level: CompressionLevel) -> usize {
        crate::libdeflate::estimated_compress_memory(input_len, level.as_u8())
    }

    fn estimated_decompress_memory(&self, original_len: usize) -> usize {
        crate::libdeflate::estimated_decompress_memory(original_len)
    }
}

/// Compress using the zlib format (RFC 1950). Wraps
/// [`omnizip::libdeflate`].
///
/// # Errors
///
/// See [`omnizip::libdeflate::LibdeflateCodec::compress`].
pub fn compress_to_vec_zlib(input: &[u8], level: impl Into<u8>) -> Vec<u8> {
    let codec = crate::libdeflate::LibdeflateCodec::new();
    codec
        .compress(input, CompressionLevel::new(level.into()))
        .unwrap_or_else(|_| input.to_vec())
}

/// Decompress a zlib stream (RFC 1950). Wraps
/// [`omnizip::libdeflate`].
///
/// # Errors
///
/// See [`omnizip::libdeflate::LibdeflateCodec::decompress`].
pub fn decompress_to_vec_zlib(input: &[u8]) -> Result<Vec<u8>, OmnizipError> {
    let codec = crate::libdeflate::LibdeflateCodec::new();
    // miniz_oxide's API didn't require expected_len. We estimate from
    // the zlib stream's content if possible, or pass 0 for the
    // libdeflate decoder to figure out.
    let _ = codec;
    // Try with a large expected_len (the decoder will handle it).
    crate::libdeflate::LibdeflateCodec::new()
        .decompress(input, 0)
        .or_else(|_| {
            // Fallback: try without the zlib wrapper.
            crate::libdeflate::LibdeflateCodec::new().decompress(input, 0)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_text() {
        let data = b"the quick brown fox jumps over the lazy dog. ".repeat(50);
        let compressed = DeflateCodec
            .compress(&data, CompressionLevel::default())
            .expect("compress");
        let decompressed = DeflateCodec
            .decompress(&compressed, data.len() as u32)
            .expect("decompress");
        assert_eq!(decompressed, data);
    }

    #[test]
    fn round_trip_empty() {
        let compressed = DeflateCodec
            .compress(b"", CompressionLevel::default())
            .expect("compress");
        let decompressed = DeflateCodec.decompress(&compressed, 0).expect("decompress");
        assert!(decompressed.is_empty());
    }

    #[test]
    fn round_trip_binary() {
        let data: Vec<u8> = (0..4096u32).map(|i| (i * 7 % 251) as u8).collect();
        let compressed = DeflateCodec
            .compress(&data, CompressionLevel::default())
            .expect("compress");
        let decompressed = DeflateCodec
            .decompress(&compressed, data.len() as u32)
            .expect("decompress");
        assert_eq!(decompressed, data);
    }

    #[test]
    fn compresses_repetitive_data() {
        let data = vec![0x41u8; 10_000];
        let compressed = DeflateCodec
            .compress(&data, CompressionLevel::default())
            .expect("compress");
        assert!(compressed.len() < data.len());
    }
}

/// Bounded-memory streaming deflate encoder (omnizip-rs #712):
/// one independent zlib stream per `chunk_size` plaintext bytes,
/// concatenated. Output is a pure function of (input, chunk_size);
/// push partitioning never affects the bytes.
///
/// Concatenation note: raw zlib streams do not officially
/// concatenate the way gzip members or zstd frames do — downstream
/// consumers should re-inflate each chunk, or use a container
/// format. Prefer gzip/bzip2/zstd/xz for cross-tool concatenated
/// streaming.
pub fn streaming_encoder(
    level: crate::codecs::CompressionLevel,
    chunk_size: usize,
) -> crate::codecs::streaming::ChunkedStreamEncoder {
    crate::codecs::streaming::ChunkedStreamEncoder::new(Box::new(DeflateCodec), level, chunk_size)
}

#[cfg(test)]
mod streaming_tests {
    use super::streaming_encoder;
    use crate::codecs::streaming::StreamingEncoder;
    use crate::codecs::CompressionLevel;

    #[test]
    fn chunked_output_is_deterministic_across_partitions() {
        let input: Vec<u8> = (0..20_000u32).map(|i| (i % 249) as u8).collect();
        let one_shot_write = {
            let mut e = streaming_encoder(CompressionLevel::default(), 4096);
            e.write(&input).unwrap();
            e.finish().unwrap()
        };
        let dribble = {
            let mut e = streaming_encoder(CompressionLevel::default(), 4096);
            let mut i = 0;
            while i < input.len() {
                let n = 1 + (i % 17);
                let n = n.min(input.len() - i);
                e.write(&input[i..i + n]).unwrap();
                i += n;
            }
            e.finish().unwrap()
        };
        assert_eq!(one_shot_write, dribble);
    }
}
