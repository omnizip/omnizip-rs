#![cfg(feature = "microsoft")]
//! InstallShield cabinet-set conformance against fixtures built by the
//! Ruby `InstallShieldFixtureBuilder`.

use omnizip::microsoft::installshield::{parse_header_file, Compression, InstallShieldCabinet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

fn fixture_dir(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../fixtures/installshield")
        .join(name)
}

fn load(name: &str) -> InstallShieldCabinet {
    parse_header_file(&fixture_dir(name).join("data1.hdr")).expect("parse InstallShield header")
}

fn text_payload(size: usize) -> Vec<u8> {
    let line = b"The quick brown fox jumps over the lazy dog. 0123456789\n";
    let mut out = Vec::with_capacity(size + line.len());
    while out.len() < size {
        out.extend_from_slice(line);
    }
    out.truncate(size);
    out
}

fn binary_payload(size: usize) -> Vec<u8> {
    (0..size).map(|i| ((i * 31 + 7) % 256) as u8).collect()
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "omnizip-microsoft-installshield-{}-{}-{tag}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[test]
fn parses_version_5_header_metadata() {
    let cab = load("v5_basic");
    assert_eq!(cab.major_version, 5);
    assert_eq!(cab.version, 0x0100_5201);
    assert_eq!(cab.volume_info, 0);
    assert_eq!(cab.cab_descriptor_offset, 0x100);
    assert!(cab.cab_descriptor_size > 0);
    assert_eq!(cab.directories, vec!["Program Files".to_string()]);
    assert_eq!(cab.components.len(), 2);
    assert_eq!(cab.components[0].name, "Core");
    assert_eq!(cab.components[0].file_group_names, vec!["Application"]);
    assert_eq!(cab.components[1].name, "Docs");
    assert_eq!(cab.components[1].file_group_names, vec!["Documentation"]);
    assert_eq!(cab.file_groups.len(), 2);
    assert_eq!(cab.file_groups[0].name, "Application");
    assert_eq!(cab.file_groups[0].first_file, 0);
    assert_eq!(cab.file_groups[0].last_file, 1);
    assert_eq!(cab.file_groups[0].file_count(), 2);
    assert!(cab.file_groups[0].includes(1));
    assert!(!cab.file_groups[1].includes(1));
    assert_eq!(cab.file_count(), 3);
    assert_eq!(cab.raw_file_count, 3);
    assert_eq!(cab.total_size(), 6 + 72_000);
    assert_eq!(cab.component_names(), vec!["Core", "Docs"]);
    assert_eq!(cab.file_group_names(), vec!["Application", "Documentation"]);
    let common: Vec<usize> = cab.common_data_files().iter().map(|f| f.index).collect();
    assert_eq!(common, vec![2]);
    assert_eq!(cab.directory_name(0), Some("Program Files"));
    assert_eq!(cab.directory_name(1), None);

    let files = &cab.files;
    assert_eq!(files[0].name, "Program Files\\readme.txt");
    assert_eq!(files[0].filename, "readme.txt");
    assert_eq!(files[0].directory, "Program Files");
    assert_eq!(files[0].flags_description(), "none");
    assert_eq!(files[0].compression_type(), Compression::Stored);
    assert_eq!(files[0].volume, 1);
    assert_eq!(files[1].name, "Program Files\\app.bin");
    assert!(files[1].is_compressed());
    assert_eq!(files[1].compression_type(), Compression::MsZip);
    assert_eq!(files[1].expanded_size, 72_000);
    assert_eq!(files[1].compressed_size, 1060);
    assert_eq!(files[2].expanded_size, 0);
    assert_eq!(cab.volume_prefix(), "data");
    assert_eq!(cab.volume_count(), 1);
}

#[test]
fn extracts_version_5_basic_files() {
    let cab = load("v5_basic");
    let out = TempDir::new("v5-basic");
    let stats = cab.extract_all(&out.path, None).expect("extract all");
    assert_eq!(stats.extracted, 3);
    assert_eq!(stats.failed, 0);
    assert!(stats.failures.is_empty());

    let base = out.path.join("Program Files");
    assert_eq!(std::fs::read(base.join("readme.txt")).unwrap(), b"readme");
    assert_eq!(
        std::fs::read(base.join("app.bin")).unwrap(),
        text_payload(72_000)
    );
    assert_eq!(
        std::fs::read(base.join("empty.bin")).unwrap(),
        Vec::<u8>::new()
    );

    assert_eq!(cab.test_file(0, None).unwrap(), 6);
    assert_eq!(cab.test_file(1, None).unwrap(), 72_000);
    assert_eq!(cab.test_file(2, None).unwrap(), 0);
    let tested = cab.test_all().unwrap();
    assert_eq!(tested.tested, 3);
    assert_eq!(tested.failed, 0);
}

#[test]
fn version_6_metadata_and_compression_paths() {
    let cab = load("v6_all");
    assert_eq!(cab.major_version, 6);
    assert_eq!(
        cab.directories,
        vec!["Program Files".to_string(), String::new()]
    );
    assert_eq!(cab.files.len(), 6);
    assert_eq!(cab.volume_count(), 2);
    assert_eq!(cab.components[0].name, "Everything");
    assert_eq!(cab.file_groups[0].last_file, 5);

    let stored = &cab.files[0];
    assert_eq!(stored.expanded_size, 3000);
    assert_eq!(stored.flags_description(), "none");
    let mszip = &cab.files[1];
    assert!(mszip.is_compressed());
    assert_eq!(mszip.expanded_size, 72_000);
    let lzx = &cab.files[2];
    assert!(lzx.is_compressed());
    assert_eq!(lzx.expanded_size, 74_000);
    assert_eq!(lzx.compressed_size, 74_052);
    let obf = &cab.files[3];
    assert_eq!(obf.flags_description(), "obfuscated");
    assert_eq!(obf.expanded_size, 23);
    let split = &cab.files[4];
    assert!(split.is_split());
    assert!(split.is_compressed());
    assert_eq!(split.expanded_size, 90_000);
    let tail = &cab.files[5];
    assert_eq!(tail.volume, 2);
    assert_eq!(tail.expanded_size, 4);

    assert_eq!(cab.test_file(0, None).unwrap(), 3000);
    assert_eq!(cab.test_file(1, None).unwrap(), 72_000);
    // Compressed files default to MSZIP; LZX requires the explicit override.
    assert!(cab.test_file(2, None).is_err());
    assert_eq!(cab.test_file(2, Some(Compression::Lzx)).unwrap(), 74_000);
    assert_eq!(cab.test_file(3, None).unwrap(), 23);
    assert_eq!(cab.test_file(4, None).unwrap(), 90_000);
    assert_eq!(cab.test_file(5, None).unwrap(), 4);

    let out = TempDir::new("v6-all");
    let stats = cab.extract_all(&out.path, None).expect("extract all");
    assert_eq!(stats.extracted, 5);
    assert_eq!(stats.failed, 1);
    assert_eq!(stats.failures[0].file_index, 2);
    let base = out.path.join("Program Files");
    assert_eq!(
        std::fs::read(base.join("stored.bin")).unwrap(),
        binary_payload(3000)
    );
    assert_eq!(
        std::fs::read(base.join("obf.bin")).unwrap(),
        b"obfuscated payload text"
    );
    assert_eq!(std::fs::read(base.join("tail.bin")).unwrap(), b"tail");
    assert_eq!(
        std::fs::read(base.join("split.bin")).unwrap(),
        text_payload(90_000)
    );
}

#[test]
fn lzx_override_applies_only_to_compressed_files() {
    let cab = load("v6_lzx_override");
    let out = TempDir::new("lzx-override");
    let stats = cab
        .extract_all(&out.path, Some(Compression::Lzx))
        .expect("extract all with lzx");
    assert_eq!(stats.extracted, 2);
    assert_eq!(stats.failed, 0);
    assert_eq!(
        std::fs::read(out.path.join("stored.bin")).unwrap(),
        b"plain"
    );
    assert_eq!(
        std::fs::read(out.path.join("lzx.bin")).unwrap(),
        text_payload(74_000)
    );

    let out2 = TempDir::new("lzx-default");
    let stats = cab.extract_all(&out2.path, None).expect("extract all");
    assert_eq!(stats.extracted, 1);
    assert_eq!(stats.failed, 1);
    assert_eq!(stats.failures[0].file_index, 1);
}

#[test]
fn reassembles_split_files_across_volumes() {
    let cab = load("v6_all");
    let out = TempDir::new("split-v6");
    let path = out.path.join("split.bin");
    let written = cab
        .extract_file(4, &path, None)
        .expect("extract split file");
    assert_eq!(written, 90_000);
    assert_eq!(std::fs::read(&path).unwrap(), text_payload(90_000));

    let cab5 = load("v5_split");
    // Version 5 descriptors carry no split flag; the reader infers it.
    assert!(!cab5.files[0].is_split());
    let out5 = TempDir::new("split-v5");
    let path5 = out5.path.join("split.bin");
    let written = cab5
        .extract_file(0, &path5, None)
        .expect("extract v5 split file");
    assert_eq!(written, 50_000);
    assert_eq!(std::fs::read(&path5).unwrap(), binary_payload(50_000));
}

#[test]
fn obfuscated_mszip_payload_decodes() {
    let cab = load("v5_obfuscated_mszip");
    assert_eq!(cab.files[0].flags_description(), "obfuscated, compressed");
    assert_eq!(cab.test_file(0, None).unwrap(), 72_000);
    let out = TempDir::new("obf-mszip");
    let path = out.path.join("secret.bin");
    cab.extract_file(0, &path, None)
        .expect("extract obfuscated");
    assert_eq!(std::fs::read(path).unwrap(), text_payload(72_000));
}

#[test]
fn decodes_utf16_names_for_version_17() {
    let cab = load("v17_utf16");
    assert_eq!(cab.major_version, 17);
    assert_eq!(
        cab.directories,
        vec![
            "Program Files".to_string(),
            "Program Files\\ünïcode dir".to_string()
        ]
    );
    assert_eq!(cab.files[0].name, "Program Files\\ünïcode dir\\café.txt");
    assert_eq!(cab.files[1].name, "Program Files\\plain.txt");
    assert_eq!(cab.test_file(0, None).unwrap(), 19);
    let out = TempDir::new("utf16");
    let stats = cab.extract_all(&out.path, None).expect("extract all");
    assert_eq!(stats.extracted, 2);
    assert_eq!(stats.failed, 0);
    let content = std::fs::read(
        out.path
            .join("Program Files")
            .join("ünïcode dir")
            .join("café.txt"),
    )
    .unwrap();
    assert_eq!(content, "café utf16 content".as_bytes());
}

#[test]
fn follows_linked_file_entries() {
    let cab = load("v6_linked");
    assert_eq!(cab.files.len(), 2);
    assert!(!cab.files[0].is_linked());
    assert!(cab.files[1].is_linked());
    assert_eq!(cab.common_data_files().len(), 2);
    assert_eq!(cab.test_file(1, None).unwrap(), 3000);
    let out = TempDir::new("linked");
    let stats = cab.extract_all(&out.path, None).expect("extract all");
    assert_eq!(stats.extracted, 2);
    assert_eq!(
        std::fs::read(out.path.join("linked.bin")).unwrap(),
        binary_payload(3000)
    );
    assert_eq!(
        std::fs::read(out.path.join("target.bin")).unwrap(),
        binary_payload(3000)
    );
}

#[test]
fn reports_md5_and_size_failures() {
    let bad_md5 = load("v6_bad_md5");
    assert!(bad_md5.test_file(0, None).is_err());
    let stats = bad_md5.test_all().unwrap();
    assert_eq!(stats.tested, 0);
    assert_eq!(stats.failed, 1);
    let out = TempDir::new("bad-md5");
    let stats = bad_md5.extract_all(&out.path, None).unwrap();
    assert_eq!(stats.extracted, 0);
    assert_eq!(stats.failed, 1);

    let overstated = load("v6_overstated");
    assert!(overstated.test_file(0, None).is_err());
}

#[test]
fn rejects_unsafe_names_during_extract_all() {
    let cab = load("v6_unsafe_name");
    let out = TempDir::new("unsafe");
    let stats = cab.extract_all(&out.path, None).expect("extract all");
    assert_eq!(stats.extracted, 1);
    assert_eq!(stats.failed, 1);
    assert_eq!(stats.failures[0].file_index, 1);
    assert_eq!(std::fs::read(out.path.join("good.bin")).unwrap(), b"good");
    assert!(!out.path.join("evil.bin").exists());
}

#[test]
fn rejects_volume_as_header_and_bad_signature() {
    let err = parse_header_file(&fixture_dir("v6_all").join("data1.cab"));
    assert!(err.is_err());
    let mut data = std::fs::read(fixture_dir("v6_all").join("data1.hdr")).unwrap();
    data[0] = b'X';
    assert!(omnizip::microsoft::installshield::parse_header_data(&data, None).is_err());
    assert!(omnizip::microsoft::installshield::parse_header_data(&[0u8; 4], None).is_err());
}

#[test]
fn compression_names_and_types() {
    assert_eq!(Compression::coerce("stored").unwrap(), Compression::Stored);
    assert_eq!(Compression::coerce("none").unwrap(), Compression::Stored);
    assert_eq!(Compression::coerce("deflate").unwrap(), Compression::MsZip);
    assert_eq!(Compression::coerce("LZX").unwrap(), Compression::Lzx);
    assert!(Compression::coerce("quantum").is_err());
    assert_eq!(Compression::from_type(1), Some(Compression::MsZip));
    assert_eq!(Compression::from_type(9), None);
    assert_eq!(Compression::Lzx.id(), 2);
    assert_eq!(Compression::MsZip.name(), "mszip");
}
