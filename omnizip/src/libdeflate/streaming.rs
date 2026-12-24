//! Streaming raw DEFLATE decoder (omnizip-rs #895): incremental RFC 1951
//! decoding built on [`RawDeflateDecoder`].
//!
//! Lives under `libdeflate` so feature sets that enable `zip`/`archive_core`
//! without the `deflate` feature (which pulls in this crate's wrapper) still
//! get streaming DEFLATE entry support.

#![forbid(unsafe_code)]

use crate::codecs::{CodecId, OmnizipError, StreamingDecoder};
use crate::libdeflate::inflate::RawDeflateDecoder;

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
