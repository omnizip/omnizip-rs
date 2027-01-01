//! mtree verification — compare manifest entries with a filesystem tree.
#![forbid(unsafe_code)]

use super::{parse_mode, parse_time, MtreeSpec};
use crate::archive_core::ArchiveError;
use std::path::{Component, Path};
use std::time::UNIX_EPOCH;

/// One mismatch between a manifest entry and the filesystem.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mismatch {
    pub path: String,
    pub field: String,
    pub expected: String,
    pub actual: Option<String>,
}

/// Result of verifying a manifest.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VerifyReport {
    /// Number of manifest entries examined.
    pub checked: usize,
    /// Mismatches found (empty means the tree matches).
    pub mismatches: Vec<Mismatch>,
    /// Checks that could not be performed (unsupported mode/digest,
    /// optional missing files, …).
    pub skipped: Vec<String>,
}

impl VerifyReport {
    /// Whether no mismatches were found.
    #[must_use]
    pub fn is_ok(&self) -> bool {
        self.mismatches.is_empty()
    }
}

impl MtreeSpec {
    /// Verify every entry under `root`.
    ///
    /// Paths are interpreted relative to `root`; entries whose paths
    /// contain absolute or `..` components are rejected. Checks cover
    /// existence, type, octal `mode`, `size`, symlink `link`, `uid`,
    /// `gid`, modification-time seconds, and `md5`/`sha1`/`sha256`/
    /// `sha384`/`sha512`/`cksum` digests. Symbolic modes, `rmd160` and
    /// `uname`/`gname` are not resolved.
    ///
    /// # Errors
    ///
    /// [`ArchiveError::Security`] for an unsafe entry path, or
    /// [`ArchiveError::Io`] when metadata cannot be read for a reason
    /// other than not-found (missing paths are reported as mismatches
    /// unless the entry is `optional`).
    pub fn verify(&self, root: &Path) -> Result<VerifyReport, ArchiveError> {
        let mut report = VerifyReport::default();
        for entry in &self.entries {
            validate_entry_path(&entry.path)?;
            report.checked += 1;
            let path = if entry.path == "." {
                root.to_path_buf()
            } else {
                root.join(&entry.path)
            };
            let metadata = match std::fs::symlink_metadata(&path) {
                Ok(metadata) => metadata,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    if entry.is_optional() {
                        report
                            .skipped
                            .push(format!("{}: optional entry is missing", entry.path));
                    } else {
                        report.mismatches.push(Mismatch {
                            path: entry.path.clone(),
                            field: "missing".into(),
                            expected: "exists".into(),
                            actual: None,
                        });
                    }
                    continue;
                }
                Err(e) => return Err(ArchiveError::io("lstat", &path, e)),
            };
            if entry.is_nochange() {
                continue;
            }
            let expected_type = entry.entry_type().unwrap_or("file");
            let actual_type = detect_type(&metadata);
            if expected_type != actual_type {
                report.mismatches.push(Mismatch {
                    path: entry.path.clone(),
                    field: "type".into(),
                    expected: expected_type.to_string(),
                    actual: Some(actual_type.to_string()),
                });
                continue;
            }

            verify_mode(entry, &metadata, expected_type, &mut report);
            verify_ids(entry, &metadata, &mut report);
            verify_size(entry, &metadata, expected_type, &path, &mut report);
            verify_link(entry, &path, &mut report);
            verify_time(entry, &metadata, &mut report);
            verify_digests(entry, expected_type, &path, &mut report)?;
        }
        Ok(report)
    }
}

/// Reject absolute or parent-traversing entry paths (defence in depth for
/// manifests constructed through the public API rather than the parser).
fn validate_entry_path(path: &str) -> Result<(), ArchiveError> {
    if path.is_empty() {
        return Err(ArchiveError::InvalidArchive(
            "mtree entry has an empty path".into(),
        ));
    }
    if path == "." {
        return Ok(());
    }
    let candidate = Path::new(path);
    if candidate.is_absolute() {
        return Err(ArchiveError::Security(format!(
            "absolute mtree entry path not allowed: {path}"
        )));
    }
    for component in candidate.components() {
        match component {
            Component::Normal(_) | Component::CurDir => {}
            _ => {
                return Err(ArchiveError::Security(format!(
                    "mtree entry path escapes root: {path}"
                )));
            }
        }
    }
    Ok(())
}

fn detect_type(metadata: &std::fs::Metadata) -> &'static str {
    let ft = metadata.file_type();
    if ft.is_symlink() {
        "link"
    } else if ft.is_dir() {
        "dir"
    } else if ft.is_file() {
        "file"
    } else {
        #[cfg(unix)]
        {
            use std::os::unix::fs::FileTypeExt;
            if ft.is_fifo() {
                "fifo"
            } else if ft.is_socket() {
                "socket"
            } else if ft.is_block_device() {
                "block"
            } else if ft.is_char_device() {
                "char"
            } else {
                "other"
            }
        }
        #[cfg(not(unix))]
        {
            "other"
        }
    }
}

fn verify_mode(
    entry: &super::MtreeEntry,
    metadata: &std::fs::Metadata,
    expected_type: &str,
    report: &mut VerifyReport,
) {
    let Some(raw) = entry.get("mode") else {
        return;
    };
    if expected_type == "link" {
        // Symlink permission bits are platform-defined and ignored by
        // most systems; BSD mtree records whatever lstat reported.
        return;
    }
    let Some(expected) = parse_mode(raw) else {
        report.skipped.push(format!(
            "{}: symbolic or non-octal mode '{raw}' not checked",
            entry.path
        ));
        return;
    };
    let expected = expected & 0o7777;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let actual = metadata.permissions().mode() & 0o7777;
        if actual != expected {
            report.mismatches.push(Mismatch {
                path: entry.path.clone(),
                field: "mode".into(),
                expected: format!("{expected:04o}"),
                actual: Some(format!("{actual:04o}")),
            });
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (metadata, expected);
        report
            .skipped
            .push(format!("{}: mode not checked on this platform", entry.path));
    }
}

fn verify_ids(entry: &super::MtreeEntry, metadata: &std::fs::Metadata, report: &mut VerifyReport) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let Some(raw) = entry.get("uid") {
            match raw.parse::<u32>() {
                Ok(expected) if expected == metadata.uid() => {}
                Ok(expected) => report.mismatches.push(Mismatch {
                    path: entry.path.clone(),
                    field: "uid".into(),
                    expected: expected.to_string(),
                    actual: Some(metadata.uid().to_string()),
                }),
                Err(_) => report
                    .skipped
                    .push(format!("{}: invalid uid '{raw}' not checked", entry.path)),
            }
        }
        if let Some(raw) = entry.get("gid") {
            match raw.parse::<u32>() {
                Ok(expected) if expected == metadata.gid() => {}
                Ok(expected) => report.mismatches.push(Mismatch {
                    path: entry.path.clone(),
                    field: "gid".into(),
                    expected: expected.to_string(),
                    actual: Some(metadata.gid().to_string()),
                }),
                Err(_) => report
                    .skipped
                    .push(format!("{}: invalid gid '{raw}' not checked", entry.path)),
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (entry, metadata, report);
    }
}

fn verify_size(
    entry: &super::MtreeEntry,
    metadata: &std::fs::Metadata,
    expected_type: &str,
    path: &Path,
    report: &mut VerifyReport,
) {
    let Some(raw) = entry.get("size") else {
        return;
    };
    let Ok(expected) = raw.parse::<u64>() else {
        report
            .skipped
            .push(format!("{}: invalid size '{raw}' not checked", entry.path));
        return;
    };
    let actual = match expected_type {
        "file" | "dir" => Some(metadata.len()),
        "link" => std::fs::read_link(path)
            .ok()
            .map(|target| link_len(&target)),
        _ => None,
    };
    if let Some(actual) = actual {
        if actual != expected {
            report.mismatches.push(Mismatch {
                path: entry.path.clone(),
                field: "size".into(),
                expected: expected.to_string(),
                actual: Some(actual.to_string()),
            });
        }
    }
}

#[cfg(unix)]
fn link_len(target: &Path) -> u64 {
    use std::os::unix::ffi::OsStrExt;
    target.as_os_str().as_bytes().len() as u64
}

#[cfg(not(unix))]
fn link_len(target: &Path) -> u64 {
    target.to_string_lossy().as_bytes().len() as u64
}

fn verify_link(entry: &super::MtreeEntry, path: &Path, report: &mut VerifyReport) {
    let Some(expected) = entry.get("link") else {
        return;
    };
    match std::fs::read_link(path) {
        Ok(target) => {
            let actual = target.to_string_lossy();
            if actual != expected {
                report.mismatches.push(Mismatch {
                    path: entry.path.clone(),
                    field: "link".into(),
                    expected: expected.to_string(),
                    actual: Some(actual.into_owned()),
                });
            }
        }
        Err(_) => report.mismatches.push(Mismatch {
            path: entry.path.clone(),
            field: "link".into(),
            expected: expected.to_string(),
            actual: None,
        }),
    }
}

fn verify_time(entry: &super::MtreeEntry, metadata: &std::fs::Metadata, report: &mut VerifyReport) {
    let Some(raw) = entry.get("time") else {
        return;
    };
    let Some((expected_sec, _nanos)) = parse_time(raw) else {
        report
            .skipped
            .push(format!("{}: invalid time '{raw}' not checked", entry.path));
        return;
    };
    let actual = metadata.modified().ok().map(system_time_seconds);
    match actual {
        Some(actual) if actual == expected_sec => {}
        Some(actual) => report.mismatches.push(Mismatch {
            path: entry.path.clone(),
            field: "time".into(),
            expected: expected_sec.to_string(),
            actual: Some(actual.to_string()),
        }),
        None => report.mismatches.push(Mismatch {
            path: entry.path.clone(),
            field: "time".into(),
            expected: expected_sec.to_string(),
            actual: None,
        }),
    }
}

fn system_time_seconds(time: std::time::SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_secs()).unwrap_or(i64::MAX),
        Err(err) => -i64::try_from(err.duration().as_secs()).unwrap_or(i64::MAX),
    }
}

fn is_digest_key(key: &str) -> bool {
    matches!(
        key,
        "md5"
            | "md5digest"
            | "sha1"
            | "sha1digest"
            | "sha256"
            | "sha256digest"
            | "sha384"
            | "sha384digest"
            | "sha512"
            | "sha512digest"
            | "rmd160"
            | "rmd160digest"
            | "ripemd160digest"
            | "cksum"
    )
}

fn verify_digests(
    entry: &super::MtreeEntry,
    expected_type: &str,
    path: &Path,
    report: &mut VerifyReport,
) -> Result<(), ArchiveError> {
    let keys: Vec<(&String, &String)> = entry
        .fields
        .iter()
        .filter(|(key, _)| is_digest_key(key))
        .collect();
    if keys.is_empty() {
        return Ok(());
    }
    if expected_type != "file" {
        for (key, _) in keys {
            report.skipped.push(format!(
                "{}: digest '{key}' on non-regular entry not checked",
                entry.path
            ));
        }
        return Ok(());
    }
    let data = std::fs::read(path).map_err(|e| ArchiveError::io("read", path, e))?;
    for (key, expected) in keys {
        match compute_digest(key, &data) {
            Some(actual) => {
                if !actual.eq_ignore_ascii_case(expected.trim()) {
                    report.mismatches.push(Mismatch {
                        path: entry.path.clone(),
                        field: key.clone(),
                        expected: expected.trim().to_string(),
                        actual: Some(actual),
                    });
                }
            }
            None => report.skipped.push(format!(
                "{}: unsupported digest keyword '{key}' not checked",
                entry.path
            )),
        }
    }
    Ok(())
}

fn compute_digest(key: &str, data: &[u8]) -> Option<String> {
    match key {
        "md5" | "md5digest" => Some(hex(&crate::crypto::md5(data))),
        "sha1" | "sha1digest" => Some(hex(&crate::crypto::sha1(data))),
        "sha256" | "sha256digest" => Some(hex(&crate::crypto::sha256(data))),
        "sha384" | "sha384digest" => {
            use digest::Digest as _;
            Some(hex(sha2::Sha384::digest(data).as_slice()))
        }
        "sha512" | "sha512digest" => {
            use digest::Digest as _;
            Some(hex(sha2::Sha512::digest(data).as_slice()))
        }
        "cksum" => Some(posix_cksum(data).to_string()),
        _ => None,
    }
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// POSIX `cksum(1)` CRC (polynomial 0x04C11DB7, MSB-first, zero init,
/// file length bytes appended, final complement).
fn posix_cksum(data: &[u8]) -> u32 {
    let mut table = [0u32; 256];
    for (i, slot) in table.iter_mut().enumerate() {
        let mut crc = (i as u32) << 24;
        for _ in 0..8 {
            crc = if crc & 0x8000_0000 != 0 {
                (crc << 1) ^ 0x04C1_1DB7
            } else {
                crc << 1
            };
        }
        *slot = crc;
    }
    let mut crc = 0u32;
    for &byte in data {
        let index = (((crc >> 24) as u8) ^ byte) as usize;
        crc = (crc << 8) ^ table[index];
    }
    let mut length = data.len() as u64;
    while length != 0 {
        let index = (((crc >> 24) as u8) ^ (length as u8)) as usize;
        crc = (crc << 8) ^ table[index];
        length >>= 8;
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mtree::MtreeEntry;
    use crate::mtree::MtreeSpec;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, SystemTime};

    struct TempDir {
        path: std::path::PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "omnizip-mtree-{}-{}-{tag}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::SeqCst)
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn verifies_files_dirs_and_links() {
        let dir = TempDir::new("verify");
        std::fs::write(dir.path.join("a.txt"), b"hello").unwrap();
        std::fs::create_dir(dir.path.join("d")).unwrap();
        std::fs::write(dir.path.join("d/b.txt"), b"abc").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("a.txt", dir.path.join("link")).unwrap();

        let sha256 = hex(&crate::crypto::sha256(b"hello"));
        let link_entry = if cfg!(unix) {
            "./link type=link link=a.txt\n"
        } else {
            ""
        };
        let spec_text = format!(
            "#mtree\n\
             ./a.txt type=file mode=0644 size=5 sha256digest={sha256}\n\
             ./d type=dir\n\
             ./d/b.txt type=file size=3\n{link_entry}"
        );
        let spec = MtreeSpec::from_bytes(spec_text.as_bytes()).unwrap();
        let report = spec.verify(&dir.path).unwrap();
        assert!(report.is_ok(), "mismatches: {:?}", report.mismatches);
        assert_eq!(report.checked, if cfg!(unix) { 4 } else { 3 });

        // Corrupt the file and confirm mismatches are reported.
        std::fs::write(dir.path.join("a.txt"), b"world!").unwrap();
        let report = spec.verify(&dir.path).unwrap();
        assert!(!report.is_ok());
        assert!(report.mismatches.iter().any(|m| m.field == "size"));
        assert!(report.mismatches.iter().any(|m| m.field == "sha256digest"));
    }

    #[test]
    fn verifies_mode_time_and_missing_optional() {
        let dir = TempDir::new("mode");
        let file_path = dir.path.join("x.txt");
        std::fs::write(&file_path, b"x").unwrap();
        let mtime = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        std::fs::File::options()
            .write(true)
            .open(&file_path)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&file_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let spec = MtreeSpec::from_bytes(
            b"#mtree\n\
              ./x.txt type=file size=1 time=1700000000.0 mode=0600\n\
              ./missing type=file optional\n",
        )
        .unwrap_or_else(|e| panic!("parse: {e}"));
        let report = spec.verify(&dir.path).unwrap();
        assert!(report.is_ok(), "mismatches: {:?}", report.mismatches);
        assert!(report
            .skipped
            .iter()
            .any(|s| s.contains("optional entry is missing")));

        // Wrong mode/time reported.
        let bad = MtreeSpec::from_bytes(b"#mtree\n./x.txt type=file time=1600000000.0 mode=0644\n")
            .unwrap();
        let report = bad.verify(&dir.path).unwrap();
        #[cfg(unix)]
        assert!(report.mismatches.iter().any(|m| m.field == "mode"));
        assert!(report.mismatches.iter().any(|m| m.field == "time"));
    }

    #[test]
    fn digest_vectors_match_known_values() {
        // "abc" digests.
        let data = b"abc";
        assert_eq!(
            compute_digest("md5", data).unwrap(),
            "900150983cd24fb0d6963f7d28e17f72"
        );
        assert_eq!(
            compute_digest("sha1", data).unwrap(),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(
            compute_digest("sha256", data).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            compute_digest("sha384", data).unwrap(),
            "cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed8086072ba1e7cc2358baeca134c825a7"
        );
        assert_eq!(
            compute_digest("sha512", data).unwrap(),
            "ddaf35a193617abacc417349ae20413112e6fa4e89a97ea20a9eeee64b55d39a2192992a274fc1a836ba3c23a3feebbd454d4423643ce80e2a9ac94fa54ca49f"
        );
        // POSIX cksum for "123456789".
        assert_eq!(posix_cksum(b"123456789"), 930_766_865);
        assert_eq!(compute_digest("rmd160", data), None);
    }

    #[test]
    fn rejects_unsafe_constructed_paths() {
        let dir = TempDir::new("unsafe");
        let mut spec = MtreeSpec::new();
        let mut entry = MtreeEntry::new("../escape");
        entry.set("type", "file");
        spec.push(entry);
        assert!(matches!(
            spec.verify(&dir.path),
            Err(ArchiveError::Security(_))
        ));
    }
}
