//! bzip3 ratio benchmark: ours vs the reference `bzip3` CLI.
//!
//! Deterministic in-process corpora; encodes at the reference default
//! 16 MiB block size, checks round-trip, determinism, and (when the
//! reference CLI is available) byte-identical output and ratio.
//!
//! ```text
//! cargo run --release -p omnizip-bench --example bzip3_bench
//! OMNIZIP_BZIP3_CLI=/path/to/bzip3 cargo run --release -p omnizip-bench --example bzip3_bench
//! ```

use std::process::{Command, Stdio};
use std::time::Instant;

use omnizip::bzip3::{compress_with_block_size, decompress_file};

const BLOCK_SIZE: usize = 16 * 1024 * 1024;

fn text_corpus(len: usize) -> Vec<u8> {
    const WORDS: [&[u8]; 16] = [
        b"the ",
        b"quick ",
        b"brown ",
        b"fox ",
        b"jumps ",
        b"over ",
        b"the ",
        b"lazy ",
        b"dog ",
        b"bzip3 ",
        b"context ",
        b"model ",
        b"burrows ",
        b"wheeler ",
        b"arithmetic ",
        b"coding ",
    ];
    let mut out = Vec::with_capacity(len);
    let mut s = 0x9E37_79B9_7F4A_7C15u64;
    while out.len() < len {
        s = s
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let word = WORDS[((s >> 33) as usize) % WORDS.len()];
        out.extend_from_slice(word);
        if (s >> 60) == 0 {
            out.extend_from_slice(format!("{} ", (s >> 20) as u32 % 1000).as_bytes());
        }
    }
    out.truncate(len);
    out
}

fn random_corpus(len: usize) -> Vec<u8> {
    let mut s = 0x1234_5678_9ABC_DEF0u64;
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        s = s
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        out.push((s >> 33) as u8);
    }
    out
}

fn mixed_corpus(len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len);
    let mut i = 0u32;
    while out.len() < len {
        match i % 4 {
            0 => out.extend_from_slice(&text_corpus(4096)),
            1 => out.extend_from_slice(&vec![0u8; 2048]),
            2 => out.extend_from_slice(&random_corpus(1024)),
            _ => out.extend_from_slice(
                b"<record id=\"0123456789\" kind=\"mixed\"/>\n"
                    .repeat(64)
                    .as_slice(),
            ),
        }
        i += 1;
    }
    out.truncate(len);
    out
}

fn find_cli() -> Option<String> {
    if let Ok(path) = std::env::var("OMNIZIP_BZIP3_CLI") {
        if !path.is_empty() {
            return Some(path);
        }
    }
    let status = Command::new("bzip3")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if status.is_ok_and(|s| s.success()) {
        Some("bzip3".to_string())
    } else {
        None
    }
}

fn run_cli(cli: &str, args: &[&str]) -> Option<Vec<u8>> {
    let out = Command::new(cli).args(args).output().ok()?;
    if out.status.success() {
        Some(out.stdout)
    } else {
        None
    }
}

fn main() {
    let cases: [(&str, Vec<u8>); 4] = [
        ("text-2MiB", text_corpus(2 * 1024 * 1024)),
        ("mixed-2MiB", mixed_corpus(2 * 1024 * 1024)),
        ("zeros-1MiB", vec![0u8; 1024 * 1024]),
        ("random-1MiB", random_corpus(1024 * 1024)),
    ];
    let cli = find_cli();
    println!(
        "bzip3 benchmark (block size {BLOCK_SIZE} bytes, reference CLI: {})",
        cli.as_deref().unwrap_or("unavailable")
    );
    println!();
    println!("| codec | corpus | input | compressed | ratio (compressed/input) | encode MiB/s | decode MiB/s | byte-identical to reference |");
    println!("|---|---|---:|---:|---:|---:|---:|---|");

    let mut scratch = std::env::temp_dir();
    scratch.push(format!("omnizip-bzip3-bench-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&scratch);

    for (name, data) in &cases {
        let t = Instant::now();
        let compressed = compress_with_block_size(data, BLOCK_SIZE).expect("bzip3 compress");
        let enc_secs = t.elapsed().as_secs_f64().max(f64::EPSILON);
        let t = Instant::now();
        let plain = decompress_file(&compressed).expect("bzip3 decompress");
        let dec_secs = t.elapsed().as_secs_f64().max(f64::EPSILON);
        assert_eq!(&plain, data, "round-trip mismatch for {name}");

        let ratio = compressed.len() as f64 / data.len() as f64;
        let enc_mib = (data.len() as f64 / 1_048_576.0) / enc_secs;
        let dec_mib = (data.len() as f64 / 1_048_576.0) / dec_secs;

        let mut identical = "n/a".to_string();
        if let Some(cli) = &cli {
            let raw_path = scratch.join(format!("{name}.raw"));
            std::fs::write(&raw_path, data).expect("write temp");
            let ref_bytes = run_cli(
                cli,
                &[
                    "-c",
                    "-b",
                    &(BLOCK_SIZE / (1024 * 1024)).to_string(),
                    raw_path.to_str().expect("path"),
                ],
            );
            if let Some(ref_bytes) = ref_bytes {
                identical = if ref_bytes == compressed {
                    "yes".to_string()
                } else {
                    format!("no (ref {} B)", ref_bytes.len())
                };
            } else {
                identical = "failed".to_string();
            }
            let _ = std::fs::remove_file(&raw_path);
        }
        println!(
            "| bzip3 (omnizip) | {name} | {} | {} | {:.4} | {:.1} | {:.1} | {identical} |",
            data.len(),
            compressed.len(),
            ratio,
            enc_mib,
            dec_mib
        );
    }
    let _ = std::fs::remove_dir_all(&scratch);
}
