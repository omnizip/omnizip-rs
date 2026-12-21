#![cfg(feature = "microsoft")]
//! CAB salvage parsing/extraction, header metadata (reserve areas and
//! linked-cabinet fields), and embedded-cabinet SFX search.

use omnizip::microsoft::Cabinet;
use sha2::{Digest, Sha256};
use std::path::PathBuf;

const SIMPLE: &[u8] = include_bytes!("../../fixtures/simple_none.cab");
const FONTS_SFX: &[u8] = include_bytes!("../../fixtures/fonts_cab.exe");

fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn record_of<'a>(data: &'a [u8], name: &str) -> (&'a [u8], usize) {
    let pos = data
        .windows(name.len())
        .position(|w| w == name.as_bytes())
        .expect("file name present");
    let record_start = pos - 16;
    (&data[record_start..record_start + 16], record_start)
}

#[test]
fn parses_reserve_and_link_metadata() {
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../microsoft-testsuite/reference-docs/cab/fixtures");
    let Ok(data) = std::fs::read(fixtures.join("split-1.cab")) else {
        eprintln!("skipping: testsuite fixtures not checked out");
        return;
    };
    let cab = Cabinet::parse(data).expect("parse split-1");
    assert_eq!(cab.flags, 0x0006);
    assert_eq!(cab.set_id, 0x1764);
    assert_eq!(cab.cabinet_index, 0);
    assert_eq!(cab.header_resv, 100);
    assert_eq!(cab.folder_resv, 50);
    assert_eq!(cab.data_resv, 10);
    assert!(cab.has_reserve());
    assert!(cab.has_next_cabinet());
    assert!(!cab.has_prev_cabinet());
    assert_eq!(cab.prev_name, None);
    assert_eq!(cab.next_name.as_deref(), Some("Split-2.CAB"));
    assert_eq!(cab.next_info.as_deref(), Some("Split cabinet file 2/5"));

    let two = Cabinet::parse(std::fs::read(fixtures.join("split-2.cab")).unwrap()).unwrap();
    assert_eq!(two.set_id, cab.set_id);
    assert_eq!(two.cabinet_index, 1);
    assert!(two.has_prev_cabinet() && two.has_next_cabinet());
    assert_eq!(two.prev_name.as_deref(), Some("Split-1.CAB"));
    assert_eq!(two.prev_info.as_deref(), Some("Split cabinet file 1/5"));
    assert_eq!(two.next_name.as_deref(), Some("Split-3.CAB"));

    let five = Cabinet::parse(std::fs::read(fixtures.join("split-5.cab")).unwrap()).unwrap();
    assert_eq!(five.set_id, cab.set_id);
    assert!(five.has_prev_cabinet());
    assert!(!five.has_next_cabinet());
    assert_eq!(five.next_name, None);
}

#[test]
fn simple_cabinet_has_no_links_or_reserves() {
    let cab = Cabinet::parse(SIMPLE.to_vec()).expect("parse");
    assert_eq!(cab.flags, 0);
    assert_eq!(cab.header_resv, 0);
    assert_eq!(cab.folder_resv, 0);
    assert_eq!(cab.data_resv, 0);
    assert_eq!(cab.prev_name, None);
    assert_eq!(cab.next_name, None);
}

#[test]
fn salvage_skips_invalid_folder_index() {
    let mut data = SIMPLE.to_vec();
    let (_record, start) = record_of(&data, "bin/bb.bin");
    data[start + 8..start + 10].copy_from_slice(&9u16.to_le_bytes());
    assert!(Cabinet::parse(data.clone()).is_err());
    let cab = Cabinet::parse_salvage(data).expect("salvage parse");
    assert_eq!(cab.files.len(), 2);
    assert_eq!(cab.files[0].name, "a/hello.txt");
    assert_eq!(cab.files[1].name, "c.txt");
    assert_eq!(cab.files[1].folder_index, 0);
    assert_eq!(cab.extract_file(1).unwrap(), b"third");
}

#[test]
fn salvage_skips_empty_name() {
    let mut data = SIMPLE.to_vec();
    let (_, start) = record_of(&data, "c.txt");
    let name_pos = start + 16;
    data[name_pos] = 0;
    assert!(Cabinet::parse(data.clone()).is_err());
    let cab = Cabinet::parse_salvage(data).expect("salvage parse");
    assert_eq!(cab.files.len(), 2);
    assert_eq!(cab.files[0].name, "a/hello.txt");
    assert_eq!(cab.files[1].name, "bin/bb.bin");
}

#[test]
fn salvage_rejects_cabinet_with_no_valid_files() {
    let mut data = SIMPLE.to_vec();
    for name in ["a/hello.txt", "bin/bb.bin", "c.txt"] {
        let (_, start) = record_of(&data, name);
        data[start + 8..start + 10].copy_from_slice(&9u16.to_le_bytes());
    }
    let err = Cabinet::parse_salvage(data).unwrap_err();
    assert!(err.to_string().contains("No valid files found"));
}

#[test]
fn salvage_extraction_keeps_going() {
    let cab = Cabinet::parse(SIMPLE.to_vec()).expect("parse");
    let all = cab.extract_all_salvage();
    assert_eq!(all.len(), 3);
    let contents: Vec<Vec<u8>> = all.into_iter().map(|(_, r)| r.expect("extracts")).collect();
    assert_eq!(contents[1], b"second file content \xFF\xFE binary");
    assert_eq!(contents[2], b"third");
    assert_eq!(cab.extract_file_salvage(2).unwrap(), b"third");
    assert_eq!(
        cab.folder_stream_salvage(0).unwrap(),
        cab.folder_stream(0).unwrap()
    );
}

#[test]
fn search_extracts_embedded_cabinet_from_sfx() {
    let found = Cabinet::search(FONTS_SFX);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].files.len(), 1);
    assert_eq!(found[0].files[0].name, "Marlett.ttf");
    assert_eq!(found[0].files[0].size, 26_656);
    let content = found[0].extract_file(0).expect("extract");
    assert_eq!(content.len(), 26_656);
    assert_eq!(
        sha256_hex(&content),
        "c4225a8c2bbb7bec27da42e28a4df82a082cb6a705d9e8e32c41d867e7cde502"
    );
}
