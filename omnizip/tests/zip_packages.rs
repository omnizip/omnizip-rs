#![cfg(all(feature = "archive_core", feature = "zip"))]
//! Issue #1070: deterministic IDML/EPUB package writing and bounded/
//! streaming ZIP reading for Arrolio.
//!
//! Covers:
//! - stored-first uncompressed `mimetype` (EPUB and IDML media types),
//! - explicit insertion-order preservation,
//! - per-entry compression methods,
//! - deterministic double-create byte equality (fixed 1980 timestamp,
//!   fixed unix attrs, independent of caller metadata),
//! - `SecurityPolicy` bounded reads: entry count, per-entry / total /
//!   ratio caps, duplicates, traversal, lying-header zip bombs, shared
//!   cumulative budget, and non-preallocating stream reads,
//! - Python `zipfile` / `unzip` interop when the tools are installed.

use omnizip::archive_core::security::SecurityPolicy;
use omnizip::archive_core::{
    ArchiveError, ArchiveReader, ArchiveWriter, EntryKind, NewEntry, WriteOptions,
};
use omnizip::zip::{
    ZipMethod, ZipReader, ZipStreamReader, ZipWriter, EPUB_MIMETYPE, IDML_MIMETYPE,
};
use std::io::{Cursor, Read as _};
use std::path::PathBuf;
use std::process::Command;

const EPUB_CONTAINER: &[u8] = br#"<?xml version="1.0"?><container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="OEBPS/content.opf" media-type="application/oebps-package+xml"/></rootfiles></container>"#;
const EPUB_OPF: &[u8] = br#"<?xml version="1.0" encoding="UTF-8"?><package xmlns="http://www.idpf.org/2007/opf" version="3.0"><metadata/></package>"#;
const IDML_CONTAINER: &[u8] = br#"<?xml version="1.0" encoding="UTF-8"?><container version="1.0" xmlns="urn:oasis:names:tc:opendocument:xmlns:container"><rootfiles><rootfile full-path="designmap.xml" media-type="text/xml"/></rootfiles></container>"#;
const IDML_DESIGNMAP: &[u8] = br#"<?xml version="1.0" encoding="UTF-8"?><Document Self="d" Name="Test" ActiveLayer="layer1"/>"#;

fn binary_fixture() -> Vec<u8> {
    (0..512u32).map(|i| (i % 251) as u8).collect()
}

fn build_epub() -> Vec<u8> {
    let mut w = ZipWriter::package();
    w.add_epub_mimetype().unwrap();
    w.add_package_file("META-INF/container.xml", EPUB_CONTAINER)
        .unwrap();
    w.add_package_file("OEBPS/content.opf", EPUB_OPF).unwrap();
    w.add_package_file_with_method("OEBPS/cover.png", &binary_fixture(), ZipMethod::Store)
        .unwrap();
    w.finish_bytes().unwrap()
}

fn build_idml() -> Vec<u8> {
    let mut w = ZipWriter::package();
    w.add_idml_mimetype().unwrap();
    w.add_package_file("META-INF/container.xml", IDML_CONTAINER)
        .unwrap();
    w.add_package_file("designmap.xml", IDML_DESIGNMAP).unwrap();
    w.add_package_file("Resources/Styles.xml", b"<Style/>")
        .unwrap();
    w.add_package_file("Spreads/Spread_ud1.xml", b"<Spread/>")
        .unwrap();
    w.add_package_file("Stories/Story_ub1.xml", b"<Story/>")
        .unwrap();
    w.add_package_file_with_method("Resources/Image.tif", &binary_fixture(), ZipMethod::Store)
        .unwrap();
    w.finish_bytes().unwrap()
}

fn local_entry_method(bytes: &[u8]) -> u16 {
    u16::from_le_bytes([bytes[8], bytes[9]])
}

fn local_extra_len(bytes: &[u8]) -> u16 {
    u16::from_le_bytes([bytes[28], bytes[29]])
}

fn local_flags(bytes: &[u8]) -> u16 {
    u16::from_le_bytes([bytes[6], bytes[7]])
}

fn local_name(bytes: &[u8]) -> &[u8] {
    let name_len = usize::from(u16::from_le_bytes([bytes[26], bytes[27]]));
    &bytes[30..30 + name_len]
}

fn local_compressed_size(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes[18..22].try_into().unwrap())
}

fn local_uncompressed_size(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes[22..26].try_into().unwrap())
}

#[test]
fn epub_package_mimetype_first_stored_order_and_methods() {
    let bytes = build_epub();

    // First local file header: `mimetype`, STORE, no extra field, no
    // data descriptor, exact 20-byte media type.
    assert_eq!(&bytes[0..4], &[0x50, 0x4b, 0x03, 0x04]);
    assert_eq!(local_name(&bytes), b"mimetype");
    assert_eq!(local_entry_method(&bytes), 0, "mimetype must be STORED");
    assert_eq!(
        local_extra_len(&bytes),
        0,
        "mimetype must have no extra field"
    );
    assert_eq!(local_flags(&bytes) & 0x0008, 0, "no data descriptor");
    assert_eq!(local_compressed_size(&bytes), 20);
    assert_eq!(local_uncompressed_size(&bytes), 20);

    let mut reader = ZipReader::from_bytes(&bytes).unwrap();
    let entries = reader.entries().unwrap();
    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "mimetype",
            "META-INF/container.xml",
            "OEBPS/content.opf",
            "OEBPS/cover.png"
        ],
        "insertion order must be preserved"
    );
    assert_eq!(
        entries.iter().map(|e| e.method).collect::<Vec<_>>(),
        vec![Some(0), Some(8), Some(8), Some(0)],
        "per-entry methods: mimetype + image stored, XML deflated"
    );
    assert_eq!(entries[0].size, Some(20));
    assert_eq!(entries[0].dos_time, Some(0));
    assert_eq!(entries[0].dos_date, Some(0x21)); // 1980-01-01
    assert_eq!(entries[0].attributes, Some(0o644 << 16));
    assert_eq!(reader.read_entry(0).unwrap(), EPUB_MIMETYPE.as_bytes());
    assert_eq!(reader.read_entry(1).unwrap(), EPUB_CONTAINER);
    assert_eq!(reader.read_entry(2).unwrap(), EPUB_OPF);
    assert_eq!(reader.read_entry(3).unwrap(), binary_fixture());

    // Streaming reader agrees, including incremental open_entry.
    let mut stream = ZipStreamReader::new(Cursor::new(&bytes)).unwrap();
    let s_entries = stream.entries();
    assert_eq!(s_entries.len(), 4);
    for (i, entry) in entries.iter().enumerate() {
        assert_eq!(s_entries[i].name, entry.name);
        assert_eq!(stream.read_entry(i).unwrap(), reader.read_entry(i).unwrap());
        let mut got = Vec::new();
        stream.open_entry(i).unwrap().read_to_end(&mut got).unwrap();
        assert_eq!(&got, &reader.read_entry(i).unwrap());
    }
}

#[test]
fn idml_package_mimetype_first_stored_and_order() {
    let bytes = build_idml();
    assert_eq!(local_name(&bytes), b"mimetype");
    assert_eq!(local_entry_method(&bytes), 0);
    assert_eq!(local_extra_len(&bytes), 0);

    let mut reader = ZipReader::from_bytes(&bytes).unwrap();
    let entries = reader.entries().unwrap();
    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "mimetype",
            "META-INF/container.xml",
            "designmap.xml",
            "Resources/Styles.xml",
            "Spreads/Spread_ud1.xml",
            "Stories/Story_ub1.xml",
            "Resources/Image.tif"
        ]
    );
    assert_eq!(entries[0].method, Some(0));
    assert_eq!(entries[6].method, Some(0));
    assert!(entries[1..6].iter().all(|e| e.method == Some(8)));
    assert_eq!(reader.read_entry(0).unwrap(), IDML_MIMETYPE.as_bytes());
    assert_eq!(IDML_MIMETYPE, "application/vnd.adobe.indesign-idml-package");
    assert_eq!(reader.read_entry(2).unwrap(), IDML_DESIGNMAP);
    assert_eq!(reader.read_entry(6).unwrap(), binary_fixture());
}

#[test]
fn package_double_create_is_byte_identical_and_ignores_caller_metadata() {
    let first = build_epub();
    let second = build_epub();
    assert_eq!(first, second, "double-create must be byte-identical");
    assert_eq!(build_idml(), build_idml(), "IDML double-create equal");

    // The package writer pins DOS time and unix attrs regardless of the
    // ArchiveWriter options/NewEntry metadata supplied by the caller.
    let build = |mtime: u64, mode: u32| {
        let opts = WriteOptions::deterministic().with_mtime(mtime);
        let mut w = ZipWriter::package();
        w.add_epub_mimetype().unwrap();
        let mut entry = NewEntry::file("plain.txt", &opts);
        entry.mtime = mtime;
        entry.mode = mode;
        w.add_file(&entry, b"payload", &opts).unwrap();
        w.finish_bytes().unwrap()
    };
    let a = build(1_700_000_000, 0o600);
    let b = build(0, 0o755);
    assert_eq!(a, b, "package mode must pin timestamps and attributes");

    let mut reader = ZipReader::from_bytes(&a).unwrap();
    let entries = reader.entries().unwrap();
    assert_eq!(entries[1].name, "plain.txt");
    assert_eq!(entries[1].dos_time, Some(0));
    assert_eq!(entries[1].dos_date, Some(0x21));
    assert_eq!(entries[1].attributes, Some(0o644 << 16));
    assert_eq!(entries[1].mode, Some(0o644));
}

#[test]
fn package_preserves_explicit_insertion_order_not_lexicographic() {
    let mut w = ZipWriter::package();
    w.add_package_file("z.txt", b"z").unwrap();
    w.add_package_file("a.txt", b"a").unwrap();
    w.add_package_file("m.txt", b"m").unwrap();
    let bytes = w.finish_bytes().unwrap();
    let entries = ZipReader::from_bytes(&bytes).unwrap().entries().unwrap();
    let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, vec!["z.txt", "a.txt", "m.txt"]);

    // Existing builder per-entry method override also works in package mode.
    let mut w = ZipWriter::package().with_entry_method("raw.bin", ZipMethod::Store);
    w.add_package_file("raw.bin", b"raw").unwrap();
    w.add_package_file("deflated.txt", b"deflated").unwrap();
    let bytes = w.finish_bytes().unwrap();
    let mut r = ZipReader::from_bytes(&bytes).unwrap();
    let entries = r.entries().unwrap();
    assert_eq!(entries[0].method, Some(0));
    assert_eq!(entries[1].method, Some(8));
}

#[test]
fn package_writer_rejects_invalid_mimetype_and_names() {
    // mimetype after another entry is rejected (must be first).
    let mut w = ZipWriter::package();
    w.add_package_file("content.xml", b"<x/>").unwrap();
    let err = w.add_epub_mimetype().err().unwrap();
    assert!(err.to_string().contains("first entry"), "{err}");

    // Adding mimetype twice is rejected.
    let mut w = ZipWriter::package();
    w.add_epub_mimetype().unwrap();
    let err = w.add_epub_mimetype().err().unwrap();
    assert!(err.to_string().contains("first entry"), "{err}");

    // Direct mimetype via add_package_file uses the default Deflate
    // method: rejected as not stored.
    let mut w = ZipWriter::package();
    let err = w
        .add_package_file("mimetype", EPUB_MIMETYPE.as_bytes())
        .err()
        .unwrap();
    assert!(err.to_string().contains("stored uncompressed"), "{err}");

    // Direct stored-first mimetype is allowed.
    let mut w = ZipWriter::package();
    w.add_package_file_with_method("mimetype", EPUB_MIMETYPE.as_bytes(), ZipMethod::Store)
        .unwrap();
    w.add_package_file("a.txt", b"a").unwrap();
    let bytes = w.finish_bytes().unwrap();
    let mut r = ZipReader::from_bytes(&bytes).unwrap();
    assert_eq!(r.read_entry(0).unwrap(), EPUB_MIMETYPE.as_bytes());

    // Media type with whitespace/newline is rejected.
    let mut w = ZipWriter::package();
    let err = w.add_mimetype("application/epub+zip\n").err().unwrap();
    assert!(err.to_string().contains("mimetype"), "{err}");
    let mut w = ZipWriter::package();
    assert!(w.add_mimetype("").is_err());

    // Duplicate entry rejected.
    let mut w = ZipWriter::package();
    w.add_epub_mimetype().unwrap();
    w.add_package_file("dup.txt", b"1").unwrap();
    let err = w.add_package_file("dup.txt", b"2").err().unwrap();
    assert!(err.to_string().contains("duplicate"), "{err}");

    // Traversal / absolute names rejected.
    let mut w = ZipWriter::package();
    let err = w.add_package_file("../evil.xml", b"x").err().unwrap();
    assert!(err.to_string().contains("traversal"), "{err}");
    let mut w = ZipWriter::package();
    assert!(w.add_package_file("/etc/passwd", b"x").is_err());

    // Mimetype cannot be encrypted.
    let mut w = ZipWriter::package().with_password("pw");
    let err = w.add_epub_mimetype().err().unwrap();
    assert!(err.to_string().contains("encrypted"), "{err}");

    // Package mode rejects a compressed mimetype through the generic
    // ArchiveWriter API too.
    let opts = WriteOptions::deterministic();
    let mut w = ZipWriter::package();
    let err = w
        .add_file(
            &NewEntry::file("mimetype", &opts),
            EPUB_MIMETYPE.as_bytes(),
            &opts,
        )
        .err()
        .unwrap();
    assert!(err.to_string().contains("stored uncompressed"), "{err}");

    // Non-package writers keep the legacy permissive behavior.
    let mut w = ZipWriter::new().with_method(ZipMethod::Deflate);
    w.add_file(
        &NewEntry::file("mimetype", &opts),
        EPUB_MIMETYPE.as_bytes(),
        &opts,
    )
    .unwrap();
    let bytes = w.finish_bytes().unwrap();
    let mut r = ZipReader::from_bytes(&bytes).unwrap();
    assert_eq!(r.read_entry(0).unwrap(), EPUB_MIMETYPE.as_bytes());
}

fn zip_with(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let opts = WriteOptions::deterministic().with_mtime(1_700_000_000);
    let mut w = ZipWriter::new();
    for (name, data) in entries {
        w.add_file(&NewEntry::file(*name, &opts), data, &opts)
            .unwrap();
    }
    w.finish_bytes().unwrap()
}

fn zip_with_poison_name(name: &str) -> Vec<u8> {
    let opts = WriteOptions::deterministic().with_mtime(1_700_000_000);
    let mut w = ZipWriter::new();
    let mut entry = NewEntry::file("decoy.txt", &opts);
    entry.name = name.to_string();
    w.add_file(&entry, b"payload", &opts).unwrap();
    w.finish_bytes().unwrap()
}

#[test]
fn bounded_reader_enforces_count_duplicates_traversal_and_sizes() {
    let policy = SecurityPolicy::default();

    // Valid packages pass the default policy on both reader flavors.
    for bytes in [build_epub(), build_idml()] {
        let mut r = ZipReader::from_bytes_with_policy(&bytes, &policy).unwrap();
        let n = r.entries().unwrap().len();
        for i in 0..n {
            r.read_entry(i).unwrap();
        }
        let mut sr = ZipStreamReader::new_with_policy(Cursor::new(&bytes), &policy).unwrap();
        assert_eq!(sr.entries().len(), n);
        for i in 0..n {
            sr.read_entry(i).unwrap();
            let mut all = Vec::new();
            sr.open_entry(i).unwrap().read_to_end(&mut all).unwrap();
        }
    }

    // Duplicate entry paths.
    let dup = zip_with(&[("same.txt", b"first"), ("same.txt", b"second")]);
    // Legacy from_bytes stays permissive; the policy constructors reject.
    assert!(ZipReader::from_bytes(&dup).is_ok());
    let err = ZipReader::from_bytes_with_policy(&dup, &policy)
        .err()
        .unwrap();
    assert!(matches!(err, ArchiveError::Security(_)), "{err:?}");
    assert!(err.to_string().contains("duplicate entry path"), "{err}");
    let err = ZipStreamReader::new_with_policy(Cursor::new(&dup), &policy)
        .err()
        .unwrap();
    assert!(matches!(err, ArchiveError::Security(_)), "{err:?}");
    assert!(err.to_string().contains("duplicate entry path"), "{err}");
    // set_policy rejects too.
    let mut r = ZipReader::from_bytes(&dup).unwrap();
    assert!(r.set_policy(&policy).is_err());

    // Traversal and absolute paths.
    for (name, needle) in [("../escape.txt", "traversal"), ("/etc/passwd", "absolute")] {
        let bad = zip_with_poison_name(name);
        let err = ZipReader::from_bytes_with_policy(&bad, &policy)
            .err()
            .unwrap();
        assert!(matches!(err, ArchiveError::Security(_)), "{err:?}");
        assert!(err.to_string().contains(needle), "{err}");
        let err = ZipStreamReader::new_with_policy(Cursor::new(&bad), &policy)
            .err()
            .unwrap();
        assert!(matches!(err, ArchiveError::Security(_)), "{err:?}");
        assert!(err.to_string().contains(needle), "{err}");
    }

    // Entry count cap.
    let three = zip_with(&[("a", b"1"), ("b", b"2"), ("c", b"3")]);
    let count_policy = SecurityPolicy {
        max_entry_count: Some(2),
        ..SecurityPolicy::default()
    };
    let err = ZipReader::from_bytes_with_policy(&three, &count_policy)
        .err()
        .unwrap();
    assert!(matches!(err, ArchiveError::Security(_)), "{err:?}");
    assert!(err.to_string().contains("entry limit"), "{err}");
    let err = ZipStreamReader::new_with_policy(Cursor::new(&three), &count_policy)
        .err()
        .unwrap();
    assert!(err.to_string().contains("entry limit"), "{err}");

    // Declared per-entry size cap.
    let hundred = zip_with(&[("big.bin", &[0x41u8; 100])]);
    let entry_policy = SecurityPolicy {
        max_entry_size: Some(50),
        max_total_size: None,
        max_ratio: None,
        ..SecurityPolicy::default()
    };
    let err = ZipReader::from_bytes_with_policy(&hundred, &entry_policy)
        .err()
        .unwrap();
    assert!(matches!(err, ArchiveError::Security(_)), "{err:?}");
    assert!(err.to_string().contains("50-byte limit"), "{err}");

    // Declared archive-wide total cap.
    let two = zip_with(&[("a.bin", &[1u8; 60]), ("b.bin", &[2u8; 60])]);
    let total_policy = SecurityPolicy {
        max_entry_size: Some(100),
        max_total_size: Some(100),
        max_ratio: None,
        ..SecurityPolicy::default()
    };
    let err = ZipReader::from_bytes_with_policy(&two, &total_policy)
        .err()
        .unwrap();
    assert!(matches!(err, ArchiveError::Security(_)), "{err:?}");
    assert!(err.to_string().contains("total limit"), "{err}");

    // Compression ratio guard on the declared sizes.
    let zeros = vec![0u8; 100_000];
    let bomb = zip_with(&[("zeros.bin", zeros.as_slice())]);
    let ratio_policy = SecurityPolicy {
        max_entry_size: None,
        max_total_size: None,
        max_ratio: Some(2),
        ratio_grace_bytes: 1024,
        ..SecurityPolicy::default()
    };
    let err = ZipReader::from_bytes_with_policy(&bomb, &ratio_policy)
        .err()
        .unwrap();
    assert!(matches!(err, ArchiveError::Security(_)), "{err:?}");
    assert!(err.to_string().contains("compression ratio"), "{err}");
}

/// Patch the declared uncompressed sizes of the first `sizes.len()`
/// entries in a writer-produced ZIP (both local headers and central
/// records), simulating an archive whose headers lie about its size.
fn patch_declared_sizes(bytes: &mut [u8], sizes: &[u32]) {
    let mut pos = 0usize;
    for &size in sizes {
        assert_eq!(&bytes[pos..pos + 4], &[0x50, 0x4b, 0x03, 0x04]);
        let csize = u32::from_le_bytes(bytes[pos + 18..pos + 22].try_into().unwrap()) as usize;
        let name_len = usize::from(u16::from_le_bytes([bytes[pos + 26], bytes[pos + 27]]));
        let extra_len = usize::from(u16::from_le_bytes([bytes[pos + 28], bytes[pos + 29]]));
        bytes[pos + 22..pos + 26].copy_from_slice(&size.to_le_bytes());
        pos += 30 + name_len + extra_len + csize;
    }
    for &size in sizes {
        assert_eq!(&bytes[pos..pos + 4], &[0x50, 0x4b, 0x01, 0x02]);
        let name_len = usize::from(u16::from_le_bytes([bytes[pos + 28], bytes[pos + 29]]));
        let extra_len = usize::from(u16::from_le_bytes([bytes[pos + 30], bytes[pos + 31]]));
        let comment_len = usize::from(u16::from_le_bytes([bytes[pos + 32], bytes[pos + 33]]));
        bytes[pos + 24..pos + 28].copy_from_slice(&size.to_le_bytes());
        pos += 46 + name_len + extra_len + comment_len;
    }
}

#[test]
fn bounded_reader_catches_lying_header_deflate_bomb() {
    let zeros = vec![0u8; 1 << 20]; // deflates to ~1 KiB
    let mut bomb = zip_with(&[("bomb.bin", zeros.as_slice())]);
    patch_declared_sizes(&mut bomb, &[16]);

    let policy = SecurityPolicy {
        max_entry_size: Some(4096),
        max_total_size: Some(4096),
        max_ratio: None,
        ..SecurityPolicy::default()
    };

    // Legacy unlimited reader still decodes the full payload (CRC matches).
    let mut legacy = ZipReader::from_bytes(&bomb).unwrap();
    assert_eq!(legacy.read_entry(0).unwrap(), zeros);

    // Bounded in-memory read fails on the real expansion, not the header.
    let mut reader = ZipReader::from_bytes_with_policy(&bomb, &policy).unwrap();
    let err = reader.read_entry(0).err().unwrap();
    assert!(matches!(err, ArchiveError::Security(_)), "{err:?}");
    assert!(err.to_string().contains("4096"), "{err}");

    // Bounded streaming whole-entry read fails the same way.
    let mut stream = ZipStreamReader::new_with_policy(Cursor::new(&bomb), &policy).unwrap();
    let err = stream.read_entry(0).err().unwrap();
    assert!(matches!(err, ArchiveError::Security(_)), "{err:?}");
    assert!(err.to_string().contains("4096"), "{err}");

    // Bounded incremental stream read refuses to yield past the cap.
    let mut stream = ZipStreamReader::new_with_policy(Cursor::new(&bomb), &policy).unwrap();
    let mut out = Vec::new();
    let err = stream
        .open_entry(0)
        .unwrap()
        .read_to_end(&mut out)
        .expect_err("streaming bomb must hit the read limit");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert!(err.to_string().contains("4096"), "{err}");
    assert!(out.len() <= 4096, "stream yielded {} bytes", out.len());

    // Unlimited streaming reader behaves as before.
    let mut legacy_stream = ZipStreamReader::new(Cursor::new(&bomb)).unwrap();
    assert_eq!(legacy_stream.read_entry(0).unwrap(), zeros);
}

#[test]
fn bounded_reader_shared_budget_caps_cumulative_output() {
    // Two 300-byte deflate entries whose headers lie and declare 200
    // bytes each: each declared size is within the caps, but the
    // cumulative budget allows only 200 bytes for the second read.
    let a = vec![0x41u8; 300];
    let b = vec![0x42u8; 300];
    let mut bytes = zip_with(&[("a.bin", a.as_slice()), ("b.bin", b.as_slice())]);
    patch_declared_sizes(&mut bytes, &[200, 200]);

    let policy = SecurityPolicy {
        max_entry_size: Some(400),
        max_total_size: Some(500),
        max_ratio: None,
        ..SecurityPolicy::default()
    };
    let mut reader = ZipReader::from_bytes_with_policy(&bytes, &policy).unwrap();
    assert_eq!(reader.read_entry(0).unwrap(), a);
    let err = reader.read_entry(1).err().unwrap();
    assert!(matches!(err, ArchiveError::Security(_)), "{err:?}");
    assert!(err.to_string().contains("200"), "{err}");

    // Same accounting through the streaming reader.
    let mut stream = ZipStreamReader::new_with_policy(Cursor::new(&bytes), &policy).unwrap();
    assert_eq!(stream.read_entry(0).unwrap(), a);
    let err = stream.read_entry(1).err().unwrap();
    assert!(matches!(err, ArchiveError::Security(_)), "{err:?}");
    assert!(err.to_string().contains("200"), "{err}");
}

#[test]
fn streaming_reader_rejects_lying_compressed_sizes_without_preallocating() {
    // A tiny stored entry whose local/central compressed size claims
    // ~4 GiB: both readers must fail structurally before allocating.
    let mut bytes = zip_with(&[("data.bin", b"hello")]);
    assert_eq!(&bytes[0..4], &[0x50, 0x4b, 0x03, 0x04]);
    bytes[18..22].copy_from_slice(&0xFFFF_FFF0u32.to_le_bytes());
    let central = bytes
        .windows(4)
        .position(|w| w == [0x50, 0x4b, 0x01, 0x02])
        .expect("central directory");
    bytes[central + 20..central + 24].copy_from_slice(&0xFFFF_FFF0u32.to_le_bytes());

    let mut stream = ZipStreamReader::new(Cursor::new(&bytes)).unwrap();
    let err = stream.read_entry(0).err().unwrap();
    assert!(matches!(err, ArchiveError::InvalidArchive(_)), "{err:?}");
    assert!(err.to_string().contains("past end of archive"), "{err}");

    let mut stream = ZipStreamReader::new(Cursor::new(&bytes)).unwrap();
    let err = stream.open_entry(0).err().unwrap();
    assert!(matches!(err, ArchiveError::InvalidArchive(_)), "{err:?}");

    let mut reader = ZipReader::from_bytes(&bytes).unwrap();
    let err = reader.read_entry(0).err().unwrap();
    assert!(matches!(err, ArchiveError::InvalidArchive(_)), "{err:?}");
}

#[test]
fn central_directory_count_claims_are_rejected_before_allocating() {
    // EOCD claiming one entry with an empty central directory.
    let mut eocd = vec![0u8; 22];
    eocd[0..4].copy_from_slice(&0x0605_4b50u32.to_le_bytes());
    eocd[10..12].copy_from_slice(&1u16.to_le_bytes());
    eocd[12..14].copy_from_slice(&1u16.to_le_bytes());

    let err = ZipStreamReader::new(Cursor::new(&eocd)).err().unwrap();
    assert!(matches!(err, ArchiveError::InvalidArchive(_)), "{err:?}");
    assert!(err.to_string().contains("central directory"), "{err}");

    let err = ZipReader::from_bytes(&eocd).err().unwrap();
    assert!(matches!(err, ArchiveError::InvalidArchive(_)), "{err:?}");
    assert!(err.to_string().contains("central directory"), "{err}");

    // A policy entry-count cap fires before the directory buffer is read.
    let bytes = zip_with(&[("a", b"1"), ("b", b"2")]);
    let strict = SecurityPolicy {
        max_entry_count: Some(1),
        ..SecurityPolicy::default()
    };
    let err = ZipStreamReader::new_with_policy(Cursor::new(&bytes), &strict)
        .err()
        .unwrap();
    assert!(err.to_string().contains("entry limit"), "{err}");
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "omnizip-zip-packages-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn python_available() -> bool {
    Command::new("python3")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok()
}

#[test]
fn policy_open_with_policy_from_disk_round_trips() {
    let dir = temp_dir("disk");
    let path = dir.join("book.epub");
    let bytes = build_epub();
    std::fs::write(&path, &bytes).unwrap();
    let policy = SecurityPolicy::default();

    let mut r = ZipReader::open_with_policy(&path, &policy).unwrap();
    assert_eq!(r.read_entry(0).unwrap(), EPUB_MIMETYPE.as_bytes());
    let mut r_all = ZipReader::open_with_policy(&path, &policy).unwrap();
    assert_eq!(r_all.entries().unwrap().len(), 4);
    for i in 0..4 {
        r_all.read_entry(i).unwrap();
    }

    let mut sr = ZipStreamReader::<std::fs::File>::open_with_policy(&path, &policy).unwrap();
    assert_eq!(sr.read_entry(0).unwrap(), EPUB_MIMETYPE.as_bytes());
    let mut sr_all = ZipStreamReader::<std::fs::File>::open_with_policy(&path, &policy).unwrap();
    assert_eq!(sr_all.entries().len(), 4);
    for i in 0..4 {
        let mut got = Vec::new();
        sr_all.open_entry(i).unwrap().read_to_end(&mut got).unwrap();
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn python_zipfile_and_unzip_interop() {
    let dir = temp_dir("interop");
    let packages: Vec<(&str, Vec<u8>, &str, Vec<(&str, i64)>)> = vec![
        (
            "book.epub",
            build_epub(),
            EPUB_MIMETYPE,
            vec![
                ("mimetype", 0),
                ("META-INF/container.xml", 8),
                ("OEBPS/content.opf", 8),
                ("OEBPS/cover.png", 0),
            ],
        ),
        (
            "book.idml",
            build_idml(),
            IDML_MIMETYPE,
            vec![
                ("mimetype", 0),
                ("META-INF/container.xml", 8),
                ("designmap.xml", 8),
                ("Resources/Styles.xml", 8),
                ("Spreads/Spread_ud1.xml", 8),
                ("Stories/Story_ub1.xml", 8),
                ("Resources/Image.tif", 0),
            ],
        ),
    ];

    for (file_name, bytes, mime, expected) in &packages {
        let path = dir.join(*file_name);
        std::fs::write(&path, bytes).unwrap();

        if python_available() {
            let script = r#"
import sys, zipfile
path, mime = sys.argv[1], sys.argv[2]
specs = sys.argv[3:]
z = zipfile.ZipFile(path)
infos = z.infolist()
names = [i.filename for i in infos]
expected_names = [s.rsplit(':', 1)[0] for s in specs]
assert names == expected_names, (names, expected_names)
first = infos[0]
assert first.filename == 'mimetype', first.filename
assert first.compress_type == zipfile.ZIP_STORED, first.compress_type
assert first.extra == b'', first.extra
assert z.read(first) == mime.encode(), z.read(first)
assert z.testzip() is None, z.testzip()
assert all((i.flag_bits & 0x08) == 0 for i in infos), [hex(i.flag_bits) for i in infos]
for spec in specs:
    name, method = spec.rsplit(':', 1)
    info = z.getinfo(name)
    assert info.compress_type == int(method), (name, info.compress_type, int(method))
z.close()
"#;
            let mut cmd = Command::new("python3");
            cmd.arg("-I").arg("-c").arg(script).arg(&path).arg(*mime);
            for (name, method) in expected {
                cmd.arg(format!("{name}:{method}"));
            }
            let output = cmd.output().expect("run python3");
            assert!(
                output.status.success(),
                "python zipfile checks failed for {file_name}: {}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        } else {
            eprintln!("skip: python3 not installed");
        }

        let unzip = Command::new("unzip")
            .arg("-t")
            .arg(&path)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        match unzip {
            Ok(status) => assert!(status.success(), "unzip -t failed for {file_name}"),
            Err(_) => eprintln!("skip: unzip not installed"),
        }
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn package_writer_supports_directories_and_symlinks_with_fixed_attrs() {
    // Directory entries in package mode get 0755 | DOS directory flag and
    // the fixed DOS timestamp; entry kinds still round-trip.
    let opts = WriteOptions::deterministic().with_mtime(1_700_000_000);
    let mut w = ZipWriter::package();
    w.add_epub_mimetype().unwrap();
    w.add_directory(&NewEntry::directory("OEBPS", &opts), &opts)
        .unwrap();
    w.add_file(&NewEntry::file("OEBPS/a.txt", &opts), b"a", &opts)
        .unwrap();
    let bytes = w.finish_bytes().unwrap();
    let entries = ZipReader::from_bytes(&bytes).unwrap().entries().unwrap();
    assert_eq!(entries[1].name, "OEBPS/");
    assert_eq!(entries[1].kind, EntryKind::Directory);
    assert_eq!(entries[1].dos_date, Some(0x21));
    assert_eq!(entries[1].attributes, Some((0o755 << 16) | 0x10));
}
