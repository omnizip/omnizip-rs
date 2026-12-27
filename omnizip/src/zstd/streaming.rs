//! Block-level bounded-memory ZSTD decoding (omnizip-rs #923).
//!
//! [`ZstdBlockStreamingDecoder`] is the streaming counterpart of
//! [`ZstdDecoder::decode_stream`](crate::zstd::decoder::ZstdDecoder::decode_stream)
//! and of the frame-buffering
//! [`IncrementalDecoder`](crate::zstd::incremental::IncrementalDecoder):
//! it parses frame and block headers as the compressed bytes arrive,
//! decodes one block at a time and hands the caller every plaintext
//! byte that has fallen out of the frame's back-reference window. The
//! only state it keeps is
//!
//! - the compressed bytes of the block being assembled (bounded by
//!   the 128 KiB block limit plus the caller's chunk),
//! - the back-reference window: `min(Window_Size, max_window)` bytes
//!   plus the block being decoded,
//! - the plaintext of the current call (soft-capped at
//!   [`OUTPUT_SOFT_LIMIT`]; the rest of the buffered input waits for
//!   the next call).
//!
//! Output across all calls equals the one-shot
//! [`decompress`](crate::zstd::decompress) over the whole stream,
//! including multi-frame streams (concatenated frames, skippable
//! frames) and content-checksum verification. Errors name their cause:
//! frame checksum mismatches, truncated frames/blocks and corrupt
//! headers surface as [`OmnizipError::DecodeFailed`] with the
//! [`ZstdError`] reason preserved.
//!
//! ## Window cap
//!
//! Frames whose declared `Window_Size` exceeds `max_window` (default
//! [`DEFAULT_MAX_WINDOW`], 8 MiB) are still decoded — the decoder
//! retains `max_window` bytes of history and only fails if a sequence
//! actually back-references further than that, so single-segment
//! frames (whose `Window_Size` is the whole content size, however
//! small their real match distances) stream fine. Use
//! [`with_max_window`](ZstdBlockStreamingDecoder::with_max_window) for
//! long-window (`--long`) frames.

#![forbid(unsafe_code)]

use crate::codecs::streaming::{DecoderReader, StreamingDecoder};
use crate::codecs::{CodecId, OmnizipError};
use crate::zstd::constants::{MAGIC_NUMBER, SKIPPABLE_MAGIC_BASE, SKIPPABLE_MAGIC_MASK};
use crate::zstd::decoder::{frame_window_size, ZstdDecoder};
use crate::zstd::frame::{BlockHeader, FrameHeader};
use crate::zstd::xxhash::Xxh64;
use crate::zstd::ZstdError;

/// Default back-reference window retained between blocks: 8 MiB.
/// Covers every window the in-house encoder emits (16 KiB) and the
/// `zstd` CLI's default windows up to level 19.
pub const DEFAULT_MAX_WINDOW: usize = 8 * 1024 * 1024;

/// Plaintext a single `write` returns before it stops consuming input;
/// whatever is left stays buffered for the next call, so one call's
/// peak output is bounded even for RLE-heavy frames.
pub const OUTPUT_SOFT_LIMIT: usize = 4 * 1024 * 1024;

/// Compact the input buffer once this many consumed bytes pile up.
const BUF_COMPACT_THRESHOLD: usize = 256 * 1024;

enum Phase {
    /// Between frames: expecting a magic number (or end of input).
    FrameStart,
    /// Inside a frame: expecting the frame header, whose length is
    /// implied by its descriptor byte.
    FrameHeader,
    /// Expecting a 3-byte block header.
    BlockHeader,
    /// A block header was parsed; waiting for and decoding its body.
    Block(BlockHeader),
    /// Expecting the 4-byte content checksum after the last block.
    Checksum,
    /// Skipping the body of a skippable frame.
    Skippable { remaining: usize },
}

/// Bounded-memory block-streaming ZSTD decoder (omnizip-rs #923).
///
/// See the [module docs](self) for the memory model. Implements
/// [`StreamingDecoder`]; wrap a compressed `Read` source with
/// [`zstd_reader`] for a bounded-memory [`std::io::Read`] adapter.
pub struct ZstdBlockStreamingDecoder {
    inner: ZstdDecoder,
    buf: Vec<u8>,
    pos: usize,
    phase: Phase,
    /// Back-reference window; `window[0]` is frame offset `window_base`.
    /// Everything before `window_base` was already released to callers.
    window: Vec<u8>,
    window_base: u64,
    window_size: u64,
    frame_checksum: bool,
    checksum: Xxh64,
    max_window: usize,
    finished: bool,
}

impl ZstdBlockStreamingDecoder {
    /// Decoder retaining up to [`DEFAULT_MAX_WINDOW`] bytes of history.
    #[must_use]
    pub fn new() -> Self {
        Self::with_max_window(DEFAULT_MAX_WINDOW)
    }

    /// Decoder retaining at most `max_window` bytes of back-reference
    /// history per frame (see the [module docs](self)).
    #[must_use]
    pub fn with_max_window(max_window: usize) -> Self {
        Self {
            inner: ZstdDecoder::new(),
            buf: Vec::new(),
            pos: 0,
            phase: Phase::FrameStart,
            window: Vec::new(),
            window_base: 0,
            window_size: 0,
            frame_checksum: false,
            checksum: Xxh64::new(),
            max_window: max_window.max(1),
            finished: false,
        }
    }

    /// Decoded history bytes currently retained for back-references —
    /// bounded by `min(Window_Size, max_window)` plus the block being
    /// decoded.
    #[must_use]
    pub fn retained_window_bytes(&self) -> usize {
        self.window.len()
    }

    /// Compressed input bytes buffered but not yet consumed.
    #[must_use]
    pub fn buffered_input_bytes(&self) -> usize {
        self.buf.len() - self.pos
    }

    fn available(&self) -> usize {
        self.buf.len() - self.pos
    }

    fn compact(&mut self) {
        if self.pos == self.buf.len() {
            self.buf.clear();
            self.pos = 0;
        } else if self.pos >= BUF_COMPACT_THRESHOLD {
            self.buf.drain(..self.pos);
            self.pos = 0;
        }
    }

    /// Consume buffered input until it runs out or this call appended
    /// `output_limit` bytes to `out`. Returns `Ok(true)` when it
    /// stopped on the output limit with input still buffered.
    #[allow(clippy::too_many_lines)]
    fn pump(&mut self, out: &mut Vec<u8>, output_limit: usize) -> Result<bool, ZstdError> {
        let start_len = out.len();
        loop {
            if out.len() - start_len >= output_limit {
                return Ok(self.available() > 0);
            }
            match self.phase {
                Phase::FrameStart => {
                    if self.available() < 4 {
                        return Ok(false);
                    }
                    let b = &self.buf[self.pos..self.pos + 4];
                    let magic = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
                    if (magic & SKIPPABLE_MAGIC_MASK) == SKIPPABLE_MAGIC_BASE {
                        if self.available() < 8 {
                            return Ok(false);
                        }
                        let b = &self.buf[self.pos + 4..self.pos + 8];
                        let size = u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize;
                        self.pos += 8;
                        self.phase = if size == 0 {
                            Phase::FrameStart
                        } else {
                            Phase::Skippable { remaining: size }
                        };
                    } else if magic == MAGIC_NUMBER {
                        self.pos += 4;
                        self.phase = Phase::FrameHeader;
                    } else {
                        return Err(ZstdError::Corrupt {
                            reason: format!("invalid ZSTD magic: 0x{magic:08X}"),
                        });
                    }
                }
                Phase::FrameHeader => {
                    if self.available() < 1 {
                        return Ok(false);
                    }
                    let need = FrameHeader::len_from_descriptor(self.buf[self.pos]);
                    if self.available() < need {
                        return Ok(false);
                    }
                    let (header, _) = FrameHeader::parse(&self.buf[self.pos..self.pos + need])?;
                    self.inner.begin_frame(&header)?;
                    self.window_size = frame_window_size(&header);
                    self.frame_checksum = header.has_checksum();
                    self.checksum = Xxh64::new();
                    self.window.clear();
                    self.window_base = 0;
                    self.pos += need;
                    self.phase = Phase::BlockHeader;
                }
                Phase::BlockHeader => {
                    if self.available() < 3 {
                        return Ok(false);
                    }
                    let (block, _) = BlockHeader::parse(&self.buf[self.pos..])?;
                    if block.is_reserved() {
                        return Err(ZstdError::Corrupt {
                            reason: format!("reserved block type (raw=0x{:06X})", block.raw),
                        });
                    }
                    self.pos += 3;
                    self.phase = Phase::Block(block);
                }
                Phase::Block(block) => {
                    let need = if block.is_rle() {
                        1
                    } else {
                        block.block_size as usize
                    };
                    if self.available() < need {
                        return Ok(false);
                    }
                    let before = self.window.len();
                    let input = &self.buf[self.pos..];
                    // `decode_block` consumes exactly the block payload
                    // (the truncation checks are covered by `need` above).
                    let rest = self.inner.decode_block(block, input, &mut self.window)?;
                    let consumed = input.len() - rest.len();
                    self.pos += consumed;
                    let frame_pos = self.window_base + self.window.len() as u64;
                    if self.frame_checksum {
                        self.checksum.update(&self.window[before..]);
                    }
                    // Release everything that can no longer be
                    // referenced — at the last block of the frame that
                    // is the rest of the window.
                    let release = if block.last_block {
                        frame_pos
                    } else {
                        let retain = self.window_size.min(self.max_window as u64);
                        frame_pos.saturating_sub(retain)
                    };
                    if release > self.window_base {
                        let n = (release - self.window_base) as usize;
                        out.extend_from_slice(&self.window[..n]);
                        self.window.drain(..n);
                        self.window_base = release;
                    }
                    self.phase = if block.last_block {
                        if self.frame_checksum {
                            Phase::Checksum
                        } else {
                            Phase::FrameStart
                        }
                    } else {
                        Phase::BlockHeader
                    };
                }
                Phase::Checksum => {
                    if self.available() < 4 {
                        return Ok(false);
                    }
                    let b = &self.buf[self.pos..self.pos + 4];
                    let stored = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
                    let actual = self.checksum.digest() as u32;
                    if stored != actual {
                        return Err(ZstdError::Corrupt {
                            reason: format!(
                                "frame checksum mismatch: stored {stored:#010X}, computed {actual:#010X}"
                            ),
                        });
                    }
                    self.pos += 4;
                    self.phase = Phase::FrameStart;
                }
                Phase::Skippable { remaining } => {
                    if self.available() == 0 {
                        return Ok(false);
                    }
                    let take = remaining.min(self.available());
                    self.pos += take;
                    self.phase = if take == remaining {
                        Phase::FrameStart
                    } else {
                        Phase::Skippable {
                            remaining: remaining - take,
                        }
                    };
                }
            }
            self.compact();
        }
    }

    /// Clarify the one-shot "exceeds output length" error when the
    /// shortfall is the retention cap, not the frame's own history.
    fn window_capped(&self, err: ZstdError) -> ZstdError {
        match err {
            ZstdError::Corrupt { reason }
                if reason.contains("exceeds output length")
                    && (self.window.len() as u64) < self.window_size =>
            {
                ZstdError::Corrupt {
                    reason: format!(
                        "{reason} (history capped at {} bytes by max_window; raise it with with_max_window)",
                        self.max_window
                    ),
                }
            }
            other => other,
        }
    }
}

impl Default for ZstdBlockStreamingDecoder {
    fn default() -> Self {
        Self::new()
    }
}

fn stream_err(err: &ZstdError) -> OmnizipError {
    OmnizipError::DecodeFailed {
        codec: CodecId::ZSTD,
        reason: err.to_string(),
    }
}

impl StreamingDecoder for ZstdBlockStreamingDecoder {
    fn write(&mut self, input: &[u8]) -> Result<Vec<u8>, OmnizipError> {
        if self.finished {
            return Err(stream_err(&ZstdError::Corrupt {
                reason: "write after finish".into(),
            }));
        }
        self.buf.extend_from_slice(input);
        let mut out = Vec::new();
        self.pump(&mut out, OUTPUT_SOFT_LIMIT)
            .map_err(|e| stream_err(&self.window_capped(e)))?;
        self.compact();
        Ok(out)
    }

    fn finish(mut self) -> Result<Vec<u8>, OmnizipError> {
        self.finished = true;
        let mut out = Vec::new();
        while self
            .pump(&mut out, usize::MAX)
            .map_err(|e| stream_err(&self.window_capped(e)))?
        {}
        if self.pos == self.buf.len() && matches!(self.phase, Phase::FrameStart) {
            return Ok(out);
        }
        let trailing = self.available();
        let reason = if matches!(self.phase, Phase::FrameStart) {
            format!("trailing {trailing} bytes are not a complete magic")
        } else {
            format!("stream ends mid-frame: {trailing} compressed bytes buffered")
        };
        Err(stream_err(&ZstdError::Corrupt { reason }))
    }
}

/// [`std::io::Read`] adapter over a zstd-compressed source, decoded
/// block by block with bounded memory (omnizip-rs #923).
pub type ZstdReader<R> = DecoderReader<R, ZstdBlockStreamingDecoder>;

/// Wrap a zstd-compressed `Read` source in bounded-memory block-level
/// decoding ([`DEFAULT_MAX_WINDOW`] history).
#[must_use]
pub fn zstd_reader<R: std::io::Read>(reader: R) -> ZstdReader<R> {
    DecoderReader::new(reader, ZstdBlockStreamingDecoder::new())
}

/// [`zstd_reader`] with an explicit back-reference window cap.
#[must_use]
pub fn zstd_reader_with_max_window<R: std::io::Read>(
    reader: R,
    max_window: usize,
) -> ZstdReader<R> {
    DecoderReader::new(
        reader,
        ZstdBlockStreamingDecoder::with_max_window(max_window),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::zstd::frame::header::MAGIC_LEN;

    fn lcg_bytes(seed: u64, len: usize) -> Vec<u8> {
        let mut s = seed;
        let mut out = Vec::with_capacity(len);
        for _ in 0..len {
            s = s
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            out.push((s >> 33) as u8);
        }
        out
    }

    fn text_like(len: usize) -> Vec<u8> {
        let words: [&[u8]; 8] = [
            b"tar ",
            b"streaming ",
            b"decoder ",
            b"window ",
            b"block ",
            b"zstd ",
            b"entry ",
            b"\n",
        ];
        let mut out = Vec::with_capacity(len);
        let mut s = 0x1234_5678_9ABC_DEF0u64;
        while out.len() < len {
            s = s.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(11);
            let pick = ((s >> 40) as usize) % words.len();
            out.extend_from_slice(words[pick]);
            if pick == 7 {
                out.extend_from_slice(format!("{:08x} ", (s >> 20) as u32).as_bytes());
            }
        }
        out.truncate(len);
        out
    }

    fn block_header(last: bool, block_type: u8, size: u32) -> [u8; 3] {
        let raw = u32::from(last) | (u32::from(block_type) << 1) | (size << 3);
        [raw as u8, (raw >> 8) as u8, (raw >> 16) as u8]
    }

    fn skippable_frame(payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&SKIPPABLE_MAGIC_BASE.to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(payload);
        out
    }

    fn sample_streams() -> Vec<(&'static str, Vec<u8>)> {
        let mut streams = Vec::new();
        for (name, data) in [
            ("empty", Vec::new()),
            ("tiny", b"tiny payload".to_vec()),
            ("repetitive", vec![b'r'; 300_000]),
            ("text", text_like(400_000)),
            ("random", lcg_bytes(5, 150_000)),
        ] {
            streams.push((
                name,
                crate::zstd::encoder::block::encode_frame_compressed(&data, 3).unwrap(),
            ));
        }
        // Multi-frame: three independent frames concatenated.
        let multi: Vec<u8> = [
            b"first frame ".to_vec(),
            text_like(70_000),
            lcg_bytes(9, 40_000),
        ]
        .iter()
        .map(|d| crate::zstd::encoder::block::encode_frame_compressed(d, 1).unwrap())
        .collect::<Vec<_>>()
        .concat();
        streams.push(("multi-frame", multi));
        // Skippable frames around a real frame.
        let mut wrapped = skippable_frame(b"metadata");
        wrapped.extend_from_slice(&skippable_frame(b""));
        wrapped.extend_from_slice(
            &crate::zstd::encoder::block::encode_frame_compressed(b"payload", 3).unwrap(),
        );
        wrapped.extend_from_slice(&skippable_frame(&[0u8; 1000]));
        streams.push(("skippable", wrapped));
        // Raw + RLE blocks only, hand-assembled (no checksum).
        let mut plain = Vec::new();
        plain.extend_from_slice(&MAGIC_NUMBER.to_le_bytes());
        plain.push(0x00); // descriptor: no FCS, no checksum
        plain.push(0x10); // window descriptor
        plain.extend_from_slice(&block_header(
            false,
            crate::zstd::constants::BLOCK_TYPE_RAW,
            11,
        ));
        plain.extend_from_slice(b"hello world");
        plain.extend_from_slice(&block_header(
            false,
            crate::zstd::constants::BLOCK_TYPE_RLE,
            70_000,
        ));
        plain.push(b'z');
        plain.extend_from_slice(&block_header(
            false,
            crate::zstd::constants::BLOCK_TYPE_RLE,
            5,
        ));
        plain.push(b'y');
        plain.extend_from_slice(&block_header(
            true,
            crate::zstd::constants::BLOCK_TYPE_RAW,
            3,
        ));
        plain.extend_from_slice(b"end");
        streams.push(("raw-rle", plain));
        streams
    }

    fn decode_in_chunks(
        stream: &[u8],
        chunk: usize,
        decoder: ZstdBlockStreamingDecoder,
    ) -> Result<(Vec<u8>, usize, usize), OmnizipError> {
        let mut d = decoder;
        let mut got = Vec::new();
        let mut max_window = 0usize;
        let mut max_buffered = 0usize;
        let mut i = 0;
        while i < stream.len() {
            let n = chunk.min(stream.len() - i);
            got.extend_from_slice(&d.write(&stream[i..i + n])?);
            max_window = max_window.max(d.retained_window_bytes());
            max_buffered = max_buffered.max(d.buffered_input_bytes());
            i += n;
        }
        got.extend_from_slice(&d.finish()?);
        Ok((got, max_window, max_buffered))
    }

    #[test]
    fn matches_one_shot_across_chunk_sizes() {
        for (name, stream) in sample_streams() {
            let expected = crate::zstd::decompress(&stream, u32::MAX).unwrap();
            for chunk in [
                1usize,
                2,
                3,
                5,
                17,
                64,
                1000,
                64 * 1024,
                stream.len().max(1),
            ] {
                let (got, _, _) =
                    decode_in_chunks(&stream, chunk, ZstdBlockStreamingDecoder::new())
                        .unwrap_or_else(|e| panic!("{name}: {e}"));
                assert_eq!(got, expected, "{name}, chunk {chunk}");
            }
        }
    }

    #[test]
    fn emits_plaintext_before_the_frame_completes() {
        let stream =
            crate::zstd::encoder::block::encode_frame_compressed(&text_like(600_000), 3).unwrap();
        let mut d = ZstdBlockStreamingDecoder::new();
        let mut emitted_before_end = 0usize;
        let mut max_window = 0usize;
        let mut got = Vec::new();
        let cut = stream.len() - 1;
        for piece in stream[..cut].chunks(997) {
            let out = d.write(piece).unwrap();
            if !out.is_empty() {
                emitted_before_end += out.len();
            }
            got.extend_from_slice(&out);
            max_window = max_window.max(d.retained_window_bytes());
        }
        assert!(
            emitted_before_end > 500_000,
            "only {emitted_before_end} bytes arrived before the last byte"
        );
        // The frame's single-segment window is its 600 KB content; the
        // retention never exceeds the decoded history, so the window
        // tracks the content here — the cap shows up in the large-frame
        // test below.
        assert!(
            max_window <= 600_000 + 128 * 1024,
            "window grew to {max_window}"
        );
        got.extend_from_slice(&d.write(&stream[cut..]).unwrap());
        got.extend_from_slice(&d.finish().unwrap());
        assert_eq!(got, text_like(600_000));
    }

    #[test]
    fn per_call_output_is_capped_and_input_stays_bounded() {
        // RLE blocks expand 4 input bytes to 128 KiB each: a single
        // 64 KiB compressed chunk could otherwise produce gigabytes.
        let mut stream = Vec::new();
        stream.extend_from_slice(&MAGIC_NUMBER.to_le_bytes());
        stream.push(0x00);
        stream.push(0x10);
        let blocks = 3000usize; // ~390 MiB of plaintext from ~12 KiB
        for i in 0..blocks {
            let last = i + 1 == blocks;
            stream.extend_from_slice(&block_header(
                last,
                crate::zstd::constants::BLOCK_TYPE_RLE,
                128 * 1024,
            ));
            stream.push(b'q');
        }
        let mut d = ZstdBlockStreamingDecoder::new();
        let mut total = 0usize;
        let mut max_out = 0usize;
        let mut max_buffered = 0usize;
        for piece in stream.chunks(64 * 1024) {
            let out = d.write(piece).unwrap();
            max_out = max_out.max(out.len());
            max_buffered = max_buffered.max(d.buffered_input_bytes());
            total += out.len();
        }
        // Finish drains whatever the cap left buffered.
        total += d.finish().unwrap().len();
        assert_eq!(total, blocks * 128 * 1024);
        assert!(
            max_out <= OUTPUT_SOFT_LIMIT + 128 * 1024,
            "call returned {max_out}"
        );
        assert!(
            max_buffered <= 64 * 1024 + 4,
            "input buffer grew to {max_buffered}"
        );
    }

    /// Strip a frame's header and checksum, returning its blocks with
    /// the `last_block` flag cleared so they can be embedded in a bigger
    /// frame (every back-reference stays inside the embedded blocks).
    fn embedded_blocks(frame: &[u8]) -> (Vec<u8>, usize) {
        use crate::zstd::frame::FrameHeader;
        let after_magic = &frame[MAGIC_LEN..];
        let need = FrameHeader::len_from_descriptor(after_magic[0]);
        let mut blocks = Vec::new();
        let mut rest = &after_magic[need..];
        let mut last_header_at = None;
        loop {
            let (header, body) = BlockHeader::parse(rest).unwrap();
            let payload = if header.is_rle() {
                1
            } else {
                header.block_size as usize
            };
            last_header_at = Some(blocks.len());
            blocks.extend_from_slice(&block_header(false, header.block_type, header.block_size));
            blocks.extend_from_slice(&body[..payload]);
            rest = &body[payload..];
            if header.last_block {
                break;
            }
        }
        (
            blocks,
            last_header_at.expect("a frame holds at least one block"),
        )
    }

    #[test]
    fn large_single_frame_streams_under_a_small_window() {
        // A >100 MiB single frame assembled from compressed, RLE and raw
        // blocks under a 1 MiB declared window: the decoder must never
        // retain more than that window (plus the block in flight) and
        // must verify the frame's content checksum over the whole
        // plaintext, which it never holds at once.
        //
        // The compressed blocks are embedded once: sequences carry the
        // frame's repeat-offset state, so a second copy of the same
        // blocks would resolve its offsets differently.
        let chunk = text_like(128 * 1024);
        let (compressed_blocks, _) = embedded_blocks(
            &crate::zstd::encoder::block::encode_frame_compressed(&chunk, 1).unwrap(),
        );
        let raw_block = lcg_bytes(21, 16 * 1024);
        let rle_size = 128 * 1024u32;
        let iteration_size = rle_size as usize + raw_block.len();
        let target =
            chunk.len() + (100usize * 1024 * 1024).div_ceil(iteration_size) * iteration_size;

        let mut stream = Vec::new();
        stream.extend_from_slice(&MAGIC_NUMBER.to_le_bytes());
        stream.push(0x04); // descriptor: content checksum, window descriptor present
        stream.push(10 << 3); // window_log 20 → 1 MiB window
        let mut expected = Xxh64::new();
        stream.extend_from_slice(&compressed_blocks);
        expected.update(&chunk);
        let mut plain_len = chunk.len();
        let mut iteration = 0usize;
        while plain_len < target {
            stream.extend_from_slice(&block_header(
                false,
                crate::zstd::constants::BLOCK_TYPE_RLE,
                rle_size,
            ));
            let byte = b'a' + (iteration % 26) as u8;
            stream.push(byte);
            let rle = vec![byte; 4096];
            // Fold the RLE run into the expected checksum in pieces.
            let mut left = rle_size as usize;
            while left > 0 {
                let n = left.min(rle.len());
                expected.update(&rle[..n]);
                left -= n;
            }
            stream.extend_from_slice(&block_header(
                false,
                crate::zstd::constants::BLOCK_TYPE_RAW,
                raw_block.len() as u32,
            ));
            stream.extend_from_slice(&raw_block);
            expected.update(&raw_block);
            plain_len += iteration_size;
            iteration += 1;
        }
        // The raw block that fills the frame is its last block.
        let last_header_at = stream.len() - raw_block.len() - 3;
        stream[last_header_at] |= 1;
        assert!(plain_len > 100 * 1024 * 1024, "assembled {plain_len} bytes");
        stream.extend_from_slice(&(expected.digest() as u32).to_le_bytes());

        let mut d = ZstdBlockStreamingDecoder::new();
        let mut decoded = Xxh64::new();
        let mut total = 0usize;
        let mut max_window = 0usize;
        let mut max_out = 0usize;
        for piece in stream.chunks(32 * 1024) {
            let out = d.write(piece).unwrap();
            decoded.update(&out);
            total += out.len();
            max_out = max_out.max(out.len());
            max_window = max_window.max(d.retained_window_bytes());
        }
        let tail = d.finish().unwrap();
        decoded.update(&tail);
        total += tail.len();
        assert_eq!(total, plain_len);
        assert_eq!(decoded.digest(), expected.digest());
        assert!(
            max_window <= 1024 * 1024 + 128 * 1024,
            "retained window grew to {max_window}"
        );
        assert!(
            max_out <= OUTPUT_SOFT_LIMIT + 128 * 1024,
            "call returned {max_out}"
        );
    }

    #[test]
    fn history_is_trimmed_to_max_window_between_blocks() {
        // Our encoder emits single-segment frames (Window_Size =
        // content), so trimming only shows up under a smaller
        // max_window. Build a mixed frame: one 128 KiB compressed chunk
        // (its matches stay inside the chunk), then RLE and raw blocks,
        // under a 1 MiB declared window but a 512 KiB retention cap.
        let chunk = text_like(128 * 1024);
        let (compressed_blocks, _) = embedded_blocks(
            &crate::zstd::encoder::block::encode_frame_compressed(&chunk, 1).unwrap(),
        );
        let raw_block = lcg_bytes(33, 8 * 1024);

        let mut stream = Vec::new();
        stream.extend_from_slice(&MAGIC_NUMBER.to_le_bytes());
        stream.push(0x04); // content checksum, window descriptor present
        stream.push(10 << 3); // window_log 20 → 1 MiB declared window
        let mut expected = chunk.clone();
        stream.extend_from_slice(&compressed_blocks);
        let mut last_header_at = 0usize;
        for i in 0..12usize {
            let rle_byte = b'a' + i as u8;
            stream.extend_from_slice(&block_header(
                false,
                crate::zstd::constants::BLOCK_TYPE_RLE,
                128 * 1024,
            ));
            stream.push(rle_byte);
            expected.extend(std::iter::repeat(rle_byte).take(128 * 1024));
            last_header_at = stream.len();
            stream.extend_from_slice(&block_header(
                false,
                crate::zstd::constants::BLOCK_TYPE_RAW,
                raw_block.len() as u32,
            ));
            stream.extend_from_slice(&raw_block);
            expected.extend_from_slice(&raw_block);
        }
        stream[last_header_at] |= 1;
        let mut expected_digest = Xxh64::new();
        for piece in expected.chunks(1000) {
            expected_digest.update(piece);
        }
        stream.extend_from_slice(&(expected_digest.digest() as u32).to_le_bytes());

        let mut d = ZstdBlockStreamingDecoder::with_max_window(512 * 1024);
        let mut got = Vec::new();
        let mut max_window = 0usize;
        for piece in stream.chunks(1000) {
            got.extend_from_slice(&d.write(piece).unwrap());
            max_window = max_window.max(d.retained_window_bytes());
        }
        got.extend_from_slice(&d.finish().unwrap());
        assert_eq!(got, expected);
        assert!(
            max_window <= 512 * 1024 + 128 * 1024,
            "retained window grew to {max_window}"
        );
        assert!(max_window >= 512 * 1024, "never reached the retention cap");
        // The same stream is one-shot decodable (the frame is valid).
        assert_eq!(
            crate::zstd::decompress(&stream, u32::MAX).unwrap(),
            expected
        );
    }

    #[test]
    fn truncated_and_corrupt_streams_are_named() {
        let frame =
            crate::zstd::encoder::block::encode_frame_compressed(&text_like(80_000), 3).unwrap();

        // Truncated before the last block.
        let mut d = ZstdBlockStreamingDecoder::new();
        d.write(&frame[..frame.len() / 2]).unwrap();
        let err = d.finish().unwrap_err().to_string();
        assert!(err.contains("stream ends mid-frame"), "{err}");

        // Truncated inside the checksum.
        let mut d = ZstdBlockStreamingDecoder::new();
        d.write(&frame[..frame.len() - 2]).unwrap();
        let err = d.finish().unwrap_err().to_string();
        assert!(err.contains("stream ends mid-frame"), "{err}");

        // Trailing bytes that are not a magic number.
        let mut d = ZstdBlockStreamingDecoder::new();
        d.write(&frame).unwrap();
        d.write(&[0x01, 0x02]).unwrap();
        let err = d.finish().unwrap_err().to_string();
        assert!(err.contains("trailing 2 bytes"), "{err}");

        // Bad magic.
        let err = ZstdBlockStreamingDecoder::new()
            .write(&[0xDE, 0xAD, 0xBE, 0xEF])
            .unwrap_err()
            .to_string();
        assert!(err.contains("invalid ZSTD magic"), "{err}");

        // Checksum mismatch.
        let mut bad = frame.clone();
        let last = bad.len() - 1;
        bad[last] ^= 0xFF;
        let mut d = ZstdBlockStreamingDecoder::new();
        let err = d.write(&bad).unwrap_err().to_string();
        assert!(err.contains("frame checksum mismatch"), "{err}");

        // Reserved block type.
        let mut reserved = Vec::new();
        reserved.extend_from_slice(&MAGIC_NUMBER.to_le_bytes());
        reserved.push(0x00);
        reserved.push(0x10);
        reserved.extend_from_slice(&block_header(true, 3, 10));
        let err = ZstdBlockStreamingDecoder::new()
            .write(&reserved)
            .unwrap_err()
            .to_string();
        assert!(err.contains("reserved block type"), "{err}");

        // Empty input is a clean (empty) stream.
        assert!(ZstdBlockStreamingDecoder::new()
            .finish()
            .unwrap()
            .is_empty());
    }

    #[test]
    fn window_cap_names_the_knob_when_a_match_exceeds_it() {
        // Multi-block: the cap is applied between blocks, so the frame
        // must span more than one 128 KiB block for a match to cross it.
        let data = text_like(300_000);
        let stream = crate::zstd::encoder::block::encode_frame_compressed(&data, 3).unwrap();
        let mut d = ZstdBlockStreamingDecoder::with_max_window(1);
        let err = d.write(&stream).unwrap_err().to_string();
        assert!(err.contains("max_window"), "{err}");
        assert!(err.contains("history capped at 1 bytes"), "{err}");
        // The same stream decodes with the default cap.
        let mut d = ZstdBlockStreamingDecoder::new();
        let mut got = d.write(&stream).unwrap();
        got.extend(d.finish().unwrap());
        assert_eq!(got, data);
    }

    #[test]
    fn zstd_reader_decodes_over_read() {
        use std::io::Read;
        let data = text_like(300_000);
        let stream = crate::zstd::encoder::block::encode_frame_compressed(&data, 3).unwrap();
        let mut reader = zstd_reader(std::io::Cursor::new(&stream));
        let mut out = Vec::new();
        reader.read_to_end(&mut out).unwrap();
        assert_eq!(out, data);

        let mut small =
            zstd_reader_with_max_window(std::io::Cursor::new(&stream), DEFAULT_MAX_WINDOW);
        let mut out = Vec::new();
        let mut buf = [0u8; 39];
        loop {
            let n = small.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        assert_eq!(out, data);
    }
}
