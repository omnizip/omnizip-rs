//! ZIP reader — locate EOCD (with ZIP64), parse the central
//! directory, extract per-entry data with CRC verification.
#![forbid(unsafe_code)]

use crate::archive_core::crc32;
use crate::archive_core::security::{ExtractionBudget, PathCollisionTracker, SecurityPolicy};
use crate::archive_core::{ArchiveEntry, ArchiveError, ArchiveReader};
use crate::bzip2::Bz2Reader;
use crate::codecs::streaming::DecoderReader;
use crate::codecs::Codec;
use crate::codecs::StreamingDecoder;
use crate::libdeflate::streaming::RawDeflateStreamingDecoder;
use crate::lzfse::streaming::LzfseStreamingDecoder;
use crate::zip::{
    CENTRAL_SIG, EOCD_SIG, LOCAL_SIG, METHOD_BZIP2, METHOD_DEFLATE, METHOD_DEFLATE64, METHOD_LZMA,
    METHOD_PPMD, METHOD_STORE, METHOD_XZ, METHOD_ZSTD, METHOD_ZSTD_LEGACY, UNIX_EXTRA_FIELD_TAG,
    ZIP64_EOCD_SIG, ZIP64_EXTRA_TAG, ZIP64_LOCATOR_SIG,
};
use crate::zstd::streaming::ZstdBlockStreamingDecoder;
use std::fmt;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

/// Maximum size of one central-directory record: 46-byte fixed header +
/// name + extra + comment (each a `u16` length field), used to reject
/// implausible directory offsets/sizes before allocating.
const MAX_CENTRAL_RECORD_SIZE: u64 = 46 + 3 * 65_535;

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
    // Each central record has a 46-byte fixed header, so a count
    // larger than the directory can hold is malformed (and would
    // otherwise size the entries Vec from an untrusted header).
    let max_records = (cd.len() / 46) as u64;
    if n_entries > max_records {
        return Err(ArchiveError::InvalidArchive(format!(
            "central directory claims {n_entries} entries but {max_records} records fit in {} bytes",
            cd.len()
        )));
    }
    let mut entries = Vec::with_capacity(n_entries as usize);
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

/// Apply the bounded-read policy to a parsed entry list: entry-count
/// cap, entry-name sanitization (no traversal / absolute paths),
/// duplicate and case-collision rejection, declared per-entry and total
/// uncompressed size caps, and the compression-ratio guard. Returns the
/// cumulative [`ExtractionBudget`] armed with the archive's declared
/// compressed size so read-time budget checks share one accounting
/// model with extraction.
fn validate_entries(
    entries: &[StoredEntry],
    policy: &SecurityPolicy,
) -> Result<ExtractionBudget, ArchiveError> {
    policy.check_entry_count(entries.len() as u64)?;
    let mut tracker = PathCollisionTracker::new();
    let mut total_declared: u64 = 0;
    let mut total_compressed: u64 = 0;
    for st in entries {
        let entry = &st.entry;
        let safe = policy.sanitize_entry(&entry.name)?;
        if let Some(path) = safe.as_deref() {
            tracker.register(policy, path)?;
        }
        let declared = entry.size.unwrap_or(0);
        total_declared = total_declared.saturating_add(declared);
        total_compressed = total_compressed.saturating_add(st.compressed_size);
        policy.check_decompression_budget(declared, entry)?;
    }
    if let Some(cap) = policy.max_total_size {
        if total_declared > cap {
            return Err(ArchiveError::Security(format!(
                "archive declares {total_declared} uncompressed bytes, over the {cap}-byte total limit"
            )));
        }
    }
    policy.check_ratio(total_declared, total_compressed)?;
    let budget = ExtractionBudget::new();
    budget.set_input_bytes(total_compressed);
    Ok(budget)
}

/// Reads a ZIP archive held in memory.
pub struct ZipReader {
    data: Vec<u8>,
    entries: Vec<StoredEntry>,
    password: Option<String>,
    /// Bounded-read policy; `None` keeps the permissive legacy behavior
    /// of `from_bytes` / `open`.
    policy: Option<SecurityPolicy>,
    /// Cumulative decompressed-byte accounting for reads under `policy`.
    budget: ExtractionBudget,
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
        // Bound the record count before parsing: every record is at
        // least 46 bytes, and the directory cannot extend past the
        // archive.
        let cd_start = usize::try_from(cd_start).map_err(|_| {
            ArchiveError::InvalidArchive("central directory offset out of range".into())
        })?;
        let cd = data.get(cd_start..).ok_or_else(|| {
            ArchiveError::InvalidArchive("central directory offset past end of archive".into())
        })?;
        if n64 > (cd.len() / 46) as u64 {
            return Err(ArchiveError::InvalidArchive(format!(
                "central directory claims {n64} entries but only {} records fit in the archive",
                cd.len() / 46
            )));
        }
        let entries = parse_central_directory(cd, n64)?;

        Ok(Self {
            data: data.to_vec(),
            entries,
            password: None,
            policy: None,
            budget: ExtractionBudget::new(),
        })
    }

    /// Parse a ZIP from raw bytes and apply a bounded-read
    /// [`SecurityPolicy`].
    ///
    /// This is the bounded-reading entry point for untrusted packages
    /// (IDML / EPUB / arbitrary ZIP): the policy's entry-count cap,
    /// name sanitization (traversal / absolute paths), duplicate and
    /// case-collision rules, and declared per-entry / total size and
    /// ratio caps are enforced at parse time, and every subsequent
    /// [`read_entry`](ArchiveReader::read_entry) is capped by the
    /// policy's remaining budget. Actual decompressed output is bounded
    /// inside the decoders, so a stream whose header lies about its
    /// size still cannot allocate past the cap.
    ///
    /// The policy defaults (`SecurityPolicy::default()`) are:
    /// 100,000 entries, 2 GiB per entry, 4 GiB total, 1000:1 ratio with
    /// a 1 MiB grace floor, and traversal / absolute paths / duplicate
    /// paths / case collisions rejected.
    ///
    /// # Errors
    ///
    /// Parse errors, or [`ArchiveError::Security`] when the archive
    /// violates `policy`.
    pub fn from_bytes_with_policy(
        data: &[u8],
        policy: &SecurityPolicy,
    ) -> Result<Self, ArchiveError> {
        let mut reader = Self::from_bytes(data)?;
        reader.set_policy(policy)?;
        Ok(reader)
    }

    /// Apply (or replace) the bounded-read policy on an already parsed
    /// reader. Re-validates the entry list and resets the cumulative
    /// read budget.
    ///
    /// # Errors
    ///
    /// [`ArchiveError::Security`] when the parsed entries violate
    /// `policy`.
    pub fn set_policy(&mut self, policy: &SecurityPolicy) -> Result<(), ArchiveError> {
        let budget = validate_entries(&self.entries, policy)?;
        self.policy = Some(policy.clone());
        self.budget = budget;
        Ok(())
    }

    /// Open a ZIP file from disk and apply a bounded-read policy. See
    /// [`Self::from_bytes_with_policy`].
    ///
    /// # Errors
    ///
    /// IO, parse, or [`ArchiveError::Security`] errors.
    pub fn open_with_policy(path: &Path, policy: &SecurityPolicy) -> Result<Self, ArchiveError> {
        let data = std::fs::read(path).map_err(|e| ArchiveError::io("read", path, e))?;
        Self::from_bytes_with_policy(&data, policy)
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
        // the unified model carries them. Metadata listing must not
        // consume the read budget, so decode bounded by the per-entry
        // cap only (never charging the cumulative budget). Without a
        // policy, bound the metadata decode by the symlink-target cap
        // so a hostile entry body cannot expand unbounded during
        // listing.
        for i in 0..self.entries.len() {
            let needs_target = matches!(
                &self.entries[i].entry.kind,
                crate::archive_core::EntryKind::Symlink(t) if t.is_empty()
            );
            if needs_target {
                let limit = self.decode_limit(false).or(Some(MAX_SYMLINK_TARGET_DECODE));
                if let Ok(body) = self.read_entry_with_limit(i, limit) {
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

    fn read_entry_bounded(
        &mut self,
        index: usize,
        policy: &crate::archive_core::security::SecurityPolicy,
        budget: &crate::archive_core::security::ExtractionBudget,
    ) -> Result<Vec<u8>, ArchiveError> {
        self.read_entry_bounded_inner(index, policy, budget)
    }
}

/// Per-entry cap on the symlink-target body decoded during metadata
/// listing when no reader policy is configured.
const MAX_SYMLINK_TARGET_DECODE: usize = 64 * 1024;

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

    fn read_entry_shared_bounded(
        &self,
        index: usize,
        policy: &crate::archive_core::security::SecurityPolicy,
        budget: &crate::archive_core::security::ExtractionBudget,
    ) -> Result<Vec<u8>, ArchiveError> {
        self.read_entry_bounded_inner(index, policy, budget)
    }
}

impl ZipReader {
    /// Decode one entry with an explicit output cap (used by
    /// [`ArchiveReader::read_entry_bounded`] when no internal policy is
    /// configured): declared size and compressed payload are validated
    /// before allocation and the cap is passed into the decoder.
    fn read_entry_with_limit(
        &self,
        index: usize,
        max_output: Option<usize>,
    ) -> Result<Vec<u8>, ArchiveError> {
        let (data_start, csize, _method, flags) = self.raw_entry(index)?;
        let end = data_start
            .checked_add(csize)
            .ok_or_else(|| ArchiveError::InvalidArchive("entry size overflow".into()))?;
        let raw = self
            .data
            .get(data_start..end)
            .ok_or_else(|| ArchiveError::InvalidArchive("truncated entry data".into()))?;
        let st = &self.entries[index];
        st.decode_payload(raw, flags, self.password.as_deref(), max_output)
    }

    fn read_entry_bounded_inner(
        &self,
        index: usize,
        policy: &crate::archive_core::security::SecurityPolicy,
        budget: &crate::archive_core::security::ExtractionBudget,
    ) -> Result<Vec<u8>, ArchiveError> {
        let outer_limit = budget.remaining_stream_limit(policy);
        if self.policy.is_some() {
            // The reader's own bounded-read policy already passed the
            // cap into the decoders; enforce the caller's remaining
            // budget on the result as well.
            let data = self.read_entry_inner(index)?;
            crate::archive_core::ensure_within_limit(
                &format!("entry {index}"),
                data.len() as u64,
                outer_limit,
            )?;
            return Ok(data);
        }
        let limit = outer_limit.map(|l| usize::try_from(l).unwrap_or(usize::MAX));
        self.read_entry_with_limit(index, limit)
    }

    /// The maximum number of bytes a read may produce under the active
    /// policy (per-entry cap, remaining total budget and ratio
    /// allowance combined). `None` when no policy is active.
    fn decode_limit(&self, charge: bool) -> Option<usize> {
        let policy = self.policy.as_ref()?;
        let limit = if charge {
            self.budget.remaining_stream_limit(policy)
        } else {
            policy.max_entry_size
        };
        Some(limit.map_or(usize::MAX, |l| usize::try_from(l).unwrap_or(usize::MAX)))
    }

    fn charge_read(&self, name: &str, bytes: u64) -> Result<(), ArchiveError> {
        if let Some(policy) = &self.policy {
            self.budget.charge_bytes(policy, name, bytes)?;
        }
        Ok(())
    }

    /// The single decode path (SSOT): `ArchiveReader::read_entry`
    /// and `ParallelReader::read_entry_shared` both delegate here.
    fn read_entry_inner(&self, index: usize) -> Result<Vec<u8>, ArchiveError> {
        self.read_entry_inner_with(index, true)
    }

    fn read_entry_inner_with(&self, index: usize, charge: bool) -> Result<Vec<u8>, ArchiveError> {
        let (data_start, csize, _method, flags) = self.raw_entry(index)?;
        let end = data_start
            .checked_add(csize)
            .ok_or_else(|| ArchiveError::InvalidArchive("entry size overflow".into()))?;
        let raw = self
            .data
            .get(data_start..end)
            .ok_or_else(|| ArchiveError::InvalidArchive("truncated entry data".into()))?;
        let st = &self.entries[index];
        let limit = self.decode_limit(charge);
        let out = st.decode_payload(raw, flags, self.password.as_deref(), limit)?;
        if charge {
            self.charge_read(&st.entry.name, out.len() as u64)?;
        }
        Ok(out)
    }
}

/// Wrap a codec decode error: errors reporting an output-limit breach
/// under a bounded read become [`ArchiveError::Security`]; ordinary
/// corruption stays [`ArchiveError::InvalidArchive`] with the historic
/// message prefix.
fn codec_decode_error(
    name: &str,
    prefix: &str,
    err: impl std::fmt::Display,
    limited: bool,
) -> ArchiveError {
    let msg = err.to_string();
    if limited && msg.to_ascii_lowercase().contains("limit") {
        ArchiveError::Security(format!("entry '{name}': {prefix}: {msg}"))
    } else {
        ArchiveError::InvalidArchive(format!("{prefix}: {msg}"))
    }
}

fn declared_over_limit_error(name: &str, declared: u64, limit: usize) -> ArchiveError {
    ArchiveError::Security(format!(
        "entry '{name}' declares {declared} uncompressed bytes, over the {limit}-byte read limit"
    ))
}

/// Largest compressed payload a bounded read will buffer for an entry
/// whose uncompressed output is capped at `limit`: compression overhead
/// (stored blocks, frame headers, encryption) is well under 2× plus
/// 1 MiB, so anything larger cannot legitimately decode under the cap
/// and is rejected before allocation.
fn compressed_alloc_cap(limit: usize) -> u64 {
    (limit as u64).saturating_mul(2).saturating_add(1 << 20)
}

impl StoredEntry {
    #[allow(clippy::too_many_lines)]
    fn decode_payload(
        &self,
        raw: &[u8],
        flags: u16,
        password: Option<&str>,
        max_output: Option<usize>,
    ) -> Result<Vec<u8>, ArchiveError> {
        let method = self.method;
        if method == crate::zip::zee::METHOD_ZEE {
            return Err(self.zee_unsupported_error());
        }
        let limited = max_output.is_some();
        let cap = max_output.unwrap_or(usize::MAX);
        if let Some(limit) = max_output {
            let declared = self.entry.size.unwrap_or(0);
            if declared > limit as u64 {
                return Err(declared_over_limit_error(&self.entry.name, declared, limit));
            }
            // Bound decompressor/decryptor input too: an entry that
            // claims a small uncompressed size cannot legitimately carry
            // a compressed payload orders of magnitude larger than its
            // output (compression overhead is a fraction of a percent),
            // so reject before any allocation proportional to `raw`.
            let compressed_cap = compressed_alloc_cap(limit);
            if raw.len() as u64 > compressed_cap {
                return Err(ArchiveError::Security(format!(
                    "entry '{}' compressed data ({} bytes) exceeds the {limit}-byte read limit",
                    self.entry.name,
                    raw.len()
                )));
            }
        }
        let (method, buffer): (u16, Vec<u8>) = if method == crate::zip::aes::METHOD_AES {
            if let Some(info) = self.aes {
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
            } else if self.has_aes_extra {
                let detail = self
                    .aes_error
                    .as_deref()
                    .map(|e| format!(": {e}"))
                    .unwrap_or_default();
                return Err(ArchiveError::InvalidArchive(format!(
                    "entry '{}': ZIP method 99 has a malformed WinZip AES 0x9901 extra field{detail}",
                    self.entry.name
                )));
            } else {
                // APPNOTE APPENDIX E.7: Apple IPA packaging files reuse
                // method 99 for LZFSE without the AES 0x9901 extra field;
                // the payload is a plain (unencrypted) LZFSE stream.
                (crate::zip::METHOD_LZFSE, raw.to_vec())
            }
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
        let name = self.entry.name.as_str();

        let out = match method {
            METHOD_STORE => {
                if raw.len() > cap {
                    return Err(ArchiveError::Security(format!(
                        "entry '{name}' is {0} bytes, over the {cap}-byte read limit",
                        raw.len()
                    )));
                }
                raw.to_vec()
            }
            METHOD_DEFLATE => {
                // The declared size only sizes the first allocation.
                // inflate detects truncation at the bit level and caps
                // expansion at 1032× the input (unreachable by valid
                // streams), so corrupt data fails fast instead of
                // retrying with ever-larger buffers. Under a bounded
                // read the cap is also passed into inflate so the
                // decoder stops at the limit.
                let declared = usize::try_from(self.entry.size.unwrap_or(0)).unwrap_or(0);
                let hint = if declared > 0 {
                    declared
                } else {
                    (raw.len() * 6).max(64)
                };
                match max_output {
                    Some(limit) => crate::libdeflate::inflate::inflate_with_limit(raw, hint, limit)
                        .map_err(|e| codec_decode_error(name, "inflate", e, limited))?,
                    None => crate::libdeflate::inflate::inflate(raw, hint)
                        .map_err(|e| codec_decode_error(name, "inflate", e, limited))?,
                }
            }
            METHOD_DEFLATE64 => {
                let declared = u32::try_from(self.entry.size.unwrap_or(0)).unwrap_or(u32::MAX);
                match max_output {
                    Some(limit) => crate::deflate64::Deflate64Codec
                        .decompress_with_limit(raw, declared, limit)
                        .map_err(|e| codec_decode_error(name, "deflate64", e, limited))?,
                    None => crate::deflate64::Deflate64Codec
                        .decompress(raw, declared)
                        .map_err(|e| codec_decode_error(name, "deflate64", e, limited))?,
                }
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
                if declared > cap as u64 {
                    return Err(declared_over_limit_error(name, declared, cap));
                }
                let mut decoder = crate::lzma::Lzma1Decoder::new(lc, lp, pb, dict_size.max(1));
                decoder
                    .decode(&raw[body_start..], Some(declared), true)
                    .map_err(|e| codec_decode_error(name, "zip lzma", e, limited))?
            }
            METHOD_BZIP2 => match max_output {
                Some(limit) => crate::bzip2::decompress_framed_with_limit(raw, limit)
                    .map_err(|e| codec_decode_error(name, "bzip2", e, limited))?,
                None => crate::bzip2::decompress_framed(raw)
                    .map_err(|e| codec_decode_error(name, "bzip2", e, limited))?,
            },
            METHOD_ZSTD | METHOD_ZSTD_LEGACY => match max_output {
                Some(limit) => crate::zstd::decompress_with_limit(raw, limit)
                    .map_err(|e| codec_decode_error(name, "zstd", e, limited))?,
                None => crate::zstd::decompress(raw, u32::MAX)
                    .map_err(|e| codec_decode_error(name, "zstd", e, limited))?,
            },
            METHOD_XZ => match max_output {
                Some(limit) => crate::lzma::xz_decompress_with_limit(raw, limit)
                    .map_err(|e| codec_decode_error(name, "xz", e, limited))?,
                None => crate::lzma::xz_decompress(raw)
                    .map_err(|e| codec_decode_error(name, "xz", e, limited))?,
            },
            METHOD_PPMD => decode_zip_ppmd(raw, self.entry.size.unwrap_or(0), max_output)?,
            crate::zip::METHOD_LZFSE => match max_output {
                Some(limit) => crate::lzfse::decompress_with_limit(raw, limit)
                    .map_err(|e| codec_decode_error(name, "lzfse", e, limited))?,
                None => crate::lzfse::decompress(raw)
                    .map_err(|e| codec_decode_error(name, "lzfse", e, limited))?,
            },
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
fn decode_zip_ppmd(
    raw: &[u8],
    declared_size: u64,
    max_output: Option<usize>,
) -> Result<Vec<u8>, ArchiveError> {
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
    let arena = mem_mb << 20;
    if let Some(limit) = max_output {
        if declared_size > limit as u64 {
            return Err(ArchiveError::Security(format!(
                "zip ppmd: declares {declared_size} uncompressed bytes, over the {limit}-byte read limit"
            )));
        }
        // The 2-byte parameter word can request up to 256 MiB of model
        // arena from a tiny payload; bounded reads cap that arena so a
        // malicious header cannot force a large allocation.
        const MAX_BOUNDED_PPMD_ARENA: u32 = 64 << 20;
        if arena > MAX_BOUNDED_PPMD_ARENA {
            return Err(ArchiveError::Security(format!(
                "zip ppmd: model arena {arena} bytes exceeds the {MAX_BOUNDED_PPMD_ARENA}-byte bounded-read limit"
            )));
        }
    }
    decompress(
        &raw[2..],
        order,
        arena,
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

/// A ZIP entry's compressed payload as a bounded [`Read`]: yields at
/// most `remaining` bytes, and errors with `UnexpectedEof` when the
/// source ends before the declared compressed size. This keeps every
/// streaming decoder from reading past the entry into the next local
/// record and surfaces truncated entries as integrity errors.
struct BoundedRead<'a, R: Read> {
    source: &'a mut R,
    remaining: u64,
}

impl<R: Read> BoundedRead<'_, R> {
    fn remaining(&self) -> u64 {
        self.remaining
    }
}

impl<R: Read> Read for BoundedRead<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.remaining == 0 {
            return Ok(0);
        }
        let want = usize::try_from(self.remaining)
            .unwrap_or(usize::MAX)
            .min(buf.len());
        let n = self.source.read(&mut buf[..want])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!(
                    "truncated ZIP entry data ({} bytes missing)",
                    self.remaining
                ),
            ));
        }
        self.remaining -= n as u64;
        Ok(n)
    }
}

/// Entry methods with an incremental, bounded-memory decoder usable by
/// [`ZipEntryStream`]. Methods without an incremental decoder (LZMA,
/// XZ, Deflate64, PPMd, encrypted entries, WinZip AES, ZEE) stay on the
/// bounded buffered fallback through [`ZipStreamReader::read_entry`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StreamedMethod {
    /// Zstandard frame(s) — methods 93 and legacy 20 (block streaming,
    /// bounded back-reference window).
    Zstd,
    /// bzip2 stream — method 12 (block streaming, bounded by the
    /// format's 900 KB block limit).
    Bzip2,
    /// Apple IPA LZFSE — method 99 without a WinZip AES 0x9901 extra
    /// (block streaming, 256 KiB history window).
    Lzfse,
}

impl StreamedMethod {
    fn for_entry(st: &StoredEntry) -> Option<Self> {
        if st.method == crate::zip::METHOD_LZFSE {
            // Method 99 doubles as WinZip AES; only the unencrypted IPA
            // LZFSE form has a plain LZFSE payload to stream.
            if st.aes.is_some() || st.has_aes_extra {
                return None;
            }
            return Some(Self::Lzfse);
        }
        match st.method {
            METHOD_ZSTD | METHOD_ZSTD_LEGACY => Some(Self::Zstd),
            METHOD_BZIP2 => Some(Self::Bzip2),
            _ => None,
        }
    }
}

/// Bounded streaming decoder for a ZIP entry whose method has an
/// incremental decoder. Every variant reads its compressed bytes
/// through a [`BoundedRead`] limited to the entry's declared compressed
/// size, so compressed input and decoded output are both bounded
/// independently of the entry's uncompressed size.
enum EntryStreamDecoder<'a, R: Read> {
    Zstd(DecoderReader<BoundedRead<'a, R>, ZstdBlockStreamingDecoder>),
    Bzip2(Bz2Reader<BoundedRead<'a, R>>),
    Lzfse(DecoderReader<BoundedRead<'a, R>, LzfseStreamingDecoder>),
}

impl<R: Read> EntryStreamDecoder<'_, R> {
    fn compressed_remaining(&self) -> u64 {
        match self {
            Self::Zstd(reader) => reader.inner().remaining(),
            Self::Bzip2(reader) => reader.inner().remaining(),
            Self::Lzfse(reader) => reader.inner().remaining(),
        }
    }
}

impl<R: Read> Read for EntryStreamDecoder<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Zstd(reader) => Read::read(reader, buf),
            Self::Bzip2(reader) => Read::read(reader, buf),
            Self::Lzfse(reader) => Read::read(reader, buf),
        }
    }
}

/// Seek-based streaming ZIP reader: parses the central directory from a
/// [`Read`] + [`Seek`] source without loading the archive payload, and
/// opens entries as incremental [`Read`] streams. Unencrypted STORE and
/// DEFLATE entries, Zstandard (methods 20/93), bzip2 (method 12) and
/// Apple IPA LZFSE (method 99 without an AES extra) decode with bounded
/// memory; encrypted entries and methods without an incremental decoder
/// (LZMA, XZ, Deflate64, PPMd, ZEE) decode through
/// [`read_entry`](Self::read_entry) into a bounded in-memory buffer.
pub struct ZipStreamReader<R: Read + Seek> {
    reader: R,
    entries: Vec<StoredEntry>,
    password: Option<String>,
    /// Total source length, used to reject headers whose sizes run past
    /// the end of the archive before allocating a read buffer.
    archive_len: u64,
    /// Bounded-read policy; `None` keeps the permissive legacy
    /// behavior of `new` / `open`.
    policy: Option<SecurityPolicy>,
    /// Cumulative decompressed-byte accounting under `policy`.
    budget: ExtractionBudget,
}

impl<R: Read + Seek> ZipStreamReader<R> {
    /// Parse the central directory from `reader`.
    ///
    /// # Errors
    ///
    /// [`ArchiveError::InvalidArchive`] on a missing or malformed central
    /// directory, or IO errors from the source.
    pub fn new(reader: R) -> Result<Self, ArchiveError> {
        Self::new_with_policy_opt(reader, None)
    }

    /// Parse the central directory from `reader` and apply a
    /// bounded-read [`SecurityPolicy`].
    ///
    /// The policy is validated before the central directory is read
    /// (entry-count cap, directory-size plausibility) and against the
    /// parsed entries (traversal / absolute paths, duplicates and case
    /// collisions, declared per-entry and total size caps, ratio).
    /// [`read_entry`](Self::read_entry) and
    /// [`open_entry`](Self::open_entry) then enforce the remaining
    /// per-entry / total / ratio allowance on actual decompressed
    /// output, and never preallocate more than the archive length or
    /// the bounded compressed-size allowance.
    ///
    /// # Errors
    ///
    /// Parse / IO errors, or [`ArchiveError::Security`] when the
    /// archive violates `policy`.
    pub fn new_with_policy(reader: R, policy: &SecurityPolicy) -> Result<Self, ArchiveError> {
        Self::new_with_policy_opt(reader, Some(policy))
    }

    #[allow(clippy::too_many_lines)]
    fn new_with_policy_opt(
        mut reader: R,
        policy: Option<&SecurityPolicy>,
    ) -> Result<Self, ArchiveError> {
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
        // Structural bounds checked before allocating the directory
        // buffer: every record is at least 46 bytes and at most
        // MAX_CENTRAL_RECORD_SIZE (header + three u16-bounded fields).
        if n_total > cd_len / 46 {
            return Err(ArchiveError::InvalidArchive(format!(
                "central directory claims {n_total} entries but only {} records fit in its {cd_len} bytes",
                cd_len / 46
            )));
        }
        if cd_len > n_total.saturating_mul(MAX_CENTRAL_RECORD_SIZE) {
            return Err(ArchiveError::InvalidArchive(format!(
                "central directory size {cd_len} exceeds the maximum for {n_total} entries"
            )));
        }
        if let Some(policy) = policy {
            policy.check_entry_count(n_total)?;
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
        let budget = match policy {
            Some(policy) => validate_entries(&entries, policy)?,
            None => ExtractionBudget::new(),
        };
        Ok(Self {
            reader,
            entries,
            password: None,
            archive_len: len,
            policy: policy.cloned(),
            budget,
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

    /// Open a ZIP file from disk for streaming reads under a
    /// bounded-read policy. See [`Self::new_with_policy`].
    ///
    /// # Errors
    ///
    /// IO, parse, or [`ArchiveError::Security`] errors.
    pub fn open_with_policy(
        path: &Path,
        policy: &SecurityPolicy,
    ) -> Result<ZipStreamReader<File>, ArchiveError> {
        let file = File::open(path).map_err(|e| ArchiveError::io("open", path, e))?;
        ZipStreamReader::<File>::new_with_policy(file, policy)
    }

    /// Apply (or replace) the bounded-read policy on an already parsed
    /// streaming reader. Re-validates the entry list and resets the
    /// cumulative read budget.
    ///
    /// # Errors
    ///
    /// [`ArchiveError::Security`] when the parsed entries violate
    /// `policy`.
    pub fn set_policy(&mut self, policy: &SecurityPolicy) -> Result<(), ArchiveError> {
        let budget = validate_entries(&self.entries, policy)?;
        self.policy = Some(policy.clone());
        self.budget = budget;
        Ok(())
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

    /// Maximum uncompressed output allowed for the next read under the
    /// active policy (per-entry / remaining total / ratio combined).
    fn decode_limit(&self) -> Option<usize> {
        let policy = self.policy.as_ref()?;
        Some(
            self.budget
                .remaining_stream_limit(policy)
                .map_or(usize::MAX, |l| usize::try_from(l).unwrap_or(usize::MAX)),
        )
    }

    fn charge_read(&self, name: &str, bytes: u64) -> Result<(), ArchiveError> {
        if let Some(policy) = &self.policy {
            self.budget.charge_bytes(policy, name, bytes)?;
        }
        Ok(())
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
        // Reject a header whose payload extends past the source: this
        // bounds the buffer `read_entry` allocates to the real archive
        // size instead of an attacker-claimed 32/64-bit size.
        let data_end = info
            .data_start
            .checked_add(info.compressed_size)
            .ok_or_else(|| ArchiveError::InvalidArchive("entry data offset overflow".into()))?;
        if data_end > self.archive_len {
            return Err(ArchiveError::InvalidArchive(format!(
                "entry '{}' data runs past end of archive ({data_end} > {})",
                st.entry.name, self.archive_len
            )));
        }
        self.reader
            .seek(SeekFrom::Start(info.data_start))
            .map_err(|e| zip_stream_io("zip seek", e))?;
        Ok(info)
    }

    /// Read one whole entry into memory (all supported methods and
    /// encryption).
    ///
    /// Under a bounded-read policy the declared size and the compressed
    /// allocation are checked before reading, and decompression is
    /// capped by the policy's remaining budget.
    ///
    /// # Errors
    ///
    /// Archive structure, IO, decryption, checksum, or
    /// [`ArchiveError::Security`] errors.
    pub fn read_entry(&mut self, index: usize) -> Result<Vec<u8>, ArchiveError> {
        let info = self.read_local_info(index)?;
        let limit = self.decode_limit();
        let name = self.entries[index].entry.name.clone();
        if let Some(cap) = limit {
            if info.compressed_size > compressed_alloc_cap(cap) {
                return Err(ArchiveError::Security(format!(
                    "entry '{name}' compressed data ({} bytes) exceeds the {cap}-byte read limit",
                    info.compressed_size
                )));
            }
        }
        let len = usize::try_from(info.compressed_size)
            .map_err(|_| ArchiveError::InvalidArchive("entry size out of range".into()))?;
        let mut raw = vec![0u8; len];
        self.reader
            .read_exact(&mut raw)
            .map_err(|e| zip_entry_read_error(e, "zip entry read"))?;
        let st = &self.entries[index];
        let out = st.decode_payload(&raw, info.flags, self.password.as_deref(), limit)?;
        self.charge_read(&name, out.len() as u64)?;
        Ok(out)
    }

    /// Open entry `index` as an incremental [`Read`] stream. Unencrypted
    /// STORE and DEFLATE entries plus Zstandard (methods 20/93), bzip2
    /// (method 12) and Apple IPA LZFSE (method 99 without an AES extra)
    /// entries are decoded on the fly with bounded memory; other methods
    /// (LZMA, XZ, Deflate64, PPMd, ZEE) and encrypted entries are
    /// decoded with [`read_entry`](Self::read_entry) and served from
    /// memory (bounded by the policy's per-entry cap). CRC-32 is
    /// verified when the stream reaches its end.
    ///
    /// Under a bounded-read policy the declared size is checked up
    /// front and the stream refuses to yield more than the policy's
    /// remaining per-entry / total / ratio allowance, charging each
    /// chunk to the shared budget as it is produced.
    ///
    /// # Errors
    ///
    /// Archive structure, IO, or [`ArchiveError::Security`] errors
    /// positioning the source or validating the entry against the
    /// policy.
    pub fn open_entry(&mut self, index: usize) -> Result<ZipEntryStream<'_, R>, ArchiveError> {
        let entry = self
            .entries
            .get(index)
            .map(|s| s.entry.clone())
            .ok_or_else(|| ArchiveError::InvalidArchive(format!("no entry {index}")))?;
        let st = &self.entries[index];
        let method = st.method;
        let crc_expected = st.crc32;
        let streamed_method = StreamedMethod::for_entry(st);
        let info = self.read_local_info(index)?;
        let unencrypted = info.flags & 0x0001 == 0;
        let store = unencrypted && method == METHOD_STORE;
        let deflate = unencrypted && method == METHOD_DEFLATE;
        let streamed = if unencrypted { streamed_method } else { None };
        if streamed.is_some() && info.compressed_size == 0 {
            return Err(ArchiveError::InvalidArchive(format!(
                "entry '{}' has an empty compressed stream",
                entry.name
            )));
        }
        if !store && !deflate && streamed.is_none() {
            let data = self.read_entry(index)?;
            return Ok(ZipEntryStream::buffered(entry, data));
        }
        let limit = self.decode_limit();
        if let Some(cap) = limit {
            let declared = entry.size.unwrap_or(0);
            if declared > cap as u64 {
                return Err(declared_over_limit_error(&entry.name, declared, cap));
            }
            if info.compressed_size > compressed_alloc_cap(cap) {
                return Err(ArchiveError::Security(format!(
                    "entry '{}' compressed data ({} bytes) exceeds the {cap}-byte read limit",
                    entry.name, info.compressed_size
                )));
            }
            if store && info.compressed_size > cap as u64 {
                return Err(ArchiveError::Security(format!(
                    "entry '{}' is {} bytes, over the {cap}-byte read limit",
                    entry.name, info.compressed_size
                )));
            }
        }
        let policy_ref = self.policy.as_ref();
        let budget_ref = &self.budget;
        let inner = if store {
            ZipEntryStreamInner::Store {
                source: &mut self.reader,
                remaining: info.compressed_size,
            }
        } else if deflate {
            ZipEntryStreamInner::Deflate {
                source: &mut self.reader,
                compressed_remaining: info.compressed_size,
                decoder: Some(RawDeflateStreamingDecoder::new()),
                out: Vec::new(),
                out_pos: 0,
                in_buf: vec![0u8; 16 * 1024],
            }
        } else {
            let Some(streamed) = streamed else {
                return Err(ArchiveError::InvalidArchive(format!(
                    "entry '{}' has no streaming decoder",
                    entry.name
                )));
            };
            let bounded = BoundedRead {
                source: &mut self.reader,
                remaining: info.compressed_size,
            };
            let reader = match streamed {
                StreamedMethod::Zstd => EntryStreamDecoder::Zstd(DecoderReader::new(
                    bounded,
                    ZstdBlockStreamingDecoder::new(),
                )),
                StreamedMethod::Bzip2 => EntryStreamDecoder::Bzip2(Bz2Reader::new(bounded)),
                StreamedMethod::Lzfse => EntryStreamDecoder::Lzfse(DecoderReader::new(
                    bounded,
                    LzfseStreamingDecoder::new(),
                )),
            };
            ZipEntryStreamInner::Streamed { reader }
        };
        Ok(ZipEntryStream {
            entry,
            crc_expected,
            crc_raw: 0xFFFF_FFFF,
            done: false,
            limit: limit.map(|l| l as u64),
            produced: 0,
            budget: policy_ref.map(|_| budget_ref),
            policy: policy_ref,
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
    /// Remaining uncompressed-output allowance for this entry under the
    /// reader's bounded-read policy (`None` = unlimited, or a buffered
    /// entry already decoded and charged via `read_entry`).
    limit: Option<u64>,
    /// Uncompressed bytes produced by this stream so far.
    produced: u64,
    /// Shared cumulative budget (when a policy is active) and the
    /// policy used to charge chunks.
    budget: Option<&'a ExtractionBudget>,
    policy: Option<&'a SecurityPolicy>,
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
    /// A bounded incremental decoder for
    /// [`StreamedMethod`]-supported methods (Zstd, bzip2, LZFSE). The
    /// decoder pulls compressed bytes from its [`BoundedRead`] only as
    /// needed.
    Streamed {
        reader: EntryStreamDecoder<'a, R>,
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
            limit: None,
            produced: 0,
            budget: None,
            policy: None,
            inner: ZipEntryStreamInner::Buffered { data, pos: 0 },
        }
    }

    /// Metadata of the entry being streamed.
    #[must_use]
    pub fn entry(&self) -> &ArchiveEntry {
        &self.entry
    }
}

/// Typed payload carried by the `io::Error`s of
/// [`ZipEntryStream`]'s [`Read`] implementation so callers can map
/// policy and integrity failures back to typed [`ArchiveError`]s
/// instead of losing them as plain I/O errors.
#[derive(Debug)]
pub(crate) enum EntryStreamError {
    /// A bounded-read policy violation (per-entry / total / ratio cap).
    Security(String),
    /// Corrupt entry data (checksum mismatch, truncation, bad decoder
    /// stream, decoder state missing).
    Integrity(String),
}

impl fmt::Display for EntryStreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Security(msg) | Self::Integrity(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for EntryStreamError {}

/// Account `bytes` of uncompressed output produced by a streaming read:
/// enforce the per-entry / remaining-budget limit and charge the shared
/// cumulative budget. Errors surface as `io::ErrorKind::InvalidData`
/// wrapping [`EntryStreamError::Security`] with the policy message so
/// `Read` callers see a clear limit error.
fn account_stream_output(
    limit: Option<u64>,
    produced: &mut u64,
    budget: Option<&ExtractionBudget>,
    policy: Option<&SecurityPolicy>,
    name: &str,
    bytes: usize,
) -> io::Result<()> {
    let next = produced.saturating_add(bytes as u64);
    if let Some(cap) = limit {
        if next > cap {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                EntryStreamError::Security(format!(
                    "entry '{name}' decompresses past the {cap}-byte read limit"
                )),
            ));
        }
    }
    *produced = next;
    if let (Some(budget), Some(policy)) = (budget, policy) {
        budget
            .charge_bytes(policy, name, bytes as u64)
            .map_err(|e| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    EntryStreamError::Security(e.to_string()),
                )
            })?;
    }
    Ok(())
}

fn entry_integrity_error(kind: io::ErrorKind, message: String) -> io::Error {
    io::Error::new(kind, EntryStreamError::Integrity(message))
}

fn verify_entry_crc(expected: u32, raw: u32, name: &str) -> io::Result<()> {
    if expected == 0 {
        return Ok(());
    }
    let computed = !raw;
    if computed != expected {
        return Err(entry_integrity_error(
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
                        return Err(entry_integrity_error(
                            io::ErrorKind::UnexpectedEof,
                            format!("truncated ZIP entry '{}'", self.entry.name),
                        ));
                    }
                    *remaining -= n as u64;
                    account_stream_output(
                        self.limit,
                        &mut self.produced,
                        self.budget,
                        self.policy,
                        &self.entry.name,
                        n,
                    )?;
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
                            entry_integrity_error(
                                io::ErrorKind::InvalidData,
                                "ZIP deflate decoder missing".into(),
                            )
                        })?;
                        dec.finish().map_err(|e| {
                            entry_integrity_error(io::ErrorKind::InvalidData, e.to_string())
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
                        return Err(entry_integrity_error(
                            io::ErrorKind::UnexpectedEof,
                            format!("truncated ZIP entry '{}'", self.entry.name),
                        ));
                    }
                    *compressed_remaining -= n as u64;
                    let decoder = decoder.as_mut().ok_or_else(|| {
                        entry_integrity_error(
                            io::ErrorKind::InvalidData,
                            "ZIP deflate decoder missing".into(),
                        )
                    })?;
                    let plain = decoder.write(&in_buf[..n]).map_err(|e| {
                        entry_integrity_error(io::ErrorKind::InvalidData, e.to_string())
                    })?;
                    if !plain.is_empty() {
                        account_stream_output(
                            self.limit,
                            &mut self.produced,
                            self.budget,
                            self.policy,
                            &self.entry.name,
                            plain.len(),
                        )?;
                        self.crc_raw = crate::checksum::crc32_update_raw(self.crc_raw, &plain);
                    }
                    *out = plain;
                    *out_pos = 0;
                }
                ZipEntryStreamInner::Streamed { reader } => {
                    let n = reader.read(buf).map_err(|e| match e.kind() {
                        io::ErrorKind::UnexpectedEof | io::ErrorKind::InvalidData => {
                            entry_integrity_error(io::ErrorKind::InvalidData, e.to_string())
                        }
                        _ => e,
                    })?;
                    if n == 0 {
                        let remaining = reader.compressed_remaining();
                        if remaining != 0 {
                            return Err(entry_integrity_error(
                                io::ErrorKind::InvalidData,
                                format!(
                                    "entry '{}' has {remaining} unconsumed compressed byte(s)",
                                    self.entry.name
                                ),
                            ));
                        }
                        verify_entry_crc(self.crc_expected, self.crc_raw, &self.entry.name)?;
                        self.done = true;
                        return Ok(0);
                    }
                    account_stream_output(
                        self.limit,
                        &mut self.produced,
                        self.budget,
                        self.policy,
                        &self.entry.name,
                        n,
                    )?;
                    self.crc_raw = crate::checksum::crc32_update_raw(self.crc_raw, &buf[..n]);
                    return Ok(n);
                }
            }
        }
    }
}
