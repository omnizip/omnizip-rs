#![cfg(feature = "microsoft")]
//! HLP conformance: WinHelp 3.x/4.x directory + internal-file
//! extraction and QuickHelp header/section parsing.

use omnizip::microsoft::hlp::{detect_format, Hlp, HlpFormat, QuickHelp, WinHelp, WinHelpVersion};
use sha2::{Digest, Sha256};

fn fixture_dir() -> String {
    std::env::var("MICROSOFT_FIXTURES_DIR")
        .unwrap_or_else(|_| "../../omnizip/spec/omnizip/microsoft/fixtures".to_string())
}

fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn decode_hex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).expect("hex byte"))
        .collect()
}

fn read_fixture(relative: &str) -> Option<Vec<u8>> {
    let path = format!("{}/{relative}", fixture_dir());
    match std::fs::read(&path) {
        Ok(data) => Some(data),
        Err(e) => {
            eprintln!("skipping: fixture not readable at {path}: {e}");
            None
        }
    }
}

#[test]
fn winhelp4_se_hlp_matches_reference() {
    let Some(data) = read_fixture("masm32_hlp/SE.HLP") else {
        return;
    };
    assert_eq!(detect_format(&data), Some(HlpFormat::WinHelp4));
    let hlp = WinHelp::parse(data).expect("parse SE.HLP");
    assert_eq!(hlp.version, WinHelpVersion::V4);
    assert_eq!(hlp.magic, 220991);
    assert_eq!(hlp.directory_offset, 273);
    assert_eq!(hlp.free_list_offset, 4294967295);
    assert_eq!(hlp.file_size, 35747);
    assert_eq!(
        hlp.internal_filenames(),
        vec![
            "|CONTEXT",
            "|CTXOMAP",
            "|FONT",
            "|KWBTREE",
            "|KWDATA",
            "|KWMAP",
            "|SYSTEM",
            "|TOPIC",
            "|TTLBTREE",
        ]
    );
    let expected: [(&str, u32, u32, &str); 9] = [
        (
            "|CONTEXT",
            2086,
            33652,
            "5e1a77e2776e8e0a96f7fca4476de5264e4dd554a8b0f3dcee8914701d08058f",
        ),
        (
            "|CTXOMAP",
            2,
            30445,
            "cbe2268747c9c8072c7f9926f2288f270637dc55bb9d14d3368361d5e47d25be",
        ),
        (
            "|FONT",
            311,
            30125,
            "5676e5c504168307b8ee35d2c14d48d982c062f165665fd379f22af21c0ae158",
        ),
        (
            "|KWBTREE",
            1062,
            30486,
            "6e946c29b9ca0f8e8f051693559a04cfc96a16c1b0103a50dd931bec0a459219",
        ),
        (
            "|KWDATA",
            4,
            30456,
            "43c66c260828c9839f26474151db105481ff92f5e01377f75389d4ce3d2dd574",
        ),
        (
            "|KWMAP",
            8,
            30469,
            "457cbe12bf6183103afa179bb24a14959d2601fee2ce2b9cc6910ffcb370f880",
        ),
        (
            "|SYSTEM",
            248,
            16,
            "6c40839d4a54d8dc9d8423138cf466a7283c8e49a0881a2cd0e6cdd69a5cd34f",
        ),
        (
            "|TOPIC",
            28772,
            1344,
            "794126a9cd8d925564c147d4a22259c2485873a961e225a23b98fc738dff11d6",
        ),
        (
            "|TTLBTREE",
            2086,
            31557,
            "31c6d69e656d05860988e630aa31c7f376a10b0bd27b3e87cf0095ee37c1daa5",
        ),
    ];
    for (name, size, offset, hash) in expected {
        let file = hlp.find_file(name).expect("file entry");
        assert_eq!(file.file_size, size, "{name} size");
        assert_eq!(file.file_offset, Some(offset), "{name} offset");
        let extracted = hlp.extract_file(name).expect("extract");
        assert_eq!(extracted.len(), size as usize, "{name} extracted len");
        assert_eq!(sha256_hex(&extracted), hash, "{name} hash");
    }
    assert_eq!(hlp.extract_all().len(), 9);
}

#[test]
fn winhelp4_other_masm_fixtures_parse() {
    for name in ["QEDITOR.HLP", "MASMLIB.HLP"] {
        let Some(data) = read_fixture(&format!("masm32_hlp/{name}")) else {
            return;
        };
        let hlp = WinHelp::parse(data).expect("parse");
        assert_eq!(hlp.version, WinHelpVersion::V4);
        assert_eq!(
            hlp.internal_filenames(),
            vec![
                "|CONTEXT",
                "|CTXOMAP",
                "|FONT",
                "|KWBTREE",
                "|KWDATA",
                "|KWMAP",
                "|PhrImage",
                "|PhrIndex",
                "|SYSTEM",
                "|TOPIC",
                "|TTLBTREE",
            ]
        );
    }
}

#[test]
fn winhelp3_synthetic_directory_extracts_by_block() {
    let mut data = Vec::new();
    data.extend_from_slice(&0x35F3u16.to_le_bytes());
    data.extend_from_slice(&1u16.to_le_bytes());
    data.extend_from_slice(&28u32.to_le_bytes()); // directory offset
    data.extend_from_slice(&0u32.to_le_bytes());
    data.extend_from_slice(&0x1000u32.to_le_bytes());
    data.extend_from_slice(&[0u8; 12]);
    // One entry: |SYSTEM at block 1.
    data.extend_from_slice(&16u32.to_le_bytes());
    data.extend_from_slice(&1u16.to_le_bytes());
    data.extend_from_slice(b"|SYSTEM\0");
    data.extend_from_slice(&0u32.to_le_bytes()); // end marker
    data.resize(4096, 0);
    data.extend_from_slice(b"SYSTEM FILE DATA");
    data.extend_from_slice(&[0u8; 3]);

    assert_eq!(detect_format(&data), Some(HlpFormat::WinHelp3));
    let hlp = WinHelp::parse(data).expect("parse");
    assert_eq!(hlp.version, WinHelpVersion::V3);
    assert_eq!(hlp.internal_files.len(), 1);
    let file = &hlp.internal_files[0];
    assert_eq!(file.filename, "|SYSTEM");
    assert_eq!(file.starting_block, Some(1));
    let extracted = hlp.extract_file("|SYSTEM").expect("extract");
    assert_eq!(extracted, b"SYSTEM FILE DATA");
}

#[test]
fn quickhelp_cv_hlp_matches_reference() {
    let Some(data) = read_fixture("LiunuxOS/CV.HLP") else {
        return;
    };
    assert_eq!(detect_format(&data), Some(HlpFormat::QuickHelp));
    let qh = QuickHelp::parse(data.clone()).expect("parse CV.HLP");
    let Hlp::QuickHelp(from_dispatch) = Hlp::parse(data).expect("dispatch") else {
        panic!("expected QuickHelp");
    };
    assert_eq!(from_dispatch.version, 2);
    assert_eq!(qh.topic_count, 384);
    assert_eq!(qh.context_count, 459);
    assert_eq!(qh.display_width, 78);
    assert_eq!(qh.control_character, 58);
    assert_eq!(qh.database_name, "cv.hlp");
    assert_eq!(qh.topic_index_offset, 70);
    assert_eq!(qh.context_strings_offset, 1610);
    assert_eq!(qh.context_map_offset, 4701);
    assert_eq!(qh.keywords_offset, 5619);
    assert_eq!(qh.huffman_tree_offset, 13540);
    assert_eq!(qh.topic_text_offset, 14564);
    assert_eq!(qh.database_size, 168185);
    assert_eq!(qh.topics.len(), 384);
    assert_eq!((qh.topics[0].offset, qh.topics[0].size), (14564, 21));
    assert_eq!((qh.topics[1].offset, qh.topics[1].size), (14585, 329));
    assert_eq!((qh.topics[2].offset, qh.topics[2].size), (14914, 455));
    assert_eq!(
        qh.contexts[..5],
        ["h.pg1", "h.title", "List categories", "CodeView", "cv"]
    );
    assert_eq!(qh.context_map[..10], [0, 0, 0, 1, 1, 1, 1, 1, 1, 1]);
    assert_eq!(qh.context_map.len(), 459);
    assert_eq!(qh.keywords.len(), 1024);
    assert_eq!(qh.keywords[..5], ["0087", "100", "80386", "8087", "8514"]);
    assert_eq!(
        qh.huffman_tree[..10],
        [612, 290, 112, 74, 44, 42, 24, 22, 20, 32796]
    );
    assert_eq!(qh.huffman_tree.len(), 511);
    assert!(!qh.topic_data(&qh.topics[0]).is_empty());
}

#[test]
fn quickhelp_alang_hlp_matches_reference() {
    let Some(data) = read_fixture("LiunuxOS/ALANG.HLP") else {
        return;
    };
    let qh = QuickHelp::parse(data).expect("parse ALANG.HLP");
    assert_eq!(qh.topic_count, 1228);
    assert_eq!(qh.context_count, 1046);
    assert_eq!(qh.display_width, 80);
    assert_eq!(qh.database_name, "alang.hlp");
    assert_eq!(qh.database_size, 716134);
    assert_eq!((qh.topics[0].offset, qh.topics[0].size), (22377, 337));
    assert_eq!(qh.topics.len(), 1228);
    assert_eq!(
        qh.contexts[..5],
        ["h.pg1", "F2XM1", "FABS", "FADD", "FADDP"]
    );
    assert_eq!(
        qh.context_map[..10],
        [0, 17, 19, 21, 21, 21, 23, 25, 25, 27]
    );
    assert_eq!(qh.keywords.len(), 1024);
    assert_eq!(qh.huffman_tree.len(), 511);
}

#[test]
fn hlp_rejects_unknown_signature() {
    assert!(Hlp::parse(b"not an hlp file at all".to_vec()).is_err());
    assert_eq!(detect_format(b"1234"), None);
}

#[test]
fn quickhelp_topic_decompresses_and_parses_text() {
    // Generated by the Ruby QuickHelp compressor: one topic,
    // "Hello, QuickHelp World!", context "test.txt".
    let hex = "4c4e020000003a000100010050000000746573740000000000000000000000000000460000004e00000057000000000000000000000059000000000000000000000077000000000000001e000000746573742e7478740000001b001a1948656c6c6f2c20517569636b48656c7020576f726c64210d01ff";
    let data = decode_hex(hex);
    let qh = QuickHelp::parse(data).expect("parse quickhelp");
    assert_eq!(qh.topic_count, 1);
    assert_eq!(qh.topics.len(), 1);
    let raw = qh.decompress_topic(0).expect("decompress topic");
    assert_eq!(raw, b"\x19Hello, QuickHelp World!\r\x01\xff");
    let text = qh.extract_topic_text(0).expect("extract topic text");
    assert_eq!(text, "Hello, QuickHelp World!");
}

#[test]
fn zeck_lz77_decompresses_ruby_fixture() {
    // Ruby Omnizip::Microsoft::HLP::WinHelp::ZeckLZ77.compress of
    // "Hello, Zeck LZ77 World! " * 4 (96 bytes output).
    let hex = "0048656c6c6f2c205a0065636b204c5a37370020576f726c642120030f18050f301d";
    let compressed = decode_hex(hex);
    let out = omnizip::microsoft::hlp::zeck_lz77_decompress(&compressed, 96).expect("decompress");
    assert_eq!(out, b"Hello, Zeck LZ77 World! ".repeat(4));
}
