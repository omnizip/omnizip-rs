//! Streaming LZFSE encode/decode.
//!
//! `LzfseStreamingEncoder` buffers plaintext to the same 1 MiB chunk
//! boundaries the one-shot encoder uses and emits LZFSE blocks as they
//! fill, so its output is byte-identical to [`compress`](super::compress)
//! regardless of how writes are partitioned.
//!
//! `LzfseStreamingDecoder` parses block framing incrementally and
//! decodes each complete block as soon as it arrives. A bounded
//! history window (262,144 bytes — the largest distance LZFSE can
//! encode) is retained so cross-block match back-references still
//! resolve.

#![forbid(unsafe_code)]

use super::decode::{block_prefix_len, decode_block_slice};
use super::encode::{append_eos, encode_chunk, CHUNK_SIZE};
use crate::codecs::{CodecId, DecoderReader, OmnizipError, StreamingDecoder, StreamingEncoder};

/// Maximum LZFSE match distance (the highest encodable D value,
/// 229372 + 32767). Cross-block matches can reach back this far, so
/// the streaming decoder keeps this many bytes of history.
const HISTORY_WINDOW: usize = 262_144;

/// Streaming LZFSE compressor.
#[derive(Default)]
pub struct LzfseStreamingEncoder {
    pending: Vec<u8>,
    out: Vec<u8>,
}

impl LzfseStreamingEncoder {
    /// Construct a streaming encoder.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Drain compressed bytes emitted so far.
    #[must_use]
    pub fn take_output(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.out)
    }
}

impl StreamingEncoder for LzfseStreamingEncoder {
    fn write(&mut self, input: &[u8]) -> Result<(), OmnizipError> {
        self.pending.extend_from_slice(input);
        while self.pending.len() >= CHUNK_SIZE {
            let chunk: Vec<u8> = self.pending.drain(..CHUNK_SIZE).collect();
            encode_chunk(&chunk, &mut self.out)?;
        }
        Ok(())
    }

    fn finish(mut self) -> Result<Vec<u8>, OmnizipError> {
        if !self.pending.is_empty() {
            let chunk = std::mem::take(&mut self.pending);
            encode_chunk(&chunk, &mut self.out)?;
        }
        append_eos(&mut self.out);
        Ok(self.out)
    }
}

/// Streaming LZFSE decompressor.
#[derive(Default)]
pub struct LzfseStreamingDecoder {
    pending: Vec<u8>,
    history: Vec<u8>,
    done: bool,
}

impl LzfseStreamingDecoder {
    /// Construct a streaming decoder.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn process(&mut self, new_bytes: &mut Vec<u8>) -> Result<(), OmnizipError> {
        loop {
            if self.done {
                self.pending.clear();
                break;
            }
            let total =
                block_prefix_len(&self.pending).map_err(|reason| OmnizipError::DecodeFailed {
                    codec: CodecId::LZFSE,
                    reason,
                })?;
            let Some(total) = total else { break };
            let mut work = std::mem::take(&mut self.history);
            let base_len = work.len();
            let decoded = decode_block_slice(&self.pending[..total], &mut work, None);
            match decoded {
                Ok(is_end) => {
                    self.pending.drain(..total);
                    if is_end {
                        self.done = true;
                        self.pending.clear();
                        self.history = work;
                        break;
                    }
                    new_bytes.extend_from_slice(&work[base_len..]);
                    if work.len() > HISTORY_WINDOW {
                        let drop = work.len() - HISTORY_WINDOW;
                        work.drain(..drop);
                    }
                    self.history = work;
                }
                Err(e) => {
                    self.history = work;
                    return Err(e);
                }
            }
        }
        Ok(())
    }
}

impl StreamingDecoder for LzfseStreamingDecoder {
    fn write(&mut self, input: &[u8]) -> Result<Vec<u8>, OmnizipError> {
        if self.done {
            return Ok(Vec::new());
        }
        self.pending.extend_from_slice(input);
        let mut out = Vec::new();
        self.process(&mut out)?;
        Ok(out)
    }

    fn finish(mut self) -> Result<Vec<u8>, OmnizipError> {
        let mut out = Vec::new();
        self.process(&mut out)?;
        if !self.done {
            return Err(OmnizipError::DecodeFailed {
                codec: CodecId::LZFSE,
                reason: "LZFSE stream ended without end-of-stream marker".into(),
            });
        }
        Ok(out)
    }
}

/// Reader adapter over [`LzfseStreamingDecoder`].
pub type LzfseReader<R> = DecoderReader<R, LzfseStreamingDecoder>;

/// Wrap a compressed [`std::io::Read`] source in an LZFSE reader.
pub fn reader<R: std::io::Read>(inner: R) -> LzfseReader<R> {
    DecoderReader::new(inner, LzfseStreamingDecoder::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lzfse::{compress, decompress};

    #[test]
    fn streaming_encode_matches_one_shot_for_any_partition() {
        let data: Vec<u8> = (0..200_000).map(|i| (i * 7 % 251) as u8).collect();
        let expected = compress(&data).unwrap();
        for chunk in [1usize, 7, 1000, 65_537, 200_000] {
            let mut enc = LzfseStreamingEncoder::new();
            for piece in data.chunks(chunk) {
                enc.write(piece).unwrap();
            }
            let got = enc.finish().unwrap();
            assert_eq!(got, expected, "write chunk {chunk}");
        }
    }

    #[test]
    fn streaming_encode_empty_matches_one_shot() {
        let enc = LzfseStreamingEncoder::new();
        assert_eq!(enc.finish().unwrap(), compress(&[]).unwrap());
    }

    #[test]
    fn streaming_decode_any_partition() {
        let mut data = Vec::new();
        for i in 0..3000 {
            data.extend_from_slice(
                format!("streaming block {i:05}: lorem ipsum dolor sit amet\n").as_bytes(),
            );
        }
        let compressed = compress(&data).unwrap();
        for chunk in [1usize, 3, 17, 512, 4096, 100_000] {
            let mut dec = LzfseStreamingDecoder::new();
            let mut out = Vec::new();
            for piece in compressed.chunks(chunk) {
                out.extend_from_slice(&dec.write(piece).unwrap());
            }
            out.extend_from_slice(&dec.finish().unwrap());
            assert_eq!(out, data, "read chunk {chunk}");
        }
        assert_eq!(decompress(&compressed).unwrap(), data);
    }

    #[test]
    fn streaming_decoder_rejects_truncated_stream() {
        let compressed = compress(&b"abc".repeat(100)).unwrap();
        let mut dec = LzfseStreamingDecoder::new();
        let _ = dec.write(&compressed[..compressed.len() - 5]).unwrap();
        assert!(dec.finish().is_err());
    }

    #[test]
    fn reader_adapter_round_trips() {
        use std::io::Read;
        let data = b"reader adapter payload ".repeat(500);
        let compressed = compress(&data).unwrap();
        let mut out = Vec::new();
        reader(std::io::Cursor::new(compressed))
            .read_to_end(&mut out)
            .unwrap();
        assert_eq!(out, data);
    }
}
