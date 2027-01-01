#![cfg(feature = "zstd")]
//! Zstandard patch-from / raw-dictionary prefix API tests: CLI fixture
//! decoding, patch-vs-full ratio evidence, frame-header shape, failure
//! without the base, and `zstd --patch-from` / `-D` interop.

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use omnizip::zstd::constants::MAGIC_BYTES;
use omnizip::zstd::frame::FrameHeader;
use omnizip::zstd::{compress, compress_patch_from, decompress, decompress_patch_from, ZstdLevel};

const PATCH_REF_BASE: &[u8] = include_bytes!("fixtures/zstd/patch_ref.base");
const PATCH_REF_TARGET: &[u8] = include_bytes!("fixtures/zstd/patch_ref.target");
const PATCH_REF_ZST: &[u8] = include_bytes!("fixtures/zstd/patch_ref.zst");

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

fn patch_corpus() -> (Vec<u8>, Vec<u8>) {
    let base = xorshift_bytes(6_000, 0x1033_5EED_1234_ABCD);
    let mut target = base.clone();
    for off in (100..target.len()).step_by(1_500) {
        target[off] ^= 0x5A;
    }
    target.extend_from_slice(&b"appended target tail line\n".repeat(12));
    (base, target)
}

fn zstd_available() -> bool {
    Command::new("zstd")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("omnizip-zstd-{}-{tag}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

#[test]
fn reference_cli_patch_fixture_decodes() {
    let plain = decompress_patch_from(PATCH_REF_ZST, PATCH_REF_BASE).expect("decode ref patch");
    assert_eq!(plain, PATCH_REF_TARGET);

    // The reference patch is a raw-dictionary frame: no Dictionary_ID,
    // FCS = target length, checksum flag set.
    assert_eq!(&PATCH_REF_ZST[..4], &MAGIC_BYTES);
    let (header, _) = FrameHeader::parse(&PATCH_REF_ZST[4..]).expect("header");
    assert_eq!(header.dictionary_id_flag, 0);
    assert!(header.dictionary_id.is_none());
    assert_eq!(header.content_size, Some(PATCH_REF_TARGET.len() as u64));
    assert!(header.has_checksum());

    // Without the base the frame cannot resolve its prefix references.
    assert!(decompress_patch_from(PATCH_REF_ZST, &[]).is_err());
    assert!(decompress(PATCH_REF_ZST, u32::MAX).is_err());
}

#[test]
fn round_trips_all_levels_and_beats_full_frame_size() {
    let (base, target) = patch_corpus();
    let full = compress(&target, ZstdLevel::Default).expect("full frame");
    for level in [
        ZstdLevel::Fastest,
        ZstdLevel::Fast,
        ZstdLevel::Default,
        ZstdLevel::Better,
        ZstdLevel::Best,
    ] {
        let patch = compress_patch_from(&base, &target, level).expect("patch compress");
        assert_eq!(
            decompress_patch_from(&patch, &base).expect("patch decode"),
            target,
            "level {level:?}"
        );
        assert_eq!(&patch[..4], &MAGIC_BYTES);
        let (header, _) = FrameHeader::parse(&patch[4..]).expect("header");
        assert!(header.dictionary_id.is_none());
        assert_eq!(header.content_size, Some(target.len() as u64));
    }
    let default_patch = compress_patch_from(&base, &target, ZstdLevel::Default).expect("patch");
    assert!(
        default_patch.len() * 10 < full.len(),
        "patch {} bytes should be far smaller than full frame {} bytes",
        default_patch.len(),
        full.len()
    );
}

#[test]
fn wrong_base_and_standalone_decode_fail() {
    let (base, mut target) = patch_corpus();
    // Force the target to reuse large base slices so the patch must
    // contain prefix back-references.
    target.clear();
    for _ in 0..4 {
        target.extend_from_slice(&base[1_000..5_000]);
    }
    let patch = compress_patch_from(&base, &target, ZstdLevel::Default).expect("patch");
    assert_eq!(
        decompress_patch_from(&patch, &base).expect("decode"),
        target
    );
    assert!(decompress_patch_from(&patch, &[]).is_err());
    let mut wrong = base.clone();
    wrong[1_000..5_000].reverse();
    assert!(decompress_patch_from(&patch, &wrong).is_err());
    assert!(decompress(&patch, u32::MAX).is_err());
}

#[test]
fn empty_base_and_empty_target() {
    let target = b"plain target with no base".to_vec();
    let patch = compress_patch_from(&[], &target, ZstdLevel::Default).expect("empty base");
    assert_eq!(decompress_patch_from(&patch, &[]).expect("decode"), target);
    assert_eq!(
        decompress(&patch, u32::MAX).expect("standalone decode"),
        target
    );

    let (base, _) = patch_corpus();
    let empty = compress_patch_from(&base, &[], ZstdLevel::Default).expect("empty target");
    assert_eq!(
        decompress_patch_from(&empty, &base).expect("decode empty"),
        Vec::<u8>::new()
    );
}

#[test]
fn output_is_deterministic() {
    let (base, target) = patch_corpus();
    let a = compress_patch_from(&base, &target, ZstdLevel::Default).expect("a");
    let b = compress_patch_from(&base, &target, ZstdLevel::Default).expect("b");
    assert_eq!(a, b);
}

#[test]
fn zstd_cli_patch_from_interop() {
    if !zstd_available() {
        eprintln!("skipping: zstd CLI not found");
        return;
    }
    let (base, target) = patch_corpus();
    let dir = temp_dir("patch-from-cli");
    let base_path = dir.join("base.bin");
    let target_path = dir.join("target.bin");
    let cli_patch = dir.join("cli.zst");
    let ours = dir.join("ours.zst");
    let decoded_cli = dir.join("decoded_cli.bin");
    let decoded_d = dir.join("decoded_d.bin");
    fs::write(&base_path, &base).expect("write base");
    fs::write(&target_path, &target).expect("write target");

    // CLI → us.
    let status = Command::new("zstd")
        .args(["-q", "-f", "-19"])
        .arg(format!("--patch-from={}", base_path.display()))
        .arg(&target_path)
        .arg("-o")
        .arg(&cli_patch)
        .status()
        .expect("run zstd --patch-from");
    assert!(status.success(), "zstd --patch-from failed");
    let cli_bytes = fs::read(&cli_patch).expect("read cli patch");
    assert_eq!(
        decompress_patch_from(&cli_bytes, &base).expect("decode cli patch"),
        target
    );

    // Us → CLI (--patch-from).
    let our_patch = compress_patch_from(&base, &target, ZstdLevel::Best).expect("our patch");
    fs::write(&ours, &our_patch).expect("write our patch");
    let status = Command::new("zstd")
        .args(["-q", "-d", "-f"])
        .arg(format!("--patch-from={}", base_path.display()))
        .arg(&ours)
        .arg("-o")
        .arg(&decoded_cli)
        .status()
        .expect("run zstd --patch-apply");
    assert!(status.success(), "zstd -d --patch-from failed on our patch");
    assert_eq!(fs::read(&decoded_cli).expect("read decoded"), target);

    // Us → CLI (-D raw dictionary form is equivalent).
    let status = Command::new("zstd")
        .args(["-q", "-d", "-f", "-D"])
        .arg(&base_path)
        .arg(&ours)
        .arg("-o")
        .arg(&decoded_d)
        .status()
        .expect("run zstd -D decode");
    assert!(status.success(), "zstd -d -D failed on our patch");
    assert_eq!(fs::read(&decoded_d).expect("read decoded d"), target);

    // Ratio evidence vs the reference CLI at the same level (-19).
    let cli_len = cli_bytes.len();
    let our_len = compress_patch_from(&base, &target, ZstdLevel::Best)
        .expect("our best")
        .len();
    let full_len = compress(&target, ZstdLevel::Best).expect("full").len();
    eprintln!(
        "patch-from ratio: ours={our_len} cli(-19)={cli_len} full={full_len} (ours/full={:.4})",
        our_len as f64 / full_len as f64
    );
    assert!(
        our_len * 10 < full_len,
        "patch should beat full frame by >10x: ours={our_len} full={full_len}"
    );
    let _ = fs::remove_dir_all(&dir);
}
