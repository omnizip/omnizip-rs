//! Debian `.deb` package structure — an `ar` archive containing
//! `debian-binary` (format version `2.0`), `control.tar.*` and
//! `data.tar.*` members.
#![forbid(unsafe_code)]

use crate::ar::ArReader;
use crate::archive_core::{ArchiveError, ArchiveReader};

/// Quick structural sniff for a Debian package: an `ar` archive whose
/// first member header names `debian-binary`.
#[must_use]
pub fn is_deb(data: &[u8]) -> bool {
    data.len() >= 8 + 60
        && data.starts_with(crate::ar::MAGIC)
        && data[8..24].trim_ascii_start().starts_with(b"debian-binary")
}

/// Parsed Debian package layout. Payloads stay compressed; callers
/// decompress the control/data tarballs with the matching codec module.
pub struct DebPackage {
    ar: ArReader,
    debian_version: String,
    control_name: String,
    control_compression: String,
    data_name: String,
    data_compression: String,
}

impl DebPackage {
    /// Parse and validate the `ar` structure of a `.deb` package.
    ///
    /// # Errors
    ///
    /// [`ArchiveError::InvalidArchive`] when the archive is not `ar`,
    /// lacks `debian-binary`/`control.tar.*`/`data.tar.*`, repeats a
    /// member role, or carries an unsupported `debian-binary` version.
    pub fn from_bytes(data: &[u8]) -> Result<Self, ArchiveError> {
        let mut ar = ArReader::from_bytes(data)?;
        let entries = ar.entries()?;

        let debian_binary = ar
            .member_bytes("debian-binary")
            .ok_or_else(|| ArchiveError::InvalidArchive("deb missing debian-binary".into()))?;
        let raw_version = std::str::from_utf8(debian_binary)
            .map_err(|e| ArchiveError::InvalidArchive(format!("debian-binary utf-8: {e}")))?;
        let version = raw_version
            .trim_matches(|c: char| c.is_ascii_whitespace() || c == '\0')
            .to_string();
        if version != "2.0" {
            return Err(ArchiveError::InvalidArchive(format!(
                "unsupported debian-binary version '{version}'"
            )));
        }

        let (control_name, control_compression) = find_member(&entries, "control.tar")?;
        let (data_name, data_compression) = find_member(&entries, "data.tar")?;

        Ok(Self {
            ar,
            debian_version: version,
            control_name,
            control_compression,
            data_name,
            data_compression,
        })
    }

    /// Open a `.deb` file from disk.
    ///
    /// # Errors
    ///
    /// IO or archive structure errors.
    pub fn open(path: &std::path::Path) -> Result<Self, ArchiveError> {
        let data = std::fs::read(path).map_err(|e| ArchiveError::io("read", path, e))?;
        Self::from_bytes(&data)
    }

    /// `debian-binary` format version (`2.0`).
    #[must_use]
    pub fn debian_version(&self) -> &str {
        &self.debian_version
    }

    /// Name of the control tarball member (e.g. `control.tar.xz`).
    #[must_use]
    pub fn control_name(&self) -> &str {
        &self.control_name
    }

    /// Name of the data tarball member (e.g. `data.tar.gz`).
    #[must_use]
    pub fn data_name(&self) -> &str {
        &self.data_name
    }

    /// Compression suffix of the control tarball: `none`, `gz`, `xz`,
    /// `zst`, `bz2`, `lzma`, … as encoded in the member suffix.
    #[must_use]
    pub fn control_compression(&self) -> &str {
        &self.control_compression
    }

    /// Compression suffix of the data tarball.
    #[must_use]
    pub fn data_compression(&self) -> &str {
        &self.data_compression
    }

    /// Raw (still compressed) bytes of the `control.tar.*` member.
    ///
    /// # Errors
    ///
    /// [`ArchiveError::InvalidArchive`] if the member is missing.
    pub fn control_bytes(&self) -> Result<Vec<u8>, ArchiveError> {
        self.ar
            .member_bytes(&self.control_name)
            .map(<[u8]>::to_vec)
            .ok_or_else(|| ArchiveError::InvalidArchive("deb missing control tarball".into()))
    }

    /// Raw (still compressed) bytes of the `data.tar.*` member.
    ///
    /// # Errors
    ///
    /// [`ArchiveError::InvalidArchive`] if the member is missing.
    pub fn data_bytes(&self) -> Result<Vec<u8>, ArchiveError> {
        self.ar
            .member_bytes(&self.data_name)
            .map(<[u8]>::to_vec)
            .ok_or_else(|| ArchiveError::InvalidArchive("deb missing data tarball".into()))
    }

    /// The underlying `ar` reader (all members in archive order).
    #[must_use]
    pub fn ar(&self) -> &ArReader {
        &self.ar
    }

    /// Consume the package and return the underlying `ar` reader.
    #[must_use]
    pub fn into_ar(self) -> ArReader {
        self.ar
    }
}

/// Find the unique member with role `prefix` (`control.tar`/`data.tar`)
/// and return its name plus compression suffix (`none` for an
/// uncompressed tarball).
fn find_member(
    entries: &[crate::archive_core::ArchiveEntry],
    prefix: &str,
) -> Result<(String, String), ArchiveError> {
    let mut found: Option<(String, String)> = None;
    for entry in entries {
        let name = entry.name.as_str();
        let suffix = if name == prefix {
            None
        } else if let Some(rest) = name.strip_prefix(prefix) {
            Some(rest.strip_prefix('.').unwrap_or(rest))
        } else {
            continue;
        };
        let compression = match suffix {
            None => "none".to_string(),
            Some(s) if !s.is_empty() => s.to_string(),
            Some(_) => continue,
        };
        if found.is_some() {
            return Err(ArchiveError::InvalidArchive(format!(
                "deb has more than one {prefix} member"
            )));
        }
        found = Some((name.to_string(), compression));
    }
    found.ok_or_else(|| ArchiveError::InvalidArchive(format!("deb missing {prefix} member")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ar::ArWriter;
    use crate::archive_core::WriteOptions;

    fn build_deb(control_name: &str, data_name: &str) -> Vec<u8> {
        let o = WriteOptions::deterministic().with_mtime(1_700_000_000);
        let mut w = ArWriter::new();
        w.add_member("debian-binary", b"2.0\n", &o).unwrap();
        w.add_member(control_name, b"control-tar-bytes", &o)
            .unwrap();
        w.add_member(data_name, b"data-tar-bytes", &o).unwrap();
        w.finish_bytes().unwrap()
    }

    #[test]
    fn parses_deb_layout() {
        let bytes = build_deb("control.tar.gz", "data.tar.xz");
        assert!(is_deb(&bytes));
        let deb = DebPackage::from_bytes(&bytes).unwrap();
        assert_eq!(deb.debian_version(), "2.0");
        assert_eq!(deb.control_name(), "control.tar.gz");
        assert_eq!(deb.control_compression(), "gz");
        assert_eq!(deb.data_name(), "data.tar.xz");
        assert_eq!(deb.data_compression(), "xz");
        assert_eq!(deb.control_bytes().unwrap(), b"control-tar-bytes");
        assert_eq!(deb.data_bytes().unwrap(), b"data-tar-bytes");
    }

    #[test]
    fn accepts_uncompressed_tarballs() {
        let bytes = build_deb("control.tar", "data.tar");
        let deb = DebPackage::from_bytes(&bytes).unwrap();
        assert_eq!(deb.control_compression(), "none");
        assert_eq!(deb.data_compression(), "none");
    }

    #[test]
    fn rejects_missing_or_invalid_members() {
        let o = WriteOptions::deterministic().with_mtime(1_700_000_000);
        let mut w = ArWriter::new();
        w.add_member("debian-binary", b"2.0\n", &o).unwrap();
        w.add_member("data.tar.gz", b"x", &o).unwrap();
        let missing_control = w.finish_bytes().unwrap();
        assert!(DebPackage::from_bytes(&missing_control).is_err());

        let mut w = ArWriter::new();
        w.add_member("debian-binary", b"3.0\n", &o).unwrap();
        w.add_member("control.tar.gz", b"c", &o).unwrap();
        w.add_member("data.tar.gz", b"d", &o).unwrap();
        assert!(DebPackage::from_bytes(&w.finish_bytes().unwrap()).is_err());

        let mut w = ArWriter::new();
        w.add_member("control.tar.gz", b"c", &o).unwrap();
        w.add_member("data.tar.gz", b"d", &o).unwrap();
        assert!(DebPackage::from_bytes(&w.finish_bytes().unwrap()).is_err());

        assert!(!is_deb(b"!<arch>\n"));
        assert!(!is_deb(b"not a deb"));
    }
}
