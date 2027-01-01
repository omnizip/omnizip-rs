//! Tests for `format_support::streaming`: the bounded-memory path-backed
//! `StreamingArchive` and the legacy in-memory `StreamParser` (#1091).

#![cfg(all(feature = "cab", feature = "chm"))]

use omnizip::cab::writer::{CabWriter, WriterCompression};
use omnizip::chm::writer::{ChmSection, ChmWriter};
use omnizip::format_support::detect::FormatKind;
use omnizip::format_support::streaming::{StreamParser, StreamingArchive};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "omnizip-streaming-archive-{}-{}-{tag}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("temp dir");
        Self { path }
    }

    fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn patterned(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| seed.wrapping_add((i % 251) as u8))
        .collect()
}

fn sample_text() -> Vec<u8> {
    b"hello tools\n".repeat(10)
}

fn build_cab() -> (Vec<u8>, Vec<(&'static str, Vec<u8>)>) {
    let a = sample_text();
    let b = patterned(40_000, 7);
    let mut writer = CabWriter::new();
    writer.set_compression(WriterCompression::MsZip);
    writer.set_set_id(7);
    writer.add_file_with_metadata("a.txt", a.clone(), 0x20, 22_562, 6_274);
    writer.add_file_with_metadata("dir/b.bin", b.clone(), 0x20, 22_562, 6_274);
    let bytes = writer.build().expect("build cab");
    (bytes, vec![("a.txt", a), ("dir/b.bin", b)])
}

fn build_chm() -> (Vec<u8>, Vec<(&'static str, Vec<u8>)>) {
    let index = b"<html><body>".repeat(200);
    let image = patterned(5_000, 3);
    let mut writer = ChmWriter::new();
    writer.add_file("/index.html", index.clone());
    writer.add_file_with_section("/image.bin", image.clone(), ChmSection::Uncompressed);
    let bytes = writer.build().expect("build chm");
    // CHM stores entries in directory order; check by name below.
    (bytes, vec![("/index.html", index), ("/image.bin", image)])
}

#[test]
fn streaming_archive_cab_round_trips_and_matches_legacy() {
    let dir = TempDir::new("cab");
    let (cab, expected) = build_cab();
    let archive_path = dir.join("test.cab");
    std::fs::write(&archive_path, &cab).unwrap();

    // Bounded path-backed archive: metadata only, then extract folder by folder.
    let archive = StreamingArchive::open(&archive_path).unwrap();
    assert_eq!(archive.format(), FormatKind::Cab);
    let entries = archive.entries();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].name, "a.txt");
    assert_eq!(entries[0].size, expected[0].1.len() as u64);
    assert_eq!(entries[1].name, "dir/b.bin");
    assert_eq!(entries[1].size, expected[1].1.len() as u64);

    let out = dir.join("bounded");
    let stats = archive.extract_to(&out);
    assert_eq!(stats.extracted, 2);
    assert_eq!(stats.failed, 0);
    assert_eq!(
        stats.bytes,
        (expected[0].1.len() + expected[1].1.len()) as u64
    );
    for (name, data) in &expected {
        assert_eq!(&std::fs::read(out.join(name)).unwrap(), data, "{name}");
    }

    // Parity with the legacy in-memory StreamParser extraction.
    let legacy_out = dir.join("legacy");
    let legacy = StreamParser::new(&cab).unwrap();
    assert_eq!(legacy.format(), FormatKind::Cab);
    assert_eq!(legacy.files().len(), 2);
    let legacy_stats = legacy.extract_streaming(&legacy_out);
    assert_eq!(legacy_stats, stats);
    for (name, data) in &expected {
        assert_eq!(
            &std::fs::read(legacy_out.join(name)).unwrap(),
            data,
            "{name}"
        );
    }
    // Legacy chunked iteration still yields the full buffered content.
    let joined: Vec<u8> = legacy
        .stream_file_data(0)
        .unwrap()
        .flat_map(<[u8]>::to_vec)
        .collect();
    assert_eq!(joined, expected[0].1);

    // Single-entry extraction writes one file and returns its length.
    let single = dir.join("single.bin");
    let written = archive.extract_file_to(1, &single).unwrap();
    assert_eq!(written, expected[1].1.len() as u64);
    assert_eq!(std::fs::read(&single).unwrap(), expected[1].1);

    // Owned-bytes construction avoids the archive copy.
    let archive2 = StreamingArchive::from_bytes(cab).unwrap();
    assert_eq!(archive2.format(), FormatKind::Cab);
    assert_eq!(archive2.entries().len(), 2);
}

#[test]
fn streaming_archive_chm_round_trips_and_matches_legacy() {
    let dir = TempDir::new("chm");
    let (chm, expected) = build_chm();
    let archive_path = dir.join("test.chm");
    std::fs::write(&archive_path, &chm).unwrap();

    let archive = StreamingArchive::open(&archive_path).unwrap();
    assert_eq!(archive.format(), FormatKind::Chm);
    let mut names: Vec<&str> = archive.entries().iter().map(|e| e.name.as_str()).collect();
    names.sort_unstable();
    let mut expected_names: Vec<&str> = expected.iter().map(|(n, _)| *n).collect();
    expected_names.sort_unstable();
    assert_eq!(names, expected_names);
    for entry in archive.entries() {
        let (_, data) = expected
            .iter()
            .find(|(name, _)| *name == entry.name.as_str())
            .expect("entry in expected set");
        assert_eq!(entry.size, data.len() as u64);
    }

    let out = dir.join("bounded");
    let stats = archive.extract_to(&out);
    assert_eq!(stats.extracted, 2);
    assert_eq!(stats.failed, 0);
    assert_eq!(
        stats.bytes,
        expected.iter().map(|(_, d)| d.len() as u64).sum::<u64>()
    );
    for (name, data) in &expected {
        let relative = name.trim_start_matches('/');
        assert_eq!(&std::fs::read(out.join(relative)).unwrap(), data, "{name}");
    }

    // Single-entry extraction by index (uncompressed section 0 file).
    let image_index = archive
        .entries()
        .iter()
        .position(|entry| entry.name == "/image.bin")
        .expect("image entry");
    let single = dir.join("image.bin");
    let written = archive.extract_file_to(image_index, &single).unwrap();
    assert_eq!(written, expected[1].1.len() as u64);
    assert_eq!(std::fs::read(&single).unwrap(), expected[1].1);

    // Parity with the legacy StreamParser.
    let legacy_out = dir.join("legacy");
    let legacy = StreamParser::new(&chm).unwrap();
    let legacy_stats = legacy.extract_streaming(&legacy_out);
    assert_eq!(legacy_stats, stats);
    for (name, data) in &expected {
        let relative = name.trim_start_matches('/');
        assert_eq!(
            &std::fs::read(legacy_out.join(relative)).unwrap(),
            data,
            "{name}"
        );
    }

    // Owned-bytes construction.
    let archive2 = StreamingArchive::from_bytes(chm).unwrap();
    assert_eq!(archive2.format(), FormatKind::Chm);
    assert_eq!(archive2.entries().len(), 2);
}

#[test]
fn streaming_archive_rejects_traversal_entries_and_non_archives() {
    let dir = TempDir::new("security");
    let mut writer = CabWriter::new();
    writer.set_compression(WriterCompression::None);
    writer.add_file("../escape.txt", b"escape".to_vec());
    writer.add_file("safe.txt", b"safe".to_vec());
    let cab = writer.build().expect("build cab with traversal name");
    let archive_path = dir.join("evil.cab");
    std::fs::write(&archive_path, &cab).unwrap();

    let archive = StreamingArchive::open(&archive_path).unwrap();
    let out = dir.join("out");
    let stats = archive.extract_to(&out);
    assert_eq!(stats.extracted, 1);
    assert_eq!(stats.failed, 1);
    assert_eq!(std::fs::read(out.join("safe.txt")).unwrap(), b"safe");
    assert!(!dir.join("escape.txt").exists());
    assert!(!dir.join("out").join("..").join("escape.txt").exists());

    // Legacy extract_streaming keeps its historical behaviour: the
    // traversal entry is counted as failed and not written.
    let legacy_out = dir.join("legacy-out");
    let legacy = StreamParser::new(&cab).unwrap();
    let legacy_stats = legacy.extract_streaming(&legacy_out);
    assert_eq!(legacy_stats.extracted, 1);
    assert_eq!(legacy_stats.failed, 1);
    assert_eq!(std::fs::read(legacy_out.join("safe.txt")).unwrap(), b"safe");

    // Non-CAB/CHM input is rejected by both layers.
    let bogus_path = dir.join("bogus.bin");
    std::fs::write(&bogus_path, b"not an archive at all").unwrap();
    assert!(StreamingArchive::open(&bogus_path).is_err());
    assert!(StreamingArchive::from_bytes(b"not an archive".to_vec()).is_err());
    assert!(StreamParser::new(b"not an archive").is_err());

    // Out-of-range single-entry extraction.
    assert!(archive.extract_file_to(99, &dir.join("x")).is_err());
}

#[test]
fn legacy_stream_parser_chunked_extraction_is_chunk_size_independent() {
    let dir = TempDir::new("chunks");
    let (cab, expected) = build_cab();
    let mut legacy = StreamParser::new(&cab).unwrap();
    legacy.set_chunk_size(128);
    let out = dir.join("out");
    let stats = legacy.extract_streaming(&out);
    assert_eq!(stats.extracted, 2);
    assert_eq!(stats.failed, 0);
    for (name, data) in &expected {
        assert_eq!(&std::fs::read(out.join(name)).unwrap(), data, "{name}");
    }
    let chunk_lengths: Vec<usize> = legacy
        .stream_file_data(1)
        .unwrap()
        .map(<[u8]>::len)
        .collect();
    assert!(chunk_lengths.len() > 1);
    assert!(chunk_lengths.iter().all(|&len| len <= 128));
    assert_eq!(chunk_lengths.iter().sum::<usize>(), expected[1].1.len());
}

#[test]
fn streaming_archive_parse_does_not_decode_payloads() {
    let dir = TempDir::new("parse-only");
    let (mut cab, _expected) = build_cab();
    // Corrupt the first MSZIP CFDATA payload (the "CK" signature at
    // CFDATA header + 8 bytes), leaving headers and the file table intact.
    let header_offset = 36 + 8; // CFHEADER + one CFFOLDER record
    let file_entries_len = 16 + "a.txt".len() + 1 + 16 + "dir/b.bin".len() + 1;
    let data_offset = header_offset + file_entries_len;
    cab[data_offset + 8] ^= 0xFF;

    // Bounded path-backed construction parses metadata only: it succeeds
    // without touching the corrupted payload.
    let archive =
        StreamingArchive::from_bytes(cab.clone()).expect("metadata parse must not decode payloads");
    assert_eq!(archive.entries().len(), 2);
    assert_eq!(archive.entries()[0].name, "a.txt");

    // Extraction gets as far as the corrupted folder and counts both
    // members of that folder as failed rather than panicking.
    let stats = archive.extract_to(&dir.join("out"));
    assert_eq!(stats.extracted, 0);
    assert_eq!(stats.failed, 2);

    // The legacy in-memory parser decodes every payload up front and fails.
    assert!(StreamParser::new(&cab).is_err());
}
