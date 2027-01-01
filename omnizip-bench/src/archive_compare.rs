//! Archive-level competitor comparison and memory-scaling benchmarks.
//!
//! Measures create and extract operations for TAR, TAR.GZ, ZIP and 7z
//! against `bsdtar` (libarchive) and `7zz` where available, and measures
//! peak RSS while scaling gzip one-shot vs streaming compression.
//!
//! All operations run in child processes so peak RSS can be read by the
//! platform `time` tool without unsafe code in this crate. Memory numbers
//! are platform-reported peak RSS (kibibytes); where `time` is absent the
//! field is `null` rather than guessed.

#![forbid(unsafe_code)]
#![allow(clippy::pedantic)]

use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::fs;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

static SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ArchiveCompareRow {
    pub format: String,
    pub tool: String,
    pub mode: String,
    pub input_bytes: u64,
    pub output_bytes: Option<u64>,
    pub wall_ms: f64,
    pub mib_s: f64,
    pub peak_rss_kb: Option<u64>,
    pub deterministic: Option<bool>,
    pub roundtrip_ok: Option<bool>,
    pub note: String,
    pub error: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MemoryRow {
    pub operation: String,
    pub input_mib: u64,
    pub input_bytes: u64,
    pub wall_ms: f64,
    pub mib_s: f64,
    pub peak_rss_kb: Option<u64>,
    pub note: String,
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Result<Self, String> {
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("{prefix}-{}-{seq}", std::process::id()));
        fs::create_dir_all(&path).map_err(|e| format!("mkdir {}: {e}", path.display()))?;
        Ok(Self(path))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Deterministic ~4 MiB mixed tree shared by the archive comparison.
pub fn tree_files() -> Vec<(String, Vec<u8>)> {
    let mut readme = Vec::with_capacity(384 * 1024);
    while readme.len() < 384 * 1024 {
        readme.extend_from_slice(b"archive benchmark payload line with mixed content 0123456789\n");
    }
    let mut log = Vec::with_capacity(2 * 1024 * 1024);
    let mut i = 0u32;
    while log.len() < 2 * 1024 * 1024 {
        log.extend_from_slice(
            format!(
                "2026-12-31T12:00:{:02}Z worker={} status=ok bytes={}\n",
                i % 60,
                i % 17,
                4096 + (i % 997)
            )
            .as_bytes(),
        );
        i += 1;
    }
    let pattern: Vec<u8> = (0u32..512 * 1024)
        .map(|i| ((i.wrapping_mul(31).wrapping_add(7)) % 251) as u8)
        .collect();
    vec![
        ("docs/readme.txt".to_string(), readme),
        ("logs/app.log".to_string(), log),
        ("data/pattern.bin".to_string(), pattern),
        ("data/cluster.bin".to_string(), vec![0xA5; 1024 * 1024]),
    ]
}

fn materialize_input(dir: &Path) -> Result<u64, String> {
    let mut total = 0u64;
    for (name, data) in tree_files() {
        let path = dir.join(&name);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
        }
        fs::write(&path, &data).map_err(|e| format!("write {}: {e}", path.display()))?;
        total += data.len() as u64;
    }
    Ok(total)
}

fn collect_dir(dir: &Path) -> Result<Vec<(String, Vec<u8>)>, String> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<(String, Vec<u8>)>) -> Result<(), String> {
        let mut entries: Vec<_> = fs::read_dir(dir)
            .map_err(|e| format!("read_dir {}: {e}", dir.display()))?
            .filter_map(Result::ok)
            .collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let path = entry.path();
            if path.is_dir() {
                walk(base, &path, out)?;
            } else if path.is_file() {
                let rel = path
                    .strip_prefix(base)
                    .map_err(|e| e.to_string())?
                    .to_string_lossy()
                    .replace('\\', "/");
                let data = fs::read(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
                out.push((rel, data));
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out)?;
    Ok(out)
}

fn dir_size(dir: &Path) -> u64 {
    fn walk(dir: &Path, total: &mut u64) {
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.filter_map(Result::ok) {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, total);
                } else if let Ok(meta) = path.metadata() {
                    *total += meta.len();
                }
            }
        }
    }
    let mut total = 0;
    walk(dir, &mut total);
    total
}

fn archive_rel_path(name: &str) -> Result<String, String> {
    let rel = name
        .trim_start_matches("./")
        .trim_start_matches('/')
        .replace('\\', "/");
    if rel.is_empty() || rel.split('/').any(|p| p == "..") {
        return Err(format!("unsafe entry path: {name}"));
    }
    Ok(rel)
}

fn create_entry_parent(path: &Path) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    Ok(())
}

fn extract_tar_stream<R: std::io::Read>(
    mut reader: omnizip::tar::TarStreamReader<R>,
    out_dir: &Path,
) -> Result<(), String> {
    use omnizip::archive_core::EntryKind;
    while let Some(entry) = reader.next_entry().map_err(|e| format!("tar entry: {e}"))? {
        if matches!(entry.kind, EntryKind::Directory) {
            continue;
        }
        let rel = archive_rel_path(&entry.name)?;
        let path = out_dir.join(&rel);
        create_entry_parent(&path)?;
        let file =
            fs::File::create(&path).map_err(|e| format!("create {}: {e}", path.display()))?;
        let mut writer = BufWriter::new(file);
        std::io::copy(&mut reader, &mut writer)
            .map_err(|e| format!("extract {}: {e}", entry.name))?;
        writer
            .flush()
            .map_err(|e| format!("flush {}: {e}", path.display()))?;
    }
    Ok(())
}

/// Stream one archive straight from disk to the output directory with
/// bounded memory: TAR uses `TarStreamReader`, TAR.GZ wraps the same
/// reader over the incremental gzip decoder, ZIP uses
/// `ZipStreamReader::open_entry`. No whole-archive or whole-entry
/// buffers are materialized, matching bsdtar's streaming profile.
fn extract_archive_streaming(format: &str, input: &Path, out_dir: &Path) -> Result<(), String> {
    use omnizip::archive_core::EntryKind;
    match format {
        "tar" => {
            let reader: omnizip::tar::TarStreamReader<std::fs::File> =
                omnizip::tar::TarStreamReader::<std::fs::File>::open(input)
                    .map_err(|e| format!("tar open: {e}"))?;
            extract_tar_stream(reader, out_dir)
        }
        "tar.gz" => {
            let file =
                fs::File::open(input).map_err(|e| format!("gzip open {}: {e}", input.display()))?;
            let reader = omnizip::tar::TarStreamReader::new(
                omnizip::archive_core::formats::gzip::gzip_reader(file),
            );
            extract_tar_stream(reader, out_dir)
        }
        "zip" => {
            let mut reader = omnizip::zip::ZipStreamReader::<std::fs::File>::open(input)
                .map_err(|e| format!("zip open: {e}"))?;
            let entries = reader.entries();
            for (index, entry) in entries.iter().enumerate() {
                if matches!(entry.kind, EntryKind::Directory) {
                    continue;
                }
                let rel = archive_rel_path(&entry.name)?;
                let path = out_dir.join(&rel);
                create_entry_parent(&path)?;
                let mut stream = reader
                    .open_entry(index)
                    .map_err(|e| format!("zip open entry {}: {e}", entry.name))?;
                let file = fs::File::create(&path)
                    .map_err(|e| format!("create {}: {e}", path.display()))?;
                let mut writer = BufWriter::new(file);
                std::io::copy(&mut stream, &mut writer)
                    .map_err(|e| format!("extract {}: {e}", entry.name))?;
                writer
                    .flush()
                    .map_err(|e| format!("flush {}: {e}", path.display()))?;
            }
            Ok(())
        }
        _ => Err(format!("streaming extract unsupported for {format}")),
    }
}

fn extension(format: &str) -> &'static str {
    match format {
        "tar" => "tar",
        "tar.gz" => "tar.gz",
        "zip" => "zip",
        "7z" => "7z",
        _ => "bin",
    }
}

fn write_files_from_archive(format: &str, bytes: &[u8], out_dir: &Path) -> Result<(), String> {
    use omnizip::archive_core::ArchiveReader;
    let mut reader: Box<dyn ArchiveReader> = match format {
        "tar" => Box::new(
            omnizip::tar::TarReader::from_bytes(bytes).map_err(|e| format!("tar open: {e}"))?,
        ),
        "tar.gz" => {
            let tar = omnizip::archive_core::formats::gzip::decompress(bytes)
                .map_err(|e| format!("gzip decode: {e}"))?;
            Box::new(
                omnizip::tar::TarReader::from_bytes(&tar).map_err(|e| format!("tar open: {e}"))?,
            )
        }
        "zip" => Box::new(
            omnizip::zip::ZipReader::from_bytes(bytes).map_err(|e| format!("zip open: {e}"))?,
        ),
        "7z" => Box::new(
            omnizip::sevenzip::reader::SevenZipReader::from_bytes(bytes)
                .map_err(|e| format!("7z open: {e}"))?,
        ),
        _ => return Err(format!("unsupported format: {format}")),
    };
    let entries = reader.entries().map_err(|e| format!("entries: {e}"))?;
    for (index, entry) in entries.iter().enumerate() {
        if matches!(entry.kind, omnizip::archive_core::EntryKind::Directory) {
            continue;
        }
        let rel = entry
            .name
            .trim_start_matches("./")
            .trim_start_matches('/')
            .replace('\\', "/");
        if rel.is_empty() || rel.split('/').any(|p| p == "..") {
            return Err(format!("unsafe entry path: {}", entry.name));
        }
        let path = out_dir.join(&rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
        }
        let data = reader
            .read_entry(index)
            .map_err(|e| format!("read {}: {e}", entry.name))?;
        fs::write(&path, &data).map_err(|e| format!("write {}: {e}", path.display()))?;
    }
    Ok(())
}

/// Worker entry point for our in-process archive create/extract operations.
/// Runs inside a child process so the parent can measure peak RSS.
pub fn run_archive_worker(
    format: &str,
    mode: &str,
    input: &Path,
    output: &Path,
) -> Result<(), String> {
    use omnizip::archive_core::write_options::WriteOptions;
    use omnizip::archive_core::{ArchiveWriter, NewEntry};
    let opts = WriteOptions::deterministic().with_mtime(1_700_000_000);
    match mode {
        "create" => {
            let files = collect_dir(input)?;
            let bytes = match format {
                "tar" => {
                    let mut w = omnizip::tar::TarWriter::new();
                    for (name, data) in &files {
                        w.add_file(&NewEntry::file(name.clone(), &opts), data, &opts)
                            .map_err(|e| format!("tar add: {e}"))?;
                    }
                    w.finish_bytes().map_err(|e| format!("tar finish: {e}"))?
                }
                "tar.gz" => {
                    let mut w = omnizip::tar::TarWriter::new();
                    for (name, data) in &files {
                        w.add_file(&NewEntry::file(name.clone(), &opts), data, &opts)
                            .map_err(|e| format!("tar add: {e}"))?;
                    }
                    let tar = w.finish_bytes().map_err(|e| format!("tar finish: {e}"))?;
                    omnizip::archive_core::formats::gzip::compress(
                        &tar,
                        &omnizip::archive_core::formats::gzip::GzipOptions::default(),
                    )
                    .map_err(|e| format!("gzip: {e}"))?
                }
                "zip" => {
                    let mut w = omnizip::zip::ZipWriter::new();
                    for (name, data) in &files {
                        w.add_file(&NewEntry::file(name.clone(), &opts), data, &opts)
                            .map_err(|e| format!("zip add: {e}"))?;
                    }
                    w.finish_bytes().map_err(|e| format!("zip finish: {e}"))?
                }
                "7z" => {
                    let mut w = omnizip::sevenzip::writer::SevenZipWriter::new(
                        omnizip::sevenzip::writer::SevenZipMethod::Deflate,
                    );
                    for (name, data) in &files {
                        w.add_file(&NewEntry::file(name.clone(), &opts), data, &opts)
                            .map_err(|e| format!("7z add: {e}"))?;
                    }
                    w.finish_bytes(&opts)
                        .map_err(|e| format!("7z finish: {e}"))?
                }
                _ => return Err(format!("unsupported format: {format}")),
            };
            if let Some(parent) = output.parent() {
                fs::create_dir_all(parent).map_err(|e| format!("mkdir: {e}"))?;
            }
            fs::write(output, &bytes).map_err(|e| format!("write {}: {e}", output.display()))?;
            Ok(())
        }
        "extract" => {
            fs::create_dir_all(output).map_err(|e| format!("mkdir {}: {e}", output.display()))?;
            match format {
                "tar" | "tar.gz" | "zip" => extract_archive_streaming(format, input, output),
                _ => {
                    let bytes =
                        fs::read(input).map_err(|e| format!("read {}: {e}", input.display()))?;
                    write_files_from_archive(format, &bytes, output)
                }
            }
        }
        _ => Err(format!("unknown mode: {mode}")),
    }
}

/// Worker entry point for memory-scaling measurements.
pub fn run_memory_worker(kind: &str, bytes: usize) -> Result<u64, String> {
    use omnizip::archive_core::formats::gzip::{compress, GzipOptions, GzipStreamingEncoder};
    let total_out = match kind {
        "gzip-one-shot" => {
            let mut input = Vec::with_capacity(bytes);
            let chunk = [b'A', b'b', b'1', b'2', b'\n', 0x55, 0xAA, 0x00];
            while input.len() < bytes {
                let take = (bytes - input.len()).min(chunk.len());
                input.extend_from_slice(&chunk[..take]);
            }
            let out = compress(&input, &GzipOptions::default()).map_err(|e| e.to_string())?;
            out.len() as u64
        }
        "gzip-stream" => {
            let opts = GzipOptions::default();
            let mut encoder = GzipStreamingEncoder::new(&opts);
            let chunk: Vec<u8> = [b'A', b'b', b'1', b'2', b'\n', 0x55, 0xAA, 0x00]
                .iter()
                .cloned()
                .cycle()
                .take(64 * 1024)
                .collect();
            let mut total_out = 0u64;
            let mut remaining = bytes;
            while remaining > 0 {
                let take = remaining.min(chunk.len());
                total_out += encoder.write(&chunk[..take]).len() as u64;
                remaining -= take;
            }
            total_out += encoder.finish().map_err(|e| e.to_string())?.len() as u64;
            total_out
        }
        _ => return Err(format!("unknown memory operation: {kind}")),
    };
    std::hint::black_box(total_out);
    Ok(total_out)
}

struct Measured {
    wall_ms: f64,
    peak_rss_kb: Option<u64>,
}

fn parse_time_output(text: &str) -> Option<u64> {
    for line in text.lines() {
        let lower = line.to_ascii_lowercase();
        if lower.contains("maximum resident set size") {
            let value: u64 = line
                .split_whitespace()
                .find_map(|tok| tok.parse::<u64>().ok())?;
            if lower.contains("(kbytes)") || lower.contains("kbytes") {
                return Some(value);
            }
            // macOS reports bytes.
            return Some(value / 1024);
        }
    }
    None
}

fn time_wrapper() -> Option<(&'static str, &'static str, bool)> {
    if !Path::new("/usr/bin/time").exists() {
        return None;
    }
    if cfg!(target_os = "macos") {
        Some(("/usr/bin/time", "-l", true))
    } else if cfg!(target_os = "linux") {
        Some(("/usr/bin/time", "-v", false))
    } else {
        None
    }
}

fn measure_invocation(
    program: &Path,
    args: &[OsString],
    cwd: Option<&Path>,
    iterations: u32,
) -> Result<Measured, String> {
    let iterations = iterations.max(1);
    let mut best: Option<Measured> = None;
    for _ in 0..iterations {
        let start = Instant::now();
        let peak = if let Some((time_bin, flag, _macos)) = time_wrapper() {
            let tmp = TempDir::new("omnizip-bench-time")?;
            let out_file = tmp.0.join("time.txt");
            let mut cmd = Command::new(time_bin);
            cmd.arg(flag).arg("-o").arg(&out_file).arg(program);
            for arg in args {
                cmd.arg(arg);
            }
            if let Some(dir) = cwd {
                cmd.current_dir(dir);
            }
            let output = cmd
                .output()
                .map_err(|e| format!("spawn {}: {e}", program.display()))?;
            if !output.status.success() {
                return Err(format!(
                    "{} failed: {}",
                    program.display(),
                    String::from_utf8_lossy(&output.stderr).trim()
                ));
            }
            let text = fs::read_to_string(&out_file).unwrap_or_default();
            parse_time_output(&text)
        } else {
            let mut cmd = Command::new(program);
            for arg in args {
                cmd.arg(arg);
            }
            if let Some(dir) = cwd {
                cmd.current_dir(dir);
            }
            let output = cmd
                .output()
                .map_err(|e| format!("spawn {}: {e}", program.display()))?;
            if !output.status.success() {
                return Err(format!(
                    "{} failed: {}",
                    program.display(),
                    String::from_utf8_lossy(&output.stderr).trim()
                ));
            }
            None
        };
        let wall_ms = start.elapsed().as_secs_f64() * 1000.0;
        let measured = Measured {
            wall_ms,
            peak_rss_kb: peak,
        };
        if best.as_ref().is_none_or(|b| measured.wall_ms < b.wall_ms) {
            best = Some(measured);
        }
    }
    best.ok_or_else(|| "no iterations".to_string())
}

fn have_tool(tool: &str) -> bool {
    let mut cmd = Command::new(tool);
    if tool == "7zz" {
        cmd.arg("i");
    } else {
        cmd.arg("--version");
    }
    cmd.output().map(|o| o.status.success()).unwrap_or(false)
}

fn self_exe() -> Result<PathBuf, String> {
    std::env::current_exe().map_err(|e| format!("current_exe: {e}"))
}

fn row_error(
    format: &str,
    tool: &str,
    mode: &str,
    input_bytes: u64,
    error: String,
) -> ArchiveCompareRow {
    ArchiveCompareRow {
        format: format.to_string(),
        tool: tool.to_string(),
        mode: mode.to_string(),
        input_bytes,
        output_bytes: None,
        wall_ms: 0.0,
        mib_s: 0.0,
        peak_rss_kb: None,
        deterministic: None,
        roundtrip_ok: None,
        note: String::new(),
        error,
    }
}

fn make_row(
    format: &str,
    tool: &str,
    mode: &str,
    input_bytes: u64,
    output_bytes: Option<u64>,
    measured: &Measured,
    deterministic: Option<bool>,
    roundtrip_ok: Option<bool>,
    note: &str,
) -> ArchiveCompareRow {
    let mib = input_bytes as f64 / 1_048_576.0;
    let mib_s = if measured.wall_ms > 0.0 {
        mib / (measured.wall_ms / 1000.0)
    } else {
        0.0
    };
    ArchiveCompareRow {
        format: format.to_string(),
        tool: tool.to_string(),
        mode: mode.to_string(),
        input_bytes,
        output_bytes,
        wall_ms: measured.wall_ms,
        mib_s,
        peak_rss_kb: measured.peak_rss_kb,
        deterministic,
        roundtrip_ok,
        note: note.to_string(),
        error: String::new(),
    }
}

/// Compare archive create/extract operations with libarchive (`bsdtar`)
/// and `7zz` where installed.
pub fn run_archive_compare(formats: &[String], iterations: u32) -> Vec<ArchiveCompareRow> {
    let mut rows = Vec::new();
    let Ok(work) = TempDir::new("omnizip-bench-archive") else {
        return rows;
    };
    let input_dir = work.0.join("input");
    if let Err(e) = fs::create_dir_all(&input_dir) {
        rows.push(row_error("*", "omnizip", "setup", 0, format!("mkdir: {e}")));
        return rows;
    }
    let input_bytes = match materialize_input(&input_dir) {
        Ok(n) => n,
        Err(e) => {
            rows.push(row_error("*", "omnizip", "setup", 0, e));
            return rows;
        }
    };
    let exe = match self_exe() {
        Ok(p) => p,
        Err(e) => {
            rows.push(row_error("*", "omnizip", "setup", 0, e));
            return rows;
        }
    };
    let bsdtar = have_tool("bsdtar");
    let sevenzip = have_tool("7zz");
    let note = "external archive rows include CLI process startup; ours runs in a child process for RSS measurement";

    for format in formats {
        let ext = extension(format);
        // Ours: create + deterministic double-create + extract.
        let ours_out = work
            .0
            .join(format!("ours-{}.{}", format.replace('.', "-"), ext));
        let args: Vec<OsString> = vec![
            "--archive-worker".into(),
            format.into(),
            "create".into(),
            input_dir.clone().into_os_string(),
            ours_out.clone().into_os_string(),
        ];
        match measure_invocation(&exe, &args, None, iterations) {
            Ok(m) => {
                let size = fs::metadata(&ours_out).ok().map(|m| m.len());
                let second = work.0.join(format!("ours-determinism.{ext}"));
                let args2: Vec<OsString> = vec![
                    "--archive-worker".into(),
                    format.into(),
                    "create".into(),
                    input_dir.clone().into_os_string(),
                    second.clone().into_os_string(),
                ];
                let deterministic = measure_invocation(&exe, &args2, None, 1)
                    .ok()
                    .and_then(|_| fs::read(&ours_out).ok().zip(fs::read(&second).ok()))
                    .map(|(a, b)| a == b);
                let out_dir = work
                    .0
                    .join(format!("ours-extract-{}", format.replace('.', "-")));
                let extract_args: Vec<OsString> = vec![
                    "--archive-worker".into(),
                    format.into(),
                    "extract".into(),
                    ours_out.clone().into_os_string(),
                    out_dir.clone().into_os_string(),
                ];
                match measure_invocation(&exe, &extract_args, None, iterations) {
                    Ok(m_extract) => {
                        let rt = dir_size(&out_dir) == input_bytes;
                        rows.push(make_row(
                            format,
                            "omnizip",
                            "create",
                            input_bytes,
                            size,
                            &m,
                            deterministic,
                            None,
                            note,
                        ));
                        rows.push(make_row(
                            format,
                            "omnizip",
                            "extract",
                            input_bytes,
                            None,
                            &m_extract,
                            None,
                            Some(rt),
                            note,
                        ));
                    }
                    Err(e) => {
                        rows.push(make_row(
                            format,
                            "omnizip",
                            "create",
                            input_bytes,
                            size,
                            &m,
                            deterministic,
                            None,
                            note,
                        ));
                        rows.push(row_error(format, "omnizip", "extract", input_bytes, e));
                    }
                }
            }
            Err(e) => {
                rows.push(row_error(
                    format,
                    "omnizip",
                    "create",
                    input_bytes,
                    e.clone(),
                ));
                rows.push(row_error(format, "omnizip", "extract", input_bytes, e));
            }
        }

        // bsdtar (libarchive): tar, tar.gz, zip.
        if matches!(format.as_str(), "tar" | "tar.gz" | "zip") {
            if bsdtar {
                let out = work
                    .0
                    .join(format!("bsdtar-{}.{}", format.replace('.', "-"), ext));
                let create_args: Vec<OsString> = if format == "tar.gz" {
                    vec!["-czf".into(), out.clone().into_os_string(), ".".into()]
                } else if format == "zip" {
                    vec![
                        "-a".into(),
                        "-cf".into(),
                        out.clone().into_os_string(),
                        ".".into(),
                    ]
                } else {
                    vec!["-cf".into(), out.clone().into_os_string(), ".".into()]
                };
                match measure_invocation(
                    Path::new("bsdtar"),
                    &create_args,
                    Some(&input_dir),
                    iterations,
                ) {
                    Ok(m) => {
                        let size = fs::metadata(&out).ok().map(|x| x.len());
                        let out_dir = work
                            .0
                            .join(format!("bsdtar-extract-{}", format.replace('.', "-")));
                        let _ = fs::create_dir_all(&out_dir);
                        let extract_args: Vec<OsString> = vec![
                            "-xf".into(),
                            out.clone().into_os_string(),
                            "-C".into(),
                            out_dir.clone().into_os_string(),
                        ];
                        let (extract_res, rt) = match measure_invocation(
                            Path::new("bsdtar"),
                            &extract_args,
                            None,
                            iterations,
                        ) {
                            Ok(me) => (Ok(me), Some(dir_size(&out_dir) == input_bytes)),
                            Err(e) => (Err(e), None),
                        };
                        rows.push(make_row(
                            format,
                            "bsdtar (libarchive)",
                            "create",
                            input_bytes,
                            size,
                            &m,
                            None,
                            None,
                            note,
                        ));
                        match extract_res {
                            Ok(me) => rows.push(make_row(
                                format,
                                "bsdtar (libarchive)",
                                "extract",
                                input_bytes,
                                None,
                                &me,
                                None,
                                rt,
                                note,
                            )),
                            Err(e) => rows.push(row_error(
                                format,
                                "bsdtar (libarchive)",
                                "extract",
                                input_bytes,
                                e,
                            )),
                        }
                    }
                    Err(e) => {
                        rows.push(row_error(
                            format,
                            "bsdtar (libarchive)",
                            "create",
                            input_bytes,
                            e.clone(),
                        ));
                        rows.push(row_error(
                            format,
                            "bsdtar (libarchive)",
                            "extract",
                            input_bytes,
                            e,
                        ));
                    }
                }
            } else {
                rows.push(row_error(
                    format,
                    "bsdtar (libarchive)",
                    "create",
                    input_bytes,
                    "bsdtar not found".into(),
                ));
                rows.push(row_error(
                    format,
                    "bsdtar (libarchive)",
                    "extract",
                    input_bytes,
                    "bsdtar not found".into(),
                ));
            }
        }

        // 7zz: zip and 7z.
        if matches!(format.as_str(), "zip" | "7z") {
            if sevenzip {
                let out = work
                    .0
                    .join(format!("7zz-{}.{}", format.replace('.', "-"), ext));
                let type_arg = if format == "zip" { "-tzip" } else { "-t7z" };
                let mut create_args: Vec<OsString> =
                    vec!["a".into(), type_arg.into(), "-mx=6".into()];
                if format == "7z" {
                    create_args.push("-m0=Deflate".into());
                }
                create_args.push(out.clone().into_os_string());
                create_args.push(".".into());
                match measure_invocation(
                    Path::new("7zz"),
                    &create_args,
                    Some(&input_dir),
                    iterations,
                ) {
                    Ok(m) => {
                        let size = fs::metadata(&out).ok().map(|x| x.len());
                        let out_dir = work
                            .0
                            .join(format!("7zz-extract-{}", format.replace('.', "-")));
                        let _ = fs::create_dir_all(&out_dir);
                        let extract_args: Vec<OsString> = vec![
                            "x".into(),
                            "-y".into(),
                            format!("-o{}", out_dir.display()).into(),
                            out.clone().into_os_string(),
                        ];
                        let (extract_res, rt) = match measure_invocation(
                            Path::new("7zz"),
                            &extract_args,
                            None,
                            iterations,
                        ) {
                            Ok(me) => (Ok(me), Some(dir_size(&out_dir) == input_bytes)),
                            Err(e) => (Err(e), None),
                        };
                        rows.push(make_row(
                            format,
                            "7zz",
                            "create",
                            input_bytes,
                            size,
                            &m,
                            None,
                            None,
                            note,
                        ));
                        match extract_res {
                            Ok(me) => rows.push(make_row(
                                format,
                                "7zz",
                                "extract",
                                input_bytes,
                                None,
                                &me,
                                None,
                                rt,
                                note,
                            )),
                            Err(e) => {
                                rows.push(row_error(format, "7zz", "extract", input_bytes, e))
                            }
                        }
                    }
                    Err(e) => {
                        rows.push(row_error(format, "7zz", "create", input_bytes, e.clone()));
                        rows.push(row_error(format, "7zz", "extract", input_bytes, e));
                    }
                }
            } else {
                rows.push(row_error(
                    format,
                    "7zz",
                    "create",
                    input_bytes,
                    "7zz not found".into(),
                ));
                rows.push(row_error(
                    format,
                    "7zz",
                    "extract",
                    input_bytes,
                    "7zz not found".into(),
                ));
            }
        }
    }
    rows
}

/// Measure peak RSS for one-shot vs streaming gzip across input sizes.
pub fn run_memory_scaling(sizes_mib: &[u64], iterations: u32) -> Vec<MemoryRow> {
    let mut rows = Vec::new();
    let Ok(exe) = self_exe() else {
        return rows;
    };
    for &mib in sizes_mib {
        let bytes = mib * 1024 * 1024;
        for operation in ["gzip-one-shot", "gzip-stream"] {
            let args: Vec<OsString> = vec![
                "--memory-worker".into(),
                operation.into(),
                bytes.to_string().into(),
            ];
            match measure_invocation(&exe, &args, None, iterations) {
                Ok(m) => {
                    let input_bytes = bytes;
                    let mib_f = input_bytes as f64 / 1_048_576.0;
                    rows.push(MemoryRow {
                        operation: operation.to_string(),
                        input_mib: mib,
                        input_bytes,
                        wall_ms: m.wall_ms,
                        mib_s: if m.wall_ms > 0.0 {
                            mib_f / (m.wall_ms / 1000.0)
                        } else {
                            0.0
                        },
                        peak_rss_kb: m.peak_rss_kb,
                        note: if m.peak_rss_kb.is_none() {
                            "platform time tool unavailable".into()
                        } else {
                            String::new()
                        },
                    });
                }
                Err(e) => {
                    rows.push(MemoryRow {
                        operation: operation.to_string(),
                        input_mib: mib,
                        input_bytes: bytes,
                        wall_ms: 0.0,
                        mib_s: 0.0,
                        peak_rss_kb: None,
                        note: e,
                    });
                }
            }
        }
    }
    rows
}
