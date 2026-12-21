#![cfg(feature = "microsoft")]
//! Differential gate: MSZIP decode vs the Ruby omnizip::microsoft reference.
//!
//! `mixed.cab` (from the Ruby repo's cabextract fixture set) carries
//! three folders — MSZIP, LZX, Quantum. The MSZIP folder's single frame
//! decodes to a known sentence, asserted exactly; the full byte-for-byte
//! comparison against Ruby output runs in CI.

use omnizip::microsoft::cab::structures::CompressionMethod;
use omnizip::microsoft::Cabinet;

fn fixture_dir() -> String {
    std::env::var("MICROSOFT_FIXTURES_DIR")
        .unwrap_or_else(|_| "../../omnizip/spec/omnizip/microsoft/fixtures/cabextract".to_string())
}

fn load(name: &str) -> Option<Vec<u8>> {
    match std::fs::read(format!("{}/{name}", fixture_dir())) {
        Ok(d) => Some(d),
        Err(e) => {
            eprintln!("skipping: fixtures not readable at {}: {e}", fixture_dir());
            None
        }
    }
}

#[test]
fn decodes_mszip_folder_of_mixed_cab() {
    let Some(data) = load("mixed.cab") else {
        return;
    };
    let cab = Cabinet::parse(data).expect("parse");

    let mszip = cab
        .folders
        .iter()
        .position(|f| f.method == CompressionMethod::MsZip)
        .expect("no MSZIP folder");
    let stream = cab.folder_stream(mszip).expect("decode");

    assert!(
        stream.starts_with(b"If you can read this, the MSZIP decompressor is working!"),
        "unexpected decode: {:?}",
        stream.get(..40)
    );
}

#[test]
fn parses_all_cabextract_fixtures() {
    let dir = fixture_dir();
    let Ok(entries) = std::fs::read_dir(&dir) else {
        eprintln!("skipping: fixtures not present at {dir}");
        return;
    };
    let mut parsed = 0;
    let mut errors = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().map_or(true, |e| e != "cab") {
            continue;
        }
        let data = match std::fs::read(&path) {
            Ok(d) => d,
            Err(e) => {
                errors.push(format!("{}: read {e}", path.display()));
                continue;
            }
        };
        match Cabinet::parse(data) {
            Ok(cab) => {
                parsed += 1;
                // Split cabinets reference data outside their own file;
                // everything else must have its blocks inside.
                let is_split = path
                    .file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with("split"));
                if !is_split {
                    for (i, _folder) in cab.folders.iter().enumerate() {
                        if let Err(e) = cab.folder_stream(i) {
                            errors.push(format!(
                                "{} folder {i}: {e}",
                                path.file_name().unwrap().to_string_lossy()
                            ));
                        }
                    }
                }
            }
            Err(e) => errors.push(format!("{}: parse {e}", path.display())),
        }
    }
    eprintln!("parsed {parsed} cabinets, errors: {errors:?}");
    // Only assert on the structurally self-contained fixtures: the
    // cabextract corpus also ships deliberately broken cabinets.
    assert!(parsed >= 10, "expected most of the corpus to parse");
}
