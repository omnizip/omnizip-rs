#![cfg(all(
    feature = "cab",
    feature = "chm",
    feature = "hlp",
    feature = "lit",
    feature = "kwaj",
    feature = "oab",
    feature = "szdd",
    feature = "installshield"
))]
//! Deterministic mutation smoke test mirroring the fuzz targets: mutated
//! and truncated fixtures must never panic in any parser.

use omnizip::cab::Cabinet;

const SIMPLE: &[u8] = include_bytes!("../../fixtures/simple_none.cab");
const LIT: &[u8] = include_bytes!("../../fixtures/lit_ruby_compressor.lit");
const HLP: &[u8] = include_bytes!("../../fixtures/bindings/se.hlp");
const CHM: &[u8] = include_bytes!("../../fixtures/bindings/imlib2.chm");

const MAX_DECODED: usize = 1 << 20;

fn mutate(base: &[u8], seed: u64, flips: usize) -> Vec<u8> {
    let mut state = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    let mut data = base.to_vec();
    for _ in 0..flips {
        if data.is_empty() {
            break;
        }
        state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
        let index = ((state >> 33) as usize) % data.len();
        data[index] = match (state >> 3) % 3 {
            0 => (state >> 8) as u8,
            1 => data[index].wrapping_add(1),
            _ => data[index] ^ 0x80,
        };
    }
    data
}

fn exercise(data: &[u8]) {
    if let Ok(cab) = Cabinet::parse(data.to_vec()) {
        for folder in 0..cab.folders.len() {
            let _ = cab.folder_blocks(folder);
            let output_length = cab
                .files
                .iter()
                .filter(|f| usize::from(f.folder) == folder)
                .map(|f| f.folder_offset as usize + f.size as usize)
                .max()
                .unwrap_or(0);
            if output_length <= MAX_DECODED {
                let _ = cab.folder_stream(folder);
            }
        }
        let _ = cab.extract_all_salvage();
    }
    let _ = Cabinet::parse_salvage(data.to_vec());
    let _ = Cabinet::search(data);
    if let Ok(chm) = omnizip::chm::Chm::parse(data.to_vec()) {
        let _ = chm.find("index.html");
    }
    let _ = omnizip::lit::Lit::parse(data.to_vec());
    let _ = omnizip::hlp::Hlp::parse(data.to_vec());
    let _ = omnizip::kwaj::decompress(data);
    let _ = omnizip::szdd::decompress(data);
    let _ = omnizip::oab::decompress_full(data);
    let _ = omnizip::installshield::parse_header_data(data, None);
}

#[test]
fn mutated_fixtures_never_panic() {
    for (base, limit) in [(SIMPLE, 200), (LIT, 60), (HLP, 60), (CHM, 40)] {
        for seed in 0..limit {
            let data = mutate(base, seed, 1 + (seed as usize % 8));
            exercise(&data);
        }
        for len in [0usize, 1, 7, 20, 36, 80, base.len() / 2] {
            exercise(&base[..len.min(base.len())]);
        }
    }
}
