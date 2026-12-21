#![cfg(all(feature = "codecs", feature = "zstd"))]
//! Differential tests for the slice-based sequence-executor match copy
//! (omnizip-rs#841): the executor must produce bytes identical to the
//! old byte-at-a-time `output[src + i % distance]` loop for
//! non-overlapping matches, overlapping/RLE-style matches, checksummed
//! frames, multi-frame streams and dictionary-prefix decodes.

use omnizip::codecs::{Codec, CompressionLevel};
use omnizip::zstd::{
    compress, compress_with_dict, decompress, decompress_with_dict, Sequence, SequenceExecutor,
    ZstdCodec, ZstdDictionary, ZstdLevel,
};

/// Byte-at-a-time oracle: the pre-#841 copy semantics.
fn naive_execute(literals: &[u8], sequences: &[Sequence], prefix: &[u8]) -> Vec<u8> {
    let mut out = prefix.to_vec();
    let mut lit_pos = 0usize;
    for seq in sequences {
        let ll = seq.literal_length as usize;
        let take = ll.min(literals.len().saturating_sub(lit_pos));
        out.extend_from_slice(&literals[lit_pos..lit_pos + take]);
        lit_pos += take;
        let distance = seq.offset as usize;
        assert!(distance > 0 && distance <= out.len());
        let src_start = out.len() - distance;
        for i in 0..seq.match_length as usize {
            let byte = out[src_start + i % distance];
            out.push(byte);
        }
    }
    out.extend_from_slice(&literals[lit_pos..]);
    out
}

/// Small deterministic xorshift for sequence generation.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

#[test]
fn slice_match_copy_matches_bytewise_oracle_grid() {
    let literals: Vec<u8> = (0..8192u32)
        .map(|i| (i.wrapping_mul(37) + 11) as u8)
        .collect();
    let distances = [1usize, 2, 3, 4, 5, 7, 8, 13, 16, 64, 251, 1000, 4096, 8192];
    let mut sequences = vec![Sequence {
        // Seed the output window so match distances have somewhere to
        // point at the start of the grid.
        literal_length: 300,
        match_length: 0,
        offset: 1,
    }];
    for &distance in &distances {
        let mut lengths = vec![
            0usize,
            1,
            2,
            3,
            distance.saturating_sub(1),
            distance,
            distance + 1,
            distance * 2,
            distance * 2 + 3,
            700,
            4097,
        ];
        lengths.sort_unstable();
        lengths.dedup();
        for ml in lengths {
            sequences.push(Sequence {
                literal_length: 0,
                match_length: ml as u32,
                offset: distance as u32,
            });
        }
        // Interleave a literal run before the next distance block.
        sequences.push(Sequence {
            literal_length: 37,
            match_length: 0,
            offset: 1,
        });
    }

    let mut executor = SequenceExecutor::new();
    let mut out = Vec::new();
    executor
        .execute(&literals, &sequences, &mut out)
        .expect("grid execute");
    let expected = naive_execute(&literals, &sequences, &[]);
    assert_eq!(out, expected, "grid divergence");
}

#[test]
fn slice_match_copy_matches_bytewise_oracle_random() {
    let literals: Vec<u8> = (0..16_000u32)
        .map(|i| (i.wrapping_mul(131) ^ (i >> 3)) as u8)
        .collect();
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for round in 0..8u32 {
        let mut sequences = Vec::new();
        let mut produced = 0usize;
        let mut lit_used = 0usize;
        while lit_used < literals.len() - 256 && produced < 200_000 {
            let r = rng.next();
            let ll = (r % 64) as usize;
            if lit_used + ll > literals.len() {
                break;
            }
            lit_used += ll;
            produced += ll;
            if produced == 0 {
                continue;
            }
            // Mix short overlapping distances (RLE-style) and long
            // non-overlapping ones, capped by the produced window.
            let want_small = r & 1 == 0;
            let distance = if want_small {
                1 + (r >> 8) as usize % 8usize.min(produced)
            } else {
                1 + (r >> 8) as usize % produced.min(4096)
            };
            let ml = match (r >> 24) % 6 {
                0 => 1 + (r >> 30) as usize % 4,
                1 => distance,
                2 => distance + 1,
                3 => distance * 2 + 5,
                4 => 3 + (r >> 33) as usize % 600,
                _ => 3000 + (r >> 33) as usize % 9000,
            };
            sequences.push(Sequence {
                literal_length: ll as u32,
                match_length: ml as u32,
                offset: distance as u32,
            });
            produced += ml;
        }
        // Flush remaining literals with a zero-length match.
        let rest = literals.len() - lit_used;
        if rest > 0 && produced > 0 {
            sequences.push(Sequence {
                literal_length: rest as u32,
                match_length: 0,
                offset: 1,
            });
        }

        let mut executor = SequenceExecutor::new();
        let mut out = Vec::new();
        executor
            .execute(&literals, &sequences, &mut out)
            .expect("random execute");
        let expected = naive_execute(&literals, &sequences, &[]);
        assert_eq!(out, expected, "round {round} divergence");
    }
}

#[test]
fn slice_match_copy_matches_bytewise_oracle_with_prefix() {
    // Dictionary-prefix shape: the output starts non-empty, so a match
    // can straddle the prefix/sample boundary and overlap.
    let prefix: Vec<u8> = b"abcabcabcabcxyzxyz".to_vec();
    let literals: Vec<u8> = b"abcabcabcabcxyzxyz-tail-literal-run".to_vec();
    let sequences = [
        Sequence {
            literal_length: 0,
            match_length: 200,
            offset: 3,
        },
        Sequence {
            literal_length: 5,
            match_length: 150,
            offset: 6,
        },
        Sequence {
            literal_length: 0,
            match_length: 64_000,
            offset: 1,
        },
        Sequence {
            literal_length: 4,
            match_length: 300,
            offset: 4096.min(prefix.len() as u32 + 4),
        },
    ];
    let mut executor = SequenceExecutor::new();
    let mut out = prefix.clone();
    executor
        .execute(&literals, &sequences, &mut out)
        .expect("prefix execute");
    let expected = naive_execute(&literals, &sequences, &prefix);
    assert_eq!(out, expected);
}

#[test]
fn execute_limited_cap_still_enforced() {
    let literals = b"seed-literal-bytes";
    let sequences = [Sequence {
        literal_length: literals.len() as u32,
        match_length: 100,
        offset: 1,
    }];
    let mut executor = SequenceExecutor::new();
    let mut out = Vec::new();
    // Cap exactly at the boundary succeeds.
    executor
        .execute_limited(literals, &sequences, &mut out, literals.len() + 100)
        .expect("boundary cap");
    assert_eq!(out.len(), literals.len() + 100);

    let mut out = Vec::new();
    let err = executor
        .execute_limited(literals, &sequences, &mut out, literals.len() + 99)
        .unwrap_err();
    assert!(matches!(err, omnizip::zstd::ZstdError::Corrupt { .. }));
    // The match must not have been partially copied.
    assert_eq!(out.len(), literals.len());
}

#[derive(Debug)]
struct Rng2(u64);

impl Rng2 {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

fn match_heavy_payloads() -> Vec<(&'static str, Vec<u8>)> {
    let mut v: Vec<(&'static str, Vec<u8>)> = Vec::new();

    // RLE-heavy: runs of varying length, including very long runs.
    let mut rle = Vec::new();
    for &(byte, run) in &[
        (0u8, 20_000usize),
        (b'A', 3),
        (0xFF, 5_000),
        (b'a', 1_000),
        (0, 300),
        (b'z', 2),
    ] {
        rle.extend(std::iter::repeat(byte).take(run));
    }
    v.push(("rle-heavy", rle));

    // Short-period periodic data (overlapping matches with distance 5).
    let period: Vec<u8> = b"abcde".iter().copied().cycle().take(12_000).collect();
    v.push(("periodic-5", period));

    // Period 251 repeated.
    let long_period: Vec<u8> = (0..251u32).map(|i| (i % 256) as u8).collect();
    let mut p251 = long_period.repeat(40);
    p251.extend_from_slice(&long_period);
    v.push(("periodic-251", p251));

    // Mixed CSV-ish rows with repeated fields.
    let mut csv = Vec::new();
    for i in 0..1_000u32 {
        csv.extend_from_slice(
            format!(
                "{i},user_{},city_{},2026-01-{:02}\n",
                i % 97,
                i % 11,
                1 + i % 28
            )
            .as_bytes(),
        );
    }
    v.push(("csv-rows", csv));

    // Low-entropy probe mix with a short random-ish tail.
    let mut rng = Rng2(0x1234_5678_9ABC_DEF0);
    let mut mixed = Vec::new();
    for i in 0..24_000u32 {
        if i % 17 == 0 {
            mixed.push(rng.next() as u8);
        } else {
            mixed.push(b"the quick brown fox "[(i as usize) % 20]);
        }
    }
    v.push(("mixed", mixed));

    v
}

#[test]
fn roundtrip_all_levels_small_rle() {
    // Covers every strategy tier (fast/doublefast/greedy/lazy/lazy2/
    // btlazy2/btopt/btultra/btultra2) on RLE-heavy and periodic data.
    let codec = ZstdCodec::new();
    let mut data = b"abracadabra-abracadabra-".repeat(40);
    data.extend(std::iter::repeat(b'\0').take(2_000));
    let period: Vec<u8> = b"xyzzy".iter().copied().cycle().take(1_500).collect();
    data.extend_from_slice(&period);
    for level in 1..=22u8 {
        let compressed = codec
            .compress(&data, CompressionLevel::new(level))
            .unwrap_or_else(|e| panic!("L{level} encode: {e:?}"));
        let out = decompress(&compressed, data.len() as u32)
            .unwrap_or_else(|e| panic!("L{level} decode: {e:?}"));
        assert_eq!(out, data, "L{level} round-trip diverged");
    }
}

#[test]
fn roundtrip_levels_rle_and_periodic() {
    let codec = ZstdCodec::new();
    for (name, data) in match_heavy_payloads() {
        for level in [1u8, 3, 6, 9, 12, 19] {
            let compressed = codec
                .compress(&data, CompressionLevel::new(level))
                .unwrap_or_else(|e| panic!("{name} L{level} encode: {e:?}"));
            let again = codec
                .compress(&data, CompressionLevel::new(level))
                .expect("deterministic re-encode");
            assert_eq!(compressed, again, "{name} L{level} non-deterministic");
            let out = decompress(&compressed, data.len() as u32)
                .unwrap_or_else(|e| panic!("{name} L{level} decode: {e:?}"));
            assert_eq!(out, data, "{name} L{level} round-trip diverged");

            // Reference decoder agrees on our checksummed frame.
            let reference = pipe("zstd", &["-d", "-c"], &compressed);
            if let Some(decoded) = reference {
                assert_eq!(decoded, data, "{name} L{level} reference decode diverged");
            }
        }
        for lvl in [
            ZstdLevel::Fastest,
            ZstdLevel::Fast,
            ZstdLevel::Default,
            ZstdLevel::Better,
        ] {
            let frame = compress(&data, lvl).unwrap_or_else(|e| panic!("{name} {lvl:?}: {e:?}"));
            let out = decompress(&frame, data.len() as u32).expect("decode");
            assert_eq!(out, data, "{name} {lvl:?} preset round-trip diverged");
        }
    }
}

#[test]
fn roundtrip_multiframe_streams() {
    let mut a = Vec::new();
    for i in 0..20_000u32 {
        a.extend_from_slice(format!("frame-a row {i}\n").as_bytes());
    }
    let b: Vec<u8> = (0..30_000u32)
        .map(|i| b"abcabcab"[(i % 8) as usize])
        .collect();
    let frame_a = compress(&a, ZstdLevel::Fastest).expect("frame a");
    let frame_b = compress(&b, ZstdLevel::Better).expect("frame b");
    let frame_c = compress(&a, ZstdLevel::Default).expect("frame c");

    let mut stream = Vec::new();
    stream.extend_from_slice(&frame_a);
    // Skippable frame between real frames (magic 0x184D2A50 + size + body).
    stream.extend_from_slice(&0x184D_2A50u32.to_le_bytes());
    stream.extend_from_slice(&4u32.to_le_bytes());
    stream.extend_from_slice(b"skip");
    stream.extend_from_slice(&frame_b);
    stream.extend_from_slice(&frame_c);

    let out = decompress(&stream, 0).expect("decode multi-frame");
    let mut expected = a.clone();
    expected.extend_from_slice(&b);
    expected.extend_from_slice(&a);
    assert_eq!(out, expected);

    // Also every frame carries a content checksum; corrupting it must fail.
    let mut bad = frame_b.clone();
    let last = bad.len() - 1;
    bad[last] ^= 0xFF;
    assert!(decompress(&bad, 0).is_err(), "checksum corruption accepted");
}

#[test]
fn roundtrip_dictionary_prefix() {
    // Dictionary ends in a 3-byte period so sample matches start in the
    // prefix and continue as overlapping (RLE-style) runs across the
    // prefix/sample boundary.
    let dict_content = {
        let mut d = b"order_id,amount,status\n".to_vec();
        d.extend_from_slice(&b"xyz".repeat(200));
        d
    };
    let dict = ZstdDictionary::from_raw(42, &dict_content);
    let mut sample = Vec::new();
    for i in 0..800u32 {
        sample.extend_from_slice(format!("order_id,amount,status\n{i},12.50,active\n").as_bytes());
    }
    sample.extend_from_slice(&b"xyz".repeat(4_000));

    for lvl in [
        ZstdLevel::Fastest,
        ZstdLevel::Default,
        ZstdLevel::Better,
        ZstdLevel::Best,
    ] {
        let frame = compress_with_dict(&sample, lvl, &dict)
            .unwrap_or_else(|e| panic!("dict {lvl:?} encode: {e:?}"));
        let out = decompress_with_dict(&frame, sample.len() as u32, &dict)
            .unwrap_or_else(|e| panic!("dict {lvl:?} decode: {e:?}"));
        assert_eq!(out, sample, "dict {lvl:?} round-trip diverged");
    }
}

fn pipe(binary: &str, args: &[&str], input: &[u8]) -> Option<Vec<u8>> {
    use std::io::Write as _;
    let mut child = std::process::Command::new(binary)
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    child.stdin.take()?.write_all(input).ok()?;
    let out = child.wait_with_output().ok()?;
    out.status.success().then_some(out.stdout)
}

#[test]
fn differential_with_system_zstd_match_heavy_frames() {
    if std::process::Command::new("zstd")
        .arg("--version")
        .output()
        .map_or(true, |o| !o.status.success())
    {
        eprintln!("skipping: system zstd not found");
        return;
    }
    for (name, data) in match_heavy_payloads() {
        for lvl in ["-1", "-6", "-9", "-19"] {
            // Reference frames (with content checksum) decode through us.
            let Some(frame) = pipe("zstd", &["-q", "--check", "-c", lvl], &data) else {
                continue;
            };
            let out = decompress(&frame, data.len() as u32)
                .unwrap_or_else(|e| panic!("{name} {lvl} reference frame: {e:?}"));
            assert_eq!(out, data, "{name} {lvl} reference frame diverged");
        }
    }
}
