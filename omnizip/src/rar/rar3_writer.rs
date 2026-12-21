//! RAR4 (RAR 1.5–4.x) STORE writer — headers unrar validates:
//! marker (the signature itself), MAIN block, FILE blocks with
//! LONG_BLOCK and DOS timestamps, and ENDARC. Mirrors the Ruby
//! `Formats::Rar::Writer` byte layout for STORE entries.
#![forbid(unsafe_code)]

use crate::archive_core::write_options::WriteOptions;
use crate::archive_core::{ArchiveError, ArchiveWriter, NewEntry};
use crate::rar::{rar4_block, rar4_flags, MAGIC_RAR4, RAR4_METHOD_STORE};
use std::collections::BTreeMap;

/// Builds deterministic RAR4 STORE archives.
pub struct Rar4Writer {
    files: BTreeMap<String, (NewEntry, Vec<u8>)>,
    dirs: BTreeMap<String, NewEntry>,
    /// Entry insertion order: (name, is_dir).
    order: Vec<(String, bool)>,
}

impl Rar4Writer {
    #[must_use]
    pub fn new() -> Self {
        Self {
            files: BTreeMap::new(),
            dirs: BTreeMap::new(),
            order: Vec::new(),
        }
    }

    /// Serialize the archive.
    ///
    /// # Errors
    ///
    /// Unknown entry kinds or oversized names.
    pub fn finish_bytes(&mut self, _options: &WriteOptions) -> Result<Vec<u8>, ArchiveError> {
        let mut out = Vec::new();
        out.extend_from_slice(&MAGIC_RAR4);
        write_main_block(&mut out)?;
        for (name, is_dir) in &self.order {
            if *is_dir {
                let Some(entry) = self.dirs.get(name) else {
                    continue;
                };
                let mode = 0o040_000 | (entry.mode & 0o7777);
                write_file_block(&mut out, name, &[], true, entry.mtime, mode)?;
            } else if let Some((entry, data)) = self.files.get(name) {
                let mode = 0o100_000 | (entry.mode & 0o7777);
                write_file_block(&mut out, name, data, false, entry.mtime, mode)?;
            }
        }
        write_end_block(&mut out)?;
        Ok(out)
    }
}

impl Default for Rar4Writer {
    fn default() -> Self {
        Self::new()
    }
}

impl ArchiveWriter for Rar4Writer {
    fn add_file(
        &mut self,
        entry: &NewEntry,
        data: &[u8],
        _options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        if !self.files.contains_key(&entry.name) {
            self.order.push((entry.name.clone(), false));
        }
        self.files
            .insert(entry.name.clone(), (entry.clone(), data.to_vec()));
        Ok(())
    }

    fn add_directory(
        &mut self,
        entry: &NewEntry,
        _options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        if !self.dirs.contains_key(&entry.name) {
            self.order.push((entry.name.clone(), true));
        }
        self.dirs.insert(entry.name.clone(), entry.clone());
        Ok(())
    }

    fn add_symlink(
        &mut self,
        _entry: &NewEntry,
        _options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        Err(ArchiveError::UnsupportedFeature {
            reason: "rar4: symlink writing not supported".into(),
        })
    }

    fn finish(&mut self) -> Result<(), ArchiveError> {
        Ok(())
    }
}

fn write_crc16_block(out: &mut Vec<u8>, header: &[u8]) {
    let crc = crate::archive_core::crc32(header) as u16;
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(header);
}

fn write_main_block(out: &mut Vec<u8>) -> Result<(), ArchiveError> {
    let mut header = Vec::with_capacity(11);
    header.push(rar4_block::ARCHIVE);
    header.extend_from_slice(&0u16.to_le_bytes()); // HEAD_FLAGS
    header.extend_from_slice(&13u16.to_le_bytes()); // HEAD_SIZE
    header.extend_from_slice(&0u16.to_le_bytes()); // HighPosAV
    header.extend_from_slice(&0u32.to_le_bytes()); // PosAV
    write_crc16_block(out, &header);
    Ok(())
}

fn write_end_block(out: &mut Vec<u8>) -> Result<(), ArchiveError> {
    let mut header = Vec::with_capacity(5);
    header.push(rar4_block::END);
    header.extend_from_slice(&0u16.to_le_bytes());
    header.extend_from_slice(&7u16.to_le_bytes());
    write_crc16_block(out, &header);
    Ok(())
}

fn write_file_block(
    out: &mut Vec<u8>,
    name: &str,
    data: &[u8],
    is_dir: bool,
    mtime: u64,
    attr: u32,
) -> Result<(), ArchiveError> {
    let name_bytes = name.as_bytes();
    if name_bytes.len() > u16::MAX as usize {
        return Err(ArchiveError::InvalidArchive(
            "rar4: entry name too long".into(),
        ));
    }
    let large = data.len() > u32::MAX as usize;
    let mut flags = 0x8000u16; // LONG_BLOCK
    if is_dir {
        flags |= rar4_flags::DIRECTORY;
    }
    if large {
        flags |= rar4_flags::LARGE;
    }
    let header_size = 32usize + name_bytes.len() + if large { 8 } else { 0 };
    if header_size > u16::MAX as usize {
        return Err(ArchiveError::InvalidArchive(
            "rar4: header too large".into(),
        ));
    }
    let crc = if is_dir {
        0
    } else {
        crate::archive_core::crc32(data)
    };
    let mut header = Vec::with_capacity(header_size - 2);
    header.push(rar4_block::FILE);
    header.extend_from_slice(&flags.to_le_bytes());
    header.extend_from_slice(&(header_size as u16).to_le_bytes());
    header.extend_from_slice(&(data.len() as u32).to_le_bytes());
    header.extend_from_slice(&(data.len() as u32).to_le_bytes());
    header.push(3); // HOST_OS_UNIX
    header.extend_from_slice(&crc.to_le_bytes());
    header.extend_from_slice(&unix_to_dos(mtime).to_le_bytes());
    header.push(20); // UNP_VER: store
    header.push(RAR4_METHOD_STORE);
    header.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
    header.extend_from_slice(&attr.to_le_bytes());
    if large {
        header.extend_from_slice(&((data.len() as u64) >> 32).to_le_bytes()[..4]);
        header.extend_from_slice(&((data.len() as u64) >> 32).to_le_bytes()[..4]);
    }
    header.extend_from_slice(name_bytes);
    write_crc16_block(out, &header);
    out.extend_from_slice(data);
    Ok(())
}

/// Unix seconds → DOS date/time (1980 epoch, 2-second resolution).
fn unix_to_dos(secs: u64) -> u32 {
    let secs = secs as i64;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let year = year.clamp(1980, 2107);
    let hours = (rem / 3600) & 0x1F;
    let mins = ((rem % 3600) / 60) & 0x3F;
    let secs2 = ((rem % 60) / 2) & 0x1F;
    let dos_date = (((year - 1980) as u32) << 9) | ((month as u32) << 5) | (day as u32);
    let dos_time = ((hours as u32) << 11) | ((mins as u32) << 5) | (secs2 as u32);
    (dos_date << 16) | dos_time
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive_core::ArchiveReader;
    use crate::rar::rar3::Rar4Reader;

    #[test]
    fn store_round_trip() {
        let opts = WriteOptions::deterministic().with_mtime(1_700_000_000);
        let mut w = Rar4Writer::new();
        w.add_directory(&NewEntry::directory("tree", &opts), &opts)
            .unwrap();
        w.add_file(&NewEntry::file("tree/README.md", &opts), b"# tree\n", &opts)
            .unwrap();
        w.add_file(&NewEntry::file("empty.bin", &opts), b"", &opts)
            .unwrap();
        w.add_file(
            &NewEntry::file("big.txt", &opts),
            b"omnizip RAR4 interop fixture. ".repeat(800).as_slice(),
            &opts,
        )
        .unwrap();
        let bytes = w.finish_bytes(&opts).unwrap();
        let mut r = Rar4Reader::from_bytes(&bytes).unwrap();
        let entries = r.entries().unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"tree"));
        assert!(names.contains(&"tree/README.md"));
        assert!(names.contains(&"empty.bin"));
        let idx = names.iter().position(|n| *n == "big.txt").unwrap();
        assert_eq!(
            r.read_entry(idx).unwrap(),
            b"omnizip RAR4 interop fixture. ".repeat(800)
        );
        // Deterministic.
        let mut w2 = Rar4Writer::new();
        w2.add_directory(&NewEntry::directory("tree", &opts), &opts)
            .unwrap();
        w2.add_file(&NewEntry::file("tree/README.md", &opts), b"# tree\n", &opts)
            .unwrap();
        w2.add_file(&NewEntry::file("empty.bin", &opts), b"", &opts)
            .unwrap();
        w2.add_file(
            &NewEntry::file("big.txt", &opts),
            b"omnizip RAR4 interop fixture. ".repeat(800).as_slice(),
            &opts,
        )
        .unwrap();
        assert_eq!(w2.finish_bytes(&opts).unwrap(), bytes);
    }

    #[test]
    fn dos_time_conversion() {
        // 2023-11-14T22:13:20Z -> DOS 0x576e_b1aa.
        assert_eq!(unix_to_dos(1_700_000_000), 0x576e_b1aa);
    }
}
