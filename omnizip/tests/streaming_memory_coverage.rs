#![cfg(all(feature = "extraction", not(target_arch = "wasm32")))]
#![forbid(unsafe_code)]
//! Memory evidence for the extended bounded streaming paths (#1090).
//!
//! Builds multi-megabyte compressed TAR wrappers and ZIP entries on
//! disk from fixed 64 KiB chunks (concatenated zstd frames, concatenated
//! bzip2 members, and a hand-laid ZIP container) so the test process
//! never holds the 32 MiB payload, then extracts each through
//! `extract_to_dir` and asserts peak resident memory growth stays far
//! below the entry size. A non-streaming extractor that materialized
//! the entry would grow RSS by at least `SIZE` bytes.
//!
//! Numeric thresholds run on Linux (`/proc/self/status` `VmHWM`) and
//! macOS (`ps -o rss=` sampled in a background thread); other platforms
//! still run the extraction and byte checks.

use omnizip::checksum::crc32_update_raw;
use omnizip::extraction::{extract_to_dir, StreamFormat};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

const SIZE: u64 = 32 << 20; // 32 MiB large entry
const PEAK_LIMIT_KB: u64 = 16 * 1024; // 16 MiB peak RSS growth allowed
const CHUNK: usize = 64 * 1024;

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

fn pattern_block() -> [u8; CHUNK] {
    let mut block = [0u8; CHUNK];
    let mut state = 0x1234_5678u32;
    for b in &mut block {
        state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        *b = (state >> 24) as u8;
    }
    block
}

fn zstd_frame(data: &[u8]) -> Vec<u8> {
    omnizip::zstd::compress(data, omnizip::zstd::ZstdLevel::Fastest).expect("zstd compress")
}

fn bzip2_member(data: &[u8]) -> Vec<u8> {
    omnizip::bzip2::compress_framed(data, 1).expect("bzip2 compress")
}

/// Write a TAR with one `SIZE`-byte entry whose body is `block`
/// repeated, compressed as a sequence of independent zstd frames (a
/// valid multi-frame zstd stream).
fn write_tar_zst(path: &Path, block: &[u8]) {
    let mut f = File::create(path).expect("create tar.zst");
    f.write_all(&zstd_frame(&tar_header("big.bin", SIZE)))
        .unwrap();
    let mut remaining = SIZE;
    while remaining > 0 {
        let take = usize::try_from(remaining.min(block.len() as u64)).unwrap();
        f.write_all(&zstd_frame(&block[..take])).unwrap();
        remaining -= take as u64;
    }
    f.write_all(&zstd_frame(&[0u8; 1024])).unwrap();
    f.flush().unwrap();
}

/// The same TAR as concatenated bzip2 members (valid multi-member
/// bzip2; `Bz2Reader` decodes members in order).
fn write_tar_bz2(path: &Path, block: &[u8]) {
    let mut f = File::create(path).expect("create tar.bz2");
    f.write_all(&bzip2_member(&tar_header("big.bin", SIZE)))
        .unwrap();
    let mut remaining = SIZE;
    while remaining > 0 {
        let take = usize::try_from(remaining.min(block.len() as u64)).unwrap();
        f.write_all(&bzip2_member(&block[..take])).unwrap();
        remaining -= take as u64;
    }
    f.write_all(&bzip2_member(&[0u8; 1024])).unwrap();
    f.flush().unwrap();
}

/// Hand-lay a single-entry ZIP whose compressed payload is written to a
/// temp file chunk by chunk (concatenated frames for method 93 /
/// concatenated bzip2 members for method 12), then copied into place.
fn write_zip_multi_frame(
    path: &Path,
    method: u16,
    compress: fn(&[u8]) -> Vec<u8>,
    block: &[u8],
    name: &str,
) {
    let payload_path = path.with_extension("payload");
    let mut crc_raw = 0xFFFF_FFFFu32;
    let mut csize = 0u64;
    {
        let mut pf = File::create(&payload_path).expect("create payload");
        let mut remaining = SIZE;
        while remaining > 0 {
            let take = usize::try_from(remaining.min(block.len() as u64)).unwrap();
            crc_raw = crc32_update_raw(crc_raw, &block[..take]);
            let compressed = compress(&block[..take]);
            csize += compressed.len() as u64;
            pf.write_all(&compressed).unwrap();
            remaining -= take as u64;
        }
        pf.flush().unwrap();
    }
    let crc = !crc_raw;
    let name_bytes = name.as_bytes();
    let mut local = Vec::new();
    local.extend_from_slice(&0x0403_4B50u32.to_le_bytes());
    local.extend_from_slice(&20u16.to_le_bytes()); // version needed
    local.extend_from_slice(&0u16.to_le_bytes()); // flags
    local.extend_from_slice(&method.to_le_bytes());
    local.extend_from_slice(&0u16.to_le_bytes()); // time
    local.extend_from_slice(&0u16.to_le_bytes()); // date
    local.extend_from_slice(&crc.to_le_bytes());
    local.extend_from_slice(&(csize as u32).to_le_bytes());
    local.extend_from_slice(&(SIZE as u32).to_le_bytes());
    local.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
    local.extend_from_slice(&0u16.to_le_bytes()); // extra len
    local.extend_from_slice(name_bytes);

    let mut out = File::create(path).expect("create zip");
    out.write_all(&local).unwrap();
    {
        let mut pf = File::open(&payload_path).expect("open payload");
        let mut buf = vec![0u8; CHUNK];
        loop {
            let n = pf.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            out.write_all(&buf[..n]).unwrap();
        }
    }
    let _ = std::fs::remove_file(&payload_path);
    let cd_offset = local.len() as u64 + csize;

    let mut central = Vec::new();
    central.extend_from_slice(&0x0201_4B50u32.to_le_bytes());
    central.extend_from_slice(&20u16.to_le_bytes()); // version made by
    central.extend_from_slice(&20u16.to_le_bytes()); // version needed
    central.extend_from_slice(&0u16.to_le_bytes()); // flags
    central.extend_from_slice(&method.to_le_bytes());
    central.extend_from_slice(&0u16.to_le_bytes()); // time
    central.extend_from_slice(&0u16.to_le_bytes()); // date
    central.extend_from_slice(&crc.to_le_bytes());
    central.extend_from_slice(&(csize as u32).to_le_bytes());
    central.extend_from_slice(&(SIZE as u32).to_le_bytes());
    central.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
    central.extend_from_slice(&0u16.to_le_bytes()); // extra len
    central.extend_from_slice(&0u16.to_le_bytes()); // comment len
    central.extend_from_slice(&0u16.to_le_bytes()); // disk start
    central.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
    central.extend_from_slice(&0u32.to_le_bytes()); // external attrs
    central.extend_from_slice(&0u32.to_le_bytes()); // local offset 0
    central.extend_from_slice(name_bytes);
    out.write_all(&central).unwrap();

    let mut eocd = Vec::new();
    eocd.extend_from_slice(&0x0605_4B50u32.to_le_bytes());
    eocd.extend_from_slice(&0u16.to_le_bytes());
    eocd.extend_from_slice(&0u16.to_le_bytes());
    eocd.extend_from_slice(&1u16.to_le_bytes());
    eocd.extend_from_slice(&1u16.to_le_bytes());
    eocd.extend_from_slice(&(central.len() as u32).to_le_bytes());
    eocd.extend_from_slice(&(cd_offset as u32).to_le_bytes());
    eocd.extend_from_slice(&0u16.to_le_bytes());
    out.write_all(&eocd).unwrap();
    out.flush().unwrap();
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
    let delta = peak_kb.saturating_sub(baseline);
    (value, Some(delta))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn measure_peak_kb<T, F: FnOnce() -> T>(f: F) -> (T, Option<u64>) {
    (f(), None)
}

fn assert_bounded(label: &str, stats: omnizip::extraction::StreamExtractStats, delta: Option<u64>) {
    assert_eq!(stats.bytes_written, SIZE, "{label}");
    match delta {
        Some(delta_kb) => {
            eprintln!("{label} streaming extraction peak RSS growth: {delta_kb} KiB");
            assert!(
                delta_kb < PEAK_LIMIT_KB,
                "{label} streaming extraction grew RSS by {delta_kb} KiB (limit {PEAK_LIMIT_KB} KiB; entry is {} KiB)",
                SIZE / 1024
            );
        }
        None => eprintln!("no RSS probe on this platform; skipping {label} RSS threshold"),
    }
}

#[test]
fn streaming_extraction_peak_rss_stays_bounded_for_wrapped_tars_and_zip_methods() {
    let base = temp_dir("rss-coverage");
    let block = pattern_block();

    // ---- TAR.ZST (32 MiB entry, multi-frame zstd) -------------------
    let zst_path = base.join("big.tar.zst");
    write_tar_zst(&zst_path, &block);
    let out = base.join("zst-out");
    let (stats, delta) =
        measure_peak_kb(|| extract_to_dir(&zst_path, &out).expect("extract tar.zst"));
    assert_eq!(stats.format, StreamFormat::TarZst);
    assert_bounded("TAR.ZST", stats, delta);
    verify_extracted(&out.join("big.bin"), &block);
    let _ = std::fs::remove_dir_all(&out);
    let _ = std::fs::remove_file(&zst_path);

    // ---- TAR.BZ2 (32 MiB entry, multi-member bzip2) -----------------
    let bz2_path = base.join("big.tar.bz2");
    write_tar_bz2(&bz2_path, &block);
    let out = base.join("bz2-out");
    let (stats, delta) =
        measure_peak_kb(|| extract_to_dir(&bz2_path, &out).expect("extract tar.bz2"));
    assert_eq!(stats.format, StreamFormat::TarBz2);
    assert_bounded("TAR.BZ2", stats, delta);
    verify_extracted(&out.join("big.bin"), &block);
    let _ = std::fs::remove_dir_all(&out);
    let _ = std::fs::remove_file(&bz2_path);

    // ---- ZIP Zstandard method 93 ------------------------------------
    let zip_zstd = base.join("big-zstd.zip");
    write_zip_multi_frame(&zip_zstd, 93, zstd_frame, &block, "big.bin");
    let out = base.join("zip-zstd-out");
    let (stats, delta) =
        measure_peak_kb(|| extract_to_dir(&zip_zstd, &out).expect("extract zip zstd"));
    assert_eq!(stats.format, StreamFormat::Zip);
    assert_bounded("ZIP zstd", stats, delta);
    verify_extracted(&out.join("big.bin"), &block);
    let _ = std::fs::remove_dir_all(&out);
    let _ = std::fs::remove_file(&zip_zstd);

    // ---- ZIP bzip2 method 12 ----------------------------------------
    let zip_bz2 = base.join("big-bz2.zip");
    write_zip_multi_frame(&zip_bz2, 12, bzip2_member, &block, "big.bin");
    let out = base.join("zip-bz2-out");
    let (stats, delta) =
        measure_peak_kb(|| extract_to_dir(&zip_bz2, &out).expect("extract zip bzip2"));
    assert_eq!(stats.format, StreamFormat::Zip);
    assert_bounded("ZIP bzip2", stats, delta);
    verify_extracted(&out.join("big.bin"), &block);

    let _ = std::fs::remove_dir_all(&base);
}
