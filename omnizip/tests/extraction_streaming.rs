#![cfg(all(feature = "extraction", feature = "tar", feature = "zip"))]
//! Bounded-memory streaming extraction tests: TAR, TAR.GZ, gzip
//! single-file, ZIP STORE/DEFLATE; parity with in-memory extraction;
//! deterministic output; policy budgets (lying headers, bombs, entry
//! counts), duplicates, traversal, absolute paths, symlink handling,
//! cancellation, and fixed small-buffer streaming.

use omnizip::archive_core::formats::gzip::{compress as gzip_compress, GzipOptions};
use omnizip::archive_core::security::SecurityPolicy;
use omnizip::archive_core::write_options::WriteOptions;
use omnizip::archive_core::{ArchiveError, ArchiveReader, ArchiveWriter, NewEntry};
use omnizip::extraction::{
    extract_to_dir, extract_to_dir_with_options, extract_to_dir_with_policy, Error,
    StreamExtractOptions, StreamExtractStats, StreamFormat,
};
use omnizip::tar::{TarReader, TarWriter};
use omnizip::zip::{ZipMethod, ZipReader, ZipWriter};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "omnizip-stream-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn write_options() -> WriteOptions {
    WriteOptions::deterministic().with_mtime(1_700_000_000)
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

fn extract_tar_in_memory(bytes: &[u8], out: &Path) {
    let mut reader = TarReader::from_bytes(bytes).expect("tar parse");
    reader
        .extract_to(out, &SecurityPolicy::default())
        .expect("in-memory tar extract_to");
}

fn extract_zip_in_memory(bytes: &[u8], out: &Path) {
    let mut reader =
        ZipReader::from_bytes_with_policy(bytes, &SecurityPolicy::default()).expect("zip parse");
    reader
        .extract_to(out, &SecurityPolicy::default())
        .expect("in-memory zip extract_to");
}

#[test]
fn streams_tar_and_tar_gz_like_in_memory_extraction_deterministically() {
    let base = temp_dir("tar");
    let o = write_options();
    let big = pattern(150_000);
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
    let expected_bytes = (big.len() + b"root payload\n".len()) as u64;

    let tar_path = base.join("sample.tar");
    std::fs::write(&tar_path, &tar_bytes).unwrap();

    let out = base.join("out-tar");
    let stats = extract_to_dir(&tar_path, &out).unwrap();
    assert_eq!(stats.format, StreamFormat::Tar);
    assert_eq!(stats.entries, 4);
    assert_eq!(stats.files, 2);
    assert_eq!(stats.directories, 1);
    assert_eq!(stats.symlinks, 0);
    assert_eq!(stats.hard_links, 1);
    assert_eq!(stats.skipped, 0);
    assert_eq!(stats.bytes_written, expected_bytes);

    let reference = base.join("ref-tar");
    extract_tar_in_memory(&tar_bytes, &reference);
    assert_eq!(snapshot(&out), snapshot(&reference));
    assert_eq!(std::fs::read(out.join("dir/hello.txt")).unwrap(), big);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let hard = std::fs::metadata(out.join("hard.txt")).unwrap();
        let root = std::fs::metadata(out.join("root.txt")).unwrap();
        assert_eq!(hard.ino(), root.ino(), "hard link must share the inode");
    }

    // Deterministic: a second extraction into a fresh directory matches
    // byte-for-byte and reports identical stats.
    let out2 = base.join("out-tar-2");
    let stats2 = extract_to_dir(&tar_path, &out2).unwrap();
    assert_eq!(stats, stats2);
    assert_eq!(snapshot(&out), snapshot(&out2));

    // TAR.GZ through the same streaming path (gzip layer + TarStreamReader).
    let gz = gzip_compress(&tar_bytes, &GzipOptions::default()).unwrap();
    let gz_path = base.join("sample.tar.gz");
    std::fs::write(&gz_path, &gz).unwrap();
    let out_gz = base.join("out-targz");
    let gz_stats = extract_to_dir(&gz_path, &out_gz).unwrap();
    assert_eq!(gz_stats.format, StreamFormat::TarGz);
    assert_eq!(gz_stats.entries, stats.entries);
    assert_eq!(gz_stats.files, stats.files);
    assert_eq!(gz_stats.directories, 1);
    assert_eq!(gz_stats.hard_links, 1);
    assert_eq!(gz_stats.bytes_written, expected_bytes);
    assert_eq!(snapshot(&out_gz), snapshot(&reference));

    // `.tgz` uses the same gzip + TAR path.
    let tgz_path = base.join("sample.tgz");
    std::fs::write(&tgz_path, &gz).unwrap();
    let out_tgz = base.join("out-tgz");
    let tgz_stats = extract_to_dir(&tgz_path, &out_tgz).unwrap();
    assert_eq!(tgz_stats.format, StreamFormat::TarGz);
    assert_eq!(snapshot(&out_tgz), snapshot(&reference));

    // Gzip-wrapped TAR under a non-`.tar.gz` name is detected by the
    // inner ustar signature rather than the extension.
    let odd_path = base.join("payload.gz");
    std::fs::write(&odd_path, &gz).unwrap();
    let out_odd = base.join("out-odd");
    let odd_stats = extract_to_dir(&odd_path, &out_odd).unwrap();
    assert_eq!(odd_stats.format, StreamFormat::TarGz);
    assert_eq!(snapshot(&out_odd), snapshot(&reference));

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn streams_zip_stored_and_deflate_like_in_memory_extraction_deterministically() {
    let base = temp_dir("zip");
    let o = write_options();
    let stored = pattern(120_000);
    let deflated = b"the quick brown fox jumps over the lazy dog\n".repeat(4000);
    let mut w = ZipWriter::new()
        .with_method(ZipMethod::Deflate)
        .with_entry_method("stored.bin", ZipMethod::Store);
    w.add_directory(&NewEntry::directory("docs", &o), &o)
        .unwrap();
    w.add_file(&NewEntry::file("stored.bin", &o), &stored, &o)
        .unwrap();
    w.add_file(&NewEntry::file("docs/notes.txt", &o), &deflated, &o)
        .unwrap();
    let bytes = w.finish_bytes().unwrap();
    let path = base.join("sample.zip");
    std::fs::write(&path, &bytes).unwrap();

    let out = base.join("out");
    let stats = extract_to_dir(&path, &out).unwrap();
    assert_eq!(stats.format, StreamFormat::Zip);
    assert_eq!(stats.entries, 3);
    assert_eq!(stats.files, 2);
    assert_eq!(stats.directories, 1);
    assert_eq!(stats.symlinks, 0);
    assert_eq!(stats.hard_links, 0);
    assert_eq!(stats.skipped, 0);
    assert_eq!(stats.bytes_written, (stored.len() + deflated.len()) as u64);

    let reference = base.join("ref");
    extract_zip_in_memory(&bytes, &reference);
    assert_eq!(snapshot(&out), snapshot(&reference));
    assert_eq!(std::fs::read(out.join("stored.bin")).unwrap(), stored);
    assert_eq!(std::fs::read(out.join("docs/notes.txt")).unwrap(), deflated);

    let out2 = base.join("out2");
    let stats2 = extract_to_dir(&path, &out2).unwrap();
    assert_eq!(stats, stats2);
    assert_eq!(snapshot(&out), snapshot(&out2));

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn streams_gzip_single_file_and_rejects_ratio_bomb() {
    let base = temp_dir("gzip-single");
    let payload = pattern(200_000);
    let gz = gzip_compress(&payload, &GzipOptions::default()).unwrap();
    let gz_path = base.join("notes.txt.gz");
    std::fs::write(&gz_path, &gz).unwrap();

    let out = base.join("out");
    let stats = extract_to_dir(&gz_path, &out).unwrap();
    assert_eq!(stats.format, StreamFormat::Gzip);
    assert_eq!(stats.entries, 1);
    assert_eq!(stats.files, 1);
    assert_eq!(stats.bytes_written, payload.len() as u64);
    assert_eq!(std::fs::read(out.join("notes.txt")).unwrap(), payload);

    let out2 = base.join("out2");
    let stats2 = extract_to_dir(&gz_path, &out2).unwrap();
    assert_eq!(stats, stats2);
    assert_eq!(snapshot(&out), snapshot(&out2));

    // A highly compressible gzip member is stopped by the ratio guard
    // while streaming; no partial output file is left behind.
    let zeros = vec![0u8; 2 << 20];
    let bomb = gzip_compress(&zeros, &GzipOptions::default()).unwrap();
    let bomb_path = base.join("bomb.bin.gz");
    std::fs::write(&bomb_path, &bomb).unwrap();
    let ratio_policy = SecurityPolicy {
        max_ratio: Some(2),
        ratio_grace_bytes: 1024,
        max_entry_size: None,
        max_total_size: None,
        ..SecurityPolicy::default()
    };
    let out_bomb = base.join("out-bomb");
    let err = extract_to_dir_with_policy(&bomb_path, &out_bomb, &ratio_policy)
        .expect_err("gzip ratio bomb must be rejected");
    assert!(
        matches!(err, Error::Archive(ArchiveError::Security(_))),
        "{err:?}"
    );
    let msg = err.to_string();
    assert!(
        msg.contains("ratio") || msg.contains("limit") || msg.contains("budget"),
        "{msg}"
    );
    assert!(
        !out_bomb.join("bomb.bin").exists(),
        "partial output must be removed on budget failure"
    );

    let _ = std::fs::remove_dir_all(&base);
}

/// Patch the declared uncompressed sizes of the first `sizes.len()`
/// entries in a writer-produced ZIP (local headers and central records),
/// simulating headers that lie about the entry size.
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
fn rejects_budget_violations_for_tar_tar_gz_and_zip() {
    let base = temp_dir("budgets");
    let o = write_options();

    // TAR: declared per-entry size over the per-entry cap is rejected
    // before the destination file is created.
    let big = vec![0xABu8; 10_000];
    let mut tw = TarWriter::new();
    tw.add_file(&NewEntry::file("big.bin", &o), &big, &o)
        .unwrap();
    let tar_big = tw.finish_bytes().unwrap();
    let tar_big_path = base.join("big.tar");
    std::fs::write(&tar_big_path, &tar_big).unwrap();
    let entry_cap = SecurityPolicy {
        max_entry_size: Some(4096),
        max_total_size: None,
        max_ratio: None,
        ratio_grace_bytes: 0,
        ..SecurityPolicy::default()
    };
    let out = base.join("tar-entry-cap");
    let err = extract_to_dir_with_policy(&tar_big_path, &out, &entry_cap)
        .expect_err("over-cap TAR entry must fail");
    assert!(
        matches!(err, Error::Archive(ArchiveError::Security(_))),
        "{err:?}"
    );
    assert!(err.to_string().contains("4096"), "{err}");
    assert!(!out.join("big.bin").exists());

    // TAR: cumulative total budget stops the second entry.
    let mut tw = TarWriter::new();
    tw.add_file(&NewEntry::file("a.bin", &o), &[b'A'; 300], &o)
        .unwrap();
    tw.add_file(&NewEntry::file("b.bin", &o), &[b'B'; 300], &o)
        .unwrap();
    let tar_two = tw.finish_bytes().unwrap();
    let tar_two_path = base.join("two.tar");
    std::fs::write(&tar_two_path, &tar_two).unwrap();
    let total_policy = SecurityPolicy {
        max_entry_size: Some(1000),
        max_total_size: Some(400),
        max_ratio: None,
        ratio_grace_bytes: 0,
        ..SecurityPolicy::default()
    };
    let out = base.join("tar-total");
    let err = extract_to_dir_with_policy(&tar_two_path, &out, &total_policy)
        .expect_err("cumulative TAR budget must fail");
    assert!(
        matches!(err, Error::Archive(ArchiveError::Security(_))),
        "{err:?}"
    );
    let msg = err.to_string();
    assert!(msg.contains("budget") && msg.contains("100"), "{msg}");
    assert!(out.join("a.bin").exists(), "first entry fits the budget");
    assert!(
        !out.join("b.bin").exists(),
        "over-budget entry must not be created"
    );

    // TAR.GZ ratio bomb: 2 MiB of zeros fits a few KiB compressed.
    let zeros = vec![0u8; 2 << 20];
    let mut tw = TarWriter::new();
    tw.add_file(&NewEntry::file("zeros.bin", &o), &zeros, &o)
        .unwrap();
    let tar_zeros = tw.finish_bytes().unwrap();
    let gz = gzip_compress(&tar_zeros, &GzipOptions::default()).unwrap();
    let gz_path = base.join("bomb.tar.gz");
    std::fs::write(&gz_path, &gz).unwrap();
    let ratio_policy = SecurityPolicy {
        max_entry_size: None,
        max_total_size: None,
        max_ratio: Some(2),
        ratio_grace_bytes: 1024,
        ..SecurityPolicy::default()
    };
    let out = base.join("targz-ratio");
    let err = extract_to_dir_with_policy(&gz_path, &out, &ratio_policy)
        .expect_err("TAR.GZ ratio bomb must be rejected");
    assert!(
        matches!(err, Error::Archive(ArchiveError::Security(_))),
        "{err:?}"
    );
    let msg = err.to_string();
    assert!(
        msg.contains("budget") || msg.contains("ratio") || msg.contains("limit"),
        "{msg}"
    );
    assert!(!out.join("zeros.bin").exists());

    // TAR entry-count cap.
    let mut tw = TarWriter::new();
    for name in ["a", "b", "c"] {
        tw.add_file(&NewEntry::file(name, &o), b"x", &o).unwrap();
    }
    let tar_three = tw.finish_bytes().unwrap();
    let tar_three_path = base.join("three.tar");
    std::fs::write(&tar_three_path, &tar_three).unwrap();
    let count_policy = SecurityPolicy {
        max_entry_count: Some(2),
        ..SecurityPolicy::default()
    };
    let out = base.join("tar-count");
    let err = extract_to_dir_with_policy(&tar_three_path, &out, &count_policy)
        .expect_err("TAR entry count cap must fire");
    assert!(
        matches!(err, Error::Archive(ArchiveError::Security(_))),
        "{err:?}"
    );
    assert!(err.to_string().contains("entry limit"), "{err}");

    // ZIP lying header: declared 16 bytes, actual deflate payload is
    // 1 MiB of zeros. The parse-time declared sizes pass; the streaming
    // read must stop at the real expansion cap and remove the partial
    // output file.
    let zeros = vec![0u8; 1 << 20];
    let mut zw = ZipWriter::new().with_method(ZipMethod::Deflate);
    zw.add_file(&NewEntry::file("bomb.bin", &o), &zeros, &o)
        .unwrap();
    let mut bomb = zw.finish_bytes().unwrap();
    patch_declared_sizes(&mut bomb, &[16]);
    let bomb_path = base.join("lying.zip");
    std::fs::write(&bomb_path, &bomb).unwrap();
    let zip_cap = SecurityPolicy {
        max_entry_size: Some(4096),
        max_total_size: Some(4096),
        max_ratio: None,
        ratio_grace_bytes: 0,
        ..SecurityPolicy::default()
    };
    let out = base.join("zip-lying");
    let err = extract_to_dir_with_policy(&bomb_path, &out, &zip_cap)
        .expect_err("lying-header ZIP deflate bomb must be rejected");
    assert!(
        matches!(err, Error::Archive(ArchiveError::Security(_))),
        "{err:?}"
    );
    assert!(err.to_string().contains("4096"), "{err}");
    assert!(
        !out.join("bomb.bin").exists(),
        "partial output must be removed on budget failure"
    );

    // ZIP declared ratio guard at open.
    let zeros = vec![0u8; 100_000];
    let mut zw = ZipWriter::new().with_method(ZipMethod::Deflate);
    zw.add_file(&NewEntry::file("zeros.bin", &o), &zeros, &o)
        .unwrap();
    let zip_ratio = zw.finish_bytes().unwrap();
    let zip_ratio_path = base.join("ratio.zip");
    std::fs::write(&zip_ratio_path, &zip_ratio).unwrap();
    let ratio_policy = SecurityPolicy {
        max_ratio: Some(2),
        ratio_grace_bytes: 1024,
        max_entry_size: None,
        max_total_size: None,
        ..SecurityPolicy::default()
    };
    let out = base.join("zip-ratio");
    let err = extract_to_dir_with_policy(&zip_ratio_path, &out, &ratio_policy)
        .expect_err("ZIP ratio bomb must be rejected");
    assert!(
        matches!(err, Error::Archive(ArchiveError::Security(_))),
        "{err:?}"
    );
    assert!(err.to_string().contains("compression ratio"), "{err}");

    // ZIP entry-count cap at open.
    let mut zw = ZipWriter::new();
    for name in ["a", "b", "c"] {
        zw.add_file(&NewEntry::file(name, &o), b"x", &o).unwrap();
    }
    let zip_three = zw.finish_bytes().unwrap();
    let zip_three_path = base.join("three.zip");
    std::fs::write(&zip_three_path, &zip_three).unwrap();
    let out = base.join("zip-count");
    let err = extract_to_dir_with_policy(&zip_three_path, &out, &count_policy)
        .expect_err("ZIP entry count cap must fire");
    assert!(
        matches!(err, Error::Archive(ArchiveError::Security(_))),
        "{err:?}"
    );
    assert!(err.to_string().contains("entry limit"), "{err}");

    // TAR lying metadata header: a pax extended header claims 2 MiB but
    // no body exists. The streaming reader rejects it from the declared
    // size before reading, so memory use cannot follow the lie.
    let mut pax_tar = Vec::new();
    pax_tar.extend_from_slice(&raw_tar_header("PaxHeaders/big", b'x', 2 << 20));
    let pax_path = base.join("pax-lie.tar");
    std::fs::write(&pax_path, &pax_tar).unwrap();
    let out = base.join("tar-pax-lie");
    let err = extract_to_dir_with_policy(&pax_path, &out, &SecurityPolicy::default())
        .expect_err("oversized TAR metadata header must be rejected");
    assert!(
        matches!(err, Error::Archive(ArchiveError::Security(_))),
        "{err:?}"
    );
    assert!(err.to_string().contains("metadata limit"), "{err}");

    let _ = std::fs::remove_dir_all(&base);
}

fn raw_tar_header(name: &str, typeflag: u8, size: u64) -> [u8; 512] {
    let mut h = [0u8; 512];
    h[..name.len()].copy_from_slice(name.as_bytes());
    h[100..108].copy_from_slice(b"0000755\0");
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

fn tar_with_single_file(name: &str, data: &[u8]) -> Vec<u8> {
    let o = write_options();
    let mut w = TarWriter::new();
    w.add_file(&NewEntry::file(name, &o), data, &o).unwrap();
    w.finish_bytes().unwrap()
}

fn zip_with_named_entries(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let o = write_options();
    let mut w = ZipWriter::new();
    for (name, data) in entries {
        w.add_file(&NewEntry::file(*name, &o), data, &o).unwrap();
    }
    w.finish_bytes().unwrap()
}

#[test]
fn rejects_duplicates_case_collisions_traversal_and_absolute_paths() {
    let base = temp_dir("paths");

    // TAR duplicate paths.
    let mut tw = TarWriter::new();
    tw.add_file(
        &NewEntry::file("same.txt", &write_options()),
        b"first",
        &write_options(),
    )
    .unwrap();
    tw.add_file(
        &NewEntry::file("same.txt", &write_options()),
        b"second",
        &write_options(),
    )
    .unwrap();
    let dup_tar = tw.finish_bytes().unwrap();
    let p = base.join("dup.tar");
    std::fs::write(&p, &dup_tar).unwrap();
    let out = base.join("tar-dup");
    let err = extract_to_dir(&p, &out).unwrap_err();
    assert!(
        matches!(err, Error::Archive(ArchiveError::Security(_))),
        "{err:?}"
    );
    assert!(err.to_string().contains("duplicate entry path"), "{err}");

    // TAR case-colliding paths.
    let mut tw = TarWriter::new();
    tw.add_file(
        &NewEntry::file("README.txt", &write_options()),
        b"upper",
        &write_options(),
    )
    .unwrap();
    tw.add_file(
        &NewEntry::file("readme.txt", &write_options()),
        b"lower",
        &write_options(),
    )
    .unwrap();
    let case_tar = tw.finish_bytes().unwrap();
    let p = base.join("case.tar");
    std::fs::write(&p, &case_tar).unwrap();
    let out = base.join("tar-case");
    let err = extract_to_dir(&p, &out).unwrap_err();
    assert!(
        matches!(err, Error::Archive(ArchiveError::Security(_))),
        "{err:?}"
    );
    assert!(err.to_string().contains("case collision"), "{err}");

    // TAR traversal, absolute and drive-letter entry names.
    for (name, needle) in [
        ("../escape.txt", "traversal"),
        ("/etc/passwd", "absolute"),
        ("C:\\evil.txt", "drive-letter"),
    ] {
        let tar = tar_with_single_file(name, b"nope");
        let p = base.join(format!("bad-{needle}.tar"));
        std::fs::write(&p, &tar).unwrap();
        let out = base.join(format!("tar-{needle}"));
        let err = extract_to_dir(&p, &out).unwrap_err();
        assert!(
            matches!(err, Error::Archive(ArchiveError::Security(_))),
            "{name}: {err:?}"
        );
        assert!(err.to_string().contains(needle), "{name}: {err}");
        assert!(snapshot(&out).is_empty(), "{name} wrote files: {err}");
    }
    assert!(
        !base.join("escape.txt").exists(),
        "traversal must not write outside the output directory"
    );

    // ZIP duplicate, case collision, traversal, absolute.
    for (entries, needle) in [
        (
            vec![("same.txt", &b"first"[..]), ("same.txt", &b"second"[..])],
            "duplicate entry path",
        ),
        (
            vec![("README.txt", &b"upper"[..]), ("readme.txt", &b"lower"[..])],
            "case collision",
        ),
        (vec![("../escape.txt", &b"nope"[..])], "traversal"),
        (vec![("/etc/passwd", &b"nope"[..])], "absolute"),
    ] {
        let zip = zip_with_named_entries(&entries);
        let p = base.join(format!("bad-{needle}.zip"));
        std::fs::write(&p, &zip).unwrap();
        let out = base.join(format!("zip-{needle}"));
        let err = extract_to_dir(&p, &out).unwrap_err();
        assert!(
            matches!(err, Error::Archive(ArchiveError::Security(_))),
            "{needle}: {err:?}"
        );
        assert!(err.to_string().contains(needle), "{needle}: {err}");
        assert!(snapshot(&out).is_empty(), "{needle} wrote files: {err}");
    }

    let _ = std::fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn symlink_handling_matches_extract_to_and_rejects_escapes() {
    let base = temp_dir("symlinks");
    let o = write_options();

    // In-tree symlink: TAR streaming matches in-memory extraction.
    let mut tw = TarWriter::new();
    tw.add_file(&NewEntry::file("data.txt", &o), b"payload", &o)
        .unwrap();
    tw.add_symlink(&NewEntry::symlink("link.txt", "data.txt", &o), &o)
        .unwrap();
    let tar = tw.finish_bytes().unwrap();
    let p = base.join("link.tar");
    std::fs::write(&p, &tar).unwrap();
    let out = base.join("tar-link");
    let stats = extract_to_dir(&p, &out).unwrap();
    assert_eq!(stats.symlinks, 1);
    assert_eq!(
        std::fs::read_link(out.join("link.txt")).unwrap(),
        PathBuf::from("data.txt")
    );
    let reference = base.join("tar-link-ref");
    extract_tar_in_memory(&tar, &reference);
    assert_eq!(snapshot(&out), snapshot(&reference));

    // Escaping symlink target is rejected and nothing is created.
    let mut tw = TarWriter::new();
    tw.add_symlink(&NewEntry::symlink("evil", "../outside", &o), &o)
        .unwrap();
    let escape_tar = tw.finish_bytes().unwrap();
    let p = base.join("escape.tar");
    std::fs::write(&p, &escape_tar).unwrap();
    let out = base.join("tar-escape");
    let err = extract_to_dir(&p, &out).unwrap_err();
    assert!(
        matches!(err, Error::Archive(ArchiveError::Security(_))),
        "{err:?}"
    );
    assert!(err.to_string().contains("escapes the output tree"), "{err}");
    assert!(std::fs::symlink_metadata(out.join("evil")).is_err());

    // Symlink ancestor: writing through a previously extracted symlink
    // is rejected (same guard as extract_to).
    let mut tw = TarWriter::new();
    tw.add_symlink(&NewEntry::symlink("alias", ".", &o), &o)
        .unwrap();
    tw.add_file(&NewEntry::file("alias/through.txt", &o), b"nope", &o)
        .unwrap();
    let ancestor_tar = tw.finish_bytes().unwrap();
    let p = base.join("ancestor.tar");
    std::fs::write(&p, &ancestor_tar).unwrap();
    let out = base.join("tar-ancestor");
    let err = extract_to_dir(&p, &out).unwrap_err();
    assert!(
        matches!(err, Error::Archive(ArchiveError::Security(_))),
        "{err:?}"
    );
    assert!(err.to_string().contains("traverses a symlink"), "{err}");
    assert!(
        !out.join("through.txt").exists(),
        "file must not be written through a symlink ancestor"
    );

    // ZIP in-tree symlink (Info-ZIP body target) matches in-memory
    // extraction.
    let mut zw = ZipWriter::new();
    zw.add_file(&NewEntry::file("data.txt", &o), b"payload", &o)
        .unwrap();
    zw.add_symlink(&NewEntry::symlink("link.txt", "data.txt", &o), &o)
        .unwrap();
    let zip = zw.finish_bytes().unwrap();
    let p = base.join("link.zip");
    std::fs::write(&p, &zip).unwrap();
    let out = base.join("zip-link");
    let stats = extract_to_dir(&p, &out).unwrap();
    assert_eq!(stats.symlinks, 1);
    assert_eq!(
        std::fs::read_link(out.join("link.txt")).unwrap(),
        PathBuf::from("data.txt")
    );
    let reference = base.join("zip-link-ref");
    extract_zip_in_memory(&zip, &reference);
    assert_eq!(snapshot(&out), snapshot(&reference));

    // ZIP escaping symlink target.
    let mut zw = ZipWriter::new();
    zw.add_symlink(&NewEntry::symlink("evil", "../outside", &o), &o)
        .unwrap();
    let escape_zip = zw.finish_bytes().unwrap();
    let p = base.join("escape.zip");
    std::fs::write(&p, &escape_zip).unwrap();
    let out = base.join("zip-escape");
    let err = extract_to_dir(&p, &out).unwrap_err();
    assert!(
        matches!(err, Error::Archive(ArchiveError::Security(_))),
        "{err:?}"
    );
    assert!(err.to_string().contains("escapes the output tree"), "{err}");
    assert!(std::fs::symlink_metadata(out.join("evil")).is_err());

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn cancellation_stops_extraction_before_writing() {
    let base = temp_dir("cancel");
    let tar = tar_with_single_file("file.txt", b"data");
    let path = base.join("data.tar");
    std::fs::write(&path, &tar).unwrap();

    let flag = Arc::new(AtomicBool::new(true));
    let options = StreamExtractOptions::default().with_cancel(flag);
    let out = base.join("out");
    let err = extract_to_dir_with_options(&path, &out, &options).unwrap_err();
    assert!(matches!(err, Error::Cancelled), "{err:?}");
    assert!(
        !out.exists() || snapshot(&out).is_empty(),
        "cancelled extraction must not write entries"
    );

    // Not cancelled: the same options shape extracts normally.
    let flag = Arc::new(AtomicBool::new(false));
    let options = StreamExtractOptions::default().with_cancel(flag);
    let stats = extract_to_dir_with_options(&path, &out, &options).unwrap();
    assert_eq!(stats.files, 1);
    assert_eq!(std::fs::read(out.join("file.txt")).unwrap(), b"data");

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn streams_large_entries_through_small_fixed_buffers() {
    let base = temp_dir("small-buffer");
    let o = write_options();
    let payload = pattern(1 << 20);
    let options = StreamExtractOptions::default().with_buffer_size(1024);

    // TAR: 1 MiB entry through a 1 KiB copy buffer.
    let mut tw = TarWriter::new();
    tw.add_file(&NewEntry::file("big.bin", &o), &payload, &o)
        .unwrap();
    let tar = tw.finish_bytes().unwrap();
    let tar_path = base.join("big.tar");
    std::fs::write(&tar_path, &tar).unwrap();
    let out = base.join("tar-out");
    let stats = extract_to_dir_with_options(&tar_path, &out, &options).unwrap();
    assert_eq!(stats.format, StreamFormat::Tar);
    assert_eq!(stats.bytes_written, payload.len() as u64);
    assert_eq!(std::fs::read(out.join("big.bin")).unwrap(), payload);

    // TAR.GZ: same entry through gzip + 1 KiB copy buffer.
    let gz = gzip_compress(&tar, &GzipOptions::default()).unwrap();
    let gz_path = base.join("big.tar.gz");
    std::fs::write(&gz_path, &gz).unwrap();
    let out = base.join("targz-out");
    let stats = extract_to_dir_with_options(&gz_path, &out, &options).unwrap();
    assert_eq!(stats.format, StreamFormat::TarGz);
    assert_eq!(stats.bytes_written, payload.len() as u64);
    assert_eq!(std::fs::read(out.join("big.bin")).unwrap(), payload);

    // ZIP: STORE and DEFLATE entries through the 1 KiB copy buffer.
    let mut zw = ZipWriter::new()
        .with_method(ZipMethod::Deflate)
        .with_entry_method("stored.bin", ZipMethod::Store);
    zw.add_file(&NewEntry::file("stored.bin", &o), &payload, &o)
        .unwrap();
    zw.add_file(&NewEntry::file("deflate.bin", &o), &payload, &o)
        .unwrap();
    let zip = zw.finish_bytes().unwrap();
    let zip_path = base.join("big.zip");
    std::fs::write(&zip_path, &zip).unwrap();
    let out = base.join("zip-out");
    let stats = extract_to_dir_with_options(&zip_path, &out, &options).unwrap();
    assert_eq!(stats.format, StreamFormat::Zip);
    assert_eq!(stats.files, 2);
    assert_eq!(stats.bytes_written, (2 * payload.len()) as u64);
    assert_eq!(std::fs::read(out.join("stored.bin")).unwrap(), payload);
    assert_eq!(std::fs::read(out.join("deflate.bin")).unwrap(), payload);

    // Determinism under small buffers.
    let out2 = base.join("zip-out2");
    let stats2 = extract_to_dir_with_options(&zip_path, &out2, &options).unwrap();
    assert_eq!(stats, stats2);
    assert_eq!(snapshot(&out), snapshot(&out2));

    let _ = std::fs::remove_dir_all(&base);
}

/// Guard against a regression where stats formatting or defaults drift.
#[test]
fn default_options_and_stats_are_exposed() {
    let options = StreamExtractOptions::new();
    assert_eq!(
        options.buffer_size,
        omnizip::extraction::DEFAULT_STREAM_BUFFER_SIZE
    );
    assert!(options.cancel.is_none());
    assert!(options.policy.max_entry_count.is_some());
    let stats = StreamExtractStats {
        format: StreamFormat::Tar,
        entries: 0,
        files: 0,
        directories: 0,
        symlinks: 0,
        hard_links: 0,
        skipped: 0,
        bytes_written: 0,
    };
    assert_eq!(stats.format, StreamFormat::Tar);
}
