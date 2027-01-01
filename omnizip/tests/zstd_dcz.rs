#![cfg(all(feature = "zstd", feature = "zstd-dcz"))]
//! RFC 9842 `dcz` framing tests: frozen reference fixture, encode/decode
//! round-trips, SHA-256 header contract, malformed inputs and interop
//! with the `zstd` CLI's raw-dictionary (`-D`) mode.

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use omnizip::zstd::dcz::{self, DczError, DczHeader, HEADER_LEN, MAGIC_BYTES, MAX_WINDOW_SIZE};
use omnizip::zstd::{compress, ZstdLevel};

const DCZ_REF_BIN: &[u8] = include_bytes!("fixtures/zstd/dcz_ref.bin");
const DCZ_REF_DICT: &[u8] = include_bytes!("fixtures/zstd/dcz_ref.dict");
const DCZ_REF_RAW: &[u8] = include_bytes!("fixtures/zstd/dcz_ref.raw");

fn xorshift_bytes(n: usize, seed: u64) -> Vec<u8> {
    let mut x = seed;
    let mut out = Vec::with_capacity(n);
    while out.len() < n {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        out.push((x >> 24) as u8);
    }
    out
}

fn dcz_corpus() -> (Vec<u8>, Vec<u8>) {
    let dictionary = xorshift_bytes(4_000, 0x9842_5EED_0000_0001);
    let mut plaintext = dictionary.clone();
    // Mutate a few bytes and append so both dictionary matches and
    // literals are exercised.
    for off in (0..plaintext.len()).step_by(900) {
        plaintext[off] ^= 0x3C;
    }
    plaintext.extend_from_slice(&b"dcz payload continuation tail\n".repeat(8));
    (dictionary, plaintext)
}

fn zstd_available() -> bool {
    Command::new("zstd")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("omnizip-zstd-{}-{tag}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn reference_fixture_decodes() {
    let header = DczHeader::parse(DCZ_REF_BIN).expect("header");
    assert_eq!(&DCZ_REF_BIN[..8], &MAGIC_BYTES);
    assert_eq!(
        header.dictionary_hash(),
        &omnizip::crypto::sha256(DCZ_REF_DICT)
    );
    assert!(header.matches_dictionary(DCZ_REF_DICT));
    assert_eq!(
        dcz::decode(DCZ_REF_BIN, DCZ_REF_DICT).expect("decode fixture"),
        DCZ_REF_RAW
    );
    // The 40-byte header is a Zstandard skippable frame header.
    assert_eq!(&DCZ_REF_BIN[..4], &0x184D_2A5Eu32.to_le_bytes());
    assert_eq!(&DCZ_REF_BIN[4..8], &32u32.to_le_bytes());

    // Wrong dictionary is rejected by the SHA-256 check.
    assert!(matches!(
        dcz::decode(DCZ_REF_BIN, b"wrong dictionary"),
        Err(DczError::DictionaryMismatch)
    ));
}

#[test]
fn header_hash_matches_sha256_vectors() {
    let header = DczHeader::for_dictionary(b"abc");
    let bytes = header.to_bytes();
    assert_eq!(bytes.len(), HEADER_LEN);
    assert_eq!(&bytes[..8], &MAGIC_BYTES);
    let hex: String = bytes[8..].iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(
        hex,
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

#[test]
fn round_trips_all_levels_and_beats_full_frame() {
    let (dictionary, plaintext) = dcz_corpus();
    let full = compress(&plaintext, ZstdLevel::Default).expect("full frame");
    for level in [
        ZstdLevel::Fastest,
        ZstdLevel::Fast,
        ZstdLevel::Default,
        ZstdLevel::Better,
        ZstdLevel::Best,
    ] {
        let wire = dcz::encode(&dictionary, &plaintext, level).expect("encode");
        assert_eq!(&wire[..8], &MAGIC_BYTES);
        assert_eq!(
            &wire[..HEADER_LEN],
            &DczHeader::for_dictionary(&dictionary).to_bytes()
        );
        assert_eq!(
            dcz::decode(&wire, &dictionary).expect("decode"),
            plaintext,
            "level {level:?}"
        );
    }
    let wire = dcz::encode(&dictionary, &plaintext, ZstdLevel::Default).expect("encode");
    let payload_len = wire.len() - HEADER_LEN;
    assert!(
        payload_len + HEADER_LEN < full.len(),
        "dcz payload {payload_len} (+40 header) should beat full frame {}",
        full.len()
    );
    // Deterministic output.
    assert_eq!(
        wire,
        dcz::encode(&dictionary, &plaintext, ZstdLevel::Default).expect("encode again")
    );
}

#[test]
fn malformed_framing_is_rejected() {
    let (dictionary, plaintext) = dcz_corpus();
    let wire = dcz::encode(&dictionary, &plaintext, ZstdLevel::Fast).expect("encode");

    assert!(matches!(
        dcz::decode(&wire[..HEADER_LEN - 1], &dictionary),
        Err(DczError::TruncatedHeader)
    ));

    let mut bad_magic = wire.clone();
    bad_magic[0] ^= 0xFF;
    assert!(matches!(
        dcz::decode(&bad_magic, &dictionary),
        Err(DczError::BadMagic)
    ));

    // Header only (no Zstandard payload).
    assert!(matches!(
        dcz::decode(&wire[..HEADER_LEN], &dictionary),
        Err(DczError::Zstd(_))
    ));

    // Corrupted payload magic.
    let mut bad_payload = wire.clone();
    bad_payload[HEADER_LEN] ^= 0xFF;
    assert!(matches!(
        dcz::decode(&bad_payload, &dictionary),
        Err(DczError::Zstd(_))
    ));

    // Non-raw dictionary frame (Dictionary_ID_flag = 1, ID 7):
    // zstd magic + descriptor 0x01 + window 0x00 + dict id 7 +
    // empty last raw block.
    let header = DczHeader::for_dictionary(&dictionary).to_bytes();
    let non_raw = [0x28u8, 0xB5, 0x2F, 0xFD, 0x01, 0x00, 0x07, 0x01, 0x00, 0x00];
    let mut wire_non_raw = header.to_vec();
    wire_non_raw.extend_from_slice(&non_raw);
    assert!(matches!(
        dcz::decode(&wire_non_raw, &dictionary),
        Err(DczError::NonRawDictionary { dictionary_id: 7 })
    ));

    // Window descriptor exponent 18 → window_log 28 = 256 MiB, above
    // the RFC 9842 128 MiB ceiling.
    let oversize_window = [0x28u8, 0xB5, 0x2F, 0xFD, 0x00, 18 << 3, 0x01, 0x00, 0x00];
    let mut wire_big_window = header.to_vec();
    wire_big_window.extend_from_slice(&oversize_window);
    assert!(matches!(
        dcz::decode(&wire_big_window, &dictionary),
        Err(DczError::WindowTooLarge { window_size, .. }) if window_size > MAX_WINDOW_SIZE
    ));
}

#[test]
fn extra_skippable_frames_in_payload_are_accepted() {
    let (dictionary, plaintext) = dcz_corpus();
    let wire = dcz::encode(&dictionary, &plaintext, ZstdLevel::Fast).expect("encode");
    let mut with_skip = wire[..HEADER_LEN].to_vec();
    with_skip.extend_from_slice(&0x184D_2A5Fu32.to_le_bytes());
    with_skip.extend_from_slice(&4u32.to_le_bytes());
    with_skip.extend_from_slice(&[1, 2, 3, 4]);
    with_skip.extend_from_slice(&wire[HEADER_LEN..]);
    assert_eq!(
        dcz::decode(&with_skip, &dictionary).expect("decode with skippable"),
        plaintext
    );
}

#[test]
fn zstd_cli_raw_dictionary_interop() {
    if !zstd_available() {
        eprintln!("skipping: zstd CLI not found");
        return;
    }
    let (dictionary, plaintext) = dcz_corpus();
    let dir = temp_dir("dcz-cli");
    let dict_path = dir.join("dict.bin");
    let raw_path = dir.join("raw.bin");
    let wire_path = dir.join("wire.dcz");
    let out_path = dir.join("decoded.bin");
    let cli_frame_path = dir.join("cli_frame.zst");
    fs::write(&dict_path, &dictionary).expect("write dict");
    fs::write(&raw_path, &plaintext).expect("write raw");

    // Our dcz output decodes with `zstd -d -D` (the 40-byte header is a
    // skippable frame and is skipped).
    let wire = dcz::encode(&dictionary, &plaintext, ZstdLevel::Best).expect("encode");
    fs::write(&wire_path, &wire).expect("write wire");
    let status = Command::new("zstd")
        .args(["-q", "-d", "-f", "-D"])
        .arg(&dict_path)
        .arg(&wire_path)
        .arg("-o")
        .arg(&out_path)
        .status()
        .expect("run zstd -d -D");
    assert!(status.success(), "zstd -d -D failed on our dcz stream");
    assert_eq!(fs::read(&out_path).expect("decoded"), plaintext);

    // The frozen reference fixture decodes with the CLI too.
    let ref_wire_path = dir.join("ref.dcz");
    let ref_out_path = dir.join("ref_out.bin");
    let ref_dict_path = dir.join("ref_dict.bin");
    fs::write(&ref_wire_path, DCZ_REF_BIN).expect("write ref");
    fs::write(&ref_dict_path, DCZ_REF_DICT).expect("write ref dict");
    let status = Command::new("zstd")
        .args(["-q", "-d", "-f", "-D"])
        .arg(&ref_dict_path)
        .arg(&ref_wire_path)
        .arg("-o")
        .arg(&ref_out_path)
        .status()
        .expect("run zstd -d -D on reference fixture");
    assert!(status.success());
    assert_eq!(fs::read(&ref_out_path).expect("ref decoded"), DCZ_REF_RAW);

    // CLI raw-dictionary frame + our header → our decoder.
    let status = Command::new("zstd")
        .args(["-q", "-f", "-D"])
        .arg(&dict_path)
        .arg(&raw_path)
        .arg("-o")
        .arg(&cli_frame_path)
        .status()
        .expect("run zstd -D");
    assert!(status.success());
    let cli_frame = fs::read(&cli_frame_path).expect("read cli frame");
    let mut cli_dcz = DczHeader::for_dictionary(&dictionary).to_bytes().to_vec();
    cli_dcz.extend_from_slice(&cli_frame);
    assert_eq!(
        dcz::decode(&cli_dcz, &dictionary).expect("decode cli dcz"),
        plaintext
    );
    let _ = fs::remove_dir_all(&dir);
}
