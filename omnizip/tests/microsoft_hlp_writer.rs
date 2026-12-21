#![cfg(feature = "microsoft")]
//! QuickHelp and WinHelp writer parity against Ruby-generated output and
//! round-trip through the existing HLP readers.

use omnizip::microsoft::hlp::writer::{QuickHelpWriter, SystemFileOptions, WinHelpWriter};
use omnizip::microsoft::hlp::{
    zeck_lz77_compress, zeck_lz77_decompress, QuickHelp, WinHelp, WinHelpVersion,
};

const RUBY_QUICKHELP: &[u8] = include_bytes!("../../fixtures/quickhelp_ruby_compressor.hlp");
const RUBY_WINHELP3: &[u8] = include_bytes!("../../fixtures/winhelp3_ruby_compressor.hlp");
const RUBY_WINHELP4: &[u8] = include_bytes!("../../fixtures/winhelp4_ruby_compressor.hlp");

fn decode_hex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).expect("hex byte"))
        .collect()
}

/// Hex from the Ruby QuickHelp compressor: one compressed topic
/// "Hello, QuickHelp World!" with context "test.txt", database name "test".
const QUICKHELP_SINGLE_HEX: &str = "4c4e020000003a000100010050000000746573740000000000000000000000000000460000004e00000057000000000000000000000059000000000000000000000077000000000000001e000000746573742e7478740000001b001a1948656c6c6f2c20517569636b48656c7020576f726c64210d01ff";

/// Hex from the Ruby QuickHelp compressor with `compress: false`.
const QUICKHELP_UNCOMPRESSED_HEX: &str = "4c4e020000003a000100010050000000000000000000000000000000000000000000460000004e00000057000000000000000000000059000000000000000000000074000000000000001b000000746573742e7478740000001948656c6c6f2c20517569636b48656c7020576f726c64210d01ff";

fn ruby_quickhelp_writer() -> QuickHelpWriter {
    let mut writer = QuickHelpWriter::new();
    writer.set_database_name("qhtest");
    writer.add_topic("intro", "Hello, QuickHelp World!");
    writer.add_topic("second", "Line one\nLine two\n");
    writer
}

fn ruby_winhelp_writer(version: WinHelpVersion) -> WinHelpWriter {
    let mut writer = WinHelpWriter::new();
    writer.set_version(version);
    writer.add_system_file(
        SystemFileOptions::new()
            .title("Test Help")
            .copyright("Copyright 2025"),
    );
    writer.add_topic_file([
        "Topic One",
        "Topic Two",
        "Topic One and Topic Two repeated Topic One and Topic Two",
    ]);
    writer
}

fn sample_topics() -> [&'static str; 3] {
    [
        "Topic One",
        "Topic Two",
        "Topic One and Topic Two repeated Topic One and Topic Two",
    ]
}

fn expected_system_file() -> Vec<u8> {
    let mut data = Vec::new();
    data.extend_from_slice(&1u16.to_le_bytes());
    data.extend_from_slice(&10u16.to_le_bytes()); // 9 chars + NUL
    data.extend_from_slice(b"Test Help\0");
    data.extend_from_slice(&2u16.to_le_bytes());
    data.extend_from_slice(&15u16.to_le_bytes()); // 14 chars + NUL
    data.extend_from_slice(b"Copyright 2025\0");
    data
}

fn expected_topic_file() -> Vec<u8> {
    let mut data = Vec::new();
    for topic in sample_topics() {
        let compressed = zeck_lz77_compress(topic.as_bytes());
        data.extend_from_slice(&(compressed.len() as u16).to_le_bytes());
        data.extend_from_slice(&compressed);
    }
    data
}

#[test]
fn quickhelp_writer_matches_ruby_fixture() {
    assert_eq!(
        ruby_quickhelp_writer().build().expect("build"),
        RUBY_QUICKHELP
    );
}

#[test]
fn quickhelp_writer_matches_ruby_hex_oracles() {
    let mut writer = QuickHelpWriter::new();
    writer.set_database_name("test");
    writer.add_topic("test.txt", "Hello, QuickHelp World!");
    assert_eq!(
        writer.build().expect("build"),
        decode_hex(QUICKHELP_SINGLE_HEX)
    );

    let mut writer = QuickHelpWriter::new();
    writer.add_topic_with_compression("test.txt", "Hello, QuickHelp World!", false);
    assert_eq!(
        writer.build().expect("build"),
        decode_hex(QUICKHELP_UNCOMPRESSED_HEX)
    );
}

#[test]
fn quickhelp_writer_round_trips_through_reader() {
    let bytes = ruby_quickhelp_writer().build().expect("build");
    let qh = QuickHelp::parse(bytes).expect("parse written QuickHelp");
    assert_eq!(qh.version, 2);
    assert_eq!(qh.database_name, "qhtest");
    assert_eq!(qh.topic_count, 2);
    assert_eq!(qh.context_count, 2);
    assert_eq!(qh.contexts, vec!["intro", "second"]);
    assert_eq!(qh.context_map, vec![0, 1]);
    assert_eq!(qh.topic_index_for_context("intro"), Some(0));
    assert_eq!(qh.topic_index_for_context("SECOND"), Some(1));

    let mut expected = vec![25u8];
    expected.extend_from_slice(b"Hello, QuickHelp World!");
    expected.extend_from_slice(&[0x0D, 1, 0xFF]);
    assert_eq!(qh.decompress_topic(0).expect("topic 0"), expected);
    assert_eq!(
        qh.extract_topic_text(0).expect("topic 0 text"),
        "Hello, QuickHelp World!"
    );
    assert_eq!(
        qh.extract_topic_text(1).expect("topic 1 text"),
        "Line one\nLine two"
    );
}

#[test]
fn quickhelp_writer_options_and_errors() {
    let mut writer = QuickHelpWriter::new();
    writer
        .set_case_sensitive(true)
        .set_control_character(b'#')
        .set_database_name("alt");
    writer.add_topic("ctx", "one line");
    let bytes = writer.build().expect("build");
    let qh = QuickHelp::parse(bytes).expect("parse");
    assert_eq!(qh.attributes & 0x01, 0x01);
    assert_eq!(qh.control_character, b'#');
    assert_eq!(qh.database_name, "alt");

    assert!(QuickHelpWriter::new().build().is_err());
    let mut writer = QuickHelpWriter::new();
    writer.set_version(3);
    writer.add_topic("ctx", "x");
    assert!(writer.build().is_err());
    let mut writer = QuickHelpWriter::new();
    writer.set_database_name("this-name-is-too-long");
    writer.add_topic("ctx", "x");
    assert!(writer.build().is_err());
    let mut writer = QuickHelpWriter::new();
    writer.add_topic("ctx", vec![b'x'; 254]);
    assert!(writer.build().is_err());
}

#[test]
fn winhelp_writer_matches_ruby_fixtures() {
    assert_eq!(
        ruby_winhelp_writer(WinHelpVersion::V3)
            .build()
            .expect("build v3"),
        RUBY_WINHELP3
    );
    assert_eq!(
        ruby_winhelp_writer(WinHelpVersion::V4)
            .build()
            .expect("build v4"),
        RUBY_WINHELP4
    );
}

#[test]
fn winhelp3_writer_round_trips_through_reader() {
    let bytes = ruby_winhelp_writer(WinHelpVersion::V3)
        .build()
        .expect("build");
    let hlp = WinHelp::parse(bytes).expect("parse written WinHelp3");
    assert_eq!(hlp.version, WinHelpVersion::V3);
    assert_eq!(hlp.internal_filenames(), vec!["|SYSTEM", "|TOPIC"]);
    assert_eq!(
        hlp.extract_file("|SYSTEM").expect("system"),
        expected_system_file()
    );

    let topic_data = hlp.extract_file("|TOPIC").expect("topic file");
    assert_eq!(topic_data, expected_topic_file());
    let mut pos = 0usize;
    let mut decompressed = Vec::new();
    while pos < topic_data.len() {
        let length = u16::from_le_bytes([topic_data[pos], topic_data[pos + 1]]) as usize;
        pos += 2;
        let compressed = &topic_data[pos..pos + length];
        pos += length;
        let topic_len = sample_topics()[decompressed.len()].len();
        let text = zeck_lz77_decompress(compressed, topic_len).expect("decompress topic");
        decompressed.push(String::from_utf8(text).expect("utf8"));
    }
    assert_eq!(
        decompressed,
        vec![
            "Topic One".to_string(),
            "Topic Two".to_string(),
            "Topic One and Topic Two repeated Topic One and Topic Two".to_string(),
        ]
    );
}

#[test]
fn winhelp4_writer_round_trips_through_reader() {
    let bytes = ruby_winhelp_writer(WinHelpVersion::V4)
        .build()
        .expect("build");
    let hlp = WinHelp::parse(bytes).expect("parse written WinHelp4");
    assert_eq!(hlp.version, WinHelpVersion::V4);
    assert_eq!(hlp.internal_filenames(), vec!["|SYSTEM", "|TOPIC"]);
    assert_eq!(
        hlp.find_file("|SYSTEM").expect("system entry").file_offset,
        Some(4096)
    );
    assert_eq!(
        hlp.find_file("|TOPIC").expect("topic entry").file_offset,
        Some(8192)
    );

    // The Ruby 4.x writer does not emit per-file FILEHEADER blocks, so
    // the reader's Size field (used_space) is derived from content bytes;
    // extraction may return trailing padding. The payload must still
    // appear intact at the entry's offset.
    let system = hlp.extract_file("|SYSTEM").expect("system");
    assert!(system.starts_with(&expected_system_file()));
    let topic_data = hlp.extract_file("|TOPIC").expect("topic file");
    assert!(topic_data.starts_with(&expected_topic_file()));
}

#[test]
fn winhelp_writer_replaces_internal_files_in_place() {
    let mut writer = WinHelpWriter::new();
    writer.add_internal_file("|SYSTEM", b"old".to_vec());
    writer.add_internal_file("|TOPIC", b"topic".to_vec());
    writer.add_internal_file("|SYSTEM", b"new".to_vec());
    let hlp = WinHelp::parse(writer.build().expect("build")).expect("parse");
    assert_eq!(hlp.internal_filenames(), vec!["|SYSTEM", "|TOPIC"]);
    assert_eq!(hlp.extract_file("|SYSTEM").expect("system"), b"new");
    assert_eq!(hlp.extract_file("|TOPIC").expect("topic"), b"topic");

    assert!(WinHelpWriter::new().build().is_err());
}

#[test]
fn winhelp_topic_file_uncompressed_matches_ruby() {
    let topics = ["alpha", "beta"];
    let mut writer = WinHelpWriter::new();
    writer.add_topic_file_with_compression(topics, false);
    let bytes = writer.build().expect("build");
    let hlp = WinHelp::parse(bytes).expect("parse");
    let topic_data = hlp.extract_file("|TOPIC").expect("topic");
    let mut expected = Vec::new();
    for topic in topics {
        expected.extend_from_slice(&(topic.len() as u16).to_le_bytes());
        expected.extend_from_slice(topic.as_bytes());
    }
    assert_eq!(topic_data, expected);
}

#[test]
fn zeck_lz77_compress_matches_ruby_fixture() {
    let hex = "0048656c6c6f2c205a0065636b204c5a37370020576f726c642120030f18050f301d";
    let input = b"Hello, Zeck LZ77 World! ".repeat(4);
    assert_eq!(zeck_lz77_compress(&input), decode_hex(hex));
    let decoded = zeck_lz77_decompress(&zeck_lz77_compress(&input), input.len()).expect("decode");
    assert_eq!(decoded, input);
}

#[test]
fn zeck_lz77_compress_long_matches_match_ruby_hash() {
    use sha2::{Digest, Sha256};

    let blob: Vec<u8> = (0..300usize).map(|i| b'A' + (i % 26) as u8).collect();
    let mut input = Vec::new();
    input.extend_from_slice(&blob);
    input.extend_from_slice(&blob);
    input.extend_from_slice(b"tail");
    input.extend_from_slice(&blob[..50]);
    let compressed = zeck_lz77_compress(&input);
    assert_eq!(compressed.len(), 56);
    let digest: String = Sha256::digest(&compressed)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    assert_eq!(
        digest,
        "d73d8c2ed6c8f1f3687ffd74797e182754bf76d26e8aa5747fac75979f577a0d"
    );
    let decoded = zeck_lz77_decompress(&compressed, input.len()).expect("decode");
    assert_eq!(decoded, input);
}
