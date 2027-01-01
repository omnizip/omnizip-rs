//! Zstandard tranche benchmark (omnizip-rs #1033): seekable-format
//! overhead, patch-from ratio vs a full frame, RFC 9842 `dcz` framing
//! overhead, and reference-CLI comparison when `zstd` is on PATH.
//!
//! Usage:
//!   cargo run --release -p omnizip-bench --example zstd_seekable_patch_bench
//!
//! The corpus is deterministic synthetic data; all outputs are
//! deterministic too (an FNV-1a digest is printed so encoder changes are
//! visible across runs).

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::time::Instant;

use omnizip::zstd::seekable::{SeekableOptions, SeekableReader};
use omnizip::zstd::{
    compress, compress_patch_from, compress_seekable, dcz, decompress, decompress_patch_from,
    decompress_seekable, ZstdLevel,
};

fn fnv1a(data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in data {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Deterministic structured text corpus (repeated keys + counters).
fn text_corpus(n: usize) -> Vec<u8> {
    let words = [
        "compression",
        "stream",
        "seekable",
        "frame",
        "checksum",
        "dictionary",
        "offset",
        "archive",
        "window",
        "record",
        "payload",
        "block",
    ];
    let mut out = Vec::with_capacity(n + 128);
    let mut x: u64 = 0x1033_5EED_9E37_79B9;
    let mut i = 0u64;
    while out.len() < n {
        x = x
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let w1 = words[(x >> 33) as usize % words.len()];
        let w2 = words[(x >> 41) as usize % words.len()];
        out.extend_from_slice(
            format!(
                "record {i:08} {w1} {w2} value={} flags={:#06x}\n",
                (x >> 17) % 1_000_000,
                (x >> 7) & 0xFFFF
            )
            .as_bytes(),
        );
        i += 1;
    }
    out.truncate(n);
    out
}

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

fn zstd_cli_available() -> bool {
    Command::new("zstd")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn bench_seekable() {
    let input = text_corpus(2 * 1024 * 1024);
    let plain = compress(&input, ZstdLevel::Default).expect("plain frame");
    println!(
        "seekable corpus: {} bytes, plain zstd(6) frame {} bytes ({:.4})",
        input.len(),
        plain.len(),
        plain.len() as f64 / input.len() as f64
    );
    for chunk_size in [64 * 1024, 1024 * 1024] {
        for checksum in [true, false] {
            let options = SeekableOptions {
                chunk_size,
                level: ZstdLevel::Default,
                checksum,
            };
            let t = Instant::now();
            let archive = compress_seekable(&input, &options).expect("seekable compress");
            let encode_ms = t.elapsed().as_secs_f64() * 1000.0;
            let reader = SeekableReader::new(&archive).expect("parse seekable");
            let t = Instant::now();
            let decoded = decompress_seekable(&archive).expect("seekable decompress");
            let decode_ms = t.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(decoded, input);
            // Random-access probe: decode a 64 KiB window at the middle
            // of the stream, touching only the overlapping frame(s).
            let mid = (input.len() / 2) as u64;
            let t = Instant::now();
            let slice = reader
                .decompress_range(mid, 64 * 1024)
                .expect("range decode");
            let range_ms = t.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(slice, &input[mid as usize..mid as usize + 64 * 1024]);
            println!(
                "  seekable chunk={chunk_size:>7} checksum={checksum:<5} frames={:<3} size={:>8} overhead={:+.3}% enc={encode_ms:7.2} ms dec={decode_ms:7.2} ms range64k={range_ms:6.2} ms fnv={:#018x}",
                reader.frame_count(),
                archive.len(),
                (archive.len() as f64 / plain.len() as f64 - 1.0) * 100.0,
                fnv1a(&archive)
            );
        }
    }
}

fn bench_patch() {
    // A 48 KiB incompressible-ish base with a target that keeps ~99%
    // of its bytes and appends a text tail: the classic delta use case.
    // (Kept under the 128 KiB reach of the legacy lazy prefix finder so
    // every level exercises prefix references; larger bases are covered
    // by the Fast/opt levels, see docs/codec-tranche-1033.md.)
    let base = xorshift_bytes(48 * 1024, 0x1033_5EED_1234_ABCD);
    let mut target = base.clone();
    for off in (1_000..target.len()).step_by(5_000) {
        target[off] ^= 0xFF;
    }
    target.extend_from_slice(&text_corpus(4 * 1024));

    println!(
        "\npatch-from corpus: base={} bytes, target={} bytes",
        base.len(),
        target.len()
    );
    for level in [ZstdLevel::Fastest, ZstdLevel::Default, ZstdLevel::Best] {
        let full = compress(&target, level).expect("full frame");
        let t = Instant::now();
        let patch = compress_patch_from(&base, &target, level).expect("patch compress");
        let encode_ms = t.elapsed().as_secs_f64() * 1000.0;
        let decoded = decompress_patch_from(&patch, &base).expect("patch decode");
        assert_eq!(decoded, target);
        assert!(decompress(&patch, u32::MAX).is_err());
        let dcz_wire = dcz::encode(&base, &target, level).expect("dcz encode");
        assert_eq!(dcz::decode(&dcz_wire, &base).expect("dcz decode"), target);
        println!(
            "  patch-from level={level:?} full={:>7} patch={:>6} patch/full={:.5} dcz_wire={} (+{} header) enc={encode_ms:7.2} ms fnv={:#018x}",
            full.len(),
            patch.len(),
            patch.len() as f64 / full.len() as f64,
            dcz_wire.len(),
            dcz_wire.len() - patch.len(),
            fnv1a(&patch)
        );
    }

    if !zstd_cli_available() {
        println!("  reference: zstd CLI not found (skipped)");
        return;
    }
    let dir = std::env::temp_dir().join(format!("omnizip-bench-zstd-1033-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    if fs::create_dir_all(&dir).is_err() {
        println!("  reference: could not create temp dir (skipped)");
        return;
    }
    let base_path: PathBuf = dir.join("base.bin");
    let target_path = dir.join("target.bin");
    let out_path = dir.join("cli_patch.zst");
    fs::write(&base_path, &base).expect("write base");
    fs::write(&target_path, &target).expect("write target");
    let status = Command::new("zstd")
        .args(["-q", "-f", "-19"])
        .arg(format!("--patch-from={}", base_path.display()))
        .arg(&target_path)
        .arg("-o")
        .arg(&out_path)
        .status();
    if status.is_ok_and(|s| s.success()) {
        let cli_size = fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0);
        let ours = compress_patch_from(&base, &target, ZstdLevel::Best)
            .expect("our best")
            .len();
        println!(
            "  reference: zstd --patch-from -19 = {cli_size} bytes; ours (Best) = {ours} bytes"
        );
    } else {
        println!("  reference: zstd --patch-from failed (skipped)");
    }
    let _ = fs::remove_dir_all(&dir);
}

fn main() {
    bench_seekable();
    bench_patch();
}
