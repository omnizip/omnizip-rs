#![cfg(all(feature = "archive_core", feature = "zip"))]
use omnizip::archive_core::{ArchiveReader, ArchiveWriter, NewEntry, WriteOptions};
use omnizip::zip::{ZipMethod, ZipReader, ZipWriter};
use std::path::PathBuf;
use std::process::Command;

fn have_7zz() -> bool {
    Command::new("7zz")
        .arg("-h")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok()
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "omnizip-zip-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn payload() -> Vec<u8> {
    b"interop payload line\n".repeat(4000)
}

#[test]
fn method9_and_14_archives_extract_with_7zz() {
    if !have_7zz() {
        eprintln!("skip: 7zz not installed");
        return;
    }
    let data = payload();
    for (method, tag) in [(ZipMethod::Deflate64, "d64"), (ZipMethod::Lzma, "lzma")] {
        let dir = temp_dir(tag);
        let zip_path = dir.join("ours.zip");
        let opts = WriteOptions::deterministic().with_mtime(1_700_000_000);
        let mut w = ZipWriter::new().with_method(method);
        w.add_file(&NewEntry::file("data.txt", &opts), &data, &opts)
            .unwrap();
        std::fs::write(&zip_path, w.finish_bytes().unwrap()).unwrap();
        let out = dir.join("out");
        let status = Command::new("7zz")
            .arg("x")
            .arg(format!("-o{}", out.display()))
            .arg(&zip_path)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "{tag}: 7zz extract failed");
        assert_eq!(std::fs::read(out.join("data.txt")).unwrap(), data, "{tag}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn reads_7zz_written_method9_and_14_archives() {
    if !have_7zz() {
        eprintln!("skip: 7zz not installed");
        return;
    }
    let data = payload();
    for (mm, tag) in [("Deflate64", "d64"), ("LZMA", "lzma")] {
        let dir = temp_dir(&format!("seven-{tag}"));
        let input = dir.join("data.txt");
        std::fs::write(&input, &data).unwrap();
        let zip_path = dir.join("seven.zip");
        let status = Command::new("7zz")
            .args(["a", "-tzip"])
            .arg(format!("-mm={mm}"))
            .arg(&zip_path)
            .arg(&input)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "{tag}: 7zz create failed");
        let bytes = std::fs::read(&zip_path).unwrap();
        let mut r = ZipReader::from_bytes(&bytes).unwrap();
        let entries = r.entries().unwrap();
        let idx = entries
            .iter()
            .position(|e| e.name == "data.txt")
            .unwrap_or_else(|| panic!("{tag}: data.txt missing"));
        let expected_method = if mm == "Deflate64" { 9 } else { 14 };
        assert_eq!(entries[idx].method, Some(expected_method), "{tag}");
        assert_eq!(r.read_entry(idx).unwrap(), data, "{tag}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
