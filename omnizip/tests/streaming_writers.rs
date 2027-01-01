#![cfg(all(feature = "archive_core", feature = "zip", feature = "tar"))]
//! Bounded-memory streaming writers for TAR and ZIP.
//!
//! Covers:
//! - byte-identical output to the in-memory `TarWriter` / `ZipWriter`
//!   for equivalent calls (Store and Deflate, per-entry methods,
//!   directories, symlinks, hard links, GNU long names);
//! - round-trips through the existing `TarReader` / `TarStreamReader`
//!   and `ZipReader` / `ZipStreamReader`;
//! - incremental writes to a file (bytes hit the sink before `finish`,
//!   with no central directory / trailer until `finish`);
//! - deterministic bytes (double create), package/mimetype order and
//!   package validation;
//! - failure cleanup: truncated/erroring input streams poison the
//!   writer, `finish` refuses to make the partial output look valid, and
//!   sink write failures surface;
//! - Python `tarfile` / `zipfile` interop and optional `bsdtar` / `7zz`
//!   listing/tests.

use omnizip::archive_core::{
    ArchiveError, ArchiveReader, ArchiveWriter, EntryKind, NewEntry, WriteOptions,
};
use omnizip::tar::{TarReader, TarStreamReader, TarStreamWriter, TarWriter};
use omnizip::zip::{
    ZipMethod, ZipReader, ZipStreamReader, ZipStreamWriter, ZipWriter, EPUB_MIMETYPE,
};
use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

const EPUB_CONTAINER: &[u8] = br#"<?xml version="1.0"?><container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#;
const EPUB_OPF: &[u8] = br#"<?xml version="1.0" encoding="UTF-8"?><package xmlns="http://www.idpf.org/2007/opf" version="3.0"><metadata/></package>"#;

fn opts() -> WriteOptions {
    WriteOptions::deterministic().with_mtime(1_700_000_000)
}

fn binary_payload(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

fn text_payload() -> Vec<u8> {
    let mut out = Vec::new();
    for i in 0..1500 {
        out.extend_from_slice(
            format!("record {i:04}: streaming archive writer bounded memory determinism\n")
                .as_bytes(),
        );
    }
    out
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "omnizip-stream-writers-{}-{}-{tag}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&path).expect("temp dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn tool_available(tool: &str) -> bool {
    Command::new(tool)
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok()
}

/// Reads at most `max` bytes per call to exercise arbitrary streaming
/// chunk boundaries.
struct ChunkedReader<'a> {
    data: &'a [u8],
    pos: usize,
    max: usize,
}

impl<'a> ChunkedReader<'a> {
    fn new(data: &'a [u8], max: usize) -> Self {
        Self {
            data,
            pos: 0,
            max: max.max(1),
        }
    }
}

impl Read for ChunkedReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let remaining = self.data.len() - self.pos;
        if remaining == 0 || buf.is_empty() {
            return Ok(0);
        }
        let n = remaining.min(buf.len()).min(self.max);
        buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

/// Yields `ok_bytes` then fails with an IO error.
struct FailingReader {
    remaining_ok: usize,
}

impl Read for FailingReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.remaining_ok == 0 {
            return Err(io::Error::other("simulated read failure"));
        }
        let n = self.remaining_ok.min(buf.len());
        buf[..n].fill(b'a');
        self.remaining_ok -= n;
        Ok(n)
    }
}

/// Sink that fails writes once `limit` bytes have been accepted.
struct FailingSink {
    pos: u64,
    limit: u64,
}

impl FailingSink {
    fn new(limit: u64) -> Self {
        Self { pos: 0, limit }
    }
}

impl Write for FailingSink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.pos >= self.limit {
            return Err(io::Error::other("simulated sink failure"));
        }
        let n = ((self.limit - self.pos) as usize).min(buf.len());
        self.pos += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Seek for FailingSink {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let next = match pos {
            SeekFrom::Start(p) => i64::try_from(p).map_err(|_| io::Error::other("overflow"))?,
            SeekFrom::Current(d) => {
                i64::try_from(self.pos).map_err(|_| io::Error::other("overflow"))? + d
            }
            SeekFrom::End(d) => {
                i64::try_from(self.limit).map_err(|_| io::Error::other("overflow"))? + d
            }
        };
        if next < 0 {
            return Err(io::Error::other("negative seek"));
        }
        self.pos = next as u64;
        Ok(self.pos)
    }
}

// ---------------------------------------------------------------------
// TAR
// ---------------------------------------------------------------------

fn long_tar_name() -> String {
    format!("{}/deep.txt", "segment".repeat(40))
}

fn tar_entries(w: &mut impl ArchiveWriter, o: &WriteOptions) {
    let long_name = long_tar_name();
    w.add_directory(&NewEntry::directory("dir", o), o).unwrap();
    w.add_file(
        &NewEntry::file("dir/hello.txt", o),
        b"hello streaming tar",
        o,
    )
    .unwrap();
    w.add_file(
        &NewEntry::file("dir/data.bin", o),
        &binary_payload(20_000),
        o,
    )
    .unwrap();
    w.add_file(&NewEntry::file(long_name.as_str(), o), b"long-name-body", o)
        .unwrap();
    w.add_symlink(&NewEntry::symlink("dir/link", "hello.txt", o), o)
        .unwrap();
    w.add_hardlink(&NewEntry::hardlink("dir/hard", "dir/hello.txt", o), o)
        .unwrap();
}

fn build_tar_in_memory() -> Vec<u8> {
    let o = opts();
    let mut w = TarWriter::new();
    tar_entries(&mut w, &o);
    w.finish_bytes().unwrap()
}

fn build_tar_stream() -> Vec<u8> {
    let o = opts();
    let mut w = TarStreamWriter::new(Cursor::new(Vec::new()));
    tar_entries(&mut w, &o);
    w.finish().unwrap();
    w.into_inner().into_inner()
}

#[test]
fn tar_stream_writer_matches_tarwriter_and_readers() {
    let expected = build_tar_in_memory();
    let streamed = build_tar_stream();
    assert_eq!(streamed, expected, "streamed TAR must be byte-identical");

    let again = build_tar_stream();
    assert_eq!(streamed, again, "streamed TAR must be deterministic");

    let mut r = TarReader::from_bytes(&streamed).unwrap();
    let entries = r.entries().unwrap();
    let long_name = long_tar_name();
    assert_eq!(
        entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
        vec![
            "dir/",
            "dir/hello.txt",
            "dir/data.bin",
            long_name.as_str(),
            "dir/link",
            "dir/hard",
        ]
    );
    assert_eq!(entries[0].kind, EntryKind::Directory);
    assert_eq!(entries[4].kind, EntryKind::Symlink("hello.txt".into()));
    assert_eq!(entries[5].kind, EntryKind::HardLink("dir/hello.txt".into()));
    assert_eq!(entries[1].mtime, Some(1_700_000_000));
    assert_eq!(r.read_entry(1).unwrap(), b"hello streaming tar");
    assert_eq!(r.read_entry(2).unwrap(), binary_payload(20_000));
    assert_eq!(r.read_entry(3).unwrap(), b"long-name-body");

    // Sequential reader agrees with the in-memory reader.
    let mut sr = TarStreamReader::new(Cursor::new(&streamed));
    let mut got: Vec<(String, Vec<u8>)> = Vec::new();
    while let Some(entry) = sr.next_entry().unwrap() {
        let mut body = Vec::new();
        sr.read_to_end(&mut body).unwrap();
        got.push((entry.name, body));
    }
    assert_eq!(got.len(), entries.len());
    for (i, (name, body)) in got.iter().enumerate() {
        assert_eq!(name, &entries[i].name);
        if entries[i].kind == EntryKind::Regular {
            assert_eq!(body, &r.read_entry(i).unwrap(), "body of {name}");
        } else {
            assert!(body.is_empty(), "non-regular entry {name} has a body");
        }
    }
}

#[test]
fn tar_stream_writer_file_is_incremental_and_interops_with_tools() {
    let dir = TempDir::new("tar-file");
    let path = dir.path().join("stream.tar");
    let o = opts();
    let payload = binary_payload(64 * 1024);
    {
        let mut w = TarStreamWriter::create(&path).unwrap();
        w.add_directory(&NewEntry::directory("dir", &o), &o)
            .unwrap();
        w.add_file(
            &NewEntry::file("dir/hello.txt", &o),
            b"hello from stream\n",
            &o,
        )
        .unwrap();
        let mut src = ChunkedReader::new(&payload, 3_333);
        w.add_file_stream(
            &NewEntry::file("dir/data.bin", &o),
            payload.len() as u64,
            &mut src,
            &o,
        )
        .unwrap();
        w.add_symlink(&NewEntry::symlink("dir/link", "hello.txt", &o), &o)
            .unwrap();
        w.add_hardlink(&NewEntry::hardlink("dir/hard", "dir/hello.txt", &o), &o)
            .unwrap();

        // The entry data is already on disk before finish; only the
        // archive trailer is still missing.
        let on_disk = std::fs::metadata(&path).unwrap().len();
        assert!(
            on_disk >= (512 + payload.len() as u64),
            "TAR data not written incrementally: {on_disk} bytes on disk"
        );
        w.finish().unwrap();
        assert!(std::fs::metadata(&path).unwrap().len() > on_disk);
    }

    let bytes = std::fs::read(&path).unwrap();
    let mut r = TarReader::from_bytes(&bytes).unwrap();
    assert_eq!(r.read_entry(1).unwrap(), b"hello from stream\n");
    assert_eq!(r.read_entry(2).unwrap(), payload);

    if tool_available("python3") {
        let script = r#"
import sys, tarfile
path, data_len = sys.argv[1], int(sys.argv[2])
expected = sys.argv[3:]
with tarfile.open(path, "r:") as tf:
    members = {m.name.rstrip("/"): m for m in tf.getmembers()}
    for name in expected:
        assert name in members, (sorted(members), name)
    assert tf.extractfile("dir/hello.txt").read() == b"hello from stream\n"
    want = bytes(i % 251 for i in range(data_len))
    assert tf.extractfile("dir/data.bin").read() == want
    link = members["dir/link"]
    assert link.issym(), link.type
    assert link.linkname == "hello.txt", link.linkname
    hard = members["dir/hard"]
    assert hard.islnk(), hard.type
    assert hard.linkname == "dir/hello.txt", hard.linkname
"#;
        let output = Command::new("python3")
            .arg("-I")
            .arg("-c")
            .arg(script)
            .arg(&path)
            .arg(payload.len().to_string())
            .arg("dir/hello.txt")
            .arg("dir/data.bin")
            .arg("dir/link")
            .arg("dir/hard")
            .output()
            .expect("run python3");
        assert!(
            output.status.success(),
            "python tarfile rejected streamed TAR: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    } else {
        eprintln!("skip: python3 not installed");
    }

    if tool_available("bsdtar") {
        let output = Command::new("bsdtar")
            .arg("-tf")
            .arg(&path)
            .output()
            .expect("run bsdtar");
        assert!(
            output.status.success(),
            "bsdtar rejected streamed TAR: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let listing = String::from_utf8_lossy(&output.stdout);
        assert!(listing.contains("dir/hello.txt"), "{listing}");
    } else {
        eprintln!("skip: bsdtar not installed");
    }

    if tool_available("7zz") {
        let status = Command::new("7zz")
            .arg("t")
            .arg(&path)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("run 7zz");
        assert!(status.success(), "7zz rejected streamed TAR");
    } else {
        eprintln!("skip: 7zz not installed");
    }
}

#[test]
fn tar_stream_file_stream_exact_size_short_and_failing_inputs() {
    let o = opts();
    let data = binary_payload(1000);
    let mut with_tail = data.clone();
    with_tail.extend_from_slice(b"TAIL-NOT-PART-OF-ENTRY");
    let mut src = Cursor::new(with_tail);
    let mut w = TarStreamWriter::new(Cursor::new(Vec::new()));
    w.add_file_stream(
        &NewEntry::file("streamed.bin", &o),
        data.len() as u64,
        &mut src,
        &o,
    )
    .unwrap();
    assert_eq!(
        src.position(),
        data.len() as u64,
        "add_file_stream must read exactly `size` bytes"
    );
    w.finish().unwrap();
    let bytes = w.into_inner().into_inner();

    let mut in_memory = TarWriter::new();
    in_memory
        .add_file(&NewEntry::file("streamed.bin", &o), &data, &o)
        .unwrap();
    assert_eq!(bytes, in_memory.finish_bytes().unwrap());
    assert_eq!(
        TarReader::from_bytes(&bytes)
            .unwrap()
            .read_entry(0)
            .unwrap(),
        data
    );

    // Short stream: error, poison, no valid trailer.
    let mut w = TarStreamWriter::new(Cursor::new(Vec::new()));
    let mut short = Cursor::new(b"abc".as_slice());
    let err = w
        .add_file_stream(&NewEntry::file("short.bin", &o), 10, &mut short, &o)
        .unwrap_err();
    assert!(err.to_string().contains("truncated"), "{err}");
    assert!(matches!(err, ArchiveError::InvalidArchive(_)));
    assert!(w
        .add_file(&NewEntry::file("after.bin", &o), b"x", &o)
        .is_err());
    assert!(w.finish().is_err());
    let partial = w.into_inner().into_inner();
    assert!(!partial.ends_with(&[0u8; 1024]));
    assert!(partial.len() < build_tar_in_memory().len());

    // Read error mid-stream.
    let mut w = TarStreamWriter::new(Cursor::new(Vec::new()));
    let mut bad = FailingReader { remaining_ok: 7 };
    let err = w
        .add_file_stream(&NewEntry::file("bad.bin", &o), 100, &mut bad, &o)
        .unwrap_err();
    assert!(matches!(err, ArchiveError::Io { .. }), "{err:?}");
    assert!(w.finish().is_err());

    // Sink write failure poisons the writer.
    let mut w = TarStreamWriter::new(FailingSink::new(600));
    let err = w
        .add_file(&NewEntry::file("big.bin", &o), &binary_payload(4000), &o)
        .unwrap_err();
    assert!(matches!(err, ArchiveError::Io { .. }), "{err:?}");
    assert!(w.finish().is_err());
}

// ---------------------------------------------------------------------
// ZIP
// ---------------------------------------------------------------------

fn long_zip_name() -> String {
    format!("{}/deep.txt", "segment".repeat(40))
}

fn zip_entries(w: &mut impl ArchiveWriter, o: &WriteOptions) {
    let long_name = long_zip_name();
    w.add_directory(&NewEntry::directory("dir", o), o).unwrap();
    w.add_file(
        &NewEntry::file("dir/hello.txt", o),
        b"hello streaming zip",
        o,
    )
    .unwrap();
    w.add_file(&NewEntry::file("empty.bin", o), b"", o).unwrap();
    w.add_file(&NewEntry::file("tiny.bin", o), b"abcde", o)
        .unwrap();
    w.add_file(
        &NewEntry::file("dir/data.bin", o),
        &binary_payload(20_000),
        o,
    )
    .unwrap();
    w.add_file(&NewEntry::file("stored.bin", o), b"stored payload", o)
        .unwrap();
    w.add_file(&NewEntry::file(long_name.as_str(), o), &text_payload(), o)
        .unwrap();
    w.add_symlink(&NewEntry::symlink("dir/link", "hello.txt", o), o)
        .unwrap();
    w.add_hardlink(&NewEntry::hardlink("dir/hard", "dir/hello.txt", o), o)
        .unwrap();
}

fn zip_writer() -> ZipWriter {
    ZipWriter::new()
        .with_method(ZipMethod::Deflate)
        .with_entry_method("stored.bin", ZipMethod::Store)
}

fn zip_stream_writer<W: Write + Seek>(inner: W) -> ZipStreamWriter<W> {
    ZipStreamWriter::new(inner)
        .with_method(ZipMethod::Deflate)
        .with_entry_method("stored.bin", ZipMethod::Store)
}

fn build_zip_in_memory() -> Vec<u8> {
    let o = opts();
    let mut w = zip_writer();
    zip_entries(&mut w, &o);
    w.finish_bytes().unwrap()
}

fn build_zip_stream() -> Vec<u8> {
    let o = opts();
    let mut w = zip_stream_writer(Cursor::new(Vec::new()));
    zip_entries(&mut w, &o);
    w.finish().unwrap();
    w.into_inner().into_inner()
}

#[test]
fn zip_stream_writer_matches_zipwriter_and_readers() {
    let expected = build_zip_in_memory();
    let streamed = build_zip_stream();
    assert_eq!(streamed, expected, "streamed ZIP must be byte-identical");

    let again = build_zip_stream();
    assert_eq!(streamed, again, "streamed ZIP must be deterministic");

    let long_name = long_zip_name();
    let mut r = ZipReader::from_bytes(&streamed).unwrap();
    let entries = r.entries().unwrap();
    assert_eq!(
        entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
        vec![
            "dir/",
            "dir/hello.txt",
            "empty.bin",
            "tiny.bin",
            "dir/data.bin",
            "stored.bin",
            long_name.as_str(),
            "dir/link",
            "dir/hard",
        ]
    );
    assert_eq!(
        entries.iter().map(|e| e.method).collect::<Vec<_>>(),
        vec![
            Some(0),
            Some(8),
            Some(8),
            Some(8),
            Some(8),
            Some(0),
            Some(8),
            Some(0),
            Some(0),
        ]
    );
    assert_eq!(entries[0].kind, EntryKind::Directory);
    assert_eq!(entries[7].kind, EntryKind::Symlink("hello.txt".into()));
    assert_eq!(entries[8].kind, EntryKind::HardLink("dir/hello.txt".into()));
    assert_eq!(r.read_entry(1).unwrap(), b"hello streaming zip");
    assert_eq!(r.read_entry(2).unwrap(), b"");
    assert_eq!(r.read_entry(3).unwrap(), b"abcde");
    assert_eq!(r.read_entry(4).unwrap(), binary_payload(20_000));
    assert_eq!(r.read_entry(5).unwrap(), b"stored payload");
    assert_eq!(r.read_entry(6).unwrap(), text_payload());
    assert_eq!(r.read_entry(7).unwrap(), b"hello.txt");

    let mut sr = ZipStreamReader::new(Cursor::new(&streamed)).unwrap();
    assert_eq!(sr.entries().len(), entries.len());
    for i in 0..entries.len() {
        assert_eq!(
            sr.read_entry(i).unwrap(),
            r.read_entry(i).unwrap(),
            "entry {i}"
        );
        let mut body = Vec::new();
        sr.open_entry(i).unwrap().read_to_end(&mut body).unwrap();
        assert_eq!(body, r.read_entry(i).unwrap(), "streamed entry {i}");
    }
}

#[test]
fn zip_stream_add_file_stream_matches_slice_for_any_chunking() {
    let o = opts();
    let payload = binary_payload(12_000);
    let entry = NewEntry::file("chunked.bin", &o);

    let mut reference = ZipWriter::new().with_method(ZipMethod::Deflate);
    reference.add_file(&entry, &payload, &o).unwrap();
    let expected = reference.finish_bytes().unwrap();

    for chunk in [1usize, 7, 64, 4096, 70_000] {
        let mut w = ZipStreamWriter::new(Cursor::new(Vec::new())).with_method(ZipMethod::Deflate);
        let mut src = ChunkedReader::new(&payload, chunk);
        w.add_file_stream(&entry, payload.len() as u64, &mut src, &o)
            .unwrap();
        w.finish().unwrap();
        let bytes = w.into_inner().into_inner();
        assert_eq!(
            bytes, expected,
            "chunked stream differs from one-shot ZipWriter at chunk={chunk}"
        );
        assert_eq!(
            ZipReader::from_bytes(&bytes)
                .unwrap()
                .read_entry(0)
                .unwrap(),
            payload
        );
    }
}

#[test]
fn zip_stream_writer_file_is_incremental_and_interops_with_tools() {
    let dir = TempDir::new("zip-file");
    let path = dir.path().join("stream.zip");
    let o = opts();
    let payload = binary_payload(96 * 1024);
    {
        let mut w = ZipStreamWriter::create(&path)
            .unwrap()
            .with_entry_method("big.bin", ZipMethod::Store);
        let mut src = ChunkedReader::new(&payload, 4_096);
        w.add_file_stream(
            &NewEntry::file("big.bin", &o),
            payload.len() as u64,
            &mut src,
            &o,
        )
        .unwrap();

        // Before finish the file holds the local header + streamed body
        // on disk, but no central directory/EOCD yet.
        let on_disk = std::fs::metadata(&path).unwrap().len();
        assert!(
            on_disk >= payload.len() as u64,
            "ZIP payload not streamed incrementally: {on_disk} bytes on disk"
        );
        assert!(
            ZipReader::open(&path).is_err(),
            "archive must not parse before finish"
        );
        w.add_file(
            &NewEntry::file("hello.txt", &o),
            b"hello streaming zip\n",
            &o,
        )
        .unwrap();
        w.finish().unwrap();
        assert!(std::fs::metadata(&path).unwrap().len() > on_disk);
    }

    let mut r = ZipReader::open(&path).unwrap();
    assert_eq!(r.read_entry(0).unwrap(), payload);
    assert_eq!(r.read_entry(1).unwrap(), b"hello streaming zip\n");
    let mut sr = ZipStreamReader::<std::fs::File>::open(&path).unwrap();
    assert_eq!(sr.read_entry(0).unwrap(), payload);
    let mut body = Vec::new();
    sr.open_entry(1).unwrap().read_to_end(&mut body).unwrap();
    assert_eq!(body, b"hello streaming zip\n");

    if tool_available("python3") {
        let script = r#"
import sys, zipfile
path, data_len = sys.argv[1], int(sys.argv[2])
with zipfile.ZipFile(path) as z:
    assert z.testzip() is None, z.testzip()
    names = z.namelist()
    assert names == ["big.bin", "hello.txt"], names
    assert z.getinfo("big.bin").compress_type == zipfile.ZIP_STORED
    assert z.getinfo("hello.txt").compress_type == zipfile.ZIP_DEFLATED
    assert z.read("big.bin") == bytes(i % 251 for i in range(data_len))
    assert z.read("hello.txt") == b"hello streaming zip\n"
    assert all((i.flag_bits & 0x08) == 0 for i in z.infolist())
"#;
        let output = Command::new("python3")
            .arg("-I")
            .arg("-c")
            .arg(script)
            .arg(&path)
            .arg(payload.len().to_string())
            .output()
            .expect("run python3");
        assert!(
            output.status.success(),
            "python zipfile rejected streamed ZIP: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    } else {
        eprintln!("skip: python3 not installed");
    }

    if tool_available("bsdtar") {
        let output = Command::new("bsdtar")
            .arg("-tf")
            .arg(&path)
            .output()
            .expect("run bsdtar");
        assert!(
            output.status.success(),
            "bsdtar rejected streamed ZIP: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let listing = String::from_utf8_lossy(&output.stdout);
        assert!(listing.contains("big.bin"), "{listing}");
        assert!(listing.contains("hello.txt"), "{listing}");
    } else {
        eprintln!("skip: bsdtar not installed");
    }

    if tool_available("7zz") {
        let status = Command::new("7zz")
            .arg("t")
            .arg(&path)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .expect("run 7zz");
        assert!(status.success(), "7zz rejected streamed ZIP");
    } else {
        eprintln!("skip: 7zz not installed");
    }
}

fn build_epub_in_memory() -> Vec<u8> {
    let mut w = ZipWriter::package();
    w.add_epub_mimetype().unwrap();
    w.add_package_file("META-INF/container.xml", EPUB_CONTAINER)
        .unwrap();
    w.add_package_file("OEBPS/content.opf", EPUB_OPF).unwrap();
    w.add_package_file_with_method("OEBPS/cover.png", &binary_payload(512), ZipMethod::Store)
        .unwrap();
    w.finish_bytes().unwrap()
}

fn build_epub_stream() -> Vec<u8> {
    let mut w = ZipStreamWriter::package(Cursor::new(Vec::new()));
    w.add_epub_mimetype().unwrap();
    w.add_package_file("META-INF/container.xml", EPUB_CONTAINER)
        .unwrap();
    let mut opf = Cursor::new(EPUB_OPF);
    w.add_package_file_stream_with_method(
        "OEBPS/content.opf",
        EPUB_OPF.len() as u64,
        &mut opf,
        ZipMethod::Deflate,
    )
    .unwrap();
    let cover = binary_payload(512);
    let mut cover_reader = ChunkedReader::new(&cover, 37);
    w.add_package_file_stream_with_method(
        "OEBPS/cover.png",
        cover.len() as u64,
        &mut cover_reader,
        ZipMethod::Store,
    )
    .unwrap();
    w.finish().unwrap();
    w.into_inner().into_inner()
}

#[test]
fn zip_stream_package_matches_zipwriter_and_mimetype_rules() {
    let expected = build_epub_in_memory();
    let streamed = build_epub_stream();
    assert_eq!(
        streamed, expected,
        "streamed package must be byte-identical"
    );
    assert_eq!(
        build_epub_stream(),
        streamed,
        "streamed package deterministic"
    );

    // First local header: mimetype, stored, no extra, no data descriptor.
    assert_eq!(&streamed[0..4], &[0x50, 0x4b, 0x03, 0x04]);
    let name_len = usize::from(u16::from_le_bytes([streamed[26], streamed[27]]));
    let extra_len = usize::from(u16::from_le_bytes([streamed[28], streamed[29]]));
    assert_eq!(&streamed[30..30 + name_len], b"mimetype");
    assert_eq!(u16::from_le_bytes([streamed[8], streamed[9]]), 0);
    assert_eq!(extra_len, 0);
    assert_eq!(u16::from_le_bytes([streamed[6], streamed[7]]) & 0x0008, 0);
    assert_eq!(u32::from_le_bytes(streamed[18..22].try_into().unwrap()), 20);
    assert_eq!(u32::from_le_bytes(streamed[22..26].try_into().unwrap()), 20);

    let mut r = ZipReader::from_bytes(&streamed).unwrap();
    let entries = r.entries().unwrap();
    assert_eq!(
        entries.iter().map(|e| e.name.as_str()).collect::<Vec<_>>(),
        vec![
            "mimetype",
            "META-INF/container.xml",
            "OEBPS/content.opf",
            "OEBPS/cover.png"
        ]
    );
    assert_eq!(
        entries.iter().map(|e| e.method).collect::<Vec<_>>(),
        vec![Some(0), Some(8), Some(8), Some(0)]
    );
    assert_eq!(entries[0].dos_time, Some(0));
    assert_eq!(entries[0].dos_date, Some(0x21));
    assert_eq!(entries[0].attributes, Some(0o644 << 16));
    assert_eq!(r.read_entry(0).unwrap(), EPUB_MIMETYPE.as_bytes());
    assert_eq!(r.read_entry(1).unwrap(), EPUB_CONTAINER);
    assert_eq!(r.read_entry(2).unwrap(), EPUB_OPF);
    assert_eq!(r.read_entry(3).unwrap(), binary_payload(512));

    let mut sr = ZipStreamReader::new(Cursor::new(&streamed)).unwrap();
    for i in 0..4 {
        assert_eq!(sr.read_entry(i).unwrap(), r.read_entry(i).unwrap());
    }

    if tool_available("python3") {
        let script = r#"
import sys, zipfile
path, mime = sys.argv[1], sys.argv[2]
with zipfile.ZipFile(path) as z:
    infos = z.infolist()
    assert [i.filename for i in infos] == [
        "mimetype", "META-INF/container.xml", "OEBPS/content.opf", "OEBPS/cover.png"
    ], [i.filename for i in infos]
    assert infos[0].compress_type == zipfile.ZIP_STORED
    assert infos[0].extra == b""
    assert z.read(infos[0]) == mime.encode()
    assert z.testzip() is None, z.testzip()
"#;
        let dir = TempDir::new("epub-python");
        let path = dir.path().join("book.epub");
        std::fs::write(&path, &streamed).unwrap();
        let output = Command::new("python3")
            .arg("-I")
            .arg("-c")
            .arg(script)
            .arg(&path)
            .arg(EPUB_MIMETYPE)
            .output()
            .expect("run python3");
        assert!(
            output.status.success(),
            "python zipfile rejected streamed EPUB: {}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn zip_stream_package_rejects_invalid_shapes() {
    // mimetype must be first.
    let mut w = ZipStreamWriter::package(Cursor::new(Vec::new()));
    w.add_package_file("content.xml", b"<x/>").unwrap();
    let err = w.add_epub_mimetype().err().unwrap();
    assert!(err.to_string().contains("first entry"), "{err}");

    // Deflate mimetype is rejected.
    let mut w = ZipStreamWriter::package(Cursor::new(Vec::new()));
    let err = w
        .add_package_file("mimetype", EPUB_MIMETYPE.as_bytes())
        .err()
        .unwrap();
    assert!(err.to_string().contains("stored uncompressed"), "{err}");

    // Duplicate and traversal names are rejected.
    let mut w = ZipStreamWriter::package(Cursor::new(Vec::new()));
    w.add_epub_mimetype().unwrap();
    w.add_package_file("dup.txt", b"1").unwrap();
    let err = w.add_package_file("dup.txt", b"2").err().unwrap();
    assert!(err.to_string().contains("duplicate"), "{err}");
    let err = w.add_package_file("../evil.xml", b"x").err().unwrap();
    assert!(err.to_string().contains("traversal"), "{err}");

    // Streaming mimetype with invalid bytes fails and poisons writer.
    let mut w = ZipStreamWriter::package(Cursor::new(Vec::new()));
    let mut bad = Cursor::new(b"bad mimetype\n".as_slice());
    let err = w
        .add_package_file_stream_with_method("mimetype", 13, &mut bad, ZipMethod::Store)
        .unwrap_err();
    assert!(err.to_string().contains("mimetype"), "{err}");
    assert!(w.finish().is_err());

    // Empty streaming mimetype is rejected before any header is written.
    let mut w = ZipStreamWriter::package(Cursor::new(Vec::new()));
    let mut empty = Cursor::new(b"".as_slice());
    let err = w
        .add_package_file_stream_with_method("mimetype", 0, &mut empty, ZipMethod::Store)
        .unwrap_err();
    assert!(err.to_string().contains("must not be empty"), "{err}");
}

#[test]
fn zip_stream_writer_failure_truncation_unsupported_and_idempotent_finish() {
    let o = opts();

    // Truncated entry stream poisons the writer; no EOCD is emitted.
    let mut w = ZipStreamWriter::new(Cursor::new(Vec::new()));
    let mut short = Cursor::new(b"short".as_slice());
    let err = w
        .add_file_stream(&NewEntry::file("x.bin", &o), 10, &mut short, &o)
        .unwrap_err();
    assert!(err.to_string().contains("truncated"), "{err}");
    assert!(matches!(err, ArchiveError::InvalidArchive(_)));
    assert!(w
        .add_file(&NewEntry::file("after.bin", &o), b"x", &o)
        .is_err());
    assert!(w.finish().is_err());
    let partial = w.into_inner().into_inner();
    assert!(partial
        .windows(4)
        .all(|win| win != [0x50, 0x4b, 0x05, 0x06]));
    assert!(ZipReader::from_bytes(&partial).is_err());

    // Read error mid-stream.
    let mut w = ZipStreamWriter::new(Cursor::new(Vec::new()));
    let mut bad = FailingReader { remaining_ok: 9 };
    let err = w
        .add_file_stream(&NewEntry::file("bad.bin", &o), 50, &mut bad, &o)
        .unwrap_err();
    assert!(matches!(err, ArchiveError::Io { .. }), "{err:?}");
    assert!(w.finish().is_err());

    // Seekable sink failure.
    let mut w = ZipStreamWriter::new(FailingSink::new(40));
    let err = w
        .add_file(&NewEntry::file("x.bin", &o), &binary_payload(500), &o)
        .unwrap_err();
    assert!(matches!(err, ArchiveError::Io { .. }), "{err:?}");
    assert!(w.finish().is_err());

    // Unsupported methods are refused for payloads without poisoning
    // the writer; directories are still stored and finish succeeds.
    let mut w = ZipStreamWriter::new(Cursor::new(Vec::new())).with_method(ZipMethod::Zstd);
    let err = w
        .add_file(&NewEntry::file("z.bin", &o), b"z", &o)
        .unwrap_err();
    assert!(
        matches!(err, ArchiveError::UnsupportedFeature { .. }),
        "{err:?}"
    );
    assert!(err.to_string().contains("Store and Deflate"), "{err}");
    w.add_directory(&NewEntry::directory("dir", &o), &o)
        .unwrap();
    w.finish().unwrap();
    let bytes = w.into_inner().into_inner();
    let entries = ZipReader::from_bytes(&bytes).unwrap().entries().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "dir/");

    // Empty archive is byte-identical to ZipWriter, finish is
    // idempotent, and adds after finish are rejected.
    let mut w = ZipStreamWriter::new(Cursor::new(Vec::new()));
    w.finish().unwrap();
    w.finish().unwrap();
    let err = w
        .add_file(&NewEntry::file("late.bin", &o), b"late", &o)
        .unwrap_err();
    assert!(err.to_string().contains("already finished"), "{err}");
    let bytes = w.into_inner().into_inner();
    assert_eq!(bytes.len(), 22);
    assert_eq!(bytes, ZipWriter::new().finish_bytes().unwrap());
}

#[test]
fn zip_stream_writer_zip64_entry_count_matches_zipwriter() {
    let o = opts();
    const COUNT: usize = 65_535;
    let mut in_memory = ZipWriter::new().with_method(ZipMethod::Store);
    let mut stream = ZipStreamWriter::new(Cursor::new(Vec::new())).with_method(ZipMethod::Store);
    for i in 0..COUNT {
        let name = format!("f/{i:05}");
        let data = [((i % 251) as u8), 0xA5];
        let entry = NewEntry::file(name.as_str(), &o);
        in_memory.add_file(&entry, &data, &o).unwrap();
        stream.add_file(&entry, &data, &o).unwrap();
    }
    let expected = in_memory.finish_bytes().unwrap();
    stream.finish().unwrap();
    let got = stream.into_inner().into_inner();
    assert_eq!(got, expected, "ZIP64-by-count stream must match ZipWriter");

    let mut r = ZipReader::from_bytes(&got).unwrap();
    assert_eq!(r.entries().unwrap().len(), COUNT);
    assert_eq!(
        r.read_entry(COUNT - 1).unwrap(),
        [((COUNT - 1) % 251) as u8, 0xA5]
    );
}

#[test]
fn zip_stream_writer_open_truncates_existing_file() {
    let dir = TempDir::new("zip-open");
    let path = dir.path().join("out.zip");
    std::fs::write(&path, vec![b'X'; 4096]).unwrap();
    let o = opts();
    let mut w = ZipStreamWriter::open(&path).unwrap();
    w.add_file(&NewEntry::file("a.txt", &o), b"a", &o).unwrap();
    w.finish().unwrap();
    let bytes = std::fs::read(&path).unwrap();
    assert!(bytes.len() < 4096);
    assert_eq!(
        ZipReader::from_bytes(&bytes)
            .unwrap()
            .read_entry(0)
            .unwrap(),
        b"a"
    );

    let pkg_path = dir.path().join("book.epub");
    std::fs::write(&pkg_path, b"leftover bytes that must be truncated").unwrap();
    let mut w = ZipStreamWriter::open_package(&pkg_path).unwrap();
    w.add_epub_mimetype().unwrap();
    w.finish().unwrap();
    let bytes = std::fs::read(&pkg_path).unwrap();
    let mut r = ZipReader::from_bytes(&bytes).unwrap();
    assert_eq!(r.read_entry(0).unwrap(), EPUB_MIMETYPE.as_bytes());
}
