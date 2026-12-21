#![cfg(all(feature = "archive_core", feature = "rar"))]
//! External-tool interop checks for the RAR writers (unrar / 7zz when
//! present on PATH; skipped otherwise, mirroring the Ruby oracle gate).
use omnizip::archive_core::write_options::WriteOptions;
use omnizip::archive_core::{ArchiveReader, ArchiveWriter, NewEntry};
use omnizip::rar::rar3::Rar4Reader;
use omnizip::rar::rar3_writer::Rar4Writer;
use omnizip::rar::rar5::{volume_path, Rar5Reader, Rar5Writer};
use std::path::{Path, PathBuf};
use std::process::Command;

fn have(tool: &str) -> bool {
    Command::new(tool)
        .arg("--help")
        .output()
        .map(|o| o.status.success() || !o.stdout.is_empty() || !o.stderr.is_empty())
        .unwrap_or(false)
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("omnizip-rar-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn run_ok(cmd: &mut Command, what: &str) {
    let out = cmd.output().unwrap_or_else(|e| panic!("{what}: {e}"));
    assert!(
        out.status.success(),
        "{what} failed: {}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn check_7zz_or_skip(dir: &Path, first: &Path) -> bool {
    if !have("7zz") {
        return false;
    }
    let out = Command::new("7zz")
        .arg("t")
        .arg(first)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "7zz t failed: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    true
}

#[test]
fn rar4_store_writer_extracts_with_unrar() {
    let dir = temp_dir("rar4");
    let opts = WriteOptions::deterministic().with_mtime(1_700_000_000);
    let payload = b"omnizip RAR4 interop fixture. ".repeat(800);
    let mut w = Rar4Writer::new();
    w.add_directory(&NewEntry::directory("tree", &opts), &opts)
        .unwrap();
    w.add_file(&NewEntry::file("tree/README.md", &opts), b"# tree\n", &opts)
        .unwrap();
    w.add_file(&NewEntry::file("tree/empty.bin", &opts), b"", &opts)
        .unwrap();
    w.add_file(&NewEntry::file("big.txt", &opts), &payload, &opts)
        .unwrap();
    let bytes = w.finish_bytes(&opts).unwrap();

    // Self-read first.
    let mut r = Rar4Reader::from_bytes(&bytes).unwrap();
    assert_eq!(r.entries().unwrap().len(), 4);

    let archive = dir.join("test.rar");
    std::fs::write(&archive, &bytes).unwrap();
    if have("unrar") {
        let out_dir = dir.join("out");
        std::fs::create_dir_all(&out_dir).unwrap();
        run_ok(
            Command::new("unrar")
                .args(["x", "-idq", "-y"])
                .arg(&archive)
                .arg(&out_dir),
            "unrar x rar4",
        );
        assert_eq!(
            std::fs::read(out_dir.join("tree/README.md")).unwrap(),
            b"# tree\n"
        );
        assert_eq!(std::fs::read(out_dir.join("big.txt")).unwrap(), payload);
        assert!(out_dir.join("tree").is_dir());
        // unrar's own integrity test
        run_ok(
            Command::new("unrar").args(["t", "-idq"]).arg(&archive),
            "unrar t rar4",
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn rar5_encrypted_and_split_extract_with_unrar() {
    let dir = temp_dir("rar5-int");
    let opts = WriteOptions::deterministic().with_mtime(1_700_000_000);

    // Encrypted single entry.
    let secret = b"secret rar5 payload\n".repeat(50);
    let mut enc = Rar5Writer::new()
        .with_password("SECRET")
        .with_kdf_count(10)
        .with_crypt_params([7u8; 16], [9u8; 16]);
    enc.add_file(&NewEntry::file("secret.txt", &opts), &secret, &opts)
        .unwrap();
    let enc_bytes = enc.finish_bytes(&opts).unwrap();
    let mut self_reader = Rar5Reader::from_bytes(&enc_bytes)
        .unwrap()
        .with_password("SECRET");
    assert_eq!(self_reader.read_entry(0).unwrap(), secret);
    let enc_path = dir.join("enc.rar");
    std::fs::write(&enc_path, &enc_bytes).unwrap();

    // Split unencrypted volume set.
    let big: Vec<u8> = (0..20_000).map(|i| (i % 251) as u8).collect();
    let mut split = Rar5Writer::new();
    split
        .add_file(&NewEntry::file("big.bin", &opts), &big, &opts)
        .unwrap();
    let volumes = split.finish_volumes(&opts, 4_000).unwrap();
    assert!(volumes.len() > 1);
    for (i, data) in volumes.iter().enumerate() {
        std::fs::write(volume_path(&dir.join("split.rar"), i + 1, "part"), data).unwrap();
    }
    let first = volume_path(&dir.join("split.rar"), 1, "part");
    let _ = check_7zz_or_skip(&dir, &first);

    if !have("unrar") {
        let _ = std::fs::remove_dir_all(&dir);
        return;
    }
    run_ok(
        Command::new("unrar")
            .args(["t", "-pSECRET", "-idq"])
            .arg(&enc_path),
        "unrar t encrypted",
    );
    let wrong = Command::new("unrar")
        .args(["t", "-pWRONG", "-idq"])
        .arg(&enc_path)
        .output()
        .unwrap();
    assert!(!wrong.status.success(), "unrar accepted wrong password");
    let enc_out = dir.join("enc-out");
    std::fs::create_dir_all(&enc_out).unwrap();
    run_ok(
        Command::new("unrar")
            .args(["x", "-pSECRET", "-idq", "-y"])
            .arg(&enc_path)
            .arg(&enc_out),
        "unrar x encrypted",
    );
    assert_eq!(std::fs::read(enc_out.join("secret.txt")).unwrap(), secret);

    let split_out = dir.join("split-out");
    std::fs::create_dir_all(&split_out).unwrap();
    run_ok(
        Command::new("unrar")
            .args(["x", "-idq", "-y"])
            .arg(&first)
            .arg(&split_out),
        "unrar x split",
    );
    assert_eq!(std::fs::read(split_out.join("big.bin")).unwrap(), big);
    let _ = std::fs::remove_dir_all(&dir);
}
