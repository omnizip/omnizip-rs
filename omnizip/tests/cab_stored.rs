#![cfg(feature = "cab")]
//! CAB parsing and stored extraction, exercised through the
//! `fixtures/simple_none.cab` fixture (assembled directly against the
//! cabinet wire format).

use omnizip::cab::structures::CompressionMethod;
use omnizip::cab::Cabinet;
use omnizip::format_support::detect::{detect_format, FormatKind};

const FIXTURE: &[u8] = include_bytes!("../../fixtures/simple_none.cab");

#[test]
fn detects_cab_format() {
    assert_eq!(detect_format(FIXTURE), FormatKind::Cab);
}

#[test]
fn parses_header_folders_and_files() {
    let cab = Cabinet::parse(FIXTURE.to_vec()).expect("parse");

    assert_eq!(cab.set_id, 0x1234);
    assert_eq!(cab.cabinet_index, 0);
    assert_eq!(cab.folders.len(), 1);
    assert_eq!(cab.folders[0].method, CompressionMethod::None);
    assert_eq!(cab.folders[0].data_blocks, 1);
    assert_eq!(cab.files.len(), 3);
    assert_eq!(
        cab.files
            .iter()
            .map(|f| f.name.as_str())
            .collect::<Vec<_>>(),
        ["a/hello.txt", "bin/bb.bin", "c.txt"]
    );
}

#[test]
fn extracts_stored_files_with_exact_content() {
    let cab = Cabinet::parse(FIXTURE.to_vec()).expect("parse");

    let hello = cab.extract_file(0).expect("extract");
    assert_eq!(
        hello,
        "README first line for stored cab test\n"
            .repeat(4)
            .into_bytes()
    );

    let bin = cab.extract_file(1).expect("extract");
    assert_eq!(bin, b"second file content \xFF\xFE binary");

    let third = cab.extract_file(2).expect("extract");
    assert_eq!(third, b"third");
}

#[test]
fn rejects_truncated_input() {
    let short = &FIXTURE[..10];
    assert!(Cabinet::parse(short.to_vec()).is_err());
}

#[test]
fn rejects_bad_signature() {
    let mut data = FIXTURE.to_vec();
    data[0] = b'X';
    assert!(Cabinet::parse(data).is_err());
}

#[test]
fn rejects_empty_cffile_name() {
    // The Ruby parser fails a cabinet whose first CFFILE record has a
    // zero-length name ("Cannot read string"); the engine must reject
    // it at parse time the same way.
    let mut data = FIXTURE.to_vec();
    let name_start = data
        .windows(12)
        .position(|w| w == b"a/hello.txt\0")
        .expect("first file name in fixture");
    data.insert(name_start, 0);

    let err = Cabinet::parse(data).expect_err("empty CFFILE name must be rejected");
    assert!(
        err.to_string().contains("CFFILE name length"),
        "unexpected error: {err}"
    );
}

#[test]
fn extract_all_matches_per_file_extraction() {
    let cab = Cabinet::parse(FIXTURE.to_vec()).expect("parse");
    let all = cab.extract_all().expect("extract_all");
    assert_eq!(all.len(), cab.files.len());
    for (index, bytes) in all {
        assert_eq!(bytes, cab.extract_file(index).expect("extract_file"));
    }
}
