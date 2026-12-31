#![cfg(all(feature = "extraction", feature = "zip", feature = "lzma"))]
//! Extraction-policy hardening tests for the recursive walker:
//! duplicate/case collisions, entry-count and cumulative-size budgets
//! shared across nested archives, and bounded gzip/xz decompression.

use omnizip::archive_core::security::SecurityPolicy;
use omnizip::archive_core::write_options::WriteOptions;
use omnizip::archive_core::{ArchiveError, ArchiveWriter, NewEntry};
use omnizip::extraction::{extract_recursive, extract_recursive_with_policy, Error};

fn zip_with(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let o = WriteOptions::deterministic().with_mtime(1_700_000_000);
    let mut w = omnizip::zip::ZipWriter::new();
    for (name, data) in entries {
        w.add_file(&NewEntry::file(*name, &o), data, &o).unwrap();
    }
    w.finish_bytes().unwrap()
}

fn paths(files: &[omnizip::extraction::ExtractedFile]) -> Vec<String> {
    files.iter().map(|f| f.path.clone()).collect()
}

#[test]
fn walker_rejects_duplicate_entry_paths() {
    let bytes = zip_with(&[("same.txt", b"first"), ("same.txt", b"second")]);
    let err = extract_recursive(&bytes, "dup.zip").expect_err("duplicate paths must fail");
    assert!(
        matches!(err, Error::Archive(ArchiveError::Security(_))),
        "expected security error, got {err:?}"
    );
    assert!(err.to_string().contains("duplicate entry path"), "{err}");

    let permissive = SecurityPolicy {
        allow_duplicate_paths: true,
        ..SecurityPolicy::default()
    };
    let files = extract_recursive_with_policy(&bytes, "dup.zip", &permissive).unwrap();
    assert_eq!(files.len(), 2);
    assert_eq!(files[0].content, b"first");
    assert_eq!(files[1].content, b"second");
}

#[test]
fn walker_rejects_case_colliding_entry_paths() {
    let bytes = zip_with(&[("README.txt", b"upper"), ("readme.txt", b"lower")]);
    let err = extract_recursive(&bytes, "case.zip").expect_err("case collision must fail");
    assert!(matches!(err, Error::Archive(ArchiveError::Security(_))));
    assert!(err.to_string().contains("case collision"), "{err}");

    let permissive = SecurityPolicy {
        allow_case_collisions: true,
        ..SecurityPolicy::default()
    };
    let mut files = extract_recursive_with_policy(&bytes, "case.zip", &permissive).unwrap();
    files.sort_by(|a, b| a.path.cmp(&b.path));
    assert_eq!(paths(&files), vec!["README.txt", "readme.txt"]);
}

#[test]
fn walker_entry_count_budget_is_shared_across_nested_archives() {
    let inner = zip_with(&[("a.bin", b"a"), ("b.bin", b"b")]);
    let outer = zip_with(&[("inner.zip", &inner)]);
    let strict = SecurityPolicy {
        max_entry_count: Some(2),
        max_total_size: None,
        max_ratio: None,
        ratio_grace_bytes: 0,
        ..SecurityPolicy::default()
    };
    // Outer (1 entry) + inner (2 entries) = 3 > 2, even though each
    // archive individually has at most 2 entries.
    let err = extract_recursive_with_policy(&outer, "outer.zip", &strict)
        .expect_err("shared entry budget must fire");
    assert!(matches!(err, Error::Archive(ArchiveError::Security(_))));
    assert!(err.to_string().contains("entry limit"), "{err}");

    let ok = SecurityPolicy {
        max_entry_count: Some(3),
        ..strict
    };
    let files = extract_recursive_with_policy(&outer, "outer.zip", &ok).unwrap();
    assert_eq!(paths(&files), vec!["inner.zip/a.bin", "inner.zip/b.bin"]);
}

#[test]
fn walker_total_size_budget_is_shared_across_nested_archives() {
    let a = vec![0x11u8; 500];
    let b = vec![0x22u8; 500];
    let inner = zip_with(&[("a.bin", &a), ("b.bin", &b)]);
    let inner_len = inner.len() as u64;
    let outer = zip_with(&[("inner.zip", &inner)]);

    // Shared total = inner_len (the nested archive file itself) + 1000
    // (its entries). One byte short of that fails only under a shared
    // budget: each archive alone is within the cap.
    let tight = SecurityPolicy {
        max_total_size: Some(inner_len + 999),
        max_entry_size: Some(inner_len + 1000),
        max_ratio: None,
        ratio_grace_bytes: 0,
        ..SecurityPolicy::default()
    };
    let err = extract_recursive_with_policy(&outer, "outer.zip", &tight)
        .expect_err("shared total budget must fire");
    assert!(matches!(err, Error::Archive(ArchiveError::Security(_))));
    assert!(err.to_string().contains("-byte budget"), "{err}");

    let ok = SecurityPolicy {
        max_total_size: Some(inner_len + 1000),
        ..tight
    };
    let files = extract_recursive_with_policy(&outer, "outer.zip", &ok).unwrap();
    assert_eq!(files.len(), 2);
}

#[test]
fn walker_bounds_gzip_and_xz_decompression() {
    let zeros = vec![0u8; 1 << 20];
    let policy = SecurityPolicy {
        max_entry_size: Some(4096),
        max_total_size: None,
        max_ratio: None,
        ratio_grace_bytes: 0,
        ..SecurityPolicy::default()
    };

    let gz = omnizip::archive_core::formats::gzip::compress(
        &zeros,
        &omnizip::archive_core::formats::gzip::GzipOptions::default(),
    )
    .unwrap();
    let err = extract_recursive_with_policy(&gz, "bomb.gz", &policy)
        .expect_err("gzip expansion over the per-entry cap must fail");
    assert!(
        matches!(err, Error::Archive(ArchiveError::Security(_))),
        "{err:?}"
    );
    assert!(err.to_string().contains("4096"), "{err}");

    let xz = omnizip::lzma::xz_compress(&zeros).unwrap();
    let err = extract_recursive_with_policy(&xz, "bomb.xz", &policy)
        .expect_err("xz expansion over the per-entry cap must fail");
    assert!(
        matches!(err, Error::Archive(ArchiveError::Security(_))),
        "{err:?}"
    );
    assert!(err.to_string().contains("4096"), "{err}");

    // Under a generous cap the same payloads extract normally.
    let generous = SecurityPolicy {
        max_entry_size: Some(2 << 20),
        ..policy
    };
    let files = extract_recursive_with_policy(&gz, "ok.gz", &generous).unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].content.len(), zeros.len());
    let files = extract_recursive_with_policy(&xz, "ok.xz", &generous).unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].content.len(), zeros.len());
}

// ---- ArchiveReader::extract_to boundary tests ----------------------

use omnizip::archive_core::ArchiveReader;

fn temp_dir(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("ozip-policy-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[test]
fn extract_to_rejects_duplicate_and_case_colliding_paths() {
    let out = temp_dir("dup");
    let dup = zip_with(&[("same.txt", b"first"), ("same.txt", b"second")]);
    let mut r = omnizip::zip::ZipReader::from_bytes(&dup).unwrap();
    let err = r
        .extract_to(&out, &SecurityPolicy::default())
        .expect_err("duplicate entry must be rejected");
    assert!(err.to_string().contains("duplicate entry path"), "{err}");
    let _ = std::fs::remove_dir_all(&out);

    let out = temp_dir("case");
    let case = zip_with(&[("README.txt", b"upper"), ("readme.txt", b"lower")]);
    let mut r = omnizip::zip::ZipReader::from_bytes(&case).unwrap();
    let err = r
        .extract_to(&out, &SecurityPolicy::default())
        .expect_err("case collision must be rejected");
    assert!(err.to_string().contains("case collision"), "{err}");
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn extract_to_enforces_entry_count_and_cumulative_size() {
    let out = temp_dir("count");
    let bytes = zip_with(&[("a", b"1"), ("b", b"2"), ("c", b"3")]);
    let strict = SecurityPolicy {
        max_entry_count: Some(2),
        ..SecurityPolicy::default()
    };
    let mut r = omnizip::zip::ZipReader::from_bytes(&bytes).unwrap();
    let err = r
        .extract_to(&out, &strict)
        .expect_err("entry count limit must fire");
    assert!(err.to_string().contains("entry limit"), "{err}");
    let _ = std::fs::remove_dir_all(&out);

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
        .expect_err("cumulative total budget must fire");
    assert!(err.to_string().contains("1000-byte budget"), "{err}");
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn extract_to_ratio_guard_has_grace_floor() {
    let policy = SecurityPolicy {
        max_ratio: Some(2),
        ratio_grace_bytes: 1024,
        max_entry_size: None,
        max_total_size: None,
        ..SecurityPolicy::default()
    };
    let out = temp_dir("ratio-small");
    let small = zip_with(&[("tiny.bin", &[0u8; 100])]);
    let mut r = omnizip::zip::ZipReader::from_bytes(&small).unwrap();
    r.extract_to(&out, &policy).unwrap();
    assert_eq!(std::fs::read(out.join("tiny.bin")).unwrap().len(), 100);
    let _ = std::fs::remove_dir_all(&out);

    let out = temp_dir("ratio-big");
    let big = zip_with(&[("bomb.bin", &[0u8; 4096])]);
    let mut r = omnizip::zip::ZipReader::from_bytes(&big).unwrap();
    let err = r
        .extract_to(&out, &policy)
        .expect_err("ratio over cap above grace floor must fail");
    assert!(err.to_string().contains("compression ratio"), "{err}");
    let _ = std::fs::remove_dir_all(&out);
}
