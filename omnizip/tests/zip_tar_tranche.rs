#![cfg(all(feature = "archive_core", feature = "zip", feature = "tar"))]
//! Integration fixtures and interop tests for issue #1030: ZIP methods
//! 98 (PPMd), 99 (LZFSE boundary; AES still supported) and 91 (ZEE
//! boundary), plus sparse TAR validation/rejection.
//!
//! Fixture provenance (all in `tests/fixtures/zip_tar_tranche/`):
//! - `ppmd_7zz.zip`: `7zz 26.00 a -tzip -mm=PPMd -mx=9` over a file
//!   containing `"hello ppmd zip\n"` repeated 100 times (1500 bytes).
//!   Method 98, version 63, parameter word `0b 10` (order 12, 1 MiB,
//!   CUT_OFF restoration), 28-byte payload.
//! - `lzfse_method99_ipa.zip`: hand-built central/local headers with
//!   method 99 and NO 0x9901 AES extra, payload starting with LZFSE
//!   block magic `bvx2` (Apple IPA convention from APPNOTE E.7).
//! - `zee_method91.zip`: hand-built method 91 entry carrying the
//!   APPNOTE 6.3.11 0x9101 extra field in both local and central
//!   headers (`"ZE"`, SuiteID 1, inner method 8, flags 0), 51-byte
//!   opaque encrypted payload.
//! - `sparse_old_gnu.tar`, `sparse_old_gnu_extended.tar`: old GNU
//!   `typeflag 'S'` sparse member (2 chunks; and 5 chunks using one
//!   extension header). Both are listed as sparse by 7-Zip 26.00;
//!   `sparse_old_gnu.tar` is also listed by bsdtar 3.5.3.
//! - `sparse_old_gnu_bad_size.tar`: same header with the stored size
//!   field changed to 99 so it no longer equals the chunk sum.
//! - `sparse_pax_01.tar`: pax 0.1 (`GNU.sparse.size`,
//!   `GNU.sparse.numblocks`, `GNU.sparse.map`, `GNU.sparse.name`);
//!   listed as a 200-byte sparse file by bsdtar 3.5.3.
//! - `sparse_pax_01_bad_map.tar`: pax 0.1 whose map chunk exceeds the
//!   realsize (300+4 > 200).
//! - `sparse_pax_10.tar`: pax 1.0 (`GNU.sparse.major=1`,
//!   `GNU.sparse.minor=0`, `GNU.sparse.name`,
//!   `GNU.sparse.realsize`) with the 2-entry map in the first 512-byte
//!   block of the entry data; listed as a 200-byte sparse file by
//!   bsdtar 3.5.3.

use omnizip::archive_core::security::SecurityPolicy;
use omnizip::archive_core::{
    ArchiveError, ArchiveReader, ArchiveWriter, EntryKind, NewEntry, WriteOptions,
};
use omnizip::tar::{TarReader, TarStreamReader, TarWriter};
use omnizip::zip::{ZipMethod, ZipReader, ZipStreamReader, ZipWriter};
use std::io::Read as _;
use std::path::PathBuf;
use std::process::Command;

const PPMD_7ZZ: &[u8] = include_bytes!("fixtures/zip_tar_tranche/ppmd_7zz.zip");
const LZFSE_METHOD99_IPA: &[u8] = include_bytes!("fixtures/zip_tar_tranche/lzfse_method99_ipa.zip");
const ZEE_METHOD91: &[u8] = include_bytes!("fixtures/zip_tar_tranche/zee_method91.zip");
const SPARSE_OLD_GNU: &[u8] = include_bytes!("fixtures/zip_tar_tranche/sparse_old_gnu.tar");
const SPARSE_OLD_GNU_EXTENDED: &[u8] =
    include_bytes!("fixtures/zip_tar_tranche/sparse_old_gnu_extended.tar");
const SPARSE_OLD_GNU_BAD_SIZE: &[u8] =
    include_bytes!("fixtures/zip_tar_tranche/sparse_old_gnu_bad_size.tar");
const SPARSE_PAX_01: &[u8] = include_bytes!("fixtures/zip_tar_tranche/sparse_pax_01.tar");
const SPARSE_PAX_01_BAD_MAP: &[u8] =
    include_bytes!("fixtures/zip_tar_tranche/sparse_pax_01_bad_map.tar");
const SPARSE_PAX_10: &[u8] = include_bytes!("fixtures/zip_tar_tranche/sparse_pax_10.tar");

fn tool_available(tool: &str) -> bool {
    Command::new(tool)
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok()
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "omnizip-tranche-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn opts() -> WriteOptions {
    WriteOptions::deterministic().with_mtime(1_700_000_000)
}

fn ppmd_payload() -> Vec<u8> {
    let mut data = Vec::new();
    for i in 0..2000u32 {
        data.extend_from_slice(
            format!("record {i:05}: the quick brown fox jumps over the lazy dog\n").as_bytes(),
        );
    }
    data
}

#[test]
fn reads_7zz_ppmd_method98_fixture() {
    let expected = b"hello ppmd zip\n".repeat(100);
    let mut reader = ZipReader::from_bytes(PPMD_7ZZ).unwrap();
    let entries = reader.entries().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "hello.txt");
    assert_eq!(entries[0].method, Some(98));
    assert_eq!(entries[0].size, Some(1500));
    assert_eq!(reader.read_entry(0).unwrap(), expected);

    let mut stream = ZipStreamReader::new(std::io::Cursor::new(PPMD_7ZZ)).unwrap();
    assert_eq!(stream.entries()[0].method, Some(98));
    assert_eq!(stream.read_entry(0).unwrap(), expected);
    let mut streamed = Vec::new();
    stream
        .open_entry(0)
        .unwrap()
        .read_to_end(&mut streamed)
        .unwrap();
    assert_eq!(streamed, expected);
}

#[test]
fn ppmd_method98_writer_round_trip_and_7zz_interop() {
    let data = ppmd_payload();
    let o = opts();
    let mut writer = ZipWriter::new().with_method(ZipMethod::Ppmd);
    writer
        .add_file(&NewEntry::file("data.txt", &o), &data, &o)
        .unwrap();
    let bytes = writer.finish_bytes().unwrap();

    // Version needed 6.3 (63) and method 98 on the local header.
    let local = bytes
        .windows(4)
        .position(|w| w == [0x50, 0x4b, 0x03, 0x04])
        .expect("local header");
    assert_eq!(u16::from_le_bytes([bytes[local + 4], bytes[local + 5]]), 63);
    assert_eq!(u16::from_le_bytes([bytes[local + 8], bytes[local + 9]]), 98);
    // ~118 KiB input normalizes to order 8, 2 MiB arena, RESTART:
    // (8 - 1) + ((2 - 1) << 4) = 23.
    let name_len = usize::from(u16::from_le_bytes([bytes[local + 26], bytes[local + 27]]));
    assert_eq!(
        u16::from_le_bytes([bytes[local + 30 + name_len], bytes[local + 31 + name_len]]),
        0x0017
    );

    let mut reader = ZipReader::from_bytes(&bytes).unwrap();
    assert_eq!(reader.entries().unwrap()[0].method, Some(98));
    assert_eq!(reader.read_entry(0).unwrap(), data);

    let dir = temp_dir("ppmd");
    let zip_path = dir.join("ours.zip");
    std::fs::write(&zip_path, &bytes).unwrap();

    if tool_available("7zz") {
        let out = dir.join("out");
        let status = Command::new("7zz")
            .arg("x")
            .arg(format!("-o{}", out.display()))
            .arg(&zip_path)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "7zz failed to extract our method 98 ZIP");
        assert_eq!(std::fs::read(out.join("data.txt")).unwrap(), data);

        let input = dir.join("seven_input.txt");
        std::fs::write(&input, &data).unwrap();
        let seven_zip = dir.join("seven.zip");
        let status = Command::new("7zz")
            .args(["a", "-tzip", "-mm=PPMd", "-mx=9"])
            .arg(&seven_zip)
            .arg(&input)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "7zz failed to create PPMd ZIP");
        let seven_bytes = std::fs::read(&seven_zip).unwrap();
        let mut reader = ZipReader::from_bytes(&seven_bytes).unwrap();
        let entries = reader.entries().unwrap();
        let idx = entries
            .iter()
            .position(|e| e.name == "seven_input.txt")
            .unwrap();
        assert_eq!(entries[idx].method, Some(98));
        assert_eq!(reader.read_entry(idx).unwrap(), data);
    } else {
        eprintln!("skip: 7zz not installed");
    }

    if tool_available("python3") {
        let output = Command::new("python3")
            .args([
                "-I",
                "-c",
                "import sys, zipfile\n\
                 z = zipfile.ZipFile(sys.argv[1])\n\
                 i = z.infolist()[0]\n\
                 print(i.filename, i.compress_type, i.file_size)\n",
                zip_path.to_str().unwrap(),
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "python zipfile rejected our method 98 ZIP"
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert_eq!(stdout.trim(), format!("data.txt 98 {}", data.len()));
    } else {
        eprintln!("skip: python3 not installed");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn method99_aes_supported_and_ipa_lzfse_boundary() {
    // WinZip AES method 99 with 0x9901 stays fully supported.
    let o = opts();
    let plain = b"aes method 99 still works\n".repeat(20);
    let mut writer = ZipWriter::new().with_password("tranche-secret");
    writer
        .add_file(&NewEntry::file("secret.txt", &o), &plain, &o)
        .unwrap();
    let aes = writer.finish_bytes().unwrap();
    let mut reader = ZipReader::from_bytes(&aes).unwrap();
    assert_eq!(reader.entries().unwrap()[0].method, Some(99));
    let err = reader.read_entry(0).unwrap_err();
    assert!(matches!(err, ArchiveError::Security(_)), "{err:?}");
    reader.set_password("tranche-secret");
    assert_eq!(reader.read_entry(0).unwrap(), plain);

    // Method 99 without 0x9901 on an IPA archive is LZFSE, never treated
    // as AES (no password prompt). This hand-built fixture carries a
    // placeholder 32-byte payload starting with `bvx2`, so the LZFSE
    // decoder rejects it as an invalid archive rather than asking for a
    // password. A well-formed IPA entry round-trips in `tests/lzfse.rs`.
    let mut reader = ZipReader::from_bytes(LZFSE_METHOD99_IPA).unwrap();
    let entries = reader.entries().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "Payload/Example.app/Example");
    assert_eq!(entries[0].method, Some(99));
    let err = reader.read_entry(0).unwrap_err();
    assert!(matches!(err, ArchiveError::InvalidArchive(_)), "{err:?}");
    let msg = err.to_string();
    assert!(msg.contains("lzfse"), "missing lzfse in: {msg}");
    assert!(!msg.contains("password"), "{msg}");

    let mut stream = ZipStreamReader::new(std::io::Cursor::new(LZFSE_METHOD99_IPA)).unwrap();
    let err = stream.read_entry(0).unwrap_err();
    assert!(matches!(err, ArchiveError::InvalidArchive(_)), "{err:?}");
    assert!(err.to_string().contains("lzfse"));

    // A non-LZFSE payload under method 99 also fails in the LZFSE
    // decoder, never in AES decryption.
    let mut no_magic = LZFSE_METHOD99_IPA.to_vec();
    let magic_at = no_magic
        .windows(4)
        .position(|w| w == b"bvx2")
        .expect("fixture payload magic");
    no_magic[magic_at] = b'X';
    let mut reader = ZipReader::from_bytes(&no_magic).unwrap();
    let err = reader.read_entry(0).unwrap_err();
    assert!(matches!(err, ArchiveError::InvalidArchive(_)), "{err:?}");
    assert!(err.to_string().contains("lzfse"), "{err}");
}

#[test]
fn method91_zee_extra_detected_with_explicit_boundary() {
    let mut reader = ZipReader::from_bytes(ZEE_METHOD91).unwrap();
    let entries = reader.entries().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].name, "secret.dat");
    assert_eq!(entries[0].method, Some(91));

    let err = reader.read_entry(0).unwrap_err();
    assert!(
        matches!(err, ArchiveError::UnsupportedFeature { .. }),
        "{err:?}"
    );
    let msg = err.to_string();
    for needle in [
        "method 91",
        "Visware",
        "ZEE",
        "ZEE-1",
        "inner method 8",
        "external ZEE specification",
    ] {
        assert!(msg.contains(needle), "missing {needle:?} in: {msg}");
    }
    assert!(!msg.contains("password"), "{msg}");

    let mut stream = ZipStreamReader::new(std::io::Cursor::new(ZEE_METHOD91)).unwrap();
    let err = stream.read_entry(0).unwrap_err();
    assert!(
        matches!(err, ArchiveError::UnsupportedFeature { .. }),
        "{err:?}"
    );

    // Extraction surfaces the same boundary and writes nothing.
    let dir = temp_dir("zee");
    let err = reader
        .extract_to(&dir, &SecurityPolicy::default())
        .unwrap_err();
    assert!(
        matches!(err, ArchiveError::UnsupportedFeature { .. }),
        "{err:?}"
    );
    assert!(!dir.join("secret.dat").exists());
    let _ = std::fs::remove_dir_all(&dir);

    // Malformed 0x9101 payload (bad "ZE" signature) is a structural error.
    let mut bad = ZEE_METHOD91.to_vec();
    let mut i = 0usize;
    while i + 6 <= bad.len() {
        if bad[i..i + 4] == [0x01, 0x91, 0x08, 0x00] && &bad[i + 4..i + 6] == b"ZE" {
            bad[i + 4] = b'X';
            i += 6;
        } else {
            i += 1;
        }
    }
    let mut reader = ZipReader::from_bytes(&bad).unwrap();
    let err = reader.read_entry(0).unwrap_err();
    assert!(matches!(err, ArchiveError::InvalidArchive(_)), "{err:?}");
    assert!(err.to_string().contains("ZEE"), "{err}");
}

fn assert_sparse_unsupported(bytes: &[u8], needles: &[&str]) {
    let err = TarReader::from_bytes(bytes).err().unwrap();
    assert!(
        matches!(err, ArchiveError::UnsupportedFeature { .. }),
        "{err:?}"
    );
    let msg = err.to_string();
    for needle in needles {
        assert!(msg.contains(needle), "missing {needle:?} in: {msg}");
    }
    let mut stream = TarStreamReader::new(std::io::Cursor::new(bytes));
    let err = stream.next_entry().unwrap_err();
    assert!(
        matches!(err, ArchiveError::UnsupportedFeature { .. }),
        "{err:?}"
    );
    let msg = err.to_string();
    for needle in needles {
        assert!(msg.contains(needle), "stream missing {needle:?} in: {msg}");
    }
}

#[test]
fn sparse_tar_headers_reject_with_unsupported_feature() {
    assert_sparse_unsupported(
        SPARSE_OLD_GNU,
        &["GNU sparse", "old GNU sparse", "typeflag 'S'"],
    );
    assert_sparse_unsupported(
        SPARSE_OLD_GNU_EXTENDED,
        &["GNU sparse", "old GNU sparse", "typeflag 'S'"],
    );
    assert_sparse_unsupported(
        SPARSE_PAX_01,
        &["GNU sparse", "pax GNU.sparse 0.1", "sparse_pax01.bin"],
    );
    assert_sparse_unsupported(
        SPARSE_PAX_10,
        &["GNU sparse", "pax GNU.sparse 1.0", "sparse_pax10.bin"],
    );
}

#[test]
fn malformed_sparse_tar_headers_reject_as_invalid() {
    let err = TarReader::from_bytes(SPARSE_OLD_GNU_BAD_SIZE)
        .err()
        .unwrap();
    assert!(matches!(err, ArchiveError::InvalidArchive(_)), "{err:?}");
    assert!(err.to_string().contains("GNU sparse"), "{err}");

    let err = TarReader::from_bytes(SPARSE_PAX_01_BAD_MAP).err().unwrap();
    assert!(matches!(err, ArchiveError::InvalidArchive(_)), "{err:?}");
    assert!(err.to_string().contains("GNU sparse"), "{err}");

    let mut stream = TarStreamReader::new(std::io::Cursor::new(SPARSE_PAX_01_BAD_MAP));
    assert!(matches!(
        stream.next_entry().unwrap_err(),
        ArchiveError::InvalidArchive(_)
    ));

    // Bad isextended byte on the old GNU header.
    let mut bad_isext = SPARSE_OLD_GNU.to_vec();
    bad_isext[482] = 2;
    bad_isext[148..156].fill(b' ');
    let sum: u32 = bad_isext[..512].iter().map(|&b| u32::from(b)).sum();
    let chk = format!("{sum:06o}\0 ");
    bad_isext[148..156].copy_from_slice(&chk.as_bytes()[..8]);
    let err = TarReader::from_bytes(&bad_isext).err().unwrap();
    assert!(matches!(err, ArchiveError::InvalidArchive(_)), "{err:?}");
    assert!(err.to_string().contains("isextended"), "{err}");

    // Old GNU header claiming an extension block when none is present
    // (the body bytes are not a valid sparse extension header).
    let mut promised_ext = SPARSE_OLD_GNU.to_vec();
    promised_ext[482] = 1;
    promised_ext[148..156].fill(b' ');
    let sum: u32 = promised_ext[..512].iter().map(|&b| u32::from(b)).sum();
    let chk = format!("{sum:06o}\0 ");
    promised_ext[148..156].copy_from_slice(&chk.as_bytes()[..8]);
    let err = TarReader::from_bytes(&promised_ext).err().unwrap();
    assert!(matches!(err, ArchiveError::InvalidArchive(_)), "{err:?}");
}

#[test]
fn tar_writer_rejects_sparse_entries() {
    let o = opts();
    let mut writer = TarWriter::new();
    let sparse = NewEntry::new("sparse.bin", EntryKind::Other(b'S'), &o);
    let err = writer.add_file(&sparse, b"condensed", &o).unwrap_err();
    assert!(
        matches!(err, ArchiveError::UnsupportedFeature { .. }),
        "{err:?}"
    );
    assert!(err.to_string().contains("sparse"), "{err}");

    // Ordinary entries still write and round-trip.
    let mut writer = TarWriter::new();
    writer
        .add_file(&NewEntry::file("plain.txt", &o), b"plain", &o)
        .unwrap();
    let bytes = writer.finish_bytes().unwrap();
    let mut reader = TarReader::from_bytes(&bytes).unwrap();
    assert_eq!(reader.read_entry(0).unwrap(), b"plain");
}

#[test]
fn sparse_tar_fixtures_interop_with_bsdtar() {
    if !tool_available("bsdtar") {
        eprintln!("skip: bsdtar not installed");
        return;
    }
    let dir = temp_dir("sparse-bsdtar");
    for (name, bytes, expect) in [
        ("old_gnu.tar", SPARSE_OLD_GNU, "sparse.bin"),
        ("pax_01.tar", SPARSE_PAX_01, "sparse_pax01.bin"),
        ("pax_10.tar", SPARSE_PAX_10, "sparse_pax10.bin"),
    ] {
        let path: PathBuf = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        let output = Command::new("bsdtar")
            .arg("-tf")
            .arg(&path)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "bsdtar rejected {name}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains(expect),
            "bsdtar listing for {name}: {stdout}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn sparse_tar_extended_fixture_interop_with_7zz() {
    if !tool_available("7zz") {
        eprintln!("skip: 7zz not installed");
        return;
    }
    let dir = temp_dir("sparse-7zz");
    let path = dir.join("extended.tar");
    std::fs::write(&path, SPARSE_OLD_GNU_EXTENDED).unwrap();
    let output = Command::new("7zz").arg("l").arg(&path).output().unwrap();
    assert!(
        output.status.success(),
        "7zz rejected extended sparse tar: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("sparse_ext.bin"), "{stdout}");
    let _ = std::fs::remove_dir_all(&dir);
}
