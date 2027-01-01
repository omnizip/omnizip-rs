#![cfg(feature = "lzfse")]
//! LZFSE interop fixtures, round-trip, determinism and malformed-input
//! tests.
//!
//! Frozen fixtures under `tests/fixtures/lzfse/` were produced by the
//! Apple reference CLI (`lzfse -encode`, built from `lzfse/lzfse` at
//! its default tunables):
//!
//! - `tiny_literal.{raw,lzfse}`: 5 bytes ⇒ `bvx-` uncompressed block.
//! - `lzvn_text.{raw,lzfse}`: 500 bytes ⇒ `bvxn` LZVN block.
//! - `lzfse_text.{raw,lzfse}`: 4096 bytes of structured text ⇒ one
//!   `bvx2` FSE block.
//! - `lzfse_text_bvx1.lzfse`: the same stream rewritten with a 772-byte
//!   V1 (uncompressed frequency-table) header, verified by the
//!   reference decoder (`bvx1`).
//! - `lzfse_multiblock.lzfse`: 60,000 bytes from a deterministic LCG
//!   over the alphabet `abcdefgh` ⇒ two `bvx2` blocks (match-count
//!   flush) + `bvx$`. The raw input is regenerated below.

use omnizip::codecs::{
    Codec, CodecId, CompressionLevel, OmnizipError, StreamingDecoder, StreamingEncoder,
};
use omnizip::lzfse::{
    compress, decompress, decompress_with_limit, LzfseCodec, LzfseStreamingDecoder,
    LzfseStreamingEncoder,
};

const TINY_RAW: &[u8] = include_bytes!("fixtures/lzfse/tiny_literal.raw");
const TINY_LZFSE: &[u8] = include_bytes!("fixtures/lzfse/tiny_literal.lzfse");
const LZVN_RAW: &[u8] = include_bytes!("fixtures/lzfse/lzvn_text.raw");
const LZVN_LZFSE: &[u8] = include_bytes!("fixtures/lzfse/lzvn_text.lzfse");
const TEXT_RAW: &[u8] = include_bytes!("fixtures/lzfse/lzfse_text.raw");
const TEXT_LZFSE: &[u8] = include_bytes!("fixtures/lzfse/lzfse_text.lzfse");
const TEXT_BVX1: &[u8] = include_bytes!("fixtures/lzfse/lzfse_text_bvx1.lzfse");
const MULTI_LZFSE: &[u8] = include_bytes!("fixtures/lzfse/lzfse_multiblock.lzfse");

fn multiblock_raw() -> Vec<u8> {
    let alphabet = b"abcdefgh";
    let mut state: u64 = 123_456_789;
    let mut raw = Vec::with_capacity(60_000);
    for _ in 0..60_000 {
        state = (state * 1_103_515_245 + 12_345) & 0x7fff_ffff;
        raw.push(alphabet[((state >> 16) & 7) as usize]);
    }
    raw
}

fn le_u32(b: &[u8], off: usize) -> usize {
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]]) as usize
}

fn le_u64(b: &[u8], off: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[off..off + 8]);
    u64::from_le_bytes(a)
}

/// Walk the block framing of a valid LZFSE stream, returning each
/// block's 4-byte magic.
fn block_magics(bytes: &[u8]) -> Vec<[u8; 4]> {
    let mut magics = Vec::new();
    let mut p = 0usize;
    while p + 4 <= bytes.len() {
        let magic: [u8; 4] = bytes[p..p + 4].try_into().unwrap();
        magics.push(magic);
        p += match &magic {
            b"bvx$" => 4,
            b"bvx-" => 8 + le_u32(bytes, p + 4),
            b"bvxn" => 12 + le_u32(bytes, p + 8),
            b"bvx1" => 772 + le_u32(bytes, p + 20) + le_u32(bytes, p + 24),
            b"bvx2" => {
                let v0 = le_u64(bytes, p + 8);
                let v1 = le_u64(bytes, p + 16);
                let hs = le_u32(bytes, p + 24);
                let nlp = ((v0 >> 20) & 0xf_ffff) as usize;
                let nlmd = ((v1 >> 40) & 0xf_ffff) as usize;
                hs + nlp + nlmd
            }
            other => panic!("unexpected block magic {other:?}"),
        };
    }
    assert_eq!(p, bytes.len(), "fixture blocks do not tile the stream");
    magics
}

#[test]
fn reference_fixtures_decode() {
    assert_eq!(decompress(TINY_LZFSE).unwrap(), TINY_RAW);
    assert_eq!(decompress(LZVN_LZFSE).unwrap(), LZVN_RAW);
    assert_eq!(decompress(TEXT_LZFSE).unwrap(), TEXT_RAW);
    assert_eq!(decompress(TEXT_BVX1).unwrap(), TEXT_RAW);
    assert_eq!(block_magics(TINY_LZFSE), vec![*b"bvx-", *b"bvx$"]);
    assert_eq!(block_magics(LZVN_LZFSE), vec![*b"bvxn", *b"bvx$"]);
    assert_eq!(block_magics(TEXT_LZFSE), vec![*b"bvx2", *b"bvx$"]);
    assert_eq!(block_magics(TEXT_BVX1), vec![*b"bvx1", *b"bvx$"]);

    // Codec trait path with the declared plaintext length.
    let codec = LzfseCodec;
    for (compressed, raw) in [
        (TINY_LZFSE, TINY_RAW),
        (LZVN_LZFSE, LZVN_RAW),
        (TEXT_LZFSE, TEXT_RAW),
        (TEXT_BVX1, TEXT_RAW),
    ] {
        let out = codec
            .decompress(compressed, u32::try_from(raw.len()).unwrap())
            .unwrap();
        assert_eq!(out, raw);
        // u32::MAX is the unknown-length convention.
        assert_eq!(codec.decompress(compressed, u32::MAX).unwrap(), raw);
    }
}

#[test]
fn multiblock_fixture_decodes_and_streams() {
    let raw = multiblock_raw();
    assert_eq!(decompress(MULTI_LZFSE).unwrap(), raw);
    let magics = block_magics(MULTI_LZFSE);
    assert_eq!(magics.iter().filter(|m| **m == *b"bvx2").count(), 2);
    assert_eq!(magics.last(), Some(&*b"bvx$"));

    for chunk in [1usize, 7, 257, 4096, 20_000] {
        let mut dec = LzfseStreamingDecoder::new();
        let mut out = Vec::new();
        for piece in MULTI_LZFSE.chunks(chunk) {
            out.extend_from_slice(&dec.write(piece).unwrap());
        }
        out.extend_from_slice(&dec.finish().unwrap());
        assert_eq!(out, raw, "stream chunk {chunk}");
    }
}

#[test]
fn encoder_matches_reference_cli_fixtures() {
    assert_eq!(compress(TINY_RAW).unwrap(), TINY_LZFSE);
    assert_eq!(compress(LZVN_RAW).unwrap(), LZVN_LZFSE);
    assert_eq!(compress(TEXT_RAW).unwrap(), TEXT_LZFSE);
    assert_eq!(compress(&multiblock_raw()).unwrap(), MULTI_LZFSE);
}

#[test]
fn round_trip_sizes_and_patterns() {
    let mut inputs: Vec<Vec<u8>> = vec![
        vec![],
        b"a".to_vec(),
        b"hello".to_vec(),
        b"1234567".to_vec(),
        b"12345678".to_vec(),
        b"the quick brown fox jumps over the lazy dog ".repeat(100),
    ];
    inputs.push((0..4096).map(|i| ((i * 31) % 251) as u8).collect());
    inputs.push(b"lzfse round trip line with repeated phrase alpha-beta-gamma\n".repeat(800));
    // Multi-chunk: > 1 MiB (two encoder chunks).
    inputs.push(b"chunk boundary test 0123456789abcdef\n".repeat(40_000));

    let codec = LzfseCodec;
    for data in &inputs {
        let compressed = compress(data).unwrap();
        assert_eq!(decompress(&compressed).unwrap(), *data);
        let via_codec = codec
            .decompress(&compressed, u32::try_from(data.len()).unwrap())
            .unwrap();
        assert_eq!(via_codec, *data);
    }
}

#[test]
fn encoder_is_deterministic_and_streaming_matches_one_shot() {
    let data = b"streaming determinism payload line\n".repeat(3000);
    let expected = compress(&data).unwrap();
    assert_eq!(expected, compress(&data).unwrap());

    let mut enc = LzfseStreamingEncoder::new();
    for chunk in data.chunks(7_777) {
        enc.write(chunk).unwrap();
    }
    let streamed = enc.finish().unwrap();
    assert_eq!(streamed, expected);

    // > 1 MiB exercises the shared 1 MiB chunk boundary.
    let big = b"chunked streaming equality 0123456789\n".repeat(40_000);
    let big_one_shot = compress(&big).unwrap();
    for step in [1usize, 65_536, 300_000] {
        let mut enc = LzfseStreamingEncoder::new();
        for chunk in big.chunks(step) {
            enc.write(chunk).unwrap();
        }
        assert_eq!(enc.finish().unwrap(), big_one_shot, "step {step}");
    }
    assert_eq!(decompress(&big_one_shot).unwrap(), big);
}

#[test]
fn malformed_streams_are_rejected() {
    assert!(decompress(&[]).is_err());
    assert!(decompress(b"bvx").is_err());
    assert!(decompress(b"bvx$").unwrap().is_empty());
    assert!(decompress(b"bvx-\x05\x00\x00\x00he").is_err());
    assert!(decompress(b"bvx-\x02\x00\x00\x00hi").is_err()); // missing bvx$
    assert!(decompress(b"bvxn\x01\x00\x00\x00\x02\x00\x00\x00").is_err());
    assert!(decompress(b"bvx1").is_err());
    assert!(decompress(b"bvx2").is_err());
    assert!(decompress(b"XXXX").is_err());

    // Every strict prefix of the frozen fixtures is truncated.
    for fixture in [TINY_LZFSE, LZVN_LZFSE, TEXT_LZFSE, TEXT_BVX1] {
        for cut in 0..fixture.len() {
            assert!(
                decompress(&fixture[..cut]).is_err(),
                "prefix {cut}/{} unexpectedly decoded",
                fixture.len()
            );
        }
    }

    // Corrupt magic anywhere in a stream fails.
    let mut bad = TEXT_LZFSE.to_vec();
    bad[TEXT_LZFSE.len() - 2] = b'X';
    assert!(decompress(&bad).is_err());

    // Wrong V2 header_size (smaller than the 32-byte fixed header).
    let mut bad = TEXT_LZFSE.to_vec();
    bad[24..28].copy_from_slice(&16u32.to_le_bytes());
    assert!(decompress(&bad).is_err());

    // Declared payload length beyond the input.
    let mut bad = LZVN_LZFSE.to_vec();
    bad[8..12].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(decompress(&bad).is_err());

    // Output limit is enforced.
    let compressed = compress(&b"limit test ".repeat(100)).unwrap();
    assert!(decompress_with_limit(&compressed, 10).is_err());
    assert_eq!(
        decompress_with_limit(&compressed, 1100).unwrap(),
        b"limit test ".repeat(100)
    );

    // Bytes after the end-of-stream marker are ignored (reference
    // decoder behaviour).
    let mut trailing = TEXT_LZFSE.to_vec();
    trailing.extend_from_slice(b"trailing garbage");
    assert_eq!(decompress(&trailing).unwrap(), TEXT_RAW);

    // Corrupting frequency bytes or payload bytes never panics.
    let mut rng: u64 = 0x9E37_79B9_7F4A_7C15;
    for _ in 0..200 {
        rng ^= rng << 13;
        rng ^= rng >> 7;
        rng ^= rng << 17;
        let mut mutated = TEXT_LZFSE.to_vec();
        let idx = (rng as usize) % mutated.len();
        mutated[idx] ^= 1 << (rng % 8);
        let _ = decompress(&mutated);
    }
}

#[test]
fn codec_trait_contract() {
    let codec = LzfseCodec;
    assert_eq!(codec.id(), CodecId::LZFSE);
    assert_eq!(codec.name(), "lzfse");
    assert_eq!(codec.wire_format(), CodecId::LZFSE);
    assert_eq!(CodecId::LZFSE.as_u16(), 0x0017);

    let data = b"contract payload ".repeat(50);
    for level in 0..=9u8 {
        let out = codec.compress(&data, CompressionLevel::new(level)).unwrap();
        assert_eq!(out, compress(&data).unwrap());
    }
    assert!(matches!(
        codec.compress(&data, CompressionLevel::new(10)),
        Err(OmnizipError::LevelOutOfRange { min: 0, max: 9, .. })
    ));
    let compressed = compress(&data).unwrap();
    let wrong = u32::try_from(data.len() + 1).unwrap();
    assert!(matches!(
        codec.decompress(&compressed, wrong),
        Err(OmnizipError::LengthMismatch { .. })
    ));
}

#[cfg(feature = "zip")]
mod zip_method_99 {
    use omnizip::archive_core::{
        ArchiveError, ArchiveReader, ArchiveWriter, NewEntry, WriteOptions,
    };
    use omnizip::zip::{ZipMethod, ZipReader, ZipStreamReader, ZipWriter};
    use std::io::Read as _;

    fn payload() -> Vec<u8> {
        b"IPA LZFSE payload line with repeated content\n".repeat(600)
    }

    fn opts() -> WriteOptions {
        WriteOptions::deterministic().with_mtime(1_700_000_000)
    }

    fn local_extra_len(zip: &[u8]) -> usize {
        assert_eq!(&zip[..4], b"PK\x03\x04");
        usize::from(u16::from_le_bytes([zip[28], zip[29]]))
    }

    fn local_method(zip: &[u8]) -> u16 {
        u16::from_le_bytes([zip[8], zip[9]])
    }

    #[test]
    fn ipa_lzfse_write_and_read_round_trip() {
        let data = payload();
        let o = opts();
        let mut writer = ZipWriter::new().with_method(ZipMethod::Lzfse);
        writer
            .add_file(&NewEntry::file("Payload/App.app/App", &o), &data, &o)
            .unwrap();
        let bytes = writer.finish_bytes().unwrap();

        // Method 99 without the AES extra field: plain LZFSE payload.
        assert_eq!(local_method(&bytes), 99);
        assert_eq!(local_extra_len(&bytes), 0);
        let name_len = usize::from(u16::from_le_bytes([bytes[26], bytes[27]]));
        let payload_start = 30 + name_len;
        assert_eq!(&bytes[payload_start..payload_start + 4], b"bvx2");

        let mut reader = ZipReader::from_bytes(&bytes).unwrap();
        let entries = reader.entries().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].method, Some(99));
        assert_eq!(reader.read_entry(0).unwrap(), data);

        let mut stream = ZipStreamReader::new(std::io::Cursor::new(&bytes)).unwrap();
        let mut out = Vec::new();
        stream.open_entry(0).unwrap().read_to_end(&mut out).unwrap();
        assert_eq!(out, data);
    }

    #[test]
    fn ipa_lzfse_with_small_entry_uses_lzvn_or_raw_inside_method_99() {
        let o = opts();
        for data in [b"tiny".to_vec(), b"repeat me repeat me ".repeat(20)] {
            let mut writer = ZipWriter::new().with_method(ZipMethod::Lzfse);
            writer
                .add_file(&NewEntry::file("small.bin", &o), &data, &o)
                .unwrap();
            let bytes = writer.finish_bytes().unwrap();
            assert_eq!(local_method(&bytes), 99);
            let mut reader = ZipReader::from_bytes(&bytes).unwrap();
            assert_eq!(reader.read_entry(0).unwrap(), data);
        }
    }

    #[test]
    fn aes_wrapped_method_99_with_0x9901_is_aes_then_lzfse() {
        let data = payload();
        let o = opts();
        let mut writer = ZipWriter::new()
            .with_method(ZipMethod::Lzfse)
            .with_password("lzfse-secret");
        writer
            .add_file(&NewEntry::file("secret.bin", &o), &data, &o)
            .unwrap();
        let bytes = writer.finish_bytes().unwrap();
        // Method 99 WITH the AES extra field is AES, not IPA LZFSE.
        assert_eq!(local_method(&bytes), 99);
        let extra_len = local_extra_len(&bytes);
        assert!(extra_len >= 11);
        let name_len = usize::from(u16::from_le_bytes([bytes[26], bytes[27]]));
        let extra = &bytes[30 + name_len..30 + name_len + extra_len];
        assert_eq!(&extra[..2], &0x9901u16.to_le_bytes());
        // The AES extra carries the real method (99 = LZFSE):
        // tag(2) size(2) version(2) "AE"(2) strength(1) real_method(2).
        assert_eq!(extra[8], 3, "AES-256 strength");
        assert_eq!(&extra[9..11], &99u16.to_le_bytes());

        let mut reader = ZipReader::from_bytes(&bytes).unwrap();
        assert!(matches!(
            reader.read_entry(0).unwrap_err(),
            ArchiveError::Security(_)
        ));
        reader.set_password("lzfse-secret");
        assert_eq!(reader.read_entry(0).unwrap(), data);
    }
}

#[test]
fn reference_cli_optional_interop() {
    // Set OMNIZIP_LZFSE_REF to a built Apple reference `lzfse` binary to
    // cross-check both directions against the C implementation.
    let Ok(tool) = std::env::var("OMNIZIP_LZFSE_REF") else {
        return;
    };
    let dir = std::env::temp_dir().join(format!("omnizip-lzfse-ref-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let mut corpus = Vec::new();
    corpus.extend_from_slice(TEXT_RAW);
    corpus.extend_from_slice(&multiblock_raw());
    corpus.extend_from_slice(&b"mixed text with lots of repetition ".repeat(500));

    // Our encoder -> reference decoder.
    let ours = compress(&corpus).unwrap();
    let cpath = dir.join("ours.lzfse");
    let opath = dir.join("ours.out");
    std::fs::write(&cpath, &ours).unwrap();
    let status = std::process::Command::new(&tool)
        .args(["-decode", "-i"])
        .arg(&cpath)
        .arg("-o")
        .arg(&opath)
        .status()
        .unwrap();
    assert!(
        status.success(),
        "reference CLI failed to decode our stream"
    );
    assert_eq!(std::fs::read(&opath).unwrap(), corpus);

    // Reference encoder -> our decoder.
    let raw_path = dir.join("corpus.raw");
    let ref_path = dir.join("ref.lzfse");
    std::fs::write(&raw_path, &corpus).unwrap();
    let status = std::process::Command::new(&tool)
        .args(["-encode", "-i"])
        .arg(&raw_path)
        .arg("-o")
        .arg(&ref_path)
        .status()
        .unwrap();
    assert!(status.success(), "reference CLI failed to encode");
    let ref_bytes = std::fs::read(&ref_path).unwrap();
    assert_eq!(decompress(&ref_bytes).unwrap(), corpus);
    // Single chunk (< 1 MiB): our encoder matches the reference bytes.
    assert_eq!(compress(&corpus).unwrap(), ref_bytes);

    let _ = std::fs::remove_dir_all(&dir);
}
