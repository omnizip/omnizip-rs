//! XAR writer — deterministic archives: header + zlib-compressed
//! XML TOC + SHA-1 TOC checksum + heap of zlib-compressed file
//! bodies (fixed creation-time from `WriteOptions`, sorted entries).
//!
//! [`XarWriter::with_store_only`] switches every file body to XAR
//! "stored" (`application/octet-stream`, no heap compression) — the
//! encoding macOS `.pkg` installers require for their top-level
//! entries. The TOC itself stays zlib-compressed: XAR mandates a
//! compressed TOC, and the `.pkg` constraint is about the heap
//! entries, not the TOC.
#![forbid(unsafe_code)]

use crate::archive_core::write_options::WriteOptions;
use crate::archive_core::{ArchiveError, ArchiveWriter, EntryKind, NewEntry};
use crate::xar::toc::{self, Toc, TocData, TocEntry};
use crate::xar::{
    zlib_compress, ENCODING_BZIP2, ENCODING_GZIP, ENCODING_LZMA, ENCODING_NONE, ENCODING_XZ,
    HEADER_SIZE, MAGIC,
};
use std::collections::BTreeMap;

/// Heap compression algorithm for XAR file bodies (the `<encoding>`
/// style). Default is the historical zlib/gzip path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum XarCompression {
    Gzip,
    Bzip2,
    Lzma,
    Xz,
    None,
}

/// Builds a deterministic XAR in memory.
pub struct XarWriter {
    files: BTreeMap<String, (NewEntry, Vec<u8>)>,
    dirs: BTreeMap<String, NewEntry>,
    symlinks: BTreeMap<String, (NewEntry, String)>,
    hardlinks: BTreeMap<String, (NewEntry, String)>,
    store_only: bool,
    compression: XarCompression,
}

impl XarWriter {
    #[must_use]
    pub fn new() -> Self {
        Self {
            files: BTreeMap::new(),
            dirs: BTreeMap::new(),
            symlinks: BTreeMap::new(),
            hardlinks: BTreeMap::new(),
            store_only: false,
            compression: XarCompression::Gzip,
        }
    }

    /// Store every file body verbatim (`application/octet-stream`)
    /// instead of zlib-compressing it. Off by default, so the default
    /// output is byte-identical to before this option existed.
    #[must_use]
    pub const fn with_store_only(mut self, store_only: bool) -> Self {
        self.store_only = store_only;
        self
    }

    /// Select the heap encoding for file bodies.
    #[must_use]
    pub const fn with_compression(mut self, compression: XarCompression) -> Self {
        self.compression = compression;
        self
    }

    /// Serialize the archive.
    ///
    /// # Errors
    ///
    /// Compression or XML generation failures.
    pub fn finish_bytes(&mut self, options: &WriteOptions) -> Result<Vec<u8>, ArchiveError> {
        // 1. Heap: the TOC checksum physically occupies heap offset 0
        //    (the <checksum> element's offset refers to it), so file
        //    bodies start at offset 20. The checksum bytes themselves
        //    are emitted between the compressed TOC and the heap.
        let mut heap: Vec<u8> = Vec::new();
        let mut entries: Vec<TocEntry> = Vec::new();
        let mut next_id = 1u64;
        let compression = if self.store_only {
            XarCompression::None
        } else {
            self.compression
        };

        let push_file = |name: &str,
                         body: &[u8],
                         heap: &mut Vec<u8>,
                         entries: &mut Vec<TocEntry>,
                         next_id: &mut u64,
                         mtime: u64,
                         mode: u32| {
            // Stored: plain bytes + octet-stream. Checksums below are
            // computed on `archived`, so they cover exactly these bytes.
            let (archived, encoding): (Vec<u8>, &str) = match compression {
                XarCompression::None => (body.to_vec(), ENCODING_NONE),
                XarCompression::Gzip => (zlib_compress(body)?, ENCODING_GZIP),
                XarCompression::Bzip2 => (
                    crate::bzip2::compress_framed(body, 9)
                        .map_err(|e| ArchiveError::InvalidArchive(format!("xar bzip2: {e}")))?,
                    ENCODING_BZIP2,
                ),
                XarCompression::Lzma => (
                    crate::lzma::lzma_alone_compress(body)
                        .map_err(|e| ArchiveError::InvalidArchive(format!("xar lzma: {e}")))?,
                    ENCODING_LZMA,
                ),
                XarCompression::Xz => (
                    crate::lzma::xz_compress(body)
                        .map_err(|e| ArchiveError::InvalidArchive(format!("xar xz: {e}")))?,
                    ENCODING_XZ,
                ),
            };
            let offset = 20 + heap.len() as u64;
            heap.extend_from_slice(&archived);
            entries.push(TocEntry {
                id: *next_id,
                name: name.to_string(),
                kind: "file".into(),
                mode: Some(mode),
                uid: Some(0),
                gid: Some(0),
                size: Some(body.len() as u64),
                mtime: Some(mtime as f64),
                data: Some(TocData {
                    offset,
                    length: archived.len() as u64,
                    size: body.len() as u64,
                    encoding: encoding.into(),
                    archived_checksum: Some(hex(&crate::crypto::sha1(&archived))),
                    extracted_checksum: Some(hex(&crate::crypto::sha1(body))),
                }),
                link: None,
            });
            *next_id += 1;
            Ok::<(), ArchiveError>(())
        };

        for (name, (_, body)) in &self.files {
            push_file(
                name,
                body,
                &mut heap,
                &mut entries,
                &mut next_id,
                options.mtime,
                0o644,
            )?;
        }
        for (name, (_, target)) in &self.symlinks {
            let archived = target.as_bytes().to_vec();
            let offset = 20 + heap.len() as u64;
            heap.extend_from_slice(&archived);
            entries.push(TocEntry {
                id: next_id,
                name: name.clone(),
                kind: "symlink".into(),
                mode: Some(0o777),
                uid: Some(0),
                gid: Some(0),
                size: Some(archived.len() as u64),
                mtime: Some(options.mtime as f64),
                data: Some(TocData {
                    offset,
                    length: archived.len() as u64,
                    size: archived.len() as u64,
                    encoding: crate::xar::ENCODING_NONE.into(),
                    archived_checksum: Some(hex(&crate::crypto::sha1(&archived))),
                    extracted_checksum: Some(hex(&crate::crypto::sha1(&archived))),
                }),
                link: Some(("symbolic".into(), target.clone())),
            });
            next_id += 1;
        }
        for (name, (_, target)) in &self.hardlinks {
            entries.push(TocEntry {
                id: next_id,
                name: name.clone(),
                kind: "hardlink".into(),
                mode: Some(options.file_mode),
                uid: Some(0),
                gid: Some(0),
                size: Some(0),
                mtime: Some(options.mtime as f64),
                data: None,
                link: Some(("hard".into(), target.clone())),
            });
            next_id += 1;
        }
        // Explicit directories plus every parent implied by a file
        // path — nesting resolves full paths on read.
        let mut dir_names: Vec<String> = self.dirs.keys().cloned().collect();
        for path in self
            .files
            .keys()
            .chain(self.symlinks.keys())
            .chain(self.hardlinks.keys())
        {
            let mut p = path.as_str();
            while let Some(i) = p.rfind('/') {
                p = &p[..i];
                if !dir_names.iter().any(|d| d == p) {
                    dir_names.push(p.to_string());
                }
            }
        }
        dir_names.sort();
        for name in dir_names {
            entries.push(TocEntry {
                id: next_id,
                name: name.clone(),
                kind: "directory".into(),
                mode: Some(0o755),
                uid: Some(0),
                gid: Some(0),
                size: Some(0),
                mtime: Some(options.mtime as f64),
                data: None,
                link: None,
            });
            next_id += 1;
        }
        entries.sort_by(|a, b| a.name.cmp(&b.name));

        // 2. TOC with checksum placeholder, then fix up after
        // serializing (checksum occupies the 20 bytes after the TOC).
        let mut toc = Toc {
            creation_time: options.mtime as f64,
            checksum: ("sha1".into(), 0, 20),
            entries,
        };
        let xml = toc::write_toc(&toc)
            .map_err(|e| ArchiveError::InvalidArchive(format!("xar: TOC write: {e}")))?;
        let compressed = zlib_compress(&xml)?;
        let toc_checksum = crate::crypto::sha1(&compressed);

        // 3. Assemble: header (patched after lengths are known) +
        //    compressed TOC + checksum + heap.
        let mut out = Vec::with_capacity(HEADER_SIZE + compressed.len() + 20 + heap.len());
        out.extend_from_slice(&MAGIC);
        out.extend_from_slice(&(HEADER_SIZE as u16).to_be_bytes());
        out.extend_from_slice(&1u16.to_be_bytes()); // version
        out.extend_from_slice(&(compressed.len() as u64).to_be_bytes());
        out.extend_from_slice(&(xml.len() as u64).to_be_bytes());
        out.extend_from_slice(&1u32.to_be_bytes()); // cksum alg: sha1
        out.extend_from_slice(&compressed);
        out.extend_from_slice(&toc_checksum);
        out.extend_from_slice(&heap);
        let _ = &mut toc;
        Ok(out)
    }
}

impl Default for XarWriter {
    fn default() -> Self {
        Self::new()
    }
}

fn hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(s, "{b:02x}");
    }
    s
}

impl ArchiveWriter for XarWriter {
    fn add_file(
        &mut self,
        entry: &NewEntry,
        data: &[u8],
        _options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        self.files
            .insert(entry.name.clone(), (entry.clone(), data.to_vec()));
        Ok(())
    }

    fn add_directory(
        &mut self,
        entry: &NewEntry,
        _options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        self.dirs.insert(entry.name.clone(), entry.clone());
        Ok(())
    }

    fn add_symlink(
        &mut self,
        entry: &NewEntry,
        _options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        let target = match &entry.kind {
            EntryKind::Symlink(t) => t.clone(),
            _ => {
                return Err(ArchiveError::InvalidArchive(
                    "add_symlink expects a Symlink entry".into(),
                ));
            }
        };
        self.symlinks
            .insert(entry.name.clone(), (entry.clone(), target));
        Ok(())
    }

    fn add_hardlink(
        &mut self,
        entry: &NewEntry,
        _options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        let target = match &entry.kind {
            EntryKind::HardLink(t) => t.clone(),
            _ => {
                return Err(ArchiveError::InvalidArchive(
                    "add_hardlink expects a HardLink entry".into(),
                ));
            }
        };
        self.hardlinks
            .insert(entry.name.clone(), (entry.clone(), target));
        Ok(())
    }

    fn finish(&mut self) -> Result<(), ArchiveError> {
        Ok(())
    }
}

#[allow(clippy::too_many_lines)]
#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive_core::ArchiveReader;
    use crate::xar::reader::XarReader;

    fn build() -> Vec<u8> {
        build_with(false)
    }

    fn build_with(store_only: bool) -> Vec<u8> {
        let opts = WriteOptions::deterministic().with_mtime(1_700_000_000);
        let mut w = XarWriter::new().with_store_only(store_only);
        w.add_directory(&NewEntry::directory("docs", &opts), &opts)
            .unwrap();
        w.add_file(
            &NewEntry::file("docs/readme.txt", &opts),
            b"xar round trip\n".repeat(30).as_slice(),
            &opts,
        )
        .unwrap();
        w.add_symlink(&NewEntry::symlink("docs/link", "readme.txt", &opts), &opts)
            .unwrap();
        w.finish_bytes(&opts).unwrap()
    }

    fn sha1_hex(bytes: &[u8]) -> String {
        hex(&crate::crypto::sha1(bytes))
    }

    #[test]
    fn round_trip() {
        let bytes = build();
        let mut r = XarReader::from_bytes(&bytes).unwrap();
        let entries = r.entries().unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["docs", "docs/link", "docs/readme.txt"]);
        let readme = names.iter().position(|n| *n == "docs/readme.txt").unwrap();
        assert_eq!(
            r.read_entry(readme).unwrap(),
            b"xar round trip\n".repeat(30)
        );
        assert_eq!(entries[1].kind, EntryKind::Symlink("readme.txt".into()));
    }

    #[test]
    fn deterministic() {
        assert_eq!(build(), build());
    }

    /// Baseline recorded before the store-only option landed
    /// (v0.21.117): the default path must stay byte-identical, so a
    /// store flag can never perturb existing archives.
    #[test]
    fn default_output_is_unchanged_by_store_only() {
        let bytes = build();
        assert_eq!(bytes.len(), 581);
        assert_eq!(sha1_hex(&bytes), "553cb09b3cfadf4e229111b87f2b6242a1a3844f");
    }

    #[test]
    fn store_only_marks_every_entry_octet_stream() {
        let bytes = build_with(true);
        let mut r = XarReader::from_bytes(&bytes).unwrap();
        for entry in &r.toc.entries {
            let Some(data) = entry.data.as_ref() else {
                assert_eq!(entry.kind, "directory");
                continue;
            };
            // Files AND symlinks are stored; nothing is compressed at
            // the XAR level.
            assert_eq!(data.encoding, crate::xar::ENCODING_NONE);
            assert_eq!(data.length, data.size, "stored: heap length == size");
        }

        // Stored heap bytes are the plain body, so extraction
        // round-trips byte-identically.
        let entries = r.entries().unwrap();
        let readme = entries
            .iter()
            .position(|e| e.name == "docs/readme.txt")
            .unwrap();
        assert_eq!(
            r.read_entry(readme).unwrap(),
            b"xar round trip\n".repeat(30)
        );
        assert_ne!(sha1_hex(&bytes), sha1_hex(&build()));
    }
}

#[cfg(test)]
mod compression_and_hardlink_tests {
    use super::*;
    use crate::archive_core::security::SecurityPolicy;
    use crate::archive_core::ArchiveReader;
    use crate::xar::reader::XarReader;

    fn build(compression: XarCompression) -> Vec<u8> {
        let opts = WriteOptions::deterministic().with_mtime(1_700_000_000);
        let mut w = XarWriter::new().with_compression(compression);
        let body = b"xar compression/parity payload\n".repeat(200);
        w.add_file(&NewEntry::file("data.txt", &opts), &body, &opts)
            .unwrap();
        w.add_file(&NewEntry::file("target.txt", &opts), b"target body", &opts)
            .unwrap();
        w.add_hardlink(&NewEntry::hardlink("link.txt", "target.txt", &opts), &opts)
            .unwrap();
        w.finish_bytes(&opts).unwrap()
    }

    #[test]
    fn round_trips_all_heap_compressions() {
        for compression in [
            XarCompression::Gzip,
            XarCompression::Bzip2,
            XarCompression::Lzma,
            XarCompression::Xz,
            XarCompression::None,
        ] {
            let bytes = build(compression);
            let mut r = XarReader::from_bytes(&bytes).unwrap();
            let entries = r.entries().unwrap();
            let data_idx = entries.iter().position(|e| e.name == "data.txt").unwrap();
            let target_idx = entries.iter().position(|e| e.name == "target.txt").unwrap();
            let link_idx = entries.iter().position(|e| e.name == "link.txt").unwrap();
            assert_eq!(
                r.read_entry(data_idx).unwrap(),
                b"xar compression/parity payload\n".repeat(200),
                "{compression:?}"
            );
            assert_eq!(r.read_entry(target_idx).unwrap(), b"target body");
            assert_eq!(
                entries[link_idx].kind,
                EntryKind::HardLink("target.txt".into()),
                "{compression:?}"
            );
            assert_eq!(build(compression), bytes, "determinism {compression:?}");
        }
    }

    #[test]
    fn extracts_hardlinks_after_regular_targets() {
        let opts = WriteOptions::deterministic();
        let mut w = XarWriter::new().with_compression(XarCompression::None);
        // The hard link shares no path with the regular target; the
        // duplicate-path guard rejects a second entry named a-link.
        w.add_hardlink(&NewEntry::hardlink("a-link", "z-target", &opts), &opts)
            .unwrap();
        w.add_file(&NewEntry::file("z-target", &opts), b"hard target", &opts)
            .unwrap();
        let bytes = w.finish_bytes(&opts).unwrap();
        let mut r = XarReader::from_bytes(&bytes).unwrap();
        let out = std::env::temp_dir().join(format!("omnizip-xar-hl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&out);
        r.extract_to(&out, &SecurityPolicy::default()).unwrap();
        assert_eq!(std::fs::read(out.join("a-link")).unwrap(), b"hard target");
        assert_eq!(std::fs::read(out.join("z-target")).unwrap(), b"hard target");
        let _ = std::fs::remove_dir_all(&out);
    }
}
