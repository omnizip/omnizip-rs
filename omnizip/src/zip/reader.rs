//! ZIP reader — locate EOCD (with ZIP64), parse the central
//! directory, extract per-entry data with CRC verification.
#![forbid(unsafe_code)]

use crate::archive_core::crc32;
use crate::archive_core::{ArchiveEntry, ArchiveError, ArchiveReader};
use crate::codecs::Codec;
use crate::codecs::StreamingDecoder;
use crate::libdeflate::streaming::RawDeflateStreamingDecoder;
use crate::zip::{
    CENTRAL_SIG, EOCD_SIG, LOCAL_SIG, METHOD_BZIP2, METHOD_DEFLATE, METHOD_DEFLATE64, METHOD_LZMA,
    METHOD_PPMD, METHOD_STORE, METHOD_XZ, METHOD_ZSTD, METHOD_ZSTD_LEGACY, UNIX_EXTRA_FIELD_TAG,
    ZIP64_EOCD_SIG, ZIP64_EXTRA_TAG, ZIP64_LOCATOR_SIG,
};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

struct StoredEntry {
    entry: ArchiveEntry,
    method: u16,
    aes: Option<crate::zip::aes::AesInfo>,
    has_aes_extra: bool,
    aes_error: Option<String>,
    zee: Option<crate::zip::zee::ZeeInfo>,
    zee_extra_present: bool,
    zee_error: Option<String>,
    crc32: u32,
    compressed_size: u64,
    local_offset: u64,
}

#[allow(clippy::too_many_lines)]
fn parse_central_directory(cd: &[u8], n_entries: u64) -> Result<Vec<StoredEntry>, ArchiveError> {
    let mut entries = Vec::with_capacity(n_entries.min(1 << 20) as usize);
    let mut pos = 0usize;
    for _ in 0..n_entries {
        let rec = cd.get(pos..pos + 46).ok_or_else(|| {
            ArchiveError::InvalidArchive("truncated central directory record".into())
        })?;
        if u32::from_le_bytes(rec[0..4].try_into().expect("4")) != CENTRAL_SIG {
            return Err(ArchiveError::InvalidArchive(
                "bad central directory signature".into(),
            ));
        }
        let method = u16::from_le_bytes([rec[10], rec[11]]);
        let dos_time = u16::from_le_bytes([rec[12], rec[13]]);
        let dos_date = u16::from_le_bytes([rec[14], rec[15]]);
        let crc = u32::from_le_bytes(rec[16..20].try_into().expect("4"));
        let mut csize = u32::from_le_bytes(rec[20..24].try_into().expect("4")) as u64;
        let mut usize_ = u32::from_le_bytes(rec[24..28].try_into().expect("4")) as u64;
        let name_len = u16::from_le_bytes([rec[28], rec[29]]) as usize;
        let extra_len = u16::from_le_bytes([rec[30], rec[31]]) as usize;
        let comment_len = u16::from_le_bytes([rec[32], rec[33]]) as usize;
        let ext_attrs = u32::from_le_bytes(rec[38..42].try_into().expect("4"));
        let mut local_off = u32::from_le_bytes(rec[42..46].try_into().expect("4")) as u64;

        let rest = cd
            .get(pos + 46..pos + 46 + name_len + extra_len)
            .ok_or_else(|| {
                ArchiveError::InvalidArchive("truncated central directory name".into())
            })?;
        let name = String::from_utf8_lossy(&rest[..name_len]).into_owned();

        // ZIP64 extra field overrides saturated values; the
        // WinZip AES extra carries strength + real method; the
        // ZEE 0x9101 extra identifies method 91 external encryption;
        // the Info-ZIP unix extra carries a link target (including our
        // hardlink representation).
        let mut aes = None;
        let mut has_aes_extra = false;
        let mut aes_error = None;
        let mut zee = None;
        let mut zee_extra_present = false;
        let mut zee_error = None;
        let mut unix_link = None;
        let mut off = name_len;
        while off + 4 <= name_len + extra_len {
            let tag = u16::from_le_bytes([rest[off], rest[off + 1]]);
            let sz = u16::from_le_bytes([rest[off + 2], rest[off + 3]]) as usize;
            if tag == crate::zip::aes::AES_EXTRA_TAG {
                has_aes_extra = true;
                if let Some(body) = rest.get(off + 4..off + 4 + sz) {
                    match crate::zip::aes::parse_extra(body) {
                        Ok(info) => aes = Some(info),
                        Err(err) => aes_error = Some(err.to_string()),
                    }
                } else {
                    aes_error = Some("truncated WinZip AES 0x9901 extra field".into());
                }
            }
            if tag == crate::zip::zee::ZEE_EXTRA_TAG {
                zee_extra_present = true;
                match rest.get(off + 4..off + 4 + sz) {
                    Some(body) => match crate::zip::zee::parse_extra(body) {
                        Ok(info) => zee = Some(info),
                        Err(err) => zee_error = Some(err.to_string()),
                    },
                    None => zee_error = Some("truncated ZEE 0x9101 extra field".into()),
                }
            }
            if tag == UNIX_EXTRA_FIELD_TAG {
                if let Some(body) = rest.get(off + 4..off + 4 + sz) {
                    unix_link = parse_unix_link_target(body);
                }
            }
            if tag == ZIP64_EXTRA_TAG {
                let body = &rest[off + 4..(off + 4 + sz).min(rest.len())];
                let mut b = 0usize;
                if usize_ == u32::MAX as u64 && b + 8 <= body.len() {
                    usize_ = u64::from_le_bytes(body[b..b + 8].try_into().expect("8"));
                    b += 8;
                }
                if csize == u32::MAX as u64 && b + 8 <= body.len() {
                    csize = u64::from_le_bytes(body[b..b + 8].try_into().expect("8"));
                    b += 8;
                }
                if local_off == u32::MAX as u64 && b + 8 <= body.len() {
                    local_off = u64::from_le_bytes(body[b..b + 8].try_into().expect("8"));
                }
            }
            off += 4 + sz;
        }

        // DOS directory attribute (Ruby `ATTR_DIRECTORY`),
        // matching the central directory's `directory?` rule.
        let is_dir = name.ends_with('/') || ext_attrs & 0x10 != 0;
        let unix_mode = (ext_attrs >> 16) & 0o7777;
        let is_symlink = (ext_attrs >> 16) & 0o170000 == 0o120000;
        let kind = if is_symlink {
            // Target from the unix extra, or read lazily via the
            // entry body (Info-ZIP symlink convention).
            crate::archive_core::EntryKind::Symlink(unix_link.unwrap_or_default())
        } else if let Some(target) = unix_link.filter(|t| !t.is_empty()) {
            crate::archive_core::EntryKind::HardLink(target)
        } else if is_dir {
            crate::archive_core::EntryKind::Directory
        } else {
            crate::archive_core::EntryKind::Regular
        };

        entries.push(StoredEntry {
            entry: ArchiveEntry {
                name,
                size: Some(usize_),
                mtime: None,
                mode: Some(unix_mode),
                kind,
                uid: None,
                gid: None,
                uname: String::new(),
                gname: String::new(),
                method: Some(method),
                compressed_size: Some(csize),
                crc32: Some(crc),
                dos_time: Some(dos_time),
                dos_date: Some(dos_date),
                attributes: Some(ext_attrs),
                has_stream: None,
                is_empty: None,
                is_anti: None,
                nlink: None,
                dev_major: None,
                dev_minor: None,
                rdev_major: None,
                rdev_minor: None,
            },
            method,
            aes,
            has_aes_extra,
            aes_error,
            zee,
            zee_extra_present,
            zee_error,
            crc32: crc,
            compressed_size: csize,
            local_offset: local_off,
        });
        pos += 46 + name_len + extra_len + comment_len;
    }
    Ok(entries)
}

/// Facts from a local file header needed to locate an entry's payload.
struct LocalEntryInfo {
    data_start: u64,
    flags: u16,
    compressed_size: u64,
}

fn parse_local_header_fields(
    local_offset: u64,
    header: &[u8; 30],
    st: &StoredEntry,
) -> Result<LocalEntryInfo, ArchiveError> {
    if u32::from_le_bytes(header[0..4].try_into().expect("4")) != LOCAL_SIG {
        return Err(ArchiveError::InvalidArchive(
            "bad local header signature".into(),
        ));
    }
    let flags = u16::from_le_bytes([header[6], header[7]]);
    let name_len = u64::from(u16::from_le_bytes([header[26], header[27]]));
    let extra_len = u64::from(u16::from_le_bytes([header[28], header[29]]));
    let local_csize = u64::from(u32::from_le_bytes(header[18..22].try_into().expect("4")));
    // Data-descriptor streams (flag bit 3) store sizes only in the
    // descriptor, and ZIP64 local headers carry the 0xFFFFFFFF placeholder;
    // the central directory holds the resolved value in both cases.
    let compressed_size = if flags & 0x0008 != 0 || local_csize == u64::from(u32::MAX) {
        st.compressed_size
    } else {
        local_csize
    };
    let data_start = local_offset
        .checked_add(30)
        .and_then(|v| v.checked_add(name_len))
        .and_then(|v| v.checked_add(extra_len))
        .ok_or_else(|| ArchiveError::InvalidArchive("local header offset overflow".into()))?;
    Ok(LocalEntryInfo {
        data_start,
        flags,
        compressed_size,
    })
}

/// Reads a ZIP archive held in memory.
pub struct ZipReader {
    data: Vec<u8>,
    entries: Vec<StoredEntry>,
    password: Option<String>,
}

impl ZipReader {
    /// Parse a ZIP from raw bytes.
    ///
    /// # Errors
    ///
    /// [`ArchiveError::InvalidArchive`] on a missing EOCD or a
    /// malformed central directory.
    pub fn from_bytes(data: &[u8]) -> Result<Self, ArchiveError> {
        let eocd_at = find_eocd(data).ok_or_else(|| {
            ArchiveError::InvalidArchive("end of central directory not found".into())
        })?;
        let disk = u16::from_le_bytes([data[eocd_at + 4], data[eocd_at + 5]]);
        let _ = disk;
        let n_entries = u64::from(u16::from_le_bytes([data[eocd_at + 10], data[eocd_at + 11]]));
        let cd_size = u64::from(u32::from_le_bytes(
            data[eocd_at + 12..eocd_at + 16].try_into().expect("4"),
        ));
        let cd_offset = u64::from(u32::from_le_bytes(
            data[eocd_at + 16..eocd_at + 20].try_into().expect("4"),
        ));

        // ZIP64: locator sits just before the EOCD.
        let mut n64 = n_entries;
        let mut cd_start = cd_offset;
        let mut cd_len = cd_size;
        if eocd_at >= 20 {
            let loc = &data[eocd_at - 20..eocd_at];
            if u32::from_le_bytes(loc[0..4].try_into().expect("4")) == ZIP64_LOCATOR_SIG {
                let z64_off = u64::from_le_bytes(loc[8..16].try_into().expect("8"));
                let z64_off = usize::try_from(z64_off).map_err(|_| {
                    ArchiveError::InvalidArchive("ZIP64 directory offset out of range".into())
                })?;
                if let Some(z) = data.get(z64_off..z64_off.saturating_add(56)) {
                    if u32::from_le_bytes(z[0..4].try_into().expect("4")) == ZIP64_EOCD_SIG {
                        n64 = u64::from_le_bytes(z[32..40].try_into().expect("8"));
                        cd_len = u64::from_le_bytes(z[40..48].try_into().expect("8"));
                        cd_start = u64::from_le_bytes(z[48..56].try_into().expect("8"));
                    }
                }
            }
        }
        let _ = cd_len;

        let cd_start = usize::try_from(cd_start).map_err(|_| {
            ArchiveError::InvalidArchive("central directory offset out of range".into())
        })?;
        let cd = data.get(cd_start..).ok_or_else(|| {
            ArchiveError::InvalidArchive("central directory offset past end of archive".into())
        })?;
        let entries = parse_central_directory(cd, n64)?;

        Ok(Self {
            data: data.to_vec(),
            entries,
            password: None,
        })
    }

    /// Supply the password for WinZip-AES (method 99) entries.
    pub fn set_password(&mut self, password: &str) {
        self.password = Some(password.to_string());
    }

    /// Open a ZIP file from disk.
    ///
    /// # Errors
    ///
    /// IO or archive structure errors.
    pub fn open(path: &Path) -> Result<Self, ArchiveError> {
        let data = std::fs::read(path).map_err(|e| ArchiveError::io("read", path, e))?;
        Self::from_bytes(&data)
    }
}

/// Parse an Info-ZIP unix extra field body for its optional link
/// target (after version, uid, gid).
fn parse_unix_link_target(body: &[u8]) -> Option<String> {
    let mut i = 1usize; // version byte
    let uid_len = usize::from(*body.get(i)?);
    i = i.checked_add(1)?.checked_add(uid_len)?;
    let gid_len = usize::from(*body.get(i)?);
    i = i.checked_add(1)?.checked_add(gid_len)?;
    if i >= body.len() {
        return None;
    }
    Some(String::from_utf8_lossy(&body[i..]).into_owned())
}

fn find_eocd(data: &[u8]) -> Option<usize> {
    if data.len() < 22 {
        return None;
    }
    let tail_start = data.len().saturating_sub(22 + u16::MAX as usize);
    let mut i = data.len() - 22;
    loop {
        if u32::from_le_bytes(data[i..i + 4].try_into().expect("4")) == EOCD_SIG {
            return Some(i);
        }
        if i == tail_start {
            return None;
        }
        i -= 1;
    }
}

impl ZipReader {
    // pos/len/method/flags tuple
    #[allow(clippy::type_complexity)]
    fn raw_entry(&self, index: usize) -> Result<(usize, usize, u16, u16), ArchiveError> {
        let st = self
            .entries
            .get(index)
            .ok_or_else(|| ArchiveError::InvalidArchive(format!("no entry {index}")))?;
        let off = usize::try_from(st.local_offset)
            .map_err(|_| ArchiveError::InvalidArchive("local header offset out of range".into()))?;
        let lh = self
            .data
            .get(off..off.saturating_add(30))
            .ok_or_else(|| ArchiveError::InvalidArchive("truncated local file header".into()))?;
        let header: [u8; 30] = lh
            .try_into()
            .map_err(|_| ArchiveError::InvalidArchive("truncated local file header".into()))?;
        let info = parse_local_header_fields(st.local_offset, &header, st)?;
        let data_start = usize::try_from(info.data_start)
            .map_err(|_| ArchiveError::InvalidArchive("entry data offset out of range".into()))?;
        let csize = usize::try_from(info.compressed_size)
            .map_err(|_| ArchiveError::InvalidArchive("entry size out of range".into()))?;
        Ok((data_start, csize, st.method, info.flags))
    }
}

impl ArchiveReader for ZipReader {
    fn entries(&mut self) -> Result<Vec<ArchiveEntry>, ArchiveError> {
        // Symlink targets live in the entry body; resolve them now so
        // the unified model carries them.
        for i in 0..self.entries.len() {
            let needs_target = matches!(
                &self.entries[i].entry.kind,
                crate::archive_core::EntryKind::Symlink(t) if t.is_empty()
            );
            if needs_target {
                if let Ok(body) = self.read_entry(i) {
                    if let crate::archive_core::EntryKind::Symlink(ref mut empty) =
                        self.entries[i].entry.kind
                    {
                        *empty = String::from_utf8_lossy(&body).into_owned();
                    }
                }
            }
        }
        Ok(self.entries.iter().map(|s| s.entry.clone()).collect())
    }

    fn read_entry(&mut self, index: usize) -> Result<Vec<u8>, ArchiveError> {
        self.read_entry_inner(index)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_garbage() {
        assert!(ZipReader::from_bytes(b"not a zip at all").is_err());
    }

    fn sample_zip_bytes() -> (Vec<u8>, Vec<Vec<u8>>) {
        use crate::archive_core::{ArchiveWriter, NewEntry, WriteOptions};
        use crate::zip::{ZipMethod, ZipWriter};
        let opts = WriteOptions::deterministic();
        let hello = b"hello zip streaming\n".repeat(200);
        let big: Vec<u8> = (0..50_000u32).map(|i| ((i * 13) % 251) as u8).collect();
        let stored = vec![0x5Au8; 1024];
        let mut w = ZipWriter::new()
            .with_method(ZipMethod::Deflate)
            .with_entry_method("stored.bin", ZipMethod::Store);
        w.add_file(&NewEntry::file("hello.txt", &opts), &hello, &opts)
            .unwrap();
        w.add_file(&NewEntry::file("big.bin", &opts), &big, &opts)
            .unwrap();
        w.add_file(&NewEntry::file("stored.bin", &opts), &stored, &opts)
            .unwrap();
        let bytes = w.finish_bytes().unwrap();
        (bytes, vec![hello, big, stored])
    }

    #[test]
    fn stream_reader_matches_in_memory_reader() {
        let (bytes, expected) = sample_zip_bytes();
        let mut reference = ZipReader::from_bytes(&bytes).unwrap();
        let ref_entries = reference.entries().unwrap();
        let mut sr = ZipStreamReader::new(std::io::Cursor::new(&bytes)).unwrap();
        let s_entries = sr.entries();
        assert_eq!(s_entries.len(), ref_entries.len());
        for (i, exp) in expected.iter().enumerate() {
            assert_eq!(s_entries[i].name, ref_entries[i].name);
            assert_eq!(sr.read_entry(i).unwrap(), *exp, "read_entry {i}");
            let mut stream = sr.open_entry(i).unwrap();
            assert_eq!(stream.entry().name, ref_entries[i].name);
            let mut got = Vec::new();
            let mut buf = [0u8; 7];
            loop {
                let n = std::io::Read::read(&mut stream, &mut buf).unwrap();
                if n == 0 {
                    break;
                }
                got.extend_from_slice(&buf[..n]);
            }
            assert_eq!(&got, exp, "stream entry {i}");
            assert_eq!(reference.read_entry(i).unwrap(), *exp);
        }
    }

    #[test]
    fn stream_reader_seeks_to_entries_without_loading_archive() {
        let (bytes, expected) = sample_zip_bytes();
        let mut sr = ZipStreamReader::new(std::io::Cursor::new(&bytes)).unwrap();
        let n = sr.entries().len();
        let mut last_data = Vec::new();
        std::io::Read::read_to_end(&mut sr.open_entry(n - 1).unwrap(), &mut last_data).unwrap();
        assert_eq!(last_data, expected[n - 1]);
        let mut first_data = Vec::new();
        std::io::Read::read_to_end(&mut sr.open_entry(0).unwrap(), &mut first_data).unwrap();
        assert_eq!(first_data, expected[0]);
    }

    #[test]
    fn stream_entry_can_be_partially_read_and_dropped() {
        let (bytes, expected) = sample_zip_bytes();
        let mut sr = ZipStreamReader::new(std::io::Cursor::new(&bytes)).unwrap();
        {
            let mut stream = sr.open_entry(1).unwrap();
            let mut head = vec![0u8; 10];
            std::io::Read::read_exact(&mut stream, &mut head).unwrap();
            assert_eq!(&head[..], &expected[1][..10]);
        }
        let mut all = Vec::new();
        std::io::Read::read_to_end(&mut sr.open_entry(0).unwrap(), &mut all).unwrap();
        assert_eq!(all, expected[0]);
    }

    #[test]
    fn stream_entry_verifies_crc_at_end() {
        let (mut bytes, _) = sample_zip_bytes();
        let pos = bytes
            .windows(16)
            .position(|w| w == [0x5A; 16])
            .expect("stored payload present");
        bytes[pos] ^= 0xFF;
        let mut sr = ZipStreamReader::new(std::io::Cursor::new(&bytes)).unwrap();
        let mut data = Vec::new();
        let err = std::io::Read::read_to_end(&mut sr.open_entry(2).unwrap(), &mut data)
            .expect_err("corrupt stored entry must fail CRC verification");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(err.to_string().contains("stored"), "{err}");
    }

    #[test]
    fn reads_legacy_zstd_method_20() {
        use crate::archive_core::{ArchiveWriter, NewEntry, WriteOptions};
        use crate::zip::{ZipMethod, ZipWriter};
        let opts = WriteOptions::deterministic();
        let payload = b"legacy zstd method 20 payload\n".repeat(30);
        let mut w = ZipWriter::new().with_method(ZipMethod::Zstd);
        w.add_file(&NewEntry::file("legacy.txt", &opts), &payload, &opts)
            .unwrap();
        let mut bytes = w.finish_bytes().unwrap();
        let local = bytes
            .windows(4)
            .position(|x| x == LOCAL_SIG.to_le_bytes())
            .expect("local header");
        bytes[local + 8..local + 10].copy_from_slice(&METHOD_ZSTD_LEGACY.to_le_bytes());
        let central = bytes
            .windows(4)
            .position(|x| x == CENTRAL_SIG.to_le_bytes())
            .expect("central header");
        bytes[central + 10..central + 12].copy_from_slice(&METHOD_ZSTD_LEGACY.to_le_bytes());
        let mut reader = ZipReader::from_bytes(&bytes).unwrap();
        let entries = reader.entries().unwrap();
        assert_eq!(entries[0].method, Some(METHOD_ZSTD_LEGACY));
        assert_eq!(reader.read_entry(0).unwrap(), payload);
    }

    #[test]
    fn stream_reader_falls_back_for_non_streaming_methods() {
        use crate::archive_core::{ArchiveWriter, NewEntry, WriteOptions};
        use crate::zip::{ZipMethod, ZipWriter};
        let opts = WriteOptions::deterministic();
        let payload = b"zstd method payload\n".repeat(50);
        let mut w = ZipWriter::new().with_method(ZipMethod::Zstd);
        w.add_file(&NewEntry::file("z.txt", &opts), &payload, &opts)
            .unwrap();
        let bytes = w.finish_bytes().unwrap();
        let mut sr = ZipStreamReader::new(std::io::Cursor::new(&bytes)).unwrap();
        let mut data = Vec::new();
        std::io::Read::read_to_end(&mut sr.open_entry(0).unwrap(), &mut data).unwrap();
        assert_eq!(data, payload);
        assert_eq!(sr.read_entry(0).unwrap(), payload);
    }

    /// One-entry STORE ZIP64 archive whose local header carries the
    /// 0xFFFFFFFF placeholder sizes plus a ZIP64 extra field; the central
    /// directory carries the resolved sizes.
    fn zip64_placeholder_zip(payload: &[u8]) -> Vec<u8> {
        let name = b"zipped64.txt";
        let crc = crc32(payload);
        let size = payload.len() as u64;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&LOCAL_SIG.to_le_bytes());
        bytes.extend_from_slice(&45u16.to_le_bytes()); // version needed: ZIP64
        bytes.extend_from_slice(&0u16.to_le_bytes()); // flags
        bytes.extend_from_slice(&METHOD_STORE.to_le_bytes());
        bytes.extend_from_slice(&0u16.to_le_bytes()); // time
        bytes.extend_from_slice(&0u16.to_le_bytes()); // date
        bytes.extend_from_slice(&crc.to_le_bytes());
        bytes.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes()); // csize placeholder
        bytes.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes()); // usize placeholder
        bytes.extend_from_slice(&(name.len() as u16).to_le_bytes());
        bytes.extend_from_slice(&20u16.to_le_bytes()); // ZIP64 extra: 4 + 16
        bytes.extend_from_slice(name);
        bytes.extend_from_slice(&ZIP64_EXTRA_TAG.to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        bytes.extend_from_slice(&size.to_le_bytes()); // uncompressed
        bytes.extend_from_slice(&size.to_le_bytes()); // compressed
        bytes.extend_from_slice(payload);
        let cd_offset = bytes.len() as u64;
        bytes.extend_from_slice(&CENTRAL_SIG.to_le_bytes());
        bytes.extend_from_slice(&45u16.to_le_bytes()); // version made by
        bytes.extend_from_slice(&45u16.to_le_bytes()); // version needed
        bytes.extend_from_slice(&0u16.to_le_bytes()); // flags
        bytes.extend_from_slice(&METHOD_STORE.to_le_bytes());
        bytes.extend_from_slice(&0u16.to_le_bytes()); // time
        bytes.extend_from_slice(&0u16.to_le_bytes()); // date
        bytes.extend_from_slice(&crc.to_le_bytes());
        bytes.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes()); // csize placeholder
        bytes.extend_from_slice(&0xFFFF_FFFFu32.to_le_bytes()); // usize placeholder
        bytes.extend_from_slice(&(name.len() as u16).to_le_bytes());
        bytes.extend_from_slice(&20u16.to_le_bytes()); // ZIP64 extra: 4 + 16
        bytes.extend_from_slice(&0u16.to_le_bytes()); // comment len
        bytes.extend_from_slice(&0u16.to_le_bytes()); // disk start
        bytes.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        bytes.extend_from_slice(&0u32.to_le_bytes()); // external attrs
        bytes.extend_from_slice(&0u32.to_le_bytes()); // local header offset
        bytes.extend_from_slice(name);
        bytes.extend_from_slice(&ZIP64_EXTRA_TAG.to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        bytes.extend_from_slice(&size.to_le_bytes());
        bytes.extend_from_slice(&size.to_le_bytes());
        let cd_size = bytes.len() as u64 - cd_offset;
        bytes.extend_from_slice(&EOCD_SIG.to_le_bytes());
        bytes.extend_from_slice(&0u16.to_le_bytes()); // disk
        bytes.extend_from_slice(&0u16.to_le_bytes()); // CD disk
        bytes.extend_from_slice(&1u16.to_le_bytes()); // entries on disk
        bytes.extend_from_slice(&1u16.to_le_bytes()); // total entries
        bytes.extend_from_slice(&(cd_size as u32).to_le_bytes());
        bytes.extend_from_slice(&(cd_offset as u32).to_le_bytes());
        bytes.extend_from_slice(&0u16.to_le_bytes()); // comment len
        bytes
    }

    /// Regression: a ZIP64 entry's local header carries 0xFFFFFFFF size
    /// placeholders; both readers must resolve the payload length from the
    /// central directory instead of reading 4 GiB (issue #913).
    #[test]
    fn reads_zip64_entry_with_placeholder_local_sizes() {
        let payload = b"zip64 placeholder payload\n".repeat(4);
        let bytes = zip64_placeholder_zip(&payload);

        let mut r = ZipReader::from_bytes(&bytes).unwrap();
        let entries = r.entries().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "zipped64.txt");
        assert_eq!(entries[0].size, Some(payload.len() as u64));
        assert_eq!(r.read_entry(0).unwrap(), payload);

        let mut sr = ZipStreamReader::new(std::io::Cursor::new(&bytes)).unwrap();
        assert_eq!(sr.entries().len(), 1);
        assert_eq!(sr.read_entry(0).unwrap(), payload);
        let mut streamed = Vec::new();
        std::io::Read::read_to_end(&mut sr.open_entry(0).unwrap(), &mut streamed).unwrap();
        assert_eq!(streamed, payload);
    }
}

impl crate::archive_core::ParallelReader for ZipReader {
    /// Zip decode needs no mutable state: the central directory is
    /// fully parsed at open; each entry decodes from the immutable
    /// archive buffer.
    fn read_entry_shared(&self, index: usize) -> Result<Vec<u8>, ArchiveError> {
        self.read_entry_inner(index)
    }
}

impl ZipReader {
    /// The single decode path (SSOT): `ArchiveReader::read_entry`
    /// and `ParallelReader::read_entry_shared` both delegate here.
    fn read_entry_inner(&self, index: usize) -> Result<Vec<u8>, ArchiveError> {
        let (data_start, csize, _method, flags) = self.raw_entry(index)?;
        let end = data_start
            .checked_add(csize)
            .ok_or_else(|| ArchiveError::InvalidArchive("entry size overflow".into()))?;
        let raw = self
            .data
            .get(data_start..end)
            .ok_or_else(|| ArchiveError::InvalidArchive("truncated entry data".into()))?;
        let st = &self.entries[index];
        st.decode_payload(raw, flags, self.password.as_deref())
    }
}

impl StoredEntry {
    #[allow(clippy::too_many_lines)]
    fn decode_payload(
        &self,
        raw: &[u8],
        flags: u16,
        password: Option<&str>,
    ) -> Result<Vec<u8>, ArchiveError> {
        let method = self.method;
        if method == crate::zip::zee::METHOD_ZEE {
            return Err(self.zee_unsupported_error());
        }
        let (method, buffer): (u16, Vec<u8>) = if method == crate::zip::aes::METHOD_AES {
            let Some(info) = self.aes else {
                if self.has_aes_extra {
                    let detail = self
                        .aes_error
                        .as_deref()
                        .map(|e| format!(": {e}"))
                        .unwrap_or_default();
                    return Err(ArchiveError::InvalidArchive(format!(
                        "entry '{}': ZIP method 99 has a malformed WinZip AES 0x9901 extra field{detail}",
                        self.entry.name
                    )));
                }
                // APPNOTE APPENDIX E.7: Apple IPA packaging files reuse
                // method 99 for LZFSE without the AES 0x9901 extra field.
                // Do not attempt AES decryption (or generic "missing
                // extra") — name the LZFSE codec boundary explicitly.
                let lzfse_magic = raw.starts_with(b"bvx2")
                    || raw.starts_with(b"bvx1")
                    || raw.starts_with(b"bvx-");
                return Err(ArchiveError::UnsupportedFeature {
                    reason: format!(
                        "entry '{}': ZIP method 99 without the WinZip AES 0x9901 extra field{}: \
                         APPNOTE APPENDIX E.7 notes Apple IPA files use method 99 for LZFSE; \
                         LZFSE decoding is not available at this boundary (LZFSE codec is tracked \
                         separately in #1033). WinZip AES method 99 entries with 0x9901 remain supported",
                        self.entry.name,
                        if lzfse_magic {
                            " (LZFSE block magic bvx2/bvx1/bvx- detected)"
                        } else {
                            ""
                        }
                    ),
                });
            };
            let password = password.ok_or_else(|| {
                ArchiveError::Security(format!(
                    "entry '{}' is WinZip-AES encrypted; supply a password",
                    self.entry.name
                ))
            })?;
            let plain = crate::zip::aes::decrypt(
                password.as_bytes(),
                raw,
                info.strength,
                &self.entry.name,
            )?;
            (info.real_method, plain)
        } else if flags & 0x0001 != 0 {
            // Legacy PKWARE ZipCrypto (flag bit 0): 12-byte header +
            // the real method's payload, key-verified by the CRC's top
            // byte (or the mtime's when a data descriptor is in use).
            let password = password.ok_or_else(|| {
                ArchiveError::Security(format!(
                    "entry '{}' is ZipCrypto encrypted; supply a password",
                    self.entry.name
                ))
            })?;
            let dos_mtime = u32::from(self.entry.dos_time.unwrap_or(0))
                | (u32::from(self.entry.dos_date.unwrap_or(0)) << 16);
            let plain = crate::zip::zipcrypto::decrypt(
                password.as_bytes(),
                raw,
                self.crc32,
                dos_mtime,
                flags,
                &self.entry.name,
            )?;
            (method, plain)
        } else {
            (method, raw.to_vec())
        };
        let raw: &[u8] = &buffer;

        let out = match method {
            METHOD_STORE => raw.to_vec(),
            METHOD_DEFLATE => {
                // The declared size only sizes the first allocation.
                // inflate detects truncation at the bit level and caps
                // expansion at 1032× the input (unreachable by valid
                // streams), so corrupt data fails fast instead of
                // retrying with ever-larger buffers.
                let declared = usize::try_from(self.entry.size.unwrap_or(0)).unwrap_or(0);
                let hint = if declared > 0 {
                    declared
                } else {
                    (raw.len() * 6).max(64)
                };
                crate::libdeflate::inflate::inflate(raw, hint)
                    .map_err(|e| ArchiveError::InvalidArchive(format!("inflate: {e}")))?
            }
            METHOD_DEFLATE64 => {
                let declared = u32::try_from(self.entry.size.unwrap_or(0)).unwrap_or(u32::MAX);
                crate::deflate64::Deflate64Codec
                    .decompress(raw, declared)
                    .map_err(|e| ArchiveError::InvalidArchive(format!("deflate64: {e}")))?
            }
            METHOD_LZMA => {
                if raw.len() < 4 {
                    return Err(ArchiveError::InvalidArchive(
                        "zip lzma: truncated version/properties header".into(),
                    ));
                }
                let props_len = usize::from(u16::from_le_bytes([raw[2], raw[3]]));
                let body_start = 4 + props_len;
                if props_len < 5 || body_start > raw.len() {
                    return Err(ArchiveError::InvalidArchive(
                        "zip lzma: invalid properties length".into(),
                    ));
                }
                let props = &raw[4..body_start];
                let prop = u32::from(props[0]);
                let lc = prop % 9;
                let lp = (prop / 9) % 5;
                let pb = (prop / 9) / 5;
                if lc > 8 || lp > 4 || pb > 4 || lc + lp > 8 {
                    return Err(ArchiveError::InvalidArchive(format!(
                        "zip lzma: invalid LZMA properties lc={lc} lp={lp} pb={pb}"
                    )));
                }
                let dict_size = u32::from_le_bytes([props[1], props[2], props[3], props[4]]);
                let declared = self.entry.size.unwrap_or(0);
                let mut decoder = crate::lzma::Lzma1Decoder::new(lc, lp, pb, dict_size.max(1));
                decoder
                    .decode(&raw[body_start..], Some(declared), true)
                    .map_err(|e| ArchiveError::InvalidArchive(format!("zip lzma: {e}")))?
            }
            METHOD_BZIP2 => crate::bzip2::decompress_framed(raw)
                .map_err(|e| ArchiveError::InvalidArchive(format!("bzip2: {e}")))?,
            METHOD_ZSTD | METHOD_ZSTD_LEGACY => crate::zstd::decompress(raw, u32::MAX)
                .map_err(|e| ArchiveError::InvalidArchive(format!("zstd: {e}")))?,
            METHOD_XZ => crate::lzma::xz_decompress(raw)
                .map_err(|e| ArchiveError::InvalidArchive(format!("xz: {e}")))?,
            METHOD_PPMD => decode_zip_ppmd(raw, self.entry.size.unwrap_or(0))?,
            other => {
                return Err(ArchiveError::UnsupportedFeature {
                    reason: format!("compression method {other} not supported"),
                });
            }
        };

        let ae2 = self.aes.is_some_and(|a| a.version == 2);
        if !ae2 && self.crc32 != 0 && crc32(&out) != self.crc32 {
            return Err(ArchiveError::Checksum(format!(
                "entry '{}': stored {:08X}, computed {:08X}",
                self.entry.name,
                self.crc32,
                crc32(&out)
            )));
        }
        Ok(out)
    }

    /// The explicit method 91 / 0x9101 ZEE boundary error: malformed
    /// 0x9101 extras are structural errors, a parsed (or absent) ZEE
    /// container is an external-encryption unsupported feature.
    fn zee_unsupported_error(&self) -> ArchiveError {
        if let Some(err) = &self.zee_error {
            return ArchiveError::InvalidArchive(format!(
                "entry '{}': malformed ZEE 0x9101 extra field: {err}",
                self.entry.name
            ));
        }
        ArchiveError::UnsupportedFeature {
            reason: format!(
                "entry '{}': {}",
                self.entry.name,
                crate::zip::zee::unsupported_reason(self.zee.as_ref(), self.zee_extra_present)
            ),
        }
    }
}

/// Decode a ZIP method 98 payload: 2-byte parameter word + Ppmd8 stream.
fn decode_zip_ppmd(raw: &[u8], declared_size: u64) -> Result<Vec<u8>, ArchiveError> {
    use crate::ppmd::ppmd8_zip::{decompress, RestoreMethod};

    if raw.len() < 2 {
        return Err(ArchiveError::InvalidArchive(
            "zip ppmd: truncated 2-byte parameter word".into(),
        ));
    }
    let params = u16::from_le_bytes([raw[0], raw[1]]);
    let order = u32::from(params & 0x000F) + 1;
    let mem_mb = u32::from((params >> 4) & 0x00FF) + 1;
    let restore_bits = (params >> 12) as u8;
    if !(2..=16).contains(&order) {
        return Err(ArchiveError::InvalidArchive(format!(
            "zip ppmd: invalid model order {order} (expected 2..=16)"
        )));
    }
    if restore_bits > 2 {
        return Err(ArchiveError::InvalidArchive(format!(
            "zip ppmd: invalid model restoration method {restore_bits}"
        )));
    }
    if restore_bits == 2 {
        return Err(ArchiveError::UnsupportedFeature {
            reason: "ZIP method 98 PPMd model restoration method 2 (freeze context tree) is not supported".into(),
        });
    }
    let out_len = usize::try_from(declared_size).map_err(|_| {
        ArchiveError::InvalidArchive("zip ppmd: uncompressed size out of range".into())
    })?;
    decompress(
        &raw[2..],
        order,
        mem_mb << 20,
        RestoreMethod::from(restore_bits),
        out_len,
    )
    .map_err(|e| ArchiveError::InvalidArchive(format!("zip ppmd: {e}")))
}

fn zip_stream_io(context: &'static str, source: io::Error) -> ArchiveError {
    ArchiveError::Io {
        context,
        path: String::new(),
        source,
    }
}

fn zip_entry_read_error(source: io::Error, context: &'static str) -> ArchiveError {
    if source.kind() == io::ErrorKind::UnexpectedEof {
        ArchiveError::InvalidArchive("truncated entry data".into())
    } else {
        zip_stream_io(context, source)
    }
}

/// Seek-based streaming ZIP reader: parses the central directory from a
/// [`Read`] + [`Seek`] source without loading the archive payload, and
/// opens entries as incremental [`Read`] streams (bounded memory for
/// STORE/DEFLATE entries; other methods and encrypted entries decode
/// through [`read_entry`](Self::read_entry)).
pub struct ZipStreamReader<R: Read + Seek> {
    reader: R,
    entries: Vec<StoredEntry>,
    password: Option<String>,
}

impl<R: Read + Seek> ZipStreamReader<R> {
    /// Parse the central directory from `reader`.
    ///
    /// # Errors
    ///
    /// [`ArchiveError::InvalidArchive`] on a missing or malformed central
    /// directory, or IO errors from the source.
    #[allow(clippy::too_many_lines)]
    pub fn new(mut reader: R) -> Result<Self, ArchiveError> {
        let len = reader
            .seek(SeekFrom::End(0))
            .map_err(|e| zip_stream_io("zip seek", e))?;
        let window_len = len.min(22 + u64::from(u16::MAX));
        let window_start = len - window_len;
        reader
            .seek(SeekFrom::Start(window_start))
            .map_err(|e| zip_stream_io("zip seek", e))?;
        let window_len_usize = usize::try_from(window_len)
            .map_err(|_| ArchiveError::InvalidArchive("archive too large".into()))?;
        let mut window = vec![0u8; window_len_usize];
        reader
            .read_exact(&mut window)
            .map_err(|e| zip_stream_io("zip read", e))?;
        let rel = find_eocd(&window).ok_or_else(|| {
            ArchiveError::InvalidArchive("end of central directory not found".into())
        })?;
        let eocd_abs = window_start + rel as u64;
        let eocd = &window[rel..rel + 22];
        let n_entries = u64::from(u16::from_le_bytes([eocd[10], eocd[11]]));
        let cd_size = u64::from(u32::from_le_bytes(eocd[12..16].try_into().expect("4")));
        let cd_offset = u64::from(u32::from_le_bytes(eocd[16..20].try_into().expect("4")));
        let mut n_total = n_entries;
        let mut cd_start = cd_offset;
        let mut cd_len = cd_size;
        if eocd_abs >= 20 {
            reader
                .seek(SeekFrom::Start(eocd_abs - 20))
                .map_err(|e| zip_stream_io("zip seek", e))?;
            let mut loc = [0u8; 20];
            reader
                .read_exact(&mut loc)
                .map_err(|e| zip_stream_io("zip read", e))?;
            if u32::from_le_bytes(loc[0..4].try_into().expect("4")) == ZIP64_LOCATOR_SIG {
                let z64_off = u64::from_le_bytes(loc[8..16].try_into().expect("8"));
                reader
                    .seek(SeekFrom::Start(z64_off))
                    .map_err(|e| zip_stream_io("zip seek", e))?;
                let mut z = [0u8; 56];
                reader
                    .read_exact(&mut z)
                    .map_err(|e| zip_stream_io("zip read", e))?;
                if u32::from_le_bytes(z[0..4].try_into().expect("4")) == ZIP64_EOCD_SIG {
                    n_total = u64::from_le_bytes(z[32..40].try_into().expect("8"));
                    cd_len = u64::from_le_bytes(z[40..48].try_into().expect("8"));
                    cd_start = u64::from_le_bytes(z[48..56].try_into().expect("8"));
                }
            }
        }
        let cd_end = cd_start.checked_add(cd_len).ok_or_else(|| {
            ArchiveError::InvalidArchive("central directory offset overflow".into())
        })?;
        if cd_end > len {
            return Err(ArchiveError::InvalidArchive(
                "central directory runs past end of archive".into(),
            ));
        }
        let cd_len_usize = usize::try_from(cd_len)
            .map_err(|_| ArchiveError::InvalidArchive("central directory too large".into()))?;
        let mut cd = vec![0u8; cd_len_usize];
        reader
            .seek(SeekFrom::Start(cd_start))
            .map_err(|e| zip_stream_io("zip seek", e))?;
        reader
            .read_exact(&mut cd)
            .map_err(|e| zip_stream_io("zip read", e))?;
        let entries = parse_central_directory(&cd, n_total)?;
        Ok(Self {
            reader,
            entries,
            password: None,
        })
    }

    /// Open a ZIP file from disk for streaming reads.
    ///
    /// # Errors
    ///
    /// IO or archive structure errors.
    pub fn open(path: &Path) -> Result<ZipStreamReader<File>, ArchiveError> {
        let file = File::open(path).map_err(|e| ArchiveError::io("open", path, e))?;
        ZipStreamReader::<File>::new(file)
    }

    /// Entry metadata from the central directory.
    #[must_use]
    pub fn entries(&self) -> Vec<ArchiveEntry> {
        self.entries.iter().map(|s| s.entry.clone()).collect()
    }

    /// Supply a password for encrypted entries (used by
    /// [`read_entry`](Self::read_entry)).
    pub fn set_password(&mut self, password: &str) {
        self.password = Some(password.to_string());
    }

    fn read_local_info(&mut self, index: usize) -> Result<LocalEntryInfo, ArchiveError> {
        let st = self
            .entries
            .get(index)
            .ok_or_else(|| ArchiveError::InvalidArchive(format!("no entry {index}")))?;
        let local_offset = st.local_offset;
        self.reader
            .seek(SeekFrom::Start(local_offset))
            .map_err(|e| zip_stream_io("zip seek", e))?;
        let mut header = [0u8; 30];
        self.reader
            .read_exact(&mut header)
            .map_err(|e| zip_entry_read_error(e, "zip entry read"))?;
        let info = parse_local_header_fields(local_offset, &header, st)?;
        self.reader
            .seek(SeekFrom::Start(info.data_start))
            .map_err(|e| zip_stream_io("zip seek", e))?;
        Ok(info)
    }

    /// Read one whole entry into memory (all supported methods and
    /// encryption).
    ///
    /// # Errors
    ///
    /// Archive structure, IO, decryption, or checksum errors.
    pub fn read_entry(&mut self, index: usize) -> Result<Vec<u8>, ArchiveError> {
        let info = self.read_local_info(index)?;
        let len = usize::try_from(info.compressed_size)
            .map_err(|_| ArchiveError::InvalidArchive("entry size out of range".into()))?;
        let mut raw = vec![0u8; len];
        self.reader
            .read_exact(&mut raw)
            .map_err(|e| zip_entry_read_error(e, "zip entry read"))?;
        let st = &self.entries[index];
        st.decode_payload(&raw, info.flags, self.password.as_deref())
    }

    /// Open entry `index` as an incremental [`Read`] stream. STORE and
    /// DEFLATE entries are decoded on the fly with bounded memory; other
    /// methods and encrypted entries are decoded with
    /// [`read_entry`](Self::read_entry) and served from memory. CRC-32 is
    /// verified when the stream reaches its end.
    ///
    /// # Errors
    ///
    /// Archive structure or IO errors positioning the source.
    pub fn open_entry(&mut self, index: usize) -> Result<ZipEntryStream<'_, R>, ArchiveError> {
        let entry = self
            .entries
            .get(index)
            .map(|s| s.entry.clone())
            .ok_or_else(|| ArchiveError::InvalidArchive(format!("no entry {index}")))?;
        let st = &self.entries[index];
        let method = st.method;
        let crc_expected = st.crc32;
        let info = self.read_local_info(index)?;
        let streamable =
            info.flags & 0x0001 == 0 && (method == METHOD_STORE || method == METHOD_DEFLATE);
        if !streamable {
            let data = self.read_entry(index)?;
            return Ok(ZipEntryStream::buffered(entry, data));
        }
        let inner = if method == METHOD_STORE {
            ZipEntryStreamInner::Store {
                source: &mut self.reader,
                remaining: info.compressed_size,
            }
        } else {
            ZipEntryStreamInner::Deflate {
                source: &mut self.reader,
                compressed_remaining: info.compressed_size,
                decoder: Some(RawDeflateStreamingDecoder::new()),
                out: Vec::new(),
                out_pos: 0,
                in_buf: vec![0u8; 16 * 1024],
            }
        };
        Ok(ZipEntryStream {
            entry,
            crc_expected,
            crc_raw: 0xFFFF_FFFF,
            done: false,
            inner,
        })
    }
}

/// Incremental reader for one ZIP entry returned by
/// [`ZipStreamReader::open_entry`].
pub struct ZipEntryStream<'a, R: Read> {
    entry: ArchiveEntry,
    crc_expected: u32,
    crc_raw: u32,
    done: bool,
    inner: ZipEntryStreamInner<'a, R>,
}

#[allow(clippy::large_enum_variant)]
enum ZipEntryStreamInner<'a, R: Read> {
    Store {
        source: &'a mut R,
        remaining: u64,
    },
    Deflate {
        source: &'a mut R,
        compressed_remaining: u64,
        decoder: Option<RawDeflateStreamingDecoder>,
        out: Vec<u8>,
        out_pos: usize,
        in_buf: Vec<u8>,
    },
    Buffered {
        data: Vec<u8>,
        pos: usize,
    },
}

impl<R: Read> ZipEntryStream<'_, R> {
    fn buffered(entry: ArchiveEntry, data: Vec<u8>) -> Self {
        Self {
            entry,
            crc_expected: 0,
            crc_raw: 0xFFFF_FFFF,
            done: false,
            inner: ZipEntryStreamInner::Buffered { data, pos: 0 },
        }
    }

    /// Metadata of the entry being streamed.
    #[must_use]
    pub fn entry(&self) -> &ArchiveEntry {
        &self.entry
    }
}

fn verify_entry_crc(expected: u32, raw: u32, name: &str) -> io::Result<()> {
    if expected == 0 {
        return Ok(());
    }
    let computed = !raw;
    if computed != expected {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("entry '{name}': stored {expected:08X}, computed {computed:08X}"),
        ));
    }
    Ok(())
}

impl<R: Read> Read for ZipEntryStream<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() || self.done {
            return Ok(0);
        }
        loop {
            match &mut self.inner {
                ZipEntryStreamInner::Buffered { data, pos } => {
                    if *pos >= data.len() {
                        self.done = true;
                        return Ok(0);
                    }
                    let n = (data.len() - *pos).min(buf.len());
                    buf[..n].copy_from_slice(&data[*pos..*pos + n]);
                    *pos += n;
                    if *pos >= data.len() {
                        self.done = true;
                    }
                    return Ok(n);
                }
                ZipEntryStreamInner::Store { source, remaining } => {
                    if *remaining == 0 {
                        verify_entry_crc(self.crc_expected, self.crc_raw, &self.entry.name)?;
                        self.done = true;
                        return Ok(0);
                    }
                    let want = usize::try_from(*remaining)
                        .unwrap_or(usize::MAX)
                        .min(buf.len());
                    let n = source.read(&mut buf[..want])?;
                    if n == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            format!("truncated ZIP entry '{}'", self.entry.name),
                        ));
                    }
                    *remaining -= n as u64;
                    self.crc_raw = crate::checksum::crc32_update_raw(self.crc_raw, &buf[..n]);
                    return Ok(n);
                }
                ZipEntryStreamInner::Deflate {
                    source,
                    compressed_remaining,
                    decoder,
                    out,
                    out_pos,
                    in_buf,
                } => {
                    if *out_pos < out.len() {
                        let n = (out.len() - *out_pos).min(buf.len());
                        buf[..n].copy_from_slice(&out[*out_pos..*out_pos + n]);
                        *out_pos += n;
                        if *out_pos == out.len() {
                            out.clear();
                            *out_pos = 0;
                        }
                        return Ok(n);
                    }
                    if *compressed_remaining == 0 {
                        let dec = decoder.take().ok_or_else(|| {
                            io::Error::new(
                                io::ErrorKind::InvalidData,
                                "ZIP deflate decoder missing",
                            )
                        })?;
                        dec.finish().map_err(|e| {
                            io::Error::new(io::ErrorKind::InvalidData, e.to_string())
                        })?;
                        verify_entry_crc(self.crc_expected, self.crc_raw, &self.entry.name)?;
                        self.done = true;
                        return Ok(0);
                    }
                    let want = usize::try_from(*compressed_remaining)
                        .unwrap_or(usize::MAX)
                        .min(in_buf.len());
                    let n = source.read(&mut in_buf[..want])?;
                    if n == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            format!("truncated ZIP entry '{}'", self.entry.name),
                        ));
                    }
                    *compressed_remaining -= n as u64;
                    let decoder = decoder.as_mut().ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidData, "ZIP deflate decoder missing")
                    })?;
                    let plain = decoder
                        .write(&in_buf[..n])
                        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
                    if !plain.is_empty() {
                        self.crc_raw = crate::checksum::crc32_update_raw(self.crc_raw, &plain);
                    }
                    *out = plain;
                    *out_pos = 0;
                }
            }
        }
    }
}
