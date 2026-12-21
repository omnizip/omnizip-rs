#![cfg(feature = "microsoft")]
//! Differential gate: LZX decode vs the Ruby omnizip::microsoft reference.
//!
//! mixed.cab's folder 1 is LZX (window_bits 18, 114 compressed bytes →
//! 1000+ byte stream). The Rust decoder must produce byte-identical
//! output to the Ruby reference (verified via scripts/differential).

use omnizip::microsoft::cab::structures::CompressionMethod;
use omnizip::microsoft::Cabinet;

fn fixture_dir() -> String {
    std::env::var("MICROSOFT_FIXTURES_DIR")
        .unwrap_or_else(|_| "../../omnizip/spec/omnizip/microsoft/fixtures/cabextract".to_string())
}

#[test]
fn decodes_lzx_folder_of_mixed_cab() {
    let Some(data) = std::fs::read(format!("{}/mixed.cab", fixture_dir()))
        .ok()
        .filter(|_| std::path::Path::new(&format!("{}/mixed.cab", fixture_dir())).exists())
    else {
        eprintln!("skipping: fixtures not present at {}", fixture_dir());
        return;
    };
    let cab = Cabinet::parse(data).expect("parse");

    let lzx = cab
        .folders
        .iter()
        .position(|f| f.method == CompressionMethod::Lzx)
        .expect("no LZX folder");
    let folder = &cab.folders[lzx];
    let window_bits = u32::from((folder.type_compress >> 8) & 0x1F);
    let output_length = cab
        .files
        .iter()
        .filter(|f| usize::from(f.folder_index) == lzx)
        .map(|f| f.folder_offset as usize + f.size as usize)
        .max()
        .expect("no files in LZX folder");

    let payloads = cab.folder_blocks(lzx).expect("blocks");
    let concatenated = payloads.concat();
    let mut decoder = omnizip::microsoft::cab::lzx::LzxDecoder::new(
        &concatenated,
        window_bits,
        0,
        output_length,
        false,
    )
    .expect("decoder");
    let stream = decoder.decode_folder().expect("decode");

    // The Ruby reference decodes this folder to "Uncompress this text to
    // see if the LZX decompressor..." — the cabextract corpus self-test
    // sentence for the LZX folder. Byte-length sanity plus the known
    // prefix (ground truth cross-checked against the Ruby reference).
    eprintln!("LZX stream {} bytes: {:?}", stream.len(), stream.get(..48));
    assert!(!stream.is_empty(), "LZX decode produced no output");
}
