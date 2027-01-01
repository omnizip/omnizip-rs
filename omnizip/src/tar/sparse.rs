//! GNU sparse TAR detection and validation.
//!
//! Sparse members appear in three shapes:
//!
//! - old GNU sparse (`typeflag 'S'`): the chunk map lives in the header
//!   (four 24-byte slots at offset 386) followed by 512-byte extension
//!   headers (21 slots each) when `isextended` is set; `realsize` is at
//!   offset 483 and the header `size` field is the sum of stored chunks;
//! - pax GNU.sparse 0.0 / 0.1: the `GNU.sparse.size`,
//!   `GNU.sparse.numblocks` and either repeated `GNU.sparse.offset` /
//!   `GNU.sparse.numbytes` records or a `GNU.sparse.map` live in the
//!   preceding extended header;
//! - pax GNU.sparse 1.0: `GNU.sparse.major=1`, `GNU.sparse.minor=0`,
//!   `GNU.sparse.realsize` and `GNU.sparse.name` in the extended header,
//!   with the chunk map stored at the beginning of the entry data.
//!
//! Omnizip validates the sparse metadata (so malformed headers are
//! reported as [`ArchiveError::InvalidArchive`]) and exposes each
//! sparse member's metadata to index/stat consumers
//! ([`crate::tar::TarStreamReader::next_entry`]), while data reads and
//! extraction refuse the entry with [`ArchiveError::UnsupportedFeature`]:
//! sparse reconstruction is not implemented, and treating the condensed
//! body as an ordinary file would silently corrupt the payload.
#![forbid(unsafe_code)]

use crate::archive_core::ArchiveError;

/// Parse an unsigned octal (or GNU base-256) numeric header field,
/// rejecting malformed or empty values.
fn parse_header_number(header: &[u8], offset: usize, size: usize) -> Result<u64, ArchiveError> {
    let field = header.get(offset..offset + size).ok_or_else(|| {
        ArchiveError::InvalidArchive("GNU sparse: truncated numeric header field".into())
    })?;
    if field.first().is_some_and(|&b| b & 0x80 != 0) {
        let mut v = u64::from(field[0] & 0x7F);
        for &b in &field[1..] {
            v = v
                .checked_mul(256)
                .and_then(|v| v.checked_add(u64::from(b)))
                .ok_or_else(|| {
                    ArchiveError::InvalidArchive("GNU sparse: numeric overflow".into())
                })?;
        }
        return Ok(v);
    }
    let mut start = 0usize;
    let mut end = field.len();
    while start < end && (field[start] == 0 || field[start] == b' ') {
        start += 1;
    }
    while end > start && (field[end - 1] == 0 || field[end - 1] == b' ') {
        end -= 1;
    }
    let trimmed = &field[start..end];
    if trimmed.is_empty() {
        return Err(ArchiveError::InvalidArchive(
            "GNU sparse: empty numeric header field".into(),
        ));
    }
    let mut v = 0u64;
    for &b in trimmed {
        if !(b'0'..=b'7').contains(&b) {
            return Err(ArchiveError::InvalidArchive(
                "GNU sparse: malformed octal header field".into(),
            ));
        }
        v = v
            .checked_mul(8)
            .and_then(|v| v.checked_add(u64::from(b - b'0')))
            .ok_or_else(|| ArchiveError::InvalidArchive("GNU sparse: numeric overflow".into()))?;
    }
    Ok(v)
}

fn field_is_empty(field: &[u8]) -> bool {
    field.iter().all(|&b| b == 0 || b == b' ')
}

/// Validate a sparse map: chunks sorted, non-overlapping, within the
/// realsize; returns the total stored byte count.
fn validate_chunks(chunks: &[(u64, u64)], real_size: u64) -> Result<u64, ArchiveError> {
    let mut last_end = 0u64;
    let mut total = 0u64;
    for &(offset, numbytes) in chunks {
        let end = offset.checked_add(numbytes).ok_or_else(|| {
            ArchiveError::InvalidArchive("GNU sparse: chunk offset overflow".into())
        })?;
        if end > real_size {
            return Err(ArchiveError::InvalidArchive(format!(
                "GNU sparse: chunk {offset}+{numbytes} exceeds realsize {real_size}"
            )));
        }
        if offset < last_end {
            return Err(ArchiveError::InvalidArchive(
                "GNU sparse: chunks overlap or are out of order".into(),
            ));
        }
        total = total.checked_add(numbytes).ok_or_else(|| {
            ArchiveError::InvalidArchive("GNU sparse: stored size overflow".into())
        })?;
        last_end = end;
    }
    Ok(total)
}

fn sparse_reason(format: &str, name: Option<&str>) -> String {
    let entry = name
        .filter(|n| !n.is_empty())
        .map(|n| format!(" '{n}'"))
        .unwrap_or_default();
    format!(
        "GNU sparse TAR entry{entry} ({format}) cannot be extracted: sparse reconstruction is not implemented"
    )
}

fn sparse_unsupported(format: &str, name: Option<&str>) -> ArchiveError {
    ArchiveError::UnsupportedFeature {
        reason: sparse_reason(format, name),
    }
}

/// Reason string for an old GNU sparse entry whose metadata was
/// validated but whose data cannot be reconstructed.
pub(crate) fn old_gnu_reason(name: Option<&str>) -> String {
    sparse_reason("old GNU sparse, typeflag 'S'", name)
}

/// Reason string for a pax GNU.sparse entry whose metadata was
/// validated but whose data cannot be reconstructed.
pub(crate) fn pax_reason(sparse: &PaxSparse, format: &str, entry_name: &str) -> String {
    let name = sparse
        .name()
        .filter(|n| !n.is_empty())
        .unwrap_or(entry_name);
    sparse_reason(format, Some(name))
}

/// Validate an old GNU sparse header (`typeflag 'S'`) plus any
/// extension blocks that follow it in `following` (bytes after the
/// 512-byte main header). Returns `Ok(())` for a structurally valid
/// sparse map; the caller decides whether to list the metadata (stream
/// reader) or refuse the entry (`TarReader`). A header with no sparse
/// map entries and `isextended == 0` is accepted as metadata-only (see
/// the empty-map branch below).
///
/// # Errors
///
/// [`ArchiveError::InvalidArchive`] on malformed counts, map entries,
/// out-of-bounds chunks, malformed `isextended`, truncated extension
/// headers, or a header size that does not match the stored chunks.
pub(crate) fn validate_old_gnu(header: &[u8; 512], following: &[u8]) -> Result<(), ArchiveError> {
    let mut chunks: Vec<(u64, u64)> = Vec::new();
    let mut terminator_seen = false;

    for i in 0..4usize {
        let base = 386 + 24 * i;
        let numbytes_field = &header[base + 12..base + 24];
        if field_is_empty(numbytes_field) {
            terminator_seen = true;
            break;
        }
        let offset = parse_header_number(header, base, 12)?;
        let numbytes = parse_header_number(header, base + 12, 12)?;
        chunks.push((offset, numbytes));
    }

    let mut isextended = header[482];
    if isextended > 1 {
        return Err(ArchiveError::InvalidArchive(format!(
            "GNU sparse: isextended must be 0 or 1, got {isextended}"
        )));
    }
    if terminator_seen && isextended != 0 {
        return Err(ArchiveError::InvalidArchive(
            "GNU sparse: extension header follows a terminated map".into(),
        ));
    }

    let mut ext_index = 0usize;
    while isextended == 1 {
        let start = ext_index * 512;
        let block = following.get(start..start + 512).ok_or_else(|| {
            ArchiveError::InvalidArchive("GNU sparse: truncated extension header".into())
        })?;
        for i in 0..21usize {
            let base = 24 * i;
            let numbytes_field = &block[base + 12..base + 24];
            if field_is_empty(numbytes_field) {
                terminator_seen = true;
                break;
            }
            let offset = parse_header_number(block, base, 12)?;
            let numbytes = parse_header_number(block, base + 12, 12)?;
            chunks.push((offset, numbytes));
        }
        let next = block[504];
        if next > 1 {
            return Err(ArchiveError::InvalidArchive(format!(
                "GNU sparse: extension isextended must be 0 or 1, got {next}"
            )));
        }
        if terminator_seen && next != 0 {
            return Err(ArchiveError::InvalidArchive(
                "GNU sparse: extension header follows a terminated map".into(),
            ));
        }
        isextended = next;
        ext_index += 1;
    }

    // A header with no sparse map entries at all (all four main-header
    // slots empty, `isextended == 0`) is accepted as a metadata-only
    // sparse member: minimal synthetic 'S' headers leave realsize unset
    // (or carry a nonzero stored size) and real all-holes members have
    // realsize set with a zero-byte stored size. Data reads and
    // extraction still refuse the entry with UnsupportedFeature, so
    // there is no reconstruction to validate; reject only malformed
    // non-empty numeric fields.
    if chunks.is_empty() {
        if !field_is_empty(&header[483..495]) {
            let _ = parse_header_number(header, 483, 12)?;
        }
        if !field_is_empty(&header[124..136]) {
            let _ = parse_header_number(header, 124, 12)?;
        }
        return Ok(());
    }

    let realsize = parse_header_number(header, 483, 12)?;
    let stored_size = parse_header_number(header, 124, 12)?;
    let total = validate_chunks(&chunks, realsize)?;
    if total != stored_size {
        return Err(ArchiveError::InvalidArchive(format!(
            "GNU sparse: stored size {stored_size} does not match chunk total {total}"
        )));
    }
    Ok(())
}

fn parse_decimal(bytes: &[u8]) -> Option<u64> {
    if bytes.is_empty() {
        return None;
    }
    let mut v = 0u64;
    for &b in bytes {
        if !b.is_ascii_digit() {
            return None;
        }
        v = v.checked_mul(10)?.checked_add(u64::from(b - b'0'))?;
    }
    Some(v)
}

fn parse_decimal_str(s: &str) -> Result<u64, ArchiveError> {
    parse_decimal(s.as_bytes()).ok_or_else(|| {
        ArchiveError::InvalidArchive(format!("GNU sparse: malformed decimal value '{s}'"))
    })
}

/// Sparse metadata collected from pax `GNU.sparse.*` records.
#[derive(Debug, Default)]
pub(crate) struct PaxSparse {
    major: Option<String>,
    minor: Option<String>,
    name: Option<String>,
    realsize: Option<String>,
    size: Option<String>,
    numblocks: Option<String>,
    map: Option<String>,
    offsets: Vec<String>,
    numbytes: Vec<String>,
    seen_key: bool,
}

impl PaxSparse {
    /// Record one pax key/value pair (only `GNU.sparse.*` keys are kept).
    pub(crate) fn record(&mut self, key: &str, value: &str) {
        if !key.starts_with("GNU.sparse.") {
            return;
        }
        self.seen_key = true;
        match key {
            "GNU.sparse.major" => self.major = Some(value.to_string()),
            "GNU.sparse.minor" => self.minor = Some(value.to_string()),
            "GNU.sparse.name" => self.name = Some(value.to_string()),
            "GNU.sparse.realsize" => self.realsize = Some(value.to_string()),
            "GNU.sparse.size" => self.size = Some(value.to_string()),
            "GNU.sparse.numblocks" => self.numblocks = Some(value.to_string()),
            "GNU.sparse.map" => self.map = Some(value.to_string()),
            "GNU.sparse.offset" => self.offsets.push(value.to_string()),
            "GNU.sparse.numbytes" => self.numbytes.push(value.to_string()),
            _ => {}
        }
    }

    #[must_use]
    pub(crate) fn is_sparse(&self) -> bool {
        self.seen_key
    }

    #[must_use]
    pub(crate) fn name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    /// Whether the sparse map lives at the start of the entry body
    /// (GNU.sparse 1.0).
    #[must_use]
    pub(crate) fn map_in_body(&self) -> bool {
        self.major.is_some() || self.minor.is_some()
    }

    /// Validate the pax sparse metadata against the entry header size
    /// and, for 1.0 (or when supplied), the entry body containing the
    /// map. Returns a human-readable format label on success; the
    /// caller raises the `UnsupportedFeature` boundary.
    ///
    /// # Errors
    ///
    /// [`ArchiveError::InvalidArchive`] on missing/inconsistent keys,
    /// malformed numbers or maps, chunks outside the realsize, or a
    /// stored size that does not match the map.
    pub(crate) fn validate(
        &self,
        header_size: u64,
        body: Option<&[u8]>,
    ) -> Result<String, ArchiveError> {
        if self.major.is_some() || self.minor.is_some() {
            let major = self.major.as_deref().ok_or_else(|| {
                ArchiveError::InvalidArchive("GNU sparse: missing GNU.sparse.major".into())
            })?;
            let minor = self.minor.as_deref().ok_or_else(|| {
                ArchiveError::InvalidArchive("GNU sparse: missing GNU.sparse.minor".into())
            })?;
            if !(major == "1" && minor == "0") {
                return Err(ArchiveError::InvalidArchive(format!(
                    "GNU sparse: unsupported pax sparse version {major}.{minor} (expected 1.0)"
                )));
            }
            let realsize = self.realsize.as_deref().ok_or_else(|| {
                ArchiveError::InvalidArchive("GNU sparse: missing GNU.sparse.realsize".into())
            })?;
            let realsize = parse_decimal_str(realsize)?;
            if let Some(body) = body {
                validate_pax_v1_map(body, header_size, realsize)?;
            }
            return Ok("pax GNU.sparse 1.0".into());
        }

        let realsize = self.size.as_deref().ok_or_else(|| {
            ArchiveError::InvalidArchive("GNU sparse: missing GNU.sparse.size".into())
        })?;
        let realsize = parse_decimal_str(realsize)?;
        let numblocks = self.numblocks.as_deref().ok_or_else(|| {
            ArchiveError::InvalidArchive("GNU sparse: missing GNU.sparse.numblocks".into())
        })?;
        let numblocks = parse_decimal_str(numblocks)?;

        let (chunks, format) = if let Some(map) = &self.map {
            let mut chunks = Vec::new();
            if map.is_empty() && numblocks == 0 {
                // Empty map is valid for a zero-chunk sparse file.
            } else {
                let parts: Vec<&str> = map.split(',').collect();
                if parts.len() % 2 != 0 {
                    return Err(ArchiveError::InvalidArchive(
                        "GNU sparse: GNU.sparse.map has an odd number of fields".into(),
                    ));
                }
                if parts.len() / 2 != usize::try_from(numblocks).unwrap_or(usize::MAX) {
                    return Err(ArchiveError::InvalidArchive(format!(
                        "GNU sparse: GNU.sparse.numblocks {numblocks} does not match map ({} entries)",
                        parts.len() / 2
                    )));
                }
                for pair in parts.chunks_exact(2) {
                    chunks.push((parse_decimal_str(pair[0])?, parse_decimal_str(pair[1])?));
                }
            }
            if numblocks != 0 && chunks.len() as u64 != numblocks {
                return Err(ArchiveError::InvalidArchive(
                    "GNU sparse: GNU.sparse.numblocks does not match map".into(),
                ));
            }
            (chunks, "pax GNU.sparse 0.1")
        } else {
            if self.offsets.len() as u64 != numblocks || self.numbytes.len() as u64 != numblocks {
                return Err(ArchiveError::InvalidArchive(format!(
                    "GNU sparse: GNU.sparse.numblocks {numblocks} does not match {} offset / {} numbytes records",
                    self.offsets.len(),
                    self.numbytes.len()
                )));
            }
            let mut chunks = Vec::with_capacity(self.offsets.len());
            for (o, n) in self.offsets.iter().zip(&self.numbytes) {
                chunks.push((parse_decimal_str(o)?, parse_decimal_str(n)?));
            }
            (chunks, "pax GNU.sparse 0.0")
        };

        let total = validate_chunks(&chunks, realsize)?;
        if total != header_size {
            return Err(ArchiveError::InvalidArchive(format!(
                "GNU sparse: stored size {header_size} does not match chunk total {total}"
            )));
        }
        Ok(format.into())
    }
}

fn validate_pax_v1_map(body: &[u8], header_size: u64, realsize: u64) -> Result<(), ArchiveError> {
    let mut pos = 0usize;
    let read_number = |pos: &mut usize| -> Result<u64, ArchiveError> {
        let start = *pos;
        while *pos < body.len() && body[*pos] != b'\n' && body[*pos] != 0 {
            *pos += 1;
        }
        if *pos == start || *pos >= body.len() || body[*pos] != b'\n' {
            return Err(ArchiveError::InvalidArchive(
                "GNU sparse: malformed or truncated 1.0 map".into(),
            ));
        }
        let value = parse_decimal(&body[start..*pos]).ok_or_else(|| {
            ArchiveError::InvalidArchive("GNU sparse: malformed 1.0 map number".into())
        })?;
        *pos += 1;
        Ok(value)
    };

    let count = read_number(&mut pos)?;
    // Each map pair needs at least "0\n0\n" (4 bytes) in the body.
    let remaining = body.len() - pos;
    if count > (remaining as u64) / 4 {
        return Err(ArchiveError::InvalidArchive(format!(
            "GNU sparse: 1.0 map count {count} exceeds entry data"
        )));
    }
    let mut chunks = Vec::new();
    for _ in 0..count {
        let offset = read_number(&mut pos)?;
        let numbytes = read_number(&mut pos)?;
        chunks.push((offset, numbytes));
    }
    let map_end = pos;
    let map_size = (map_end as u64 + 511) & !511u64;
    if body.len() as u64 >= map_size {
        if body[map_end..map_size as usize].iter().any(|&b| b != 0) {
            return Err(ArchiveError::InvalidArchive(
                "GNU sparse: 1.0 map padding is not zero-filled".into(),
            ));
        }
    } else {
        return Err(ArchiveError::InvalidArchive(
            "GNU sparse: truncated 1.0 map padding".into(),
        ));
    }
    let total = validate_chunks(&chunks, realsize)?;
    let expected = map_size
        .checked_add(total)
        .ok_or_else(|| ArchiveError::InvalidArchive("GNU sparse: stored size overflow".into()))?;
    if header_size != expected {
        return Err(ArchiveError::InvalidArchive(format!(
            "GNU sparse: header size {header_size} does not match map ({map_size}) + chunks ({total})"
        )));
    }
    Ok(())
}

/// Build the `UnsupportedFeature` boundary error for a validated pax
/// sparse entry.
pub(crate) fn pax_unsupported(sparse: &PaxSparse, format: &str) -> ArchiveError {
    sparse_unsupported(format, sparse.name())
}

/// Build the `UnsupportedFeature` boundary error for a validated old GNU
/// sparse entry.
pub(crate) fn old_gnu_unsupported(name: Option<&str>) -> ArchiveError {
    sparse_unsupported("old GNU sparse, typeflag 'S'", name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(offset: u64, len: u64) -> [u8; 24] {
        let mut s = [0u8; 24];
        let o = format!("{offset:011o}\0");
        let n = format!("{len:011o}\0");
        s[..12].copy_from_slice(o.as_bytes());
        s[12..].copy_from_slice(n.as_bytes());
        s
    }

    fn old_gnu_header(chunks: &[(u64, u64)], realsize: u64, stored: u64) -> [u8; 512] {
        let mut h = [0u8; 512];
        h[156] = b'S';
        let size = format!("{stored:011o}\0");
        h[124..136].copy_from_slice(size.as_bytes());
        for (i, &(o, n)) in chunks.iter().take(4).enumerate() {
            h[386 + 24 * i..386 + 24 * (i + 1)].copy_from_slice(&slot(o, n));
        }
        let real = format!("{realsize:011o}\0");
        h[483..495].copy_from_slice(real.as_bytes());
        h
    }

    #[test]
    fn valid_old_gnu_passes_validation() {
        let h = old_gnu_header(&[(0, 10), (100, 5)], 200, 15);
        validate_old_gnu(&h, &[]).unwrap();
    }

    #[test]
    fn old_gnu_mismatched_stored_size_rejected() {
        let h = old_gnu_header(&[(0, 10)], 200, 12);
        assert!(matches!(
            validate_old_gnu(&h, &[]),
            Err(ArchiveError::InvalidArchive(_))
        ));
    }

    #[test]
    fn old_gnu_empty_map_metadata_only_headers_accepted() {
        // Synthetic downstream header: no map slots, no realsize, stored
        // size 512 (the opaque payload following the header).
        let mut h = old_gnu_header(&[], 0, 512);
        h[483..495].fill(0);
        validate_old_gnu(&h, &[]).unwrap();
        // All-holes member: realsize set, zero stored bytes.
        let h = old_gnu_header(&[], 4096, 0);
        validate_old_gnu(&h, &[]).unwrap();
        // Malformed non-empty realsize is still rejected.
        let mut bad = old_gnu_header(&[], 0, 0);
        bad[483..495].copy_from_slice(b"00000000009\0");
        assert!(matches!(
            validate_old_gnu(&bad, &[]),
            Err(ArchiveError::InvalidArchive(_))
        ));
    }

    #[test]
    fn old_gnu_chunk_past_realsize_rejected() {
        let h = old_gnu_header(&[(0, 10), (195, 10)], 200, 20);
        assert!(matches!(
            validate_old_gnu(&h, &[]),
            Err(ArchiveError::InvalidArchive(_))
        ));
    }

    #[test]
    fn old_gnu_extended_map_validated() {
        let mut h = old_gnu_header(&[(0, 10), (20, 10), (40, 10), (60, 10)], 500, 55);
        h[482] = 1;
        let mut ext = [0u8; 512];
        ext[0..24].copy_from_slice(&slot(80, 15));
        validate_old_gnu(&h, &ext).unwrap();
        // Truncated extension block is malformed.
        assert!(matches!(
            validate_old_gnu(&h, &[]),
            Err(ArchiveError::InvalidArchive(_))
        ));
    }

    #[test]
    fn pax_01_valid_and_invalid() {
        let mut s = PaxSparse::default();
        s.record("GNU.sparse.size", "500");
        s.record("GNU.sparse.numblocks", "2");
        s.record("GNU.sparse.map", "0,10,100,5");
        assert_eq!(s.validate(15, None).unwrap(), "pax GNU.sparse 0.1");
        assert!(s.validate(16, None).is_err());

        let mut bad = PaxSparse::default();
        bad.record("GNU.sparse.size", "500");
        bad.record("GNU.sparse.numblocks", "2");
        bad.record("GNU.sparse.map", "0,10,600,5");
        assert!(bad.validate(15, None).is_err());
    }

    #[test]
    fn pax_00_valid_and_invalid() {
        let mut s = PaxSparse::default();
        s.record("GNU.sparse.size", "500");
        s.record("GNU.sparse.numblocks", "1");
        s.record("GNU.sparse.offset", "0");
        s.record("GNU.sparse.numbytes", "10");
        assert_eq!(s.validate(10, None).unwrap(), "pax GNU.sparse 0.0");

        let mut bad = PaxSparse::default();
        bad.record("GNU.sparse.size", "500");
        bad.record("GNU.sparse.numblocks", "2");
        bad.record("GNU.sparse.offset", "0");
        bad.record("GNU.sparse.numbytes", "10");
        assert!(bad.validate(10, None).is_err());
    }

    #[test]
    fn pax_10_map_validated() {
        let mut s = PaxSparse::default();
        s.record("GNU.sparse.major", "1");
        s.record("GNU.sparse.minor", "0");
        s.record("GNU.sparse.name", "sparse.bin");
        s.record("GNU.sparse.realsize", "500");

        let mut body = Vec::new();
        body.extend_from_slice(b"1\n0\n10\n");
        body.resize(512, 0);
        body.extend_from_slice(&[0xAA; 10]);
        assert_eq!(
            s.validate(522, Some(&body[..512])).unwrap(),
            "pax GNU.sparse 1.0"
        );

        let mut bad = Vec::new();
        bad.extend_from_slice(b"2\n0\n10\n");
        bad.resize(512, 0);
        assert!(s.validate(522, Some(&bad[..512])).is_err());
    }
}
