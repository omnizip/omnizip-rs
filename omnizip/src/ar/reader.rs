//! `ar` reader — parses SysV/GNU and BSD variant archives from memory.
#![forbid(unsafe_code)]

use crate::ar::{
    BSD_SYMBOL_TABLE, HEADER_SIZE, MAGIC, STRING_TABLE, SYMBOL_TABLE, SYMBOL_TABLE_64,
};
use crate::archive_core::{ArchiveEntry, ArchiveError, ArchiveReader, EntryKind};
use std::path::Path;

/// One raw member header discovered during the first scan pass.
struct RawHeader {
    name_field: [u8; 16],
    mtime: u64,
    uid: u64,
    gid: u64,
    mode: u64,
    size: u64,
    data_start: usize,
}

/// Reads an `ar` archive held in memory.
pub struct ArReader {
    data: Vec<u8>,
    entries: Vec<ArchiveEntry>,
    /// (data start, data length) for each exposed entry.
    spans: Vec<(usize, usize)>,
}

impl ArReader {
    /// Parse an `ar` archive from raw bytes.
    ///
    /// # Errors
    ///
    /// [`ArchiveError::InvalidArchive`] on truncated headers, bad
    /// signatures, invalid numeric fields, or unresolvable long names.
    pub fn from_bytes(data: &[u8]) -> Result<Self, ArchiveError> {
        if data.len() < MAGIC.len() {
            return Err(ArchiveError::InvalidArchive("not an ar archive".into()));
        }
        if data.starts_with(b"!<thin>\n") {
            return Err(ArchiveError::UnsupportedFeature {
                reason: "thin ar archives are not supported".into(),
            });
        }
        if !data.starts_with(MAGIC) {
            return Err(ArchiveError::InvalidArchive("not an ar archive".into()));
        }

        let raw = scan_headers(data)?;

        // Locate the GNU extended filename table (`//`), if present.
        let mut string_table: Option<(usize, usize)> = None;
        for header in &raw {
            let header_name = trimmed_name(&header.name_field);
            if header_name == STRING_TABLE {
                if string_table.is_some() {
                    return Err(ArchiveError::InvalidArchive(
                        "more than one ar filename table".into(),
                    ));
                }
                let len = usize::try_from(header.size)
                    .map_err(|_| ArchiveError::InvalidArchive("ar size overflow".into()))?;
                string_table = Some((header.data_start, len));
            }
        }
        let strtab: &[u8] = match string_table {
            Some((start, len)) => data.get(start..start + len).ok_or_else(|| {
                ArchiveError::InvalidArchive("truncated ar filename table".into())
            })?,
            None => &[],
        };

        let mut entries = Vec::new();
        let mut spans = Vec::new();
        for header in &raw {
            let Some((name, data_start, data_len)) = resolve_member(header, data, strtab)? else {
                continue;
            };
            let body = data
                .get(data_start..data_start + data_len)
                .ok_or_else(|| ArchiveError::InvalidArchive("truncated ar member data".into()))?;
            let mode = header.mode;
            let kind = match mode & 0o170_000 {
                0o040_000 => EntryKind::Directory,
                0o120_000 => {
                    let target = String::from_utf8_lossy(body)
                        .trim_end_matches('\0')
                        .to_string();
                    EntryKind::Symlink(target)
                }
                _ => EntryKind::Regular,
            };
            let mut entry = ArchiveEntry::file(name, data_len as u64);
            entry.mtime = Some(header.mtime);
            entry.mode = Some((mode & 0o7777) as u32);
            entry.kind = kind;
            entry.uid = Some(header.uid as u32);
            entry.gid = Some(header.gid as u32);
            entry.method = Some(0);
            entries.push(entry);
            spans.push((data_start, data_len));
        }

        Ok(Self {
            data: data.to_vec(),
            entries,
            spans,
        })
    }

    /// Open an `ar` file from disk.
    ///
    /// # Errors
    ///
    /// IO or archive structure errors.
    pub fn open(path: &Path) -> Result<Self, ArchiveError> {
        let data = std::fs::read(path).map_err(|e| ArchiveError::io("read", path, e))?;
        Self::from_bytes(&data)
    }

    /// Index of the first member with the given name.
    #[must_use]
    pub fn member_index(&self, name: &str) -> Option<usize> {
        self.entries.iter().position(|e| e.name == name)
    }

    /// Raw bytes of the first member with the given name.
    #[must_use]
    pub fn member_bytes(&self, name: &str) -> Option<&[u8]> {
        let index = self.member_index(name)?;
        let (start, len) = self.spans[index];
        self.data.get(start..start + len)
    }

    /// Member names in archive order.
    #[must_use]
    pub fn member_names(&self) -> Vec<&str> {
        self.entries.iter().map(|e| e.name.as_str()).collect()
    }
}

impl ArchiveReader for ArReader {
    fn entries(&mut self) -> Result<Vec<ArchiveEntry>, ArchiveError> {
        Ok(self.entries.clone())
    }

    fn read_entry(&mut self, index: usize) -> Result<Vec<u8>, ArchiveError> {
        let (start, len) = self
            .spans
            .get(index)
            .copied()
            .ok_or_else(|| ArchiveError::InvalidArchive(format!("no ar entry {index}")))?;
        let end = start
            .checked_add(len)
            .ok_or_else(|| ArchiveError::InvalidArchive("ar member span overflow".into()))?;
        Ok(self
            .data
            .get(start..end)
            .ok_or_else(|| ArchiveError::InvalidArchive("truncated ar member data".into()))?
            .to_vec())
    }

    fn read_entry_bounded(
        &mut self,
        index: usize,
        policy: &crate::archive_core::security::SecurityPolicy,
        budget: &crate::archive_core::security::ExtractionBudget,
    ) -> Result<Vec<u8>, ArchiveError> {
        let limit = budget.remaining_stream_limit(policy);
        let (name, declared, span_len) = {
            let entry = self
                .entries
                .get(index)
                .ok_or_else(|| ArchiveError::InvalidArchive(format!("no ar entry {index}")))?;
            let span_len = self.spans.get(index).map_or(0, |&(_, len)| len as u64);
            (entry.name.clone(), entry.size.unwrap_or(span_len), span_len)
        };
        crate::archive_core::ensure_within_limit(&name, declared.max(span_len), limit)?;
        self.read_entry(index)
    }
}

/// First pass: validate every 60-byte header and compute member spans.
fn scan_headers(data: &[u8]) -> Result<Vec<RawHeader>, ArchiveError> {
    let mut headers = Vec::new();
    let mut cursor = MAGIC.len();
    while cursor < data.len() {
        if data.len() - cursor < HEADER_SIZE {
            return Err(ArchiveError::InvalidArchive(
                "truncated ar member header".into(),
            ));
        }
        let header = &data[cursor..cursor + HEADER_SIZE];
        if &header[58..60] != b"`\n" {
            return Err(ArchiveError::InvalidArchive(
                "bad ar member header terminator".into(),
            ));
        }
        let mut name_field = [0u8; 16];
        name_field.copy_from_slice(&header[0..16]);
        let mtime = parse_numeric(&header[16..28], 10, true, "mtime")?;
        let uid = parse_numeric(&header[28..34], 10, true, "uid")?;
        let gid = parse_numeric(&header[34..40], 10, true, "gid")?;
        let mode = parse_numeric(&header[40..48], 8, true, "mode")?;
        let size = parse_numeric(&header[48..58], 10, false, "size")?;

        let data_start = cursor + HEADER_SIZE;
        let size_usize = usize::try_from(size)
            .map_err(|_| ArchiveError::InvalidArchive("ar member size overflow".into()))?;
        let data_end = data_start
            .checked_add(size_usize)
            .ok_or_else(|| ArchiveError::InvalidArchive("ar member size overflow".into()))?;
        if data_end > data.len() {
            return Err(ArchiveError::InvalidArchive(
                "truncated ar member data".into(),
            ));
        }
        // Members are padded to even offsets with a single fill byte.
        // Accept an unpadded final member at exactly EOF; otherwise the
        // pad byte must exist.
        let next = if size_usize % 2 == 1 && data_end < data.len() {
            data_end + 1
        } else {
            data_end
        };
        headers.push(RawHeader {
            name_field,
            mtime,
            uid,
            gid,
            mode,
            size,
            data_start,
        });
        cursor = next;
    }
    Ok(headers)
}

/// The 16-byte name field with trailing spaces/NULs removed.
fn trimmed_name(field: &[u8; 16]) -> &[u8] {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    let mut name = &field[..end];
    while let Some((&last, rest)) = name.split_last() {
        if last == b' ' {
            name = rest;
        } else {
            break;
        }
    }
    name
}

/// Resolve a header's member name and effective data span. Returns
/// `Ok(None)` for special members that are not exposed as entries.
fn resolve_member(
    header: &RawHeader,
    data: &[u8],
    strtab: &[u8],
) -> Result<Option<(String, usize, usize)>, ArchiveError> {
    let field = trimmed_name(&header.name_field);
    if field.is_empty() {
        return Err(ArchiveError::InvalidArchive(
            "ar member has an empty name".into(),
        ));
    }
    if field == SYMBOL_TABLE || field == SYMBOL_TABLE_64 || field == STRING_TABLE {
        return Ok(None);
    }

    let size = usize::try_from(header.size)
        .map_err(|_| ArchiveError::InvalidArchive("ar member size overflow".into()))?;

    // GNU/SVR4 long filename: "/<offset>" into the "//" string table.
    if field[0] == b'/' {
        let digits = &field[1..];
        if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
            return Err(ArchiveError::InvalidArchive(
                "unsupported ar special member name".into(),
            ));
        }
        let offset = parse_numeric(digits, 10, false, "long-name offset")?;
        let offset = usize::try_from(offset)
            .map_err(|_| ArchiveError::InvalidArchive("ar long-name offset overflow".into()))?;
        let name = gnu_long_name(strtab, offset)?;
        if name.as_bytes().starts_with(BSD_SYMBOL_TABLE) {
            return Ok(None);
        }
        return Ok(Some((name, header.data_start, size)));
    }

    // BSD long filename: "#1/<len>", filename prepended to the data.
    if field.starts_with(b"#1/") {
        let len_bytes = &field[3..];
        if len_bytes.is_empty() || !len_bytes.iter().all(u8::is_ascii_digit) {
            return Err(ArchiveError::InvalidArchive(
                "invalid BSD ar long name".into(),
            ));
        }
        let name_len = parse_numeric(len_bytes, 10, false, "BSD long-name length")?;
        let name_len = usize::try_from(name_len)
            .map_err(|_| ArchiveError::InvalidArchive("BSD long-name length overflow".into()))?;
        if name_len > size {
            return Err(ArchiveError::InvalidArchive(
                "BSD ar long name longer than member".into(),
            ));
        }
        let name_bytes = data
            .get(header.data_start..header.data_start + name_len)
            .ok_or_else(|| ArchiveError::InvalidArchive("truncated BSD ar long name".into()))?;
        let mut trimmed = name_bytes;
        while trimmed.last() == Some(&0) {
            trimmed = &trimmed[..trimmed.len() - 1];
        }
        let name = std::str::from_utf8(trimmed)
            .map_err(|e| ArchiveError::InvalidArchive(format!("ar name utf-8: {e}")))?
            .to_string();
        if name.is_empty() {
            return Err(ArchiveError::InvalidArchive(
                "ar member has an empty name".into(),
            ));
        }
        if name.starts_with("__.SYMDEF") {
            return Ok(None);
        }
        let data_start = header.data_start + name_len;
        return Ok(Some((name, data_start, size - name_len)));
    }

    // Ordinary short name. GNU appends a trailing '/' terminator.
    let mut name_bytes = field;
    if name_bytes.len() > 1 && name_bytes.last() == Some(&b'/') {
        name_bytes = &name_bytes[..name_bytes.len() - 1];
    }
    if name_bytes.starts_with(BSD_SYMBOL_TABLE) {
        return Ok(None);
    }
    let name = std::str::from_utf8(name_bytes)
        .map_err(|e| ArchiveError::InvalidArchive(format!("ar name utf-8: {e}")))?
        .to_string();
    if name.is_empty() {
        return Err(ArchiveError::InvalidArchive(
            "ar member has an empty name".into(),
        ));
    }
    Ok(Some((name, header.data_start, size)))
}

/// Resolve a name at `offset` in the GNU string table. Entries are
/// newline terminated (`name/\n`); backslashes are normalised to `/`.
fn gnu_long_name(strtab: &[u8], offset: usize) -> Result<String, ArchiveError> {
    let rest = strtab
        .get(offset..)
        .ok_or_else(|| ArchiveError::InvalidArchive("ar long-name offset out of range".into()))?;
    let end = rest
        .iter()
        .position(|&b| b == b'\n')
        .ok_or_else(|| ArchiveError::InvalidArchive("unterminated ar long name".into()))?;
    let mut name = &rest[..end];
    if name.last() == Some(&b'/') {
        name = &name[..name.len() - 1];
    }
    let normalized: Vec<u8> = name
        .iter()
        .map(|&b| if b == b'\\' { b'/' } else { b })
        .collect();
    if normalized.is_empty() {
        return Err(ArchiveError::InvalidArchive(
            "empty ar long name in filename table".into(),
        ));
    }
    String::from_utf8(normalized)
        .map_err(|e| ArchiveError::InvalidArchive(format!("ar name utf-8: {e}")))
}

/// Parse an ASCII numeric header field (decimal or octal), checking
/// overflow and rejecting stray characters.
fn parse_numeric(
    field: &[u8],
    radix: u32,
    allow_blank: bool,
    what: &str,
) -> Result<u64, ArchiveError> {
    let mut start = 0;
    let mut end = field.len();
    while start < end && matches!(field[start], b' ' | b'\t' | 0) {
        start += 1;
    }
    while end > start && matches!(field[end - 1], b' ' | b'\t' | 0) {
        end -= 1;
    }
    if start == end {
        if allow_blank {
            return Ok(0);
        }
        return Err(ArchiveError::InvalidArchive(format!(
            "ar {what} field is empty"
        )));
    }
    let mut value = 0u64;
    for &byte in &field[start..end] {
        let digit = u32::from(byte)
            .checked_sub(u32::from(b'0'))
            .filter(|d| *d < radix)
            .ok_or_else(|| ArchiveError::InvalidArchive(format!("invalid ar {what} field")))?;
        value = value
            .checked_mul(u64::from(radix))
            .and_then(|v| v.checked_add(u64::from(digit)))
            .ok_or_else(|| ArchiveError::InvalidArchive(format!("ar {what} field overflow")))?;
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Build a raw member record for hand-built fixtures.
    fn raw_member(name: &[u8], body: &[u8], mode: u64) -> Vec<u8> {
        let mut header = vec![b' '; HEADER_SIZE];
        let copy_len = name.len().min(16);
        header[..copy_len].copy_from_slice(&name[..copy_len]);
        let fields = [
            (16, 12, format!("{:<12}", 1_700_000_000u64)),
            (28, 6, format!("{:<6}", 0)),
            (34, 6, format!("{:<6}", 0)),
            (40, 8, format!("{:<8o}", mode)),
            (48, 10, format!("{:<10}", body.len())),
        ];
        for (start, width, text) in fields {
            let bytes = text.as_bytes();
            let copy = bytes.len().min(width);
            header[start..start + copy].copy_from_slice(&bytes[..copy]);
        }
        header[58] = b'`';
        header[59] = b'\n';
        let mut out = header;
        out.extend_from_slice(body);
        if body.len() % 2 == 1 {
            out.push(b'\n');
        }
        out
    }

    #[test]
    fn rejects_non_ar() {
        assert!(ArReader::from_bytes(b"not an ar archive").is_err());
        assert!(ArReader::from_bytes(b"!<thin>\n").is_err());
    }

    #[test]
    fn parses_basic_members_and_skips_symbol_table() {
        let mut data = MAGIC.to_vec();
        data.extend_from_slice(&raw_member(b"/", b"symbols", 0));
        data.extend_from_slice(&raw_member(b"a.txt/", b"hello", 0o100_644));
        data.extend_from_slice(&raw_member(b"odd.bin/", b"123", 0o100_644));
        let mut reader = ArReader::from_bytes(&data).expect("parse");
        let entries = reader.entries().unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "a.txt");
        assert_eq!(entries[0].mode, Some(0o644));
        assert_eq!(entries[0].size, Some(5));
        assert_eq!(reader.read_entry(0).unwrap(), b"hello");
        assert_eq!(entries[1].name, "odd.bin");
        assert_eq!(reader.read_entry(1).unwrap(), b"123");
    }

    #[test]
    fn resolves_gnu_and_bsd_long_names() {
        let long_name = b"a-very-long-file-name.txt";
        let mut strtab = Vec::new();
        strtab.extend_from_slice(long_name);
        strtab.extend_from_slice(b"/\n");
        let mut data = MAGIC.to_vec();
        data.extend_from_slice(&raw_member(b"//", &strtab, 0o100_644));
        data.extend_from_slice(&raw_member(b"/0", b"gnu-data", 0o100_644));

        // BSD inline long name: "#1/34" with the name prepended.
        let bsd_name = b"another-very-long-bsd-filename";
        let mut name_field = b"#1/".to_vec();
        name_field.extend_from_slice(bsd_name.len().to_string().as_bytes());
        let mut bsd_body = bsd_name.to_vec();
        bsd_body.extend_from_slice(b"bsd-data");
        data.extend_from_slice(&raw_member(&name_field, &bsd_body, 0o100_644));

        let mut reader = ArReader::from_bytes(&data).expect("parse long names");
        let entries = reader.entries().unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "a-very-long-file-name.txt");
        assert_eq!(reader.read_entry(0).unwrap(), b"gnu-data");
        assert_eq!(entries[1].name, "another-very-long-bsd-filename");
        assert_eq!(reader.read_entry(1).unwrap(), b"bsd-data");
    }

    #[test]
    fn rejects_truncated_and_corrupt_headers() {
        let mut data = MAGIC.to_vec();
        data.extend_from_slice(&raw_member(b"a.txt/", b"hello", 0o100_644));
        // Truncated member data.
        assert!(ArReader::from_bytes(&data[..data.len() - 2]).is_err());
        // Bad header terminator.
        let mut bad = data.clone();
        bad[58] = b'X';
        assert!(ArReader::from_bytes(&bad).is_err());
        // Non-numeric size.
        let mut bad_num = data.clone();
        bad_num[48..58].copy_from_slice(b"12345abc  ");
        assert!(ArReader::from_bytes(&bad_num).is_err());
    }
}
