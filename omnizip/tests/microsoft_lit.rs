#![cfg(feature = "microsoft")]
//! LIT parser conformance against the Microsoft Reader fixtures.

use omnizip::microsoft::lit::{Lit, GUID_DESENCRYPT, GUID_LZXCOMPRESS};
use omnizip::microsoft::Error;

fn fixture_dir() -> String {
    std::env::var("MICROSOFT_FIXTURES_DIR")
        .unwrap_or_else(|_| "../../omnizip/spec/omnizip/microsoft/fixtures".to_string())
}

fn load(name: &str) -> Option<Vec<u8>> {
    let path = format!("{}/atudl_lit/{name}", fixture_dir());
    match std::fs::read(&path) {
        Ok(data) => Some(data),
        Err(e) => {
            eprintln!("skipping: fixture not readable at {path}: {e}");
            None
        }
    }
}

#[test]
fn bill_lit_parses_metadata_and_manifest() {
    let Some(data) = load("bill.lit") else {
        return;
    };
    let lit = Lit::parse(data).expect("parse bill.lit");
    assert_eq!(lit.version, 1);
    assert_eq!(lit.pieces.len(), 5);
    assert_eq!(lit.content_offset, 9176);
    let dir = lit.directory.as_ref().expect("directory");
    assert_eq!(dir.num_chunks, 1);
    assert_eq!(dir.chunk_size, 8192);
    assert_eq!(dir.entries.len(), 41);

    let manifest_entry = lit.find("/manifest").expect("manifest entry");
    assert_eq!(manifest_entry.section, 0);
    assert_eq!(manifest_entry.offset, 201);
    assert_eq!(manifest_entry.size, 276);
    let manifest_bytes = lit.extract_file("/manifest").expect("manifest bytes");
    assert_eq!(manifest_bytes.len(), 276);

    let manifest = lit.manifest.as_ref().expect("manifest");
    assert_eq!(manifest.mappings.len(), 7);
    let mapping = &manifest.mappings[0];
    assert_eq!(mapping.internal_name, "bill2");
    assert_eq!(mapping.original_name, "bill2.htm");
    assert_eq!(mapping.content_type, "text/html");
    assert_eq!(mapping.offset, 0);
    assert_eq!(mapping.group, 0);
    assert!(manifest.find_by_internal("bill2").is_some());

    assert_eq!(lit.drm_level, 1);
    let section2 = lit.sections[2].as_ref().expect("EbEncryptDS section");
    assert_eq!(section2.name, "EbEncryptDS");
    assert!(section2.encrypted);
    assert!(section2.compressed);
    assert_eq!(section2.window_size, Some(18));
    assert_eq!(section2.uncompressed_length, 3708);
    assert_eq!(section2.compressed_length, 1966);
    assert_eq!(section2.reset_interval, 32768);
    assert!(section2.reset_table.is_empty());
    assert_eq!(
        section2.transforms,
        vec![GUID_DESENCRYPT.to_string(), GUID_LZXCOMPRESS.to_string()]
    );

    let section3 = lit.sections[3].as_ref().expect("EbEncryptOnlyDS section");
    assert_eq!(section3.name, "EbEncryptOnlyDS");
    assert!(section3.encrypted);
    assert!(!section3.compressed);
    assert_eq!(section3.transforms, vec![GUID_DESENCRYPT.to_string()]);

    let namelist = lit
        .extract_file("::DataSpace/NameList")
        .expect("namelist bytes");
    assert_eq!(&namelist[..4], &[0x3c, 0x00, 0x04, 0x00]);

    let encrypted = lit.extract_file("/data/bill2/content");
    assert!(matches!(encrypted, Err(Error::Unsupported { .. })));
    assert!(lit.extract_file("/does-not-exist").is_err());
}

#[test]
fn greek_art_lit_parses() {
    let Some(data) = load("A History of Greek Art.lit") else {
        return;
    };
    let lit = Lit::parse(data).expect("parse Greek Art");
    assert_eq!(lit.pieces.len(), 5);
    assert_eq!(lit.content_offset, 9176);
    let dir = lit.directory.as_ref().expect("directory");
    assert_eq!(dir.entries.len(), 45);
    let manifest = lit.manifest.as_ref().expect("manifest");
    assert_eq!(manifest.mappings.len(), 8);
    let section2 = lit.sections[2].as_ref().expect("section 2");
    assert_eq!(section2.name, "EbEncryptDS");
    assert!(section2.encrypted && section2.compressed);
    assert_eq!(section2.window_size, Some(18));
    assert_eq!(section2.uncompressed_length, 313146);
    assert_eq!(section2.compressed_length, 107126);
    assert_eq!(section2.reset_interval, 32768);
    assert_eq!(section2.reset_table.len(), 9);
    assert_eq!(lit.drm_level, 1);
}

#[test]
fn journey_lit_parses() {
    let Some(data) = load("A Journey To The Center Of The Earth.lit") else {
        return;
    };
    let lit = Lit::parse(data).expect("parse Journey");
    let dir = lit.directory.as_ref().expect("directory");
    assert_eq!(dir.entries.len(), 134);
    let manifest = lit.manifest.as_ref().expect("manifest");
    assert_eq!(manifest.mappings.len(), 54);
    let first = &manifest.mappings[0];
    assert_eq!(first.original_name, "Chapter1.htm");
    assert_eq!(first.content_type, "text/html");
    let section2 = lit.sections[2].as_ref().expect("section 2");
    assert_eq!(section2.uncompressed_length, 542303);
    assert_eq!(section2.compressed_length, 179812);
    assert_eq!(section2.reset_table.len(), 16);
}

#[test]
fn lit_rejects_non_lit() {
    assert!(Lit::parse(b"not a lit file".to_vec()).is_err());
    assert!(Lit::parse(Vec::new()).is_err());
}

const LZX_FIXTURE: &[u8] = include_bytes!("../../fixtures/lit_lzx.lit");

fn lzx_fixture_content() -> Vec<u8> {
    let mut text = String::new();
    let mut i = 0;
    while text.len() < 74_000 {
        text.push_str(&format!(
            "Line {i:04}: The quick brown fox jumps over the lazy dog.\n"
        ));
        i += 1;
    }
    text.into_bytes()[..74_000].to_vec()
}

#[test]
fn lzx_section_metadata_parses() {
    let lit = Lit::parse(LZX_FIXTURE.to_vec()).expect("parse lzx fixture");
    let dir = lit.directory.as_ref().expect("directory");
    assert_eq!(dir.entries.len(), 9);
    let section = lit.sections[1].as_ref().expect("MSCompressed section");
    assert_eq!(section.name, "MSCompressed");
    assert!(section.compressed);
    assert!(!section.encrypted);
    assert_eq!(section.transforms, vec![GUID_LZXCOMPRESS.to_string()]);
    assert_eq!(section.window_size, Some(15));
    assert_eq!(section.uncompressed_length, 74_000);
    assert_eq!(section.compressed_length, 74_048);
    assert_eq!(section.reset_interval, 32_768);
    assert_eq!(section.reset_table, vec![32_784, 65_568]);
    assert_eq!(lit.drm_level, 0);
}

#[test]
fn lzx_section_decodes_and_slices_files() {
    let lit = Lit::parse(LZX_FIXTURE.to_vec()).expect("parse lzx fixture");
    let expected = lzx_fixture_content();
    assert_eq!(lit.section_data(1).expect("section data"), expected);

    assert_eq!(lit.extract_file("/data/book/text").expect("text"), expected);
    assert_eq!(
        lit.extract_file("/data/book/excerpt").expect("excerpt"),
        expected[100..600].to_vec()
    );
    assert_eq!(
        lit.extract_file("/data/readme.txt").expect("readme"),
        b"plain section-0 readme\n"
    );
    assert!(lit.extract_file("/missing").is_err());
}

const RUBY_GENERATED: &[u8] = include_bytes!("../../fixtures/lit_ruby_compressor.lit");

#[test]
fn rejects_huge_piece_count_without_allocating() {
    let mut data = RUBY_GENERATED.to_vec();
    data[16..20].copy_from_slice(&0xF500_0005u32.to_le_bytes());
    assert!(Lit::parse(data).is_err());
    let mut data = RUBY_GENERATED.to_vec();
    data[16..20].copy_from_slice(&6u32.to_le_bytes());
    assert!(Lit::parse(data).is_err());
}

#[test]
fn parses_ruby_compressor_output() {
    let lit = Lit::parse(RUBY_GENERATED.to_vec()).expect("parse ruby-compressed LIT");
    assert_eq!(lit.content_offset, 9084);
    let dir = lit.directory.as_ref().expect("directory");
    let named: Vec<_> = dir.entries.iter().filter(|e| !e.name.is_empty()).collect();
    assert_eq!(named.len(), 4);
    assert_eq!(named[0].name, "a.txt");
    assert_eq!(named[1].name, "sub/b.txt");
    assert_eq!(lit.extract_file("a.txt").unwrap(), b"hello LIT world");
    assert_eq!(lit.extract_file("sub/b.txt").unwrap(), b"second LIT file\n");
}

#[test]
fn list_files_exposes_manifest_names() {
    let lit = Lit::parse(LZX_FIXTURE.to_vec()).expect("parse lzx fixture");
    let listed = lit.list_files(true);
    assert_eq!(listed.len(), 9);
    let text = listed
        .iter()
        .find(|f| f.internal_name == "/data/book/text")
        .expect("text entry");
    assert_eq!(text.section, 1);
    assert_eq!(text.offset, 0);
    assert_eq!(text.size, 74_000);
    assert_eq!(text.original_name.as_deref(), Some("text.txt"));
    assert_eq!(text.content_type.as_deref(), Some("text/plain"));

    let plain = lit.list_files(false);
    let text_plain = plain
        .iter()
        .find(|f| f.internal_name == "/data/book/text")
        .expect("text entry");
    assert_eq!(text_plain.original_name, None);
    assert_eq!(text_plain.content_type, None);
}
