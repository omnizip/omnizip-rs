//! WARC (Web ARChive, ISO 28500) reader and writer.
//!
//! Records are `WARC/1.x` version lines followed by CRLF-terminated header
//! fields, a blank line, the `Content-Length`-sized block, and a trailing
//! `\r\n\r\n` record separator. Header folding (leading SP/HTAB
//! continuation lines) is decoded on read; the writer emits one header
//! per line and always computes `Content-Length` from the block.
//!
//! [`WarcReader`] parses records up front with bounded header/record
//! sizes and rejects truncated or structurally invalid input. It also
//! implements [`ArchiveReader`] by exposing one entry per record (named
//! `record-NNNNNN.<type>`, containing the raw record block) so the
//! extraction walker and `ozip` can list/extract WARC files.
//!
//! [`WarcWriter`] serializes records deterministically. Through
//! [`ArchiveWriter`] each added file becomes a `resource` record with a
//! deterministic `urn:uuid:` record id derived from its position, name
//! and content (no wall clock or RNG).
#![forbid(unsafe_code)]

use crate::archive_core::{
    ArchiveEntry, ArchiveError, ArchiveReader, ArchiveWriter, NewEntry, WriteOptions,
};
use std::path::Path;

/// WARC version prefix (`WARC/`).
pub const MAGIC: &[u8] = b"WARC/";
/// Default WARC version emitted by [`WarcRecord::new`].
pub const DEFAULT_VERSION: &str = "1.1";

/// Maximum version-line bytes.
const MAX_LINE_LEN: usize = 8 * 1024;
/// Maximum single header line bytes (after CRLF).
const MAX_HEADER_LINE: usize = 64 * 1024;
/// Maximum header fields per record.
const MAX_HEADER_COUNT: usize = 1024;
/// Maximum total header bytes per record.
const MAX_HEADER_BYTES: usize = 1 << 20;
/// Maximum records parsed from one input.
const MAX_RECORDS: usize = 1_000_000;

/// One WARC record: version, ordered headers and the raw block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WarcRecord {
    version: String,
    headers: Vec<(String, String)>,
    block: Vec<u8>,
}

impl WarcRecord {
    /// Start a record with the three mandatory descriptive fields
    /// (`WARC-Type`, `WARC-Record-ID`, `WARC-Date`) and version `1.1`.
    #[must_use]
    pub fn new(
        warc_type: impl Into<String>,
        record_id: impl Into<String>,
        date: impl Into<String>,
    ) -> Self {
        Self {
            version: DEFAULT_VERSION.to_string(),
            headers: vec![
                ("WARC-Type".to_string(), warc_type.into()),
                ("WARC-Record-ID".to_string(), record_id.into()),
                ("WARC-Date".to_string(), date.into()),
            ],
            block: Vec::new(),
        }
    }

    /// Set the WARC version (`1.0` or `1.1`; a leading `WARC/` is
    /// accepted and stripped).
    #[must_use]
    pub fn with_version(mut self, version: impl AsRef<str>) -> Self {
        let version = version.as_ref();
        self.version = version.strip_prefix("WARC/").unwrap_or(version).to_string();
        self
    }

    /// Append a header field. Repeated names are preserved (some WARC
    /// fields, e.g. `WARC-Concurrent-To`, may repeat).
    #[must_use]
    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    /// Set the record block.
    #[must_use]
    pub fn with_block(mut self, block: impl Into<Vec<u8>>) -> Self {
        self.block = block.into();
        self
    }

    /// WARC version without the `WARC/` prefix (e.g. `1.1`).
    #[must_use]
    pub fn version(&self) -> &str {
        &self.version
    }

    /// Header fields in stored order.
    #[must_use]
    pub fn headers(&self) -> &[(String, String)] {
        &self.headers
    }

    /// The raw record block.
    #[must_use]
    pub fn block(&self) -> &[u8] {
        &self.block
    }

    /// First header value whose name matches case-insensitively.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// `WARC-Type` header value.
    #[must_use]
    pub fn warc_type(&self) -> Option<&str> {
        self.header("WARC-Type")
    }

    /// `WARC-Record-ID` header value.
    #[must_use]
    pub fn record_id(&self) -> Option<&str> {
        self.header("WARC-Record-ID")
    }

    /// `WARC-Target-URI` header value.
    #[must_use]
    pub fn target_uri(&self) -> Option<&str> {
        self.header("WARC-Target-URI")
    }

    /// `WARC-Date` header value.
    #[must_use]
    pub fn date(&self) -> Option<&str> {
        self.header("WARC-Date")
    }

    /// `Content-Type` header value.
    #[must_use]
    pub fn content_type(&self) -> Option<&str> {
        self.header("Content-Type")
    }

    /// Block length in bytes (the value written as `Content-Length`).
    #[must_use]
    pub fn content_length(&self) -> u64 {
        self.block.len() as u64
    }

    /// Serialize this record to WARC bytes.
    ///
    /// `Content-Length` is always emitted from [`Self::content_length`];
    /// an existing header of that name keeps its position but its value
    /// is replaced. Required fields (`WARC-Type`, `WARC-Record-ID`,
    /// `WARC-Date`) must be present and the record id angle-bracketed.
    ///
    /// # Errors
    ///
    /// [`ArchiveError::InvalidArchive`] for an unsupported version,
    /// missing required fields, malformed header names/values, or a
    /// non-conforming record id.
    pub fn serialize(&self) -> Result<Vec<u8>, ArchiveError> {
        validate_version(&self.version)?;
        for required in ["WARC-Type", "WARC-Record-ID", "WARC-Date"] {
            if self.header(required).is_none() {
                return Err(ArchiveError::InvalidArchive(format!(
                    "WARC record is missing {required}"
                )));
            }
        }
        let record_id = self.header("WARC-Record-ID").unwrap_or("");
        validate_record_id(record_id)?;
        let mut content_length_positions = 0usize;
        for (name, value) in &self.headers {
            if name.eq_ignore_ascii_case("Content-Length") {
                content_length_positions += 1;
            }
            validate_header_name(name)?;
            validate_header_value(value)?;
        }
        if content_length_positions > 1 {
            return Err(ArchiveError::InvalidArchive(
                "duplicate Content-Length header".into(),
            ));
        }

        let mut out = Vec::with_capacity(self.block.len() + 256);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(self.version.as_bytes());
        out.extend_from_slice(b"\r\n");
        let mut wrote_length = false;
        for (name, value) in &self.headers {
            if name.eq_ignore_ascii_case("Content-Length") {
                write_header_line(&mut out, "Content-Length", &self.block.len().to_string());
                wrote_length = true;
                continue;
            }
            write_header_line(&mut out, name, value);
        }
        if !wrote_length {
            write_header_line(&mut out, "Content-Length", &self.block.len().to_string());
        }
        out.extend_from_slice(b"\r\n");
        out.extend_from_slice(&self.block);
        out.extend_from_slice(b"\r\n\r\n");
        Ok(out)
    }
}

fn write_header_line(out: &mut Vec<u8>, name: &str, value: &str) {
    out.extend_from_slice(name.as_bytes());
    out.push(b':');
    if !value.is_empty() {
        out.push(b' ');
        out.extend_from_slice(value.as_bytes());
    }
    out.extend_from_slice(b"\r\n");
}

/// Parser for a WARC file held in memory.
pub struct WarcReader {
    records: Vec<WarcRecord>,
}

impl WarcReader {
    /// Parse all WARC records from `data`.
    ///
    /// # Errors
    ///
    /// [`ArchiveError::InvalidArchive`] for an empty input, bad version
    /// lines, oversized/duplicate/missing headers, invalid
    /// `Content-Length`, truncated blocks, or missing record separators.
    pub fn from_bytes(data: &[u8]) -> Result<Self, ArchiveError> {
        if data.is_empty() {
            return Err(ArchiveError::InvalidArchive("empty WARC archive".into()));
        }
        let mut records = Vec::new();
        let mut pos = 0usize;
        while pos < data.len() {
            if records.len() >= MAX_RECORDS {
                return Err(ArchiveError::InvalidArchive(
                    "WARC record count exceeds limit".into(),
                ));
            }
            let crlf = find_crlf(data, pos, MAX_LINE_LEN).ok_or_else(|| {
                ArchiveError::InvalidArchive("truncated WARC version line".into())
            })?;
            let line = &data[pos..crlf];
            let version = parse_version_line(line)?;
            pos = crlf + 2;

            let mut headers: Vec<(String, String)> = Vec::new();
            let mut header_bytes = 0usize;
            loop {
                if headers.len() >= MAX_HEADER_COUNT {
                    return Err(ArchiveError::InvalidArchive(
                        "too many WARC header fields".into(),
                    ));
                }
                let line_crlf = find_crlf(data, pos, MAX_HEADER_LINE).ok_or_else(|| {
                    ArchiveError::InvalidArchive("truncated WARC header section".into())
                })?;
                let header_line = &data[pos..line_crlf];
                header_bytes = header_bytes.saturating_add(header_line.len() + 2);
                if header_bytes > MAX_HEADER_BYTES {
                    return Err(ArchiveError::InvalidArchive(
                        "WARC header section exceeds size limit".into(),
                    ));
                }
                pos = line_crlf + 2;
                if header_line.is_empty() {
                    break;
                }
                if matches!(header_line[0], b' ' | b'\t') {
                    let Some((_, last_value)) = headers.last_mut() else {
                        return Err(ArchiveError::InvalidArchive(
                            "WARC header continuation without a field".into(),
                        ));
                    };
                    let cont = trim_ows(&header_line[1..]);
                    validate_header_value_bytes(cont)?;
                    let cont = std::str::from_utf8(cont).map_err(|e| {
                        ArchiveError::InvalidArchive(format!("WARC header utf-8: {e}"))
                    })?;
                    if !cont.is_empty() {
                        if !last_value.is_empty() {
                            last_value.push(' ');
                        }
                        last_value.push_str(cont);
                    }
                    continue;
                }
                let colon = header_line.iter().position(|&b| b == b':').ok_or_else(|| {
                    ArchiveError::InvalidArchive("WARC header field missing ':'".into())
                })?;
                let name_bytes = &header_line[..colon];
                validate_header_name_bytes(name_bytes)?;
                let name = std::str::from_utf8(name_bytes)
                    .map_err(|e| ArchiveError::InvalidArchive(format!("WARC header utf-8: {e}")))?
                    .to_string();
                let value_bytes = trim_ows(&header_line[colon + 1..]);
                validate_header_value_bytes(value_bytes)?;
                let value = std::str::from_utf8(value_bytes)
                    .map_err(|e| ArchiveError::InvalidArchive(format!("WARC header utf-8: {e}")))?
                    .to_string();
                headers.push((name, value));
            }

            // Mandatory fields per ISO 28500.
            for required in ["WARC-Type", "WARC-Record-ID", "WARC-Date", "Content-Length"] {
                if !headers
                    .iter()
                    .any(|(name, _)| name.eq_ignore_ascii_case(required))
                {
                    return Err(ArchiveError::InvalidArchive(format!(
                        "WARC record is missing {required}"
                    )));
                }
            }
            let length_values: Vec<&str> = headers
                .iter()
                .filter(|(name, _)| name.eq_ignore_ascii_case("Content-Length"))
                .map(|(_, value)| value.as_str())
                .collect();
            if length_values.len() != 1 {
                return Err(ArchiveError::InvalidArchive(
                    "duplicate Content-Length header".into(),
                ));
            }
            let content_length = parse_content_length(length_values[0])?;
            let block_len = usize::try_from(content_length)
                .map_err(|_| ArchiveError::InvalidArchive("WARC Content-Length overflow".into()))?;
            let block_end = pos
                .checked_add(block_len)
                .ok_or_else(|| ArchiveError::InvalidArchive("WARC block offset overflow".into()))?;
            if block_end > data.len() {
                return Err(ArchiveError::InvalidArchive(
                    "truncated WARC record block".into(),
                ));
            }
            let block = data[pos..block_end].to_vec();
            pos = block_end;

            // Every record is followed by two CRLFs.
            if data.get(pos..pos.saturating_add(4)) != Some(b"\r\n\r\n".as_slice()) {
                return Err(ArchiveError::InvalidArchive(
                    "missing WARC record terminator".into(),
                ));
            }
            pos += 4;

            let Some(warc_type) = header_value(&headers, "WARC-Type") else {
                return Err(ArchiveError::InvalidArchive(
                    "WARC record is missing WARC-Type".into(),
                ));
            };
            if warc_type.is_empty() {
                return Err(ArchiveError::InvalidArchive(
                    "WARC-Type must not be empty".into(),
                ));
            }
            let Some(record_id) = header_value(&headers, "WARC-Record-ID") else {
                return Err(ArchiveError::InvalidArchive(
                    "WARC record is missing WARC-Record-ID".into(),
                ));
            };
            validate_record_id(record_id)?;
            let Some(date) = header_value(&headers, "WARC-Date") else {
                return Err(ArchiveError::InvalidArchive(
                    "WARC record is missing WARC-Date".into(),
                ));
            };
            if date.is_empty() {
                return Err(ArchiveError::InvalidArchive(
                    "WARC-Date must not be empty".into(),
                ));
            }

            records.push(WarcRecord {
                version,
                headers,
                block,
            });
        }
        Ok(Self { records })
    }

    /// Open a WARC file from disk.
    ///
    /// # Errors
    ///
    /// IO or archive structure errors.
    pub fn open(path: &Path) -> Result<Self, ArchiveError> {
        let data = std::fs::read(path).map_err(|e| ArchiveError::io("read", path, e))?;
        Self::from_bytes(&data)
    }

    /// Parsed records in file order.
    #[must_use]
    pub fn records(&self) -> &[WarcRecord] {
        &self.records
    }

    /// Number of records.
    #[must_use]
    pub fn len(&self) -> usize {
        self.records.len()
    }

    /// Whether the file has no records (never true for a parsed reader).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// Consume the reader and return the records.
    #[must_use]
    pub fn into_records(self) -> Vec<WarcRecord> {
        self.records
    }
}

impl ArchiveReader for WarcReader {
    fn entries(&mut self) -> Result<Vec<ArchiveEntry>, ArchiveError> {
        Ok(self
            .records
            .iter()
            .enumerate()
            .map(|(index, record)| {
                let kind = record.warc_type().unwrap_or("unknown");
                let safe_kind: String = kind
                    .chars()
                    .map(|c| {
                        if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                            c
                        } else {
                            '_'
                        }
                    })
                    .collect();
                let mut entry = ArchiveEntry::file(
                    format!("record-{:06}.{}", index + 1, safe_kind),
                    record.block.len() as u64,
                );
                entry.compressed_size = Some(record.block.len() as u64);
                entry.mtime = record.date().and_then(parse_warc_date);
                entry
            })
            .collect())
    }

    fn read_entry(&mut self, index: usize) -> Result<Vec<u8>, ArchiveError> {
        self.records
            .get(index)
            .map(|record| record.block.clone())
            .ok_or_else(|| ArchiveError::InvalidArchive(format!("no WARC record {index}")))
    }

    fn read_entry_bounded(
        &mut self,
        index: usize,
        policy: &crate::archive_core::security::SecurityPolicy,
        budget: &crate::archive_core::security::ExtractionBudget,
    ) -> Result<Vec<u8>, ArchiveError> {
        let limit = budget.remaining_stream_limit(policy);
        let declared = self
            .records
            .get(index)
            .ok_or_else(|| ArchiveError::InvalidArchive(format!("no WARC record {index}")))?
            .block
            .len() as u64;
        crate::archive_core::ensure_within_limit(&format!("WARC record {index}"), declared, limit)?;
        self.read_entry(index)
    }
}

/// Builds a WARC file deterministically.
pub struct WarcWriter {
    out: Vec<u8>,
    version: String,
    next_index: u64,
    finished: bool,
}

impl WarcWriter {
    #[must_use]
    pub fn new() -> Self {
        Self {
            out: Vec::new(),
            version: DEFAULT_VERSION.to_string(),
            next_index: 0,
            finished: false,
        }
    }

    /// Default version used by [`ArchiveWriter::add_file`] records.
    #[must_use]
    pub fn with_version(mut self, version: impl AsRef<str>) -> Self {
        let version = version.as_ref();
        self.version = version.strip_prefix("WARC/").unwrap_or(version).to_string();
        self
    }

    /// Append one record.
    ///
    /// # Errors
    ///
    /// Propagates [`WarcRecord::serialize`] validation errors.
    pub fn write_record(&mut self, record: &WarcRecord) -> Result<(), ArchiveError> {
        if self.finished {
            return Err(ArchiveError::InvalidArchive(
                "WARC writer already finished".into(),
            ));
        }
        let bytes = record.serialize()?;
        self.out.extend_from_slice(&bytes);
        Ok(())
    }

    /// Finish the stream.
    ///
    /// # Errors
    ///
    /// Never fails today; mirrors the [`ArchiveWriter`] contract.
    pub fn finish(&mut self) -> Result<(), ArchiveError> {
        self.finished = true;
        Ok(())
    }

    /// Finish the stream and return the accumulated bytes.
    ///
    /// # Errors
    ///
    /// Propagates record validation errors from earlier writes.
    pub fn finish_bytes(&mut self) -> Result<Vec<u8>, ArchiveError> {
        self.finish()?;
        Ok(std::mem::take(&mut self.out))
    }
}

impl Default for WarcWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl ArchiveWriter for WarcWriter {
    fn add_file(
        &mut self,
        entry: &NewEntry,
        data: &[u8],
        options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        if self.finished {
            return Err(ArchiveError::InvalidArchive(
                "WARC writer already finished".into(),
            ));
        }
        let mtime = if options.mtime == 0 {
            entry.mtime
        } else {
            options.mtime
        };
        let date = format_warc_date(mtime);
        let record_id = deterministic_record_id(self.next_index, &entry.name, data);
        let target = percent_encode_uri(&entry.name);
        let record = WarcRecord::new("resource", record_id, date)
            .with_version(&self.version)
            .with_header("WARC-Target-URI", target)
            .with_header("Content-Type", "application/octet-stream")
            .with_block(data.to_vec());
        self.write_record(&record)?;
        self.next_index = self.next_index.saturating_add(1);
        Ok(())
    }

    fn add_directory(
        &mut self,
        _entry: &NewEntry,
        _options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        Err(ArchiveError::UnsupportedFeature {
            reason: "WARC records have no directory entries".into(),
        })
    }

    fn add_symlink(
        &mut self,
        _entry: &NewEntry,
        _options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        Err(ArchiveError::UnsupportedFeature {
            reason: "WARC records have no symlink entries".into(),
        })
    }

    fn finish(&mut self) -> Result<(), ArchiveError> {
        WarcWriter::finish(self)
    }
}

fn header_value<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value.as_str())
}

fn parse_version_line(line: &[u8]) -> Result<String, ArchiveError> {
    let rest = line
        .strip_prefix(MAGIC)
        .ok_or_else(|| ArchiveError::InvalidArchive("invalid WARC version line".into()))?;
    let version = std::str::from_utf8(rest)
        .map_err(|_| ArchiveError::InvalidArchive("invalid WARC version line".into()))?;
    validate_version(version)?;
    Ok(version.to_string())
}

fn validate_version(version: &str) -> Result<(), ArchiveError> {
    let mut parts = version.split('.');
    let (Some(major), Some(minor), None) = (parts.next(), parts.next(), parts.next()) else {
        return Err(ArchiveError::InvalidArchive(format!(
            "invalid WARC version '{version}'"
        )));
    };
    if major.is_empty()
        || minor.is_empty()
        || !major.bytes().all(|b| b.is_ascii_digit())
        || !minor.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(ArchiveError::InvalidArchive(format!(
            "invalid WARC version '{version}'"
        )));
    }
    Ok(())
}

fn validate_record_id(value: &str) -> Result<(), ArchiveError> {
    if value.len() < 3 || !value.starts_with('<') || !value.ends_with('>') {
        return Err(ArchiveError::InvalidArchive(
            "WARC-Record-ID must be a URI enclosed in angle brackets".into(),
        ));
    }
    Ok(())
}

/// RFC 7230 token characters.
fn is_token_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

fn validate_header_name(name: &str) -> Result<(), ArchiveError> {
    validate_header_name_bytes(name.as_bytes())
}

fn validate_header_name_bytes(name: &[u8]) -> Result<(), ArchiveError> {
    if name.is_empty() || !name.iter().all(|&b| is_token_byte(b)) {
        return Err(ArchiveError::InvalidArchive(
            "invalid WARC header field name".into(),
        ));
    }
    Ok(())
}

fn validate_header_value(value: &str) -> Result<(), ArchiveError> {
    validate_header_value_bytes(value.as_bytes())
}

fn validate_header_value_bytes(value: &[u8]) -> Result<(), ArchiveError> {
    for &b in value {
        if (b < 0x20 && b != b'\t') || b == 0x7f {
            return Err(ArchiveError::InvalidArchive(
                "invalid control character in WARC header value".into(),
            ));
        }
    }
    Ok(())
}

fn trim_ows(bytes: &[u8]) -> &[u8] {
    let mut start = 0;
    let mut end = bytes.len();
    while start < end && matches!(bytes[start], b' ' | b'\t') {
        start += 1;
    }
    while end > start && matches!(bytes[end - 1], b' ' | b'\t') {
        end -= 1;
    }
    &bytes[start..end]
}

fn parse_content_length(value: &str) -> Result<u64, ArchiveError> {
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ArchiveError::InvalidArchive(format!(
            "invalid WARC Content-Length '{value}'"
        )));
    }
    value
        .parse::<u64>()
        .map_err(|_| ArchiveError::InvalidArchive("WARC Content-Length overflow".into()))
}

/// Find `\r\n` starting at `start` within at most `limit` bytes of line.
fn find_crlf(data: &[u8], start: usize, limit: usize) -> Option<usize> {
    let end = start.saturating_add(limit).min(data.len());
    let mut i = start;
    while i + 1 < end {
        if data[i] == b'\r' && data[i + 1] == b'\n' {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Format a Unix timestamp as a WARC/ISO-8601 UTC date-time.
#[must_use]
pub fn format_warc_date(unix_seconds: u64) -> String {
    let days = (unix_seconds / 86_400) as i64;
    let rem = unix_seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    let hour = rem / 3600;
    let minute = (rem % 3600) / 60;
    let second = rem % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Parse `YYYY-MM-DDTHH:MM:SS[.frac]Z` (or with a numeric UTC offset) to
/// Unix seconds. Returns `None` when the value is not a recognizable
/// WARC date.
#[must_use]
pub fn parse_warc_date(value: &str) -> Option<u64> {
    let bytes = value.as_bytes();
    if bytes.len() < 20
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let (date_part, time_part) = value.split_once('T')?;
    let mut date_fields = date_part.split('-');
    let year: i64 = date_fields.next()?.parse().ok()?;
    let month: u32 = date_fields.next()?.parse().ok()?;
    let day: u32 = date_fields.next()?.parse().ok()?;
    if date_fields.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // Strip a trailing UTC designator or zone offset; WARC dates are UTC.
    let time = time_part.strip_suffix('Z').unwrap_or(time_part);
    let time = match time.split_once('+') {
        Some((t, _)) => t,
        None => match time.rsplit_once('-') {
            Some((t, _)) if t.contains(':') => t,
            _ => time,
        },
    };
    let time = time.split('.').next().unwrap_or(time);
    let mut time_fields = time.split(':');
    let hour: u64 = time_fields.next()?.parse().ok()?;
    let minute: u64 = time_fields.next()?.parse().ok()?;
    let second: u64 = time_fields.next()?.parse().ok()?;
    if time_fields.next().is_some() || hour >= 24 || minute >= 60 || second > 60 {
        return None;
    }
    let days = days_from_civil(year, month, day);
    if days < 0 {
        return None;
    }
    let done = u64::try_from(days).ok()?.checked_mul(86_400)?;
    done.checked_add(hour * 3600 + minute * 60 + second)
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097; // [0, 146096]
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    (year, m as u32, d as u32)
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = i64::from(month);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Deterministic RFC-4122-shaped UUID record id derived from the entry
/// index, name and content bytes via 128-bit FNV-1a.
fn deterministic_record_id(index: u64, name: &str, data: &[u8]) -> String {
    const OFFSET_BASIS: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
    const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013b;
    let mut hash = OFFSET_BASIS;
    for byte in index
        .to_le_bytes()
        .iter()
        .chain(name.as_bytes())
        .chain(data)
    {
        hash ^= u128::from(*byte);
        hash = hash.wrapping_mul(PRIME);
    }
    let mut bytes = hash.to_be_bytes();
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "<urn:uuid:{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}>",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15]
    )
}

/// Minimal percent-encoding for WARC-Target-URI values: printable ASCII
/// except space and `%` is kept; everything else becomes `%XX`.
fn percent_encode_uri(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for &byte in name.as_bytes() {
        if (0x21..=0x7e).contains(&byte)
            && byte != b'%'
            && byte != b'"'
            && byte != b'<'
            && byte != b'>'
        {
            out.push(char::from(byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_record() -> WarcRecord {
        WarcRecord::new(
            "response",
            "<urn:uuid:12345678-1234-4234-8234-123456789abc>",
            "2017-01-01T00:00:00Z",
        )
        .with_header("WARC-Target-URI", "http://example.com/")
        .with_header("Content-Type", "application/http; msgtype=response")
        .with_block(b"HTTP/1.0 200 OK\r\n\r\nhello".to_vec())
    }

    #[test]
    fn round_trips_records() {
        let record = sample_record();
        let bytes = record.serialize().unwrap();
        assert!(bytes.starts_with(b"WARC/1.1\r\n"));
        assert!(bytes.ends_with(b"\r\n\r\n"));
        let reader = WarcReader::from_bytes(&bytes).unwrap();
        assert_eq!(reader.len(), 1);
        let parsed = &reader.records()[0];
        assert_eq!(parsed.version(), "1.1");
        assert_eq!(parsed.warc_type(), Some("response"));
        assert_eq!(parsed.target_uri(), Some("http://example.com/"));
        assert_eq!(parsed.block(), record.block());
        assert_eq!(parsed.header("content-length"), Some("24"));
        assert_eq!(parsed.serialize().unwrap(), bytes);
    }

    #[test]
    fn parses_multiple_records_and_folded_headers() {
        let first = sample_record().serialize().unwrap();
        let second = WarcRecord::new(
            "resource",
            "<urn:uuid:22345678-1234-4234-8234-123456789abc>",
            "2017-01-02T00:00:00Z",
        )
        .with_block(b"raw".to_vec())
        .serialize()
        .unwrap();
        let folded = b"WARC/1.0\r\nWARC-Type: response\r\nWARC-Record-ID: <urn:uuid:32345678-1234-4234-8234-123456789abc>\r\nWARC-Date: 2017-01-03T00:00:00Z\r\nContent-Type: text/plain\r\n  ; charset=utf-8\r\nContent-Length: 2\r\n\r\nhi\r\n\r\n";
        let mut data = first.clone();
        data.extend_from_slice(&second);
        data.extend_from_slice(folded);
        let reader = WarcReader::from_bytes(&data).unwrap();
        assert_eq!(reader.len(), 3);
        assert_eq!(reader.records()[1].warc_type(), Some("resource"));
        assert_eq!(
            reader.records()[2].header("Content-Type"),
            Some("text/plain ; charset=utf-8")
        );
        assert_eq!(reader.records()[2].version(), "1.0");
    }

    #[test]
    fn rejects_malformed_input() {
        let valid = sample_record().serialize().unwrap();
        // Truncated block / missing terminator.
        assert!(WarcReader::from_bytes(&valid[..valid.len() - 10]).is_err());
        assert!(WarcReader::from_bytes(&valid[..valid.len() - 4]).is_err());
        // Missing required header.
        let missing = b"WARC/1.1\r\nWARC-Type: resource\r\nContent-Length: 0\r\n\r\n\r\n\r\n";
        assert!(WarcReader::from_bytes(missing).is_err());
        // Bad Content-Length.
        let bad_len = b"WARC/1.1\r\nWARC-Type: resource\r\nWARC-Record-ID: <urn:uuid:1>\r\nWARC-Date: 2017-01-01T00:00:00Z\r\nContent-Length: -1\r\n\r\n\r\n\r\n";
        assert!(WarcReader::from_bytes(bad_len).is_err());
        // Missing record separator after block.
        let no_sep = b"WARC/1.1\r\nWARC-Type: resource\r\nWARC-Record-ID: <urn:uuid:1>\r\nWARC-Date: 2017-01-01T00:00:00Z\r\nContent-Length: 0\r\n\r\n";
        assert!(WarcReader::from_bytes(no_sep).is_err());
        // Bad version.
        assert!(WarcReader::from_bytes(b"WARC/x\r\n").is_err());
        assert!(WarcReader::from_bytes(b"").is_err());
    }

    #[test]
    fn writer_maps_archive_entries_deterministically() {
        let o = WriteOptions::deterministic().with_mtime(1_700_000_000);
        let build = || {
            let mut w = WarcWriter::new();
            w.add_file(&NewEntry::file("index.html", &o), b"<html>", &o)
                .unwrap();
            w.finish_bytes().unwrap()
        };
        let bytes = build();
        assert_eq!(bytes, build());
        let mut reader = WarcReader::from_bytes(&bytes).unwrap();
        let entries = reader.entries().unwrap();
        assert_eq!(entries[0].name, "record-000001.resource");
        assert_eq!(
            entries[0].mtime,
            parse_warc_date(&format_warc_date(1_700_000_000))
        );
        assert_eq!(reader.read_entry(0).unwrap(), b"<html>");
        let parsed_reader = WarcReader::from_bytes(&bytes).unwrap();
        let record = &parsed_reader.records()[0];
        assert_eq!(record.warc_type(), Some("resource"));
        assert_eq!(record.target_uri(), Some("index.html"));
        let expected_date = format_warc_date(1_700_000_000);
        assert_eq!(record.date(), Some(expected_date.as_str()));
    }

    #[test]
    fn date_round_trip() {
        for t in [0u64, 1, 1_700_000_000, 1_234_567_890] {
            let formatted = format_warc_date(t);
            assert_eq!(parse_warc_date(&formatted), Some(t));
        }
        assert_eq!(format_warc_date(0), "1970-01-01T00:00:00Z");
        assert!(parse_warc_date("not a date").is_none());
    }
}
