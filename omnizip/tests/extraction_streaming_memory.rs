#![cfg(all(feature = "extraction", not(target_arch = "wasm32")))]
//! Memory evidence for bounded streaming extraction.
//!
//! Builds a multi-megabyte TAR and TAR.GZ on disk *without* holding the
//! payload in the test process, extracts it through `extract_to_dir`,
//! and asserts that peak resident memory growth stays far below the
//! entry size. A non-streaming extractor that materialized the entry
//! would grow RSS by at least `SIZE` bytes.
//!
//! The numeric assertion runs on Linux (`/proc/self/status` `VmHWM`) and
//! macOS (`ps -o rss=` sampled in a background thread); other platforms
//! still run the extraction and byte checks without the RSS threshold.

use omnizip::archive_core::formats::gzip::{GzipOptions, GzipWriter};
use omnizip::extraction::{extract_to_dir, StreamFormat};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const SIZE: u64 = 32 << 20; // 32 MiB large entry
const PEAK_LIMIT_KB: u64 = 16 * 1024; // 16 MiB peak RSS growth allowed

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "omnizip-stream-mem-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn tar_header(name: &str, size: u64) -> [u8; 512] {
    let mut h = [0u8; 512];
    h[..name.len()].copy_from_slice(name.as_bytes());
    h[100..108].copy_from_slice(b"0000644\0");
    h[108..116].copy_from_slice(b"0000000\0");
    h[116..124].copy_from_slice(b"0000000\0");
    h[124..136].copy_from_slice(format!("{size:011o}\0").as_bytes());
    h[136..148].copy_from_slice(b"00000000000\0");
    h[148..156].copy_from_slice(b"        ");
    h[156] = b'0';
    let sum: u32 = h.iter().map(|&b| u32::from(b)).sum();
    h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    h
}

/// Stream one TAR archive with a single `size`-byte entry into `out`,
/// writing the body in small chunks from `block` (no big allocation).
fn write_tar_stream<W: Write>(
    out: &mut W,
    name: &str,
    size: u64,
    block: &[u8],
) -> std::io::Result<()> {
    out.write_all(&tar_header(name, size))?;
    let mut remaining = size;
    while remaining > 0 {
        let take = usize::try_from(remaining.min(block.len() as u64)).unwrap();
        out.write_all(&block[..take])?;
        remaining -= take as u64;
    }
    let rem = size % 512;
    if rem != 0 {
        out.write_all(&vec![0u8; (512 - rem) as usize])?;
    }
    out.write_all(&[0u8; 1024])?;
    Ok(())
}

fn pattern_block() -> [u8; 4096] {
    let mut block = [0u8; 4096];
    let mut state = 0x1234_5678u32;
    for b in &mut block {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        *b = (state >> 24) as u8;
    }
    block
}

fn verify_extracted(path: &Path, block: &[u8]) {
    let mut file = File::open(path).expect("open extracted");
    let len = file.metadata().expect("metadata").len();
    assert_eq!(len, SIZE, "extracted file length");
    let mid = (SIZE / 2 / block.len() as u64) * block.len() as u64;
    for offset in [0u64, mid, SIZE - block.len() as u64] {
        let mut got = vec![0u8; block.len()];
        file.seek(SeekFrom::Start(offset)).expect("seek");
        file.read_exact(&mut got).expect("read extracted chunk");
        assert_eq!(got, block, "extracted bytes at offset {offset}");
    }
}

#[cfg(target_os = "linux")]
fn read_rss_kb() -> Option<(u64, u64)> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let mut rss = None;
    let mut hwm = None;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            rss = rest.split_whitespace().next()?.parse::<u64>().ok();
        } else if let Some(rest) = line.strip_prefix("VmHWM:") {
            hwm = rest.split_whitespace().next()?.parse::<u64>().ok();
        }
    }
    Some((rss?, hwm?))
}

#[cfg(target_os = "macos")]
fn read_rss_kb() -> Option<u64> {
    let pid = std::process::id().to_string();
    let output = std::process::Command::new("/bin/ps")
        .args(["-o", "rss=", "-p", &pid])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout).trim().parse().ok()
}

/// Run `f`, returning its value and the peak RSS growth (KiB) observed
/// during the call, when the platform exposes a probe.
#[cfg(target_os = "linux")]
fn measure_peak_kb<T, F: FnOnce() -> T>(f: F) -> (T, Option<u64>) {
    // Warm up the /proc parser so its allocations are not measured.
    let _ = read_rss_kb();
    let Some((rss_before, _)) = read_rss_kb() else {
        return (f(), None);
    };
    let value = f();
    let delta = read_rss_kb().map(|(_, hwm_after)| hwm_after.saturating_sub(rss_before));
    (value, delta)
}

#[cfg(target_os = "macos")]
fn measure_peak_kb<T, F: FnOnce() -> T>(f: F) -> (T, Option<u64>) {
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::Arc;
    // Warm up the ps invocation path.
    let _ = read_rss_kb();
    let Some(baseline) = read_rss_kb() else {
        return (f(), None);
    };
    let peak = Arc::new(AtomicU64::new(baseline));
    let stop = Arc::new(AtomicBool::new(false));
    let peak_thread = Arc::clone(&peak);
    let stop_thread = Arc::clone(&stop);
    let handle = std::thread::spawn(move || {
        while !stop_thread.load(Ordering::Relaxed) {
            if let Some(rss) = read_rss_kb() {
                peak_thread.fetch_max(rss, Ordering::Relaxed);
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    });
    let value = f();
    stop.store(true, Ordering::Relaxed);
    let _ = handle.join();
    let peak_kb = peak.load(Ordering::Relaxed);
    let delta = peak_kb.saturating_sub(baseline);
    (value, Some(delta))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn measure_peak_kb<T, F: FnOnce() -> T>(f: F) -> (T, Option<u64>) {
    (f(), None)
}

#[test]
fn streaming_extraction_peak_rss_stays_bounded_for_large_tar_and_tar_gz() {
    let base = temp_dir("rss");
    let block = pattern_block();

    // ---- TAR ---------------------------------------------------------
    let tar_path = base.join("big.tar");
    {
        let mut file = File::create(&tar_path).expect("create tar");
        write_tar_stream(&mut file, "big.bin", SIZE, &block).expect("write tar");
        file.flush().expect("flush tar");
    }
    let out_tar = base.join("tar-out");
    let (stats, delta) =
        measure_peak_kb(|| extract_to_dir(&tar_path, &out_tar).expect("stream extract tar"));
    assert_eq!(stats.format, StreamFormat::Tar);
    assert_eq!(stats.bytes_written, SIZE);
    verify_extracted(&out_tar.join("big.bin"), &block);
    match delta {
        Some(delta_kb) => {
            eprintln!("TAR streaming extraction peak RSS growth: {delta_kb} KiB");
            assert!(
                delta_kb < PEAK_LIMIT_KB,
                "TAR streaming extraction grew RSS by {delta_kb} KiB (limit {PEAK_LIMIT_KB} KiB; entry is {} KiB)",
                SIZE / 1024
            );
        }
        None => eprintln!("no RSS probe on this platform; skipping TAR RSS threshold"),
    }
    let _ = std::fs::remove_file(&tar_path);
    let _ = std::fs::remove_dir_all(&out_tar);

    // ---- TAR.GZ ------------------------------------------------------
    let gz_path = base.join("big.tar.gz");
    {
        let file = File::create(&gz_path).expect("create tar.gz");
        let mut gz = GzipWriter::new(file, &GzipOptions::default());
        write_tar_stream(&mut gz, "big.bin", SIZE, &block).expect("write tar.gz");
        gz.finish().expect("finish gzip").flush().expect("flush gz");
    }
    let out_gz = base.join("targz-out");
    let (stats, delta) =
        measure_peak_kb(|| extract_to_dir(&gz_path, &out_gz).expect("stream extract tar.gz"));
    assert_eq!(stats.format, StreamFormat::TarGz);
    assert_eq!(stats.bytes_written, SIZE);
    verify_extracted(&out_gz.join("big.bin"), &block);
    match delta {
        Some(delta_kb) => {
            eprintln!("TAR.GZ streaming extraction peak RSS growth: {delta_kb} KiB");
            assert!(
                delta_kb < PEAK_LIMIT_KB,
                "TAR.GZ streaming extraction grew RSS by {delta_kb} KiB (limit {PEAK_LIMIT_KB} KiB; entry is {} KiB)",
                SIZE / 1024
            );
        }
        None => eprintln!("no RSS probe on this platform; skipping TAR.GZ RSS threshold"),
    }

    let _ = std::fs::remove_dir_all(&base);
}
