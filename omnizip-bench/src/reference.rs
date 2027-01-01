//! Competitor comparison — run omnizip codecs beside their reference CLIs.
//!
//! Each [`ReferenceSpec`] maps one omnizip codec name to an external
//! compressor CLI that implements the same algorithm. [`run_comparison`]
//! compresses the corpus (all files concatenated into one stream) with
//! both the in-process codec and the reference CLI, and records output
//! size and best-of-N encode/decode wall time for every level.
//!
//! Adding a reference tool = one entry in [`references`]. Codecs without
//! a reference entry still get a comparison row (reference columns empty)
//! so the report covers the whole codec set.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::case::BenchCodec;
use crate::corpus::Corpus;

/// One external reference compressor implementation.
pub struct ReferenceSpec {
    /// omnizip codec name (matches `BenchCodec::name()`).
    pub codec: &'static str,
    /// Display name of the reference tool.
    pub reference: &'static str,
    /// How the level mapping works (shown in notes).
    pub note: &'static str,
    /// Executable name on `PATH`.
    pub program: &'static str,
    /// Extension for the temporary compressed file (no dot).
    pub ext: &'static str,
    /// Whether the CLI writes compressed data to stdout (otherwise to the
    /// output path passed in `encode_args`).
    pub encode_stdout: bool,
    /// Whether the CLI writes decompressed data to stdout (otherwise to the
    /// output path passed in `decode_args`).
    pub decode_stdout: bool,
    /// Build the CLI arguments for encoding one file.
    pub encode_args: fn(u8, &Path, &Path) -> Vec<String>,
    /// Build the CLI arguments for decoding one file.
    pub decode_args: fn(&Path, &Path) -> Vec<String>,
}

fn xz_encode(level: u8, input: &Path, _output: &Path) -> Vec<String> {
    let mut args = vec!["-c".to_string()];
    if level >= 9 {
        args.push("-9e".to_string());
    } else {
        args.push(format!("-{}", level.min(9)));
    }
    args.push(input.display().to_string());
    args
}

fn xz_decode(input: &Path, _output: &Path) -> Vec<String> {
    vec![
        "-d".to_string(),
        "-c".to_string(),
        input.display().to_string(),
    ]
}

fn zstd_encode(level: u8, input: &Path, _output: &Path) -> Vec<String> {
    let lv = level.clamp(1, 22);
    let mut args = vec![format!("-{lv}")];
    if lv > 19 {
        args.push("--ultra".to_string());
    }
    args.push("-c".to_string());
    args.push("-q".to_string());
    args.push(input.display().to_string());
    args
}

fn zstd_decode(input: &Path, _output: &Path) -> Vec<String> {
    vec![
        "-d".to_string(),
        "-c".to_string(),
        "-q".to_string(),
        input.display().to_string(),
    ]
}

fn brotli_encode(level: u8, input: &Path, _output: &Path) -> Vec<String> {
    vec![
        "-q".to_string(),
        level.min(11).to_string(),
        "-c".to_string(),
        input.display().to_string(),
    ]
}

fn brotli_decode(input: &Path, _output: &Path) -> Vec<String> {
    vec![
        "-d".to_string(),
        "-c".to_string(),
        input.display().to_string(),
    ]
}

fn lzfse_encode(_level: u8, input: &Path, output: &Path) -> Vec<String> {
    vec![
        "-encode".to_string(),
        "-i".to_string(),
        input.display().to_string(),
        "-o".to_string(),
        output.display().to_string(),
    ]
}

fn lzfse_decode(input: &Path, output: &Path) -> Vec<String> {
    vec![
        "-decode".to_string(),
        "-i".to_string(),
        input.display().to_string(),
        "-o".to_string(),
        output.display().to_string(),
    ]
}

fn numbered_encode(level: u8, input: &Path, _output: &Path) -> Vec<String> {
    vec![
        format!("-{level}"),
        "-c".to_string(),
        input.display().to_string(),
    ]
}

fn numbered_decode(input: &Path, _output: &Path) -> Vec<String> {
    vec![
        "-d".to_string(),
        "-c".to_string(),
        input.display().to_string(),
    ]
}

fn bzip3_encode(level: u8, input: &Path, _output: &Path) -> Vec<String> {
    // Level N maps to a 2^(N-1) MiB block size, matching omnizip's
    // Bzip3Codec level table.
    let mib = 1u32 << (u32::from(level.clamp(1, 9)) - 1);
    vec![
        "-c".to_string(),
        "-b".to_string(),
        mib.to_string(),
        input.display().to_string(),
    ]
}

fn bzip3_decode(input: &Path, _output: &Path) -> Vec<String> {
    vec![
        "-d".to_string(),
        "-c".to_string(),
        input.display().to_string(),
    ]
}

fn sevenzip_deflate64_encode(level: u8, input: &Path, output: &Path) -> Vec<String> {
    vec![
        "a".to_string(),
        "-tzip".to_string(),
        "-mm=Deflate64".to_string(),
        format!("-mx={}", level.min(9)),
        "-y".to_string(),
        output.display().to_string(),
        input.display().to_string(),
    ]
}

fn sevenzip_extract_stdout(input: &Path, _output: &Path) -> Vec<String> {
    vec![
        "x".to_string(),
        "-so".to_string(),
        "-y".to_string(),
        input.display().to_string(),
    ]
}

fn sevenzip_ppmd_encode(level: u8, input: &Path, output: &Path) -> Vec<String> {
    let order = if level <= 2 {
        2
    } else if level <= 6 {
        4
    } else if level <= 12 {
        6
    } else {
        8
    };
    vec![
        "a".to_string(),
        "-t7z".to_string(),
        format!("-m0=PPMd:o={order}"),
        "-mx=9".to_string(),
        "-y".to_string(),
        output.display().to_string(),
        input.display().to_string(),
    ]
}

const REFERENCES: &[ReferenceSpec] = &[
    ReferenceSpec {
        codec: "lzma",
        reference: "xz",
        note: "L9 maps to xz -9e; L0-L8 to xz -N",
        program: "xz",
        ext: "xz",
        encode_stdout: true,
        decode_stdout: true,
        encode_args: xz_encode,
        decode_args: xz_decode,
    },
    ReferenceSpec {
        codec: "zstd",
        reference: "zstd",
        note: "same level (--ultra above 19)",
        program: "zstd",
        ext: "zst",
        encode_stdout: true,
        decode_stdout: true,
        encode_args: zstd_encode,
        decode_args: zstd_decode,
    },
    ReferenceSpec {
        codec: "brotli",
        reference: "brotli",
        note: "quality -q N",
        program: "brotli",
        ext: "br",
        encode_stdout: true,
        decode_stdout: true,
        encode_args: brotli_encode,
        decode_args: brotli_decode,
    },
    ReferenceSpec {
        codec: "deflate",
        reference: "gzip",
        note: "same level (-1..-9)",
        program: "gzip",
        ext: "gz",
        encode_stdout: true,
        decode_stdout: true,
        encode_args: numbered_encode,
        decode_args: numbered_decode,
    },
    ReferenceSpec {
        codec: "libdeflate",
        reference: "libdeflate-gzip",
        note: "same level (-1..-12)",
        program: "libdeflate-gzip",
        ext: "gz",
        encode_stdout: true,
        decode_stdout: true,
        encode_args: numbered_encode,
        decode_args: numbered_decode,
    },
    ReferenceSpec {
        codec: "deflate64",
        reference: "7zz (zip Deflate64)",
        note: "7zz zip container; same -mx level",
        program: "7zz",
        ext: "zip",
        encode_stdout: false,
        decode_stdout: true,
        encode_args: sevenzip_deflate64_encode,
        decode_args: sevenzip_extract_stdout,
    },
    ReferenceSpec {
        codec: "bzip2",
        reference: "bzip2",
        note: "same level (-1..-9)",
        program: "bzip2",
        ext: "bz2",
        encode_stdout: true,
        decode_stdout: true,
        encode_args: numbered_encode,
        decode_args: numbered_decode,
    },
    ReferenceSpec {
        codec: "bzip3",
        reference: "bzip3",
        note: "block size 2^(level-1) MiB (-b N)",
        program: "bzip3",
        ext: "bz3",
        encode_stdout: true,
        decode_stdout: true,
        encode_args: bzip3_encode,
        decode_args: bzip3_decode,
    },
    ReferenceSpec {
        codec: "lz4",
        reference: "lz4",
        note: "fast block mode (-1)",
        program: "lz4",
        ext: "lz4",
        encode_stdout: true,
        decode_stdout: true,
        encode_args: numbered_encode,
        decode_args: numbered_decode,
    },
    ReferenceSpec {
        codec: "lz4hc",
        reference: "lz4",
        note: "HC level (-N)",
        program: "lz4",
        ext: "lz4",
        encode_stdout: true,
        decode_stdout: true,
        encode_args: numbered_encode,
        decode_args: numbered_decode,
    },
    ReferenceSpec {
        codec: "lzfse",
        reference: "lzfse",
        note: "Apple reference CLI (-encode; no levels)",
        program: "lzfse",
        ext: "lzfse",
        encode_stdout: false,
        decode_stdout: false,
        encode_args: lzfse_encode,
        decode_args: lzfse_decode,
    },
    ReferenceSpec {
        codec: "ppmd7",
        reference: "7zz (PPMd)",
        note: "7zz 7z container; omnizip level -> PPMd order",
        program: "7zz",
        ext: "7z",
        encode_stdout: false,
        decode_stdout: true,
        encode_args: sevenzip_ppmd_encode,
        decode_args: sevenzip_extract_stdout,
    },
];

/// All known reference CLI mappings.
#[must_use]
pub fn references() -> &'static [ReferenceSpec] {
    REFERENCES
}

/// Look up the reference CLI for an omnizip codec name.
#[must_use]
pub fn reference_for(codec: &str) -> Option<&'static ReferenceSpec> {
    REFERENCES.iter().find(|spec| spec.codec == codec)
}

/// One side-by-side comparison row (aggregated over the corpus).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComparisonResult {
    pub codec: String,
    pub level: u8,
    pub corpus: String,
    pub reference: String,
    pub note: String,
    pub input_bytes: u64,
    pub ours_bytes: u64,
    pub ref_bytes: Option<u64>,
    pub ours_ratio: f64,
    pub ref_ratio: Option<f64>,
    pub ours_encode_mib_s: f64,
    pub ours_decode_mib_s: f64,
    pub ref_encode_mib_s: Option<f64>,
    pub ref_decode_mib_s: Option<f64>,
    pub deterministic: bool,
    pub roundtrip_ok: bool,
    pub ref_roundtrip_ok: Option<bool>,
    pub error: String,
}

fn mib_per_s(bytes: u64, ms: f64) -> f64 {
    if ms <= 0.0 {
        0.0
    } else {
        (bytes as f64 / 1_048_576.0) / (ms / 1000.0)
    }
}

struct Scratch {
    dir: PathBuf,
    seq: u64,
}

impl Scratch {
    fn new() -> Self {
        let dir =
            std::env::temp_dir().join(format!("omnizip-bench-reference-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        Self { dir, seq: 0 }
    }

    fn path(&mut self, stem: &str, ext: &str) -> PathBuf {
        self.seq += 1;
        self.dir.join(format!("{stem}-{}.{ext}", self.seq))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

struct RefOutcome {
    bytes: u64,
    encode_ms: f64,
    decode_ms: f64,
    roundtrip: bool,
}

fn run_reference(
    spec: &ReferenceSpec,
    level: u8,
    input: &[u8],
    input_path: &Path,
    iterations: u32,
    scratch: &mut Scratch,
) -> Result<RefOutcome, String> {
    let compressed_path = scratch.path("compressed", spec.ext);
    let iterations = iterations.max(1);
    let mut best_enc = f64::INFINITY;
    let mut compressed: Option<Vec<u8>> = None;

    for _ in 0..iterations {
        let _ = fs::remove_file(&compressed_path);
        let args = (spec.encode_args)(level, input_path, &compressed_path);
        let start = Instant::now();
        let output = Command::new(spec.program)
            .args(&args)
            .output()
            .map_err(|e| format!("spawn {}: {e}", spec.program))?;
        let elapsed = start.elapsed().as_secs_f64() * 1000.0;
        if !output.status.success() {
            return Err(format!(
                "{} encode failed: {}",
                spec.program,
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        let bytes = if spec.encode_stdout {
            output.stdout
        } else {
            fs::read(&compressed_path).map_err(|e| format!("read compressed: {e}"))?
        };
        best_enc = best_enc.min(elapsed);
        compressed = Some(bytes);
    }

    let compressed = compressed.unwrap_or_default();
    fs::write(&compressed_path, &compressed).map_err(|e| format!("write compressed: {e}"))?;

    let mut best_dec = f64::INFINITY;
    let mut decoded: Option<Vec<u8>> = None;

    for _ in 0..iterations {
        let decoded_path = scratch.path("decoded", "bin");
        let _ = fs::remove_file(&decoded_path);
        let args = (spec.decode_args)(&compressed_path, &decoded_path);
        let start = Instant::now();
        let output = Command::new(spec.program)
            .args(&args)
            .output()
            .map_err(|e| format!("spawn {}: {e}", spec.program))?;
        let elapsed = start.elapsed().as_secs_f64() * 1000.0;
        if !output.status.success() {
            return Err(format!(
                "{} decode failed: {}",
                spec.program,
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        let bytes = if spec.decode_stdout {
            output.stdout
        } else {
            fs::read(&decoded_path).map_err(|e| format!("read decoded: {e}"))?
        };
        best_dec = best_dec.min(elapsed);
        decoded = Some(bytes);
        let _ = fs::remove_file(&decoded_path);
    }

    let _ = fs::remove_file(&compressed_path);
    Ok(RefOutcome {
        bytes: compressed.len() as u64,
        encode_ms: best_enc,
        decode_ms: best_dec,
        roundtrip: decoded.as_deref().map_or(false, |d| d == input),
    })
}

fn compare_one(
    codec: &BenchCodec,
    level: u8,
    corpus: &str,
    input: &[u8],
    input_path: &Path,
    iterations: u32,
    scratch: &mut Scratch,
) -> ComparisonResult {
    let input_bytes = input.len() as u64;
    let mut row = ComparisonResult {
        codec: codec.name().to_string(),
        level,
        corpus: corpus.to_string(),
        reference: String::new(),
        note: String::new(),
        input_bytes,
        ours_bytes: 0,
        ref_bytes: None,
        ours_ratio: 0.0,
        ref_ratio: None,
        ours_encode_mib_s: 0.0,
        ours_decode_mib_s: 0.0,
        ref_encode_mib_s: None,
        ref_decode_mib_s: None,
        deterministic: false,
        roundtrip_ok: false,
        ref_roundtrip_ok: None,
        error: String::new(),
    };

    let start = Instant::now();
    let first = match codec.compress(input, level) {
        Ok(bytes) => bytes,
        Err(e) => {
            row.error = e.to_string();
            return row;
        }
    };
    let mut best_encode_ms = start.elapsed().as_secs_f64() * 1000.0;
    let second = codec.compress(input, level).unwrap_or_default();
    row.deterministic = first == second;
    row.ours_bytes = first.len() as u64;
    row.ours_ratio = if input_bytes == 0 {
        1.0
    } else {
        first.len() as f64 / input_bytes as f64
    };
    let expected_len = u32::try_from(input.len()).unwrap_or(u32::MAX);
    let start = Instant::now();
    let decoded = codec.decompress(&first, expected_len);
    let mut best_decode_ms = start.elapsed().as_secs_f64() * 1000.0;
    row.roundtrip_ok = decoded.map(|d| d == input).unwrap_or(false);

    for _ in 1..iterations {
        let start = Instant::now();
        if codec.compress(input, level).is_ok() {
            best_encode_ms = best_encode_ms.min(start.elapsed().as_secs_f64() * 1000.0);
        }
        let start = Instant::now();
        if codec.decompress(&first, expected_len).is_ok() {
            best_decode_ms = best_decode_ms.min(start.elapsed().as_secs_f64() * 1000.0);
        }
    }
    row.ours_encode_mib_s = mib_per_s(input_bytes, best_encode_ms);
    row.ours_decode_mib_s = mib_per_s(input_bytes, best_decode_ms);

    if let Some(spec) = reference_for(codec.name()) {
        row.reference = spec.reference.to_string();
        row.note = spec.note.to_string();
        match run_reference(spec, level, input, input_path, iterations, scratch) {
            Ok(outcome) => {
                row.ref_bytes = Some(outcome.bytes);
                row.ref_ratio = Some(if input_bytes == 0 {
                    1.0
                } else {
                    outcome.bytes as f64 / input_bytes as f64
                });
                row.ref_encode_mib_s = Some(mib_per_s(input_bytes, outcome.encode_ms));
                row.ref_decode_mib_s = Some(mib_per_s(input_bytes, outcome.decode_ms));
                row.ref_roundtrip_ok = Some(outcome.roundtrip);
            }
            Err(e) => row.error = e,
        }
    }

    row
}

/// Run the comparison suite: one row per `(codec, level)` over the whole
/// corpus concatenated into a single stream.
#[must_use]
pub fn run_comparison(
    codecs: &[BenchCodec],
    corpus: &Corpus,
    iterations: u32,
) -> Vec<ComparisonResult> {
    let mut input = Vec::new();
    for file in corpus.files() {
        input.extend_from_slice(file.content());
    }
    let mut scratch = Scratch::new();
    let input_path = scratch.path("input", "bin");
    if fs::write(&input_path, &input).is_err() {
        return Vec::new();
    }
    let mut rows = Vec::new();
    for codec in codecs {
        for &level in codec.levels() {
            rows.push(compare_one(
                codec,
                level,
                corpus.name(),
                &input,
                &input_path,
                iterations,
                &mut scratch,
            ));
        }
    }
    rows
}

/// Markdown table for the comparison rows.
#[must_use]
pub fn comparison_markdown(rows: &[ComparisonResult]) -> String {
    let mut out = String::from(
        "| codec | level | ours ratio | ref ratio | delta | ours enc MiB/s | ref enc MiB/s | ours dec MiB/s | ref dec MiB/s | reference | note |\n",
    );
    out.push_str("|---|---:|---:|---:|---:|---:|---:|---:|---:|---|---|\n");
    for r in rows {
        let ours = format!("{:.4}", r.ours_ratio);
        let (reference, ref_ratio, delta, ref_enc, ref_dec) =
            match (&r.ref_ratio, &r.ref_encode_mib_s, &r.ref_decode_mib_s) {
                (Some(rr), Some(re), Some(rd)) => {
                    let delta = if *rr > 0.0 {
                        format!("{:+.2}%", (r.ours_ratio - rr) / rr * 100.0)
                    } else {
                        "-".to_string()
                    };
                    (
                        r.reference.clone(),
                        format!("{rr:.4}"),
                        delta,
                        format!("{re:.1}"),
                        format!("{rd:.1}"),
                    )
                }
                _ => (
                    if r.reference.is_empty() {
                        "—".to_string()
                    } else {
                        r.reference.clone()
                    },
                    "—".to_string(),
                    "—".to_string(),
                    "—".to_string(),
                    "—".to_string(),
                ),
            };
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | {:.1} | {} | {:.1} | {} | {} | {} |\n",
            r.codec,
            r.level,
            ours,
            ref_ratio,
            delta,
            r.ours_encode_mib_s,
            ref_enc,
            r.ours_decode_mib_s,
            ref_dec,
            reference,
            r.note
        ));
    }
    out
}

/// CSV for the comparison rows.
#[must_use]
pub fn comparison_csv(rows: &[ComparisonResult]) -> String {
    let mut out = String::from(
        "codec,level,corpus,reference,input_bytes,ours_bytes,ref_bytes,ours_ratio,ref_ratio,\
         ours_encode_mib_s,ours_decode_mib_s,ref_encode_mib_s,ref_decode_mib_s,\
         deterministic,roundtrip_ok,ref_roundtrip_ok,error\n",
    );
    for r in rows {
        let opt_num = |v: Option<f64>| v.map_or_else(|| "-".to_string(), |x| format!("{x:.4}"));
        out.push_str(&format!(
            "{},{},{},{},{},{},{},{:.6},{},{:.2},{:.2},{},{},{},{},{},\"{}\"\n",
            r.codec,
            r.level,
            r.corpus,
            r.reference,
            r.input_bytes,
            r.ours_bytes,
            r.ref_bytes
                .map_or_else(|| "-".to_string(), |v| v.to_string()),
            r.ours_ratio,
            opt_num(r.ref_ratio),
            r.ours_encode_mib_s,
            r.ours_decode_mib_s,
            opt_num(r.ref_encode_mib_s),
            opt_num(r.ref_decode_mib_s),
            r.deterministic,
            r.roundtrip_ok,
            r.ref_roundtrip_ok
                .map_or_else(|| "-".to_string(), |v| v.to_string()),
            r.error.replace('"', "'"),
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::corpus::CorpusFile;
    use omnizip::zstd::ZstdCodec;

    #[test]
    fn comparison_runs_ours_and_skips_missing_reference() {
        let input = b"hello hello hello hello hello hello hello".repeat(50);
        let corpus = Corpus::new("tiny", vec![CorpusFile::in_memory("a.bin", input.clone())]);
        let codecs = vec![BenchCodec::new("zstd", Box::new(ZstdCodec), vec![3])];
        let rows = run_comparison(&codecs, &corpus, 1);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].codec, "zstd");
        assert!(rows[0].roundtrip_ok);
        assert!(rows[0].deterministic);
        assert!(rows[0].ours_bytes > 0);
        if let Some(reference) = reference_for("zstd") {
            assert!(reference.program.contains("zstd"));
        }
    }

    #[test]
    fn markdown_contains_row_headers() {
        let rows = vec![ComparisonResult {
            codec: "none".into(),
            level: 1,
            corpus: "c".into(),
            reference: String::new(),
            note: String::new(),
            input_bytes: 10,
            ours_bytes: 5,
            ref_bytes: None,
            ours_ratio: 0.5,
            ref_ratio: None,
            ours_encode_mib_s: 1.0,
            ours_decode_mib_s: 2.0,
            ref_encode_mib_s: None,
            ref_decode_mib_s: None,
            deterministic: true,
            roundtrip_ok: true,
            ref_roundtrip_ok: None,
            error: String::new(),
        }];
        let md = comparison_markdown(&rows);
        assert!(md.starts_with("| codec |"));
        assert!(md.contains("| none | 1 | 0.5000 |"));
    }
}
