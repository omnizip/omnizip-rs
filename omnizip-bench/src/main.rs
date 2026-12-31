//! CLI entry point for `omnizip-bench`.

use std::io::{self, Write};

use clap::{Parser, ValueEnum};
use omnizip_bench::{
    default_codecs, known_corpora, run_suite, synthetic, Corpus, CorpusFile, CsvReporter,
    JsonReporter, MarkdownReporter, Reporter,
};

#[derive(Debug, Clone, ValueEnum)]
enum Format {
    Csv,
    Json,
    Markdown,
}

#[derive(Debug, Parser)]
#[command(
    name = "omnizip-bench",
    about = "Benchmark omnizip-rs codecs on standard compression corpora."
)]
struct Args {
    /// Comma-separated codec names (default: all).
    #[arg(long, value_delimiter = ',')]
    codec: Option<Vec<String>>,

    /// Comma-separated compression levels (overrides each codec's defaults).
    #[arg(long, value_delimiter = ',')]
    level: Option<Vec<u8>>,

    /// Comma-separated corpus names from `known_corpora` (downloads on first use).
    #[arg(long, value_delimiter = ',')]
    corpus: Option<Vec<String>>,

    /// Use synthetic in-process corpora of this size (bytes), no network.
    /// Useful for CI smoke tests.
    #[arg(long, default_value = "0")]
    synthetic: usize,

    /// Select one synthetic corpus by name (use with --synthetic for the
    /// size; default 1 MiB). Names: zeros, random, text, mixed, llm-*.
    #[arg(long)]
    synthetic_name: Option<String>,

    /// In --compare mode, truncate the concatenated corpus input to the
    /// first N bytes (for very slow codecs or aligned pixel inputs).
    #[arg(long)]
    max_bytes: Option<usize>,

    /// Iterations per case (best-of is reported). Default 3.
    #[arg(long, default_value_t = 3)]
    iterations: u32,

    /// Output format.
    #[arg(long, value_enum, default_value_t = Format::Markdown)]
    format: Format,

    /// List known corpora and exit.
    #[arg(long)]
    list_corpora: bool,

    /// List known codecs and exit.
    #[arg(long)]
    list_codecs: bool,

    /// Run the archive-level benchmark suite (create + extract per
    /// format, with the determinism double-run check).
    #[arg(long)]
    archives: bool,

    /// Compare archive create/extract with libarchive (bsdtar) and 7zz.
    #[arg(long)]
    compare_archives: bool,

    /// Formats for --compare-archives (default: tar,tar.gz,zip,7z).
    #[arg(long, value_delimiter = ',')]
    archive_format: Option<Vec<String>>,

    /// Measure one-shot vs streaming gzip peak RSS across input sizes.
    #[arg(long)]
    memory_scaling: bool,

    /// Input sizes in MiB for --memory-scaling (default: 1,16,64).
    #[arg(long, value_delimiter = ',')]
    memory_sizes: Option<Vec<u64>>,

    /// Internal worker mode used for child-process RSS measurement.
    #[arg(long, hide = true)]
    archive_worker: bool,

    /// Internal worker mode for memory-scaling child processes.
    #[arg(long, hide = true)]
    memory_worker: bool,

    /// Arguments for the internal worker modes.
    #[arg(hide = true, value_name = "ARG")]
    worker_args: Vec<String>,

    /// Compare each codec against its reference CLI (xz, zstd, brotli,
    /// gzip, bzip2, lz4, 7zz, ...) with the corpus concatenated into one
    /// stream. Codecs without a reference CLI still report their row.
    #[arg(long)]
    compare: bool,

    /// Diff two benchmark JSON outputs (positional args after `--`).
    /// Usage: omnizip-bench --diff -- baseline.json current.json
    #[arg(long)]
    diff: bool,
}

fn run_diff(files: &[String]) -> i32 {
    if files.len() != 2 {
        eprintln!("usage: omnizip-bench --diff -- <baseline.json> <current.json>");
        return 1;
    }
    let baseline_text = match std::fs::read_to_string(&files[0]) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("read {}: {e}", files[0]);
            return 2;
        }
    };
    let current_text = match std::fs::read_to_string(&files[1]) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("read {}: {e}", files[1]);
            return 2;
        }
    };
    let baseline: serde_json::Value = match serde_json::from_str(&baseline_text) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("parse {}: {e}", files[0]);
            return 3;
        }
    };
    let current: serde_json::Value = match serde_json::from_str(&current_text) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("parse {}: {e}", files[1]);
            return 3;
        }
    };

    let baseline_results = baseline.get("results").and_then(|v| v.as_array());
    let current_results = current.get("results").and_then(|v| v.as_array());
    let (Some(baseline_results), Some(current_results)) = (baseline_results, current_results)
    else {
        eprintln!("missing 'results' array in one of the files");
        return 4;
    };

    // Build a map: case_key -> compressed_bytes from baseline.
    let mut baseline_map: std::collections::HashMap<String, u64> = std::collections::HashMap::new();
    for entry in baseline_results {
        let key = format!(
            "{}/{}/{}",
            entry.get("codec").and_then(|v| v.as_str()).unwrap_or("?"),
            entry.get("level").and_then(|v| v.as_i64()).unwrap_or(0),
            entry.get("file").and_then(|v| v.as_str()).unwrap_or("?"),
        );
        if let Some(b) = entry.get("compressed_bytes").and_then(|v| v.as_u64()) {
            baseline_map.insert(key, b);
        }
    }

    let mut regressions = 0;
    let mut improvements = 0;
    println!(
        "{:<50} {:>15} {:>15} {:>10}",
        "case", "baseline", "current", "delta%"
    );
    println!("{}", "-".repeat(95));
    for entry in current_results {
        let key = format!(
            "{}/{}/{}",
            entry.get("codec").and_then(|v| v.as_str()).unwrap_or("?"),
            entry.get("level").and_then(|v| v.as_i64()).unwrap_or(0),
            entry.get("file").and_then(|v| v.as_str()).unwrap_or("?"),
        );
        let Some(current_bytes) = entry.get("compressed_bytes").and_then(|v| v.as_u64()) else {
            continue;
        };
        let baseline_bytes = match baseline_map.get(&key) {
            Some(&b) => b,
            None => {
                println!("{key:<50}     unknown     {current_bytes:>13} NEW");
                continue;
            }
        };
        let delta_pct =
            (current_bytes as f64 - baseline_bytes as f64) / baseline_bytes as f64 * 100.0;
        let marker = if delta_pct > 1.0 {
            regressions += 1;
            "REGRESSION"
        } else if delta_pct < -1.0 {
            improvements += 1;
            "improved"
        } else {
            ""
        };
        println!("{key:<50} {baseline_bytes:>15} {current_bytes:>15} {delta_pct:>+8.2}% {marker}");
    }

    eprintln!("\n{improvements} improvement(s), {regressions} regression(s)");
    if regressions > 0 {
        5
    } else {
        0
    }
}

fn print_archive_rows(rows: &[omnizip_bench::archive_compare::ArchiveCompareRow], format: &Format) {
    match format {
        Format::Json => {
            println!(
                "{}",
                serde_json::to_string_pretty(rows)
                    .unwrap_or_else(|e| format!("{{\"error\": \"{e}\"}}"))
            );
        }
        _ => {
            println!(
                "{:<8} {:<20} {:<7} {:>10} {:>10} {:>9} {:>9} {:>8} {:>6}",
                "FORMAT", "TOOL", "MODE", "INPUT", "OUTPUT", "MiB/s", "RSS KiB", "DET", "OK"
            );
            for r in rows {
                if !r.error.is_empty() {
                    println!(
                        "{:<8} {:<20} {:<7} ERROR: {}",
                        r.format, r.tool, r.mode, r.error
                    );
                    continue;
                }
                println!(
                    "{:<8} {:<20} {:<7} {:>10} {:>10} {:>9.1} {:>9} {:>8} {:>6}",
                    r.format,
                    r.tool,
                    r.mode,
                    r.input_bytes,
                    r.output_bytes
                        .map_or_else(|| "-".to_string(), |v| v.to_string()),
                    r.mib_s,
                    r.peak_rss_kb
                        .map_or_else(|| "-".to_string(), |v| v.to_string()),
                    r.deterministic
                        .map_or_else(|| "-".to_string(), |v| v.to_string()),
                    r.roundtrip_ok
                        .map_or_else(|| "-".to_string(), |v| v.to_string()),
                );
            }
        }
    }
}

fn print_memory_rows(rows: &[omnizip_bench::archive_compare::MemoryRow], format: &Format) {
    match format {
        Format::Json => {
            println!(
                "{}",
                serde_json::to_string_pretty(rows)
                    .unwrap_or_else(|e| format!("{{\"error\": \"{e}\"}}"))
            );
        }
        _ => {
            println!(
                "{:<18} {:>8} {:>10} {:>9} {:>9}",
                "OPERATION", "MiB", "ms", "MiB/s", "RSS KiB"
            );
            for r in rows {
                println!(
                    "{:<18} {:>8} {:>10.1} {:>9.1} {}",
                    r.operation,
                    r.input_mib,
                    r.wall_ms,
                    r.mib_s,
                    r.peak_rss_kb
                        .map_or_else(|| r.note.clone(), |v| v.to_string()),
                );
            }
        }
    }
}

fn main() {
    let args = Args::parse();

    if args.archive_worker {
        if args.worker_args.len() != 4 {
            eprintln!("archive worker expects: <format> <mode> <input> <output>");
            std::process::exit(2);
        }
        let result = omnizip_bench::archive_compare::run_archive_worker(
            &args.worker_args[0],
            &args.worker_args[1],
            std::path::Path::new(&args.worker_args[2]),
            std::path::Path::new(&args.worker_args[3]),
        );
        if let Err(e) = result {
            eprintln!("archive worker error: {e}");
            std::process::exit(1);
        }
        return;
    }

    if args.memory_worker {
        if args.worker_args.len() != 2 {
            eprintln!("memory worker expects: <operation> <bytes>");
            std::process::exit(2);
        }
        let bytes: usize = args.worker_args[1].parse().unwrap_or(0);
        if let Err(e) =
            omnizip_bench::archive_compare::run_memory_worker(&args.worker_args[0], bytes)
        {
            eprintln!("memory worker error: {e}");
            std::process::exit(1);
        }
        return;
    }

    if args.compare_archives {
        let formats = args
            .archive_format
            .unwrap_or_else(|| vec!["tar".into(), "tar.gz".into(), "zip".into(), "7z".into()]);
        let rows = omnizip_bench::archive_compare::run_archive_compare(&formats, args.iterations);
        print_archive_rows(&rows, &args.format);
        return;
    }

    if args.memory_scaling {
        let sizes = args.memory_sizes.unwrap_or_else(|| vec![1, 16, 64]);
        let rows = omnizip_bench::archive_compare::run_memory_scaling(&sizes, args.iterations);
        print_memory_rows(&rows, &args.format);
        return;
    }

    if args.diff {
        let files: Vec<String> = std::env::args().skip(2).collect();
        std::process::exit(run_diff(&files));
    }

    if args.list_corpora {
        for c in known_corpora() {
            println!(
                "{:<12} {:>10} MB  {}",
                c.name,
                c.approx_size / 1_000_000,
                c.description
            );
        }
        return;
    }

    if args.list_codecs {
        for c in default_codecs() {
            println!("{:<10} levels {:?}", c.name(), c.levels());
        }
        return;
    }

    if args.archives {
        omnizip_bench::archives::run();
        return;
    }

    let codecs: Vec<_> = default_codecs()
        .into_iter()
        .filter(|c| match &args.codec {
            None => true,
            Some(names) => names.iter().any(|n| n == c.name()),
        })
        .map(|c| match &args.level {
            None => c,
            Some(levels) => c.with_levels(levels.clone()),
        })
        .collect();

    if codecs.is_empty() {
        eprintln!("[bench] no codecs matched; nothing to do");
        std::process::exit(1);
    }

    let corpora: Vec<Corpus> = if let Some(name) = &args.synthetic_name {
        let size = if args.synthetic > 0 {
            args.synthetic
        } else {
            1_048_576
        };
        match synthetic::by_name(name, size) {
            Ok(corpus) => vec![corpus],
            Err(e) => {
                eprintln!("[bench] synthetic corpus error: {e}");
                std::process::exit(2);
            }
        }
    } else if args.synthetic > 0 {
        synthetic::all(args.synthetic)
    } else {
        let names = args
            .corpus
            .clone()
            .unwrap_or_else(|| vec!["calgary".to_string()]);
        names
            .iter()
            .map(|n| omnizip_bench::corpus::load(n))
            .collect::<Result<Vec<_>, _>>()
            .unwrap_or_else(|e| {
                eprintln!("[bench] corpus load failed: {e}");
                std::process::exit(2);
            })
    };

    if args.compare {
        let mut rows = Vec::new();
        for corpus in &corpora {
            let corpus = match args.max_bytes {
                Some(limit) => {
                    let mut bytes = Vec::new();
                    for file in corpus.files() {
                        bytes.extend_from_slice(file.content());
                    }
                    bytes.truncate(limit);
                    Corpus::new(
                        format!("{}-first-{limit}", corpus.name()),
                        vec![CorpusFile::in_memory("prefix.bin", bytes)],
                    )
                }
                None => corpus.clone(),
            };
            eprintln!(
                "[bench] comparing {} codec(s) against reference CLIs on {} ({} files, {} bytes)",
                codecs.len(),
                corpus.name(),
                corpus.files().len(),
                corpus.total_size()
            );
            rows.extend(omnizip_bench::run_comparison(
                &codecs,
                &corpus,
                args.iterations,
            ));
        }
        let report = match args.format {
            Format::Csv => omnizip_bench::comparison_csv(&rows),
            Format::Json => serde_json::to_string_pretty(&rows)
                .unwrap_or_else(|e| format!("{{\"error\": \"{e}\"}}")),
            Format::Markdown => omnizip_bench::comparison_markdown(&rows),
        };
        print!("{report}");
        return;
    }

    let mut all_results = Vec::new();
    for corpus in &corpora {
        eprintln!(
            "[bench] running {} codec(s) on {} ({} files, {} bytes)",
            codecs.len(),
            corpus.name(),
            corpus.files().len(),
            corpus.total_size()
        );
        all_results.extend(run_suite(&codecs, corpus, args.iterations));
    }

    let reporter: Box<dyn Reporter> = match args.format {
        Format::Csv => Box::new(CsvReporter),
        Format::Json => Box::new(JsonReporter),
        Format::Markdown => Box::new(MarkdownReporter),
    };
    let stdout = io::stdout();
    let mut handle = stdout.lock();
    let _ = handle.write_all(reporter.report(&all_results).as_bytes());

    let failed = all_results
        .iter()
        .filter(|r| !r.error.is_empty() && !r.error.contains("level out of range"))
        .count();
    if failed > 0 {
        eprintln!(
            "[bench] WARNING: {failed} cases failed (non-deterministic or round-trip mismatch)"
        );
        std::process::exit(3);
    }
}
