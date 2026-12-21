//! FLAC comparison: `omnizip::flac::FlacCodec` against the libFLAC CLI.
//!
//! FLAC is an audio codec: its benchmark input is a deterministic synthetic
//! 16-bit stereo 44.1 kHz PCM stream (the same default parameters
//! `FlacCodec` assumes), not a general-purpose byte corpus.
//!
//! Usage:
//!
//! ```bash
//! cargo run --release -p omnizip-bench --example flac_compare
//! ```

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use omnizip::codecs::{Codec, CompressionLevel};
use omnizip::flac::FlacCodec;

const SAMPLE_RATE: u32 = 44_100;
const SECONDS: u32 = 20;

fn main() {
    let pcm = synth_pcm(SAMPLE_RATE as usize * SECONDS as usize * 4);
    let input_mib = pcm.len() as f64 / 1_048_576.0;

    let codec = FlacCodec::new();
    let start = Instant::now();
    let ours = codec
        .compress(&pcm, CompressionLevel::new(5))
        .expect("omnizip flac compress");
    let ours_enc_ms = start.elapsed().as_secs_f64() * 1000.0;
    let start = Instant::now();
    let decoded = codec
        .decompress(&ours, u32::try_from(pcm.len()).expect("len"))
        .expect("omnizip flac decompress");
    let ours_dec_ms = start.elapsed().as_secs_f64() * 1000.0;
    assert_eq!(decoded, pcm, "omnizip flac round trip");
    let ours_ratio = ours.len() as f64 / pcm.len() as f64;
    let ours_enc = input_mib / (ours_enc_ms / 1000.0);
    let ours_dec = input_mib / (ours_dec_ms / 1000.0);

    println!(
        "| codec | level | ours ratio | ref ratio | delta | ours enc MiB/s | ref enc MiB/s | ours dec MiB/s | ref dec MiB/s | reference | note |"
    );
    println!("|---|---:|---:|---:|---:|---:|---:|---:|---:|---|---|");

    let mut scratch = Scratch::new();
    let raw_path = scratch.path("input.raw");
    fs::write(&raw_path, &pcm).expect("write pcm");
    for level in [5u8, 8] {
        let flac_path = scratch.path(&format!("ref-{level}.flac"));
        let enc = Command::new("flac")
            .args(flac_args_encode(level, &raw_path, &flac_path))
            .output()
            .expect("run flac encode");
        assert!(
            enc.status.success(),
            "flac -{level} encode failed: {}",
            String::from_utf8_lossy(&enc.stderr)
        );
        let ref_bytes = fs::read(&flac_path).expect("read flac");

        let start = Instant::now();
        for _ in 0..3 {
            let _ = Command::new("flac")
                .args(flac_args_encode(level, &raw_path, &flac_path))
                .output()
                .expect("run flac encode");
        }
        let ref_enc_ms = start.elapsed().as_secs_f64() * 1000.0 / 3.0;

        let dec_path = scratch.path("decoded.raw");
        let start = Instant::now();
        for _ in 0..3 {
            let _ = Command::new("flac")
                .args(flac_args_decode(&flac_path, &dec_path))
                .output()
                .expect("run flac decode");
        }
        let ref_dec_ms = start.elapsed().as_secs_f64() * 1000.0 / 3.0;
        let decoded_ref = fs::read(&dec_path).expect("read decoded");
        assert_eq!(decoded_ref, pcm, "flac -{level} round trip");

        let ref_ratio = ref_bytes.len() as f64 / pcm.len() as f64;
        let delta = (ours_ratio - ref_ratio) / ref_ratio * 100.0;
        let ref_enc = input_mib / (ref_enc_ms / 1000.0);
        let ref_dec = input_mib / (ref_dec_ms / 1000.0);
        println!(
            "| flac | {level} | {ours_ratio:.4} | {ref_ratio:.4} | {delta:+.2}% | {ours_enc:.1} | {ref_enc:.1} | {ours_dec:.1} | {ref_dec:.1} | flac | our encoder is level-independent; reference flac -{level} |"
        );
        let _ = fs::remove_file(&flac_path);
        let _ = fs::remove_file(&dec_path);
    }
    let _ = fs::remove_file(&raw_path);
}

fn flac_args_encode(level: u8, input: &Path, output: &Path) -> Vec<String> {
    vec![
        "--silent".into(),
        "--force-raw-format".into(),
        "--endian=little".into(),
        "--sign=signed".into(),
        "--channels=2".into(),
        "--bps=16".into(),
        format!("--sample-rate={SAMPLE_RATE}"),
        format!("-{level}"),
        "-f".into(),
        "-o".into(),
        output.display().to_string(),
        input.display().to_string(),
    ]
}

fn flac_args_decode(input: &Path, output: &Path) -> Vec<String> {
    vec![
        "--silent".into(),
        "-d".into(),
        "-f".into(),
        "--force-raw-format".into(),
        "--endian=little".into(),
        "--sign=signed".into(),
        "-o".into(),
        output.display().to_string(),
        input.display().to_string(),
    ]
}

fn synth_pcm(len_bytes: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len_bytes);
    let mut i: u64 = 0;
    let mut seed: u32 = 0x1234_5678;
    while out.len() + 4 <= len_bytes {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let noise = i32::from((seed >> 24) as u8) - 128;
        let t = i as f64 / f64::from(SAMPLE_RATE);
        let sweep = 220.0 + 180.0 * (2.0 * std::f64::consts::PI * 0.25 * t).sin();
        let left = 12_000.0 * (2.0 * std::f64::consts::PI * 440.0 * t).sin()
            + 4_000.0 * (2.0 * std::f64::consts::PI * sweep * t).sin()
            + f64::from(noise);
        let right =
            10_000.0 * (2.0 * std::f64::consts::PI * 550.0 * t).sin() + f64::from(noise) * 0.5;
        #[allow(clippy::cast_possible_truncation)]
        let l = left as i16;
        #[allow(clippy::cast_possible_truncation)]
        let r = right as i16;
        out.extend_from_slice(&l.to_le_bytes());
        out.extend_from_slice(&r.to_le_bytes());
        i += 1;
    }
    out
}

struct Scratch {
    dir: PathBuf,
    seq: u32,
}

impl Scratch {
    fn new() -> Self {
        let dir = std::env::temp_dir().join(format!("omnizip-flac-compare-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        Self { dir, seq: 0 }
    }

    fn path(&mut self, name: &str) -> PathBuf {
        self.seq += 1;
        self.dir.join(format!("{}-{name}", self.seq))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}
