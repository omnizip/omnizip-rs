//! Top-level FLAC stream decoder.
//!
//! Parses the `fLaC` stream format: magic + STREAMINFO metadata
//! block + optional metadata blocks + audio frames.

#![forbid(unsafe_code)]

use crate::flac::bitreader::BitReader;
use crate::flac::frame;
use crate::flac::streaminfo::StreamInfo;

/// Initial output reserve when materializing PCM. The STREAMINFO
/// declared sample count is untrusted; a lying header must not trigger a
/// huge upfront allocation. The buffer grows with decoded frames.
const INITIAL_OUTPUT_RESERVE: usize = 64 * 1024;

/// Parse the FLAC magic and metadata blocks, returning the STREAMINFO
/// and the byte offset where audio frames start.
fn parse_stream_metadata(input: &[u8]) -> Result<(StreamInfo, usize), String> {
    if input.len() < 4 {
        return Err("input too short for FLAC magic".into());
    }
    if input[..4] != crate::flac::FLAC_MAGIC {
        return Err("missing fLaC magic".into());
    }

    let mut pos = 4;

    // Parse metadata blocks. The first must be STREAMINFO.
    let mut info: Option<StreamInfo> = None;
    let mut is_last = false;

    while !is_last {
        if pos + 4 > input.len() {
            return Err("truncated metadata block header".into());
        }

        let header =
            u32::from_be_bytes([input[pos], input[pos + 1], input[pos + 2], input[pos + 3]]);
        is_last = (header >> 31) & 1 != 0;
        let block_type = (header >> 24) & 0x7F;
        let block_length = header & 0x00FF_FFFF;
        pos += 4;

        if pos + block_length as usize > input.len() {
            return Err("truncated metadata block".into());
        }

        if block_type == 0 {
            // STREAMINFO.
            info = StreamInfo::parse(&input[pos..pos + block_length as usize]);
            if info.is_none() {
                return Err("invalid STREAMINFO block".into());
            }
        } else {
            // Skip other metadata blocks (VORBIS_COMMENT, etc.).
        }

        pos += block_length as usize;
    }

    let info = info.ok_or("missing STREAMINFO metadata block")?;
    Ok((info, pos))
}

/// PCM byte length declared by STREAMINFO, if the total sample count is
/// known (`total_samples > 0`).
fn declared_pcm_bytes(info: &StreamInfo) -> Option<usize> {
    if info.total_samples == 0 {
        return None;
    }
    let bytes_per_sample = usize::from(info.bps()).div_ceil(8);
    usize::try_from(info.total_samples)
        .ok()?
        .checked_mul(usize::from(info.channel_count()))?
        .checked_mul(bytes_per_sample)
}

/// Return the PCM byte length declared by a FLAC stream's STREAMINFO
/// block without decoding audio frames.
///
/// Returns `None` when the stream is not a valid FLAC header or the
/// STREAMINFO does not record a total sample count (`total_samples == 0`).
/// Used by the `Codec` adapter to reject a mismatched `expected_len`
/// before decoding.
pub(crate) fn declared_pcm_len(input: &[u8]) -> Option<usize> {
    let (info, _frames_start) = parse_stream_metadata(input).ok()?;
    declared_pcm_bytes(&info)
}

/// Decode a complete FLAC stream (starting with `fLaC` magic) into
/// interleaved PCM samples.
///
/// This entry point has no output ceiling; callers decoding untrusted
/// data should prefer [`decode_stream_with_limit`].
///
/// # Errors
///
/// Returns `String` on malformed data.
pub fn decode_stream(input: &[u8]) -> Result<Vec<u8>, String> {
    decode_stream_impl(input, None)
}

/// Like [`decode_stream`] but refuses to produce more than `max_output`
/// bytes.
///
/// STREAMINFO's declared total sample count is checked before any frame
/// decoding or output allocation when it is known (`total_samples > 0`).
/// Each frame is additionally checked from its header against the
/// remaining allowance before subframe buffers are allocated, and the
/// interleaved write is bounded to the same cap.
///
/// # Errors
///
/// Returns `String` on malformed data or when the declared/decoded output
/// would exceed `max_output`.
pub fn decode_stream_with_limit(input: &[u8], max_output: usize) -> Result<Vec<u8>, String> {
    decode_stream_impl(input, Some(max_output))
}

fn decode_stream_impl(input: &[u8], max_output: Option<usize>) -> Result<Vec<u8>, String> {
    let (info, mut pos) = parse_stream_metadata(input)?;

    // Decode audio frames.
    let bps = info.bps();
    let channels = info.channel_count();
    let bytes_per_sample = (bps as usize).div_ceil(8);

    let declared_bytes = declared_pcm_bytes(&info);
    if let (Some(max), Some(declared)) = (max_output, declared_bytes) {
        if declared > max {
            return Err(format!(
                "FLAC declared output ({declared} bytes) exceeds the {max}-byte limit"
            ));
        }
    }

    let mut output: Vec<u8> = Vec::new();
    if let Some(declared) = declared_bytes {
        // Clamp the reserve: the declared count is untrusted, so never
        // pre-allocate the claimed buffer up front.
        output.reserve(declared.min(INITIAL_OUTPUT_RESERVE));
    }
    let mut total_samples_decoded: u64 = 0;

    while pos < input.len()
        && (info.total_samples == 0 || total_samples_decoded < info.total_samples)
    {
        let mut reader = BitReader::new(&input[pos..]);

        let remaining = max_output.map(|max| max.saturating_sub(output.len()));
        let frame_result =
            frame::decode_frame_with_limit(&mut reader, &info, remaining.unwrap_or(usize::MAX));

        match frame_result {
            Ok((audio_frame, consumed)) => {
                // The frame-level check already validated this bound;
                // re-check against the cap before writing so the output
                // buffer can never grow past it.
                if let Some(max) = max_output {
                    let frame_bytes = audio_frame
                        .block_size
                        .saturating_mul(usize::from(channels))
                        .saturating_mul(bytes_per_sample);
                    if output.len().saturating_add(frame_bytes) > max {
                        return Err(format!("FLAC output exceeds the {max}-byte limit"));
                    }
                }
                // Interleave channel data into output.
                write_interleaved(
                    &mut output,
                    &audio_frame,
                    channels as usize,
                    bytes_per_sample,
                );
                total_samples_decoded += audio_frame.block_size as u64;
                pos += consumed;
            }
            Err(frame::FrameDecodeError::OutputLimit(msg)) => {
                // A bounded decode must abort on the ceiling rather than
                // treat the frame as trailing padding and return a
                // partial output.
                return Err(msg);
            }
            Err(frame::FrameDecodeError::Malformed(e)) => {
                // A stream that declares more samples than were decoded is
                // truncated or corrupt — surface the error instead of
                // silently returning a partial PCM buffer. Otherwise the
                // remaining bytes may be trailing padding.
                let truncated =
                    info.total_samples > 0 && total_samples_decoded < info.total_samples;
                if truncated || total_samples_decoded == 0 {
                    return Err(format!("frame decode error at offset {pos}: {e}"));
                }
                break;
            }
        }
    }

    Ok(output)
}

/// Interleave one frame's channel samples into the little-endian PCM
/// output buffer. Stereo 16-bit gets a tight loop; other layouts use
/// the generic per-sample writer.
fn write_interleaved(
    output: &mut Vec<u8>,
    audio_frame: &frame::AudioFrame,
    channels: usize,
    bytes_per_sample: usize,
) {
    if channels == 2 && audio_frame.channels.len() == 2 {
        let ch0 = &audio_frame.channels[0];
        let ch1 = &audio_frame.channels[1];
        let n = audio_frame.block_size.min(ch0.len()).min(ch1.len());
        match bytes_per_sample {
            1 => {
                for (&l, &r) in ch0[..n].iter().zip(&ch1[..n]) {
                    output.push(l as u8);
                    output.push(r as u8);
                }
                return;
            }
            2 => {
                output.reserve(n * 4);
                let start = output.len();
                output.resize(start + n * 4, 0);
                for (d, (&l, &r)) in output[start..]
                    .chunks_exact_mut(4)
                    .zip(ch0[..n].iter().zip(&ch1[..n]))
                {
                    let val = u32::from(l as u16) | (u32::from(r as u16) << 16);
                    let d: &mut [u8; 4] = d.try_into().unwrap();
                    *d = val.to_le_bytes();
                }
                return;
            }
            _ => {}
        }
    }
    if channels == 1 && audio_frame.channels.len() == 1 && bytes_per_sample == 2 {
        let ch0 = &audio_frame.channels[0];
        let n = audio_frame.block_size.min(ch0.len());
        output.reserve(n * 2);
        let start = output.len();
        output.resize(start + n * 2, 0);
        for (d, &s) in output[start..].chunks_exact_mut(2).zip(&ch0[..n]) {
            let d: &mut [u8; 2] = d.try_into().unwrap();
            *d = (s as u16).to_le_bytes();
        }
        return;
    }
    for sample_idx in 0..audio_frame.block_size {
        for ch in 0..channels {
            if ch < audio_frame.channels.len() && sample_idx < audio_frame.channels[ch].len() {
                let sample = audio_frame.channels[ch][sample_idx];
                write_sample(output, sample, bytes_per_sample);
            }
        }
    }
}

/// Write a sample value as `bytes_per_sample` bytes, little-endian.
fn write_sample(out: &mut Vec<u8>, value: i32, bytes_per_sample: usize) {
    let unsigned = value as u32;
    match bytes_per_sample {
        1 => out.push(unsigned as u8),
        2 => out.extend_from_slice(&(unsigned as u16).to_le_bytes()),
        3 => {
            out.push(unsigned as u8);
            out.push((unsigned >> 8) as u8);
            out.push((unsigned >> 16) as u8);
        }
        4 => out.extend_from_slice(&unsigned.to_le_bytes()),
        _ => out.extend_from_slice(&unsigned.to_le_bytes()[..bytes_per_sample]),
    }
}

/// Check whether `input` starts with the FLAC magic bytes.
#[must_use]
pub fn is_flac_stream(input: &[u8]) -> bool {
    input.len() >= 4 && &input[..4] == b"fLaC"
}
