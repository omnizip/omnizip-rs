//! Extraction-security corpus: every threat
//! row gets a crafted malicious archive that MUST be rejected by the
//! shared SecurityPolicy at the extraction boundary — never a
//! per-format branch. The corpus generates the archives in-memory
//! (tar via omnizip-tar's writer with poisoned names, zip via a
//! raw-store writer, cpio via its writer), then asserts `extract_to`
//! fails and nothing lands outside the destination.

use omnizip::archive_core::security::SecurityPolicy;
use omnizip::archive_core::write_options::WriteOptions;
use omnizip::archive_core::{ArchiveReader, ArchiveWriter, NewEntry};
use std::path::Path;

fn opts() -> WriteOptions {
    WriteOptions::deterministic().with_mtime(1_700_000_000)
}

fn poison_tar(name: &str) -> Vec<u8> {
    let o = opts();
    let mut w = omnizip::tar::TarWriter::new();
    let mut e = NewEntry::file("decoy.txt", &o);
    e.name = name.to_string();
    w.add_file(&e, b"payload", &o).unwrap();
    w.finish_bytes().unwrap()
}

fn poison_zip(name: &str) -> Vec<u8> {
    let o = opts();
    let mut w = omnizip::zip::ZipWriter::new();
    let mut e = NewEntry::file("decoy.txt", &o);
    e.name = name.to_string();
    w.add_file(&e, b"payload", &o).unwrap();
    w.finish_bytes().unwrap()
}

fn poison_cpio(name: &str) -> Vec<u8> {
    let o = opts();
    let mut w = omnizip::cpio::CpioWriter::new();
    let mut e = NewEntry::file("decoy.txt", &o);
    e.name = name.to_string();
    w.add_file(&e, b"payload", &o).unwrap();
    w.finish_bytes().unwrap()
}

fn assert_rejected_tar(bytes: &[u8], out: &Path) {
    let mut r = omnizip::tar::TarReader::from_bytes(bytes).unwrap();
    let err = r
        .extract_to(out, &SecurityPolicy::default())
        .expect_err("tar traversal must be rejected");
    assert!(
        err.to_string().contains("traversal")
            || err.to_string().contains("absolute")
            || err.to_string().contains("not allowed"),
        "wrong error: {err}"
    );
}

fn assert_rejected_zip(bytes: &[u8], out: &Path) {
    let mut r = omnizip::zip::ZipReader::from_bytes(bytes).unwrap();
    assert!(r.extract_to(out, &SecurityPolicy::default()).is_err());
}

fn assert_rejected_cpio(bytes: &[u8], out: &Path) {
    let mut r = omnizip::cpio::CpioReader::from_bytes(bytes).unwrap();
    assert!(r.extract_to(out, &SecurityPolicy::default()).is_err());
}

fn poison_rar(name: &str) -> Vec<u8> {
    let o = opts();
    let mut w = omnizip::rar::rar5::Rar5Writer::new();
    let mut e = NewEntry::file("decoy.txt", &o);
    e.name = name.to_string();
    w.add_file(&e, b"payload", &o).unwrap();
    w.finish_bytes(&o).unwrap()
}

fn assert_rejected_rar(bytes: &[u8], out: &Path) {
    let mut r = omnizip::rar::rar5::Rar5Reader::from_bytes(bytes).unwrap();
    assert!(r.extract_to(out, &SecurityPolicy::default()).is_err());
}

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("ozip-sec-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn rejects_zip_slip_all_formats() {
    let out = temp_dir("slip");
    for name in [
        "../escape.txt",
        "good/../../escape.txt",
        "a/b/../../../escape",
    ] {
        assert_rejected_tar(&poison_tar(name), &out);
        assert_rejected_zip(&poison_zip(name), &out);
        assert_rejected_cpio(&poison_cpio(name), &out);
        assert_rejected_rar(&poison_rar(name), &out);
    }
    assert!(!out.join("escape.txt").exists());
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn rejects_absolute_paths_all_formats() {
    let out = temp_dir("abs");
    for name in ["/etc/passwd-style-attack", "//double/slash"] {
        assert_rejected_tar(&poison_tar(name), &out);
        assert_rejected_zip(&poison_zip(name), &out);
        assert_rejected_cpio(&poison_cpio(name), &out);
        assert_rejected_rar(&poison_rar(name), &out);
    }
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn rejects_drive_letters_and_unc() {
    let p = SecurityPolicy::default();
    assert!(p.validate_entry("C:\\Windows\\evil").is_err());
    assert!(p.validate_entry("\\\\server\\share\\evil").is_err());
    assert!(p.validate_entry("z:/data/evil").is_err());
}

#[test]
fn rejects_names_that_reduce_to_nothing() {
    let p = SecurityPolicy::default();
    assert!(p.validate_entry(".").is_err());
    assert!(p.validate_entry("./").is_err());
    assert!(p.validate_entry("").is_err());
}

#[test]
fn bomb_budgets_fire() {
    let p = SecurityPolicy::default();
    let e = omnizip::archive_core::ArchiveEntry::file("big.bin", 0);
    // Over per-entry cap.
    assert!(p.check_decompression_budget((1 << 31) + 1, &e).is_err());
    // Within caps passes.
    assert!(p.check_decompression_budget(1024, &e).is_ok());
}

#[test]
fn opt_outs_are_explicit() {
    let p = SecurityPolicy {
        allow_traversal: true,
        ..SecurityPolicy::default()
    };
    assert!(p.validate_entry("../out").is_ok());
    let p = SecurityPolicy {
        allow_absolute_paths: true,
        ..SecurityPolicy::default()
    };
    assert!(p.validate_entry("/abs").is_ok());
}

#[test]
fn clean_archives_extract_untouched() {
    let out = temp_dir("clean");
    let bytes = poison_tar("sub/decoy.txt");
    let mut r = omnizip::tar::TarReader::from_bytes(&bytes).unwrap();
    r.extract_to(&out, &SecurityPolicy::default()).unwrap();
    assert_eq!(
        std::fs::read(out.join("sub/decoy.txt")).unwrap(),
        b"payload"
    );
    let _ = std::fs::remove_dir_all(&out);
}

fn poison_tar_symlink(name: &str, target: &str) -> Vec<u8> {
    let o = opts();
    let mut w = omnizip::tar::TarWriter::new();
    w.add_symlink(&NewEntry::symlink(name, target, &o), &o)
        .unwrap();
    w.finish_bytes().unwrap()
}

fn poison_zip_symlink(name: &str, target: &str) -> Vec<u8> {
    let o = opts();
    let mut w = omnizip::zip::ZipWriter::new();
    w.add_symlink(&NewEntry::symlink(name, target, &o), &o)
        .unwrap();
    w.finish_bytes().unwrap()
}

#[test]
fn rejects_escaping_symlink_targets() {
    let out = temp_dir("symesc");
    for target in [
        "/etc/passwd-style-attack",
        "../../outside-tree",
        "C:\\Windows\\evil",
        "\\\\server\\share\\evil",
    ] {
        let mut r =
            omnizip::tar::TarReader::from_bytes(&poison_tar_symlink("evil", target)).unwrap();
        let err = r
            .extract_to(&out, &SecurityPolicy::default())
            .expect_err("escaping symlink target must be rejected");
        assert!(err.to_string().contains("symlink"), "wrong error: {err}");
        let mut z =
            omnizip::zip::ZipReader::from_bytes(&poison_zip_symlink("evil", target)).unwrap();
        assert!(z.extract_to(&out, &SecurityPolicy::default()).is_err());
    }
    assert!(!out.join("evil").exists());
    let _ = std::fs::remove_dir_all(&out);
}

#[cfg(unix)]
#[test]
fn extracts_in_tree_symlinks() {
    let out = temp_dir("symok");
    let o = opts();
    let mut w = omnizip::tar::TarWriter::new();
    w.add_file(&NewEntry::file("data.txt", &o), b"payload", &o)
        .unwrap();
    w.add_symlink(&NewEntry::symlink("link", "data.txt", &o), &o)
        .unwrap();
    w.add_symlink(&NewEntry::symlink("sub/parent-link", "../data.txt", &o), &o)
        .unwrap();
    let bytes = w.finish_bytes().unwrap();
    let mut r = omnizip::tar::TarReader::from_bytes(&bytes).unwrap();
    r.extract_to(&out, &SecurityPolicy::default()).unwrap();
    assert_eq!(std::fs::read(out.join("link")).unwrap(), b"payload");
    assert_eq!(
        std::fs::read(out.join("sub/parent-link")).unwrap(),
        b"payload"
    );
    let _ = std::fs::remove_dir_all(&out);
}

#[cfg(unix)]
#[test]
fn rejects_writes_through_symlinks() {
    let out = temp_dir("symwrite");
    let o = opts();
    // `alias` is a valid in-tree symlink to `real`; the next entry
    // writes THROUGH it. Even a benign target must not be traversed
    // by a later entry path.
    let mut w = omnizip::tar::TarWriter::new();
    w.add_directory(&NewEntry::directory("real", &o), &o)
        .unwrap();
    w.add_symlink(&NewEntry::symlink("alias", "real", &o), &o)
        .unwrap();
    w.add_file(&NewEntry::file("alias/pivot.txt", &o), b"pwn", &o)
        .unwrap();
    let bytes = w.finish_bytes().unwrap();
    let mut r = omnizip::tar::TarReader::from_bytes(&bytes).unwrap();
    let err = r
        .extract_to(&out, &SecurityPolicy::default())
        .expect_err("write through a symlink must be rejected");
    assert!(
        err.to_string().contains("traverses a symlink"),
        "wrong error: {err}"
    );
    assert!(!out.join("alias/pivot.txt").exists());
    assert!(!out.join("real/pivot.txt").exists());
    let _ = std::fs::remove_dir_all(&out);
}

#[cfg(unix)]
#[test]
fn symlink_escape_opt_out_restores_old_behavior() {
    let out = temp_dir("symopt");
    let o = opts();
    let mut w = omnizip::tar::TarWriter::new();
    w.add_symlink(&NewEntry::symlink("evil", "../../escapee", &o), &o)
        .unwrap();
    let bytes = w.finish_bytes().unwrap();
    let mut r = omnizip::tar::TarReader::from_bytes(&bytes).unwrap();
    let permissive = SecurityPolicy {
        allow_symlink_escape: true,
        ..SecurityPolicy::default()
    };
    r.extract_to(&out, &permissive).unwrap();
    assert!(std::fs::symlink_metadata(out.join("evil")).is_ok());
    let _ = std::fs::remove_dir_all(&out);
}

fn zip_with(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let o = opts();
    let mut w = omnizip::zip::ZipWriter::new();
    for (name, data) in entries {
        w.add_file(&NewEntry::file(*name, &o), data, &o).unwrap();
    }
    w.finish_bytes().unwrap()
}

#[test]
fn rejects_duplicate_zip_entry_paths() {
    let out = temp_dir("dup");
    let bytes = zip_with(&[("dup.txt", b"first"), ("dup.txt", b"second")]);
    let mut r = omnizip::zip::ZipReader::from_bytes(&bytes).unwrap();
    let err = r
        .extract_to(&out, &SecurityPolicy::default())
        .expect_err("duplicate entry path must be rejected");
    assert!(err.to_string().contains("duplicate entry path"), "{err}");
    let _ = std::fs::remove_dir_all(&out);

    // Explicit opt-out restores last-wins extraction.
    let out = temp_dir("dup-ok");
    let permissive = SecurityPolicy {
        allow_duplicate_paths: true,
        ..SecurityPolicy::default()
    };
    let mut r = omnizip::zip::ZipReader::from_bytes(&bytes).unwrap();
    r.extract_to(&out, &permissive).unwrap();
    assert_eq!(std::fs::read(out.join("dup.txt")).unwrap(), b"second");
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn rejects_case_colliding_zip_entry_paths() {
    let out = temp_dir("case");
    let bytes = zip_with(&[("README.txt", b"upper"), ("readme.txt", b"lower")]);
    let mut r = omnizip::zip::ZipReader::from_bytes(&bytes).unwrap();
    let err = r
        .extract_to(&out, &SecurityPolicy::default())
        .expect_err("case-insensitive collision must be rejected");
    assert!(err.to_string().contains("case collision"), "{err}");
    let _ = std::fs::remove_dir_all(&out);

    let out = temp_dir("case-ok");
    let permissive = SecurityPolicy {
        allow_case_collisions: true,
        ..SecurityPolicy::default()
    };
    let mut r = omnizip::zip::ZipReader::from_bytes(&bytes).unwrap();
    r.extract_to(&out, &permissive).unwrap();
    // On case-insensitive hosts (macOS default) the two names alias the
    // same directory entry; only require that extraction succeeds and
    // the path is present.
    assert!(out.join("README.txt").exists());
    assert!(out.join("readme.txt").exists());
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn rejects_archives_over_entry_count_limit() {
    let out = temp_dir("count");
    let bytes = zip_with(&[("a", b"1"), ("b", b"2"), ("c", b"3")]);
    let strict = SecurityPolicy {
        max_entry_count: Some(2),
        ..SecurityPolicy::default()
    };
    let mut r = omnizip::zip::ZipReader::from_bytes(&bytes).unwrap();
    let err = r
        .extract_to(&out, &strict)
        .expect_err("entry count over limit must be rejected");
    assert!(err.to_string().contains("entry limit"), "{err}");
    let _ = std::fs::remove_dir_all(&out);

    let out = temp_dir("count-ok");
    let unlimited = SecurityPolicy {
        max_entry_count: None,
        ..SecurityPolicy::default()
    };
    let mut r = omnizip::zip::ZipReader::from_bytes(&bytes).unwrap();
    r.extract_to(&out, &unlimited).unwrap();
    for name in ["a", "b", "c"] {
        assert!(out.join(name).exists());
    }
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn enforces_cumulative_total_size_not_just_per_entry() {
    let out = temp_dir("total");
    let a = [b'A'; 600];
    let b = [b'B'; 600];
    let bytes = zip_with(&[("a.bin", &a), ("b.bin", &b)]);
    let policy = SecurityPolicy {
        max_entry_size: Some(1000),
        max_total_size: Some(1000),
        max_ratio: None,
        ..SecurityPolicy::default()
    };
    let mut r = omnizip::zip::ZipReader::from_bytes(&bytes).unwrap();
    let err = r
        .extract_to(&out, &policy)
        .expect_err("two 600-byte entries exceed the 1000-byte total budget");
    assert!(err.to_string().contains("1000-byte budget"), "{err}");
    let _ = std::fs::remove_dir_all(&out);

    // Each entry fits and the total fits under a 1200-byte budget.
    let out = temp_dir("total-ok");
    let policy = SecurityPolicy {
        max_total_size: Some(1200),
        ..policy
    };
    let mut r = omnizip::zip::ZipReader::from_bytes(&bytes).unwrap();
    r.extract_to(&out, &policy).unwrap();
    assert_eq!(std::fs::read(out.join("a.bin")).unwrap().len(), 600);
    assert_eq!(std::fs::read(out.join("b.bin")).unwrap().len(), 600);
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn ratio_guard_has_a_grace_floor_in_extract_to() {
    let policy = SecurityPolicy {
        max_ratio: Some(2),
        ratio_grace_bytes: 1024,
        max_entry_size: None,
        max_total_size: None,
        ..SecurityPolicy::default()
    };
    // Tiny high-ratio entry: under the grace floor, must extract.
    let out = temp_dir("ratio-small");
    let small = zip_with(&[("tiny.bin", &[0u8; 100])]);
    let mut r = omnizip::zip::ZipReader::from_bytes(&small).unwrap();
    r.extract_to(&out, &policy).unwrap();
    assert_eq!(std::fs::read(out.join("tiny.bin")).unwrap().len(), 100);
    let _ = std::fs::remove_dir_all(&out);

    // Large high-ratio entry: above the floor and over the ratio cap.
    let out = temp_dir("ratio-big");
    let big = zip_with(&[("bomb.bin", &[0u8; 4096])]);
    let mut r = omnizip::zip::ZipReader::from_bytes(&big).unwrap();
    let err = r
        .extract_to(&out, &policy)
        .expect_err("high ratio above grace floor must be rejected");
    assert!(err.to_string().contains("compression ratio"), "{err}");
    assert!(!out.join("bomb.bin").exists());
    let _ = std::fs::remove_dir_all(&out);
}
