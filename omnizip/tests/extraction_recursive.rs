#![cfg(feature = "extraction")]
//! Recursive extraction and selection against the Ruby omnizip::extraction
//! example archives (`../omnizip/spec/examples/archives`).

use omnizip::extraction::selection::{fnmatch, select_files, select_filter};
use omnizip::extraction::{extract_recursive, extract_selected, Error};
use std::path::PathBuf;

fn examples_dir() -> PathBuf {
    std::env::var_os("EXTRACTION_EXAMPLES_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../omnizip/spec/examples/archives")
        })
}

fn load(name: &str) -> Option<Vec<u8>> {
    let path = examples_dir().join(name);
    match std::fs::read(&path) {
        Ok(data) => Some(data),
        Err(e) => {
            eprintln!("skipping: example not readable at {}: {e}", path.display());
            None
        }
    }
}

fn paths(files: &[omnizip::extraction::ExtractedFile]) -> Vec<String> {
    files.iter().map(|f| f.path.clone()).collect()
}

#[test]
fn recursive_multi_nested_expands_in_place() {
    let Some(data) = load("multi_nested.zip") else {
        return;
    };
    let files = extract_recursive(&data, "multi_nested.zip").expect("extract");
    assert_eq!(
        paths(&files),
        vec![
            "file_at_root.txt",
            "level1.zip/file_at_level1.txt",
            "level1.zip/level2.zip/file_at_level2.txt",
            "level1.zip/level2.zip/level3.zip/file_at_deepest.txt",
        ]
    );
    let deepest = files
        .iter()
        .find(|f| f.path.ends_with("file_at_deepest.txt"))
        .expect("deepest");
    assert_eq!(deepest.content, b"Deepest level content");
}

#[test]
fn recursive_nested_archives_and_selection() {
    let Some(data) = load("nested_archives.zip") else {
        return;
    };
    let files = extract_recursive(&data, "nested_archives.zip").expect("extract");
    assert_eq!(
        paths(&files),
        vec![
            "file3",
            "several_files.zip/file1",
            "several_files.zip/file2"
        ]
    );

    let selected = extract_selected(
        &data,
        "nested_archives.zip",
        Some(&["several_files.zip/file2".to_string()]),
        None,
    )
    .expect("select");
    assert_eq!(paths(&selected), vec!["several_files.zip/file2"]);

    // Explicit selection forces recursion even when the caller asked
    // for the non-recursive flow.
    let selected_root = extract_selected(
        &data,
        "nested_archives.zip",
        Some(&["file3".to_string()]),
        None,
    )
    .expect("select root");
    assert_eq!(paths(&selected_root), vec!["file3"]);

    let missing = extract_selected(
        &data,
        "nested_archives.zip",
        Some(&["missing".to_string()]),
        None,
    );
    assert!(matches!(missing, Err(Error::FileNotFound { .. })));
}

#[test]
fn recursive_multi_nested_deep_selection() {
    let Some(data) = load("multi_nested.zip") else {
        return;
    };
    let deep = "level1.zip/level2.zip/level3.zip/file_at_deepest.txt".to_string();
    let files = extract_selected(
        &data,
        "multi_nested.zip",
        Some(std::slice::from_ref(&deep)),
        None,
    )
    .expect("deep selection");
    assert_eq!(paths(&files), vec![deep]);
    assert_eq!(files[0].content, b"Deepest level content");
}

#[test]
fn recursive_filter_and_globs() {
    let dir = examples_dir();
    let all = vec![
        omnizip::extraction::ExtractedFile {
            path: "a/x.txt".into(),
            content: Vec::new(),
        },
        omnizip::extraction::ExtractedFile {
            path: "b/y.txt".into(),
            content: Vec::new(),
        },
        omnizip::extraction::ExtractedFile {
            path: "ignore".into(),
            content: Vec::new(),
        },
    ];
    let matched = select_filter(&all, "**/*.txt").expect("filter");
    assert_eq!(paths(&matched), vec!["a/x.txt", "b/y.txt"]);
    assert!(matches!(
        select_filter(&all, "nomatch*"),
        Err(Error::FilterNotFound { .. })
    ));
    assert!(fnmatch("*.TTF", "dir/AndaleMo.TTF"));
    assert!(fnmatch("file?", "file1"));
    assert!(!fnmatch("file?", "file12"));
    assert!(fnmatch("[fl]ile1", "file1"));
    assert!(!fnmatch("[!fl]ile1", "file1"));

    let Some(data) = load("several_files.zip") else {
        return;
    };
    let selected = extract_selected(&data, "several_files.zip", None, Some("*2")).expect("select");
    assert_eq!(paths(&selected), vec!["file2"]);

    // Nested CAB inside an SFX exe: recursive expansion of the exe by
    // content detection, then a filter on the expanded names.
    if let Some(exe) = load("fonts_nested_cab.exe") {
        let selected =
            extract_selected(&exe, "fonts_nested_cab.exe", None, Some("*.TTF")).expect("select");
        assert_eq!(selected.len(), 1);
        assert!(selected[0].path.ends_with("AndaleMo.TTF"));
    }
    drop(dir);
}

#[test]
fn recursive_failing_subarchive_keeps_leaf() {
    let Some(data) = load("fonts_failing_subarchive.zip") else {
        return;
    };
    let files = extract_recursive(&data, "fonts_failing_subarchive.zip").expect("extract");
    let names = paths(&files);
    assert!(names.iter().any(|p| p.ends_with("Marlett.ttf")));
    assert!(names.iter().any(|p| p.ends_with("failing.exe")));
}

#[test]
fn recursive_tar_gz_and_xar_chain() {
    if let Some(data) = load("fonts.tar.gz") {
        let files = extract_recursive(&data, "fonts.tar.gz").expect("tar.gz");
        assert!(files.iter().any(|f| f.path.ends_with("Marlett.ttf")));
    }
    if let Some(data) = load("archive.pkg") {
        let files = extract_recursive(&data, "archive.pkg").expect("xar pkg");
        assert_eq!(paths(&files), vec!["Payload.cpio.gz/Folder/file.txt"]);
    }
}

#[test]
fn ole_msi_dump_and_recursive_cab_expansion() {
    let Some(data) = load("fonts.msi") else {
        return;
    };
    let single = extract_once_for_test(&data);
    assert!(single.iter().any(|p| p.ends_with(".cab")), "cab renamed");
    assert!(single.iter().any(|p| p == "_______________.cab"));

    let files = extract_recursive(&data, "fonts.msi").expect("recursive msi");
    let marlett = files
        .iter()
        .find(|f| f.path == "_______________.cab/Marlett.ttf")
        .expect("Marlett.ttf under expanded cab");
    assert_eq!(marlett.content.len(), 26656);
}

fn extract_once_for_test(data: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    omnizip::extraction::extract_once(data, "fonts.msi", 0, &mut out).expect("extract_once");
    paths(&out)
}

#[test]
fn select_files_preserves_request_order() {
    let files = vec![
        omnizip::extraction::ExtractedFile {
            path: "a.txt".into(),
            content: vec![1],
        },
        omnizip::extraction::ExtractedFile {
            path: "b.txt".into(),
            content: vec![2],
        },
    ];
    let sel = select_files(&files, &["b.txt".to_string(), "a.txt".to_string()]).expect("select");
    assert_eq!(paths(&sel), vec!["b.txt", "a.txt"]);
}
