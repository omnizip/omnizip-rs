//! mtree writer — deterministic BSD mtree manifests.
#![forbid(unsafe_code)]

use super::{format_time, render_spec, MtreeEntry};
use crate::archive_core::{ArchiveError, ArchiveWriter, EntryKind, NewEntry, WriteOptions};
use std::collections::BTreeMap;

/// Builds an mtree manifest from archive-writer calls.
pub struct MtreeWriter {
    entries: Vec<MtreeEntry>,
    finished: bool,
}

impl MtreeWriter {
    #[must_use]
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
            finished: false,
        }
    }

    /// Append a fully formed entry.
    ///
    /// # Errors
    ///
    /// [`ArchiveError::InvalidArchive`] when the writer was finished.
    pub fn add_entry(&mut self, entry: MtreeEntry) -> Result<(), ArchiveError> {
        if self.finished {
            return Err(ArchiveError::InvalidArchive(
                "mtree writer already finished".into(),
            ));
        }
        self.entries.push(entry);
        Ok(())
    }

    /// Render the manifest bytes without consuming the writer.
    #[must_use]
    pub fn as_bytes(&self) -> Vec<u8> {
        render_spec(&self.entries).into_bytes()
    }

    /// Finish the writer.
    ///
    /// # Errors
    ///
    /// Never fails today; mirrors the [`ArchiveWriter`] contract.
    pub fn finish(&mut self) -> Result<(), ArchiveError> {
        self.finished = true;
        Ok(())
    }

    /// Finish and return the manifest bytes.
    ///
    /// # Errors
    ///
    /// Propagates validation errors from earlier calls.
    pub fn finish_bytes(&mut self) -> Result<Vec<u8>, ArchiveError> {
        self.finish()?;
        Ok(self.as_bytes())
    }
}

impl Default for MtreeWriter {
    fn default() -> Self {
        Self::new()
    }
}

fn base_fields(entry: &NewEntry, options: &WriteOptions, kind: &str) -> BTreeMap<String, String> {
    let mtime = if options.mtime == 0 {
        entry.mtime
    } else {
        options.mtime
    };
    let mode = entry.mode & 0o7777;
    let mut fields = BTreeMap::new();
    fields.insert("type".into(), kind.into());
    fields.insert("mode".into(), format!("{mode:04o}"));
    fields.insert("uid".into(), entry.uid.to_string());
    fields.insert("gid".into(), entry.gid.to_string());
    if !entry.uname.is_empty() {
        fields.insert("uname".into(), entry.uname.clone());
    }
    if !entry.gname.is_empty() {
        fields.insert("gname".into(), entry.gname.clone());
    }
    fields.insert("time".into(), format_time(mtime, 0));
    fields
}

fn hex_bytes(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn normalize_writer_path(name: &str) -> Result<String, ArchiveError> {
    if name.is_empty() {
        return Err(ArchiveError::InvalidArchive(
            "mtree entry name is empty".into(),
        ));
    }
    if name.contains('\0') {
        return Err(ArchiveError::InvalidArchive(
            "mtree entry name contains NUL".into(),
        ));
    }
    let trimmed = name.trim_start_matches("./");
    let path = if trimmed.is_empty() || trimmed == "." {
        ".".to_string()
    } else {
        trimmed.trim_end_matches('/').to_string()
    };
    if path
        .split('/')
        .any(|component| component == ".." || component.contains('\\'))
    {
        return Err(ArchiveError::InvalidArchive(format!(
            "invalid mtree entry name '{name}'"
        )));
    }
    Ok(path)
}

impl ArchiveWriter for MtreeWriter {
    fn add_file(
        &mut self,
        entry: &NewEntry,
        data: &[u8],
        options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        if self.finished {
            return Err(ArchiveError::InvalidArchive(
                "mtree writer already finished".into(),
            ));
        }
        let path = normalize_writer_path(&entry.name)?;
        let mut fields = base_fields(entry, options, "file");
        fields.insert("size".into(), data.len().to_string());
        fields.insert(
            "sha256digest".into(),
            hex_bytes(&crate::crypto::sha256(data)),
        );
        self.entries.push(MtreeEntry { path, fields });
        Ok(())
    }

    fn add_directory(
        &mut self,
        entry: &NewEntry,
        options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        if self.finished {
            return Err(ArchiveError::InvalidArchive(
                "mtree writer already finished".into(),
            ));
        }
        let path = normalize_writer_path(&entry.name)?;
        let fields = base_fields(entry, options, "dir");
        self.entries.push(MtreeEntry { path, fields });
        Ok(())
    }

    fn add_symlink(
        &mut self,
        entry: &NewEntry,
        options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        if self.finished {
            return Err(ArchiveError::InvalidArchive(
                "mtree writer already finished".into(),
            ));
        }
        let target = match &entry.kind {
            EntryKind::Symlink(target) => target.clone(),
            _ => {
                return Err(ArchiveError::InvalidArchive(
                    "add_symlink expects EntryKind::Symlink".into(),
                ));
            }
        };
        let path = normalize_writer_path(&entry.name)?;
        let mut fields = base_fields(entry, options, "link");
        fields.insert("link".into(), target);
        self.entries.push(MtreeEntry { path, fields });
        Ok(())
    }

    fn finish(&mut self) -> Result<(), ArchiveError> {
        MtreeWriter::finish(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts() -> WriteOptions {
        WriteOptions::deterministic().with_mtime(1_700_000_000)
    }

    #[test]
    fn writes_parseable_manifest() {
        let o = opts();
        let mut w = MtreeWriter::new();
        w.add_file(&NewEntry::file("a.txt", &o), b"hello", &o)
            .unwrap();
        w.add_directory(&NewEntry::directory("d", &o), &o).unwrap();
        w.add_symlink(&NewEntry::symlink("link", "a.txt", &o), &o)
            .unwrap();
        let bytes = w.finish_bytes().unwrap();
        let text = String::from_utf8(bytes.clone()).unwrap();
        assert!(text.starts_with("#mtree\n"));
        assert!(text.contains("./a.txt "));
        assert!(text.contains("type=file"));
        assert!(text.contains("size=5"));
        assert!(text.contains("sha256digest="));
        assert!(text.contains("./d type=dir"));
        assert!(text.contains("./link "));
        assert!(text.contains("type=link"));
        assert!(text.contains("link=a.txt"));

        let spec = crate::mtree::MtreeSpec::from_bytes(&bytes).unwrap();
        assert_eq!(spec.entries().len(), 3);
        assert_eq!(spec.entries()[0].path, "a.txt");
        assert_eq!(spec.entries()[1].get("type"), Some("dir"));
        assert_eq!(spec.entries()[2].get("link"), Some("a.txt"));

        let mut w2 = MtreeWriter::new();
        w2.add_file(&NewEntry::file("x", &o), b"x", &o).unwrap();
        let _ = w2.finish();
        assert!(w2.add_file(&NewEntry::file("y", &o), b"y", &o).is_err());
    }
}
