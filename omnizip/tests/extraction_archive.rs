#![cfg(feature = "extraction")]
//! Filesystem Archive API tests: target-directory policy and selection.

use omnizip::extraction::{Archive, Error};
use std::path::PathBuf;

fn examples_dir() -> PathBuf {
    std::env::var_os("EXTRACTION_EXAMPLES_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../omnizip/spec/examples/archives")
        })
}

fn example(name: &str) -> Option<PathBuf> {
    let path = examples_dir().join(name);
    if path.exists() {
        Some(path)
    } else {
        eprintln!("skipping: example not present at {}", path.display());
        None
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "omnizip-extraction-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

#[test]
fn named_target_must_exist_and_be_empty() {
    let Some(path) = example("several_files.zip") else {
        return;
    };
    let archive = Archive::new(path);
    let base = temp_dir("target");
    let out = base.join("out");
    std::fs::create_dir(&out).unwrap();
    let target = archive.extract(Some(&out), false).expect("extract");
    assert_eq!(target, out);
    assert!(out.join("file1").is_file());
    assert!(out.join("file2").is_file());

    // Non-empty target refused.
    let err = archive.extract(Some(&out), false).unwrap_err();
    assert!(matches!(err, Error::TargetNotEmpty { .. }));
    assert_eq!(err.to_string(), "Target directory `out` is not empty.");

    // Missing named target is an IO (NotFound) error.
    let missing = base.join("gone");
    let err = archive.extract(Some(&missing), false).unwrap_err();
    assert!(matches!(err, Error::Io(_)));

    // A regular file is treated as a non-empty target.
    let file_target = base.join("afile");
    std::fs::write(&file_target, b"x").unwrap();
    let err = archive.extract(Some(&file_target), false).unwrap_err();
    assert!(matches!(err, Error::TargetNotEmpty { .. }));

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn selection_creates_target_and_checks_destinations() {
    let Some(path) = example("several_files.zip") else {
        return;
    };
    let archive = Archive::new(path);
    let base = temp_dir("selection");
    let out = base.join("out");
    std::fs::create_dir(&out).unwrap();
    std::fs::write(out.join("occupant.txt"), b"keep").unwrap();
    let written = archive
        .extract_files(Some(&out), &["file1".to_string()], None)
        .expect("extract files");
    assert_eq!(written, vec![out.join("file1")]);
    assert!(out.join("file1").is_file());
    assert!(out.join("occupant.txt").is_file());

    // Missing target (with parents) is created for selection mode.
    let nested = base.join("gone").join("deeper");
    let written = archive
        .extract_files(Some(&nested), &["file1".to_string()], None)
        .expect("create target");
    assert_eq!(written, vec![nested.join("file1")]);
    assert!(nested.join("file1").is_file());

    // Collision with an existing file is refused.
    let collision = base.join("collide");
    std::fs::create_dir(&collision).unwrap();
    std::fs::write(collision.join("file1"), b"mine").unwrap();
    let err = archive
        .extract_files(Some(&collision), &["file1".to_string()], None)
        .unwrap_err();
    assert!(matches!(err, Error::TargetExists { kind: "file", .. }));
    assert_eq!(err.to_string(), "Target file `file1` already exists.");
    assert_eq!(std::fs::read(collision.join("file1")).unwrap(), b"mine");

    // Collision with a directory.
    let dir_collision = base.join("dircol");
    std::fs::create_dir_all(dir_collision.join("file1")).unwrap();
    let err = archive
        .extract_files(Some(&dir_collision), &["file1".to_string()], None)
        .unwrap_err();
    assert!(matches!(
        err,
        Error::TargetExists {
            kind: "directory",
            ..
        }
    ));

    // Missing selection name.
    let err = archive
        .extract_files(Some(&base), &["missing".to_string()], None)
        .unwrap_err();
    assert!(matches!(err, Error::FileNotFound { .. }));

    // Selection by filter.
    let filtered = archive
        .extract_files(Some(&base.join("filtered")), &[], Some("*2"))
        .expect("filter extract");
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].file_name().unwrap(), "file2");

    let _ = std::fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn selection_refuses_dangling_symlink_without_writing_through() {
    use std::os::unix::fs::symlink;
    let Some(path) = example("several_files.zip") else {
        return;
    };
    let archive = Archive::new(path);
    let base = temp_dir("symlink");
    let out = base.join("out");
    std::fs::create_dir(&out).unwrap();
    symlink("link_destination", out.join("file1")).unwrap();
    let err = archive
        .extract_files(Some(&out), &["file1".to_string()], None)
        .unwrap_err();
    assert!(matches!(
        err,
        Error::TargetExists {
            kind: "symlink",
            ..
        }
    ));
    assert!(!out.join("link_destination").exists());
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn archive_files_selection_and_recursive_flag() {
    let Some(path) = example("multi_nested.zip") else {
        return;
    };
    let archive = Archive::new(path);
    let deep = archive
        .files(
            false,
            &["level1.zip/level2.zip/level3.zip/file_at_deepest.txt".to_string()],
            None,
        )
        .expect("deep selection forces recursion");
    assert_eq!(deep.len(), 1);
    assert_eq!(
        deep[0].path,
        "level1.zip/level2.zip/level3.zip/file_at_deepest.txt"
    );

    let flat = archive.files(false, &[], None).expect("flat");
    assert!(flat.iter().any(|f| f.path == "level1.zip"));
    assert!(!flat.iter().any(|f| f.path.contains("file_at_level1.txt")));

    let recursive = archive.files(true, &[], None).expect("recursive");
    assert!(recursive
        .iter()
        .any(|f| f.path == "level1.zip/file_at_level1.txt"));
}

#[test]
fn plain_file_and_directory_sources() {
    let Some(dir_path) = example("dir") else {
        return;
    };
    let archive = Archive::new(dir_path);
    let files = archive.files(true, &[], None).expect("dir files");
    assert!(files.iter().any(|f| f.path.ends_with("Marlett.ttf")));

    let Some(file_path) = example("file.txt") else {
        return;
    };
    let archive = Archive::new(file_path);
    let files = archive.files(true, &[], None).expect("plain file");
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].path, "file.txt");
}
