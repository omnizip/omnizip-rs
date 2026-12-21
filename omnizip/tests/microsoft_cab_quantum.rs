#![cfg(feature = "microsoft")]
//! Differential gate: Quantum decode vs the Ruby omnizip::microsoft reference.
//!
//! mixed.cab's folder 2 is Quantum (window_bits 18): the single frame
//! decodes to the cabextract corpus self-test sentence for Quantum,
//! asserted exactly against the 7-Zip reference bytes.

use omnizip::microsoft::cab::structures::CompressionMethod;
use omnizip::microsoft::Cabinet;

fn fixture_dir() -> String {
    std::env::var("MICROSOFT_FIXTURES_DIR")
        .unwrap_or_else(|_| "../../omnizip/spec/omnizip/microsoft/fixtures/cabextract".to_string())
}

#[test]
fn decodes_quantum_folder_of_mixed_cab() {
    let Some(data) = std::fs::read(format!("{}/mixed.cab", fixture_dir()))
        .ok()
        .filter(|_| std::path::Path::new(&format!("{}/mixed.cab", fixture_dir())).exists())
    else {
        eprintln!("skipping: fixtures not present at {}", fixture_dir());
        return;
    };
    let cab = Cabinet::parse(data).expect("parse");

    let qtm = cab
        .folders
        .iter()
        .position(|f| f.method == CompressionMethod::Quantum)
        .expect("no Quantum folder");
    let folder = &cab.folders[qtm];
    let window_bits = ((folder.type_compress >> 8) & 0x1F) as u32;
    let output_length = cab
        .files
        .iter()
        .filter(|f| usize::from(f.folder_index) == qtm)
        .map(|f| f.folder_offset as usize + f.size as usize)
        .max()
        .expect("no files in Quantum folder");

    let payloads = cab.folder_blocks(qtm).expect("blocks");
    let concatenated = payloads.concat();
    let mut decoder =
        omnizip::microsoft::cab::quantum::QuantumDecoder::new(&concatenated, window_bits)
            .expect("decoder");
    let stream = decoder.decode_folder(output_length).expect("decode");

    // Ground truth from cabextract/7-Zip: the 59-byte self-test sentence
    // (trailing newline included), matching CFFILE.cbFile.
    let expected = b"If you can read this, the Quantum decompressor is working!\n";
    assert_eq!(stream, expected);
}
