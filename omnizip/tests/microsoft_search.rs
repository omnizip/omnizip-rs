#![cfg(feature = "microsoft")]
//! Embedded-cabinet search (Ruby `search`), exercised through the
//! `fixtures/simple_none.cab` fixture embedded in padding.

use omnizip::microsoft::Cabinet;

const SIMPLE: &[u8] = include_bytes!("../../fixtures/simple_none.cab");

#[test]
fn finds_an_embedded_cabinet() {
    let mut buf = vec![0xEE; 100];
    buf.extend_from_slice(SIMPLE);
    buf.extend_from_slice(&[0x11; 50]);

    let found = Cabinet::search(&buf);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].files.len(), 3);
    assert_eq!(found[0].extract_file(2).expect("extract"), b"third");
}

#[test]
fn skips_false_signatures_without_looping() {
    let mut buf = b"MSCF".to_vec();
    buf.extend_from_slice(&[0u8; 32]); // zero counts fail header validation
    assert!(Cabinet::search(&buf).is_empty());
}

#[test]
fn finds_multiple_cabinets_in_order() {
    let mut buf = Vec::new();
    buf.extend_from_slice(&[0x22; 10]);
    buf.extend_from_slice(SIMPLE);
    buf.extend_from_slice(&[0x33; 10]);
    buf.extend_from_slice(SIMPLE);

    let found = Cabinet::search(&buf);
    assert_eq!(found.len(), 2);
    assert_eq!(found[0].files[2].name, "c.txt");
    assert_eq!(found[1].files[2].name, "c.txt");
}

#[test]
fn empty_input_finds_nothing() {
    assert!(Cabinet::search(&[]).is_empty());
    assert!(Cabinet::search(b"no cabinets here").is_empty());
}
