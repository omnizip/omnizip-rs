//! LZFSE ratio and throughput benchmark.
//!
//! Reports compressed size, compression ratio and encode/decode
//! throughput for deterministic corpora, and — when `OMNIZIP_LZFSE_REF`
//! points at the built Apple reference `lzfse` CLI — the reference
//! ratio for the same input.
//!
//! ```text
//! cargo run --release -p omnizip-bench --example lzfse_bench
//! cargo run --release -p omnizip-bench --example lzfse_bench -- text
//! OMNIZIP_LZFSE_REF=/path/to/lzfse cargo run --release -p omnizip-bench --example lzfse_bench
//! ```
//!
//! Corpus kinds: `text` (word-salad), `repetitive` (repeated HTML),
//! `binary` (long-range repeating records), `random` (incompressible).

use std::process::Command;
use std::time::Instant;

use omnizip::lzfse::{compress, decompress};

fn lcg(seed: u64, len: usize) -> Vec<u8> {
    let mut s = seed;
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        s = s
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        out.push((s >> 33) as u8);
    }
    out
}

fn text_corpus(len: usize) -> Vec<u8> {
    const WORDS: [&[u8]; 20] = [
        b"the ",
        b"quick ",
        b"brown ",
        b"fox ",
        b"jumps ",
        b"over ",
        b"lazy ",
        b"dog ",
        b"archive ",
        b"stream ",
        b"block ",
        b"window ",
        b"entropy ",
        b"literal ",
        b"match ",
        b"distance ",
        b"table ",
        b"payload ",
        b"state ",
        b"codec ",
    ];
    let mut out = Vec::with_capacity(len);
    let mut s = 0x9E37_79B9_7F4A_7C15u64;
    while out.len() < len {
        s = s
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        out.extend_from_slice(WORDS[((s >> 33) as usize) % WORDS.len()]);
        if (s >> 60) == 0 {
            out.extend_from_slice(format!("{} ", (s >> 20) as u32 % 1000).as_bytes());
        }
    }
    out.truncate(len);
    out
}

fn repetitive_corpus(len: usize) -> Vec<u8> {
    let unit = b"<tr><td>record</td><td>the quick brown fox jumps over the lazy dog</td></tr>\n";
    let mut out = Vec::with_capacity(len);
    let mut i = 0u32;
    while out.len() < len {
        out.extend_from_slice(unit);
        out.extend_from_slice(format!("<!-- {i} -->\n").as_bytes());
        i += 1;
    }
    out.truncate(len);
    out
}

fn binary_corpus(len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len);
    let mut s = 0x1234_5678_9ABC_DEF0u64;
    while out.len() < len {
        let block = lcg(s, 1024);
        out.extend_from_slice(&block);
        out.extend_from_slice(&block[..block.len() / 2]);
        s = s.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
    }
    out.truncate(len);
    out
}

fn corpus(kind: &str, len: usize) -> Vec<u8> {
    match kind {
        "text" => text_corpus(len),
        "repetitive" => repetitive_corpus(len),
        "binary" => binary_corpus(len),
        "random" => lcg(0xDEAD_BEEF_CAFE_F00D, len),
        other => {
            eprintln!("unknown corpus {other:?} (use text|repetitive|binary|random)");
            std::process::exit(2);
        }
    }
}

fn reference_size(input: &[u8]) -> Option<usize> {
    let tool = std::env::var("OMNIZIP_LZFSE_REF").ok()?;
    let dir = std::env::temp_dir().join(format!("omnizip-lzfse-bench-{}", std::process::id()));
    std::fs::create_dir_all(&dir).ok()?;
    let raw = dir.join("input.raw");
    let out = dir.join("input.lzfse");
    std::fs::write(&raw, input).ok()?;
    let _ = std::fs::remove_file(&out);
    let status = Command::new(tool)
        .args(["-encode", "-i"])
        .arg(&raw)
        .arg("-o")
        .arg(&out)
        .status()
        .ok()?;
    let size = if status.success() {
        std::fs::metadata(&out).ok().map(|m| m.len() as usize)
    } else {
        None
    };
    let _ = std::fs::remove_dir_all(&dir);
    size
}

fn main() {
    let kind = std::env::args().nth(1).unwrap_or_else(|| "text".into());
    let sizes = [32 * 1024usize, 1 << 20];
    println!("corpus: {kind}");
    println!(
        "{:>9} {:>10} {:>10} {:>8} {:>10} {:>12} {:>12} {:>10}",
        "size", "ours", "ref", "ratio", "ref_ratio", "enc_MiB/s", "dec_MiB/s", "ref/ours"
    );
    for len in sizes {
        let data = corpus(&kind, len);
        let iterations: u32 = if len >= 1 << 20 { 5 } else { 20 };
        let mut best_enc = f64::INFINITY;
        let mut compressed = Vec::new();
        for _ in 0..iterations {
            let t = Instant::now();
            compressed = compress(&data).expect("compress");
            let ms = t.elapsed().as_secs_f64() * 1000.0;
            if ms < best_enc {
                best_enc = ms;
            }
        }
        let mut best_dec = f64::INFINITY;
        let mut plain = Vec::new();
        for _ in 0..iterations {
            let t = Instant::now();
            plain = decompress(&compressed).expect("decompress");
            let ms = t.elapsed().as_secs_f64() * 1000.0;
            if ms < best_dec {
                best_dec = ms;
            }
        }
        assert_eq!(plain, data);
        let ref_size = reference_size(&data);
        let ratio = compressed.len() as f64 / data.len() as f64;
        let ref_ratio = ref_size.map(|s| s as f64 / data.len() as f64);
        let mib = data.len() as f64 / 1_048_576.0;
        let enc_mib_s = mib / (best_enc / 1000.0);
        let dec_mib_s = mib / (best_dec / 1000.0);
        let cmp = ref_size
            .map(|s| format!("{:.3}", compressed.len() as f64 / s as f64))
            .unwrap_or_else(|| "-".into());
        println!(
            "{len:>9} {:>10} {:>10} {:>8.4} {:>10} {:>12.1} {:>12.1} {:>10}",
            compressed.len(),
            ref_size
                .map(|s| s.to_string())
                .unwrap_or_else(|| "-".into()),
            ratio,
            ref_ratio
                .map(|r| format!("{r:.4}"))
                .unwrap_or_else(|| "-".into()),
            enc_mib_s,
            dec_mib_s,
            cmp
        );
    }
}
