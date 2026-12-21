#![cfg(feature = "microsoft")]
//! LIT writer parity against Ruby-generated output and round-trip through
//! the existing `Lit` reader.

use omnizip::microsoft::lit::writer::LitWriter;
use omnizip::microsoft::lit::Lit;

const RUBY_LIT_WRITER: &[u8] = include_bytes!("../../fixtures/lit_writer_ruby.lit");
const RUBY_LIT_COMPRESSOR: &[u8] = include_bytes!("../../fixtures/lit_ruby_compressor.lit");

fn sample_files() -> Vec<(&'static str, Vec<u8>)> {
    let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    png.extend_from_slice(&"img".repeat(40).into_bytes());
    vec![
        (
            "/index.html",
            b"<html><body>Hello LIT</body></html>".to_vec(),
        ),
        ("/style.css", b"body { color: black; }\n".to_vec()),
        ("/pic.png", png),
        ("/notes.txt", b"notes for the reader\n".to_vec()),
    ]
}

fn ruby_lit_writer() -> LitWriter {
    let mut writer = LitWriter::new();
    for (name, data) in sample_files() {
        writer.add_file(name, data);
    }
    writer
}

fn fixture_guid(data: &[u8]) -> [u8; 16] {
    let mut guid = [0u8; 16];
    guid.copy_from_slice(&data[24..40]);
    guid
}

fn fixture_timestamp(data: &[u8]) -> u32 {
    u32::from_le_bytes([data[324], data[325], data[326], data[327]])
}

#[test]
fn lit_writer_matches_ruby_fixture() {
    assert_eq!(ruby_lit_writer().build().expect("build"), RUBY_LIT_WRITER);
}

#[test]
fn lit_writer_matches_existing_ruby_compressor_fixture() {
    let mut writer = LitWriter::new();
    writer
        .set_header_guid(fixture_guid(RUBY_LIT_COMPRESSOR))
        .set_timestamp(fixture_timestamp(RUBY_LIT_COMPRESSOR));
    writer.add_file("a.txt", b"hello LIT world");
    writer.add_file("sub/b.txt", b"second LIT file\n");
    assert_eq!(writer.build().expect("build"), RUBY_LIT_COMPRESSOR);
}

#[test]
fn lit_writer_round_trips_through_reader() {
    let bytes = ruby_lit_writer().build().expect("build");
    let lit = Lit::parse(bytes).expect("parse written LIT");
    assert_eq!(lit.version, 1);
    let dir = lit.directory.as_ref().expect("directory");
    assert!(dir.find("::DataSpace/NameList").is_some());
    assert!(dir.find("/manifest").is_some());

    let files = sample_files();
    for (name, data) in &files {
        assert_eq!(&lit.extract_file(name).expect("extract file"), data);
    }
    assert!(lit.extract_file("/missing").is_err());

    // The declared directory entry size for the manifest is the Ruby
    // estimate, larger than the bytes actually emitted.
    let manifest_entry = dir.find("/manifest").expect("manifest entry");
    assert_eq!(manifest_entry.section, 0);
    let namelist = lit
        .extract_file("::DataSpace/NameList")
        .expect("namelist bytes");
    assert_eq!(&namelist[..4], &[0x00, 0x00, 0x01, 0x00]);
}

#[test]
fn lit_writer_is_deterministic_and_validates() {
    let first = ruby_lit_writer().build().expect("build");
    let second = ruby_lit_writer().build().expect("build");
    assert_eq!(first, second);

    assert!(LitWriter::new().build().is_err());
    let mut writer = LitWriter::new();
    writer.set_version(2);
    writer.add_file("a.txt", b"x");
    assert!(writer.build().is_err());

    let mut writer = LitWriter::new();
    writer.add_file("a".repeat(256), b"x");
    assert!(writer.build().is_err());
}

#[test]
fn lit_writer_single_file_round_trip() {
    let mut writer = LitWriter::new();
    writer.add_file("only.txt", b"single file body");
    let bytes = writer.build().expect("build");
    let lit = Lit::parse(bytes).expect("parse");
    assert_eq!(
        lit.extract_file("only.txt").expect("extract"),
        b"single file body"
    );
}
