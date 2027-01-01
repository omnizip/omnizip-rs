#![cfg(all(feature = "tar", feature = "zip", not(target_arch = "wasm32")))]
//! Memory regression gate for bounded streaming archive writers.
//!
//! Streams a 32 MiB entry from a tiny generator into TAR and ZIP files
//! created with `TarStreamWriter` / `ZipStreamWriter`, verifying that peak
//! RSS growth stays far below the entry size. A non-streaming writer that
//! buffers the archive image grows by at least `SIZE` bytes.

use omnizip::archive_core::{ArchiveError, NewEntry, WriteOptions};
use omnizip::tar::{TarStreamReader, TarStreamWriter};
use omnizip::zip::{ZipMethod, ZipStreamReader, ZipStreamWriter};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

const SIZE: u64 = 32 << 20; // 32 MiB streamed entry
const PEAK_LIMIT_KB: u64 = 16 * 1024; // 16 MiB peak RSS growth allowed

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "omnizip-stream-writer-mem-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir
}

/// Deterministic non-repeating generator that yields `remaining` bytes
/// without allocating a buffer proportional to the input size.
struct Generator {
    remaining: u64,
    state: u32,
    buf: [u8; 4096],
    pos: usize,
    len: usize,
}

impl Generator {
    fn new(size: u64) -> Self {
        Self {
            remaining: size,
            state: 0x9E37_79B9,
            buf: [0; 4096],
            pos: 0,
            len: 0,
        }
    }
}

impl Read for Generator {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if self.remaining == 0 || out.is_empty() {
            return Ok(0);
        }
        if self.pos == self.len {
            for b in &mut self.buf {
                self.state = self
                    .state
                    .wrapping_mul(1_664_525)
                    .wrapping_add(1_013_904_223);
                *b = (self.state >> 24) as u8;
            }
            self.pos = 0;
            self.len = self.buf.len();
        }
        let take = out
            .len()
            .min(self.len - self.pos)
            .min(usize::try_from(self.remaining).unwrap_or(usize::MAX));
        out[..take].copy_from_slice(&self.buf[self.pos..self.pos + take]);
        self.pos += take;
        self.remaining -= take as u64;
        Ok(take)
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

#[cfg(target_os = "linux")]
fn measure_peak_kb<T, F: FnOnce() -> T>(f: F) -> (T, Option<u64>) {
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
    (value, Some(peak_kb.saturating_sub(baseline)))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn measure_peak_kb<T, F: FnOnce() -> T>(f: F) -> (T, Option<u64>) {
    (f(), None)
}

fn assert_bounded(label: &str, delta: Option<u64>) {
    match delta {
        Some(delta_kb) => {
            eprintln!("{label} streaming writer peak RSS growth: {delta_kb} KiB");
            assert!(
                delta_kb < PEAK_LIMIT_KB,
                "{label} streaming writer grew RSS by {delta_kb} KiB (limit {PEAK_LIMIT_KB} KiB; entry is {} KiB)",
                SIZE / 1024
            );
        }
        None => eprintln!("no RSS probe on this platform; skipping {label} RSS threshold"),
    }
}

fn check_tar(path: &Path) {
    let file = File::open(path).expect("open tar");
    let mut reader = TarStreamReader::new(file);
    let entry = reader
        .next_entry()
        .expect("tar entry")
        .expect("tar entry present");
    assert_eq!(entry.name, "big.bin");
    assert_eq!(entry.size, SIZE);
}

fn check_zip(path: &Path) {
    let mut file = File::open(path).expect("open zip");
    file.seek(SeekFrom::Start(0)).expect("seek");
    let mut reader = ZipStreamReader::new(file).expect("zip reader");
    let entries = reader.entries().expect("zip entries");
    assert_eq!(entries[0].name, "big.bin");
    assert_eq!(entries[0].size, Some(SIZE));
    let mut stream = reader.open_entry(0).expect("open zip entry");
    let mut head = [0u8; 4096];
    stream.read_exact(&mut head).expect("read zip head");
    assert_eq!(head[0], {
        let mut gen = Generator::new(SIZE);
        let mut expect = [0u8; 1];
        gen.read_exact(&mut expect).unwrap();
        expect[0]
    });
}

#[test]
fn streaming_writers_peak_rss_stays_bounded_for_large_entries() {
    let base = temp_dir("rss");
    let options = WriteOptions::deterministic();

    let tar_path = base.join("big.tar");
    let (tar_result, tar_delta) = measure_peak_kb(|| -> Result<(), ArchiveError> {
        let file = File::create(&tar_path).expect("create tar");
        let mut writer = TarStreamWriter::new(file);
        let entry = NewEntry::file("big.bin", &options);
        let mut generator = Generator::new(SIZE);
        writer.add_file_stream(&entry, SIZE, &mut generator, &options)?;
        writer.finish()
    });
    tar_result.expect("stream tar");
    check_tar(&tar_path);
    assert_bounded("TAR", tar_delta);

    let zip_path = base.join("big-deflate.zip");
    let (zip_result, zip_delta) = measure_peak_kb(|| -> Result<(), ArchiveError> {
        let mut writer = ZipStreamWriter::create(&zip_path).expect("create zip");
        writer = writer.with_entry_method("big.bin", ZipMethod::Deflate);
        let entry = NewEntry::file("big.bin", &options);
        let mut generator = Generator::new(SIZE);
        writer.add_file_stream(&entry, SIZE, &mut generator, &options)?;
        writer.finish()
    });
    zip_result.expect("stream zip");
    check_zip(&zip_path);
    assert_bounded("ZIP Deflate", zip_delta);

    let zip_store_path = base.join("big-store.zip");
    let (store_result, store_delta) = measure_peak_kb(|| -> Result<(), ArchiveError> {
        let writer = ZipStreamWriter::create(&zip_store_path).expect("create zip");
        let mut writer = writer.with_entry_method("big.bin", ZipMethod::Store);
        let entry = NewEntry::file("big.bin", &options);
        let mut generator = Generator::new(SIZE);
        writer.add_file_stream(&entry, SIZE, &mut generator, &options)?;
        writer.finish()
    });
    store_result.expect("stream zip store");
    check_zip(&zip_store_path);
    assert_bounded("ZIP Store", store_delta);

    let _ = std::fs::remove_dir_all(&base);
}
