//! `ar` writer — deterministic SysV/GNU-style archives with optional
//! `//` long-name table. Member data is stored verbatim and padded to an
//! even offset with a newline. No linker symbol table is emitted.
#![forbid(unsafe_code)]

use crate::archive_core::{ArchiveError, ArchiveWriter, NewEntry, WriteOptions};
use crate::ar::{HEADER_SIZE, MAGIC};

/// Maximum member name accepted by the writer.
const MAX_NAME_LEN: usize = 1 << 20;

struct PendingMember {
    name: String,
    mtime: u64,
    uid: u32,
    gid: u32,
    mode: u32,
    data: Vec<u8>,
}

/// Builds an in-memory `ar` archive.
pub struct ArWriter {
    members: Vec<PendingMember>,
    out: Vec<u8>,
    finished: bool,
}

impl ArWriter {
    #[must_use]
    pub fn new() -> Self {
        Self {
            members: Vec::new(),
            out: Vec::new(),
            finished: false,
        }
    }

    /// Append a regular-file member.
    ///
    /// # Errors
    ///
    /// Rejects empty or control-character names and fields that do not
    /// fit the fixed-width header.
    pub fn add_member(
        &mut self,
        name: &str,
        data: &[u8],
        options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        let entry = NewEntry::file(name, options);
        self.add_file(&entry, data, options)
    }

    /// Consume the writer and return the finished archive bytes.
    ///
    /// # Errors
    ///
    /// Propagates header-field validation errors from the added entries.
    pub fn finish_bytes(&mut self) -> Result<Vec<u8>, ArchiveError> {
        self.finish()?;
        Ok(std::mem::take(&mut self.out))
    }

    fn push_member(
        &mut self,
        name: &str,
        mtime: u64,
        uid: u32,
        gid: u32,
        mode: u32,
        data: &[u8],
    ) -> Result<(), ArchiveError> {
        if self.finished {
            return Err(ArchiveError::InvalidArchive(
                "ar writer already finished".into(),
            ));
        }
        if name.is_empty() {
            return Err(ArchiveError::InvalidArchive(
                "ar member name is empty".into(),
            ));
        }
        if name.len() > MAX_NAME_LEN {
            return Err(ArchiveError::InvalidArchive(
                "ar member name is too long".into(),
            ));
        }
        if name
            .bytes()
            .any(|b| b == 0 || b == b'\n' || b == b'\r' || b == 0x7f)
        {
            return Err(ArchiveError::InvalidArchive(
                "ar member name contains a control character".into(),
            ));
        }
        if data.len() > 9_999_999_999 {
            return Err(ArchiveError::InvalidArchive(
                "ar member exceeds the 10-digit size field".into(),
            ));
        }
        self.members.push(PendingMember {
            name: name.to_string(),
            mtime: mtime.min(999_999_999_999),
            uid: uid.min(999_999),
            gid: gid.min(999_999),
            mode,
            data: data.to_vec(),
        });
        Ok(())
    }
}

impl Default for ArWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl ArchiveWriter for ArWriter {
    fn add_file(
        &mut self,
        entry: &NewEntry,
        data: &[u8],
        options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        let mtime = if options.mtime == 0 {
            entry.mtime
        } else {
            options.mtime
        };
        let mode = 0o100_000 | (entry.mode & 0o7777);
        self.push_member(&entry.name, mtime, entry.uid, entry.gid, mode, data)
    }

    fn add_directory(
        &mut self,
        _entry: &NewEntry,
        _options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        Err(ArchiveError::UnsupportedFeature {
            reason: "ar archives have no directory entries".into(),
        })
    }

    fn add_symlink(
        &mut self,
        _entry: &NewEntry,
        _options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        Err(ArchiveError::UnsupportedFeature {
            reason: "ar archives have no symlink entries".into(),
        })
    }

    fn finish(&mut self) -> Result<(), ArchiveError> {
        if self.finished {
            return Ok(());
        }
        self.out.extend_from_slice(MAGIC);

        // Decide which names need the GNU extended filename table.
        let needs_long: Vec<bool> = self
            .members
            .iter()
            .map(|m| !is_immediate_name(&m.name))
            .collect();
        let has_long = needs_long.iter().any(|&n| n);

        // Build the `//` string table (name + "/\n" entries).
        let mut string_table = Vec::new();
        let mut offsets = Vec::with_capacity(self.members.len());
        for (member, &long) in self.members.iter().zip(&needs_long) {
            if long {
                offsets.push(string_table.len());
                string_table.extend_from_slice(member.name.as_bytes());
                string_table.extend_from_slice(b"/\n");
            } else {
                offsets.push(0);
            }
        }

        if has_long {
            // The string table member uses deterministic metadata.
            let header = make_header(
                b"//",
                0,
                0,
                0,
                0o100_644,
                string_table.len() as u64,
            )?;
            self.out.extend_from_slice(&header);
            self.out.extend_from_slice(&string_table);
            if string_table.len() % 2 == 1 {
                self.out.push(b'\n');
            }
        }

        for (member, (&long, &offset)) in self.members.iter().zip(needs_long.iter().zip(&offsets))
        {
            let name_field = if long {
                format!("/{offset}").into_bytes()
            } else {
                let mut n = member.name.as_bytes().to_vec();
                n.push(b'/');
                n
            };
            let header = make_header(
                &name_field,
                member.mtime,
                member.uid,
                member.gid,
                member.mode,
                member.data.len() as u64,
            )?;
            self.out.extend_from_slice(&header);
            self.out.extend_from_slice(&member.data);
            if member.data.len() % 2 == 1 {
                self.out.push(b'\n');
            }
        }
        self.finished = true;
        Ok(())
    }
}

/// Names fitting a 16-byte field with the GNU trailing `/` terminator
/// and without characters that would be ambiguous in a raw header.
fn is_immediate_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    bytes.len() <= 15
        && bytes.iter().all(|&b| (0x21..=0x7e).contains(&b))
        && !name.contains('/')
        && !name.starts_with("#1/")
        && name != "//"
        && name != "/"
}

/// Build one 60-byte member header. `name_field` may be at most 16 bytes.
fn make_header(
    name_field: &[u8],
    mtime: u64,
    uid: u32,
    gid: u32,
    mode: u32,
    size: u64,
) -> Result<[u8; HEADER_SIZE], ArchiveError> {
    if name_field.is_empty() || name_field.len() > 16 {
        return Err(ArchiveError::InvalidArchive(
            "ar member name does not fit the header field".into(),
        ));
    }
    let mut header = [b' '; HEADER_SIZE];
    header[..name_field.len()].copy_from_slice(name_field);
    let decimal = |value: u64, width: usize| format!("{value:<width$}");
    put_ascii(&mut header, 16, 12, &decimal(mtime, 12))?;
    put_ascii(&mut header, 28, 6, &decimal(u64::from(uid), 6))?;
    put_ascii(&mut header, 34, 6, &decimal(u64::from(gid), 6))?;
    put_ascii(&mut header, 40, 8, &format!("{mode:<8o}"))?;
    put_ascii(&mut header, 48, 10, &decimal(size, 10))?;
    header[58] = b'`';
    header[59] = b'\n';
    Ok(header)
}

fn put_ascii(
    header: &mut [u8; HEADER_SIZE],
    offset: usize,
    width: usize,
    text: &str,
) -> Result<(), ArchiveError> {
    let bytes = text.as_bytes();
    if bytes.len() > width {
        return Err(ArchiveError::InvalidArchive(
            "ar header field overflow".into(),
        ));
    }
    header[offset..offset + width].fill(b' ');
    header[offset..offset + bytes.len()].copy_from_slice(bytes);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ar::ArReader;
    use crate::archive_core::ArchiveReader;

    fn opts() -> WriteOptions {
        WriteOptions::deterministic().with_mtime(1_700_000_000)
    }

    #[test]
    fn round_trips_short_and_long_members() {
        let o = opts();
        let mut w = ArWriter::new();
        w.add_member("a.txt", b"hello", &o).unwrap();
        w.add_member("odd.bin", b"123", &o).unwrap();
        w.add_member("a-very-long-member-name.bin", b"long", &o)
            .unwrap();
        w.add_member("dir/with/slashes.txt", b"slash", &o)
            .unwrap();
        let bytes = w.finish_bytes().unwrap();
        assert!(bytes.starts_with(MAGIC));

        let mut r = ArReader::from_bytes(&bytes).unwrap();
        let entries = r.entries().unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            vec![
                "a.txt",
                "odd.bin",
                "a-very-long-member-name.bin",
                "dir/with/slashes.txt"
            ]
        );
        assert_eq!(r.read_entry(0).unwrap(), b"hello");
        assert_eq!(r.read_entry(1).unwrap(), b"123");
        assert_eq!(r.read_entry(2).unwrap(), b"long");
        assert_eq!(r.read_entry(3).unwrap(), b"slash");
    }

    #[test]
    fn output_is_deterministic() {
        let o = opts();
        let build = || {
            let mut w = ArWriter::new();
            w.add_member("a.txt", b"hello", &o).unwrap();
            w.add_member("a-very-long-member-name.bin", b"long", &o)
                .unwrap();
            w.finish_bytes().unwrap()
        };
        assert_eq!(build(), build());
    }

    #[test]
    fn rejects_directories_symlinks_and_bad_names() {
        let o = opts();
        let mut w = ArWriter::new();
        assert!(w.add_member("", b"", &o).is_err());
        assert!(w.add_member("bad\nname", b"", &o).is_err());
        let dir = NewEntry::directory("d", &o);
        assert!(w.add_directory(&dir, &o).is_err());
        let link = NewEntry::symlink("l", "target", &o);
        assert!(w.add_symlink(&link, &o).is_err());
    }
}
