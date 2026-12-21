//! CPIO writer — port of `omnizip/formats/cpio/writer.rb` on the
//! [`ArchiveWriter`] trait. newc + CRC formats; names are NUL-terminated;
//! data blocks are padded to a 4-byte boundary; the stream is terminated
//! by a TRAILER!!! entry (filename = "TRAILER!!!").
#![forbid(unsafe_code)]

use crate::archive_core::{ArchiveError, ArchiveWriter, EntryKind, NewEntry, WriteOptions};
use crate::cpio::{encode_hex, encode_octal, pad4, CpioFormat, HEADER_SIZE, MAGIC_CRC, MAGIC_NEWC};

/// Builds an in-memory CPIO archive.
pub struct CpioWriter {
    out: Vec<u8>,
    format: CpioFormat,
    next_ino: u32,
    finished: bool,
}

impl CpioWriter {
    #[must_use]
    pub fn new() -> Self {
        Self {
            out: Vec::new(),
            format: CpioFormat::Newc,
            next_ino: 1,
            finished: false,
        }
    }

    #[must_use]
    pub const fn with_format(mut self, format: CpioFormat) -> Self {
        self.format = format;
        self
    }

    pub fn finish_bytes(&mut self) -> Result<Vec<u8>, ArchiveError> {
        self.finish()?;
        Ok(std::mem::take(&mut self.out))
    }
}

impl Default for CpioWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl ArchiveWriter for CpioWriter {
    fn add_file(
        &mut self,
        entry: &NewEntry,
        data: &[u8],
        options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        let mode = 0o100_000 | (entry.mode & 0o7777);
        self.write_entry(entry, mode, data, options)
    }

    fn add_directory(
        &mut self,
        entry: &NewEntry,
        options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        let mode = 0o040_000 | (entry.mode & 0o7777);
        self.write_entry(entry, mode, &[], options)
    }

    fn add_symlink(
        &mut self,
        entry: &NewEntry,
        options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        let target = match &entry.kind {
            EntryKind::Symlink(t) => t.clone(),
            _ => {
                return Err(ArchiveError::InvalidArchive(
                    "add_symlink expects Symlink".into(),
                ));
            }
        };
        self.write_entry(entry, 0o120_777, target.as_bytes(), options)
    }

    fn finish(&mut self) -> Result<(), ArchiveError> {
        if self.finished {
            return Ok(());
        }
        // TRAILER!!! record: zero mode, inode, ownership and mtime
        // (Ruby `write_trailer`).
        self.write_record("TRAILER!!!", 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, &[]);
        self.finished = true;
        Ok(())
    }
}

impl CpioWriter {
    fn write_entry(
        &mut self,
        entry: &NewEntry,
        mode: u32,
        data: &[u8],
        options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        let mtime = if options.mtime == 0 {
            entry.mtime
        } else {
            options.mtime
        };
        let checksum = if self.format == CpioFormat::Crc {
            crate::archive_core::crc32(data)
        } else {
            0
        };
        let ino = self.next_ino;
        self.next_ino = self.next_ino.saturating_add(1);
        self.write_record(
            &entry.name,
            mode,
            ino,
            entry.uid,
            entry.gid,
            entry.nlink,
            entry.dev_major,
            entry.dev_minor,
            entry.rdev_major,
            entry.rdev_minor,
            mtime,
            checksum,
            data,
        );
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn write_record(
        &mut self,
        name: &str,
        mode: u32,
        ino: u32,
        uid: u32,
        gid: u32,
        nlink: u32,
        dev_major: u32,
        dev_minor: u32,
        rdev_major: u32,
        rdev_minor: u32,
        mtime: u64,
        checksum: u32,
        data: &[u8],
    ) {
        if self.format == CpioFormat::Odc {
            self.write_odc_record(
                name, mode, ino, uid, gid, nlink, dev_major, dev_minor, rdev_major, rdev_minor,
                mtime, data,
            );
            return;
        }
        let filesize = data.len() as u64;
        let name_bytes = name.as_bytes();

        let mut h = vec![0u8; HEADER_SIZE];
        let magic = if self.format == CpioFormat::Crc {
            MAGIC_CRC
        } else {
            MAGIC_NEWC
        };
        h[0..6].copy_from_slice(magic);
        h[6..14].copy_from_slice(&encode_hex(u64::from(ino), 8));
        h[14..22].copy_from_slice(&encode_hex(u64::from(mode), 8));
        h[22..30].copy_from_slice(&encode_hex(u64::from(uid), 8));
        h[30..38].copy_from_slice(&encode_hex(u64::from(gid), 8));
        h[38..46].copy_from_slice(&encode_hex(u64::from(nlink), 8));
        h[46..54].copy_from_slice(&encode_hex(mtime, 8));
        h[54..62].copy_from_slice(&encode_hex(filesize, 8));
        h[62..70].copy_from_slice(&encode_hex(u64::from(dev_major), 8));
        h[70..78].copy_from_slice(&encode_hex(u64::from(dev_minor), 8));
        h[78..86].copy_from_slice(&encode_hex(u64::from(rdev_major), 8));
        h[86..94].copy_from_slice(&encode_hex(u64::from(rdev_minor), 8));
        h[94..102].copy_from_slice(&encode_hex(name_bytes.len() as u64 + 1, 8));
        h[102..110].copy_from_slice(&encode_hex(u64::from(checksum), 8));

        self.out.extend_from_slice(&h);
        self.out.extend_from_slice(name_bytes);
        self.out.push(0); // NUL terminator

        // Pad header+name to a 4-byte boundary.
        let hdr_name_len = HEADER_SIZE + name_bytes.len() + 1;
        let pad = pad4(hdr_name_len);
        self.out.extend(std::iter::repeat(0u8).take(pad));

        if !data.is_empty() {
            self.out.extend_from_slice(data);
            self.out
                .extend(std::iter::repeat(0u8).take(pad4(data.len())));
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn write_odc_record(
        &mut self,
        name: &str,
        mode: u32,
        ino: u32,
        uid: u32,
        gid: u32,
        nlink: u32,
        dev_major: u32,
        dev_minor: u32,
        rdev_major: u32,
        rdev_minor: u32,
        mtime: u64,
        data: &[u8],
    ) {
        let name_bytes = name.as_bytes();
        let mut h = Vec::with_capacity(76);
        h.extend_from_slice(b"070707");
        h.extend_from_slice(&encode_octal(
            u64::from((dev_major << 8) | (dev_minor & 0xFF)),
            6,
        ));
        h.extend_from_slice(&encode_octal(u64::from(ino), 6));
        h.extend_from_slice(&encode_octal(u64::from(mode), 6));
        h.extend_from_slice(&encode_octal(u64::from(uid), 6));
        h.extend_from_slice(&encode_octal(u64::from(gid), 6));
        h.extend_from_slice(&encode_octal(u64::from(nlink), 6));
        h.extend_from_slice(&encode_octal(
            u64::from((rdev_major << 8) | (rdev_minor & 0xFF)),
            6,
        ));
        h.extend_from_slice(&encode_octal(mtime, 11));
        h.extend_from_slice(&encode_octal(name_bytes.len() as u64 + 1, 6));
        h.extend_from_slice(&encode_octal(data.len() as u64, 11));
        self.out.extend_from_slice(&h);
        self.out.extend_from_slice(name_bytes);
        self.out.push(0);
        self.out.extend_from_slice(data);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_basic_archive() {
        let opts = WriteOptions::deterministic().with_mtime(1_700_000_000);
        let mut w = CpioWriter::new();
        w.add_directory(&NewEntry::directory("etc", &opts), &opts)
            .unwrap();
        w.add_file(
            &NewEntry::file("etc/hosts", &opts),
            b"127.0.0.1 localhost\n",
            &opts,
        )
        .unwrap();
        let bytes = w.finish_bytes().unwrap();
        assert!(bytes.starts_with(b"070701"));
        assert!(bytes.ends_with(b"\0\0\0\0"));
    }

    #[test]
    fn crc_variant_writes_the_header_check_field() {
        let opts = WriteOptions::deterministic().with_mtime(1_700_000_000);
        let mut w = CpioWriter::new().with_format(CpioFormat::Crc);
        w.add_file(&NewEntry::file("a.txt", &opts), b"hello\n", &opts)
            .unwrap();
        let bytes = w.finish_bytes().unwrap();

        assert!(bytes.starts_with(b"070702"));
        let field = |off: usize, width: usize| {
            std::str::from_utf8(&bytes[off..off + width])
                .unwrap()
                .to_string()
        };
        assert_eq!(field(6, 8), "00000001"); // ino
        assert_eq!(field(14, 8), "000081a4"); // mode 0100644
        let crc = crate::archive_core::crc32(b"hello\n");
        assert_eq!(field(102, 8), format!("{crc:08x}"));

        // Entry record = 110 header + 6 name + 6 data + 2 pad = 124 bytes;
        // the trailer is the next record (zero mode/ino) and nothing follows.
        assert_eq!(bytes.len(), 124 + 124);
        assert_eq!(&bytes[124..124 + 6], b"070702");
        assert_eq!(field(124 + 6, 8), "00000000"); // trailer ino
        assert_eq!(field(124 + 14, 8), "00000000"); // trailer mode

        let mut reader = crate::cpio::CpioReader::from_bytes(&bytes).expect("parse");
        let entries = crate::archive_core::ArchiveReader::entries(&mut reader).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "a.txt");
        assert_eq!(
            crate::archive_core::ArchiveReader::read_entry(&mut reader, 0).unwrap(),
            b"hello\n"
        );
    }

    #[test]
    fn writes_odc_archive() {
        let opts = WriteOptions::deterministic().with_mtime(1_700_000_000);
        let mut w = CpioWriter::new().with_format(CpioFormat::Odc);
        w.add_file(&NewEntry::file("a.txt", &opts), b"hello", &opts)
            .unwrap();
        let bytes = w.finish_bytes().unwrap();
        assert!(bytes.starts_with(b"070707"));
        // 76-byte header + 6-byte name (a.txt\0) + 5-byte body + 76+12 trailer.
        assert_eq!(bytes.len(), 76 + 6 + 5 + 76 + 11);

        let mut reader = crate::cpio::CpioReader::from_bytes(&bytes).expect("parse odc");
        let entries = crate::archive_core::ArchiveReader::entries(&mut reader).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "a.txt");
        assert_eq!(entries[0].mode, Some(0o644));
        assert_eq!(
            crate::archive_core::ArchiveReader::read_entry(&mut reader, 0).unwrap(),
            b"hello"
        );
    }
}

#[cfg(test)]
mod metadata_tests {
    use super::*;
    use crate::archive_core::ArchiveReader;
    use crate::cpio::CpioReader;

    #[test]
    fn preserves_nlink_and_device_fields() {
        let opts = WriteOptions::deterministic().with_mtime(1_700_000_000);
        for format in [CpioFormat::Newc, CpioFormat::Crc, CpioFormat::Odc] {
            let mut entry = NewEntry::file("dev.txt", &opts);
            entry.nlink = 3;
            entry.dev_major = 0x12;
            entry.dev_minor = 0x34;
            entry.rdev_major = 0x05;
            entry.rdev_minor = 0x67;
            let mut w = CpioWriter::new().with_format(format);
            w.add_file(&entry, b"body", &opts).unwrap();
            let bytes = w.finish_bytes().unwrap();
            let mut r = CpioReader::from_bytes(&bytes).unwrap();
            let parsed = r.entries().unwrap();
            assert_eq!(parsed.len(), 1);
            let e = &parsed[0];
            assert_eq!(e.nlink, Some(3), "{format:?}");
            assert_eq!(e.dev_major, Some(0x12), "{format:?}");
            assert_eq!(e.dev_minor, Some(0x34), "{format:?}");
            assert_eq!(e.rdev_major, Some(0x05), "{format:?}");
            assert_eq!(e.rdev_minor, Some(0x67), "{format:?}");
        }
    }
}
