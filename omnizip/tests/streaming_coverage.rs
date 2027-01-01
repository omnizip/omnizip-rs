#![cfg(all(
    feature = "extraction",
    feature = "tar",
    feature = "zip",
    feature = "sevenzip",
    feature = "rar",
    feature = "zstd",
    feature = "bzip2",
    feature = "lzma",
    feature = "lzfse"
))]
#![forbid(unsafe_code)]
//! Integration coverage for the extended bounded streaming paths
//! (issue #1090):
//!
//! - ZIP `ZipStreamReader::open_entry` / `ZipEntryStream` streams bzip2
//!   (method 12), Zstandard (methods 93 and legacy 20) and Apple IPA
//!   LZFSE (method 99, no AES extra) entries with the same policy /
//!   budget / CRC behaviour as STORE/DEFLATE. LZMA, XZ, Deflate64, PPMd
//!   and encrypted entries stay on the bounded buffered fallback.
//! - Compressed TAR wrappers: `.tar.zst`/`.tzst`, `.tar.bz2`/`.tbz2`/
//!   `.tbz` stream through the block bzip2 / zstd decoders and
//!   `TarStreamReader`; `.tar.xz`/`.txz` is the policy-bounded buffered
//!   fallback; `.gz`, `.bz2`, `.zst`, `.xz` single-file streams extract
//!   to one file named after the archive minus its last extension.
//! - Solid 7z/RAR: `SecurityPolicy::max_solid_folder_size` caps the
//!   decoded solid folder / dictionary window, and `extract_to` decodes
//!   solid folders/streams sequentially without the cache clone.

use omnizip::archive_core::security::SecurityPolicy;
use omnizip::archive_core::{ArchiveError, ArchiveReader, ArchiveWriter, EntryKind, NewEntry};
use omnizip::extraction::{extract_to_dir, extract_to_dir_with_policy, Error, StreamFormat};
use omnizip::tar::TarWriter;
use omnizip::zip::{ZipMethod, ZipStreamReader, ZipWriter};
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "omnizip-stream-cov-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn write_options() -> omnizip::archive_core::write_options::WriteOptions {
    omnizip::archive_core::write_options::WriteOptions::deterministic().with_mtime(1_700_000_000)
}

fn pattern(len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| ((i as u32 * 37 + (i as u32) / 7) % 251) as u8)
        .collect()
}

#[derive(Debug, PartialEq, Eq)]
enum EntrySnap {
    Dir,
    File(Vec<u8>),
    Symlink(PathBuf),
}

fn snapshot(root: &Path) -> Vec<(String, EntrySnap)> {
    fn walk(root: &Path, dir: &Path, out: &mut Vec<(String, EntrySnap)>) {
        let mut entries: Vec<_> = std::fs::read_dir(dir)
            .expect("read_dir")
            .map(|entry| entry.expect("dir entry"))
            .collect();
        entries.sort_by_key(std::fs::DirEntry::file_name);
        for entry in entries {
            let path = entry.path();
            let rel = path
                .strip_prefix(root)
                .expect("rel path")
                .to_string_lossy()
                .replace('\\', "/");
            let meta = std::fs::symlink_metadata(&path).expect("symlink_metadata");
            if meta.file_type().is_symlink() {
                out.push((rel, EntrySnap::Symlink(std::fs::read_link(&path).unwrap())));
            } else if meta.is_dir() {
                out.push((rel, EntrySnap::Dir));
                walk(root, &path, out);
            } else {
                out.push((rel, EntrySnap::File(std::fs::read(&path).unwrap())));
            }
        }
    }
    let mut out = Vec::new();
    walk(root, root, &mut out);
    out
}

// ---- ZIP streaming methods ----------------------------------------------

fn zip_for(
    o: &omnizip::archive_core::write_options::WriteOptions,
    method: ZipMethod,
    entries: &[(&str, &[u8])],
) -> Vec<u8> {
    let mut w = ZipWriter::new().with_method(method);
    for (name, data) in entries {
        w.add_file(&NewEntry::file(*name, o), data, o).unwrap();
    }
    w.finish_bytes().unwrap()
}

fn find_tag(bytes: &[u8], tag: u32) -> usize {
    bytes
        .windows(4)
        .position(|w| w == tag.to_le_bytes())
        .expect("zip record signature present")
}

fn local_payload_range(bytes: &[u8]) -> (usize, usize) {
    let local = find_tag(bytes, 0x0403_4B50);
    let csize = u32::from_le_bytes(bytes[local + 18..local + 22].try_into().unwrap()) as usize;
    let name_len = usize::from(u16::from_le_bytes([bytes[local + 26], bytes[local + 27]]));
    let extra_len = usize::from(u16::from_le_bytes([bytes[local + 28], bytes[local + 29]]));
    (local + 30 + name_len + extra_len, csize)
}

fn patch_zip_method(bytes: &mut [u8], method: u16) {
    let local = find_tag(bytes, 0x0403_4B50);
    bytes[local + 8..local + 10].copy_from_slice(&method.to_le_bytes());
    let central = find_tag(bytes, 0x0201_4B50);
    bytes[central + 10..central + 12].copy_from_slice(&method.to_le_bytes());
}

/// Overwrite each entry's local- and central-directory declared
/// uncompressed size (single-segment archives whose local records are
/// laid out in entry order, as `ZipWriter` emits them).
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
fn zip_streams_bzip2_zstd_lzfse_and_legacy_zstd() {
    let o = write_options();
    let big = pattern(180_000);
    let small = b"small payload\n".to_vec();
    for method in [ZipMethod::Bzip2, ZipMethod::Zstd, ZipMethod::Lzfse] {
        let bytes = zip_for(
            &o,
            method,
            &[("big.bin", big.as_slice()), ("small.txt", small.as_slice())],
        );
        let mut sr = ZipStreamReader::new(Cursor::new(bytes.as_slice())).unwrap();
        assert_eq!(sr.entries().len(), 2);
        assert_eq!(sr.read_entry(0).unwrap(), big, "{method:?} read_entry");

        let mut stream = sr.open_entry(0).unwrap();
        let mut got = Vec::new();
        let mut buf = [0u8; 257];
        loop {
            let n = stream.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            got.extend_from_slice(&buf[..n]);
        }
        assert_eq!(got, big, "{method:?} streamed bytes");

        // Partial read followed by drop; the next open re-seeks.
        {
            let mut partial = sr.open_entry(0).unwrap();
            let mut head = vec![0u8; 64];
            partial.read_exact(&mut head).unwrap();
            assert_eq!(&head[..], &big[..64], "{method:?} partial head");
        }
        let mut second = Vec::new();
        sr.open_entry(1).unwrap().read_to_end(&mut second).unwrap();
        assert_eq!(second, small, "{method:?} next entry after partial read");
    }

    // Legacy Zstandard method 20 streams with the same decoder.
    let bytes = zip_for(&o, ZipMethod::Zstd, &[("z.bin", big.as_slice())]);
    let mut legacy = bytes.clone();
    patch_zip_method(&mut legacy, 20);
    let mut sr = ZipStreamReader::new(Cursor::new(legacy.as_slice())).unwrap();
    assert_eq!(sr.entries()[0].method, Some(20));
    let mut got = Vec::new();
    sr.open_entry(0).unwrap().read_to_end(&mut got).unwrap();
    assert_eq!(got, big);
    assert_eq!(sr.read_entry(0).unwrap(), big);
}

#[test]
fn zip_streamed_methods_verify_crc_and_reject_corruption() {
    let o = write_options();
    let payload = pattern(40_000);
    for method in [ZipMethod::Bzip2, ZipMethod::Zstd, ZipMethod::Lzfse] {
        // Wrong stored CRC: the stream decodes fully and fails at EOF.
        let mut bytes = zip_for(&o, method, &[("data.bin", payload.as_slice())]);
        let local = find_tag(&bytes, 0x0403_4B50);
        let stored = u32::from_le_bytes(bytes[local + 14..local + 18].try_into().unwrap());
        let bad = stored ^ 0xFFFF_FFFF;
        bytes[local + 14..local + 18].copy_from_slice(&bad.to_le_bytes());
        let central = find_tag(&bytes, 0x0201_4B50);
        bytes[central + 16..central + 20].copy_from_slice(&bad.to_le_bytes());
        let mut sr = ZipStreamReader::new(Cursor::new(bytes.as_slice())).unwrap();
        let err = sr
            .open_entry(0)
            .unwrap()
            .read_to_end(&mut Vec::new())
            .expect_err("bad stored CRC must be rejected at stream end");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData, "{method:?}");
        assert!(err.to_string().contains("stored"), "{method:?}: {err}");

        // Corrupt compressed bytes: the decoder errors (or the CRC
        // check catches the changed plaintext) before EOF.
        let mut corrupt = zip_for(&o, method, &[("data.bin", payload.as_slice())]);
        let (start, csize) = local_payload_range(&corrupt);
        corrupt[start + csize / 2] ^= 0xFF;
        let mut sr = ZipStreamReader::new(Cursor::new(corrupt.as_slice())).unwrap();
        let err = sr
            .open_entry(0)
            .unwrap()
            .read_to_end(&mut Vec::new())
            .expect_err("corrupt compressed payload must fail");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData, "{method:?}");
    }
}

#[test]
fn zip_streamed_methods_are_policy_bounded() {
    let o = write_options();
    let zeros = vec![0u8; 1 << 20];
    for method in [ZipMethod::Bzip2, ZipMethod::Zstd, ZipMethod::Lzfse] {
        // Lying declared size: parse-time caps pass, the streaming
        // decoder's output accounting must stop at the real limit.
        let mut bomb = zip_for(&o, method, &[("bomb.bin", zeros.as_slice())]);
        patch_declared_sizes(&mut bomb, &[16]);
        let cap = SecurityPolicy {
            max_entry_size: Some(4096),
            max_total_size: Some(4096),
            max_ratio: None,
            ratio_grace_bytes: 0,
            ..SecurityPolicy::default()
        };
        let mut sr = ZipStreamReader::new_with_policy(Cursor::new(bomb.as_slice()), &cap).unwrap();
        let err = sr
            .open_entry(0)
            .unwrap()
            .read_to_end(&mut Vec::new())
            .expect_err("lying-header streamed entry must hit the output limit");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData, "{method:?}");
        assert!(err.to_string().contains("4096"), "{method:?}: {err}");

        // Through extract_to_dir: rejected as a Security error and the
        // partial destination file is removed.
        let base = temp_dir(&format!("zipbomb-{method:?}"));
        let path = base.join("bomb.zip");
        std::fs::write(&path, &bomb).unwrap();
        let out = base.join("out");
        let err = extract_to_dir_with_policy(&path, &out, &cap)
            .expect_err("streamed ZIP bomb must be rejected by extraction");
        assert!(
            matches!(err, Error::Archive(ArchiveError::Security(_))),
            "{method:?}: {err:?}"
        );
        assert!(
            !out.join("bomb.bin").exists(),
            "{method:?}: partial output must be removed"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    // Shared cumulative budget across two streamed entries whose
    // declared sizes lie (each claims 16 bytes, each really 10,000).
    let payload = pattern(10_000);
    let mut two = zip_for(
        &o,
        ZipMethod::Zstd,
        &[("a.bin", payload.as_slice()), ("b.bin", payload.as_slice())],
    );
    patch_declared_sizes(&mut two, &[16, 16]);
    let budget_cap = SecurityPolicy {
        max_entry_size: Some(15_000),
        max_total_size: Some(15_000),
        max_ratio: None,
        ratio_grace_bytes: 0,
        ..SecurityPolicy::default()
    };
    let mut sr =
        ZipStreamReader::new_with_policy(Cursor::new(two.as_slice()), &budget_cap).unwrap();
    let mut first = Vec::new();
    sr.open_entry(0).unwrap().read_to_end(&mut first).unwrap();
    assert_eq!(first, payload);
    let err = sr
        .open_entry(1)
        .unwrap()
        .read_to_end(&mut Vec::new())
        .expect_err("second streamed entry must hit the shared budget");
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    assert!(err.to_string().contains("limit"), "{err}");
}

// ---- Compressed TAR wrappers and single-file streams ---------------------

fn sample_tar() -> (Vec<u8>, u64) {
    let o = write_options();
    let big = pattern(120_000);
    let mut w = TarWriter::new();
    w.add_directory(&NewEntry::directory("dir", &o), &o)
        .unwrap();
    w.add_file(&NewEntry::file("dir/hello.txt", &o), &big, &o)
        .unwrap();
    w.add_file(&NewEntry::file("root.txt", &o), b"root payload\n", &o)
        .unwrap();
    w.add_hardlink(&NewEntry::hardlink("hard.txt", "root.txt", &o), &o)
        .unwrap();
    let tar_bytes = w.finish_bytes().unwrap();
    let expected = (big.len() + b"root payload\n".len()) as u64;
    (tar_bytes, expected)
}

#[test]
fn extract_to_dir_streams_compressed_tar_wrappers() {
    let base = temp_dir("tarwrappers");
    let (tar_bytes, expected_bytes) = sample_tar();
    let reference_tar = base.join("ref.tar");
    std::fs::write(&reference_tar, &tar_bytes).unwrap();
    let reference_dir = base.join("ref");
    extract_to_dir(&reference_tar, &reference_dir).unwrap();
    let ref_snapshot = snapshot(&reference_dir);

    let zst = omnizip::zstd::compress(&tar_bytes, omnizip::zstd::ZstdLevel::Default).unwrap();
    let bz2 = omnizip::bzip2::compress_framed(&tar_bytes, 9).unwrap();
    let xz = omnizip::lzma::xz_compress(&tar_bytes).unwrap();
    let cases: [(&str, &[u8], StreamFormat); 7] = [
        ("sample.tar.zst", &zst, StreamFormat::TarZst),
        ("sample.tzst", &zst, StreamFormat::TarZst),
        ("sample.tar.bz2", &bz2, StreamFormat::TarBz2),
        ("sample.tbz2", &bz2, StreamFormat::TarBz2),
        ("sample.tbz", &bz2, StreamFormat::TarBz2),
        ("sample.tar.xz", &xz, StreamFormat::TarXz),
        ("sample.txz", &xz, StreamFormat::TarXz),
    ];
    for (name, data, format) in cases {
        let path = base.join(name);
        std::fs::write(&path, data).unwrap();
        let out = base.join(format!("out-{}", name.replace('.', "_")));
        let stats = extract_to_dir(&path, &out).unwrap();
        assert_eq!(stats.format, format, "{name}");
        assert_eq!(stats.entries, 4, "{name}");
        assert_eq!(stats.files, 2, "{name}");
        assert_eq!(stats.directories, 1, "{name}");
        assert_eq!(stats.hard_links, 1, "{name}");
        assert_eq!(stats.bytes_written, expected_bytes, "{name}");
        assert_eq!(snapshot(&out), ref_snapshot, "{name}");

        // Deterministic second extraction.
        let out2 = base.join(format!("out2-{}", name.replace('.', "_")));
        let stats2 = extract_to_dir(&path, &out2).unwrap();
        assert_eq!(stats, stats2, "{name}");
        assert_eq!(snapshot(&out2), ref_snapshot, "{name}");
    }
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn extract_to_dir_streams_single_file_compressed_streams() {
    let base = temp_dir("single");
    let payload = pattern(50_000);
    let cases = [
        (
            "hello.txt.zst",
            omnizip::zstd::compress(&payload, omnizip::zstd::ZstdLevel::Default).unwrap(),
            StreamFormat::Zstd,
        ),
        (
            "hello.txt.bz2",
            omnizip::bzip2::compress_framed(&payload, 9).unwrap(),
            StreamFormat::Bzip2,
        ),
        (
            "hello.txt.xz",
            omnizip::lzma::xz_compress(&payload).unwrap(),
            StreamFormat::Xz,
        ),
    ];
    for (name, data, format) in cases {
        let path = base.join(name);
        std::fs::write(&path, &data).unwrap();
        let out = base.join(format!("out-{}", name.replace('.', "_")));
        let stats = extract_to_dir(&path, &out).unwrap();
        assert_eq!(stats.format, format, "{name}");
        assert_eq!(stats.bytes_written, payload.len() as u64, "{name}");
        assert_eq!(
            std::fs::read(out.join("hello.txt")).unwrap(),
            payload,
            "{name}"
        );
    }
    let _ = std::fs::remove_dir_all(&base);
}

fn raw_tar_header(name: &str, typeflag: u8, size: u64) -> [u8; 512] {
    let mut h = [0u8; 512];
    h[..name.len()].copy_from_slice(name.as_bytes());
    h[100..108].copy_from_slice(b"0000644\0");
    h[108..116].copy_from_slice(b"0000000\0");
    h[116..124].copy_from_slice(b"0000000\0");
    h[124..136].copy_from_slice(format!("{size:011o}\0").as_bytes());
    h[136..148].copy_from_slice(b"00000000000\0");
    h[148..156].copy_from_slice(b"        ");
    h[156] = typeflag;
    let sum: u32 = h.iter().map(|&b| u32::from(b)).sum();
    h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    h
}

fn wrapped_tar(name: &str, tar: &[u8]) -> Vec<u8> {
    match name {
        "zst" => omnizip::zstd::compress(tar, omnizip::zstd::ZstdLevel::Default).unwrap(),
        "bz2" => omnizip::bzip2::compress_framed(tar, 9).unwrap(),
        "xz" => omnizip::lzma::xz_compress(tar).unwrap(),
        other => panic!("unknown wrapper {other}"),
    }
}

#[test]
fn compressed_tar_wrappers_enforce_policy() {
    let base = temp_dir("tarwrap-policy");
    for wrapper in ["zst", "bz2", "xz"] {
        // Oversized entry: rejected mid-stream; no partial file.
        let (tar_bytes, _) = sample_tar();
        let path = base.join(format!("big.tar.{wrapper}"));
        std::fs::write(&path, wrapped_tar(wrapper, &tar_bytes)).unwrap();
        let cap = SecurityPolicy {
            max_entry_size: Some(4096),
            max_total_size: Some(4096),
            max_ratio: None,
            ratio_grace_bytes: 0,
            ..SecurityPolicy::default()
        };
        let out = base.join(format!("big-out-{wrapper}"));
        let err = extract_to_dir_with_policy(&path, &out, &cap)
            .expect_err("oversized entry must be rejected in wrapped TAR");
        assert!(
            matches!(err, Error::Archive(ArchiveError::Security(_))),
            "{wrapper}: {err:?}"
        );
        assert!(
            !out.join("dir/hello.txt").exists(),
            "{wrapper}: partial file must be removed"
        );

        // Traversal entry inside the wrapped TAR is rejected.
        let mut evil = Vec::new();
        evil.extend_from_slice(&raw_tar_header("../escape.txt", b'0', 4));
        evil.extend_from_slice(b"evil");
        evil.extend_from_slice(&[0u8; 508]);
        evil.extend_from_slice(&[0u8; 1024]);
        let path = base.join(format!("evil.tar.{wrapper}"));
        std::fs::write(&path, wrapped_tar(wrapper, &evil)).unwrap();
        let out = base.join(format!("evil-out-{wrapper}"));
        let err = extract_to_dir(&path, &out)
            .expect_err("traversal entry in wrapped TAR must be rejected");
        assert!(
            matches!(err, Error::Archive(ArchiveError::Security(_))),
            "{wrapper}: {err:?}"
        );
        assert!(!out.join("../escape.txt").exists());
    }

    // The XZ wrapper fallback is also bounded by the decompressed
    // budget before the inner TAR is parsed.
    let zeros = vec![0u8; 1 << 20];
    let mut tar = Vec::new();
    tar.extend_from_slice(&raw_tar_header("big.bin", b'0', zeros.len() as u64));
    tar.extend_from_slice(&zeros);
    tar.extend_from_slice(&[0u8; 1024]);
    let path = base.join("big-bomb.tar.xz");
    std::fs::write(&path, omnizip::lzma::xz_compress(&tar).unwrap()).unwrap();
    let cap = SecurityPolicy {
        max_entry_size: Some(4096),
        max_total_size: Some(4096),
        max_ratio: None,
        ratio_grace_bytes: 0,
        ..SecurityPolicy::default()
    };
    let out = base.join("bomb-out");
    let err = extract_to_dir_with_policy(&path, &out, &cap)
        .expect_err("XZ wrapper fallback must respect the budget");
    assert!(
        matches!(err, Error::Archive(ArchiveError::Security(_))),
        "{err:?}"
    );
    assert!(!out.join("big.bin").exists());

    let _ = std::fs::remove_dir_all(&base);
}

// ---- Solid 7z / RAR caps and sequential extraction -----------------------

#[test]
fn solid_7z_cap_and_sequential_extraction() {
    use omnizip::sevenzip::reader::SevenZipReader;
    use omnizip::sevenzip::writer::{SevenZipMethod, SevenZipWriter};

    let o = write_options();
    let a = pattern(40_000);
    let b = pattern(30_000);
    let mut w = SevenZipWriter::new(SevenZipMethod::Lzma2).with_solid(true);
    w.add_directory(&NewEntry::directory("dir", &o), &o)
        .unwrap();
    w.add_file(&NewEntry::file("dir/a.bin", &o), &a, &o)
        .unwrap();
    w.add_file(&NewEntry::file("dir/b.bin", &o), &b, &o)
        .unwrap();
    let bytes = w.finish_bytes(&o).unwrap();
    let base = temp_dir("solid7z");

    // Sequential extraction writes every entry.
    let mut r = SevenZipReader::from_bytes(&bytes).unwrap();
    let out = base.join("out");
    r.extract_to(&out, &SecurityPolicy::default()).unwrap();
    assert_eq!(std::fs::read(out.join("dir/a.bin")).unwrap(), a);
    assert_eq!(std::fs::read(out.join("dir/b.bin")).unwrap(), b);

    // Policy cap rejects the solid folder before decoding.
    let cap = SecurityPolicy {
        max_solid_folder_size: Some(1024),
        ..SecurityPolicy::default()
    };
    let mut r = SevenZipReader::from_bytes(&bytes).unwrap();
    let err = r
        .extract_to(&base.join("out-cap"), &cap)
        .expect_err("solid folder cap must reject extraction");
    assert!(matches!(err, ArchiveError::Security(_)), "{err:?}");
    assert!(!base.join("out-cap").join("dir/a.bin").exists());

    // Reader-level cap protects direct read_entry calls (entry 0 is the
    // directory; entry 1 is the first streamed solid member).
    let mut r = SevenZipReader::from_bytes(&bytes)
        .unwrap()
        .with_max_solid_folder_size(Some(1024));
    let entries = r.entries().unwrap();
    let streamed = entries
        .iter()
        .position(|e| !e.is_directory())
        .expect("solid archive has a file entry");
    let err = r
        .read_entry(streamed)
        .expect_err("reader solid cap must reject read_entry");
    assert!(matches!(err, ArchiveError::Security(_)), "{err:?}");

    // Explicitly disabling the policy cap permits the extraction.
    let unlimited = SecurityPolicy {
        max_solid_folder_size: None,
        ..SecurityPolicy::default()
    };
    let mut r = SevenZipReader::from_bytes(&bytes).unwrap();
    r.extract_to(&base.join("out-unlimited"), &unlimited)
        .unwrap();
    assert_eq!(
        std::fs::read(base.join("out-unlimited/dir/a.bin")).unwrap(),
        a
    );
    let _ = std::fs::remove_dir_all(&base);
}

fn rar_fixture(rel: &str) -> Option<PathBuf> {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../omnizip/spec/fixtures/rar/libarchive_reference")
        .join(rel);
    p.exists().then_some(p)
}

#[test]
fn rar5_solid_window_cap_and_sequential_extraction() {
    use omnizip::rar::rar5::Rar5Reader;

    let Some(fixture) = rar_fixture("test_read_format_rar5_multiple_files_solid.rar") else {
        eprintln!("skipping: RAR fixture corpus not present");
        return;
    };
    let bytes = std::fs::read(&fixture).unwrap();
    let base = temp_dir("rar5solid");

    // Expected bytes from direct read_entry calls.
    let mut reference = Rar5Reader::from_bytes(&bytes).unwrap();
    let entries = reference.entries().unwrap();
    let expected: Vec<(String, Vec<u8>)> = entries
        .iter()
        .enumerate()
        .filter(|(_, e)| matches!(e.kind, EntryKind::Regular) && e.size.unwrap_or(0) > 0)
        .map(|(i, e)| (e.name.clone(), reference.read_entry(i).unwrap()))
        .collect();
    assert!(!expected.is_empty(), "fixture must hold file entries");

    // Sequential extract_to matches read_entry for every file.
    let mut extractor = Rar5Reader::from_bytes(&bytes).unwrap();
    let out = base.join("out");
    extractor
        .extract_to(&out, &SecurityPolicy::default())
        .unwrap();
    for (name, data) in &expected {
        assert_eq!(&std::fs::read(out.join(name)).unwrap(), data, "{name}");
    }

    // The first LZ entry whose decode is rejected by the window cap.
    let entries = Rar5Reader::from_bytes(&bytes).unwrap().entries().unwrap();
    let lz_index = entries
        .iter()
        .position(|e| {
            matches!(e.kind, EntryKind::Regular)
                && e.method.unwrap_or(0) > 0
                && e.size.unwrap_or(0) > 0
        })
        .expect("fixture has an LZ entry");
    let lz_name = entries[lz_index].name.clone();

    // Policy cap rejects the solid dictionary window before allocating.
    let cap = SecurityPolicy {
        max_solid_folder_size: Some(1024),
        ..SecurityPolicy::default()
    };
    let mut r = Rar5Reader::from_bytes(&bytes).unwrap();
    let err = r
        .extract_to(&base.join("out-cap"), &cap)
        .expect_err("solid window cap must reject extraction");
    assert!(matches!(err, ArchiveError::Security(_)), "{err:?}");
    assert!(!base.join("out-cap").join(&lz_name).exists());

    // Reader-level cap protects direct read_entry on the LZ entries.
    let mut r = Rar5Reader::from_bytes(&bytes)
        .unwrap()
        .with_max_solid_folder_size(Some(1024));
    let err = r
        .read_entry(lz_index)
        .expect_err("reader solid-window cap must reject read_entry");
    assert!(matches!(err, ArchiveError::Security(_)), "{err:?}");

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn rar4_window_cap_and_extraction() {
    use omnizip::rar::rar3::Rar4Reader;

    let Some(fixture) = rar_fixture("rar4/test_read_format_rar_compress_normal.rar") else {
        eprintln!("skipping: RAR4 fixture corpus not present");
        return;
    };
    let bytes = std::fs::read(&fixture).unwrap();
    let base = temp_dir("rar4cap");
    let entries = Rar4Reader::from_bytes(&bytes).unwrap().entries().unwrap();
    let lz_index = entries
        .iter()
        .position(|e| {
            matches!(e.kind, EntryKind::Regular)
                && e.method.is_some_and(|m| m != 0x30)
                && e.size.unwrap_or(0) > 0
        })
        .expect("fixture has an LZ entry");

    // Reader-level window cap rejects before the unpacker allocates.
    let mut r = Rar4Reader::from_bytes(&bytes)
        .unwrap()
        .with_max_solid_folder_size(Some(1024));
    let err = r
        .read_entry(lz_index)
        .expect_err("reader window cap must reject read_entry");
    assert!(matches!(err, ArchiveError::Security(_)), "{err:?}");

    // Default policy extraction succeeds; a tight policy cap rejects.
    let mut r = Rar4Reader::from_bytes(&bytes).unwrap();
    let out = base.join("out");
    r.extract_to(&out, &SecurityPolicy::default()).unwrap();
    let cap = SecurityPolicy {
        max_solid_folder_size: Some(1024),
        ..SecurityPolicy::default()
    };
    let mut r = Rar4Reader::from_bytes(&bytes).unwrap();
    let err = r
        .extract_to(&base.join("out-cap"), &cap)
        .expect_err("window cap must reject extraction");
    assert!(matches!(err, ArchiveError::Security(_)), "{err:?}");
    let _ = std::fs::remove_dir_all(&base);
}
