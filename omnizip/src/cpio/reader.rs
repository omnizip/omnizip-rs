//! CPIO reader — port of `omnizip/formats/cpio/reader.rb`: scan
//! records, parse each header, collect bodies. Supports newc and CRC
//! (the CRC variant stores each entry's CRC32 in the header check field).
#![forbid(unsafe_code)]

use crate::archive_core::{ArchiveEntry, ArchiveError, ArchiveReader, EntryKind};
use crate::cpio::parse_crc;
use crate::cpio::{pad4, parse_hex_at, HEADER_SIZE, MAGIC_CRC, MAGIC_NEWC, MAGIC_ODC};
use std::path::Path;

/// Reads a CPIO archive held in memory.
pub struct CpioReader {
    data: Vec<u8>,
    entries: Vec<ArchiveEntry>,
    /// (data_start, data_len) for each entry.
    spans: Vec<(usize, usize)>,
}

impl CpioReader {
    /// Parse a CPIO archive from raw bytes.
    ///
    /// # Errors
    ///
    /// [`ArchiveError::InvalidArchive`] on truncated or malformed
    /// input.
    pub fn from_bytes(data: &[u8]) -> Result<Self, ArchiveError> {
        if data.len() < 6
            || !(data.starts_with(MAGIC_NEWC)
                || data.starts_with(MAGIC_CRC)
                || data.starts_with(b"070701")
                || data.starts_with(MAGIC_ODC))
        {
            return Err(ArchiveError::InvalidArchive("not a cpio archive".into()));
        }
        let mut entries = Vec::new();
        let mut spans = Vec::new();
        let mut cursor = 0usize;
        while cursor < data.len() {
            if data.len() - cursor < HEADER_SIZE {
                // Truncated mid-archive: stop cleanly rather than emit
                // a "bad magic" error on short tail noise.
                break;
            }
            let magic = &data[cursor..cursor + 6];
            // Validate magic up front even on truncated last records:
            // if the trailing bytes don't look like newc/CRC/odc, stop.
            if magic != MAGIC_NEWC && magic != MAGIC_CRC && magic != b"070701" && magic != MAGIC_ODC
            {
                if magic.starts_with(b"TRAILER") {
                    break;
                }
                break;
            }
            if magic == MAGIC_ODC {
                // Old portable (odc) record: octal ASCII fields, no
                // padding after the name or body (Ruby `parse_odc`).
                let record = data.get(cursor..cursor + 76).ok_or_else(|| {
                    ArchiveError::InvalidArchive("truncated cpio odc header".into())
                })?;
                let dev = parse_octal_at(record, 6, 6) as u32;
                let mode = parse_octal_at(record, 18, 6) as u32;
                let uid = parse_octal_at(record, 24, 6) as u32;
                let gid = parse_octal_at(record, 30, 6) as u32;
                let nlink = parse_octal_at(record, 36, 6) as u32;
                let rdev = parse_octal_at(record, 42, 6) as u32;
                let mtime = parse_octal_at(record, 48, 11);
                let namesize = parse_octal_at(record, 59, 6) as usize;
                let filesize = parse_octal_at(record, 65, 11) as usize;
                let name_start = cursor + 76;
                let name_end = name_start
                    .checked_add(namesize)
                    .ok_or_else(|| ArchiveError::InvalidArchive("namesize overflow".into()))?;
                let name_bytes = data
                    .get(name_start..name_end)
                    .ok_or_else(|| ArchiveError::InvalidArchive("name out of range".into()))?;
                let name =
                    std::str::from_utf8(name_bytes.strip_suffix(b"\0").unwrap_or(name_bytes))
                        .map_err(|e| ArchiveError::InvalidArchive(format!("name utf-8: {e}")))?
                        .to_string();
                let body_start = name_end;
                if name == "TRAILER!!!" {
                    break;
                }
                let kind = match mode & 0o170_000 {
                    0o040_000 => EntryKind::Directory,
                    0o120_000 => EntryKind::Symlink(String::new()),
                    _ => EntryKind::Regular,
                };
                entries.push(ArchiveEntry {
                    name,
                    size: Some(filesize as u64),
                    mtime: Some(mtime),
                    mode: Some(mode & 0o7777),
                    kind,
                    uid: Some(uid),
                    gid: Some(gid),
                    uname: String::new(),
                    gname: String::new(),
                    method: Some(0),
                    compressed_size: None,
                    crc32: None,
                    dos_time: None,
                    dos_date: None,
                    attributes: None,
                    has_stream: None,
                    is_empty: None,
                    is_anti: None,
                    nlink: Some(nlink),
                    dev_major: Some(dev >> 8),
                    dev_minor: Some(dev & 0xFF),
                    rdev_major: Some(rdev >> 8),
                    rdev_minor: Some(rdev & 0xFF),
                });
                spans.push((body_start, filesize));
                cursor = body_start
                    .checked_add(filesize)
                    .ok_or_else(|| ArchiveError::InvalidArchive("cpio body overflow".into()))?;
                continue;
            }
            if magic == b"070701" {
                // legacy "070701" (no version) — treat as newc
            } else if magic != MAGIC_NEWC && magic != MAGIC_CRC {
                if magic == b"TRAILER!!!" {
                    break;
                }
                return Err(ArchiveError::InvalidArchive(format!(
                    "cpio bad magic: {:?}",
                    std::str::from_utf8(magic).unwrap_or("?")
                )));
            }
            let ino = parse_hex_at(data, cursor + 6, 8);
            let mode = parse_hex_at(data, cursor + 14, 8) as u32;
            let uid = parse_hex_at(data, cursor + 22, 8) as u32;
            let gid = parse_hex_at(data, cursor + 30, 8) as u32;
            let nlink = parse_hex_at(data, cursor + 38, 8) as u32;
            let mtime = parse_hex_at(data, cursor + 46, 8);
            let filesize = parse_hex_at(data, cursor + 54, 8) as usize;
            let dev_major = parse_hex_at(data, cursor + 62, 8) as u32;
            let dev_minor = parse_hex_at(data, cursor + 70, 8) as u32;
            let rdev_major = parse_hex_at(data, cursor + 78, 8) as u32;
            let rdev_minor = parse_hex_at(data, cursor + 86, 8) as u32;
            let _ = ino;
            let namesize = parse_hex_at(data, cursor + 94, 8) as usize;
            let check = parse_crc(data, cursor + 102, 8);

            let name_start = cursor + HEADER_SIZE;
            let name_end = name_start
                .checked_add(namesize.saturating_sub(1))
                .ok_or_else(|| ArchiveError::InvalidArchive("namesize overflow".into()))?;
            let name = std::str::from_utf8(
                data.get(name_start..name_end)
                    .ok_or_else(|| ArchiveError::InvalidArchive("name out of range".into()))?,
            )
            .map_err(|e| ArchiveError::InvalidArchive(format!("name utf-8: {e}")))?
            .to_string();

            let padded_hdr = HEADER_SIZE + namesize;
            let pad = pad4(padded_hdr);
            let body_start = name_start
                .checked_add(namesize)
                .and_then(|v| v.checked_add(pad))
                .ok_or_else(|| ArchiveError::InvalidArchive("cpio body overflow".into()))?;
            let body_pad = pad4(filesize);
            let body_end = body_start
                .checked_add(filesize)
                .and_then(|e| e.checked_add(body_pad))
                .ok_or_else(|| ArchiveError::InvalidArchive("body overflow".into()))?;

            if name == "TRAILER!!!" {
                break;
            }

            // Field type comes from mode's file-type bits; newc uses
            // S_IFMT in the mode field.
            let kind = match mode & 0o170_000 {
                0o040_000 => EntryKind::Directory,
                0o120_000 => EntryKind::Symlink(String::new()),
                _ => EntryKind::Regular,
            };

            entries.push(ArchiveEntry {
                name,
                size: Some(filesize as u64),
                mtime: Some(mtime),
                mode: Some(mode & 0o7777),
                kind,
                uid: Some(uid),
                gid: Some(gid),
                uname: String::new(),
                gname: String::new(),
                method: Some(0),
                compressed_size: None,
                crc32: None,
                dos_time: None,
                dos_date: None,
                attributes: None,
                has_stream: None,
                is_empty: None,
                is_anti: None,
                nlink: Some(nlink),
                dev_major: Some(dev_major),
                dev_minor: Some(dev_minor),
                rdev_major: Some(rdev_major),
                rdev_minor: Some(rdev_minor),
            });
            spans.push((body_start, filesize));
            let _ = check;
            cursor = body_end;
        }
        Ok(Self {
            data: data.to_vec(),
            entries,
            spans,
        })
    }

    /// Open a CPIO file from disk.
    ///
    /// # Errors
    ///
    /// IO or archive structure errors.
    pub fn open(path: &Path) -> Result<Self, ArchiveError> {
        let data = std::fs::read(path).map_err(|e| ArchiveError::io("read", path, e))?;
        Self::from_bytes(&data)
    }
}

impl ArchiveReader for CpioReader {
    fn entries(&mut self) -> Result<Vec<ArchiveEntry>, ArchiveError> {
        // Symlink bodies carry the target; resolve them now.
        for i in 0..self.entries.len() {
            if matches!(self.entries[i].kind, EntryKind::Symlink(ref t) if t.is_empty()) {
                if let Ok(body) = self.read_entry(i) {
                    if let EntryKind::Symlink(ref mut empty) = self.entries[i].kind {
                        *empty = String::from_utf8_lossy(&body).into_owned();
                    }
                }
            }
        }
        Ok(self.entries.clone())
    }

    fn read_entry(&mut self, index: usize) -> Result<Vec<u8>, ArchiveError> {
        let (start, len) = self
            .spans
            .get(index)
            .copied()
            .ok_or_else(|| ArchiveError::InvalidArchive(format!("no cpio entry {index}")))?;
        let end = start
            .checked_add(len)
            .ok_or_else(|| ArchiveError::InvalidArchive("cpio entry span overflow".into()))?;
        self.data
            .get(start..end)
            .map(<[u8]>::to_vec)
            .ok_or_else(|| ArchiveError::InvalidArchive("cpio entry body out of bounds".into()))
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
                .ok_or_else(|| ArchiveError::InvalidArchive(format!("no cpio entry {index}")))?;
            let span_len = self.spans.get(index).map_or(0, |&(_, len)| len as u64);
            (entry.name.clone(), entry.size.unwrap_or(span_len), span_len)
        };
        crate::archive_core::ensure_within_limit(&name, declared.max(span_len), limit)?;
        self.read_entry(index)
    }
}

/// Octal ASCII field at `offset` (`width` bytes) — Ruby `.to_i(8)`
/// semantics: digits parse until the first non-octal character.
fn parse_octal_at(buf: &[u8], offset: usize, width: usize) -> u64 {
    let end = (offset + width).min(buf.len());
    let mut value = 0u64;
    for &b in &buf[offset..end] {
        match b {
            b'0'..=b'7' => value = value * 8 + u64::from(b - b'0'),
            _ => break,
        }
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_non_cpio() {
        assert!(CpioReader::from_bytes(b"not cpio").is_err());
    }

    /// Build one odc record (octal ASCII header + name + body).
    fn odc_record(name: &str, body: &[u8], mode: u32) -> Vec<u8> {
        let mut buf = Vec::new();
        let field = |v: u64, w: usize, out: &mut Vec<u8>| {
            let octal = format!("{v:0w$o}");
            debug_assert_eq!(octal.len(), w, "odc field {v:o} overflows {w}");
            out.extend_from_slice(octal.as_bytes());
        };
        buf.extend_from_slice(b"070707");
        field(0o777_777, 6, &mut buf); // dev
        field(1, 6, &mut buf); // ino
        field(u64::from(mode), 6, &mut buf); // mode
        field(0o765, 6, &mut buf); // uid
        field(0o24, 6, &mut buf); // gid
        field(3, 6, &mut buf); // nlink
        field(0, 6, &mut buf); // rdev
        field(0o14013221626, 11, &mut buf); // mtime
        field(u64::from(name.len() as u64 + 1), 6, &mut buf); // namesize (+NUL)
        field(body.len() as u64, 11, &mut buf); // filesize
        buf.extend_from_slice(name.as_bytes());
        buf.push(0);
        buf.extend_from_slice(body);
        buf
    }

    #[test]
    fn parses_odc_old_format() {
        let mut buf = odc_record("Fonts/", &[], 0o040_755);
        buf.extend_from_slice(&odc_record("Fonts/a.ttf", b"abc", 0o100_644));
        buf.extend_from_slice(&odc_record("TRAILER!!!", &[], 0));

        let mut reader = CpioReader::from_bytes(&buf).expect("parse odc");
        let entries = reader.entries().expect("entries");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "Fonts/");
        assert!(matches!(entries[0].kind, EntryKind::Directory));
        assert_eq!(entries[1].name, "Fonts/a.ttf");
        assert_eq!(reader.read_entry(1).unwrap(), b"abc");
    }
}

#[cfg(test)]
mod ref_tests {
    use super::*;

    /// System `cpio -o -H newc` output of "h.txt" containing "hello\n".
    #[test]
    fn reads_system_cpio() {
        let d = std::fs::read("/tmp/ref.cpio").unwrap_or_default();
        if d.is_empty() {
            return; // fixture not present in CI
        }
        let mut r = CpioReader::from_bytes(&d).unwrap();
        let entries = r.entries().unwrap();
        assert_eq!(entries[0].name, "h.txt");
        assert_eq!(r.read_entry(0).unwrap(), b"hello\n");
    }
}
