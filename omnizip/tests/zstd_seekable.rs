#![cfg(feature = "zstd")]
//! Zstandard seekable-format integration tests: writer/reader round-trips,
//! random access, corruption handling, frozen reference fixtures and
//! `zstd` CLI / contrib seekable-tool interoperability.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use omnizip::zstd::seekable::{
    SeekableError, SeekableOptions, SeekableReader, SeekableWriter, MAX_FRAME_DECOMPRESSED_SIZE,
    SEEKABLE_MAGIC, SEEK_TABLE_FRAME_MAGIC,
};
use omnizip::zstd::{compress_seekable, decompress_seekable, xxhash, ZstdLevel};

const SEEKABLE_REF_ZST: &[u8] = include_bytes!("fixtures/zstd/seekable_ref.zst");
const SEEKABLE_REF_RAW: &[u8] = include_bytes!("fixtures/zstd/seekable_ref.raw");

fn corpus(n: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(n + 64);
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    while out.len() < n {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        if out.len() % 37 < 20 {
            out.extend_from_slice(format!("row{:05}:{};", out.len(), x % 997).as_bytes());
        } else {
            out.push((x >> 32) as u8);
        }
    }
    out.truncate(n);
    out
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("omnizip-zstd-{}-{tag}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn zstd_available() -> bool {
    Command::new("zstd")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn reference_seekable_decompressor() -> Option<PathBuf> {
    std::env::var_os("OMNIZIP_ZSTDSEEK_DECOMPRESS")
        .map(PathBuf::from)
        .filter(|path| path.is_file())
}

fn sample_options(chunk_size: usize, checksum: bool) -> SeekableOptions {
    SeekableOptions {
        chunk_size,
        level: ZstdLevel::Fast,
        checksum,
    }
}

#[test]
fn reference_fixture_decodes_all_frames_and_ranges() {
    let reader = SeekableReader::new(SEEKABLE_REF_ZST).expect("parse reference fixture");
    assert_eq!(reader.frame_count(), 3);
    assert!(reader.has_checksum());
    assert_eq!(reader.uncompressed_size(), SEEKABLE_REF_RAW.len() as u64);
    assert_eq!(
        reader.seek_table_offset() + 8 + 3 * 12 + 9,
        SEEKABLE_REF_ZST.len()
    );
    assert_eq!(
        reader.decompress_all().expect("all frames"),
        SEEKABLE_REF_RAW
    );

    // Each frame's decoded bytes match the corresponding plaintext slice.
    let mut pos = 0usize;
    for (i, entry) in reader.entries().iter().enumerate() {
        let plain = reader.decode_frame(i).expect("frame");
        assert_eq!(plain.len(), entry.decompressed_size as usize);
        assert_eq!(plain, &SEEKABLE_REF_RAW[pos..pos + plain.len()]);
        pos += plain.len();
        assert_eq!(
            entry.checksum,
            Some(xxhash::zstd_frame_checksum(&plain)),
            "frame {i} seek-table checksum"
        );
    }
    assert_eq!(pos, SEEKABLE_REF_RAW.len());

    // Random-access ranges spanning frame boundaries.
    for (start, len) in [
        (0usize, 100usize),
        (4_095, 2),
        (4_096, 4_096),
        (8_191, 4_097),
        (11_500, 10_000),
    ] {
        let got = reader.decompress_range(start as u64, len).expect("range");
        let end = (start + len).min(SEEKABLE_REF_RAW.len());
        assert_eq!(got, &SEEKABLE_REF_RAW[start..end], "range {start}+{len}");
    }
    assert_eq!(
        reader.decompress_range(12_000, 10).expect("clamped"),
        Vec::<u8>::new()
    );
    assert!(matches!(
        reader.decompress_range(12_001, 1),
        Err(SeekableError::OutOfBounds { .. })
    ));

    // A standard Zstandard decoder skips the trailing seek-table frame
    // and decodes the concatenated frames as a normal multi-frame stream.
    assert_eq!(
        omnizip::zstd::decompress(SEEKABLE_REF_ZST, u32::MAX).expect("plain zstd decode"),
        SEEKABLE_REF_RAW
    );
}

#[test]
fn round_trips_across_sizes_chunks_and_checksum_flags() {
    for size in [0usize, 1, 4_095, 4_096, 4_097, 8_192, 10_000, 20_000] {
        let input = corpus(size);
        for checksum in [true, false] {
            let options = sample_options(4_096, checksum);
            let archive = compress_seekable(&input, &options).expect("compress");
            let reader = SeekableReader::new(&archive).expect("parse");
            assert_eq!(reader.has_checksum(), checksum);
            assert_eq!(reader.uncompressed_size(), size as u64);
            let expected_frames = if size == 0 { 1 } else { size.div_ceil(4_096) };
            assert_eq!(reader.frame_count(), expected_frames, "size {size}");
            assert_eq!(
                reader.decompress_all().expect("decode all"),
                input,
                "size {size} checksum {checksum}"
            );
            assert_eq!(
                decompress_seekable(&archive).expect("decompress"),
                input,
                "size {size} checksum {checksum}"
            );
            assert_eq!(
                omnizip::zstd::decompress(&archive, u32::MAX).expect("plain multi-frame decode"),
                input
            );

            // Entries describe the exact frame slices.
            let mut compressed_sum = 0usize;
            let mut decompressed_sum = 0usize;
            for (i, entry) in reader.entries().iter().enumerate() {
                let frame = reader.frame_bytes(i).expect("frame bytes");
                assert_eq!(frame.len(), entry.compressed_size as usize);
                assert_eq!(entry.checksum.is_some(), checksum);
                if checksum {
                    assert!(entry.checksum.is_some());
                }
                compressed_sum += frame.len();
                decompressed_sum += entry.decompressed_size as usize;
                assert_eq!(
                    reader.decode_frame(i).expect("decode frame").len(),
                    entry.decompressed_size as usize
                );
            }
            assert_eq!(compressed_sum, reader.seek_table_offset());
            assert_eq!(decompressed_sum, size);
        }
    }
}

#[test]
fn levels_round_trip_and_are_deterministic() {
    let input = corpus(12_345);
    for level in [
        ZstdLevel::Fastest,
        ZstdLevel::Fast,
        ZstdLevel::Default,
        ZstdLevel::Better,
        ZstdLevel::Best,
    ] {
        let options = SeekableOptions {
            chunk_size: 4_096,
            level,
            checksum: true,
        };
        let a = compress_seekable(&input, &options).expect("a");
        let b = compress_seekable(&input, &options).expect("b");
        assert_eq!(a, b, "level {level:?} not deterministic");
        assert_eq!(decompress_seekable(&a).expect("decode"), input);
    }
}

#[test]
fn streaming_writer_matches_one_shot_for_any_partition() {
    let input = corpus(18_000);
    let options = sample_options(4_096, true);
    let baseline = compress_seekable(&input, &options).expect("baseline");
    for piece in [1usize, 17, 777, 4_096, 5_000] {
        let mut writer = SeekableWriter::new(options.clone()).expect("writer");
        for chunk in input.chunks(piece) {
            writer.write(chunk).expect("write");
        }
        let out = writer.finish().expect("finish");
        assert_eq!(out, baseline, "piece size {piece}");
        assert_eq!(
            SeekableReader::new(&out)
                .expect("parse")
                .decompress_all()
                .expect("decode"),
            input
        );
    }
}

#[test]
fn hand_built_checksumless_seek_table_is_read() {
    let data = corpus(5_000);
    let frame = omnizip::zstd::compress(&data, ZstdLevel::Default).expect("frame");
    let entry_payload = 8 + 9; // one 8-byte entry + 9-byte footer

    let mut archive = frame.clone();
    archive.extend_from_slice(&SEEK_TABLE_FRAME_MAGIC.to_le_bytes());
    archive.extend_from_slice(&(entry_payload as u32).to_le_bytes());
    archive.extend_from_slice(&(frame.len() as u32).to_le_bytes());
    archive.extend_from_slice(&(data.len() as u32).to_le_bytes());
    archive.extend_from_slice(&1u32.to_le_bytes());
    archive.push(0x00); // checksum flag clear, reserved bits 0
    archive.extend_from_slice(&SEEKABLE_MAGIC.to_le_bytes());

    let reader = SeekableReader::new(&archive).expect("parse hand-built table");
    assert!(!reader.has_checksum());
    assert_eq!(reader.frame_count(), 1);
    assert_eq!(reader.entries()[0].checksum, None);
    assert_eq!(reader.entries()[0].compressed_size as usize, frame.len());
    assert_eq!(reader.entries()[0].decompressed_size as usize, data.len());
    assert_eq!(reader.decompress_all().expect("decode"), data);
    assert_eq!(
        reader.decompress_range(1_234, 100).expect("range"),
        &data[1_234..1_334]
    );

    // Unused bits (bits 1-0) are ignored by a compliant decoder.
    // Footer descriptor is at len - 5.
    let mut unused_bits = archive.clone();
    let len = unused_bits.len();
    unused_bits[len - 5] = 0x03;
    let reader = SeekableReader::new(&unused_bits).expect("unused bits ignored");
    assert!(!reader.has_checksum());
    assert_eq!(reader.decompress_all().expect("decode"), data);
}

#[test]
fn corrupt_tables_and_frames_are_rejected() {
    let input = corpus(10_000);
    let options = sample_options(4_096, true);
    let archive = compress_seekable(&input, &options).expect("compress");
    let reader = SeekableReader::new(&archive).expect("parse");
    let table_offset = reader.seek_table_offset();
    let descriptor_at = archive.len() - 5;

    // Empty / plain Zstandard / truncated inputs are not seekable streams.
    assert!(matches!(
        SeekableReader::new(&[]),
        Err(SeekableError::NoSeekTable)
    ));
    let plain = omnizip::zstd::compress(&input, ZstdLevel::Fast).expect("plain frame");
    assert!(matches!(
        SeekableReader::new(&plain),
        Err(SeekableError::NoSeekTable)
    ));
    assert!(matches!(
        SeekableReader::new(&archive[..archive.len() - 1]),
        Err(SeekableError::NoSeekTable)
    ));

    // Footer magic corrupted → NoSeekTable.
    let mut bad_footer = archive.clone();
    let len = bad_footer.len();
    bad_footer[len - 1] ^= 0xFF;
    assert!(matches!(
        SeekableReader::new(&bad_footer),
        Err(SeekableError::NoSeekTable)
    ));

    // Descriptor reserved bits set → Corrupt.
    let mut reserved = archive.clone();
    reserved[descriptor_at] |= 0x04;
    assert!(matches!(
        SeekableReader::new(&reserved),
        Err(SeekableError::Corrupt { .. })
    ));

    // Table magic / Frame_Size corruption → Corrupt.
    let mut bad_table_magic = archive.clone();
    bad_table_magic[table_offset] ^= 0xFF;
    assert!(matches!(
        SeekableReader::new(&bad_table_magic),
        Err(SeekableError::Corrupt { .. })
    ));
    let mut bad_frame_size = archive.clone();
    bad_frame_size[table_offset + 4] ^= 0x01;
    assert!(matches!(
        SeekableReader::new(&bad_frame_size),
        Err(SeekableError::Corrupt { .. })
    ));

    // Entry checksum tamper: parses, but decoding frame 0 fails.
    let mut bad_checksum = archive.clone();
    let checksum_at = table_offset + 8 + 8;
    bad_checksum[checksum_at] ^= 0xFF;
    let tampered = SeekableReader::new(&bad_checksum).expect("table still parses");
    assert!(matches!(
        tampered.decode_frame(0),
        Err(SeekableError::Corrupt { .. })
    ));
    assert!(tampered.decompress_all().is_err());

    // Entry decompressed size mismatch → Corrupt.
    let mut bad_dsize = archive.clone();
    let dsize_at = table_offset + 8 + 4;
    bad_dsize[dsize_at] = bad_dsize[dsize_at].wrapping_add(1);
    let tampered = SeekableReader::new(&bad_dsize).expect("table still parses");
    assert!(matches!(
        tampered.decode_frame(0),
        Err(SeekableError::Corrupt { .. })
    ));

    // Compressed frame payload corruption → frame decode error.
    let mut bad_payload = archive.clone();
    bad_payload[8] ^= 0xFF;
    let tampered = SeekableReader::new(&bad_payload).expect("table still parses");
    assert!(tampered.decode_frame(0).is_err());
    assert!(tampered.decompress_all().is_err());

    // Out-of-bounds frame index.
    let reader = SeekableReader::new(&archive).expect("parse");
    assert!(matches!(
        reader.frame_bytes(reader.frame_count()),
        Err(SeekableError::FrameOutOfBounds { .. })
    ));
    assert!(matches!(
        reader.decode_frame(usize::MAX),
        Err(SeekableError::FrameOutOfBounds { .. })
    ));

    // Invalid writer options.
    assert!(matches!(
        SeekableWriter::new(SeekableOptions {
            chunk_size: 0,
            ..SeekableOptions::default()
        }),
        Err(SeekableError::InvalidOption { .. })
    ));
    assert!(matches!(
        SeekableWriter::new(SeekableOptions {
            chunk_size: MAX_FRAME_DECOMPRESSED_SIZE as usize + 1,
            ..SeekableOptions::default()
        }),
        Err(SeekableError::InvalidOption { .. })
    ));
}

#[test]
fn empty_input_emits_one_empty_frame_and_seek_table() {
    let archive = compress_seekable(&[], &SeekableOptions::default()).expect("empty compress");
    let reader = SeekableReader::new(&archive).expect("parse");
    assert_eq!(reader.frame_count(), 1);
    assert_eq!(reader.entries()[0].decompressed_size, 0);
    assert_eq!(
        reader.entries()[0].checksum,
        Some(xxhash::zstd_frame_checksum(&[]))
    );
    assert_eq!(
        decompress_seekable(&archive).expect("decode"),
        Vec::<u8>::new()
    );
    assert_eq!(
        omnizip::zstd::decompress(&archive, u32::MAX).expect("plain decode"),
        Vec::<u8>::new()
    );
}

#[test]
fn zstd_cli_decodes_our_seekable_output() {
    if !zstd_available() {
        eprintln!("skipping: zstd CLI not found");
        return;
    }
    let input = corpus(30_000);
    let options = SeekableOptions {
        chunk_size: 8_192,
        level: ZstdLevel::Default,
        checksum: true,
    };
    let archive = compress_seekable(&input, &options).expect("compress");
    let dir = temp_dir("seekable-cli");
    let compressed = dir.join("archive.zst");
    fs::write(&compressed, &archive).expect("write archive");
    let out = Command::new("zstd")
        .args(["-q", "-d", "-c"])
        .arg(Path::new(&compressed))
        .output()
        .expect("run zstd");
    assert!(
        out.status.success(),
        "zstd -d failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(out.stdout, input);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn reference_seekable_decompressor_accepts_our_writer() {
    let Some(tool) = reference_seekable_decompressor() else {
        eprintln!("skipping: set OMNIZIP_ZSTDSEEK_DECOMPRESS to run reference seekable interop");
        return;
    };
    let input = corpus(30_000);
    let options = SeekableOptions {
        chunk_size: 8_192,
        level: ZstdLevel::Fast,
        checksum: true,
    };
    let archive = compress_seekable(&input, &options).expect("compress");
    let dir = temp_dir("seekable-ref");
    let file = dir.join("archive.zst");
    fs::write(&file, &archive).expect("write archive");

    let full = Command::new(&tool)
        .arg(&file)
        .args(["0", &input.len().to_string()])
        .output()
        .expect("run reference seekable decompressor");
    assert!(
        full.status.success(),
        "reference decompressor failed: {}",
        String::from_utf8_lossy(&full.stderr)
    );
    assert_eq!(full.stdout, input);

    // Random access through the reference decoder: a range spanning a
    // frame boundary must match the corresponding plaintext slice.
    let range = Command::new(&tool)
        .arg(&file)
        .args(["8000", "17000"])
        .output()
        .expect("run reference range decompression");
    assert!(range.status.success());
    assert_eq!(range.stdout, &input[8_000..17_000]);
    let _ = fs::remove_dir_all(&dir);
}
