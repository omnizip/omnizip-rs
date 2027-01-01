//! omnizip-flac — Pure-Rust FLAC audio codec.
//!
//! This crate provides:
//! - **PCM header parsers** for WAV and AIFF — immediately useful for
//!   extracting sample format parameters from audio files.
//! - **FLAC audio codec — decoder for all subframe types + raw PCM encoder.
//!   codec can be registered. The full FLAC encoder/decoder (LPC +
//!   Rice residual + CRC) is a large port from libFLAC and is being
//!   filled in incrementally.
//!
//! ## PCM header parsers
//!
//! The [`pcm_header`] module extracts [`PcmParams`] from WAV and AIFF
//! files. Consumers (e.g. `LimniFS`) use these to configure a FLAC
//! encoder without parsing the container format themselves.
//!
//! ## Wire format
//!
//! The current implementation stores PCM data verbatim with a
//! self-describing header. This round-trips correctly and is useful as
//! a wire format for PCM pipelines, but does NOT yet produce FLAC
//! bitstreams.
//!
//! ```text
//! +-------------------+  1 byte:  format marker (0 = raw PCM)
//! | format            |
//! +-------------------+  4 bytes LE: sample_rate
//! | sample_rate       |
//! +-------------------+  1 byte:  channels
//! | channels          |
//! +-------------------+  1 byte:  bits_per_sample
//! | bits_per_sample   |
//! +-------------------+  1 byte:  endianness (0 = LE, 1 = BE)
//! | endianness        |
//! +-------------------+  4 bytes LE: sample count
//! | sample_count      |
//! +-------------------+  variable: raw PCM data
//! | pcm_data          |
//! +-------------------+
//! ```

#![forbid(unsafe_code)]
#![warn(clippy::pedantic)]
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_lossless
)]

use crate::codecs::{Codec, CodecId, CompressionLevel, OmnizipError};

pub mod bitreader;
pub mod crc;
pub mod decoder;
pub mod encoder;
pub mod frame;
pub mod pcm_header;
pub mod rice;
pub mod streaminfo;
pub mod subframe;
pub mod subframe_type;

pub use pcm_header::{Endianness, PcmParams};

/// FLAC codec id.

/// FLAC stream magic bytes ("fLaC").
const FLAC_MAGIC: [u8; 4] = *b"fLaC";

/// Compress audio data into a full FLAC stream (`fLaC` magic +
/// STREAMINFO + frames).
///
/// The output is a valid FLAC bitstream readable by libFLAC and the
/// built-in [`decoder`]. Each frame picks the cheapest subframe type
/// (CONSTANT / VERBATIM / FIXED order 0-4) per channel.
///
/// # Errors
///
/// Returns [`OmnizipError::EncodeFailed`] on configuration errors.
pub fn compress(input: &[u8], params: &PcmParams) -> Result<Vec<u8>, OmnizipError> {
    let bytes_per_sample = usize::from(params.bits_per_sample) / 8;
    let expected = params.sample_count as usize * usize::from(params.channels) * bytes_per_sample;
    if input.len() < expected {
        return Err(OmnizipError::EncodeFailed {
            codec: CodecId::FLAC,
            reason: format!(
                "input {} bytes shorter than expected PCM payload {} bytes",
                input.len(),
                expected
            ),
        });
    }

    encoder::encode_stream(&input[..expected], params).map_err(|reason| {
        OmnizipError::EncodeFailed {
            codec: CodecId::FLAC,
            reason,
        }
    })
}

/// Header size for a FLAC stream: 4-byte magic + 4-byte STREAMINFO
/// metadata block header + 34-byte STREAMINFO payload = 42 bytes.
#[allow(dead_code)]
const FLAC_HEADER_SIZE: usize = 42;

/// Decompress FLAC data. Expects a real FLAC bitstream (starts with
/// `fLaC` magic).
///
/// This entry point has no output ceiling; callers decoding untrusted
/// data should prefer [`decompress_with_limit`] (or the `Codec` trait's
/// `expected_len`).
///
/// # Errors
///
/// Returns [`OmnizipError::DecodeFailed`] on malformed input.
pub fn decompress(compressed: &[u8]) -> Result<Vec<u8>, OmnizipError> {
    if decoder::is_flac_stream(compressed) {
        return decoder::decode_stream(compressed).map_err(|reason| OmnizipError::DecodeFailed {
            codec: CodecId::FLAC,
            reason,
        });
    }
    Err(OmnizipError::DecodeFailed {
        codec: CodecId::FLAC,
        reason: "not a FLAC stream (missing fLaC magic)".into(),
    })
}

/// Decompress FLAC data, refusing to produce more than `max_output`
/// bytes of interleaved PCM.
///
/// The STREAMINFO block's declared total sample count is checked before
/// any frame decoding or output allocation when it is known, each frame
/// header is checked against the remaining allowance before subframe
/// buffers are allocated, and the interleaved output write is bounded to
/// the same ceiling.
///
/// # Errors
///
/// Returns [`OmnizipError::DecodeFailed`] on malformed input or when
/// the declared or decoded output would exceed `max_output`.
pub fn decompress_with_limit(
    compressed: &[u8],
    max_output: usize,
) -> Result<Vec<u8>, OmnizipError> {
    if decoder::is_flac_stream(compressed) {
        return decoder::decode_stream_with_limit(compressed, max_output).map_err(|reason| {
            OmnizipError::DecodeFailed {
                codec: CodecId::FLAC,
                reason,
            }
        });
    }
    Err(OmnizipError::DecodeFailed {
        codec: CodecId::FLAC,
        reason: "not a FLAC stream (missing fLaC magic)".into(),
    })
}

/// Extract PCM params from a FLAC stream's STREAMINFO block.
///
/// # Errors
///
/// Returns [`OmnizipError::DecodeFailed`] on malformed input.
pub fn extract_params(compressed: &[u8]) -> Result<PcmParams, OmnizipError> {
    if !decoder::is_flac_stream(compressed) {
        return Err(OmnizipError::DecodeFailed {
            codec: CodecId::FLAC,
            reason: "not a FLAC stream".into(),
        });
    }
    // Parse STREAMINFO from bytes 8..42 (skip 4-byte magic + 4-byte
    // metadata block header = 8 bytes prefix).
    if compressed.len() < 42 {
        return Err(OmnizipError::DecodeFailed {
            codec: CodecId::FLAC,
            reason: "stream too short for STREAMINFO".into(),
        });
    }
    let info = crate::flac::streaminfo::StreamInfo::parse(&compressed[8..42]).ok_or_else(|| {
        OmnizipError::DecodeFailed {
            codec: CodecId::FLAC,
            reason: "invalid STREAMINFO".into(),
        }
    })?;
    Ok(PcmParams {
        sample_rate: info.sample_rate,
        channels: info.channel_count(),
        bits_per_sample: info.bps(),
        endianness: Endianness::LittleEndian,
        sample_count: info.total_samples as u32,
    })
}

/// FLAC codec adapter. Produces real FLAC bitstreams (fLaC magic +
/// STREAMINFO + frames with CONSTANT/VERBATIM/FIXED subframes).
#[derive(Clone, Copy, Debug, Default)]
pub struct FlacCodec;

impl FlacCodec {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl Codec for FlacCodec {
    fn id(&self) -> CodecId {
        CodecId::FLAC
    }

    fn name(&self) -> &'static str {
        "flac"
    }

    fn compress(
        &self,
        plaintext: &[u8],
        _level: CompressionLevel,
    ) -> Result<Vec<u8>, OmnizipError> {
        // Default PCM params: 44.1 kHz stereo 16-bit LE.
        let params = PcmParams {
            sample_rate: 44_100,
            channels: 2,
            bits_per_sample: 16,
            endianness: Endianness::LittleEndian,
            sample_count: (plaintext.len() as u32) / 4, // 2ch × 16-bit = 4 bytes/sample
        };
        compress(plaintext, &params)
    }

    fn decompress(&self, compressed: &[u8], expected_len: u32) -> Result<Vec<u8>, OmnizipError> {
        let expected_us = usize::try_from(expected_len).map_err(|_| OmnizipError::Corrupt {
            codec: CodecId::FLAC,
            reason: format!("expected_len {expected_len} exceeds usize"),
        })?;

        // `expected_len` is a hard output ceiling and an exact-length
        // contract. When STREAMINFO declares the total sample count,
        // reject a ceiling below it before decoding; the post-decode
        // check preserves `LengthMismatch` for all other divergences.
        if let Some(declared) = decoder::declared_pcm_len(compressed) {
            if declared > expected_us {
                return Err(OmnizipError::LengthMismatch {
                    codec: CodecId::FLAC,
                    expected: expected_len,
                    actual: declared,
                });
            }
        }

        let out = decompress_with_limit(compressed, expected_us)?;
        if out.len() != expected_us {
            return Err(OmnizipError::LengthMismatch {
                codec: CodecId::FLAC,
                expected: expected_len,
                actual: out.len(),
            });
        }
        Ok(out)
    }

    fn default_fast_level(&self) -> u8 {
        0
    }

    fn default_balanced_level(&self) -> u8 {
        0
    }

    fn default_max_ratio_level(&self) -> u8 {
        0
    }

    fn capabilities(&self) -> crate::codecs::Capabilities {
        crate::codecs::Capabilities {
            // FLAC has a single fixed frame encoder; the level is ignored.
            min_level: 0,
            max_level: 0,
            streaming: false,
            parallel_batch: true,
            has_static_dictionary: false,
            content_type_aware: false,
            approx_throughput_mbps: 50,
        }
    }
}

/// FLAC memory budget: the encoder deinterleaves the PCM into one `i32`
/// vector per channel (2 channels × 4 B per 4-byte stereo frame = 2× the
/// input) and buffers the encoded bitstream; the decoder reverses this.
impl crate::codecs::MemoryBudget for FlacCodec {
    fn estimated_compress_memory(&self, input_len: usize, _level: CompressionLevel) -> usize {
        input_len
            .saturating_mul(3)
            .saturating_add(64 * 1024)
            .saturating_add(4096)
    }

    fn estimated_decompress_memory(&self, original_len: usize) -> usize {
        original_len
            .saturating_mul(2)
            .saturating_add(64 * 1024)
            .saturating_add(4096)
    }
}

/// Reusable FLAC compressor that caches the deinterleave scratch
/// buffer across calls. Mirrors `omnizip::lzma::LzmaCompressor` and
/// `omnizip::ppmd::PpmdCompressor`.
///
/// ## When to use
///
/// For batch workloads with many small inputs at the same channel
/// count, the per-call `Vec<Vec<i32>>` deinterleave allocation
/// dominates wall-time on short inputs. `FlacCompressor` pools the
/// channel buffers; each call reuses them at the required length.
///
/// ## Example
///
/// ```no_run
/// use omnizip::flac::FlacCompressor;
/// use omnizip::flac::pcm_header::{Endianness, PcmParams};
///
/// let mut compressor = FlacCompressor::new();
/// let params = PcmParams {
///     sample_rate: 44_100, channels: 2, bits_per_sample: 16,
///     endianness: Endianness::LittleEndian, sample_count: 1024,
/// };
/// for input in ["clip_a.raw", "clip_b.raw"] {
///     let bytes = std::fs::read(input).unwrap();
///     let encoded = compressor.compress(&bytes, &params).unwrap();
///     // ... use encoded
/// }
/// ```
pub struct FlacCompressor {
    /// Cached per-channel sample buffer. Resized per call.
    channels_data: Vec<Vec<i32>>,
    /// Last seen channel count, for early return on mismatch.
    last_channels: u8,
}

impl Default for FlacCompressor {
    fn default() -> Self {
        Self::new()
    }
}

impl FlacCompressor {
    /// Construct a reusable FLAC compressor with empty scratch buffers.
    #[must_use]
    pub fn new() -> Self {
        Self {
            channels_data: Vec::new(),
            last_channels: 0,
        }
    }

    /// Compress `input` using the cached scratch buffers. Output is
    /// byte-identical to [`compress`] — only allocations are pooled.
    ///
    /// # Errors
    ///
    /// Returns [`OmnizipError::EncodeFailed`] on configuration errors.
    pub fn compress(&mut self, input: &[u8], params: &PcmParams) -> Result<Vec<u8>, OmnizipError> {
        // Resize channel buffers if channel count changed.
        let ch = usize::from(params.channels);
        if self.last_channels != params.channels || self.channels_data.len() != ch {
            self.channels_data = vec![Vec::new(); ch];
            self.last_channels = params.channels;
        }
        encoder::encode_stream_reusable(input, params, &mut self.channels_data).map_err(|reason| {
            OmnizipError::EncodeFailed {
                codec: CodecId::FLAC,
                reason,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mono_sine(freq: f64, sr: u32, n: usize) -> Vec<u8> {
        let mut pcm = Vec::with_capacity(n * 2);
        for i in 0..n {
            let t = i as f64 / sr as f64;
            let s = (t * freq * std::f64::consts::TAU).sin() * 10_000.0;
            let v = (s as i16).to_le_bytes();
            pcm.push(v[0]);
            pcm.push(v[1]);
        }
        pcm
    }

    #[test]
    fn round_trip_sine_wave() {
        let pcm = mono_sine(440.0, 8_000, 192);
        let params = PcmParams {
            sample_rate: 8_000,
            channels: 1,
            bits_per_sample: 16,
            endianness: Endianness::LittleEndian,
            sample_count: 192,
        };
        let compressed = compress(&pcm, &params).expect("compress");
        assert_eq!(&compressed[..4], FLAC_MAGIC);
        let decompressed = decompress(&compressed).expect("decompress");
        assert_eq!(decompressed, pcm);
    }

    #[test]
    fn codec_trait_round_trips() {
        let codec = FlacCodec::new();
        // FlacCodec::compress assumes 44.1 kHz stereo 16-bit LE, 4 bytes/sample.
        // Build a valid 8-frame stereo input (32 bytes).
        let input = vec![0u8; 32];
        let compressed = codec
            .compress(&input, CompressionLevel::default())
            .expect("compress");
        let decompressed = codec
            .decompress(&compressed, input.len() as u32)
            .expect("decompress");
        assert_eq!(decompressed, input);
    }

    #[test]
    fn determinism() {
        let codec = FlacCodec::new();
        let input = vec![0u8; 64];
        let a = codec
            .compress(&input, CompressionLevel::default())
            .expect("compress");
        let b = codec
            .compress(&input, CompressionLevel::default())
            .expect("compress");
        assert_eq!(a, b);
    }

    #[test]
    fn dc_signal_compresses_well() {
        let pcm = vec![0u8; 192 * 2]; // 192 mono samples, 16-bit
        let params = PcmParams {
            sample_rate: 8_000,
            channels: 1,
            bits_per_sample: 16,
            endianness: Endianness::LittleEndian,
            sample_count: 192,
        };
        let compressed = compress(&pcm, &params).expect("compress");
        // CONSTANT subframe: should compress 384 bytes → well under 80.
        assert!(
            compressed.len() < 80,
            "DC signal compressed to {} bytes",
            compressed.len()
        );
    }

    #[test]
    fn reusable_compressor_matches_one_shot() {
        let pcm = mono_sine(440.0, 8_000, 192);
        let params = PcmParams {
            sample_rate: 8_000,
            channels: 1,
            bits_per_sample: 16,
            endianness: Endianness::LittleEndian,
            sample_count: 192,
        };
        let one_shot = compress(&pcm, &params).expect("one-shot");

        let mut reusable = FlacCompressor::new();
        let reusable_out = reusable.compress(&pcm, &params).expect("reusable");
        assert_eq!(
            one_shot, reusable_out,
            "FlacCompressor must produce identical output to compress"
        );
    }

    #[test]
    fn reusable_compressor_round_trips_across_calls() {
        let mut comp = FlacCompressor::new();
        let params = PcmParams {
            sample_rate: 8_000,
            channels: 1,
            bits_per_sample: 16,
            endianness: Endianness::LittleEndian,
            sample_count: 192,
        };
        for freq in [440.0, 880.0, 220.0] {
            let pcm = mono_sine(freq, 8_000, 192);
            let encoded = comp.compress(&pcm, &params).expect("compress");
            let decoded = decompress(&encoded).expect("decode");
            assert_eq!(decoded, pcm);
        }
    }

    #[test]
    fn reusable_compressor_handles_channel_count_change() {
        let mut comp = FlacCompressor::new();
        let mono_params = PcmParams {
            sample_rate: 8_000,
            channels: 1,
            bits_per_sample: 16,
            endianness: Endianness::LittleEndian,
            sample_count: 192,
        };
        let stereo_params = PcmParams {
            sample_rate: 8_000,
            channels: 2,
            bits_per_sample: 16,
            endianness: Endianness::LittleEndian,
            sample_count: 192,
        };
        let mono_pcm = mono_sine(440.0, 8_000, 192);
        let stereo_pcm: Vec<u8> = (0..384).map(|i| (i % 100) as u8).collect();
        let mono_out = comp.compress(&mono_pcm, &mono_params).expect("mono");
        let stereo_out = comp.compress(&stereo_pcm, &stereo_params).expect("stereo");
        // Round-trip each.
        assert_eq!(decompress(&mono_out).expect("mono decode"), mono_pcm);
        assert_eq!(decompress(&stereo_out).expect("stereo decode"), stereo_pcm);
    }

    // ----- Bounded-output decode (issue #1116) -----

    /// Overwrite the STREAMINFO total-sample-count field (36 bits) in a
    /// FLAC stream produced by the encoder: low 4 bits at offset 21, low
    /// 32 bits big-endian at offsets 22..26.
    fn set_total_samples(stream: &mut [u8], total: u64) {
        assert!(stream.len() >= 42);
        let hi = ((total >> 32) as u8) & 0x0F;
        stream[21] = (stream[21] & 0xF0) | hi;
        let lo = (total & 0xFFFF_FFFF) as u32;
        stream[22..26].copy_from_slice(&lo.to_be_bytes());
    }

    fn mono_params(sample_count: u32) -> PcmParams {
        PcmParams {
            sample_rate: 8_000,
            channels: 1,
            bits_per_sample: 16,
            endianness: Endianness::LittleEndian,
            sample_count,
        }
    }

    #[test]
    fn decompress_with_limit_exact_limit_succeeds() {
        let pcm = mono_sine(440.0, 8_000, 192);
        let params = mono_params(192);
        let compressed = compress(&pcm, &params).expect("compress");
        assert_eq!(
            decompress_with_limit(&compressed, pcm.len()).expect("exact limit"),
            pcm
        );
        assert_eq!(
            decoder::decode_stream_with_limit(&compressed, pcm.len()).expect("stream exact limit"),
            pcm
        );
    }

    #[test]
    fn decompress_with_limit_one_below_fails() {
        let pcm = mono_sine(440.0, 8_000, 192);
        let params = mono_params(192);
        let compressed = compress(&pcm, &params).expect("compress");
        let err = decompress_with_limit(&compressed, pcm.len() - 1).unwrap_err();
        assert!(
            matches!(err, OmnizipError::DecodeFailed { .. }) && err.to_string().contains("limit"),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn hostile_declared_size_rejected_before_decode() {
        // Valid header with total_samples claiming 64M mono 16-bit
        // samples (128 MiB) and no frames at all.
        let pcm = mono_sine(440.0, 8_000, 192);
        let params = mono_params(192);
        let compressed = compress(&pcm, &params).expect("compress");
        let mut tiny = compressed[..42].to_vec();
        set_total_samples(&mut tiny, 64_000_000);

        // Bounded decode rejects the declared 128 MiB immediately.
        let err = decompress_with_limit(&tiny, 4096).unwrap_err();
        assert!(
            matches!(err, OmnizipError::DecodeFailed { .. }) && err.to_string().contains("limit"),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn frame_bomb_is_rejected_at_the_output_ceiling() {
        let pcm = vec![0u8; 192 * 2]; // mono 16-bit zeros
        let params = mono_params(192);
        let compressed = compress(&pcm, &params).expect("compress");
        let frame_bytes = &compressed[42..];

        // Concatenate ten copies of the single-frame payload. Frame
        // numbers are not validated by the decoder, so with
        // total_samples=0 this is a structurally decodable stream whose
        // output is 10x the encoded frame.
        let mut bomb = compressed[..42].to_vec();
        for _ in 0..10 {
            bomb.extend_from_slice(frame_bytes);
        }
        set_total_samples(&mut bomb, 0);

        // Exact ceiling for the whole bomb decodes; the structure is
        // valid and the size is bounded by the caller's cap.
        let full_len = pcm.len() * 10;
        let full = decompress_with_limit(&bomb, full_len).expect("bomb at exact cap");
        assert_eq!(full.len(), full_len);

        // A smaller ceiling must abort, not return a partial buffer.
        let limit = pcm.len() * 3;
        let err = decompress_with_limit(&bomb, limit).unwrap_err();
        assert!(
            matches!(err, OmnizipError::DecodeFailed { .. }) && err.to_string().contains("limit"),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn codec_trait_expected_len_is_hard_ceiling() {
        let codec = FlacCodec::new();
        let input = vec![0u8; 32]; // stereo 16-bit, 8 frames
        let compressed = codec
            .compress(&input, CompressionLevel::default())
            .expect("compress");

        // Smaller ceiling: rejected from STREAMINFO before decoding.
        let err = codec.decompress(&compressed, 16).unwrap_err();
        assert!(
            matches!(
                err,
                OmnizipError::LengthMismatch {
                    expected: 16,
                    actual: 32,
                    ..
                }
            ),
            "unexpected error: {err:?}"
        );

        // Larger ceiling: decode succeeds bounded, then mismatch.
        let err = codec.decompress(&compressed, 33).unwrap_err();
        assert!(
            matches!(
                err,
                OmnizipError::LengthMismatch {
                    expected: 33,
                    actual: 32,
                    ..
                }
            ),
            "unexpected error: {err:?}"
        );
    }
}
