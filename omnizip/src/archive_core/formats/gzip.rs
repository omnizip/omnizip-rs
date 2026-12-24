//! GZIP single-file format (RFC 1952) — port of
//! `omnizip/formats/gzip.rb`. Header + raw DEFLATE + CRC32/ISIZE
//! trailer; multi-member on decode.
#![forbid(unsafe_code)]

use crate::archive_core::error::ArchiveError;
use crate::codecs::{CodecId, DecoderReader, OmnizipError, StreamingDecoder};
use crate::libdeflate::inflate::RawDeflateDecoder;
pub const GZIP_MAGIC: [u8; 2] = [0x1F, 0x8B];
pub const CM_DEFLATE: u8 = 8;

pub const FTEXT: u8 = 0x01;
pub const FHCRC: u8 = 0x02;
pub const FEXTRA: u8 = 0x04;
pub const FNAME: u8 = 0x08;
pub const FCOMMENT: u8 = 0x10;

pub const OS_UNIX: u8 = 3;

/// Parsed member header metadata.
#[derive(Clone, Debug, Default)]
pub struct GzipMetadata {
    pub mtime: u32,
    pub original_name: Option<String>,
    pub comment: Option<String>,
    pub os: u8,
}

/// Options for [`compress`].
#[derive(Clone, Debug)]
pub struct GzipOptions {
    /// Compression level 0-9.
    pub level: u8,
    /// Original filename (FNAME field); None omits it.
    pub original_name: Option<String>,
    /// MTIME field (unix seconds; 0 = none).
    pub mtime: u32,
}

impl Default for GzipOptions {
    fn default() -> Self {
        Self {
            level: 6,
            original_name: None,
            mtime: 0,
        }
    }
}

/// CRC-32 (IEEE, reflected) — the gzip trailer checksum.
#[must_use]
pub fn crc32(data: &[u8]) -> u32 {
    let mut table = [0u32; 256];
    for (i, slot) in table.iter_mut().enumerate() {
        let mut c = i as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
        }
        *slot = c;
    }
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc = table[((crc ^ u32::from(b)) & 0xFF) as usize] ^ (crc >> 8);
    }
    !crc
}

/// Compress `input` into a complete gzip member.
///
/// # Errors
///
/// Returns [`ArchiveError::InvalidArchive`] on internal deflate
/// failure.
pub fn compress(input: &[u8], options: &GzipOptions) -> Result<Vec<u8>, ArchiveError> {
    let mut out = Vec::with_capacity(input.len() / 2 + 32);

    // Header: magic, CM=8, FLG, MTIME, XFL (level hint), OS.
    out.extend_from_slice(&GZIP_MAGIC);
    out.push(CM_DEFLATE);
    let mut flags = 0u8;
    if options.original_name.is_some() {
        flags |= FNAME;
    }
    out.push(flags);
    out.extend_from_slice(&options.mtime.to_le_bytes());
    out.push(match options.level {
        9 => 2,
        1 => 4,
        _ => 0,
    });
    out.push(OS_UNIX);

    if let Some(name) = &options.original_name {
        out.extend_from_slice(name.as_bytes());
        out.push(0);
    }

    // Raw DEFLATE body (dynamic-Huffman when it wins, stored as fallback).
    let body = crate::libdeflate::deflate_dynamic::deflate_dynamic_huffman(input)
        .map_err(|e| ArchiveError::InvalidArchive(format!("deflate: {e}")))?;
    let body = match body {
        Some(b) => b,
        None => crate::libdeflate::deflate::deflate_stored(input)
            .map_err(|e| ArchiveError::InvalidArchive(format!("deflate-stored: {e}")))?,
    };
    out.extend_from_slice(&body);

    // Trailer: CRC32 + ISIZE (mod 2^32).
    out.extend_from_slice(&crc32(input).to_le_bytes());
    out.extend_from_slice(&(input.len() as u32).to_le_bytes());
    Ok(out)
}

/// Decompress a (possibly multi-member) gzip stream, verifying each
/// member's CRC32 and ISIZE trailer.
///
/// # Errors
///
/// [`ArchiveError::InvalidArchive`] on malformed structure and
/// [`ArchiveError::Checksum`] on trailer mismatch.
pub fn decompress(input: &[u8]) -> Result<Vec<u8>, ArchiveError> {
    let mut out = Vec::new();
    let mut cursor = 0usize;
    while cursor < input.len() {
        let member_end = decompress_member(input, cursor, &mut out)?;
        cursor = member_end;
    }
    Ok(out)
}

/// Decompressed metadata + output for a single-member stream.
///
/// # Errors
///
/// As [`decompress`].
pub fn decompress_with_metadata(input: &[u8]) -> Result<(GzipMetadata, Vec<u8>), ArchiveError> {
    let mut out = Vec::new();
    let end = decompress_member(input, 0, &mut out)?;
    if end != input.len() {
        return Err(ArchiveError::InvalidArchive(
            "trailing bytes after single gzip member".into(),
        ));
    }
    let ((meta, _flags), _off) = parse_header(input)?;
    Ok((meta, out))
}

fn decompress_member(input: &[u8], start: usize, out: &mut Vec<u8>) -> Result<usize, ArchiveError> {
    let ((meta, flags), mut data_offset) = parse_header_at(input, start)?;

    let _ = meta;

    // Legacy double-header members (written before the RFC 1952 fix)
    // carry zlib's own 10-byte GZIP header before the raw DEFLATE
    // body; the Ruby reader skips it. A raw DEFLATE stream cannot
    // start with 1F 8B (the low three bits would be reserved BTYPE 3).
    if input.get(data_offset..data_offset + 2) == Some(&GZIP_MAGIC) {
        data_offset += 10;
    }

    // Find the DEFLATE stream end by inflating from data_offset: the
    // in-house inflate returns the output; we then need to know how
    // many input bytes it consumed. It does not report that, so
    // inflate incrementally is not available — instead inflate with a
    // generous expected length and then locate the trailer by trying
    // every byte offset is wrong. We use a dedicated scan: inflate
    // assumes the stream is a prefix of `input[data_offset..]` and
    // stops at the final block; the trailer follows immediately.
    // Since `inflate` consumes exactly the deflate stream, we re-find
    // its end with a bounds search using the known ISIZE/CRC check at
    // candidate positions.
    let tail = &input[data_offset..];
    let (decompressed, consumed) = inflate_prefix(tail, out)?;

    let _ = flags;
    let trailer_at = data_offset + consumed;
    let trailer = input
        .get(trailer_at..trailer_at + 8)
        .ok_or_else(|| ArchiveError::InvalidArchive("gzip trailer truncated".into()))?;
    let stored_crc = u32::from_le_bytes([trailer[0], trailer[1], trailer[2], trailer[3]]);
    let stored_isize = u32::from_le_bytes([trailer[4], trailer[5], trailer[6], trailer[7]]);
    let crc = crc32(&decompressed);
    if stored_crc != crc {
        return Err(ArchiveError::Checksum(format!(
            "gzip CRC32: stored {stored_crc:08X}, computed {crc:08X}"
        )));
    }
    if stored_isize != (decompressed.len() as u32) {
        return Err(ArchiveError::Checksum(format!(
            "gzip ISIZE: stored {stored_isize}, actual {}",
            decompressed.len()
        )));
    }
    Ok(trailer_at + 8)
}

/// Inflate the raw DEFLATE stream at the front of `input`, appending
/// the output to `out` and returning `(output, consumed_input_bytes)`.
fn inflate_prefix(input: &[u8], out: &mut Vec<u8>) -> Result<(Vec<u8>, usize), ArchiveError> {
    // The hint only sizes the first allocation; inflate's expansion
    // cap (1032× the input) is unreachable by valid streams, so one
    // pass suffices — corrupt input fails fast with a real error
    // instead of retrying with ever-larger buffers.
    let hint = (input.len() * 4).max(64);
    match crate::libdeflate::inflate::inflate_with_consumed(input, hint) {
        Ok((data, consumed)) => {
            out.extend_from_slice(&data);
            Ok((data, consumed))
        }
        Err(e) => Err(ArchiveError::InvalidArchive(format!("inflate: {e}"))),
    }
}

type HeaderParts = ((GzipMetadata, u8), usize);

fn parse_header(input: &[u8]) -> Result<HeaderParts, ArchiveError> {
    parse_header_at(input, 0)
}

fn parse_header_at(input: &[u8], start: usize) -> Result<HeaderParts, ArchiveError> {
    let bad = |m: &str| ArchiveError::InvalidArchive(format!("gzip header: {m}"));
    let d = input.get(start..).ok_or_else(|| bad("truncated"))?;
    if d.len() < 10 {
        return Err(bad("shorter than the 10-byte minimum"));
    }
    if d[0..2] != GZIP_MAGIC {
        return Err(bad("bad magic"));
    }
    if d[2] != CM_DEFLATE {
        return Err(bad("compression method is not deflate"));
    }
    let flags = d[3];
    let mtime = u32::from_le_bytes([d[4], d[5], d[6], d[7]]);
    let os = d[9];

    let mut pos = 10usize;
    if flags & FEXTRA != 0 {
        if d.len() < pos + 2 {
            return Err(bad("truncated FEXTRA length"));
        }
        let xlen = u16::from_le_bytes([d[pos], d[pos + 1]]) as usize;
        pos += 2 + xlen;
    }
    let mut original_name = None;
    if flags & FNAME != 0 {
        let end = d[pos..]
            .iter()
            .position(|&b| b == 0)
            .map(|p| pos + p)
            .ok_or_else(|| bad("unterminated FNAME"))?;
        original_name = Some(
            String::from_utf8_lossy(&d[pos..end])
                .trim_end_matches('\0')
                .to_string(),
        );
        pos = end + 1;
    }
    let mut comment = None;
    if flags & FCOMMENT != 0 {
        let end = d[pos..]
            .iter()
            .position(|&b| b == 0)
            .map(|p| pos + p)
            .ok_or_else(|| bad("unterminated FCOMMENT"))?;
        comment = Some(String::from_utf8_lossy(&d[pos..end]).into_owned());
        pos = end + 1;
    }
    if flags & FHCRC != 0 {
        pos += 2;
    }
    if pos > d.len() {
        return Err(bad("header fields run past the member"));
    }
    Ok((
        (
            GzipMetadata {
                mtime,
                original_name,
                comment,
                os,
            },
            flags,
        ),
        start + pos,
    ))
}

/// Incremental RFC 1952 gzip decoder: accepts compressed chunks of any
/// size, emits decoded bytes incrementally, and verifies each member's
/// CRC32 + ISIZE trailer. Concatenated members are decoded in order.
pub struct GzipStreamingDecoder {
    buf: Vec<u8>,
    buf_base: u64,
    phase: GzipPhase,
    header_flags: u8,
}

enum GzipPhase {
    Between,
    Header,
    ExtraLen,
    Extra {
        remaining: usize,
    },
    Name,
    Comment,
    HeaderCrc,
    DeflateStart,
    Deflate {
        decoder: RawDeflateDecoder,
        crc_raw: u32,
        isize: u32,
    },
    Trailer {
        crc_raw: u32,
        isize: u32,
    },
}

impl GzipStreamingDecoder {
    /// Construct a fresh streaming gzip decoder.
    #[must_use]
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            buf_base: 0,
            phase: GzipPhase::Between,
            header_flags: 0,
        }
    }

    fn enter_next_header_part(&mut self) {
        if self.header_flags & FEXTRA != 0 {
            self.header_flags &= !FEXTRA;
            self.phase = GzipPhase::ExtraLen;
        } else if self.header_flags & FNAME != 0 {
            self.header_flags &= !FNAME;
            self.phase = GzipPhase::Name;
        } else if self.header_flags & FCOMMENT != 0 {
            self.header_flags &= !FCOMMENT;
            self.phase = GzipPhase::Comment;
        } else if self.header_flags & FHCRC != 0 {
            self.header_flags &= !FHCRC;
            self.phase = GzipPhase::HeaderCrc;
        } else {
            self.phase = GzipPhase::DeflateStart;
        }
    }
}

impl Default for GzipStreamingDecoder {
    fn default() -> Self {
        Self::new()
    }
}

fn gzip_stream_err(reason: impl Into<String>) -> OmnizipError {
    OmnizipError::DecodeFailed {
        codec: CodecId::DEFLATE,
        reason: reason.into(),
    }
}

impl StreamingDecoder for GzipStreamingDecoder {
    #[allow(clippy::too_many_lines)]
    fn write(&mut self, input: &[u8]) -> Result<Vec<u8>, OmnizipError> {
        self.buf.extend_from_slice(input);
        let mut out = Vec::new();
        let mut chunk = vec![0u8; 32 * 1024];
        loop {
            let phase = std::mem::replace(&mut self.phase, GzipPhase::Between);
            match phase {
                GzipPhase::Between => {
                    if self.buf.is_empty() {
                        self.phase = GzipPhase::Between;
                        break;
                    }
                    self.phase = GzipPhase::Header;
                }
                GzipPhase::Header => {
                    if self.buf.len() < 10 {
                        self.phase = GzipPhase::Header;
                        break;
                    }
                    if self.buf[..2] != GZIP_MAGIC {
                        return Err(gzip_stream_err("gzip header: bad magic"));
                    }
                    if self.buf[2] != CM_DEFLATE {
                        return Err(gzip_stream_err(
                            "gzip header: compression method is not deflate",
                        ));
                    }
                    self.header_flags = self.buf[3];
                    self.buf.drain(..10);
                    self.enter_next_header_part();
                }
                GzipPhase::ExtraLen => {
                    if self.buf.len() < 2 {
                        self.phase = GzipPhase::ExtraLen;
                        break;
                    }
                    let xlen = usize::from(u16::from_le_bytes([self.buf[0], self.buf[1]]));
                    self.buf.drain(..2);
                    if xlen == 0 {
                        self.enter_next_header_part();
                    } else {
                        self.phase = GzipPhase::Extra { remaining: xlen };
                    }
                }
                GzipPhase::Extra { mut remaining } => {
                    if self.buf.is_empty() {
                        self.phase = GzipPhase::Extra { remaining };
                        break;
                    }
                    let take = remaining.min(self.buf.len());
                    self.buf.drain(..take);
                    remaining -= take;
                    if remaining == 0 {
                        self.enter_next_header_part();
                    } else {
                        self.phase = GzipPhase::Extra { remaining };
                    }
                }
                kind @ (GzipPhase::Name | GzipPhase::Comment) => {
                    if let Some(end) = self.buf.iter().position(|&b| b == 0) {
                        self.buf.drain(..=end);
                        self.enter_next_header_part();
                    } else {
                        self.buf.clear();
                        self.phase = kind;
                        break;
                    }
                }
                GzipPhase::HeaderCrc => {
                    if self.buf.len() < 2 {
                        self.phase = GzipPhase::HeaderCrc;
                        break;
                    }
                    self.buf.drain(..2);
                    self.enter_next_header_part();
                }
                GzipPhase::DeflateStart => {
                    if self.buf.len() < 2 {
                        self.phase = GzipPhase::DeflateStart;
                        break;
                    }
                    // Legacy double-header members (written before the
                    // RFC 1952 fix) carry a second 10-byte gzip header
                    // before the raw DEFLATE body; skip it like the
                    // one-shot decoder does.
                    if self.buf[..2] == GZIP_MAGIC {
                        if self.buf.len() < 10 {
                            self.phase = GzipPhase::DeflateStart;
                            break;
                        }
                        self.buf.drain(..10);
                    }
                    self.buf_base = 0;
                    self.phase = GzipPhase::Deflate {
                        decoder: RawDeflateDecoder::new(),
                        crc_raw: 0xFFFF_FFFF,
                        isize: 0,
                    };
                }
                GzipPhase::Deflate {
                    mut decoder,
                    mut crc_raw,
                    mut isize,
                } => {
                    let mut finished = false;
                    loop {
                        let unread =
                            usize::try_from(decoder.input_offset().saturating_sub(self.buf_base))
                                .unwrap_or(self.buf.len())
                                .min(self.buf.len());
                        let progress = decoder
                            .decode(&self.buf[unread..], &mut chunk)
                            .map_err(|e| gzip_stream_err(e.to_string()))?;
                        if progress.bytes_written > 0 {
                            let written = &chunk[..progress.bytes_written];
                            crc_raw = crate::checksum::crc32_update_raw(crc_raw, written);
                            let written_len = u32::try_from(written.len())
                                .map_err(|_| gzip_stream_err("gzip chunk too large"))?;
                            isize = isize.wrapping_add(written_len);
                            out.extend_from_slice(written);
                        }
                        if decoder.is_finished() {
                            finished = true;
                            break;
                        }
                        if progress.bytes_consumed == 0 && progress.bytes_written == 0 {
                            break;
                        }
                    }
                    let safe = decoder.consumed_input_offset();
                    if safe > self.buf_base {
                        let drop_n = usize::try_from(safe - self.buf_base)
                            .unwrap_or(self.buf.len())
                            .min(self.buf.len());
                        self.buf.drain(..drop_n);
                        self.buf_base += drop_n as u64;
                    }
                    if finished {
                        self.buf_base = 0;
                        self.phase = GzipPhase::Trailer { crc_raw, isize };
                    } else {
                        self.phase = GzipPhase::Deflate {
                            decoder,
                            crc_raw,
                            isize,
                        };
                        break;
                    }
                }
                GzipPhase::Trailer { crc_raw, isize } => {
                    if self.buf.len() < 8 {
                        self.phase = GzipPhase::Trailer { crc_raw, isize };
                        break;
                    }
                    let stored_crc =
                        u32::from_le_bytes([self.buf[0], self.buf[1], self.buf[2], self.buf[3]]);
                    let stored_isize =
                        u32::from_le_bytes([self.buf[4], self.buf[5], self.buf[6], self.buf[7]]);
                    let computed_crc = !crc_raw;
                    if stored_crc != computed_crc {
                        return Err(gzip_stream_err(format!(
                            "gzip CRC32: stored {stored_crc:08X}, computed {computed_crc:08X}"
                        )));
                    }
                    if stored_isize != isize {
                        return Err(gzip_stream_err(format!(
                            "gzip ISIZE: stored {stored_isize}, actual {isize}"
                        )));
                    }
                    self.buf.drain(..8);
                    self.phase = GzipPhase::Between;
                }
            }
        }
        Ok(out)
    }

    fn finish(self) -> Result<Vec<u8>, OmnizipError> {
        if matches!(&self.phase, GzipPhase::Between) && self.buf.is_empty() {
            return Ok(Vec::new());
        }
        let reason = match self.phase {
            GzipPhase::Deflate { .. } => "unexpected end of DEFLATE input",
            GzipPhase::Trailer { .. } => "gzip trailer truncated",
            GzipPhase::Header
            | GzipPhase::ExtraLen
            | GzipPhase::Extra { .. }
            | GzipPhase::Name
            | GzipPhase::Comment
            | GzipPhase::HeaderCrc
            | GzipPhase::DeflateStart => "unexpected end of gzip header",
            GzipPhase::Between => "unexpected trailing bytes",
        };
        Err(gzip_stream_err(reason))
    }
}

/// [`std::io::Read`] adapter over a gzip-compressed source.
pub type GzipReader<R> = DecoderReader<R, GzipStreamingDecoder>;

/// Wrap a gzip-compressed `Read` source in incremental decoding.
#[must_use]
pub fn gzip_reader<R: std::io::Read>(reader: R) -> GzipReader<R> {
    DecoderReader::new(reader, GzipStreamingDecoder::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let data = b"hello hello hello hello hello".repeat(10);
        let gz = compress(&data, &GzipOptions::default()).unwrap();
        let back = decompress(&gz).unwrap();
        assert_eq!(back, data);
    }

    #[test]
    fn system_gzip_decodes() {
        // `printf 'hello world\n' | gzip -9 -N` (system gzip 1.12,
        // no FNAME because stdin carries no name).
        let gz: [u8; 32] = [
            0x1F, 0x8B, 0x08, 0x00, 0xBF, 0xCD, 0x8B, 0x6A, 0x02, 0x03, 0xCB, 0x48, 0xCD, 0xC9,
            0xC9, 0x57, 0x28, 0xCF, 0x2F, 0xCA, 0x49, 0xE1, 0x02, 0x00, 0x2D, 0x3B, 0x08, 0xAF,
            0x0C, 0x00, 0x00, 0x00,
        ];
        let (meta, out) = decompress_with_metadata(&gz).unwrap();
        assert_eq!(out, b"hello world\n");
        assert_eq!(meta.original_name, None);
    }

    #[test]
    fn multi_member() {
        let a = compress(b"first ", &GzipOptions::default()).unwrap();
        let mut b = compress(b"second", &GzipOptions::default()).unwrap();
        let mut both = a;
        both.append(&mut b);
        assert_eq!(decompress(&both).unwrap(), b"first second");
    }

    #[test]
    fn legacy_double_header_member_decodes() {
        // Member written by the pre-fix writer: outer RFC 1952 header
        // followed by zlib's own 10-byte gzip header and raw DEFLATE.
        let legacy: [u8; 62] = [
            0x1F, 0x8B, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0x1F, 0x8B, 0x08, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x13, 0xCB, 0x49, 0x4D, 0x4F, 0x4C, 0xAE, 0x54, 0x48,
            0xC9, 0x2F, 0x4D, 0xCA, 0x49, 0x55, 0xC8, 0x48, 0x4D, 0x4C, 0x49, 0x2D, 0x52, 0x28,
            0x48, 0xAC, 0xCC, 0xC9, 0x4F, 0x4C, 0x51, 0xC8, 0x19, 0x3E, 0x92, 0x00, 0x92, 0xF1,
            0x42, 0x7B, 0xE8, 0x00, 0x00, 0x00,
        ];
        assert_eq!(
            decompress(&legacy).unwrap(),
            b"legacy double header payload ".repeat(8)
        );
    }

    #[test]
    fn crc_is_standard() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    fn decode_gzip_in_chunks(gz: &[u8], chunk: usize) -> Result<Vec<u8>, OmnizipError> {
        let mut d = GzipStreamingDecoder::new();
        let mut got = Vec::new();
        let mut i = 0;
        while i < gz.len() {
            let n = chunk.min(gz.len() - i);
            got.extend_from_slice(&d.write(&gz[i..i + n])?);
            i += n;
        }
        got.extend_from_slice(&d.finish()?);
        Ok(got)
    }

    #[test]
    fn streaming_decoder_round_trips_across_chunk_sizes() {
        let payload: Vec<u8> = (0..40_000u32)
            .map(|i| ((i * 11 + i / 7) % 251) as u8)
            .collect();
        let opts = GzipOptions {
            original_name: Some("payload.bin".into()),
            ..GzipOptions::default()
        };
        let gz = compress(&payload, &opts).unwrap();
        for chunk in [1usize, 2, 7, 64, 4096, gz.len()] {
            assert_eq!(
                decode_gzip_in_chunks(&gz, chunk).unwrap(),
                payload,
                "chunk {chunk}"
            );
        }
    }

    #[test]
    fn streaming_decoder_handles_multi_member() {
        let a = compress(b"first member payload", &GzipOptions::default()).unwrap();
        let b = compress(b"second member payload", &GzipOptions::default()).unwrap();
        let mut both = a;
        both.extend_from_slice(&b);
        for chunk in [1usize, 5, 64] {
            assert_eq!(
                decode_gzip_in_chunks(&both, chunk).unwrap(),
                b"first member payloadsecond member payload"
            );
        }
    }

    #[test]
    fn streaming_decoder_skips_optional_header_fields() {
        let payload = b"optional header fields payload";
        let base = compress(payload, &GzipOptions::default()).unwrap();
        let body = &base[10..base.len() - 8];
        let mut gz = Vec::new();
        gz.extend_from_slice(&GZIP_MAGIC);
        gz.push(CM_DEFLATE);
        gz.push(FEXTRA | FNAME | FCOMMENT | FHCRC);
        gz.extend_from_slice(&[0, 0, 0, 0, 0, 3]);
        gz.extend_from_slice(&4u16.to_le_bytes());
        gz.extend_from_slice(b"abcd");
        gz.extend_from_slice(b"name.txt\0");
        gz.extend_from_slice(b"a comment\0");
        gz.extend_from_slice(&[0, 0]);
        gz.extend_from_slice(body);
        gz.extend_from_slice(&base[base.len() - 8..]);
        assert_eq!(decompress(&gz).unwrap(), payload);
        assert_eq!(decode_gzip_in_chunks(&gz, 1).unwrap(), payload);
    }

    #[test]
    fn streaming_decoder_detects_crc_and_truncation() {
        let payload = b"checksum me checksum me";
        let gz = compress(payload, &GzipOptions::default()).unwrap();

        let mut bad_crc = gz.clone();
        let trailer = bad_crc.len() - 8;
        bad_crc[trailer] ^= 0xFF;
        let err = decode_gzip_in_chunks(&bad_crc, 3).unwrap_err();
        assert!(err.to_string().contains("CRC32"), "{err}");

        let mut d = GzipStreamingDecoder::new();
        let cut = gz.len() - 3;
        d.write(&gz[..cut]).unwrap();
        assert!(d.finish().is_err());

        assert!(GzipStreamingDecoder::new().finish().unwrap().is_empty());
    }

    #[test]
    fn gzip_reader_decodes_over_read() {
        use std::io::Read;
        let payload: Vec<u8> = (0..30_000u32).map(|i| (i % 239) as u8).collect();
        let gz = compress(&payload, &GzipOptions::default()).unwrap();
        let mut r = gzip_reader(std::io::Cursor::new(gz));
        let mut out = Vec::new();
        r.read_to_end(&mut out).unwrap();
        assert_eq!(out, payload);
    }
}
