//! Streaming deflate decoder (omnizip-rs #712).
//!
//! Handles the concatenated zlib-framed form the crate's
//! [`streaming_encoder`] emits (one independent member per chunk),
//! emitting each member's plaintext the moment that member's last
//! byte arrives. Raw DEFLATE has no resync framing, so the walk
//! relies on `inflate_with_consumed` reporting each member's byte
//! count.
//!
//! [`streaming_encoder`]: omnizip::deflate::streaming_encoder

#![forbid(unsafe_code)]

use crate::codecs::{CodecId, OmnizipError, StreamingDecoder};

use crate::libdeflate::inflate::{inflate_with_consumed, RawDeflateDecoder};

/// Streaming raw RFC 1951 DEFLATE decoder: accepts compressed chunks of any
/// size and emits decoded bytes incrementally with bounded state (32 KiB
/// history window). Bytes after the final block are ignored.
pub struct RawDeflateStreamingDecoder {
    decoder: RawDeflateDecoder,
    pending: Vec<u8>,
}

impl RawDeflateStreamingDecoder {
    /// Construct a fresh raw-DEFLATE streaming decoder.
    #[must_use]
    pub fn new() -> Self {
        Self {
            decoder: RawDeflateDecoder::new(),
            pending: Vec::new(),
        }
    }

    /// Whether the final block has been fully decoded.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.decoder.is_finished()
    }
}

impl Default for RawDeflateStreamingDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamingDecoder for RawDeflateStreamingDecoder {
    fn write(&mut self, input: &[u8]) -> Result<Vec<u8>, OmnizipError> {
        if self.decoder.is_finished() {
            return Ok(Vec::new());
        }
        self.pending.extend_from_slice(input);
        let mut out = Vec::new();
        let mut chunk = vec![0u8; 32 * 1024];
        loop {
            let progress = self
                .decoder
                .decode(&self.pending, &mut chunk)
                .map_err(|e| OmnizipError::DecodeFailed {
                    codec: CodecId::DEFLATE,
                    reason: e.to_string(),
                })?;
            if progress.bytes_written > 0 {
                out.extend_from_slice(&chunk[..progress.bytes_written]);
            }
            if progress.bytes_consumed > 0 {
                self.pending.drain(..progress.bytes_consumed);
            }
            if self.decoder.is_finished() {
                self.pending.clear();
                break;
            }
            if progress.bytes_consumed == 0 && progress.bytes_written == 0 {
                break;
            }
        }
        Ok(out)
    }

    fn finish(self) -> Result<Vec<u8>, OmnizipError> {
        if self.decoder.is_finished() {
            Ok(Vec::new())
        } else {
            Err(OmnizipError::DecodeFailed {
                codec: CodecId::DEFLATE,
                reason: "unexpected end of DEFLATE input".into(),
            })
        }
    }
}

/// [`std::io::Read`] adapter over a raw-DEFLATE compressed source.
pub type RawDeflateReader<R> = crate::codecs::DecoderReader<R, RawDeflateStreamingDecoder>;

/// Wrap a compressed `Read` source in incremental raw-DEFLATE decoding.
#[must_use]
pub fn raw_deflate_reader<R: std::io::Read>(reader: R) -> RawDeflateReader<R> {
    crate::codecs::DecoderReader::new(reader, RawDeflateStreamingDecoder::new())
}

/// Streaming deflate decoder with per-member incremental emission.
pub struct DeflateStreamingDecoder {
    buf: Vec<u8>,
    finished: bool,
}

impl DeflateStreamingDecoder {
    /// Construct a fresh streaming decoder.
    #[must_use]
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            finished: false,
        }
    }
}

impl Default for DeflateStreamingDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamingDecoder for DeflateStreamingDecoder {
    fn write(&mut self, input: &[u8]) -> Result<Vec<u8>, OmnizipError> {
        if self.finished {
            return Err(OmnizipError::DecodeFailed {
                codec: CodecId::DEFLATE,
                reason: "write after finish".into(),
            });
        }
        self.buf.extend_from_slice(input);
        // Emit every member that inflates completely from the buffer.
        // An Err means "incomplete tail" or corruption — both defer to
        // `finish`, which decodes the remainder strictly.
        let mut out = Vec::new();
        loop {
            if self.buf.is_empty() {
                break;
            }
            let (header, trailer) = zlib_framing(&self.buf);
            if header + trailer > self.buf.len() {
                break; // too short to even hold framing — wait for more
            }
            let body = &self.buf[header..self.buf.len() - trailer];
            match inflate_with_consumed(body, body.len().saturating_mul(6)) {
                Ok((part, consumed)) => {
                    out.extend_from_slice(&part);
                    self.buf.drain(..header + consumed + trailer);
                }
                Err(_) => break,
            }
        }
        Ok(out)
    }

    fn finish(self) -> Result<Vec<u8>, OmnizipError> {
        let mut out = Vec::new();
        let mut rest = self.buf.as_slice();
        while !rest.is_empty() {
            // Each member from `DeflateCodec::compress` is zlib-framed
            // (2-byte header + 4-byte adler32 trailer); raw members pass
            // through with no header/trailer adjustment.
            let (header, trailer) = zlib_framing(rest);
            if header + trailer > rest.len() {
                return Err(OmnizipError::DecodeFailed {
                    codec: CodecId::DEFLATE,
                    reason: "member shorter than its zlib framing".into(),
                });
            }
            let body = &rest[header..rest.len() - trailer];
            let (part, consumed) = inflate_with_consumed(body, body.len().saturating_mul(6))
                .map_err(|e| OmnizipError::DecodeFailed {
                    codec: CodecId::DEFLATE,
                    reason: e.to_string(),
                })?;
            if consumed == 0 {
                return Err(OmnizipError::DecodeFailed {
                    codec: CodecId::DEFLATE,
                    reason: "inflate consumed nothing".into(),
                });
            }
            out.extend_from_slice(&part);
            rest = &rest[header + consumed + trailer..];
        }
        Ok(out)
    }
}

/// Detect zlib framing at the member head: returns `(header, trailer)`
/// byte counts. Mirrors `omnizip::libdeflate`'s `strip_zlib_wrapper`
/// detection (CM=8, CINFO≤7, CMF·256+FLG ≡ 0 mod 31).
fn zlib_framing(data: &[u8]) -> (usize, usize) {
    if data.len() >= 6 {
        let cmf = data[0];
        let flg = data[1];
        if cmf & 0x0F == 8
            && (cmf >> 4) & 0x0F <= 7
            && (u16::from(cmf) * 256 + u16::from(flg)) % 31 == 0
        {
            return (2, 4);
        }
    }
    (0, 0)
}

#[cfg(test)]
mod tests {
    use super::{raw_deflate_reader, DeflateStreamingDecoder, RawDeflateStreamingDecoder};
    use crate::codecs::level::CompressionLevel;
    use crate::codecs::streaming::{StreamingDecoder, StreamingEncoder};
    use crate::codecs::Codec;
    use crate::deflate::streaming_encoder;
    use crate::deflate::DeflateCodec;
    use std::io::Read;

    #[test]
    fn round_trips_the_streaming_encoders_concat_output() {
        let input: Vec<u8> = (0..30_000u32).map(|i| (i % 249) as u8).collect();
        let mut e = streaming_encoder(CompressionLevel::default(), 8192);
        e.write(&input).unwrap();
        let compressed = e.finish().unwrap();

        let mut d = DeflateStreamingDecoder::new();
        let mut got = Vec::new();
        let mut i = 0;
        while i < compressed.len() {
            let n = 89.min(compressed.len() - i);
            got.extend_from_slice(&d.write(&compressed[i..i + n]).unwrap());
            i += n;
        }
        got.extend_from_slice(&d.finish().unwrap());
        assert_eq!(got, input);
    }

    #[test]
    fn matches_one_shot_round_trip() {
        let input: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        let compressed = DeflateCodec
            .compress(&input, CompressionLevel::default())
            .unwrap();
        let mut d = DeflateStreamingDecoder::new();
        let mut got = Vec::new();
        got.extend_from_slice(&d.write(&compressed[..compressed.len() / 2]).unwrap());
        got.extend_from_slice(&d.write(&compressed[compressed.len() / 2..]).unwrap());
        got.extend_from_slice(&d.finish().unwrap());
        assert_eq!(got, input);
    }

    #[test]
    fn emits_each_member_as_its_last_byte_arrives() {
        let m1 = DeflateCodec
            .compress(b"first member payload", CompressionLevel::default())
            .unwrap();
        let m2 = DeflateCodec
            .compress(b"second member payload", CompressionLevel::default())
            .unwrap();
        let mut d = DeflateStreamingDecoder::new();

        let out = d.write(&m1).unwrap();
        assert_eq!(
            out, b"first member payload",
            "member 1 not emitted on completion"
        );

        let mid = m2.len() / 2;
        assert!(d.write(&m2[..mid]).unwrap().is_empty());
        let out = d.write(&m2[mid..]).unwrap();
        assert_eq!(out, b"second member payload");
        assert!(d.finish().unwrap().is_empty());
    }

    #[test]
    fn truncated_stream_is_an_error_on_finish() {
        let input: Vec<u8> = (0..20_000u32).map(|i| (i % 249) as u8).collect();
        let compressed = DeflateCodec
            .compress(&input, CompressionLevel::default())
            .unwrap();
        let cut = compressed.len() - 2;
        let mut d = DeflateStreamingDecoder::new();
        d.write(&compressed[..cut]).unwrap();
        assert!(d.finish().is_err());
    }

    fn raw_deflate(data: &[u8]) -> Vec<u8> {
        match crate::libdeflate::deflate_dynamic::deflate_dynamic_huffman(data).unwrap() {
            Some(body) => body,
            None => crate::libdeflate::deflate::deflate_stored(data).unwrap(),
        }
    }

    fn decode_in_chunks(compressed: &[u8], chunk: usize) -> Vec<u8> {
        let mut d = RawDeflateStreamingDecoder::new();
        let mut got = Vec::new();
        let mut i = 0;
        while i < compressed.len() {
            let n = chunk.min(compressed.len() - i);
            got.extend_from_slice(&d.write(&compressed[i..i + n]).unwrap());
            i += n;
        }
        got.extend_from_slice(&d.finish().unwrap());
        got
    }

    #[test]
    fn raw_streaming_decoder_handles_arbitrary_chunk_boundaries() {
        let input: Vec<u8> = (0..50_000u32)
            .map(|i| ((i * 7 + i / 13) % 251) as u8)
            .collect();
        let compressed = raw_deflate(&input);
        for chunk in [1usize, 3, 17, 4096] {
            assert_eq!(
                decode_in_chunks(&compressed, chunk),
                input,
                "chunk size {chunk}"
            );
        }
    }

    #[test]
    fn raw_streaming_decoder_handles_stored_blocks() {
        let input: Vec<u8> = (0..10_000u32).map(|i| (i * 37 % 251) as u8).collect();
        let stored = crate::libdeflate::deflate::deflate_stored(&input).unwrap();
        assert_eq!(decode_in_chunks(&stored, 5), input);
    }

    #[test]
    fn raw_streaming_decoder_reports_truncation() {
        let input: Vec<u8> = (0..20_000u32).map(|i| (i % 249) as u8).collect();
        let compressed = raw_deflate(&input);
        let mut d = RawDeflateStreamingDecoder::new();
        let cut = compressed.len() / 2;
        d.write(&compressed[..cut]).unwrap();
        assert!(!d.is_finished());
        assert!(d.finish().is_err());
    }

    #[test]
    fn raw_deflate_reader_decodes_over_read() {
        let input: Vec<u8> = (0..30_000u32).map(|i| (i % 241) as u8).collect();
        let compressed = raw_deflate(&input);
        let mut r = raw_deflate_reader(std::io::Cursor::new(compressed));
        let mut out = Vec::new();
        let mut buf = [0u8; 13];
        loop {
            let n = r.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        assert_eq!(out, input);
    }
}
