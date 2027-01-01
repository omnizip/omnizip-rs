//! Streaming bzip2 decoder (omnizip-rs #712).
//!
//! Handles the concatenated multi-stream form the crate's
//! [`streaming_encoder`] emits (one independent `.bz2` member per
//! chunk — `bzip2 -d` semantics), emitting each member's plaintext
//! the moment that member's last byte arrives (zstd
//! `IncrementalDecoder`'s per-frame contract).
//!
//! [`streaming_encoder`]: omnizip::bzip2::codec::streaming_encoder

#![forbid(unsafe_code)]

use crate::codecs::{CodecId, OmnizipError, StreamingDecoder};

use crate::bzip2::bz2::decompress::{
    decode_block_after_magic, decompress_multi_stream, decompress_one_stream, BitInput,
};
use crate::bzip2::bz2::{BLOCK_MAGIC, EOS_MAGIC};

/// Streaming bzip2 decoder with per-member incremental emission.
pub struct Bzip2StreamingDecoder {
    buf: Vec<u8>,
    finished: bool,
}

impl Bzip2StreamingDecoder {
    /// Construct a fresh streaming decoder.
    #[must_use]
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            finished: false,
        }
    }
}

impl Default for Bzip2StreamingDecoder {
    fn default() -> Self {
        Self::new()
    }
}

fn bz_err(reason: impl Into<String>) -> OmnizipError {
    OmnizipError::DecodeFailed {
        codec: CodecId::BZIP2,
        reason: reason.into(),
    }
}

// ============================================================================
// Bz2Reader — pull-based block-streaming bzip2 decoder
// ============================================================================

/// Pull-based MSB-first bit reader over a `Read` source. Reads one byte
/// at a time from a fixed 16 KiB buffer, so the bytes of a block in
/// flight are bounded by the block itself, not the stream length.
struct PullBits<R: std::io::Read> {
    inner: R,
    buf: Vec<u8>,
    buf_pos: usize,
    buf_len: usize,
    bits: u64,
    nbits: u32,
    /// Bytes taken out of `inner` (headers and bit-buffer pulls).
    pulled: u64,
    /// First I/O error swallowed by the `BitInput::try_peek_bits`
    /// signature (which cannot return `Result`); resurfaced by
    /// [`Self::peek_bits`].
    deferred_error: Option<String>,
}

impl<R: std::io::Read> PullBits<R> {
    const BUF_SIZE: usize = 16 * 1024;

    fn new(inner: R) -> Self {
        Self {
            inner,
            buf: vec![0u8; Self::BUF_SIZE],
            buf_pos: 0,
            buf_len: 0,
            bits: 0,
            nbits: 0,
            pulled: 0,
            deferred_error: None,
        }
    }

    fn refill(&mut self) -> Result<bool, OmnizipError> {
        if self.buf_pos < self.buf_len {
            return Ok(true);
        }
        loop {
            match self.inner.read(&mut self.buf) {
                Ok(0) => return Ok(false),
                Ok(n) => {
                    self.buf_pos = 0;
                    self.buf_len = n;
                    return Ok(true);
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(bz_err(format!("bzip2: read: {e}"))),
            }
        }
    }

    /// Fetch the next raw byte regardless of bit position.
    fn fetch_byte(&mut self) -> Result<Option<u8>, OmnizipError> {
        if !self.refill()? {
            return Ok(None);
        }
        let b = self.buf[self.buf_pos];
        self.buf_pos += 1;
        self.pulled += 1;
        Ok(Some(b))
    }

    fn ensure(&mut self, n: u32) -> Result<(), OmnizipError> {
        while self.nbits < n {
            let Some(b) = self.fetch_byte()? else {
                break;
            };
            self.bits = (self.bits << 8) | u64::from(b);
            self.nbits += 8;
        }
        Ok(())
    }

    /// Discard the unused padding bits of a member's final byte; the
    /// next member starts at the following byte.
    fn clear_padding_bits(&mut self) {
        debug_assert!(
            self.nbits < 8,
            "bzip2 member ended at a non-byte boundary ({})",
            self.nbits
        );
        self.nbits = 0;
        self.bits = 0;
    }

    /// Compressed bytes of the stream consumed so far (rounded up to a
    /// byte at the current bit position).
    fn consumed_bytes(&self) -> u64 {
        (self.pulled * 8 - u64::from(self.nbits)).div_ceil(8)
    }
}

impl<R: std::io::Read> BitInput for PullBits<R> {
    fn try_peek_bits(&mut self, n: u32) -> Option<u32> {
        if n == 0 {
            return Some(0);
        }
        if self.nbits < n {
            if let Err(e) = self.ensure(n) {
                self.deferred_error = Some(e.to_string());
                return None;
            }
            if self.nbits < n {
                return None;
            }
        }
        Some(((self.bits >> (self.nbits - n)) & ((1u64 << n) - 1)) as u32)
    }

    fn drop_bits(&mut self, n: u32) {
        self.nbits -= n;
    }

    fn peek_bits(&mut self, n: u32) -> Result<u32, OmnizipError> {
        if let Some(message) = self.deferred_error.take() {
            return Err(bz_err(message));
        }
        if n == 0 {
            return Ok(0);
        }
        self.ensure(n)?;
        if self.nbits < n {
            return Err(bz_err("unexpected end of bitstream"));
        }
        Ok(((self.bits >> (self.nbits - n)) & ((1u64 << n) - 1)) as u32)
    }
}

/// Incremental bzip2 stream reader (block-level, bounded memory).
///
/// Unlike [`Bzip2StreamingDecoder`] — which buffers compressed input
/// until a whole member is present — `Bz2Reader` pulls compressed
/// bytes from `inner` on demand and emits one decoded block at a time.
/// The working set is bounded by the bzip2 format's own block limit
/// (`blockSize100k = 900000` bytes → at most 900 KiB of BWT symbols
/// plus the RLE1 expansion of that block), independent of the stream
/// length. Every block CRC and each member's combined stream CRC are
/// verified; concatenated multi-member streams are decoded in order.
///
/// A stream that ends mid-block, has a bad header/magic, fails a CRC,
/// or carries trailing bytes after its last member returns an
/// `io::ErrorKind::InvalidData` error.
pub struct Bz2Reader<R: std::io::Read> {
    bits: PullBits<R>,
    combined: u32,
    member_active: bool,
    /// At least one complete `BZh` member header was read.
    seen_member: bool,
    done: bool,
    pending: Vec<u8>,
    pending_pos: usize,
    produced: u64,
}

impl<R: std::io::Read> Bz2Reader<R> {
    /// Wrap a bzip2-compressed `Read` source.
    pub fn new(inner: R) -> Self {
        Self {
            bits: PullBits::new(inner),
            combined: 0,
            member_active: false,
            seen_member: false,
            done: false,
            pending: Vec::new(),
            pending_pos: 0,
            produced: 0,
        }
    }

    /// Uncompressed bytes produced so far across every member.
    #[must_use]
    pub fn produced(&self) -> u64 {
        self.produced
    }

    /// Compressed bytes consumed so far (header + bitstream; the final
    /// byte counts once, including its padding bits).
    #[must_use]
    pub fn bytes_consumed(&self) -> u64 {
        self.bits.consumed_bytes()
    }

    /// Recover the underlying source.
    #[must_use]
    pub fn into_inner(self) -> R {
        self.bits.inner
    }

    /// Borrow the underlying source.
    #[must_use]
    pub fn inner(&self) -> &R {
        &self.bits.inner
    }

    /// Read the next member's `BZh<level>` header. `Ok(false)` means a
    /// clean end of input before any header byte.
    fn read_header(&mut self) -> Result<bool, OmnizipError> {
        debug_assert_eq!(self.bits.nbits, 0, "member header at unaligned position");
        let mut hdr = [0u8; 4];
        for (i, slot) in hdr.iter_mut().enumerate() {
            match self.bits.fetch_byte()? {
                Some(b) => *slot = b,
                None if i == 0 => return Ok(false),
                None => return Err(bz_err("bzip2: truncated stream header")),
            }
        }
        if &hdr[..3] != b"BZh" || !hdr[3].is_ascii_digit() {
            return Err(bz_err("bzip2: not a bzip2 stream (bad header)"));
        }
        self.combined = 0;
        self.member_active = true;
        self.seen_member = true;
        Ok(true)
    }

    /// Advance to the next decoded block (or clean end of stream).
    fn next_chunk(&mut self) -> Result<Option<Vec<u8>>, OmnizipError> {
        loop {
            if !self.member_active && !self.read_header()? {
                if !self.seen_member {
                    return Err(bz_err("bzip2: empty stream (missing header)"));
                }
                return Ok(None);
            }
            let magic = self.bits.read48()?;
            if magic == EOS_MAGIC {
                let stored = self.bits.read_bits(32)?;
                if stored != self.combined {
                    return Err(bz_err(format!(
                        "combined CRC mismatch: stored {stored:08X}, computed {:08X}",
                        self.combined
                    )));
                }
                self.bits.clear_padding_bits();
                self.member_active = false;
                continue;
            }
            if magic != BLOCK_MAGIC {
                return Err(bz_err(format!("bad block magic {magic:012X}")));
            }
            let (data, block_crc) = decode_block_after_magic(&mut self.bits)?;
            self.combined = self.combined.rotate_left(1) ^ block_crc;
            self.produced = self.produced.saturating_add(data.len() as u64);
            return Ok(Some(data));
        }
    }
}

impl<R: std::io::Read> std::io::Read for Bz2Reader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            if self.pending_pos < self.pending.len() {
                let n = (self.pending.len() - self.pending_pos).min(buf.len());
                buf[..n].copy_from_slice(&self.pending[self.pending_pos..self.pending_pos + n]);
                self.pending_pos += n;
                if self.pending_pos == self.pending.len() {
                    self.pending.clear();
                    self.pending_pos = 0;
                }
                return Ok(n);
            }
            if self.done {
                return Ok(0);
            }
            match self.next_chunk() {
                Ok(Some(data)) => {
                    self.pending = data;
                    self.pending_pos = 0;
                }
                Ok(None) => {
                    self.done = true;
                    return Ok(0);
                }
                Err(e) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        e.to_string(),
                    ));
                }
            }
        }
    }
}

impl StreamingDecoder for Bzip2StreamingDecoder {
    fn write(&mut self, input: &[u8]) -> Result<Vec<u8>, OmnizipError> {
        if self.finished {
            return Err(OmnizipError::DecodeFailed {
                codec: CodecId::BZIP2,
                reason: "write after finish".into(),
            });
        }
        self.buf.extend_from_slice(input);
        // Emit every member that decodes completely from the buffer.
        // An Err here means "not all buffered bytes form a complete
        // member yet" (truncated tail) OR corruption — both defer to
        // `finish`, which decodes the remainder strictly and reports
        // either condition loudly.
        let mut out = Vec::new();
        while !self.buf.is_empty() {
            match decompress_one_stream(&self.buf) {
                Ok((part, consumed)) => {
                    out.extend_from_slice(&part);
                    self.buf.drain(..consumed);
                }
                Err(_) => break,
            }
        }
        Ok(out)
    }

    fn finish(self) -> Result<Vec<u8>, OmnizipError> {
        decompress_multi_stream(&self.buf)
    }
}

#[cfg(test)]
mod tests {
    use super::{Bz2Reader, Bzip2StreamingDecoder};
    use crate::bzip2::codec::streaming_encoder;
    use crate::bzip2::Bzip2Codec;
    use crate::codecs::level::CompressionLevel;
    use crate::codecs::streaming::{StreamingDecoder, StreamingEncoder};
    use crate::codecs::Codec;

    #[test]
    fn round_trips_the_streaming_encoders_concat_output() {
        let input: Vec<u8> = (0..30_000u32).map(|i| (i % 249) as u8).collect();
        let mut e = streaming_encoder(CompressionLevel::default(), 8192);
        e.write(&input).unwrap();
        let compressed = e.finish().unwrap();

        let mut d = Bzip2StreamingDecoder::new();
        let mut got = Vec::new();
        let mut i = 0;
        while i < compressed.len() {
            let n = 97.min(compressed.len() - i);
            got.extend_from_slice(&d.write(&compressed[i..i + n]).unwrap());
            i += n;
        }
        got.extend_from_slice(&d.finish().unwrap());
        assert_eq!(got, input);
    }

    #[test]
    fn matches_one_shot_decode() {
        let input: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        let compressed = Bzip2Codec
            .compress(&input, CompressionLevel::default())
            .unwrap();
        let mut d = Bzip2StreamingDecoder::new();
        let mut got = Vec::new();
        got.extend_from_slice(&d.write(&compressed[..compressed.len() / 2]).unwrap());
        got.extend_from_slice(&d.write(&compressed[compressed.len() / 2..]).unwrap());
        got.extend_from_slice(&d.finish().unwrap());
        assert_eq!(got, input);
    }

    #[test]
    fn empty_stream_decodes_empty() {
        let mut e = streaming_encoder(CompressionLevel::default(), 8192);
        e.finish().unwrap();
        // The encoder errors on no data; feed a real empty member
        // produced by the one-shot instead.
        let compressed = Bzip2Codec
            .compress(&[], CompressionLevel::default())
            .unwrap();
        let mut d = Bzip2StreamingDecoder::new();
        let mut got = Vec::new();
        got.extend_from_slice(&d.write(&compressed).unwrap());
        got.extend_from_slice(&d.finish().unwrap());
        assert!(got.is_empty());
    }

    #[test]
    fn trailing_garbage_is_an_error() {
        let compressed = Bzip2Codec
            .compress(b"some payload", CompressionLevel::default())
            .unwrap();
        let mut bad = compressed.clone();
        bad.extend_from_slice(b"JUNK");
        let mut d = Bzip2StreamingDecoder::new();
        d.write(&bad).unwrap();
        assert!(d.finish().is_err());
    }

    struct Chunked<'a> {
        data: &'a [u8],
        pos: usize,
        chunk: usize,
    }

    impl std::io::Read for Chunked<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let avail = self.data.len() - self.pos;
            let n = buf.len().min(self.chunk).min(avail);
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    #[test]
    fn bz2_reader_streams_blocks_and_multiple_members() {
        assert_eq!(
            Bz2Reader::new(std::io::Cursor::new(&[][..])).bytes_consumed(),
            0
        );
        let first: Vec<u8> = (0..120_000u32).map(|i| (i % 251) as u8).collect();
        let second: Vec<u8> = (0..50_000u32).map(|i| ((i * 7) % 253) as u8).collect();
        let mut stream = crate::bzip2::compress_framed(&first, 9).unwrap();
        stream.extend_from_slice(&crate::bzip2::compress_framed(&second, 1).unwrap());
        let mut expected = first;
        expected.extend_from_slice(&second);
        for chunk in [1usize, 7, 1024, 65_536] {
            let mut r = Bz2Reader::new(Chunked {
                data: &stream,
                pos: 0,
                chunk,
            });
            let mut got = Vec::new();
            std::io::Read::read_to_end(&mut r, &mut got).unwrap();
            assert_eq!(got, expected, "chunk {chunk}");
            assert_eq!(r.bytes_consumed(), stream.len() as u64, "chunk {chunk}");
            assert_eq!(r.produced(), expected.len() as u64, "chunk {chunk}");
        }
    }

    #[test]
    fn bz2_reader_rejects_truncation_trailing_and_corruption() {
        let data = b"bzip2 reader integrity payload ".repeat(200);
        let stream = crate::bzip2::compress_framed(&data, 9).unwrap();
        // Truncated stream.
        let cut = &stream[..stream.len() - 3];
        let mut r = Bz2Reader::new(std::io::Cursor::new(cut));
        let mut out = Vec::new();
        assert!(std::io::Read::read_to_end(&mut r, &mut out).is_err());
        // Trailing bytes that are not a new member.
        let mut bad = stream.clone();
        bad.extend_from_slice(b"JUNK");
        let mut r = Bz2Reader::new(std::io::Cursor::new(&bad));
        let mut out = Vec::new();
        assert!(std::io::Read::read_to_end(&mut r, &mut out).is_err());
        // Corrupted payload.
        let mut corrupt = stream.clone();
        let mid = corrupt.len() / 2;
        corrupt[mid] ^= 0xFF;
        let mut r = Bz2Reader::new(std::io::Cursor::new(&corrupt));
        let mut out = Vec::new();
        assert!(std::io::Read::read_to_end(&mut r, &mut out).is_err());
    }
}
