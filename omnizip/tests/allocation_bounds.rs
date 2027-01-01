#![cfg(all(
    feature = "extraction",
    feature = "zip",
    feature = "tar",
    feature = "cpio",
    feature = "sevenzip",
    feature = "rar",
    feature = "xar",
    feature = "rpm",
    feature = "iso",
    feature = "ole",
    feature = "cab",
    feature = "chm",
    feature = "lit",
    feature = "hlp",
    feature = "lha",
    feature = "warc",
    feature = "ar",
    feature = "par2",
    feature = "mtree"
))]
//! Hostile declared-size / high-ratio allocation bounds (issue #1088).
//!
//! Every case builds a small hostile archive whose header claims a huge
//! uncompressed size or a compression bomb, then runs the extract/read
//! path and asserts that it fails with a security/limit error before
//! producing or writing anything near the claimed size. Declared sizes
//! are far larger than the actual payload where the format permits, so
//! an unbounded pre-allocation or decode cannot silently succeed.

use std::path::PathBuf;

use omnizip::archive_core::security::SecurityPolicy;
use omnizip::archive_core::write_options::WriteOptions;
use omnizip::archive_core::{ArchiveError, ArchiveReader, ArchiveWriter, NewEntry};

fn zeros(len: usize) -> Vec<u8> {
    vec![0u8; len]
}

fn opts() -> WriteOptions {
    WriteOptions::deterministic().with_mtime(1_700_000_000)
}

fn temp_dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!(
        "ozip-alloc-bounds-{tag}-{}-{}",
        std::process::id(),
        std::thread::current().name().unwrap_or("t")
    ));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn assert_security(label: &str, err: &ArchiveError) {
    assert!(
        matches!(err, ArchiveError::Security(_)),
        "{label}: expected Security error, got {err:?}"
    );
}

fn small_cap_policy() -> SecurityPolicy {
    SecurityPolicy {
        max_entry_size: Some(64 << 10),
        max_total_size: None,
        max_ratio: None,
        ..SecurityPolicy::default()
    }
}

#[test]
fn zip_extract_to_prevalidates_declared_size_and_ratio() {
    let data = zeros(4 << 20);
    let o = opts();
    let mut w = omnizip::zip::ZipWriter::new().with_method(omnizip::zip::ZipMethod::Deflate);
    w.add_file(&NewEntry::file("bomb.bin", &o), &data, &o)
        .unwrap();
    let bytes = w.finish_bytes().unwrap();
    let out = temp_dir("zip");

    // Declared 4 MiB over a 64 KiB cap: rejected in the pre-pass.
    let mut reader = omnizip::zip::ZipReader::from_bytes(&bytes).unwrap();
    let err = reader
        .extract_to(&out, &small_cap_policy())
        .expect_err("zip declared size over cap must be rejected");
    assert_security("zip declared size", &err);
    assert!(!out.join("bomb.bin").exists());

    // High compression ratio above the grace floor: rejected pre-read.
    let mut reader = omnizip::zip::ZipReader::from_bytes(&bytes).unwrap();
    let ratio_policy = SecurityPolicy {
        max_entry_size: Some(8 << 20),
        max_total_size: None,
        max_ratio: Some(10),
        ratio_grace_bytes: 1024,
        ..SecurityPolicy::default()
    };
    let err = reader
        .extract_to(&out, &ratio_policy)
        .expect_err("zip ratio over cap must be rejected");
    assert_security("zip ratio", &err);
    assert!(err.to_string().contains("compression ratio"), "{err}");
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn tar_extract_to_rejects_declared_size() {
    let data = zeros(2 << 20);
    let o = opts();
    let mut w = omnizip::tar::TarWriter::new();
    w.add_file(&NewEntry::file("big.bin", &o), &data, &o)
        .unwrap();
    let bytes = w.finish_bytes().unwrap();
    let mut reader = omnizip::tar::TarReader::from_bytes(&bytes).unwrap();
    let out = temp_dir("tar");
    let err = reader
        .extract_to(&out, &small_cap_policy())
        .expect_err("tar declared size over cap must be rejected");
    assert_security("tar declared size", &err);
    assert!(!out.join("big.bin").exists());
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn cpio_extract_to_rejects_huge_declared_size() {
    let o = opts();
    let mut w = omnizip::cpio::CpioWriter::new();
    w.add_file(&NewEntry::file("a.txt", &o), b"hello", &o)
        .unwrap();
    let mut bytes = w.finish_bytes().unwrap();
    // newc header: filesize is the 7th 8-hex field, at byte offset
    // 6 (magic) + 6 fields * 8 = 54.
    let huge = format!("{:08x}", 0x4000_0000u32);
    bytes[54..62].copy_from_slice(huge.as_bytes());
    let mut reader = omnizip::cpio::CpioReader::from_bytes(&bytes).unwrap();
    let out = temp_dir("cpio");
    let policy = SecurityPolicy {
        max_entry_size: Some(4096),
        max_total_size: None,
        max_ratio: None,
        ..SecurityPolicy::default()
    };
    let err = reader
        .extract_to(&out, &policy)
        .expect_err("cpio 1 GiB declared size must be rejected");
    assert_security("cpio declared size", &err);
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn lha_rejects_high_ratio_declared_size() {
    // Level-0 stored header declaring 1 GiB original / 5 bytes compressed.
    let mut h = Vec::new();
    h.push(0u8); // size placeholder
    h.push(0u8); // checksum placeholder
    h.extend_from_slice(b"-lh0-");
    h.extend_from_slice(&5u32.to_le_bytes()); // compressed size
    h.extend_from_slice(&0x4000_0000u32.to_le_bytes()); // original size
    h.extend_from_slice(&0u32.to_le_bytes()); // DOS time
    h.push(0x20); // attr
    h.push(0); // level 0
    h.push(1); // name len
    h.push(b'a');
    h.extend_from_slice(&0u16.to_le_bytes()); // crc (not reached)
    h[0] = (h.len() - 2) as u8;
    let sum: u8 = h[2..].iter().fold(0u8, |a, b| a.wrapping_add(*b));
    h[1] = sum;
    h.extend_from_slice(b"hello");
    let mut reader = omnizip::lha::LhaReader::from_bytes(&h).unwrap();
    let out = temp_dir("lha");
    let err = reader
        .extract_to(&out, &SecurityPolicy::default())
        .expect_err("lha 1 GiB declared size must be rejected");
    assert_security("lha ratio", &err);
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn warc_and_ar_prevalidate_declared_size() {
    let o = opts();
    let data = zeros(2 << 20);
    let policy = small_cap_policy();

    let mut w = omnizip::warc::WarcWriter::new();
    w.add_file(&NewEntry::file("big.bin", &o), &data, &o)
        .unwrap();
    let bytes = w.finish_bytes().unwrap();
    let mut reader = omnizip::warc::WarcReader::from_bytes(&bytes).unwrap();
    let out = temp_dir("warc");
    let err = reader
        .extract_to(&out, &policy)
        .expect_err("warc declared size over cap must be rejected");
    assert_security("warc declared size", &err);

    let mut w = omnizip::ar::ArWriter::new();
    w.add_file(&NewEntry::file("big.bin", &o), &data, &o)
        .unwrap();
    let bytes = w.finish_bytes().unwrap();
    let mut reader = omnizip::ar::ArReader::from_bytes(&bytes).unwrap();
    let out2 = temp_dir("ar");
    let err = reader
        .extract_to(&out2, &policy)
        .expect_err("ar declared size over cap must be rejected");
    assert_security("ar declared size", &err);
    let _ = std::fs::remove_dir_all(&out);
    let _ = std::fs::remove_dir_all(&out2);
}

#[test]
fn rpm_payload_bomb_is_bounded_before_allocation() {
    let data = zeros(16 << 20);
    let o = opts();
    let mut w = omnizip::rpm::writer::RpmWriter::new("pkg", "1.0", "1");
    w.add_file(&NewEntry::file("usr/share/big.bin", &o), &data, &o)
        .unwrap();
    let bytes = w.finish_bytes(&o).unwrap();
    let mut reader = omnizip::rpm::reader::RpmReader::from_bytes(&bytes).unwrap();
    let out = temp_dir("rpm");
    let policy = SecurityPolicy {
        max_entry_size: Some(64 << 10),
        max_total_size: Some(1 << 20),
        max_ratio: Some(100),
        ratio_grace_bytes: 1024,
        ..SecurityPolicy::default()
    };
    let err = reader
        .extract_to(&out, &policy)
        .expect_err("rpm payload bomb must be rejected before full expansion");
    assert_security("rpm payload bomb", &err);
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn sevenzip_prevalidates_and_caps_folder_decode() {
    let data = zeros(2 << 20);
    let o = opts();
    let mut w = omnizip::sevenzip::writer::SevenZipWriter::new(
        omnizip::sevenzip::writer::SevenZipMethod::Lzma2,
    );
    w.add_file(&NewEntry::file("big.bin", &o), &data, &o)
        .unwrap();
    let bytes = w.finish_bytes(&o).unwrap();
    let mut reader = omnizip::sevenzip::reader::SevenZipReader::from_bytes(&bytes).unwrap();
    let out = temp_dir("7z");
    let err = reader
        .extract_to(&out, &small_cap_policy())
        .expect_err("7z declared size over cap must be rejected");
    assert_security("7z declared size", &err);

    // Decoder-level cap: a lying folder unpack size of 4 KiB while the
    // LZMA2 stream decodes from 2 MiB of zeros must stop at 4 KiB.
    let folder = reader.stream_info.folders[0].clone();
    let pack_size = reader.stream_info.pack_sizes[0] as usize;
    let packed = &bytes
        [omnizip::sevenzip::START_HEADER_SIZE..omnizip::sevenzip::START_HEADER_SIZE + pack_size];
    let mut lying = folder;
    lying.unpack_sizes = vec![4096];
    let result =
        omnizip::sevenzip::reader::decode_folder_with_limit(&lying, packed, None, 4096, Some(4096));
    assert!(
        result.is_err(),
        "7z decoder must refuse to expand the 2 MiB stream past 4 KiB"
    );
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn rar4_and_rar5_prevalidate_declared_size() {
    let data = zeros(2 << 20);
    let o = opts();
    let policy = small_cap_policy();

    let mut w = omnizip::rar::rar5::Rar5Writer::new();
    w.add_file(&NewEntry::file("big.bin", &o), &data, &o)
        .unwrap();
    let bytes = w.finish_bytes(&o).unwrap();
    let mut reader = omnizip::rar::rar5::Rar5Reader::from_bytes(&bytes).unwrap();
    let out = temp_dir("rar5");
    let err = reader
        .extract_to(&out, &policy)
        .expect_err("rar5 declared size over cap must be rejected");
    assert_security("rar5 declared size", &err);

    let mut w = omnizip::rar::rar3_writer::Rar4Writer::new();
    w.add_file(&NewEntry::file("big.bin", &o), &data, &o)
        .unwrap();
    let bytes = w.finish_bytes(&o).unwrap();
    let mut reader = omnizip::rar::rar3::Rar4Reader::from_bytes(&bytes).unwrap();
    let out2 = temp_dir("rar4");
    let err = reader
        .extract_to(&out2, &policy)
        .expect_err("rar4 declared size over cap must be rejected");
    assert_security("rar4 declared size", &err);
    let _ = std::fs::remove_dir_all(&out);
    let _ = std::fs::remove_dir_all(&out2);
}

#[test]
fn xar_iso_ole_reject_declared_size() {
    let o = opts();
    let data = zeros(2 << 20);
    let policy = small_cap_policy();

    let mut w = omnizip::xar::writer::XarWriter::new();
    w.add_file(&NewEntry::file("big.bin", &o), &data, &o)
        .unwrap();
    let bytes = w.finish_bytes(&o).unwrap();
    let mut r = omnizip::xar::reader::XarReader::from_bytes(&bytes).unwrap();
    let out = temp_dir("xar");
    let err = r
        .extract_to(&out, &policy)
        .expect_err("xar declared size over cap must be rejected");
    assert_security("xar declared size", &err);

    let mut w = omnizip::iso::writer::IsoWriter::new("VOL");
    w.add_file(&NewEntry::file("big.bin", &o), &data, &o)
        .unwrap();
    let bytes = w.finish_bytes(&o).unwrap();
    let mut r = omnizip::iso::reader::IsoReader::from_bytes(&bytes).unwrap();
    let out2 = temp_dir("iso");
    let err = r
        .extract_to(&out2, &policy)
        .expect_err("iso declared size over cap must be rejected");
    assert_security("iso declared size", &err);

    let mut w = omnizip::ole::writer::OleWriter::new();
    w.add_file(&NewEntry::file("big.bin", &o), &data, &o)
        .unwrap();
    let bytes = w.finish_bytes().unwrap();
    let mut r = omnizip::ole::reader::OleReader::from_bytes(&bytes).unwrap();
    let out3 = temp_dir("ole");
    let err = r
        .extract_to(&out3, &policy)
        .expect_err("ole declared size over cap must be rejected");
    assert_security("ole declared size", &err);
    let _ = std::fs::remove_dir_all(&out);
    let _ = std::fs::remove_dir_all(&out2);
    let _ = std::fs::remove_dir_all(&out3);
}

#[test]
fn ole_mini_stream_output_never_reaches_declared_size() {
    let o = opts();
    let mut w = omnizip::ole::writer::OleWriter::new();
    w.add_file(&NewEntry::file("a.txt", &o), b"hello", &o)
        .unwrap();
    let mut bytes = w.finish_bytes().unwrap();
    // Patch the "a.txt" directory entry's declared size to 1 GiB and
    // raise mini_stream_cutoff so the stream routes through read_mini.
    let needle: Vec<u8> = "a.txt".encode_utf16().flat_map(u16::to_le_bytes).collect();
    let pos = bytes
        .windows(needle.len())
        .position(|w| w == needle)
        .expect("directory entry name");
    bytes[pos + 120..pos + 128].copy_from_slice(&(1u64 << 30).to_le_bytes());
    bytes[0x38..0x3C].copy_from_slice(&u32::MAX.to_le_bytes());
    let mut r = omnizip::ole::reader::OleReader::from_bytes(&bytes).unwrap();
    let out = temp_dir("ole-mini");
    let policy = SecurityPolicy {
        max_entry_size: Some(2 << 30),
        max_total_size: Some(4 << 30),
        max_ratio: None,
        ..SecurityPolicy::default()
    };
    match r.extract_to(&out, &policy) {
        Ok(()) => {
            let written = std::fs::metadata(out.join("a.txt"))
                .map(|m| m.len())
                .unwrap_or(0);
            assert!(
                written < 4096,
                "OLE mini stream wrote {written} bytes for a 1 GiB declared size"
            );
        }
        Err(err) => assert_security("ole mini stream", &err),
    }
    let _ = std::fs::remove_dir_all(&out);
}

#[test]
fn cab_chm_lit_hlp_legacy_decoders_are_bounded() {
    let data = zeros(2 << 20);

    // CAB: declared 2 MiB folder, limit 1 KiB.
    let mut w = omnizip::cab::writer::CabWriter::new();
    w.set_compression(omnizip::cab::writer::WriterCompression::MsZip);
    w.add_file("big.bin", data.clone());
    let bytes = w.build().unwrap();
    let cab = omnizip::cab::Cabinet::parse(bytes).unwrap();
    assert!(
        cab.extract_all_with_limit(Some(1024)).is_err(),
        "CAB must reject declared 2 MiB over 1 KiB"
    );

    // CHM: a real archive whose file exceeds the limit.
    let mut w = omnizip::chm::writer::ChmWriter::new();
    w.add_file("big.txt", data.clone());
    let bytes = w.build().unwrap();
    let chm = omnizip::chm::Chm::from_bytes(&bytes).unwrap();
    assert!(
        chm.extract_file_with_limit(0, Some(1024)).is_err(),
        "CHM must reject the over-limit file"
    );

    // LIT: a real archive whose file exceeds the limit.
    let mut w = omnizip::lit::writer::LitWriter::new();
    w.add_file("/big.txt", data.clone());
    let bytes = w.build().unwrap();
    let lit = omnizip::lit::Lit::from_bytes(&bytes).unwrap();
    let name = lit.list_files(false)[0].internal_name.clone();
    assert!(
        lit.extract_file_with_limit(&name, Some(1024)).is_err(),
        "LIT must reject the over-limit file"
    );

    // HLP Zeck LZ77: huge declared output stops at the input's output.
    let input = [0u8; 16];
    let decoded = omnizip::hlp::zeck_lz77_decompress(&input, 1 << 40).expect("zeck decode");
    assert!(
        decoded.len() < 64,
        "unexpected zeck output {}",
        decoded.len()
    );
}

#[test]
fn par2_huge_block_size_is_rejected() {
    use omnizip::par2::{RecoverySet, TrackedFile};
    let file = TrackedFile {
        file_id: [1u8; 16],
        name: "big.bin".into(),
        length: 4,
        hash_full: [0u8; 16],
        hash16k: [0u8; 16],
        slices: vec![(0, [0u8; 16])],
    };
    let set = RecoverySet {
        set_id: [0u8; 16],
        block_size: 1u64 << 40,
        files: vec![file.clone()],
        recoverable_count: 1,
        recovery: vec![],
    };
    let status = omnizip::par2::verify::verify_file(&file, Some(b"abcd"), 1usize << 40);
    assert!(matches!(
        status,
        omnizip::par2::verify::FileStatus::Damaged(_)
    ));

    let result = omnizip::par2::verify::repair_file(&set, &file, b"abcd", &[]);
    assert!(result.is_err(), "PAR2 repair must reject absurd block size");
}

#[test]
fn mtree_manifest_claims_do_not_allocate() {
    // mtree is a manifest: no payload decode, only parsed metadata.
    let manifest = b"#mtree\n./big.bin type=file size=1099511627776 mode=0644\n";
    let tree = omnizip::mtree::MtreeSpec::from_bytes(manifest).expect("parse mtree");
    assert_eq!(tree.entries().len(), 1);
}
