#![cfg(all(
    feature = "cab",
    feature = "chm",
    feature = "hlp",
    feature = "lit",
    feature = "kwaj",
    feature = "oab",
    feature = "szdd",
    feature = "installshield"
))]
//! Validator, modifier, repairer and streaming tooling tests.

use omnizip::cab::modifier::Modifier;
use omnizip::cab::repairer::{repair_cab, salvage_cab};
use omnizip::cab::writer::{CabWriter, WriterCompression};
use omnizip::cab::Cabinet;
use omnizip::format_support::streaming::StreamParser;
use omnizip::format_support::validator::{ValidationLevel, Validator};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

fn build_cab(compression: WriterCompression) -> Vec<u8> {
    let mut writer = CabWriter::new();
    writer.set_compression(compression);
    writer.set_set_id(7);
    writer.add_file_with_metadata("a.txt", "hello tools\n".repeat(10), 0x20, 22_562, 6_274);
    writer.add_file_with_metadata(
        "dir/b.bin",
        (0..40_000usize)
            .map(|i| (i % 251) as u8)
            .collect::<Vec<u8>>(),
        0x20,
        22_562,
        6_274,
    );
    writer.build().expect("build")
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "omnizip-format-tools-{}-{}-{tag}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("temp dir");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[test]
fn validator_levels_and_checksum_detection() {
    let cab = build_cab(WriterCompression::MsZip);
    let report = Validator::with_level(cab.clone(), ValidationLevel::Thorough).validate();
    assert!(report.valid, "errors: {:?}", report.errors);
    assert!(report
        .warnings
        .iter()
        .any(|w| w.contains("All checksums valid")));

    // Corrupt a payload byte inside the first CFDATA block (checksum now mismatches).
    let mut corrupt = cab.clone();
    let header_offset = 36 + 8;
    let file_entries_len = 16 + "a.txt".len() + 1 + 16 + "dir/b.bin".len() + 1;
    let data_offset = header_offset + file_entries_len;
    corrupt[data_offset + 8 + 1] ^= 0xFF;
    let report = Validator::new(corrupt).validate();
    assert!(!report.valid);
    assert!(report.errors.iter().any(|e| e.contains("Checksum")));

    let report = Validator::new(b"not an archive".to_vec()).validate();
    assert!(!report.valid);
    assert!(report.errors.iter().any(|e| e.contains("Unable to detect")));
}

#[test]
fn modifier_applies_operations_and_rebuilds() {
    let cab = build_cab(WriterCompression::MsZip);
    let mut modifier = Modifier::new(cab);
    modifier
        .add_file("new.txt", b"brand new".to_vec())
        .update_file("a.txt", b"updated a".to_vec())
        .rename_file("dir/b.bin", "b.bin")
        .remove_file("missing.txt");
    assert_eq!(modifier.preview().len(), 4);
    let report = modifier.save();
    assert!(report.success, "error: {:?}", report.error);
    assert_eq!(report.added, 1);
    assert_eq!(report.updated, 1);
    assert_eq!(report.renamed, 1);
    assert_eq!(report.removed, 1);

    let rebuilt = Cabinet::parse(report.output).expect("parse rebuilt");
    let names: Vec<&str> = rebuilt.files.iter().map(|f| f.name.as_str()).collect();
    assert_eq!(names, vec!["a.txt", "new.txt", "b.bin"]);
    assert_eq!(rebuilt.extract_file(0).unwrap(), b"updated a");
    assert_eq!(rebuilt.extract_file(1).unwrap(), b"brand new");
    assert_eq!(rebuilt.extract_file(2).unwrap().len(), 40_000);
}

#[test]
fn repairer_salvages_and_rebuilds() {
    let cab = build_cab(WriterCompression::MsZip);
    let report = repair_cab(&cab, true);
    assert!(report.success, "error: {:?}", report.error);
    assert_eq!(report.stats.recovered, 2);
    assert_eq!(report.stats.failed, 0);
    assert_eq!(report.recovered_files, vec!["a.txt", "dir/b.bin"]);
    let repaired = Cabinet::parse(report.repaired_bytes.expect("bytes")).expect("parse");
    assert_eq!(repaired.files.len(), 2);
    assert_eq!(
        repaired.extract_file(0).unwrap(),
        "hello tools\n".repeat(10).as_bytes()
    );

    let salvaged = salvage_cab(&cab);
    assert_eq!(salvaged.files.len(), 2);
    assert_eq!(salvaged.files[0].0, "a.txt");
    assert_eq!(salvaged.stats.recovered, 2);

    // A truncated stream yields a failed repair when nothing is recoverable.
    let report = repair_cab(&cab[..10], true);
    assert!(!report.success);
}

#[test]
fn streaming_parses_and_extracts_cab() {
    let cab = build_cab(WriterCompression::None);
    let mut parser = StreamParser::new(&cab).expect("stream");
    parser.set_chunk_size(1024);
    assert_eq!(parser.files().len(), 2);
    let first = parser.stream_file_data(0).expect("stream data");
    let joined: Vec<u8> = first.flat_map(<[u8]>::to_vec).collect();
    assert_eq!(joined, "hello tools\n".repeat(10).as_bytes());

    let out = TempDir::new("stream");
    let stats = parser.extract_streaming(&out.path);
    assert_eq!(stats.extracted, 2);
    assert_eq!(stats.failed, 0);
    assert_eq!(
        std::fs::read(out.path.join("a.txt")).unwrap(),
        "hello tools\n".repeat(10).as_bytes()
    );
    assert_eq!(
        std::fs::read(out.path.join("dir/b.bin")).unwrap().len(),
        40_000
    );
}
