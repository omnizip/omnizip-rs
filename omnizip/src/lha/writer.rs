//! LHA/LZH writer — deterministic stored (`-lh0-`) archives with
//! header level 2 (header CRC, extended filename/directory, Unix
//! metadata). Compression writers (`-lh5-`/`-lh6-`/`-lh7-`) are not
//! implemented; the writer always stores member data verbatim.
#![forbid(unsafe_code)]

use crate::archive_core::{ArchiveError, ArchiveWriter, EntryKind, NewEntry, WriteOptions};
use crate::lha::header::crc16;

/// Maximum LHA header size (level 2 header size field is 16-bit).
const MAX_HEADER_SIZE: usize = u16::MAX as usize;

struct PendingEntry {
    header: Vec<u8>,
    data: Vec<u8>,
}

/// Builds an in-memory LHA archive with `-lh0-` (stored) members.
pub struct LhaWriter {
    entries: Vec<PendingEntry>,
    out: Vec<u8>,
    finished: bool,
}

impl LhaWriter {
    #[must_use]
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            out: Vec::new(),
            finished: false,
        }
    }

    /// Consume the writer and return the finished archive bytes.
    ///
    /// # Errors
    ///
    /// Propagates header construction errors recorded while adding.
    pub fn finish_bytes(&mut self) -> Result<Vec<u8>, ArchiveError> {
        self.finish()?;
        Ok(std::mem::take(&mut self.out))
    }

    fn push(
        &mut self,
        name: &str,
        kind: EntryKind,
        data: &[u8],
        options: &WriteOptions,
        mtime: u64,
        mode: u32,
        uid: u32,
        gid: u32,
        uname: &str,
        gname: &str,
    ) -> Result<(), ArchiveError> {
        if self.finished {
            return Err(ArchiveError::InvalidArchive(
                "LHA writer already finished".into(),
            ));
        }
        if data.len() > u32::MAX as usize {
            return Err(ArchiveError::InvalidArchive(
                "LHA member exceeds 32-bit size field".into(),
            ));
        }
        let (dirname, basename, method, stored_size, mode_bits) = match kind {
            EntryKind::Directory => {
                let (dir, base) = split_name(name)?;
                (dir, base, "-lhd-", 0u32, 0o040_000 | (mode & 0o7777))
            }
            EntryKind::Symlink(target) => {
                if target.is_empty() {
                    return Err(ArchiveError::InvalidArchive(
                        "LHA symlink target is empty".into(),
                    ));
                }
                if target
                    .bytes()
                    .any(|b| b == 0 || b == b'\n' || b == b'\r' || b == 0x7f)
                {
                    return Err(ArchiveError::InvalidArchive(
                        "LHA symlink target contains a control character".into(),
                    ));
                }
                if name.contains('|') {
                    return Err(ArchiveError::InvalidArchive(
                        "LHA symlink entry name contains '|'".into(),
                    ));
                }
                let (dir, mut base) = split_name(name)?;
                base.push(b'|');
                base.extend_from_slice(target.as_bytes());
                (dir, base, "-lh0-", 0u32, 0o120_000 | (mode & 0o7777))
            }
            _ => {
                let (dir, base) = split_name(name)?;
                (
                    dir,
                    base,
                    "-lh0-",
                    data.len() as u32,
                    0o100_000 | (mode & 0o7777),
                )
            }
        };
        let mtime = u32::try_from(if options.mtime == 0 {
            mtime
        } else {
            options.mtime
        })
        .unwrap_or(u32::MAX);
        let crc = crc16(data);
        let header = build_header(&HeaderInput {
            basename: &basename,
            dirname: &dirname,
            method,
            comp_size: stored_size,
            orig_size: stored_size,
            crc,
            mtime,
            mode: mode_bits,
            uid: u16::try_from(uid).unwrap_or(u16::MAX),
            gid: u16::try_from(gid).unwrap_or(u16::MAX),
            uname,
            gname,
        })?;
        self.entries.push(PendingEntry {
            header,
            data: data.to_vec(),
        });
        Ok(())
    }
}

impl Default for LhaWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl ArchiveWriter for LhaWriter {
    fn add_file(
        &mut self,
        entry: &NewEntry,
        data: &[u8],
        options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        self.push(
            &entry.name,
            EntryKind::Regular,
            data,
            options,
            entry.mtime,
            entry.mode,
            entry.uid,
            entry.gid,
            &entry.uname,
            &entry.gname,
        )
    }

    fn add_directory(
        &mut self,
        entry: &NewEntry,
        options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        self.push(
            &entry.name,
            EntryKind::Directory,
            &[],
            options,
            entry.mtime,
            entry.mode,
            entry.uid,
            entry.gid,
            &entry.uname,
            &entry.gname,
        )
    }

    fn add_symlink(
        &mut self,
        entry: &NewEntry,
        options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        let target = match &entry.kind {
            EntryKind::Symlink(target) => target.clone(),
            _ => {
                return Err(ArchiveError::InvalidArchive(
                    "add_symlink expects EntryKind::Symlink".into(),
                ));
            }
        };
        self.push(
            &entry.name,
            EntryKind::Symlink(target),
            &[],
            options,
            entry.mtime,
            entry.mode,
            entry.uid,
            entry.gid,
            &entry.uname,
            &entry.gname,
        )
    }

    fn finish(&mut self) -> Result<(), ArchiveError> {
        if self.finished {
            return Ok(());
        }
        for entry in self.entries.drain(..) {
            self.out.extend_from_slice(&entry.header);
            self.out.extend_from_slice(&entry.data);
        }
        // End-of-archive marker: a single zero header-size byte.
        self.out.push(0);
        self.finished = true;
        Ok(())
    }
}

/// Split a relative entry name into (ms-dos-separator dirname bytes with
/// a trailing 0xFF, basename bytes). Rejects absolute paths, NUL/CR/LF,
/// and `..` / `.` components.
fn split_name(name: &str) -> Result<(Vec<u8>, Vec<u8>), ArchiveError> {
    if name.is_empty() {
        return Err(ArchiveError::InvalidArchive(
            "LHA entry name is empty".into(),
        ));
    }
    if name
        .bytes()
        .any(|b| b == 0 || b == b'\n' || b == b'\r' || b == 0x7f)
    {
        return Err(ArchiveError::InvalidArchive(
            "LHA entry name contains a control character".into(),
        ));
    }
    if name.starts_with('/') {
        return Err(ArchiveError::InvalidArchive(
            "LHA entry name must be relative".into(),
        ));
    }
    let trimmed = name.trim_end_matches('/');
    if trimmed.is_empty() {
        return Err(ArchiveError::InvalidArchive(
            "LHA entry name has no file component".into(),
        ));
    }
    let (dir, base) = match trimmed.rfind('/') {
        Some(pos) => (&trimmed[..pos], &trimmed[pos + 1..]),
        None => ("", trimmed),
    };
    if base.is_empty() || base == "." || base == ".." {
        return Err(ArchiveError::InvalidArchive(
            "invalid LHA entry name".into(),
        ));
    }
    let mut dirname = Vec::new();
    if !dir.is_empty() {
        for component in dir.split('/') {
            if component.is_empty() {
                continue;
            }
            if component == "." || component == ".." {
                return Err(ArchiveError::InvalidArchive(
                    "LHA entry name contains a traversal component".into(),
                ));
            }
            dirname.extend_from_slice(component.as_bytes());
            dirname.push(0xFF);
        }
    }
    Ok((dirname, base.as_bytes().to_vec()))
}

struct HeaderInput<'a> {
    basename: &'a [u8],
    dirname: &'a [u8],
    method: &'a str,
    comp_size: u32,
    orig_size: u32,
    crc: u16,
    mtime: u32,
    mode: u32,
    uid: u16,
    gid: u16,
    uname: &'a str,
    gname: &'a str,
}

fn push_ext(out: &mut Vec<u8>, ext_type: u8, data: &[u8]) -> Result<(), ArchiveError> {
    let size = 3usize
        .checked_add(data.len())
        .filter(|size| *size <= u16::MAX as usize)
        .ok_or_else(|| ArchiveError::InvalidArchive("LHA extended header too large".into()))?;
    out.extend_from_slice(&(size as u16).to_le_bytes());
    out.push(ext_type);
    out.extend_from_slice(data);
    Ok(())
}

fn build_header(input: &HeaderInput<'_>) -> Result<Vec<u8>, ArchiveError> {
    if input.method.len() != 5 {
        return Err(ArchiveError::InvalidArchive(
            "LHA method id must be 5 bytes".into(),
        ));
    }
    if input.basename.is_empty() {
        return Err(ArchiveError::InvalidArchive("LHA filename is empty".into()));
    }
    let mut header = vec![0u8; 24];
    header[2..7].copy_from_slice(input.method.as_bytes());
    header[7..11].copy_from_slice(&input.comp_size.to_le_bytes());
    header[11..15].copy_from_slice(&input.orig_size.to_le_bytes());
    header[15..19].copy_from_slice(&input.mtime.to_le_bytes());
    header[19] = 0x20;
    header[20] = 2;
    header[21..23].copy_from_slice(&input.crc.to_le_bytes());
    header[23] = b'U';

    let mut ext = Vec::new();
    // Common header: size 5, type 0x00, 2-byte header CRC placeholder.
    ext.extend_from_slice(&5u16.to_le_bytes());
    ext.push(0x00);
    let crc_offset = 24 + ext.len();
    ext.extend_from_slice(&[0u8; 2]);
    push_ext(&mut ext, 0x01, input.basename)?;
    if !input.dirname.is_empty() {
        push_ext(&mut ext, 0x02, input.dirname)?;
    }
    push_ext(&mut ext, 0x50, &(input.mode as u16).to_le_bytes())?;
    let mut ids = [0u8; 4];
    ids[..2].copy_from_slice(&input.gid.to_le_bytes());
    ids[2..].copy_from_slice(&input.uid.to_le_bytes());
    push_ext(&mut ext, 0x51, &ids)?;
    if !input.gname.is_empty() {
        push_ext(&mut ext, 0x52, input.gname.as_bytes())?;
    }
    if !input.uname.is_empty() {
        push_ext(&mut ext, 0x53, input.uname.as_bytes())?;
    }
    push_ext(&mut ext, 0x54, &input.mtime.to_le_bytes())?;
    ext.extend_from_slice(&0u16.to_le_bytes());

    header.extend_from_slice(&ext);
    if header.len() >= MAX_HEADER_SIZE {
        return Err(ArchiveError::InvalidArchive(
            "LHA header exceeds 16-bit size field".into(),
        ));
    }
    // The low byte of the header size doubles as the archive end marker,
    // so avoid a zero low byte by appending one padding byte.
    if (header.len() & 0xff) == 0 {
        header.push(0);
    }
    if header.len() > MAX_HEADER_SIZE {
        return Err(ArchiveError::InvalidArchive(
            "LHA header exceeds 16-bit size field".into(),
        ));
    }
    let header_size = header.len() as u16;
    header[0..2].copy_from_slice(&header_size.to_le_bytes());
    let header_crc = crc16(&header);
    header[crc_offset..crc_offset + 2].copy_from_slice(&header_crc.to_le_bytes());
    Ok(header)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive_core::ArchiveReader;
    use crate::lha::LhaReader;

    fn opts() -> WriteOptions {
        WriteOptions::deterministic().with_mtime(1_700_000_000)
    }

    #[test]
    fn round_trips_stored_entries() {
        let o = opts();
        let mut w = LhaWriter::new();
        w.add_file(&NewEntry::file("a.txt", &o), b"hello", &o)
            .unwrap();
        w.add_file(&NewEntry::file("dir/b.txt", &o), b"world!", &o)
            .unwrap();
        w.add_directory(&NewEntry::directory("dir", &o), &o)
            .unwrap();
        w.add_symlink(&NewEntry::symlink("link", "a.txt", &o), &o)
            .unwrap();
        let bytes = w.finish_bytes().unwrap();
        let mut r = LhaReader::from_bytes(&bytes).unwrap();
        let entries = r.entries().unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["a.txt", "dir/b.txt", "dir", "link"]);
        assert_eq!(r.read_entry(0).unwrap(), b"hello");
        assert_eq!(r.read_entry(1).unwrap(), b"world!");
        assert!(matches!(entries[2].kind, EntryKind::Directory));
        assert!(matches!(&entries[3].kind, EntryKind::Symlink(t) if t == "a.txt"));
        assert_eq!(r.entry_method(0), Some("-lh0-"));
    }

    #[test]
    fn output_is_deterministic() {
        let o = opts();
        let build = || {
            let mut w = LhaWriter::new();
            w.add_file(&NewEntry::file("a.txt", &o), b"hello", &o)
                .unwrap();
            w.add_file(&NewEntry::file("dir/b.txt", &o), b"world!", &o)
                .unwrap();
            w.finish_bytes().unwrap()
        };
        assert_eq!(build(), build());
    }

    #[test]
    fn rejects_bad_names() {
        let o = opts();
        let mut w = LhaWriter::new();
        assert!(w
            .add_file(&NewEntry::file("../escape", &o), b"x", &o)
            .is_err());
        assert!(w
            .add_file(&NewEntry::file("/absolute", &o), b"x", &o)
            .is_err());
        assert!(w.add_file(&NewEntry::file("", &o), b"x", &o).is_err());
    }
}
