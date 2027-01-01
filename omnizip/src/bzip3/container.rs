//! bzip3 containers and streaming adapters.
//!
//! Two wire containers share the same block format:
//!
//! * **file format** — `BZ3v1` + `u32 block_size`, followed by chunks
//!   (`u32 compressed_size`, `u32 orig_size`, block payload). Emitted
//!   by the reference CLI and by [`crate::bzip3::Bzip3Codec`].
//! * **frame format** — `BZ3v1` + `u32 block_size` + `u32 block_count`,
//!   followed by the same chunks. Emitted by the reference
//!   `bz3_compress` API.
//!
//! All integers are little-endian.

use crate::codecs::{CodecId, CompressionLevel, OmnizipError, StreamingDecoder, StreamingEncoder};

use super::block::{decode_block, encode_block};
use super::{block_size_for_level, bz3_bound, MAX_BLOCK_SIZE, MIN_BLOCK_SIZE, SIGNATURE};

fn decode_err(reason: impl Into<String>) -> OmnizipError {
    OmnizipError::decode_failed(CodecId::BZIP3, reason)
}

fn encode_err(reason: impl Into<String>) -> OmnizipError {
    OmnizipError::encode_failed(CodecId::BZIP3, reason)
}

#[inline]
fn read_u32_at(data: &[u8], off: usize) -> Option<u32> {
    let bytes = data.get(off..off + 4)?;
    Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

#[inline]
fn validate_declared_block_size(block_size: usize) -> Result<(), OmnizipError> {
    if !(MIN_BLOCK_SIZE..=MAX_BLOCK_SIZE).contains(&block_size) {
        return Err(decode_err(format!(
            "declared block size {block_size} outside [{MIN_BLOCK_SIZE}, {MAX_BLOCK_SIZE}]"
        )));
    }
    Ok(())
}

#[inline]
fn check_output_limit(out_len: usize, add: usize, limit: usize) -> Result<usize, OmnizipError> {
    let next = out_len
        .checked_add(add)
        .ok_or_else(|| decode_err("decoded length overflow"))?;
    if next > limit {
        return Err(OmnizipError::LengthMismatch {
            codec: CodecId::BZIP3,
            expected: u32::try_from(limit).unwrap_or(u32::MAX),
            actual: next,
        });
    }
    Ok(next)
}

fn append_chunk(out: &mut Vec<u8>, chunk: &[u8], block_size: usize) -> Result<(), OmnizipError> {
    let block = encode_block(chunk, block_size)?;
    let compressed_size = u32::try_from(block.len()).map_err(|_| encode_err("block too large"))?;
    let orig_size = u32::try_from(chunk.len()).map_err(|_| encode_err("chunk too large"))?;
    out.extend_from_slice(&compressed_size.to_le_bytes());
    out.extend_from_slice(&orig_size.to_le_bytes());
    out.extend_from_slice(&block);
    Ok(())
}

/// Compress into the CLI-compatible file format with an explicit block
/// size (bytes, within 65 KiB..=511 MiB).
pub(crate) fn compress_file(input: &[u8], block_size: usize) -> Result<Vec<u8>, OmnizipError> {
    validate_declared_block_size(block_size).map_err(|_| {
        encode_err(format!(
            "block size {block_size} outside [{MIN_BLOCK_SIZE}, {MAX_BLOCK_SIZE}]"
        ))
    })?;
    let bs = u32::try_from(block_size).map_err(|_| encode_err("block size overflow"))?;
    let mut out = Vec::with_capacity(input.len() / 2 + 32);
    out.extend_from_slice(SIGNATURE);
    out.extend_from_slice(&bs.to_le_bytes());
    for chunk in input.chunks(block_size) {
        append_chunk(&mut out, chunk, block_size)?;
    }
    Ok(out)
}

/// Decompress the CLI-compatible file format.
///
/// `max_output` bounds the total decoded size (`usize::MAX` for no
/// explicit cap). Every per-block allocation is additionally bounded by
/// the chunk's declared `orig_size` and the stream's declared block
/// size.
pub(crate) fn decompress_file(input: &[u8], max_output: usize) -> Result<Vec<u8>, OmnizipError> {
    if input.len() < 9 {
        return Err(decode_err("truncated bzip3 file header"));
    }
    if &input[..5] != SIGNATURE {
        return Err(decode_err("invalid bzip3 signature"));
    }
    let block_size =
        read_u32_at(input, 5).ok_or_else(|| decode_err("missing block size"))? as usize;
    validate_declared_block_size(block_size)?;
    let bound = bz3_bound(block_size);
    let mut out: Vec<u8> = Vec::new();
    let mut pos = 9usize;
    while pos < input.len() {
        if input.len() - pos < 8 {
            return Err(decode_err("truncated chunk header"));
        }
        let compressed_size =
            read_u32_at(input, pos).ok_or_else(|| decode_err("missing compressed size"))? as usize;
        let orig_size = read_u32_at(input, pos + 4)
            .ok_or_else(|| decode_err("missing original size"))? as usize;
        pos += 8;
        if compressed_size > bound {
            return Err(decode_err("chunk compressed size exceeds block bound"));
        }
        if orig_size > block_size {
            return Err(decode_err("chunk original size exceeds block size"));
        }
        if input.len() - pos < compressed_size {
            return Err(decode_err("truncated chunk payload"));
        }
        let next_len = check_output_limit(out.len(), orig_size, max_output)?;
        let decoded = decode_block(&input[pos..pos + compressed_size], orig_size, block_size)?;
        if decoded.len() != orig_size {
            return Err(decode_err("decoded chunk length mismatch"));
        }
        out.reserve(next_len - out.len());
        out.extend_from_slice(&decoded);
        pos += compressed_size;
    }
    Ok(out)
}

/// Compress into the reference `bz3_compress` frame format.
///
/// Mirrors the reference clamps: when `block_size` exceeds the input
/// length it is replaced with `bz3_bound(input.len())`, and it is
/// raised to the 65 KiB minimum before validation.
pub(crate) fn compress_frame(input: &[u8], block_size: usize) -> Result<Vec<u8>, OmnizipError> {
    let mut bs = block_size;
    if bs > input.len() {
        bs = bz3_bound(input.len());
    }
    if bs <= MIN_BLOCK_SIZE {
        bs = MIN_BLOCK_SIZE;
    }
    if bs > MAX_BLOCK_SIZE {
        return Err(encode_err(format!(
            "frame block size {bs} exceeds maximum {MAX_BLOCK_SIZE}"
        )));
    }
    let n_blocks = if input.is_empty() {
        0u32
    } else {
        u32::try_from(input.len().div_ceil(bs)).map_err(|_| encode_err("too many blocks"))?
    };
    let mut out = Vec::with_capacity(input.len() / 2 + 32);
    out.extend_from_slice(SIGNATURE);
    out.extend_from_slice(&(bs as u32).to_le_bytes());
    out.extend_from_slice(&n_blocks.to_le_bytes());
    for chunk in input.chunks(bs) {
        append_chunk(&mut out, chunk, bs)?;
    }
    Ok(out)
}

/// Decompress the reference `bz3_compress` frame format.
pub(crate) fn decompress_frame(input: &[u8], max_output: usize) -> Result<Vec<u8>, OmnizipError> {
    if input.len() < 13 {
        return Err(decode_err("truncated bzip3 frame header"));
    }
    if &input[..5] != SIGNATURE {
        return Err(decode_err("invalid bzip3 signature"));
    }
    let block_size =
        read_u32_at(input, 5).ok_or_else(|| decode_err("missing block size"))? as usize;
    validate_declared_block_size(block_size)?;
    let n_blocks = read_u32_at(input, 9).ok_or_else(|| decode_err("missing block count"))?;
    let bound = bz3_bound(block_size);
    let mut out: Vec<u8> = Vec::new();
    let mut pos = 13usize;
    for _ in 0..n_blocks {
        if input.len() - pos < 8 {
            return Err(decode_err("truncated chunk header"));
        }
        let compressed_size =
            read_u32_at(input, pos).ok_or_else(|| decode_err("missing compressed size"))? as usize;
        let orig_size = read_u32_at(input, pos + 4)
            .ok_or_else(|| decode_err("missing original size"))? as usize;
        pos += 8;
        if compressed_size > bound {
            return Err(decode_err("chunk compressed size exceeds block bound"));
        }
        if orig_size > block_size {
            return Err(decode_err("chunk original size exceeds block size"));
        }
        if input.len() - pos < compressed_size {
            return Err(decode_err("truncated chunk payload"));
        }
        let next_len = check_output_limit(out.len(), orig_size, max_output)?;
        let decoded = decode_block(&input[pos..pos + compressed_size], orig_size, block_size)?;
        if decoded.len() != orig_size {
            return Err(decode_err("decoded chunk length mismatch"));
        }
        out.reserve(next_len - out.len());
        out.extend_from_slice(&decoded);
        pos += compressed_size;
    }
    if pos != input.len() {
        return Err(decode_err("trailing bytes after frame blocks"));
    }
    Ok(out)
}

/// Try the CLI file format first, then the frame format. Useful when
/// the producer is unknown; both containers are validated strictly.
pub(crate) fn decompress_auto(input: &[u8], max_output: usize) -> Result<Vec<u8>, OmnizipError> {
    match decompress_file(input, max_output) {
        Ok(out) => Ok(out),
        Err(file_err) => match decompress_frame(input, max_output) {
            Ok(out) => Ok(out),
            Err(_) => Err(file_err),
        },
    }
}

/// Streaming encoder emitting the CLI-compatible file format.
///
/// Output is byte-identical to [`crate::bzip3::compress_with_block_size`]
/// for the same block size and total input, regardless of how the input
/// is partitioned across [`StreamingEncoder::write`] calls.
pub struct Bzip3StreamingEncoder {
    block_size: usize,
    pending: Vec<u8>,
    output: Vec<u8>,
}

impl Bzip3StreamingEncoder {
    /// Create a streaming encoder for `level` (1..=9). Block size follows
    /// [`block_size_for_level`].
    ///
    /// # Errors
    ///
    /// Returns [`OmnizipError::LevelOutOfRange`] for levels outside 1..=9.
    pub fn new(level: CompressionLevel) -> Result<Self, OmnizipError> {
        let block_size = block_size_for_level(level)?;
        Self::with_block_size(block_size)
    }

    /// Create a streaming encoder with an explicit block size in bytes
    /// (65 KiB..=511 MiB).
    ///
    /// # Errors
    ///
    /// Returns an encode error when the block size is out of range.
    pub fn with_block_size(block_size: usize) -> Result<Self, OmnizipError> {
        validate_declared_block_size(block_size).map_err(|_| {
            encode_err(format!(
                "block size {block_size} outside [{MIN_BLOCK_SIZE}, {MAX_BLOCK_SIZE}]"
            ))
        })?;
        let mut output = Vec::new();
        output.extend_from_slice(SIGNATURE);
        output.extend_from_slice(&(block_size as u32).to_le_bytes());
        Ok(Self {
            block_size,
            pending: Vec::new(),
            output,
        })
    }

    fn flush_chunk(&mut self, chunk: &[u8]) -> Result<(), OmnizipError> {
        append_chunk(&mut self.output, chunk, self.block_size)
    }
}

impl StreamingEncoder for Bzip3StreamingEncoder {
    fn write(&mut self, input: &[u8]) -> Result<(), OmnizipError> {
        self.pending.extend_from_slice(input);
        while self.pending.len() >= self.block_size {
            let chunk: Vec<u8> = self.pending.drain(..self.block_size).collect();
            self.flush_chunk(&chunk)?;
        }
        Ok(())
    }

    fn finish(mut self) -> Result<Vec<u8>, OmnizipError> {
        if !self.pending.is_empty() {
            let chunk = std::mem::take(&mut self.pending);
            self.flush_chunk(&chunk)?;
        }
        Ok(self.output)
    }
}

/// Incremental decoder for the CLI-compatible file format.
///
/// Each [`StreamingDecoder::write`] returns every complete block that
/// can be decoded from the bytes received so far; the internal buffer
/// holds at most one incomplete chunk plus the caller's chunk. Memory
/// is bounded by the declared block size.
pub struct Bzip3StreamingDecoder {
    buffer: Vec<u8>,
    block_size: Option<usize>,
    finished: bool,
}

impl Bzip3StreamingDecoder {
    /// Construct a fresh streaming decoder (file format).
    #[must_use]
    pub fn new() -> Self {
        Self {
            buffer: Vec::new(),
            block_size: None,
            finished: false,
        }
    }

    fn process(&mut self, out: &mut Vec<u8>) -> Result<(), OmnizipError> {
        loop {
            if self.block_size.is_none() {
                if self.buffer.len() < 9 {
                    return Ok(());
                }
                if &self.buffer[..5] != SIGNATURE {
                    return Err(decode_err("invalid bzip3 signature"));
                }
                let bs = read_u32_at(&self.buffer, 5)
                    .ok_or_else(|| decode_err("missing block size"))?
                    as usize;
                validate_declared_block_size(bs)?;
                self.block_size = Some(bs);
                self.buffer.drain(..9);
            }
            let bs = self.block_size.unwrap_or(MIN_BLOCK_SIZE);
            let bound = bz3_bound(bs);
            if self.buffer.len() < 8 {
                return Ok(());
            }
            let compressed_size = read_u32_at(&self.buffer, 0)
                .ok_or_else(|| decode_err("missing compressed size"))?
                as usize;
            let orig_size = read_u32_at(&self.buffer, 4)
                .ok_or_else(|| decode_err("missing original size"))?
                as usize;
            if compressed_size > bound {
                return Err(decode_err("chunk compressed size exceeds block bound"));
            }
            if orig_size > bs {
                return Err(decode_err("chunk original size exceeds block size"));
            }
            if self.buffer.len() - 8 < compressed_size {
                return Ok(());
            }
            let chunk_end = 8 + compressed_size;
            let decoded = decode_block(&self.buffer[8..chunk_end], orig_size, bs)?;
            if decoded.len() != orig_size {
                return Err(decode_err("decoded chunk length mismatch"));
            }
            self.buffer.drain(..chunk_end);
            out.extend_from_slice(&decoded);
        }
    }
}

impl Default for Bzip3StreamingDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl StreamingDecoder for Bzip3StreamingDecoder {
    fn write(&mut self, input: &[u8]) -> Result<Vec<u8>, OmnizipError> {
        if self.finished {
            return Err(decode_err("write after finish"));
        }
        self.buffer.extend_from_slice(input);
        let mut out = Vec::new();
        self.process(&mut out)?;
        Ok(out)
    }

    fn finish(mut self) -> Result<Vec<u8>, OmnizipError> {
        if self.finished {
            return Err(decode_err("finish called twice"));
        }
        self.finished = true;
        let mut out = Vec::new();
        self.process(&mut out)?;
        if self.block_size.is_none() {
            return Err(decode_err("truncated bzip3 file header"));
        }
        if !self.buffer.is_empty() {
            return Err(decode_err("truncated chunk at end of stream"));
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        compress_file, compress_frame, decompress_file, decompress_frame, Bzip3StreamingDecoder,
        Bzip3StreamingEncoder,
    };
    use crate::codecs::{CompressionLevel, StreamingDecoder, StreamingEncoder};

    fn corpus() -> Vec<u8> {
        let mut data = Vec::new();
        for i in 0..3000u32 {
            data.extend_from_slice(
                format!("line {i}: the quick brown fox jumps over the lazy dog\n").as_bytes(),
            );
        }
        data
    }

    #[test]
    fn file_round_trip_small_and_large() {
        for data in [&b""[..], b"x", &corpus()] {
            let compressed = compress_file(data, super::MIN_BLOCK_SIZE).expect("compress");
            let plain = decompress_file(&compressed, usize::MAX).expect("decompress");
            assert_eq!(plain, *data);
        }
    }

    #[test]
    fn file_multi_block_round_trip() {
        let data = corpus();
        let compressed = compress_file(&data, super::MIN_BLOCK_SIZE).expect("compress");
        assert!(compressed.len() > 9);
        assert_eq!(decompress_file(&compressed, usize::MAX).unwrap(), data);
    }

    #[test]
    fn frame_round_trip() {
        let data = corpus();
        let compressed = compress_frame(&data, 100_000_000).expect("frame compress");
        // Block size is clamped to bz3_bound(input) when larger than input.
        let bs = u32::from_le_bytes(compressed[5..9].try_into().unwrap()) as usize;
        assert_eq!(bs, super::bz3_bound(data.len()));
        assert_eq!(decompress_frame(&compressed, usize::MAX).unwrap(), data);
    }

    #[test]
    fn streaming_matches_one_shot() {
        let data = corpus();
        let bs = super::MIN_BLOCK_SIZE;
        let one_shot = compress_file(&data, bs).unwrap();
        for chunk_size in [1usize, 17, 1024, 65_535] {
            let mut enc = Bzip3StreamingEncoder::with_block_size(bs).unwrap();
            for part in data.chunks(chunk_size) {
                enc.write(part).unwrap();
            }
            let streamed = enc.finish().unwrap();
            assert_eq!(streamed, one_shot, "chunk_size={chunk_size}");
        }
        // Empty input yields the header only, same as one-shot.
        let enc = Bzip3StreamingEncoder::with_block_size(bs).unwrap();
        assert_eq!(enc.finish().unwrap(), compress_file(b"", bs).unwrap());
    }

    #[test]
    fn streaming_decoder_incremental() {
        let data = corpus();
        let compressed = compress_file(&data, super::MIN_BLOCK_SIZE).unwrap();
        let mut dec = Bzip3StreamingDecoder::new();
        let mut got = Vec::new();
        for part in compressed.chunks(13) {
            got.extend_from_slice(&dec.write(part).unwrap());
        }
        got.extend_from_slice(&dec.finish().unwrap());
        assert_eq!(got, data);
    }

    #[test]
    fn streaming_encoder_by_level() {
        let data = corpus();
        let mut enc = Bzip3StreamingEncoder::new(CompressionLevel::new(1)).unwrap();
        enc.write(&data).unwrap();
        let streamed = enc.finish().unwrap();
        let one_shot = compress_file(
            &data,
            crate::bzip3::block_size_for_level(CompressionLevel::new(1)).unwrap(),
        )
        .unwrap();
        assert_eq!(streamed, one_shot);
    }
}
