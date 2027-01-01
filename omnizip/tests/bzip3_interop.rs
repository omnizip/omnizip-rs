#![cfg(feature = "bzip3")]
//! bzip3 interop, round-trip, determinism, malformed-input and resource
//! bound tests.
//!
//! Frozen fixtures under `tests/fixtures/bzip3/` were generated with the
//! reference bzip3 1.5.5 tool:
//! * `*.bz3` (except `multi_frame.bz3`) via the CLI `bzip3 -c FILE`
//!   (default 16 MiB block size);
//! * `multi_frame.bz3` via the reference C API `bz3_compress` with
//!   block size 66560 bytes (four blocks);
//! * `*.raw` are the exact plaintext inputs.
//!
//! The models covered are: small block (`small`), regular model 0x00
//! (`b64`, `binary`), 0x02 LZP (`text`, `lzp`), 0x04 RLE (`zeros`), and
//! 0x06 RLE+LZP (`runs`).

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use omnizip::bzip3::{
    compress, compress_frame, compress_with_block_size, decompress, decompress_auto,
    decompress_file, decompress_file_with_limit, decompress_frame, Bzip3Codec,
    Bzip3StreamingDecoder, Bzip3StreamingEncoder, MAX_BLOCK_SIZE, MIN_BLOCK_SIZE,
};
use omnizip::codecs::{Codec, CompressionLevel, StreamingDecoder, StreamingEncoder};

const SMALL_RAW: &[u8] = include_bytes!("fixtures/bzip3/small.raw");
const SMALL_BZ3: &[u8] = include_bytes!("fixtures/bzip3/small.bz3");
const B64_RAW: &[u8] = include_bytes!("fixtures/bzip3/b64.raw");
const B64_BZ3: &[u8] = include_bytes!("fixtures/bzip3/b64.bz3");
const TEXT_RAW: &[u8] = include_bytes!("fixtures/bzip3/text.raw");
const TEXT_BZ3: &[u8] = include_bytes!("fixtures/bzip3/text.bz3");
const ZEROS_RAW: &[u8] = include_bytes!("fixtures/bzip3/zeros.raw");
const ZEROS_BZ3: &[u8] = include_bytes!("fixtures/bzip3/zeros.bz3");
const RUNS_RAW: &[u8] = include_bytes!("fixtures/bzip3/runs.raw");
const RUNS_BZ3: &[u8] = include_bytes!("fixtures/bzip3/runs.bz3");
const LZP_RAW: &[u8] = include_bytes!("fixtures/bzip3/lzp.raw");
const LZP_BZ3: &[u8] = include_bytes!("fixtures/bzip3/lzp.bz3");
const BINARY_RAW: &[u8] = include_bytes!("fixtures/bzip3/binary.raw");
const BINARY_BZ3: &[u8] = include_bytes!("fixtures/bzip3/binary.bz3");
const MULTI_RAW: &[u8] = include_bytes!("fixtures/bzip3/multi.raw");
const MULTI_FRAME_BZ3: &[u8] = include_bytes!("fixtures/bzip3/multi_frame.bz3");

const FILE_FIXTURES: &[(&str, &[u8], &[u8])] = &[
    ("small", SMALL_RAW, SMALL_BZ3),
    ("b64", B64_RAW, B64_BZ3),
    ("text", TEXT_RAW, TEXT_BZ3),
    ("zeros", ZEROS_RAW, ZEROS_BZ3),
    ("runs", RUNS_RAW, RUNS_BZ3),
    ("lzp", LZP_RAW, LZP_BZ3),
    ("binary", BINARY_RAW, BINARY_BZ3),
];

fn assert_bytes_eq(actual: &[u8], expected: &[u8], context: &str) {
    if actual == expected {
        return;
    }
    let first = actual
        .iter()
        .zip(expected.iter())
        .position(|(a, b)| a != b)
        .unwrap_or_else(|| actual.len().min(expected.len()));
    panic!(
        "{context}: byte mismatch at offset {first} (actual len {}, expected len {})",
        actual.len(),
        expected.len()
    );
}

fn bzip3_cli() -> Option<PathBuf> {
    if let Ok(path) = std::env::var("OMNIZIP_BZIP3_CLI") {
        let p = PathBuf::from(path);
        if p.exists() {
            return Some(p);
        }
    }
    let status = Command::new("bzip3")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if status.is_ok_and(|s| s.success()) {
        Some(PathBuf::from("bzip3"))
    } else {
        None
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("omnizip-bzip3-{}-{tag}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn run_cli(cli: &PathBuf, args: &[&str], input: Option<&[u8]>) -> (bool, Vec<u8>, Vec<u8>) {
    let mut cmd = Command::new(cli);
    cmd.args(args).stdout(Stdio::piped()).stderr(Stdio::piped());
    if input.is_some() {
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    let mut child = cmd.spawn().expect("spawn bzip3 CLI");
    if let Some(data) = input {
        use std::io::Write;
        child
            .stdin
            .as_mut()
            .expect("stdin")
            .write_all(data)
            .expect("write stdin");
    }
    let out = child.wait_with_output().expect("wait bzip3 CLI");
    (out.status.success(), out.stdout, out.stderr)
}

fn xorshift(n: usize, seed: u64) -> Vec<u8> {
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

#[test]
fn decodes_frozen_reference_file_fixtures() {
    for (name, raw, bz3) in FILE_FIXTURES {
        let out = decompress_file(bz3).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_bytes_eq(&out, raw, &format!("file fixture {name}"));
        let auto = decompress_auto(bz3).unwrap_or_else(|e| panic!("{name} auto: {e}"));
        assert_bytes_eq(&auto, raw, &format!("auto fixture {name}"));
        let codec = Bzip3Codec::new();
        let via_codec = codec
            .decompress(bz3, u32::try_from(raw.len()).unwrap())
            .unwrap_or_else(|e| panic!("{name} codec: {e}"));
        assert_bytes_eq(&via_codec, raw, &format!("codec fixture {name}"));
    }
}

#[test]
fn decodes_frozen_reference_frame_fixture() {
    let out = decompress_frame(MULTI_FRAME_BZ3).expect("frame fixture decodes");
    assert_bytes_eq(&out, MULTI_RAW, "multi_frame");
    let auto = decompress_auto(MULTI_FRAME_BZ3).expect("auto detects frame");
    assert_bytes_eq(&auto, MULTI_RAW, "multi_frame auto");
    let codec = Bzip3Codec::new();
    let via_codec = codec
        .decompress(MULTI_FRAME_BZ3, u32::try_from(MULTI_RAW.len()).unwrap())
        .expect("codec auto accepts frame");
    assert_bytes_eq(&via_codec, MULTI_RAW, "multi_frame codec");
}

#[test]
fn our_encoder_matches_reference_bytes_exactly() {
    // Byte-for-byte parity with the reference 1.5.5 encoder for the
    // same block size proves the pipeline order, BWT layout, LZP/RLE
    // decisions and CM arithmetic coder all agree with the reference.
    for (name, raw, bz3) in FILE_FIXTURES {
        let ours = compress_with_block_size(raw, 16 * 1024 * 1024).expect("compress");
        assert_bytes_eq(&ours, bz3, &format!("reference parity {name}"));
    }
    let ours_frame = compress_frame(MULTI_RAW, 66_560).expect("frame compress");
    assert_bytes_eq(&ours_frame, MULTI_FRAME_BZ3, "reference parity multi_frame");
}

#[test]
fn round_trip_and_determinism_across_levels_and_block_sizes() {
    let mut corpora: Vec<Vec<u8>> = vec![
        Vec::new(),
        b"x".to_vec(),
        b"y".repeat(63),
        b"y".repeat(64),
        b"y".repeat(65),
        TEXT_RAW.to_vec(),
        ZEROS_RAW.to_vec(),
        RUNS_RAW.to_vec(),
        LZP_RAW.to_vec(),
        xorshift(10_000, 0xB13_0001),
    ];
    // Exercise a block boundary with an explicit small block size.
    let split: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
    corpora.push(split);

    for (idx, data) in corpora.iter().enumerate() {
        let codec = Bzip3Codec::new();
        for level in 1..=9u8 {
            let compressed = codec
                .compress(data, CompressionLevel::new(level))
                .unwrap_or_else(|e| panic!("corpus {idx} level {level}: {e}"));
            let again = codec
                .compress(data, CompressionLevel::new(level))
                .expect("deterministic");
            assert_bytes_eq(&compressed, &again, "determinism");
            let plain = decompress_file_with_limit(&compressed, data.len().max(1))
                .unwrap_or_else(|e| panic!("corpus {idx} level {level} decode: {e}"));
            assert_bytes_eq(&plain, data, &format!("corpus {idx} level {level}"));
        }
        for &block_size in &[MIN_BLOCK_SIZE, 100_000, 262_144] {
            let compressed = compress_with_block_size(data, block_size)
                .unwrap_or_else(|e| panic!("corpus {idx} bs {block_size}: {e}"));
            assert_eq!(&compressed[..5], b"BZ3v1");
            let plain = decompress_file(&compressed).expect("decode explicit block size");
            assert_bytes_eq(&plain, data, &format!("corpus {idx} bs {block_size}"));
        }
    }
}

#[test]
fn frame_api_round_trips_and_clamps_like_reference() {
    for data in [&b""[..], b"abc", TEXT_RAW, MULTI_RAW] {
        // Reference clamps block size larger than input to bz3_bound(input).
        let frame = compress_frame(data, 1_000_000_000).expect("frame compress");
        assert_eq!(&frame[..5], b"BZ3v1");
        if !data.is_empty() {
            // Reference clamp: bound(input), then raised to the 65 KiB
            // minimum.
            let bound = data.len() + data.len() / 50 + 32;
            let expected_bs = bound.max(MIN_BLOCK_SIZE);
            let bs = u32::from_le_bytes(frame[5..9].try_into().unwrap()) as usize;
            assert_eq!(bs, expected_bs);
        }
        let plain = decompress_frame(&frame).expect("frame decode");
        assert_bytes_eq(&plain, data, "frame roundtrip");
    }
}

#[test]
fn streaming_encoder_and_decoder_round_trip() {
    let data = TEXT_RAW;
    let codec = Bzip3Codec::new();
    let one_shot = codec.compress(data, CompressionLevel::default()).unwrap();

    for chunk_size in [1usize, 7, 513, 65_536] {
        let mut enc = Bzip3StreamingEncoder::new(CompressionLevel::default()).unwrap();
        for part in data.chunks(chunk_size) {
            enc.write(part).unwrap();
        }
        let streamed = enc.finish().unwrap();
        assert_bytes_eq(&streamed, &one_shot, "streaming encoder parity");

        let mut dec = Bzip3StreamingDecoder::new();
        let mut got = Vec::new();
        for part in one_shot.chunks(chunk_size) {
            got.extend_from_slice(&dec.write(part).unwrap());
        }
        got.extend_from_slice(&dec.finish().unwrap());
        assert_bytes_eq(&got, data, "streaming decoder");
    }
}

#[test]
fn malformed_inputs_error_without_panics() {
    // Bad magic.
    let mut bad = TEXT_BZ3.to_vec();
    bad[0] = b'X';
    assert!(decompress_file(&bad).is_err());

    // Invalid declared block sizes (below min, above max, zero).
    for bs in [0u32, 65_535, 535_822_337, u32::MAX] {
        let mut bad = SMALL_BZ3.to_vec();
        bad[5..9].copy_from_slice(&bs.to_le_bytes());
        assert!(decompress_file(&bad).is_err(), "block size {bs}");
    }

    // Truncations around every header boundary and sampled prefixes
    // (prefix 9 is a valid header-only stream that decodes to empty).
    let mut cuts: Vec<usize> = (0..TEXT_BZ3.len().min(40)).collect();
    cuts.extend((40..TEXT_BZ3.len()).step_by(29));
    cuts.push(TEXT_BZ3.len() - 1);
    cuts.sort_unstable();
    cuts.dedup();
    for cut in cuts {
        let res = decompress_file(&TEXT_BZ3[..cut]);
        if cut == 9 {
            assert_eq!(res.unwrap(), Vec::<u8>::new());
        } else {
            assert!(res.is_err(), "truncated prefix {cut} should error");
        }
    }

    // Flip every byte of the smallest compressed fixture; every result
    // must be an error (CRC or structure), never a panic. Flipping a
    // byte of the declared block size can land on another legal larger
    // block size, so that field only checks it does not panic.
    for i in 0..SMALL_BZ3.len() {
        let mut bad = SMALL_BZ3.to_vec();
        bad[i] ^= 0x40;
        let res = decompress_file(&bad);
        if (5..9).contains(&i) {
            if let Ok(out) = res {
                assert_bytes_eq(&out, SMALL_RAW, "modified block size");
            }
        } else {
            assert!(res.is_err(), "flip byte {i}");
        }
    }

    // Flip payload bytes in a regular block; CRC must catch every
    // functional change. Flipping reserved model bits is ignored by
    // the reference decoder, so an Ok result must still equal the
    // original plaintext.
    let mut flip_positions: Vec<usize> = (17..TEXT_BZ3.len().min(40)).collect();
    flip_positions.extend((40..TEXT_BZ3.len()).step_by(37));
    for i in flip_positions {
        let mut bad = TEXT_BZ3.to_vec();
        bad[i] ^= 0x01;
        if let Ok(out) = decompress_file(&bad) {
            assert_bytes_eq(&out, TEXT_RAW, &format!("text flip byte {i}"));
        }
    }

    // Attacker-inflated filter size field: reject before allocating.
    let mut bad = TEXT_BZ3.to_vec();
    // file header 9 + chunk header 8 + crc/bwt/model 9 = offset 26.
    bad[26..30].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(decompress_file(&bad).is_err());

    // Trailing garbage after a valid file.
    let mut bad = SMALL_BZ3.to_vec();
    bad.extend_from_slice(&[0u8; 8]);
    assert!(decompress_file(&bad).is_err());

    // Frame trailing bytes are rejected.
    let mut bad_frame = MULTI_FRAME_BZ3.to_vec();
    bad_frame.push(0);
    assert!(decompress_frame(&bad_frame).is_err());

    // Random bytes never panic.
    for seed in 0..64u64 {
        let input = xorshift(1 + (seed as usize * 37) % 2048, 0xBAD0 + seed);
        let _ = decompress_file(&input);
        let _ = decompress_frame(&input);
        let _ = decompress(&input);
        let codec = Bzip3Codec::new();
        let _ = codec.decompress(&input, u32::MAX);
    }
}

#[test]
fn declared_block_size_does_not_force_large_allocations() {
    // A 511 MiB declared block size with tiny chunks must decode without
    // allocating proportional to the declaration. All three fixture
    // shapes (small, LZP, RLE) are tested.
    for (name, raw, bz3) in [
        ("small", SMALL_RAW, SMALL_BZ3),
        ("text", TEXT_RAW, TEXT_BZ3),
        ("zeros", ZEROS_RAW, ZEROS_BZ3),
    ] {
        let mut rewritten = bz3.to_vec();
        rewritten[5..9].copy_from_slice(&(MAX_BLOCK_SIZE as u32).to_le_bytes());
        let out = decompress_file(&rewritten).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_bytes_eq(&out, raw, name);
        // An invalid 511 MiB claim with modified orig_size beyond the
        // actual final output is rejected.
        let mut bad = rewritten.clone();
        // Chunk orig_size sits at offset 13..17 in the file format.
        bad[13..17].copy_from_slice(&u32::try_from(raw.len() + 1).unwrap().to_le_bytes());
        assert!(decompress_file(&bad).is_err());
    }
}

#[test]
fn output_limit_bounds_decompression() {
    assert!(decompress_file_with_limit(TEXT_BZ3, TEXT_RAW.len()).is_ok());
    let err = decompress_file_with_limit(TEXT_BZ3, TEXT_RAW.len() - 1).unwrap_err();
    assert!(matches!(
        err,
        omnizip::codecs::OmnizipError::LengthMismatch { .. }
    ));

    // A limit on the frame path too.
    let err = omnizip::bzip3::decompress_frame_with_limit(MULTI_FRAME_BZ3, MULTI_RAW.len() - 1)
        .unwrap_err();
    assert!(matches!(
        err,
        omnizip::codecs::OmnizipError::LengthMismatch { .. }
    ));

    // Codec trait mismatch on either side reports LengthMismatch.
    let codec = Bzip3Codec::new();
    for expected in [TEXT_RAW.len() - 1, TEXT_RAW.len() + 1] {
        let err = codec
            .decompress(TEXT_BZ3, u32::try_from(expected).unwrap())
            .unwrap_err();
        assert!(
            matches!(err, omnizip::codecs::OmnizipError::LengthMismatch { .. }),
            "expected {expected}: {err}"
        );
    }
}

#[test]
fn reference_cli_interop_when_available() {
    let Some(cli) = bzip3_cli() else {
        eprintln!("bzip3 CLI not found; skipping live CLI interop test");
        return;
    };
    let dir = temp_dir("cli");
    for (name, raw, _) in FILE_FIXTURES {
        let raw_path = dir.join(format!("{name}.raw"));
        let our_path = dir.join(format!("{name}.our.bz3"));
        fs::write(&raw_path, raw).unwrap();

        // 1. Reference CLI encodes; our decoder decodes.
        let (ok, cli_bytes, err) = run_cli(&cli, &["-c", raw_path.to_str().unwrap()], None);
        assert!(
            ok,
            "CLI encode {name} failed: {}",
            String::from_utf8_lossy(&err)
        );
        let decoded = decompress_file(&cli_bytes).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert_bytes_eq(&decoded, raw, &format!("CLI -> ours {name}"));

        // 2. We encode; reference CLI decodes our file.
        let ours = compress(raw).expect("our compress");
        fs::write(&our_path, &ours).unwrap();
        let (ok, cli_out, err) = run_cli(&cli, &["-d", "-c", our_path.to_str().unwrap()], None);
        assert!(
            ok,
            "CLI decode {name} failed: {}",
            String::from_utf8_lossy(&err)
        );
        assert_bytes_eq(&cli_out, raw, &format!("ours -> CLI {name}"));

        // 3. Byte-identical output to the default-block CLI encode.
        assert_bytes_eq(&ours, &cli_bytes, &format!("CLI parity {name}"));
    }

    // Empty input: header-only file, byte-identical to the CLI.
    let empty_path = dir.join("empty.raw");
    fs::write(&empty_path, b"").unwrap();
    let (ok, cli_empty, err) = run_cli(&cli, &["-c", empty_path.to_str().unwrap()], None);
    assert!(
        ok,
        "CLI encode empty failed: {}",
        String::from_utf8_lossy(&err)
    );
    assert_bytes_eq(&compress(b"").unwrap(), &cli_empty, "CLI parity empty");
    assert_eq!(decompress_file(&cli_empty).unwrap(), Vec::<u8>::new());

    // Deterministic stress corpora compared byte-for-byte against the
    // reference encoder at `-b 1` (1 MiB block size): literal 0xF2
    // escapes, long matches with base-254 continuation bytes, run-length
    // extremes, tiny alphabets and incompressible data.
    let mut stress: Vec<(&str, Vec<u8>)> = Vec::new();
    {
        let mut v = Vec::new();
        for i in 0..4000u32 {
            v.extend_from_slice(b"abc\xf2def\xf2ghi");
            if i % 7 == 0 {
                v.extend_from_slice(b"\xf2\xf2\xf2");
            }
            if i % 11 == 0 {
                v.extend_from_slice(&[b'z'; 300]);
            }
        }
        stress.push(("f2_escapes", v));
    }
    {
        let pat = b"bzip3-long-match-pattern-0123456789-ABCDEFGHIJKLMNOPQRSTUVWXYZ-\xf2-";
        stress.push(("long_matches", pat.repeat(2500)));
    }
    {
        let mut v = Vec::new();
        let mut x = 0x51A7_E123_4567_89ABu64;
        const CHARS: [u8; 6] = [b'a', b'b', b'\xf2', 0, 255, b'q'];
        while v.len() < 90_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            let c = CHARS[((x >> 16) as usize) % CHARS.len()];
            let run = 1 + ((x >> 24) as usize) % 300;
            v.extend(std::iter::repeat(c).take(run));
        }
        v.truncate(90_000);
        stress.push(("runs_mixed", v));
    }
    {
        let mut v = Vec::with_capacity(100_000);
        let mut x = 0x0DDB_A11u64;
        while v.len() < 100_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            v.push((x % 4) as u8);
        }
        stress.push(("small_alphabet", v));
    }
    stress.push(("incompressible", xorshift(80_000, 0xBADC0DE5)));
    for (name, data) in &stress {
        let raw_path = dir.join(format!("stress_{name}.raw"));
        let our_path = dir.join(format!("stress_{name}.our.bz3"));
        fs::write(&raw_path, data).unwrap();
        let (ok, cli_bytes, err) =
            run_cli(&cli, &["-c", "-b", "1", raw_path.to_str().unwrap()], None);
        assert!(
            ok,
            "CLI encode {name} failed: {}",
            String::from_utf8_lossy(&err)
        );
        let ours = compress_with_block_size(data, 1024 * 1024).unwrap();
        assert_bytes_eq(&ours, &cli_bytes, &format!("CLI stress parity {name}"));
        fs::write(&our_path, &ours).unwrap();
        let (ok, cli_out, err) = run_cli(&cli, &["-d", "-c", our_path.to_str().unwrap()], None);
        assert!(
            ok,
            "CLI decode {name} failed: {}",
            String::from_utf8_lossy(&err)
        );
        assert_bytes_eq(&cli_out, data, &format!("CLI stress decode {name}"));
    }

    // Explicit 1 MiB block size via `-b 1`.
    let raw_path = dir.join("text_b1.raw");
    fs::write(&raw_path, TEXT_RAW).unwrap();
    let (ok, cli_bytes, err) = run_cli(&cli, &["-c", "-b", "1", raw_path.to_str().unwrap()], None);
    assert!(ok, "CLI -b 1 failed: {}", String::from_utf8_lossy(&err));
    let ours = compress_with_block_size(TEXT_RAW, 1024 * 1024).unwrap();
    assert_bytes_eq(&ours, &cli_bytes, "CLI -b 1 parity");
    assert_bytes_eq(
        &decompress_file(&cli_bytes).unwrap(),
        TEXT_RAW,
        "CLI -b 1 decode",
    );

    let _ = fs::remove_dir_all(&dir);
}
