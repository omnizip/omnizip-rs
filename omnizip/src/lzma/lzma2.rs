//! LZMA2 chunk decoder — drives [`omnizip::lzma::decoder::Lzma1Decoder`] with
//! state persistence across chunks.
//!
//! LZMA2 container format (XZ Utils `lzma2_decoder.c`):
//!
//! ```text
//! control  meaning
//! -------  -----------------------------------------------------------
//! 0x00     end of LZMA2 stream
//! 0x01     uncompressed chunk, reset dictionary
//! 0x02     uncompressed chunk, no reset
//! 0x80-FF  LZMA-compressed chunk:
//!            bits 5-6: reset state level
//!              0 = no reset (state persists from previous chunk)
//!              1 = reset state (models + rep distances)
//!              2 = reset state + read properties (lc/lp/pb)
//!              3 = reset state + read properties + reset dictionary
//!            bits 0-4: high 5 bits of uncompressed size
//! ```
//!
//! ## State persistence
//!
//! The LZMA1 decoder's probability models and rep distances persist
//! across "no reset" chunks (bits 5-6 = 0). The `Lzma1Decoder` is
//! owned by the LZMA2 decoder and reused across chunks; only the
//! range coder is recreated per chunk (every LZMA2 chunk has its own
//! range-coder initialisation).

#![forbid(unsafe_code)]
// `decode_lzma2_stream` is a single-pass state machine over chunk
// control bytes; splitting it would scatter the reset-level dispatch.
#![allow(clippy::too_many_lines)]

use crate::lzma::decoder::Lzma1Decoder;
use crate::lzma::LzmaError;

/// Decode an LZMA2 dictionary-size property byte to a dictionary
/// size in bytes. Returns `None` for the reserved codes 41..=255.
/// Code 40 denotes the maximum dictionary size (4 GiB − 1).
#[must_use]
pub fn lzma2_dict_size_from_prop(prop: u8) -> Option<u32> {
    if prop > 40 {
        return None;
    }
    if prop == 40 {
        return Some(u32::MAX);
    }
    let base = 2u32 | u32::from(prop & 1);
    Some(base << (u32::from(prop / 2) + 11))
}

/// Encode a dictionary size in bytes as the LZMA2 property byte:
/// the smallest code whose decoded dictionary is at least
/// `dict_size`, capped at code 40 (4 GiB − 1).
#[must_use]
pub fn lzma2_dict_size_to_prop(dict_size: u32) -> u8 {
    (0..=40u8)
        .find(|&prop| lzma2_dict_size_from_prop(prop).is_some_and(|sz| sz >= dict_size))
        .unwrap_or(40)
}

/// Decode a complete LZMA2 stream. Returns the decoded bytes and the
/// number of input bytes consumed.
///
/// # Errors
///
/// Returns [`LzmaError::Corrupt`] on truncation, invalid control
/// bytes, or any underlying LZMA1 decode error.
#[allow(clippy::similar_names)]
pub fn decode_lzma2_stream(input: &[u8]) -> Result<(Vec<u8>, usize), LzmaError> {
    decode_lzma2_stream_with_dict(input, 1 << 24)
}

/// Decode a complete LZMA2 stream with an explicit declared dictionary
/// size (the XZ filter property / standalone property byte / 7z coder
/// property). Match distances outside the retained window are corrupt.
///
/// # Errors
///
/// Returns [`LzmaError::Corrupt`] on truncation, invalid control
/// bytes, an out-of-window match distance, or any underlying LZMA1
/// decode error.
pub fn decode_lzma2_stream_with_dict(
    input: &[u8],
    dict_size: u32,
) -> Result<(Vec<u8>, usize), LzmaError> {
    let (output, consumed, _seed_len) = decode_lzma2_stream_seeded(input, dict_size, &[], None)?;
    Ok((output, consumed))
}

/// Decode a complete LZMA2 stream, refusing to produce more than
/// `max_output` decoded bytes. Each chunk's declared uncompressed
/// size is checked BEFORE the chunk is decoded, so a decompression
/// bomb is rejected without allocating its output.
///
/// # Errors
///
/// [`LzmaError::Corrupt`] on a malformed stream or when the output
/// would exceed `max_output`.
pub fn decode_lzma2_stream_with_limit(
    input: &[u8],
    dict_size: u32,
    max_output: usize,
) -> Result<(Vec<u8>, usize), LzmaError> {
    let (output, consumed, _seed_len) =
        decode_lzma2_stream_seeded(input, dict_size, &[], Some(max_output))?;
    Ok((output, consumed))
}

/// Decode a complete LZMA2 stream warm-started from the preset
/// dictionary `prefix`, refusing to produce more than `max_output`
/// newly decoded bytes.
///
/// This is the bounded counterpart of
/// [`decode_lzma2_stream_with_prefix`]. Every chunk's declared
/// uncompressed size is checked before the chunk is decoded; the cap
/// applies to decoded bytes only (the prefix is history, not output).
///
/// # Errors
///
/// Returns [`LzmaError::Corrupt`] on a malformed stream or when the
/// output would exceed `max_output`.
pub fn decode_lzma2_stream_with_prefix_limit(
    input: &[u8],
    dict_size: u32,
    prefix: &[u8],
    max_output: usize,
) -> Result<(Vec<u8>, usize), LzmaError> {
    let (output, consumed, seed_len) =
        decode_lzma2_stream_seeded(input, dict_size, prefix, Some(max_output))?;
    Ok((output[seed_len..].to_vec(), consumed))
}

/// Decode a raw LZMA2 stream that was warm-started from the preset
/// dictionary `prefix` (liblzma's `lzma_options_lzma.preset_dict`
/// semantics).
///
/// Only the last `dict_size` bytes of `prefix` take part in the decode
/// (the tail rule of the reference implementation), and stream
/// positions — which select the `pb` position state and the `lp`
/// literal context — count from the start of that kept prefix tail, so
/// a decoder must know the same prefix the encoder used. Returns the
/// newly decoded bytes (the prefix is history, not output) and the
/// number of input bytes consumed.
///
/// Unlike [`decode_lzma2_stream_with_dict`], the first chunk may be a
/// reset-level-2 chunk (new properties, dictionary — the preset prefix
/// — kept) or an uncompressed `0x02` chunk; a reset-level-3 chunk or
/// an uncompressed `0x01` chunk discards the preset dictionary exactly
/// as the reference does.
///
/// # Errors
///
/// Returns [`LzmaError::Corrupt`] on truncation, invalid control
/// bytes, an out-of-window match distance, or any underlying LZMA1
/// decode error.
#[allow(clippy::similar_names)]
pub fn decode_lzma2_stream_with_prefix(
    input: &[u8],
    dict_size: u32,
    prefix: &[u8],
) -> Result<(Vec<u8>, usize), LzmaError> {
    let (output, consumed, seed_len) = decode_lzma2_stream_seeded(input, dict_size, prefix, None)?;
    Ok((output[seed_len..].to_vec(), consumed))
}

/// Shared decoder body: `output` starts seeded with the kept preset
/// dictionary tail; `seed_len` tracks how many leading bytes of
/// `output` are dict history rather than decoded data. When
/// `max_output` is set, a chunk whose declared uncompressed size would
/// push the decoded length past the cap is rejected before decoding.
#[allow(clippy::similar_names, clippy::too_many_lines)]
fn decode_lzma2_stream_seeded(
    input: &[u8],
    dict_size: u32,
    prefix: &[u8],
    max_output: Option<usize>,
) -> Result<(Vec<u8>, usize, usize), LzmaError> {
    let keep = prefix.len().min(dict_size as usize);
    let mut output = prefix[prefix.len() - keep..].to_vec();
    let mut seed_len = keep;
    let seeded = keep > 0;
    let mut cursor = 0usize;
    let mut decoder: Option<Lzma1Decoder> = None;
    let mut lc: u32 = 3;
    let mut lp: u32 = 0;
    let mut pb: u32 = 2;

    let mut first_chunk = true;
    // Properties are established only by reset-level-2/3 LZMA chunks
    // and FORGOTTEN after any uncompressed chunk (the dictionary and
    // LZMA state are gone; liblzma demands new properties before the
    // next state-reset-without-props chunk — xz-utils bad-1-lzma2-4
    // and bad-1-lzma2-8 pin this).
    let mut props_established = false;
    loop {
        if cursor >= input.len() {
            return Err(LzmaError::Corrupt {
                reason: "LZMA2 stream truncated: missing control byte (unexpected end of stream)"
                    .into(),
            });
        }
        let control = input[cursor];
        cursor += 1;

        if control == 0 {
            break;
        }

        // The FIRST chunk of a block must reset the dictionary:
        // uncompressed control 0x01, or an LZMA control in
        // 0xE0..=0xFF (bits 5-6 = 11: state + props + DICT reset;
        // 0x80..=0x9F is the NO-reset continuation band). Anything
        // else leaves the dictionary state undefined (liblzma rejects
        // these; the xz-utils bad corpus pins the uncompressed
        // variant as bad-1-lzma2-1).
        //
        // With a preset dictionary (liblzma's `preset_dict`) the
        // dictionary is NOT "undefined" at stream start — it is the
        // kept prefix tail — so the reference decoder also accepts a
        // reset-level-2 chunk (new props, no dict reset) and an
        // uncompressed `0x02` chunk first. A reset-level-3 chunk or an
        // uncompressed `0x01` chunk drops the preset dictionary.
        if first_chunk {
            let allowed = if seeded {
                control == 0x01 || control == 0x02 || control >= 0xC0
            } else {
                control == 0x01 || control >= 0xE0
            };
            if !allowed {
                return Err(LzmaError::Corrupt {
                    reason: format!(
                        "LZMA2 first chunk control 0x{control:02X} does not reset the dictionary"
                    ),
                });
            }
        }
        first_chunk = false;

        if control <= 2 {
            // Uncompressed chunk. Control 0x01 resets the dictionary —
            // for a seeded stream that discards the preset prefix.
            let dict_reset = control == 0x01;
            if cursor + 2 > input.len() {
                return Err(LzmaError::Corrupt {
                    reason: "LZMA2 uncompressed chunk truncated".into(),
                });
            }
            let raw_size = u16::from_be_bytes([input[cursor], input[cursor + 1]]);
            cursor += 2;
            let size = usize::from(raw_size) + 1;
            if cursor + size > input.len() {
                return Err(LzmaError::Corrupt {
                    reason: format!(
                        "LZMA2 uncompressed chunk needs {size} bytes, got {}",
                        input.len() - cursor
                    ),
                });
            }
            // In a seeded stream a dictionary reset (0x01) discards the
            // preset prefix exactly like a reset-level-3 chunk.
            if dict_reset && seeded {
                output.clear();
                seed_len = 0;
            }
            check_output_limit(max_output, output.len().saturating_sub(seed_len), size)?;
            output.extend_from_slice(&input[cursor..cursor + size]);
            cursor += size;
            props_established = false;
            continue;
        }

        if control < 0x80 {
            return Err(LzmaError::Corrupt {
                reason: format!("LZMA2 reserved control byte 0x{control:02X}"),
            });
        }

        // LZMA-compressed chunk (control >= 0x80).
        // Bits 5-6: reset level (0=none, 1=state, 2=state+props, 3=state+props+dict)
        let reset_level = (control >> 5) & 3;

        // Per XZ spec: the uncompressed size's high 5 bits come from
        // the control byte (bits 0-4); the low 16 bits come from the
        // next 2 bytes (big-endian). Total: 21 bits.
        if cursor + 4 > input.len() {
            return Err(LzmaError::Corrupt {
                reason: "LZMA2 compressed chunk header truncated".into(),
            });
        }
        let size_high = u32::from(control & 0x1F);
        let size_low = u32::from(u16::from_be_bytes([input[cursor], input[cursor + 1]]));
        let uncompressed_size = u64::from((size_high << 16) | size_low) + 1;
        let compressed_size =
            usize::from(u16::from_be_bytes([input[cursor + 2], input[cursor + 3]])) + 1;
        cursor += 4;

        // A state reset (level 1) or a plain continuation (level 0)
        // needs known properties.
        if reset_level < 2 && !props_established {
            return Err(LzmaError::Corrupt {
                reason: "LZMA2 chunk resets state without established properties".into(),
            });
        }

        // Read new properties if reset level >= 2.
        if reset_level >= 2 {
            if cursor >= input.len() {
                return Err(LzmaError::Corrupt {
                    reason: "LZMA2 properties byte truncated".into(),
                });
            }
            let props = u32::from(input[cursor]);
            cursor += 1;
            let pb_in = props / (9 * 5);
            let remainder = props - (pb_in * 9 * 5);
            // LZMA properties decode: `lc`, `lp`, `pb` are domain names
            // shared with the outer state, so they intentionally repeat.
            let lp_in = remainder / 9;
            let lc_in = remainder - (lp_in * 9);
            if lc_in > 8 || lp_in > 4 || pb_in > 4 || lc_in + lp_in > 4 {
                return Err(LzmaError::Corrupt {
                    reason: format!("invalid LZMA2 properties lc={lc_in} lp={lp_in} pb={pb_in}"),
                });
            }
            lc = lc_in;
            lp = lp_in;
            pb = pb_in;
            props_established = true;
        }

        if cursor + compressed_size > input.len() {
            return Err(LzmaError::Corrupt {
                reason: format!(
                    "LZMA2 compressed chunk needs {compressed_size} bytes, got {}",
                    input.len() - cursor
                ),
            });
        }
        let chunk_data = &input[cursor..cursor + compressed_size];
        cursor += compressed_size;

        // LZMA2 chunks declare their exact uncompressed size: an
        // LZMA-level end-of-payload marker inside one is corrupt
        // (xz-utils bad-1-lzma2-7). Reject an over-budget chunk
        // BEFORE decoding: the declared size is exact, so this bounds
        // allocation for decompression bombs.
        let base_len = if reset_level == 3 {
            0
        } else {
            output.len().saturating_sub(seed_len)
        };
        check_output_limit(
            max_output,
            base_len,
            usize::try_from(uncompressed_size).unwrap_or(usize::MAX),
        )?;
        // Manage decoder state based on reset level.
        match reset_level {
            0 => {
                // No reset — reuse existing decoder. The first chunk
                // MUST have reset_level >= 1 per the spec; if we see
                // level 0 without a prior decoder, treat as corrupt.
                let d = decoder.as_mut().ok_or_else(|| LzmaError::Corrupt {
                    reason: "LZMA2 first chunk must reset state (level >= 1)".into(),
                })?;
                let consumed = d.decode_continuation_with_consumed(
                    chunk_data,
                    &mut output,
                    uncompressed_size,
                )?;
                check_chunk_fully_consumed(consumed, compressed_size)?;
            }
            1 => {
                // Reset state (models + rep distances), keep lc/lp/pb.
                let d = decoder.get_or_insert_with(|| Lzma1Decoder::new(lc, lp, pb, dict_size));
                d.reset_state();
                let consumed = d.decode_continuation_with_consumed(
                    chunk_data,
                    &mut output,
                    uncompressed_size,
                )?;
                check_chunk_fully_consumed(consumed, compressed_size)?;
            }
            2 | 3 => {
                // Reset state + new properties. Recreate the decoder.
                if reset_level == 3 {
                    // Full dictionary reset — clear output (and, for a
                    // seeded stream, drop the preset prefix).
                    output.clear();
                    seed_len = 0;
                }
                let mut d = Lzma1Decoder::new(lc, lp, pb, dict_size);
                d.reset_state();
                let consumed = d.decode_continuation_with_consumed(
                    chunk_data,
                    &mut output,
                    uncompressed_size,
                )?;
                check_chunk_fully_consumed(consumed, compressed_size)?;
                decoder = Some(d);
            }
            _ => unreachable!("reset_level is masked to 2 bits"),
        }
    }

    Ok((output, cursor, seed_len))
}

/// Reject a chunk whose declared output would push the decoded length
/// past the configured cap.
fn check_output_limit(
    max_output: Option<usize>,
    current: usize,
    additional: usize,
) -> Result<(), LzmaError> {
    if let Some(cap) = max_output {
        if current.saturating_add(additional) > cap {
            return Err(LzmaError::Corrupt {
                reason: format!(
                    "LZMA2 output would reach {} bytes, over the {cap}-byte limit",
                    current.saturating_add(additional)
                ),
            });
        }
    }
    Ok(())
}

/// A size-delimited LZMA2 chunk must consume its compressed bytes
/// exactly (liblzma's driver requires compressed_size == 0 after the
/// LZMA decoder finishes, with a one-byte overread allowance). Our
/// range coder's final pending normalize leaves it at most ONE byte
/// behind the reference at chunk end, so the equivalent bound here is
/// leftover <= 1; the xz-utils corpus pins both sides: every good
/// file leaves 0-1, and bad-1-lzma2-7's LZMA-level EOPM leaves 5.
fn check_chunk_fully_consumed(consumed: usize, compressed_size: usize) -> Result<(), LzmaError> {
    let leftover = compressed_size.saturating_sub(consumed);
    if leftover > 1 {
        return Err(LzmaError::Corrupt {
            reason: format!("LZMA2 chunk has {leftover} unconsumed compressed byte(s)"),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_stream_returns_empty() {
        let (out, consumed) = decode_lzma2_stream(&[0x00]).expect("decode");
        assert!(out.is_empty());
        assert_eq!(consumed, 1);
    }

    #[test]
    fn truncated_stream_errors() {
        assert!(decode_lzma2_stream(&[]).is_err());
    }

    #[test]
    fn unknown_control_byte_errors() {
        assert!(decode_lzma2_stream(&[0x03]).is_err());
        assert!(decode_lzma2_stream(&[0x40]).is_err());
        assert!(decode_lzma2_stream(&[0x7F]).is_err());
    }

    #[test]
    fn uncompressed_chunk_decodes() {
        let mut stream = vec![0x01, 0x00, 0x04];
        stream.extend_from_slice(b"Hello");
        stream.push(0x00);
        let (out, consumed) = decode_lzma2_stream(&stream).expect("decode");
        assert_eq!(out, b"Hello");
        assert_eq!(consumed, stream.len());
    }

    #[test]
    fn dict_property_round_trips() {
        assert_eq!(lzma2_dict_size_from_prop(0), Some(4096));
        assert_eq!(lzma2_dict_size_from_prop(1), Some(6144));
        assert_eq!(lzma2_dict_size_from_prop(24), Some(1 << 24));
        assert_eq!(lzma2_dict_size_from_prop(26), Some(32 * 1024 * 1024));
        assert_eq!(lzma2_dict_size_from_prop(40), Some(u32::MAX));
        assert_eq!(lzma2_dict_size_from_prop(41), None);
        assert_eq!(lzma2_dict_size_from_prop(255), None);

        assert_eq!(lzma2_dict_size_to_prop(4096), 0);
        assert_eq!(lzma2_dict_size_to_prop(4097), 1);
        assert_eq!(lzma2_dict_size_to_prop(1 << 24), 24);
        assert_eq!(lzma2_dict_size_to_prop(32 * 1024 * 1024), 26);
        assert_eq!(lzma2_dict_size_to_prop(u32::MAX), 40);
        for prop in 0..=40u8 {
            let size = lzma2_dict_size_from_prop(prop).expect("valid prop");
            assert_eq!(lzma2_dict_size_to_prop(size), prop);
        }
    }
}
