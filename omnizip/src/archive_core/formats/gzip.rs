//! GZIP single-file format (RFC 1952) — port of
//! `omnizip/formats/gzip.rb`. Header + raw DEFLATE + CRC32/ISIZE
//! trailer; multi-member on decode.
#![forbid(unsafe_code)]

use crate::archive_core::error::ArchiveError;
use crate::codecs::{CodecId, DecoderReader, OmnizipError, StreamingDecoder};
use crate::libdeflate::deflate_dynamic::DeflateStreamingEncoder;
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
    let mut crc = Crc32::new();
    crc.update(data);
    crc.finalize()
}

/// CRC-32 (IEEE, reflected) sliced-by-8 lookup tables.
///
/// `CRC32_TABLES[0]` is the classic byte table; tables 1..8 are the
/// precomputed shifts used to consume eight input bytes per iteration
/// (Intel slicing-by-8). Results are bit-identical to the byte loop.
const CRC32_TABLES: [[u32; 256]; 8] = build_crc32_tables();

const fn build_crc32_tables() -> [[u32; 256]; 8] {
    let mut tables = [[0u32; 256]; 8];
    let mut i = 0usize;
    while i < 256 {
        let mut c = i as u32;
        let mut bit = 0;
        while bit < 8 {
            c = if c & 1 != 0 {
                0xEDB8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
            bit += 1;
        }
        tables[0][i] = c;
        i += 1;
    }
    let mut t = 1usize;
    while t < 8 {
        let mut i = 0usize;
        while i < 256 {
            let prev = tables[t - 1][i];
            tables[t][i] = (prev >> 8) ^ tables[0][(prev & 0xFF) as usize];
            i += 1;
        }
        t += 1;
    }
    tables
}

/// Incremental CRC-32 state for streaming writers.
#[derive(Clone, Debug)]
pub struct Crc32 {
    state: u32,
}

impl Crc32 {
    /// Fresh state (empty input).
    #[must_use]
    pub fn new() -> Self {
        Self { state: 0xFFFF_FFFF }
    }

    /// Fold another chunk of input into the checksum.
    pub fn update(&mut self, data: &[u8]) {
        let mut crc = self.state;
        let mut chunks = data.chunks_exact(8);
        for chunk in &mut chunks {
            let lo = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]) ^ crc;
            let hi = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
            crc = CRC32_TABLES[7][(lo & 0xFF) as usize]
                ^ CRC32_TABLES[6][((lo >> 8) & 0xFF) as usize]
                ^ CRC32_TABLES[5][((lo >> 16) & 0xFF) as usize]
                ^ CRC32_TABLES[4][((lo >> 24) & 0xFF) as usize]
                ^ CRC32_TABLES[3][(hi & 0xFF) as usize]
                ^ CRC32_TABLES[2][((hi >> 8) & 0xFF) as usize]
                ^ CRC32_TABLES[1][((hi >> 16) & 0xFF) as usize]
                ^ CRC32_TABLES[0][((hi >> 24) & 0xFF) as usize];
        }
        for &b in chunks.remainder() {
            crc = CRC32_TABLES[0][((crc ^ u32::from(b)) & 0xFF) as usize] ^ (crc >> 8);
        }
        self.state = crc;
    }

    /// The checksum of everything fed so far.
    #[must_use]
    pub fn finalize(&self) -> u32 {
        !self.state
    }
}

impl Default for Crc32 {
    fn default() -> Self {
        Self::new()
    }
}

/// Emit the RFC 1952 member header (`MTIME`/`FNAME`/`XFL` per `options`).
fn write_member_header(out: &mut Vec<u8>, options: &GzipOptions) {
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
}

/// Compress `input` into a complete gzip member.
///
/// # Errors
///
/// Returns [`ArchiveError::InvalidArchive`] on internal deflate
/// failure.
pub fn compress(input: &[u8], options: &GzipOptions) -> Result<Vec<u8>, ArchiveError> {
    let mut out = Vec::with_capacity(input.len() / 2 + 32);
    write_member_header(&mut out, options);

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
    decompress_inner(input, None)
}

/// Like [`decompress`] but refuses to produce more than `max_output`
/// bytes across all members, bounding expansion before allocation
/// (bounded archive reads — RPM payloads, XAR entries, ...).
///
/// # Errors
///
/// [`ArchiveError::InvalidArchive`] on malformed structure,
/// [`ArchiveError::Checksum`] on trailer mismatch, or
/// [`ArchiveError::Security`] when the output would exceed `max_output`.
pub fn decompress_with_limit(input: &[u8], max_output: usize) -> Result<Vec<u8>, ArchiveError> {
    decompress_inner(input, Some(max_output))
}

fn decompress_inner(input: &[u8], max_output: Option<usize>) -> Result<Vec<u8>, ArchiveError> {
    let mut out = Vec::new();
    let mut cursor = 0usize;
    while cursor < input.len() {
        let remaining = max_output.map(|cap| cap.saturating_sub(out.len()));
        let member_end = decompress_member(input, cursor, &mut out, remaining)?;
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
    decompress_with_metadata_inner(input, None)
}

/// Like [`decompress_with_metadata`] but bounded by `max_output`
/// decompressed bytes (bounded single-file reads).
///
/// # Errors
///
/// As [`decompress`], plus [`ArchiveError::Security`] when the output
/// would exceed `max_output`.
pub fn decompress_with_metadata_and_limit(
    input: &[u8],
    max_output: usize,
) -> Result<(GzipMetadata, Vec<u8>), ArchiveError> {
    decompress_with_metadata_inner(input, Some(max_output))
}

fn decompress_with_metadata_inner(
    input: &[u8],
    max_output: Option<usize>,
) -> Result<(GzipMetadata, Vec<u8>), ArchiveError> {
    let mut out = Vec::new();
    let end = decompress_member(input, 0, &mut out, max_output)?;
    if end != input.len() {
        return Err(ArchiveError::InvalidArchive(
            "trailing bytes after single gzip member".into(),
        ));
    }
    let ((meta, _flags), _off) = parse_header(input)?;
    Ok((meta, out))
}

fn decompress_member(
    input: &[u8],
    start: usize,
    out: &mut Vec<u8>,
    max_output: Option<usize>,
) -> Result<usize, ArchiveError> {
    let ((meta, flags), mut data_offset) = parse_header_at(input, start)?;

    let _ = meta;

    // Legacy double-header members (written before the RFC 1952 fix)
    // carry zlib's own 10-byte GZIP header before the raw DEFLATE
    // body; the Ruby reader skips it. A raw DEFLATE stream cannot
    // start with 1F 8B (the low three bits would be reserved BTYPE 3).
    if input.get(data_offset..data_offset + 2) == Some(&GZIP_MAGIC) {
        data_offset = data_offset
            .checked_add(10)
            .filter(|&d| d <= input.len())
            .ok_or_else(|| {
                ArchiveError::InvalidArchive("gzip legacy double header truncated".into())
            })?;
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
    let (decompressed, consumed) = inflate_prefix(tail, out, max_output)?;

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
fn inflate_prefix(
    input: &[u8],
    out: &mut Vec<u8>,
    max_output: Option<usize>,
) -> Result<(Vec<u8>, usize), ArchiveError> {
    // The hint only sizes the first allocation; inflate's expansion
    // cap (1032× the input) is unreachable by valid streams, so one
    // pass suffices — corrupt input fails fast with a real error
    // instead of retrying with ever-larger buffers.
    let hint = (input.len() * 4).max(64);
    let result = match max_output {
        Some(limit) => {
            crate::libdeflate::inflate::inflate_with_consumed_limit(input, hint, Some(limit))
        }
        None => crate::libdeflate::inflate::inflate_with_consumed(input, hint),
    };
    match result {
        Ok((data, consumed)) => {
            if let Some(limit) = max_output {
                if data.len() > limit {
                    return Err(ArchiveError::Security(format!(
                        "gzip output exceeds the {limit}-byte read limit"
                    )));
                }
            }
            out.extend_from_slice(&data);
            Ok((data, consumed))
        }
        Err(e) => {
            let msg = e.to_string();
            if max_output.is_some() && msg.contains("-byte limit") {
                Err(ArchiveError::Security(format!("gzip: {msg}")))
            } else {
                Err(ArchiveError::InvalidArchive(format!("inflate: {e}")))
            }
        }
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
        if pos > d.len() {
            return Err(bad("FEXTRA length runs past the member"));
        }
    }
    let mut original_name = None;
    if flags & FNAME != 0 {
        let rest = d
            .get(pos..)
            .ok_or_else(|| bad("header fields run past the member"))?;
        let end = rest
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
        let rest = d
            .get(pos..)
            .ok_or_else(|| bad("header fields run past the member"))?;
        let end = rest
            .iter()
            .position(|&b| b == 0)
            .map(|p| pos + p)
            .ok_or_else(|| bad("unterminated FCOMMENT"))?;
        comment = Some(String::from_utf8_lossy(&d[pos..end]).into_owned());
        pos = end + 1;
    }
    if flags & FHCRC != 0 {
        pos = pos
            .checked_add(2)
            .ok_or_else(|| bad("header fields run past the member"))?;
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

/// Incremental RFC 1952 gzip encoder (omnizip-rs #924).
///
/// Feed plaintext chunks with [`write`](Self::write) — compressed bytes
/// come back as blocks fill — then call [`finish`](Self::finish) for the
/// final block and the CRC32/ISIZE trailer. The whole stream is one
/// gzip member, and the bytes returned by every call concatenated are
/// byte-identical to [`compress`] over the concatenated input: chunk
/// boundaries never change the output.
///
/// `options.level` selects the XFL hint byte only, exactly as in
/// [`compress`], whose body is always the level-6 dynamic-Huffman tier;
/// use [`with_level`](Self::with_level) for an explicit LZ77 tier.
pub struct GzipStreamingEncoder {
    header: Vec<u8>,
    deflate: DeflateStreamingEncoder,
    crc: Crc32,
    isize: u32,
    wrote_header: bool,
}

impl GzipStreamingEncoder {
    /// Stream with [`compress`]'s body tier and these member options.
    #[must_use]
    pub fn new(options: &GzipOptions) -> Self {
        Self::with_deflate(options, DeflateStreamingEncoder::new())
    }

    /// Like [`new`](Self::new) but with an explicit zlib level tier for
    /// the LZ77/deflate body (output then differs from [`compress`]).
    #[must_use]
    pub fn with_level(options: &GzipOptions, level: u8) -> Self {
        Self::with_deflate(options, DeflateStreamingEncoder::with_level(level))
    }

    fn with_deflate(options: &GzipOptions, deflate: DeflateStreamingEncoder) -> Self {
        let mut header = Vec::with_capacity(18);
        write_member_header(&mut header, options);
        Self {
            header,
            deflate,
            crc: Crc32::new(),
            isize: 0,
            wrote_header: false,
        }
    }

    /// Feed plaintext; returns the gzip bytes completed so far (the
    /// member header on the first call). `input` may be any size.
    pub fn write(&mut self, input: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        if !self.wrote_header {
            self.wrote_header = true;
            out.extend_from_slice(&self.header);
        }
        if input.is_empty() {
            return out;
        }
        self.crc.update(input);
        self.isize = self.isize.wrapping_add(input.len() as u32);
        out.extend_from_slice(&self.deflate.write(input));
        out
    }

    /// End of input: flush the final block and the CRC32 + ISIZE
    /// trailer.
    ///
    /// # Errors
    ///
    /// Returns [`ArchiveError::InvalidArchive`] on internal deflate
    /// failure.
    pub fn finish(self) -> Result<Vec<u8>, ArchiveError> {
        let Self {
            header,
            deflate,
            crc,
            isize,
            wrote_header,
        } = self;
        let mut out = Vec::new();
        if !wrote_header {
            out.extend_from_slice(&header);
        }
        out.extend_from_slice(
            &deflate
                .finish()
                .map_err(|e| ArchiveError::InvalidArchive(format!("deflate: {e}")))?,
        );
        out.extend_from_slice(&crc.finalize().to_le_bytes());
        out.extend_from_slice(&isize.to_le_bytes());
        Ok(out)
    }
}

/// [`std::io::Write`] adapter that gzip-compresses everything written
/// into an inner writer (`flate2::write::GzEncoder` replacement for
/// omnizip-rs #924).
///
/// Call [`finish`](Self::finish) to emit the final block and trailer and
/// recover the inner writer; dropping without `finish` leaves the member
/// truncated.
pub struct GzipWriter<W: std::io::Write> {
    inner: W,
    encoder: GzipStreamingEncoder,
}

impl<W: std::io::Write> GzipWriter<W> {
    /// Wrap `inner` with the member options of [`compress`].
    #[must_use]
    pub fn new(inner: W, options: &GzipOptions) -> Self {
        Self {
            inner,
            encoder: GzipStreamingEncoder::new(options),
        }
    }

    /// Like [`new`](Self::new) with an explicit zlib level tier.
    #[must_use]
    pub fn with_level(inner: W, options: &GzipOptions, level: u8) -> Self {
        Self {
            inner,
            encoder: GzipStreamingEncoder::with_level(options, level),
        }
    }

    /// Borrow the inner writer.
    #[must_use]
    pub fn get_ref(&self) -> &W {
        &self.inner
    }

    /// Emit the final block and trailer, flush, and return the inner
    /// writer.
    ///
    /// # Errors
    ///
    /// Propagates inner-writer I/O errors.
    pub fn finish(self) -> std::io::Result<W> {
        let tail = self
            .encoder
            .finish()
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e.to_string()))?;
        let mut inner = self.inner;
        inner.write_all(&tail)?;
        inner.flush()?;
        Ok(inner)
    }
}

impl<W: std::io::Write> std::io::Write for GzipWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let out = self.encoder.write(buf);
        self.inner.write_all(&out)?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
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

    #[allow(clippy::cast_possible_truncation)]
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

    #[allow(clippy::cast_possible_truncation)]
    fn mixed_payload(len: usize) -> Vec<u8> {
        let words: [&[u8]; 9] = [
            b"the ",
            b"quick ",
            b"brown ",
            b"fox ",
            b"jumps ",
            b"over ",
            b"lazy ",
            b"dog ",
            b"0123456789 ",
        ];
        let mut out = Vec::with_capacity(len);
        let mut s = 0x9E37_79B9_7F4A_7C15u64;
        while out.len() < len {
            s = s.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            let pick = ((s >> 33) as usize) % (words.len() + 1);
            if pick == words.len() {
                out.push((s >> 41) as u8);
            } else {
                out.extend_from_slice(words[pick]);
            }
        }
        out.truncate(len);
        out
    }

    fn streaming_compress(data: &[u8], options: &GzipOptions, chunk: usize) -> Vec<u8> {
        let mut enc = GzipStreamingEncoder::new(options);
        let mut out = Vec::new();
        for piece in data.chunks(chunk.max(1)) {
            out.extend_from_slice(&enc.write(piece));
        }
        out.extend_from_slice(&enc.finish().unwrap());
        out
    }

    #[test]
    fn streaming_encoder_matches_compress_byte_for_byte() {
        let payloads = [
            Vec::new(),
            b"x".to_vec(),
            b"tiny payload under 32 bytes".to_vec()[..20].to_vec(),
            vec![b'a'; 31],
            vec![b'a'; 32],
            vec![b'a'; 33],
            lcg_bytes(3, 1000),
            mixed_payload(40_000),
            lcg_bytes(5, 200_000),
        ];
        let option_sets = [
            GzipOptions::default(),
            GzipOptions {
                level: 9,
                original_name: Some("payload.txt".into()),
                mtime: 0x1234_5678,
            },
            GzipOptions {
                level: 1,
                ..GzipOptions::default()
            },
        ];
        for options in &option_sets {
            for data in &payloads {
                let expected = compress(data, options).unwrap();
                for chunk in [1usize, 2, 7, 64, 4096, 200_000] {
                    assert_eq!(
                        streaming_compress(data, options, chunk),
                        expected,
                        "{} bytes, chunk {chunk}, level {}",
                        data.len(),
                        options.level
                    );
                }
            }
        }
    }

    #[test]
    fn streaming_encoder_emits_bytes_before_finish() {
        let data = mixed_payload(500_000);
        let mut enc = GzipStreamingEncoder::new(&GzipOptions::default());
        let mut produced = Vec::new();
        let mut emitted_early = 0usize;
        for piece in data.chunks(16 * 1024) {
            let out = enc.write(piece);
            if !out.is_empty() {
                emitted_early += out.len();
            }
            produced.extend_from_slice(&out);
        }
        produced.extend_from_slice(&enc.finish().unwrap());
        // Bounded latency: output flows while input is still arriving.
        assert!(
            emitted_early > 10_000,
            "streaming encoder held back {emitted_early} bytes"
        );
        assert_eq!(produced, compress(&data, &GzipOptions::default()).unwrap());
    }

    #[test]
    fn streaming_encoder_level_tiers_round_trip() {
        let data = mixed_payload(120_000);
        for level in [1u8, 3, 6, 9] {
            let mut enc = GzipStreamingEncoder::with_level(&GzipOptions::default(), level);
            let mut gz = Vec::new();
            for piece in data.chunks(997) {
                gz.extend_from_slice(&enc.write(piece));
            }
            gz.extend_from_slice(&enc.finish().unwrap());
            assert_eq!(decompress(&gz).unwrap(), data, "level {level}");
            assert_eq!(
                decode_gzip_in_chunks(&gz, 4096).unwrap(),
                data,
                "level {level}"
            );
        }
    }

    #[test]
    fn gzip_writer_streams_into_inner_writer() {
        use std::io::{Read, Write};
        let options = GzipOptions {
            original_name: Some("streamed.bin".into()),
            mtime: 42,
            ..GzipOptions::default()
        };
        for (data, chunk) in [
            (Vec::new(), 16usize),
            (b"small".to_vec(), 2),
            (mixed_payload(70_000), 4096),
            (lcg_bytes(9, 90_000), 1000),
        ] {
            let mut writer = GzipWriter::new(Vec::new(), &options);
            for piece in data.chunks(chunk) {
                writer.write_all(piece).unwrap();
            }
            let gz = writer.finish().unwrap();
            assert_eq!(gz, compress(&data, &options).unwrap());
            let mut reader = gzip_reader(std::io::Cursor::new(&gz));
            let mut back = Vec::new();
            reader.read_to_end(&mut back).unwrap();
            assert_eq!(back, data);
        }
    }

    #[test]
    fn streaming_encoder_round_trips_large_archive() {
        // 100 MiB through the write-side adapter and back through the
        // streaming reader, one 64 KiB block at a time: neither side
        // ever holds the plaintext (or the compressed image, which is
        // small because the payload repeats a 56-byte period).
        use std::io::{Read, Write};
        let period = b"the quick brown fox jumps over the lazy dog -- 0123456789\n";
        let total = 100usize * 1024 * 1024;
        let mut block = Vec::with_capacity(1 << 20);
        while block.len() < (1 << 20) {
            block.extend_from_slice(period);
        }
        let mut writer = GzipWriter::new(Vec::new(), &GzipOptions::default());
        let mut left = total;
        let mut written = 0usize;
        while left > 0 {
            let n = left.min(block.len());
            writer.write_all(&block[..n]).unwrap();
            written += n;
            left -= n;
        }
        assert_eq!(written, total);
        let gz = writer.finish().unwrap();
        assert!(gz.len() < 1 << 20, "compressed {} bytes", gz.len());

        let mut reader = gzip_reader(std::io::Cursor::new(&gz));
        let mut buf = vec![0u8; 64 * 1024];
        let mut pos = 0usize;
        loop {
            let n = reader.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            for (j, &b) in buf[..n].iter().enumerate() {
                assert_eq!(b, period[(pos + j) % period.len()], "offset {}", pos + j);
            }
            pos += n;
        }
        assert_eq!(pos, total);
    }
    #[test]
    fn slice_by_8_crc32_matches_known_vectors() {
        assert_eq!(crc32(b""), 0);
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        let data: Vec<u8> = (0..4096).map(|i| ((i * 37 + 11) & 0xFF) as u8).collect();
        // Compare incremental chunks against one-shot and a byte-wise
        // reference for a chunk boundary crossing.
        let one = crc32(&data);
        let mut c = Crc32::new();
        c.update(&data[..3]);
        c.update(&data[3..1001]);
        c.update(&data[1001..]);
        assert_eq!(c.finalize(), one);
        let mut reference = 0xFFFF_FFFFu32;
        for &b in &data {
            reference ^= u32::from(b);
            for _ in 0..8 {
                let mask = (reference & 1).wrapping_neg();
                reference = (reference >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        assert_eq!(one, !reference);
    }
}
