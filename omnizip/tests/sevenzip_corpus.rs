#![cfg(all(feature = "archive_core", feature = "extraction", feature = "sevenzip"))]
//! Conformance against the extraction-testsuite corpus for the 7z
//! formats the reader covers, including the BCJ2 multi-stream folder
//! path. Locates the corpus via `EXTRACTION_TESTSUITE_DIR` or the
//! sibling checkout; skips when it is absent (CI clones it).

use omnizip::archive_core::ArchiveReader;
use omnizip::sevenzip::reader::SevenZipReader;
use std::path::PathBuf;

const SIGNATURE: [u8; 6] = [0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C];

fn fixtures_dir() -> PathBuf {
    std::env::var_os("EXTRACTION_TESTSUITE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../extraction-testsuite")
        })
        .join("reference-docs")
        .join("archives")
        .join("fixtures")
}

/// Decode an embedded 7z from an SFX fixture into (name, size) pairs.
fn entries_of(name: &str) -> Vec<(String, usize)> {
    let path = fixtures_dir().join(name);
    let Ok(data) = std::fs::read(&path) else {
        eprintln!("skipping: corpus fixture {name} not checked out");
        return Vec::new();
    };
    let pos = data
        .windows(SIGNATURE.len())
        .position(|w| w == SIGNATURE)
        .unwrap_or_else(|| panic!("{name}: no embedded 7z signature"));
    let mut reader = SevenZipReader::from_bytes(&data[pos..]).expect("parse");
    let entries = ArchiveReader::entries(&mut reader).expect("entries");
    entries
        .iter()
        .enumerate()
        .map(|(i, e)| {
            let content = ArchiveReader::read_entry(&mut reader, i)
                .unwrap_or_else(|err| panic!("{}: {err}", e.name));
            let expected = e.size.unwrap_or_else(|| panic!("{}: no size", e.name));
            assert_eq!(
                content.len() as u64,
                expected,
                "{}: size {} != {expected}",
                e.name,
                content.len()
            );
            (e.name.clone(), content.len())
        })
        .collect()
}

#[test]
fn corpus_lzma_sfx() {
    let path = fixtures_dir().join("fonts_7z.exe");
    if !path.exists() {
        eprintln!("skipping: testsuite not checked out at {}", path.display());
        return;
    }
    let entries = entries_of("fonts_7z.exe");
    assert_eq!(
        entries,
        vec![
            ("Fonts".to_string(), 0),
            ("Fonts/Marlett.ttf".to_string(), 26_656),
        ]
    );
}

#[test]
fn corpus_bcj2_sfx() {
    let path = fixtures_dir().join("fonts_7z_with_bcj.exe");
    if !path.exists() {
        eprintln!("skipping: testsuite not checked out at {}", path.display());
        return;
    }
    let entries = entries_of("fonts_7z_with_bcj.exe");
    assert_eq!(
        entries,
        vec![
            ("test1.txt".to_string(), 13),
            ("test2.txt".to_string(), 13),
            ("test3.txt".to_string(), 13),
        ]
    );
}
