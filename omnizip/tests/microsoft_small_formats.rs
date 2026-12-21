#![cfg(feature = "microsoft")]
//! Tests for the small Microsoft formats: SZDD, KWAJ, OAB.

use omnizip::microsoft::error::Error;
use omnizip::microsoft::kwaj::{self, KwajCompression, KwajOptions};
use omnizip::microsoft::oab;
use omnizip::microsoft::szdd::{self, SzddFormat};

fn fixtures_dir() -> String {
    std::env::var("MICROSOFT_FIXTURES_DIR")
        .unwrap_or_else(|_| "../../omnizip/spec/omnizip/microsoft/fixtures".to_string())
}

fn read_fixture(relative: &str) -> Option<Vec<u8>> {
    let path = format!("{}/{relative}", fixtures_dir());
    match std::fs::read(&path) {
        Ok(data) => Some(data),
        Err(e) => {
            eprintln!("skipping: fixture not readable at {path}: {e}");
            None
        }
    }
}

fn sample_data() -> Vec<u8> {
    let mut data = Vec::new();
    for i in 0..3000u32 {
        data.extend_from_slice(b"the quick brown fox jumps over the lazy dog\n");
        data.push((i % 251) as u8);
    }
    data
}

#[test]
fn szdd_parses_normal_and_qbasic_headers() {
    let normal = [
        0x53, 0x5A, 0x44, 0x44, 0x88, 0xF0, 0x27, 0x33, // SZDD signature
        0x41, // compression mode
        b't', // missing char
        0xD2, 0x04, 0x00, 0x00, // 1234
    ];
    let header = szdd::parse(&normal).expect("normal header");
    assert_eq!(header.format, SzddFormat::Normal);
    assert_eq!(header.length, 1234);
    assert_eq!(header.missing_char, Some(b't'));
    assert_eq!(header.data_offset(), 14);
    assert!(header.normal_format());

    let qbasic = [
        0x53, 0x5A, 0x20, 0x88, 0xF0, 0x27, 0x33, 0xD1, // QBASIC signature
        0x2E, 0x16, 0x00, 0x00, // 5678
    ];
    let header = szdd::parse(&qbasic).expect("qbasic header");
    assert_eq!(header.format, SzddFormat::QBasic);
    assert_eq!(header.length, 5678);
    assert_eq!(header.missing_char, None);
    assert_eq!(header.data_offset(), 12);
    assert!(!header.normal_format());
}

#[test]
fn szdd_rejects_bad_headers() {
    let mut bad_mode = [
        0x53, 0x5A, 0x44, 0x44, 0x88, 0xF0, 0x27, 0x33, 0x42, b't', 0xD2, 0x04, 0x00, 0x00,
    ];
    assert!(matches!(
        szdd::parse(&bad_mode),
        Err(Error::InvalidField { .. })
    ));
    bad_mode[8] = 0x41;
    assert!(szdd::parse(&bad_mode).is_ok());
    assert!(matches!(
        szdd::parse(b"NOTSZDD!"),
        Err(Error::InvalidSignature { .. })
    ));
    assert!(matches!(
        szdd::parse(&bad_mode[..10]),
        Err(Error::UnexpectedEof { .. })
    ));
}

#[test]
fn szdd_round_trips_normal_and_qbasic() {
    let data = sample_data();
    for (format, missing) in [
        (SzddFormat::Normal, Some(b't')),
        (SzddFormat::Normal, None),
        (SzddFormat::QBasic, None),
    ] {
        let compressed = szdd::compress(&data, format, missing).expect("compress");
        let header = szdd::parse(&compressed).expect("parse");
        assert_eq!(header.format, format);
        assert_eq!(header.length as usize, data.len());
        let expected_missing = match format {
            SzddFormat::Normal => Some(missing.unwrap_or(0)),
            SzddFormat::QBasic => None,
        };
        assert_eq!(header.missing_char, expected_missing);
        let out = szdd::extract(&compressed, &header).expect("extract");
        assert_eq!(out, data, "{format:?}");
    }
}

#[test]
fn szdd_qbasic_ruby_fixture_decodes() {
    let data = include_bytes!("../../fixtures/qbasic_ruby.szdd");
    let (header, out) = szdd::decompress(data).expect("decompress qbasic fixture");
    assert!(matches!(header.format, SzddFormat::QBasic));
    assert_eq!(header.length, 950);
    assert_eq!(out, "QBASIC format test ".repeat(50).into_bytes());
}

#[test]
fn szdd_suggested_filename_mirrors_ruby() {
    let normal = szdd::SzddHeader {
        format: SzddFormat::Normal,
        length: 0,
        missing_char: Some(b't'),
        filename: None,
    };
    assert_eq!(normal.suggested_filename("FILE.TX_"), "FILE.TXT");
    assert_eq!(normal.suggested_filename("file.tx_"), "file.txt");
    assert_eq!(normal.suggested_filename("noext"), "noext");
    let qbasic = szdd::SzddHeader {
        format: SzddFormat::QBasic,
        length: 0,
        missing_char: None,
        filename: None,
    };
    assert_eq!(qbasic.suggested_filename("file.tx_"), "file.tx_");
}

#[test]
fn kwaj_parses_libmspack_fixtures() {
    let dir = format!("{}/libmspack/kwajd", fixtures_dir());
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) => {
            eprintln!("skipping: kwaj fixture dir not readable at {dir}: {e}");
            return;
        }
    };
    let mut count = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("kwj") {
            continue;
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let data = std::fs::read(&path).expect("read fixture");
        let result = kwaj::parse(&data);
        // Malformed libmspack fixtures: truncated filename/extension fields
        // without a null terminator (rejected by Ruby and Rust alike).
        const MALFORMED: &[&str] = &[
            "cve-2018-14681.kwj",
            "f04.kwj",
            "f14.kwj",
            "f24.kwj",
            "f34.kwj",
            "f44.kwj",
            "f54.kwj",
            "f64.kwj",
            "f74.kwj",
            "f84.kwj",
            "f90.kwj",
            "f91.kwj",
            "f92.kwj",
            "f93.kwj",
            "f94.kwj",
        ];
        if MALFORMED.contains(&name) {
            assert!(result.is_err(), "{name} should be rejected");
        } else {
            let _header = result.unwrap_or_else(|e| panic!("{name}: {e}"));
            count += 1;
        }
    }
    // 51 fixtures in the libmspack set minus the 15 malformed ones above.
    assert!(
        count >= 36,
        "expected the kwajd fixture set, parsed {count}"
    );
}

#[test]
fn kwaj_parses_and_extracts_basic_fixture() {
    let Some(data) = read_fixture("libmspack/kwajd/f00.kwj") else {
        return;
    };
    let header = kwaj::parse(&data).expect("parse f00");
    assert_eq!(header.comp_type, kwaj::comp::NONE);
    assert_eq!(header.data_offset, 14);
    assert_eq!(header.headers, 0);
    let out = kwaj::extract(&data, &header).expect("extract f00");
    assert_eq!(out, vec![0xff]);
}

#[test]
fn kwaj_filename_and_extension_fields_parse() {
    let Some(data) = read_fixture("libmspack/kwajd/f21.kwj") else {
        return;
    };
    let header = kwaj::parse(&data).expect("parse f21");
    assert!(header.has_filename());
    assert!(header.has_file_extension());
    assert_eq!(header.filename.as_deref(), Some("12.1"));
}

#[test]
fn kwaj_round_trips_all_compression_methods() {
    let data = sample_data();
    for compression in [
        KwajCompression::None,
        KwajCompression::Xor,
        KwajCompression::Szdd,
    ] {
        let options = KwajOptions {
            compression,
            include_length: true,
            filename: Some("dir/hello.txt".to_string()),
            extra_data: Some(b"extra text".to_vec()),
        };
        let encoded = kwaj::compress(&data, &options).expect("compress");
        let header = kwaj::parse(&encoded).expect("parse");
        assert!(!header.compression_name().is_empty());
        assert_eq!(header.filename.as_deref(), Some("hello.txt"));
        assert_eq!(header.extra.as_deref(), Some(b"extra text".as_slice()));
        assert_eq!(header.length, Some(data.len() as u32));
        let decoded = kwaj::extract(&encoded, &header).expect("extract");
        assert_eq!(decoded, data, "{compression:?}");
    }
}

#[test]
fn kwaj_minimal_header_round_trip() {
    let data = b"short payload".to_vec();
    let options = KwajOptions {
        compression: KwajCompression::None,
        ..KwajOptions::default()
    };
    let encoded = kwaj::compress(&data, &options).expect("compress");
    assert_eq!(encoded[14..], data[..]);
    let (header, out) = kwaj::decompress(&encoded).expect("decompress");
    assert_eq!(header.headers, 0);
    assert_eq!(out, data);
}

#[test]
fn oab_decompresses_fixtures() {
    let Some(simple) = read_fixture("oab/test_simple.oab") else {
        return;
    };
    let out = oab::decompress_full(&simple).expect("decompress simple");
    assert_eq!(out.len(), 35);
    assert!(out.windows(13).any(|w| w == b"Hello, World!"));

    let Some(large) = read_fixture("oab/test_large.oab") else {
        return;
    };
    let out = oab::decompress_full(&large).expect("decompress large");
    assert_eq!(out.len(), 6400);
}

#[test]
fn oab_full_round_trips_across_blocks() {
    let data = sample_data();
    let encoded = oab::compress_full(&data, 32_768).expect("compress");
    let decoded = oab::decompress_full(&encoded).expect("decompress");
    assert_eq!(decoded, data);
    // Determinism.
    assert_eq!(
        encoded,
        oab::compress_full(&data, 32_768).expect("compress")
    );
}

#[test]
fn oab_incremental_round_trips() {
    let base = b"the base address book bytes".repeat(50);
    let target = sample_data();
    let patch = oab::compress_incremental(&target, &base, 4096).expect("patch");
    let decoded = oab::decompress_incremental(&patch, &base).expect("unpatch");
    assert_eq!(decoded, target);
}

#[test]
fn oab_rejects_corrupt_crc() {
    let data = sample_data();
    let mut encoded = oab::compress_full(&data, 32_768).expect("compress");
    let last = encoded.len() - 1;
    encoded[last] ^= 0xFF;
    assert!(matches!(
        oab::decompress_full(&encoded),
        Err(Error::InvalidField { .. })
    ));
}
