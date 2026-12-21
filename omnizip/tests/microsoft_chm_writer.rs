#![cfg(feature = "microsoft")]
//! CHM writer parity against Ruby-generated output and round-trip through
//! the existing `Chm` reader.

use omnizip::microsoft::chm::writer::{ChmSection, ChmWriter};
use omnizip::microsoft::chm::{Chm, CONTENT_NAME, CONTROL_NAME, RTABLE_NAME, SPANINFO_NAME};
use sha2::{Digest, Sha256};

fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

const RUBY_CHM: &[u8] = include_bytes!("../../fixtures/chm_ruby_compressor.chm");

fn ruby_sample_writer() -> ChmWriter {
    let mut writer = ChmWriter::new();
    writer
        .set_timestamp(1_700_000_000)
        .set_language_id(0x0409)
        .set_window_bits(16);
    writer.add_file(
        "/index.html",
        "<html><body>Hello CHM</body></html>".repeat(5),
    );
    let mut image = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    image.extend_from_slice(&"abc".repeat(100).into_bytes());
    writer.add_file_with_section("/image.png", image, ChmSection::Uncompressed);
    writer
}

fn sample_index() -> Vec<u8> {
    "<html><body>Hello CHM</body></html>".repeat(5).into_bytes()
}

fn sample_image() -> Vec<u8> {
    let mut image = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    image.extend_from_slice(&"abc".repeat(100).into_bytes());
    image
}

#[test]
fn chm_writer_matches_ruby_fixture() {
    assert_eq!(ruby_sample_writer().build().expect("build"), RUBY_CHM);
}

#[test]
fn chm_writer_round_trips_through_reader() {
    let bytes = ruby_sample_writer().build().expect("build");
    let chm = Chm::parse(bytes).expect("parse written CHM");
    assert_eq!(chm.version, 3);
    assert_eq!(chm.timestamp, 1_700_000_000);
    assert_eq!(chm.language, 0x0409);
    assert_eq!(chm.chunk_size, 4096);
    assert_eq!(chm.num_chunks, 1);
    assert_eq!(chm.files.len(), 2);
    assert_eq!(chm.system_files.len(), 4);
    let system_names: Vec<&str> = chm
        .system_files
        .iter()
        .map(|file| file.filename.as_str())
        .collect();
    assert!(system_names.contains(&CONTENT_NAME));
    assert!(system_names.contains(&CONTROL_NAME));
    assert!(system_names.contains(&RTABLE_NAME));
    assert!(system_names.contains(&SPANINFO_NAME));

    let index = chm.find("/index.html").expect("index entry");
    assert_eq!(chm.files[index].section, 1);
    assert_eq!(
        chm.extract_file(index).expect("extract index"),
        sample_index()
    );
    let image = chm.find("/image.png").expect("image entry");
    assert_eq!(chm.files[image].section, 0);
    assert_eq!(
        chm.extract_file(image).expect("extract image"),
        sample_image()
    );

    let all: std::collections::HashMap<String, Vec<u8>> = chm
        .extract_all()
        .expect("extract all")
        .into_iter()
        .collect();
    assert_eq!(all["/index.html"], sample_index());
    assert_eq!(all["/image.png"], sample_image());
}

#[test]
fn chm_writer_window_bits_round_trip() {
    for window_bits in [15u32, 21] {
        let mut writer = ChmWriter::new();
        writer
            .set_timestamp(1_700_000_000)
            .set_language_id(0x0409)
            .set_window_bits(window_bits);
        writer.add_file("/index.html", sample_index());
        let bytes = writer.build().expect("build");
        let chm = Chm::parse(bytes).expect("parse");
        let index = chm.find("/index.html").expect("index entry");
        assert_eq!(chm.extract_file(index).expect("extract"), sample_index());
    }
    let mut writer = ChmWriter::new();
    writer.set_window_bits(14);
    writer.add_file("/index.html", sample_index());
    assert!(writer.build().is_err());
    let mut writer = ChmWriter::new();
    writer.set_window_bits(22);
    writer.add_file("/index.html", sample_index());
    assert!(writer.build().is_err());
}

#[test]
fn chm_writer_multi_frame_lzx_round_trips() {
    let mut data = Vec::new();
    for i in 0..4000u32 {
        data.extend_from_slice(format!("line {i:04} of the compressed CHM stream\n").as_bytes());
    }
    assert!(data.len() > 96 * 1024);
    let mut writer = ChmWriter::new();
    writer.set_window_bits(16);
    writer.add_file("/big.txt", data.clone());
    let bytes = writer.build().expect("build");
    let chm = Chm::parse(bytes).expect("parse");
    let index = chm.find("/big.txt").expect("big entry");
    assert_eq!(chm.extract_file(index).expect("extract"), data);
}

#[test]
fn chm_writer_splits_large_directory_across_pmgl_chunks() {
    let mut writer = ChmWriter::new();
    let mut expected = std::collections::HashMap::new();
    for i in 0..120u32 {
        let name = format!("/very/long/directory/path/that/pads/entries/file_{i:03}.txt");
        let data = format!("content {i}");
        expected.insert(name.clone(), data.clone().into_bytes());
        writer.add_file_with_section(name, data, ChmSection::Uncompressed);
    }
    let bytes = writer.build().expect("build");
    let chm = Chm::parse(bytes).expect("parse");
    assert!(chm.num_chunks > 1, "expected multiple PMGL chunks");
    assert_eq!(chm.files.len(), expected.len());
    for (name, content) in &expected {
        let index = chm.find(name).unwrap_or_else(|| panic!("missing {name}"));
        assert_eq!(&chm.extract_file(index).expect("extract"), content);
    }
}

#[test]
fn chm_writer_multi_chunk_directory_matches_ruby_hash() {
    // Ruby CHM::Compressor output for 70 uncompressed files with long
    // paths: size 9906, sha256 cf213ad8...
    let mut writer = ChmWriter::new();
    writer
        .set_timestamp(1_700_000_000)
        .set_language_id(0x0409)
        .set_window_bits(16);
    for i in 0..70u32 {
        let data = format!("content {i}\n").repeat(1 + (i % 3) as usize);
        writer.add_file_with_section(
            format!("/very/long/directory/path/that/pads/entries/some_file_name_{i:03}.txt"),
            data,
            ChmSection::Uncompressed,
        );
    }
    let bytes = writer.build().expect("build");
    assert_eq!(bytes.len(), 9906);
    assert_eq!(
        sha256_hex(&bytes),
        "cf213ad866d4d18ad4b5c6e8b9b49f3b39201c42e7d7616ba1c9ab56d90acd4c"
    );
    let chm = Chm::parse(bytes).expect("parse");
    assert!(chm.num_chunks > 1);
    assert_eq!(chm.files.len(), 70);
}

#[test]
fn chm_writer_uncompressed_only_and_errors() {
    let mut writer = ChmWriter::new();
    writer.add_file_with_section("/a.txt", b"alpha", ChmSection::Uncompressed);
    let chm = Chm::parse(writer.build().expect("build")).expect("parse");
    assert!(chm.system_files.is_empty());
    let index = chm.find("/a.txt").expect("a");
    assert_eq!(chm.extract_file(index).expect("extract"), b"alpha");

    assert!(ChmWriter::new().build().is_err());
}
