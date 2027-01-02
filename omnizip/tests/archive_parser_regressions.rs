#![cfg(all(
    feature = "extraction",
    feature = "zip",
    feature = "tar",
    feature = "cpio",
    feature = "sevenzip",
    feature = "rar",
    feature = "cab",
    feature = "chm",
    feature = "hlp",
    feature = "lit",
    feature = "ole",
    feature = "iso",
    feature = "xar",
    feature = "rpm"
))]
//! 2026 hostile-corpus regression smoke (#987): malformed and truncated
//! archive headers must never panic across every parser and the
//! extraction walker. Fixtures are synthesized in memory (plus small
//! checked-in fixtures) — large third-party CVE corpora are fed through
//! the cargo-fuzz targets under `tests/fuzz/` instead.

use omnizip::archive_core::{ArchiveReader, ArchiveWriter, NewEntry, WriteOptions};
use omnizip::cab::Cabinet;

const MAX_DECODED: u64 = 1 << 20;

fn opts() -> WriteOptions {
    WriteOptions::deterministic().with_mtime(1_700_000_000)
}

fn exercise_reader<R: ArchiveReader>(mut reader: R) {
    let Ok(entries) = reader.entries() else {
        return;
    };
    for (index, entry) in entries.iter().take(16).enumerate() {
        if entry.size.is_some_and(|size| size <= MAX_DECODED) {
            let _ = reader.read_entry(index);
        }
    }
}

fn exercise_all(data: &[u8]) {
    if let Ok(reader) = omnizip::zip::ZipReader::from_bytes(data) {
        exercise_reader(reader);
    }
    if let Ok(reader) = omnizip::tar::TarReader::from_bytes(data) {
        exercise_reader(reader);
    }
    if let Ok(reader) = omnizip::cpio::CpioReader::from_bytes(data) {
        exercise_reader(reader);
    }
    let _ = omnizip::sevenzip::parse_start_header(data);
    if let Ok(reader) = omnizip::sevenzip::reader::SevenZipReader::from_bytes(data) {
        exercise_reader(reader);
    }
    if let Ok(reader) = omnizip::rar::rar5::Rar5Reader::from_bytes(data) {
        exercise_reader(reader);
    }
    if let Ok(reader) = omnizip::rar::rar3::Rar4Reader::from_bytes(data) {
        exercise_reader(reader);
    }
    let _ = omnizip::xar::parse_header(data);
    if let Ok(reader) = omnizip::xar::reader::XarReader::from_bytes(data) {
        exercise_reader(reader);
    }
    let _ = omnizip::rpm::parse_lead(data);
    let _ = omnizip::rpm::parse_header(data, 0);
    if let Ok(reader) = omnizip::rpm::reader::RpmReader::from_bytes(data) {
        exercise_reader(reader);
    }
    if let Ok(reader) = omnizip::iso::reader::IsoReader::from_bytes(data) {
        exercise_reader(reader);
    }
    let _ = omnizip::ole::parse_header(data);
    if let Ok(reader) = omnizip::ole::reader::OleReader::from_bytes(data) {
        exercise_reader(reader);
    }
    if let Ok(msi) = omnizip::ole::msi::MsiReader::from_bytes(data) {
        let _ = msi.file_rows();
        let _ = msi.media_rows();
        let _ = msi.component_dirs();
        let _ = msi.directory_paths();
        let _ = msi.install_entries();
    }
    if let Ok(chm) = omnizip::chm::Chm::from_bytes(data) {
        let _ = chm.find("index.html");
        if chm.files.iter().take(8).map(|f| f.length).sum::<u64>() <= MAX_DECODED {
            let _ = chm.extract_all();
        }
    }
    if let Ok(lit) = omnizip::lit::Lit::from_bytes(data) {
        let _ = lit.list_files(false);
        let _ = lit.section_data(0);
    }
    let _ = omnizip::hlp::detect_format(data);
    let _ = omnizip::hlp::QuickHelp::from_bytes(data);
    let _ = omnizip::hlp::WinHelp::from_bytes(data);
    let _ = omnizip::hlp::Hlp::from_bytes(data);
    if let Ok(cab) = Cabinet::parse(data.to_vec()) {
        for folder in 0..cab.folders.len().min(4) {
            let _ = cab.folder_blocks(folder);
            let declared: u64 = cab
                .files
                .iter()
                .filter(|f| usize::from(f.folder) == folder)
                .map(|f| u64::from(f.size))
                .sum();
            if declared <= MAX_DECODED {
                let _ = cab.folder_stream(folder);
            }
        }
        if cab.files.iter().map(|f| u64::from(f.size)).sum::<u64>() <= MAX_DECODED {
            let _ = cab.extract_all();
        }
        let _ = cab.extract_all_salvage();
    }
    let _ = Cabinet::parse_salvage(data.to_vec());
    let _ = Cabinet::search(data);
    if data.len() <= 4096 {
        let _ = omnizip::extraction::detect_bytes(data);
        let mut out = Vec::new();
        let _ = omnizip::extraction::extract_once(data, "fuzz.bin", 0, &mut out);
        let _ = omnizip::extraction::extract_recursive(data, "fuzz.bin");
    }
}

fn zip_bytes() -> Vec<u8> {
    let o = opts();
    let mut w = omnizip::zip::ZipWriter::new();
    w.add_file(&NewEntry::file("a.txt", &o), b"hello", &o)
        .unwrap();
    w.finish_bytes().unwrap()
}

fn tar_bytes() -> Vec<u8> {
    let o = opts();
    let mut w = omnizip::tar::TarWriter::new();
    w.add_file(&NewEntry::file("a.txt", &o), b"hello", &o)
        .unwrap();
    w.finish_bytes().unwrap()
}

fn cpio_bytes() -> Vec<u8> {
    let o = opts();
    let mut w = omnizip::cpio::CpioWriter::new();
    w.add_file(&NewEntry::file("a.txt", &o), b"hello", &o)
        .unwrap();
    w.finish_bytes().unwrap()
}

fn sevenzip_bytes() -> Vec<u8> {
    let o = opts();
    let mut w = omnizip::sevenzip::writer::SevenZipWriter::new(
        omnizip::sevenzip::writer::SevenZipMethod::Deflate,
    );
    w.add_file(&NewEntry::file("a.txt", &o), b"hello", &o)
        .unwrap();
    w.finish_bytes(&o).unwrap()
}

fn rar5_bytes() -> Vec<u8> {
    let o = opts();
    let mut w = omnizip::rar::rar5::Rar5Writer::new();
    w.add_file(&NewEntry::file("a.txt", &o), b"hello", &o)
        .unwrap();
    w.finish_bytes(&o).unwrap()
}

fn xar_bytes() -> Vec<u8> {
    let o = opts();
    let mut w = omnizip::xar::writer::XarWriter::new();
    w.add_file(&NewEntry::file("a.txt", &o), b"hello", &o)
        .unwrap();
    w.finish_bytes(&o).unwrap()
}

fn rpm_bytes() -> Vec<u8> {
    let o = opts();
    let mut w = omnizip::rpm::writer::RpmWriter::new("pkg", "1.0", "1");
    w.add_file(&NewEntry::file("a.txt", &o), b"hello", &o)
        .unwrap();
    w.finish_bytes(&o).unwrap()
}

fn iso_bytes() -> Vec<u8> {
    let o = opts();
    let mut w = omnizip::iso::writer::IsoWriter::new("VOL");
    w.add_file(&NewEntry::file("a.txt", &o), b"hello", &o)
        .unwrap();
    w.finish_bytes(&o).unwrap()
}

fn ole_bytes() -> Vec<u8> {
    let o = opts();
    let mut w = omnizip::ole::writer::OleWriter::new();
    w.add_file(&NewEntry::file("a.txt", &o), b"hello", &o)
        .unwrap();
    w.finish_bytes().unwrap()
}

#[test]
fn truncated_valid_archives_never_panic() {
    let archives: Vec<(&str, Vec<u8>)> = vec![
        ("zip", zip_bytes()),
        ("tar", tar_bytes()),
        ("cpio", cpio_bytes()),
        ("7z", sevenzip_bytes()),
        ("rar5", rar5_bytes()),
        ("xar", xar_bytes()),
        ("rpm", rpm_bytes()),
        ("iso", iso_bytes()),
        ("ole", ole_bytes()),
    ];
    for (name, bytes) in archives {
        assert!(!bytes.is_empty(), "{name} builder produced nothing");
        let mut lengths: Vec<usize> = (0..=bytes.len().min(512)).collect();
        for fraction in [bytes.len() / 4, bytes.len() / 2, bytes.len() - 1] {
            lengths.push(fraction);
        }
        lengths.sort_unstable();
        lengths.dedup();
        for len in lengths {
            exercise_all(&bytes[..len]);
        }
    }
}

#[test]
fn malformed_archive_headers_never_panic() {
    let mut cases: Vec<Vec<u8>> = Vec::new();

    // ZIP: local header with huge sizes, EOCD with max counts, ZIP64
    // locator/EOCD with overflowing offsets.
    let mut zip = b"PK\x03\x04".to_vec();
    zip.extend_from_slice(&[
        0x2d, 0x00, 0x00, 0x00, 0x08, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        0xff, 0xff, 0xff, 0x04, 0x00, 0x00, 0x00,
    ]);
    zip.extend_from_slice(b"../../../etc/passwd");
    cases.push(zip);
    let mut eocd = b"PK\x05\x06".to_vec();
    eocd.extend_from_slice(&[0u8; 18]);
    eocd.extend_from_slice(&[0xff; 4]);
    cases.push(eocd);
    cases.push([b"PK\x06\x06".as_slice(), &[0xff; 52]].concat());

    // TAR: ustar header with an overflowing octal size, GNU base-256
    // negative size, and a longname entry claiming a huge payload.
    let mut tar = vec![0u8; 512];
    tar[..13].copy_from_slice(b"../../escaped");
    tar[100..108].copy_from_slice(b"0000755\0");
    tar[124..136].copy_from_slice(b"777777777777");
    tar[257..263].copy_from_slice(b"ustar\0");
    cases.push(tar);
    let mut tar_base256 = vec![0u8; 512];
    tar_base256[..4].copy_from_slice(b"name");
    tar_base256[124] = 0x80;
    tar_base256[125..136].copy_from_slice(&[0xff; 11]);
    cases.push(tar_base256);
    let mut tar_long = vec![0u8; 512];
    tar_long[..2].copy_from_slice(b"./");
    tar_long[124..136].copy_from_slice(b"777777777777");
    tar_long[156] = b'L';
    tar_long[257..263].copy_from_slice(b"ustar\0");
    cases.push(tar_long);

    // 7z: valid magic + start header with maxed next-header offset/size.
    let mut seven = b"7z\xbc\xaf\x27\x1c".to_vec();
    seven.extend_from_slice(&0u8.to_le_bytes());
    seven.extend_from_slice(&u64::MAX.to_le_bytes());
    seven.extend_from_slice(&u64::MAX.to_le_bytes());
    seven.extend_from_slice(&0u32.to_le_bytes());
    cases.push(seven);

    // RAR5: magic + oversized vint block header.
    let mut rar5 = b"Rar!\x1a\x07\x01\x00".to_vec();
    rar5.extend_from_slice(&[0xff; 24]);
    cases.push(rar5);
    // RAR5: small header_size with a u64::MAX data_size vint (used to
    // overflow `header_end + data_size` in debug builds).
    let mut rar5_overflow = b"Rar!\x1a\x07\x01\x00".to_vec();
    rar5_overflow.extend_from_slice(&[0u8; 4]); // CRC
    rar5_overflow.push(5); // header_size vint
    rar5_overflow.push(1); // MAIN block kind
    rar5_overflow.push(2); // flags: DATA_AREA
    rar5_overflow.extend_from_slice(&[0xff; 9]);
    rar5_overflow.push(0x01); // u64::MAX data_size vint
    cases.push(rar5_overflow);
    // RAR4: magic + file header with huge packed size.
    let mut rar4 = b"Rar!\x1a\x07\x00".to_vec();
    rar4.extend_from_slice(&[0xff; 24]);
    cases.push(rar4);

    // CAB: MSCF + reserved + maxed cabinet size / folder count.
    let mut cab = b"MSCF\0\0\0\0".to_vec();
    cab.extend_from_slice(&[0u8; 8]);
    cab.extend_from_slice(&u32::MAX.to_le_bytes());
    cab.extend_from_slice(&u32::MAX.to_le_bytes());
    cab.extend_from_slice(&[0xff; 16]);
    cases.push(cab);

    // CHM: ITSF header with maxed lengths/offsets.
    let mut chm = b"ITSF".to_vec();
    chm.extend_from_slice(&[3, 0, 0, 0]);
    chm.extend_from_slice(&[0xff; 48]);
    cases.push(chm);

    // HLP: QuickHelp "LN" and WinHelp magics with huge offsets.
    let mut qh = b"LN".to_vec();
    qh.extend_from_slice(&[0xff; 40]);
    cases.push(qh);
    let mut wh = vec![0xF3, 0x35, 0x00, 0x00];
    wh.extend_from_slice(&[0xff; 64]);
    cases.push(wh);

    // LIT: ITOLITLS header with maxed lengths.
    let mut lit = b"ITOLITLS".to_vec();
    lit.extend_from_slice(&[0xff; 64]);
    cases.push(lit);

    // OLE: CFB header with illegal sector shifts and maxed FAT counts.
    let mut ole = omnizip::ole::MAGIC.to_vec();
    ole.extend_from_slice(&[0u8; 16]);
    ole.extend_from_slice(&0xFFFFu16.to_le_bytes());
    ole.extend_from_slice(&0xFFFFu16.to_le_bytes());
    ole.extend_from_slice(&[0xff; 32]);
    cases.push(ole);
    // OLE: valid byte order but an illegal sector shift (0xFFFF)
    // used to overflow `1usize << shift` in CfbHeader::sector_size.
    let mut ole_shift = vec![0u8; 512];
    ole_shift[..8].copy_from_slice(&omnizip::ole::MAGIC);
    ole_shift[0x1C..0x1E].copy_from_slice(&0xFFFEu16.to_le_bytes());
    ole_shift[0x1E..0x20].copy_from_slice(&0xFFFFu16.to_le_bytes());
    ole_shift[0x20..0x22].copy_from_slice(&6u16.to_le_bytes());
    cases.push(ole_shift);

    // ISO: 40 KiB image whose volume descriptor claims a maxed extent.
    let mut iso = vec![0u8; 40 * 1024];
    iso[16 * 2048..16 * 2048 + 6].copy_from_slice(&[1, b'C', b'D', b'0', b'0', b'1']);
    iso[16 * 2048 + 128..16 * 2048 + 132].copy_from_slice(&0xFFFFu32.to_le_bytes());
    cases.push(iso);

    // XAR: magic + header size/version maxed.
    let mut xar = b"xar!".to_vec();
    xar.extend_from_slice(&[0xff; 24]);
    cases.push(xar);

    // RPM: lead magic + signature header with maxed index counts.
    let mut rpm = omnizip::rpm::LEAD_MAGIC.to_vec();
    rpm.extend_from_slice(&[0xff; 92]);
    cases.push(rpm);
    let mut rpm_hdr = vec![0u8; 96];
    rpm_hdr[..4].copy_from_slice(&omnizip::rpm::LEAD_MAGIC);
    rpm_hdr.extend_from_slice(&omnizip::rpm::HEADER_MAGIC);
    rpm_hdr.extend_from_slice(&0xFFFF_FFFFu32.to_be_bytes());
    rpm_hdr.extend_from_slice(&0xFFFF_FFFFu32.to_be_bytes());
    cases.push(rpm_hdr);

    for case in &cases {
        exercise_all(case);
        for len in [0usize, 1, 2, 4, 8, 16, case.len() / 2, case.len()] {
            exercise_all(&case[..len.min(case.len())]);
        }
    }
}

/// Exact crash artifacts from nightly libFuzzer run 53128585917
/// (issues #1099–#1102). Keeping the bytes in the tree makes each crash
/// reproducible in a stable-toolchain test run (including CI's
/// overflow-checked smoke job) instead of waiting on nightly fuzzing.
const FUZZ_CRASH_RAR: &[u8] = include_bytes!("fixtures/fuzz_regressions/rar.bin");
const FUZZ_CRASH_CAB: &[u8] = include_bytes!("fixtures/fuzz_regressions/cab.bin");
const FUZZ_CRASH_RPM: &[u8] = include_bytes!("fixtures/fuzz_regressions/rpm.bin");
const FUZZ_CRASH_RAR_VM_CODE: &[u8] = include_bytes!("fixtures/fuzz_regressions/rar_vm_code.bin");
#[cfg(feature = "brotli")]
const FUZZ_CRASH_BROTLI: &[u8] =
    include_bytes!("fixtures/fuzz_regressions/brotli_decode_no_panic.bin");

#[test]
fn nightly_fuzz_crash_inputs_never_panic() {
    // #1099: RAR4 subblock header shorter than its packed-size field.
    let rar = FUZZ_CRASH_RAR;
    if let Ok(reader) = omnizip::rar::rar5::Rar5Reader::from_bytes(rar) {
        exercise_reader(reader);
    }
    if let Ok(reader) = omnizip::rar::rar3::Rar4Reader::from_bytes(rar) {
        exercise_reader(reader);
    }
    assert!(matches!(
        omnizip::rar::rar3::Rar4Reader::from_bytes(rar),
        Err(omnizip::archive_core::ArchiveError::InvalidArchive(_))
    ));

    // #1100: CAB Quantum match length exceeding the frame budget.
    let cab = FUZZ_CRASH_CAB;
    if let Ok(cab) = Cabinet::parse(cab.to_vec()) {
        for folder in 0..cab.folders.len() {
            let _ = cab.folder_blocks(folder);
            let output_length = cab
                .files
                .iter()
                .filter(|f| usize::from(f.folder) == folder)
                .map(|f| u64::from(f.folder_offset) + u64::from(f.size))
                .max()
                .unwrap_or(0);
            if output_length <= MAX_DECODED {
                let _ = cab.folder_stream(folder);
                let _ = cab.extract_all();
            }
        }
        let _ = cab.extract_all_salvage();
    }
    let _ = Cabinet::parse_salvage(cab.to_vec());
    let _ = Cabinet::search(cab);

    // #1102: RPM gzip payload whose FEXTRA length runs past the member
    // (panicked in gzip header parsing via RpmReader::entries).
    let rpm = FUZZ_CRASH_RPM;
    let _ = omnizip::rpm::parse_lead(rpm);
    let _ = omnizip::rpm::parse_header(rpm, 0);
    let _ = omnizip::rpm::parse_header(rpm, 96);
    if let Ok(reader) = omnizip::rpm::reader::RpmReader::from_bytes(rpm) {
        exercise_reader(reader);
    }

    // #1125: RAR3 VM code longer than the remaining input; the byte
    // loop ignored a failed refill and walked past the sliding buffer.
    let rar_vm = FUZZ_CRASH_RAR_VM_CODE;
    if let Ok(reader) = omnizip::rar::rar5::Rar5Reader::from_bytes(rar_vm) {
        exercise_reader(reader);
    }
    if let Ok(reader) = omnizip::rar::rar3::Rar4Reader::from_bytes(rar_vm) {
        exercise_reader(reader);
    }
}

#[cfg(feature = "brotli")]
#[test]
fn nightly_fuzz_crash_brotli_decode_no_panic() {
    use omnizip::codecs::Codec;
    let codec = omnizip::brotli::BrotliCodec::new();
    // #1101: large-window distance code shifted past i32 width in
    // decode_distance_from_code. Malformed input must return an error.
    assert!(codec.decompress(FUZZ_CRASH_BROTLI, 65536).is_err());
}
