//! Functional tests for the bounded-memory chunked file codec API
//! (`omnizip::codecs::chunked::{compress_file, decompress_file}`).

#![cfg(feature = "all")]

use omnizip::bzip2::Bzip2Codec;
use omnizip::codecs::chunked::{
    compress_file, decompress_file, ChunkedFileError, ChunkedFileOptions, SpillStrategy,
    CHUNKED_FILE_FRAME_HEADER_LEN, CHUNKED_FILE_HEADER_LEN, CHUNKED_FILE_MAGIC,
    CHUNKED_FILE_VERSION,
};
use omnizip::codecs::{Codec, CompressionLevel};
use omnizip::deflate::DeflateCodec;
use omnizip::libdeflate::LibdeflateCodec;
use omnizip::lz4::Lz4FastCodec;
use omnizip::zstd::ZstdCodec;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let path = std::env::temp_dir().join(format!(
            "omnizip-chunked-file-{}-{}-{tag}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("temp dir");
        Self { path }
    }

    fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

fn pattern(len: usize) -> Vec<u8> {
    const PHRASE: &[u8] = b"the quick brown fox jumps over the lazy dog, again and again.\n";
    PHRASE.iter().copied().cycle().take(len).collect()
}

struct ParsedFile {
    wire_codec: u16,
    level: u8,
    chunk_size: u32,
    /// `(compressed_len, plain_len)` in file order.
    frame_lengths: Vec<(usize, usize)>,
    payloads: Vec<Vec<u8>>,
}

fn parse_chunked(bytes: &[u8]) -> ParsedFile {
    assert!(bytes.len() >= CHUNKED_FILE_HEADER_LEN, "header");
    assert_eq!(&bytes[0..4], &CHUNKED_FILE_MAGIC);
    assert_eq!(bytes[4], CHUNKED_FILE_VERSION);
    let wire_codec = u16::from_le_bytes([bytes[5], bytes[6]]);
    let level = bytes[7];
    let chunk_size = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
    assert_eq!(&bytes[12..16], &[0u8; 4], "reserved header bytes");
    let mut pos = CHUNKED_FILE_HEADER_LEN;
    let mut frame_lengths = Vec::new();
    let mut payloads = Vec::new();
    while pos < bytes.len() {
        assert!(
            pos + CHUNKED_FILE_FRAME_HEADER_LEN <= bytes.len(),
            "frame header within file"
        );
        let compressed_len =
            u32::from_le_bytes([bytes[pos], bytes[pos + 1], bytes[pos + 2], bytes[pos + 3]])
                as usize;
        let plain_len = u32::from_le_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]) as usize;
        pos += CHUNKED_FILE_FRAME_HEADER_LEN;
        assert!(pos + compressed_len <= bytes.len(), "frame payload");
        payloads.push(bytes[pos..pos + compressed_len].to_vec());
        frame_lengths.push((compressed_len, plain_len));
        pos += compressed_len;
    }
    assert_eq!(pos, bytes.len(), "no trailing bytes");
    ParsedFile {
        wire_codec,
        level,
        chunk_size,
        frame_lengths,
        payloads,
    }
}

#[test]
fn chunked_file_round_trip_and_one_shot_parity() {
    let dir = TempDir::new("parity");
    let input = pattern(20_000);
    let input_path = dir.join("input.bin");
    std::fs::write(&input_path, &input).unwrap();

    let codecs: [(&str, &dyn Codec, u8); 5] = [
        ("zstd", &ZstdCodec, 3),
        ("deflate", &DeflateCodec, 6),
        ("libdeflate", &LibdeflateCodec, 6),
        ("lz4", &Lz4FastCodec, 1),
        ("bzip2", &Bzip2Codec, 6),
    ];

    for (name, codec, level) in codecs {
        let options = ChunkedFileOptions::new(CompressionLevel::new(level))
            .with_chunk_size(4096)
            .with_memory_budget(512 * 1024);
        let compressed_path = dir.join(&format!("{name}.ozck"));
        let restored_path = dir.join(&format!("{name}.out"));

        let stats = compress_file(codec, &input_path, &compressed_path, &options)
            .unwrap_or_else(|e| panic!("{name} compress: {e}"));
        assert_eq!(stats.chunks, 5, "{name} chunks");
        assert_eq!(stats.plaintext_bytes, 20_000, "{name} plaintext bytes");
        assert_eq!(stats.input_bytes, 20_000, "{name} input bytes");
        assert_eq!(stats.spilled_chunks, 0, "{name} should stay in memory");
        assert!(stats.peak_memory_bytes > 0, "{name} peak tracked");
        assert!(
            stats.peak_memory_bytes <= 512 * 1024,
            "{name} peak {} exceeds budget",
            stats.peak_memory_bytes
        );

        let compressed_bytes = std::fs::read(&compressed_path).unwrap();
        assert_eq!(stats.output_bytes as usize, compressed_bytes.len());
        let parsed = parse_chunked(&compressed_bytes);
        assert_eq!(parsed.wire_codec, codec.wire_format().as_u16(), "{name}");
        assert_eq!(parsed.level, level, "{name}");
        assert_eq!(parsed.chunk_size, 4096, "{name}");
        assert_eq!(parsed.frame_lengths.len(), 5, "{name}");

        // One-shot parity: every frame payload is exactly what the codec
        // produces for that chunk, and the frame lengths match.
        let mut offset = 0usize;
        let mut payload_total = 0u64;
        for (index, &(compressed_len, plain_len)) in parsed.frame_lengths.iter().enumerate() {
            assert!(plain_len > 0);
            let end = offset + plain_len;
            let expected_payload = codec
                .compress(&input[offset..end], CompressionLevel::new(level))
                .unwrap_or_else(|e| panic!("{name} one-shot compress: {e}"));
            assert_eq!(
                parsed.payloads[index], expected_payload,
                "{name} frame {index} payload parity"
            );
            assert_eq!(compressed_len, expected_payload.len(), "{name}");
            payload_total += expected_payload.len() as u64;
            offset = end;
        }
        assert_eq!(offset, input.len(), "{name} frames cover input");
        assert_eq!(stats.compressed_payload_bytes, payload_total);
        assert_eq!(
            stats.output_bytes,
            (CHUNKED_FILE_HEADER_LEN as u64)
                + 5 * CHUNKED_FILE_FRAME_HEADER_LEN as u64
                + payload_total
        );

        // Determinism: a second run produces byte-identical output.
        let compressed_again = dir.join(&format!("{name}-2.ozck"));
        compress_file(codec, &input_path, &compressed_again, &options).unwrap();
        assert_eq!(
            compressed_bytes,
            std::fs::read(&compressed_again).unwrap(),
            "{name} deterministic output"
        );

        // Decompress and compare.
        let decompress_options =
            ChunkedFileOptions::new(CompressionLevel::new(level)).with_memory_budget(512 * 1024);
        let restored_stats =
            decompress_file(codec, &compressed_path, &restored_path, &decompress_options)
                .unwrap_or_else(|e| panic!("{name} decompress: {e}"));
        assert_eq!(restored_stats.chunks, 5, "{name}");
        assert_eq!(restored_stats.plaintext_bytes, 20_000, "{name}");
        assert_eq!(restored_stats.compressed_payload_bytes, payload_total);
        assert_eq!(
            restored_stats.input_bytes as usize,
            compressed_bytes.len(),
            "{name}"
        );
        assert_eq!(restored_stats.output_bytes, 20_000, "{name}");
        assert!(restored_stats.peak_memory_bytes <= 512 * 1024, "{name}");
        assert_eq!(std::fs::read(&restored_path).unwrap(), input, "{name}");
    }
}

#[test]
fn chunked_file_spills_to_disk_when_chunk_exceeds_budget() {
    let dir = TempDir::new("spill");
    let spill_dir = dir.join("spill");
    std::fs::create_dir_all(&spill_dir).unwrap();
    let input = pattern(320_000);
    let input_path = dir.join("input.bin");
    std::fs::write(&input_path, &input).unwrap();
    let compressed_path = dir.join("out.ozck");
    let restored_path = dir.join("restored.bin");

    let budget = 64 * 1024;
    let options = ChunkedFileOptions::new(CompressionLevel::new(3))
        .with_chunk_size(256 * 1024)
        .with_memory_budget(budget)
        .with_strategy(SpillStrategy::Disk)
        .with_temp_dir(&spill_dir);

    let stats = compress_file(&ZstdCodec, &input_path, &compressed_path, &options).unwrap();
    // 320 000 bytes / 256 KiB logical chunks = 2 spilled chunks.
    assert_eq!(stats.spilled_chunks, 2, "logical chunks spilled");
    assert!(stats.chunks > 2, "spilled chunk must split into sub-frames");
    assert_eq!(stats.plaintext_bytes, 320_000);
    assert_eq!(stats.input_bytes, 320_000);
    assert!(
        stats.peak_memory_bytes > 0 && stats.peak_memory_bytes <= budget,
        "peak {} exceeds budget {budget}",
        stats.peak_memory_bytes
    );

    let compressed_bytes = std::fs::read(&compressed_path).unwrap();
    assert_eq!(stats.output_bytes as usize, compressed_bytes.len());
    let parsed = parse_chunked(&compressed_bytes);
    assert_eq!(parsed.chunk_size, 256 * 1024);
    assert_eq!(parsed.frame_lengths.len(), stats.chunks);
    // Every emitted frame must be smaller than the logical chunk.
    let max_plain = parsed
        .frame_lengths
        .iter()
        .map(|&(_, plain)| plain)
        .max()
        .unwrap();
    assert!(
        max_plain < 256 * 1024,
        "spilled frames must be sub-chunk sized, got {max_plain}"
    );
    assert_eq!(
        parsed.frame_lengths.iter().map(|&(_, p)| p).sum::<usize>(),
        320_000
    );
    // Every frame's resident buffer set (plain + compressed + 16 KiB
    // overhead) fits the declared memory budget.
    for &(compressed_len, plain_len) in &parsed.frame_lengths {
        let resident = plain_len + compressed_len + 16 * 1024;
        assert!(
            resident <= budget,
            "frame resident {resident} exceeds budget {budget}"
        );
    }
    // Spill files were released.
    assert_eq!(
        std::fs::read_dir(&spill_dir).unwrap().count(),
        0,
        "spill temp files must be cleaned up"
    );

    // Same budget decodes the stream back to the original bytes.
    let decompress_options = ChunkedFileOptions::new(CompressionLevel::new(3))
        .with_memory_budget(budget)
        .with_temp_dir(&spill_dir);
    let restored = decompress_file(
        &ZstdCodec,
        &compressed_path,
        &restored_path,
        &decompress_options,
    )
    .unwrap();
    assert_eq!(restored.chunks, stats.chunks);
    assert_eq!(restored.plaintext_bytes, 320_000);
    assert_eq!(restored.input_bytes, stats.output_bytes);
    assert!(restored.peak_memory_bytes <= budget);
    assert_eq!(std::fs::read(&restored_path).unwrap(), input);
    assert_eq!(std::fs::read_dir(&spill_dir).unwrap().count(), 0);

    // The accounted peak is independent of the input size: a much larger
    // input (same options, more logical chunks/frames) reaches the same
    // per-frame high-water mark rather than growing with the file.
    let big_input = dir.join("big-input.bin");
    std::fs::write(&big_input, pattern(1_000_000)).unwrap();
    let big_compressed = dir.join("big-out.ozck");
    let big_stats = compress_file(&ZstdCodec, &big_input, &big_compressed, &options).unwrap();
    assert_eq!(big_stats.peak_memory_bytes, stats.peak_memory_bytes);
    assert!(big_stats.peak_memory_bytes <= budget);
    assert!(big_stats.chunks > stats.chunks);
    assert!(big_stats.spilled_chunks >= 4);
    assert_eq!(
        std::fs::read_dir(&spill_dir).unwrap().count(),
        0,
        "spill temp files must be cleaned up"
    );
}

#[test]
fn chunked_file_error_strategy_rejects_oversized_chunk() {
    let dir = TempDir::new("error-strategy");
    let input_path = dir.join("input.bin");
    std::fs::write(&input_path, pattern(4096)).unwrap();
    let output_path = dir.join("out.ozck");
    let options = ChunkedFileOptions::new(CompressionLevel::new(3))
        .with_chunk_size(1024 * 1024)
        .with_memory_budget(64 * 1024)
        .with_strategy(SpillStrategy::Error);
    let err = compress_file(&ZstdCodec, &input_path, &output_path, &options).unwrap_err();
    match err {
        ChunkedFileError::Memory(error) => {
            assert!(
                error.reason.contains("exceeding memory budget"),
                "unexpected reason: {}",
                error.reason
            );
        }
        other => panic!("expected Memory error, got {other:?}"),
    }
    assert!(!output_path.exists(), "output must not be created on error");

    // A budget too small for even one frame is also a memory error.
    let tiny = ChunkedFileOptions::new(CompressionLevel::new(3))
        .with_chunk_size(1024)
        .with_memory_budget(1024);
    let err = compress_file(&ZstdCodec, &input_path, &output_path, &tiny).unwrap_err();
    assert!(matches!(err, ChunkedFileError::Memory(_)), "{err:?}");
    assert!(!output_path.exists());
}

#[test]
fn chunked_file_empty_and_single_chunk_round_trip() {
    let dir = TempDir::new("empty");
    let options = ChunkedFileOptions::new(CompressionLevel::new(3))
        .with_chunk_size(4096)
        .with_memory_budget(512 * 1024);

    // Empty input → header-only file.
    let empty_input = dir.join("empty.bin");
    std::fs::write(&empty_input, b"").unwrap();
    let empty_compressed = dir.join("empty.ozck");
    let empty_restored = dir.join("empty.out");
    let stats = compress_file(&ZstdCodec, &empty_input, &empty_compressed, &options).unwrap();
    assert_eq!(stats.chunks, 0);
    assert_eq!(stats.plaintext_bytes, 0);
    assert_eq!(stats.output_bytes as usize, CHUNKED_FILE_HEADER_LEN);
    assert_eq!(stats.spilled_chunks, 0);
    let bytes = std::fs::read(&empty_compressed).unwrap();
    assert_eq!(bytes.len(), CHUNKED_FILE_HEADER_LEN);
    let parsed = parse_chunked(&bytes);
    assert!(parsed.frame_lengths.is_empty());

    let restored =
        decompress_file(&ZstdCodec, &empty_compressed, &empty_restored, &options).unwrap();
    assert_eq!(restored.chunks, 0);
    assert_eq!(restored.output_bytes, 0);
    assert_eq!(restored.input_bytes as usize, CHUNKED_FILE_HEADER_LEN);
    assert_eq!(std::fs::read(&empty_restored).unwrap(), b"");

    // Single chunk → one frame equal to the one-shot codec output.
    let input = pattern(1000);
    let input_path = dir.join("one.bin");
    std::fs::write(&input_path, &input).unwrap();
    let compressed_path = dir.join("one.ozck");
    let restored_path = dir.join("one.out");
    let stats = compress_file(&ZstdCodec, &input_path, &compressed_path, &options).unwrap();
    assert_eq!(stats.chunks, 1);
    let bytes = std::fs::read(&compressed_path).unwrap();
    let parsed = parse_chunked(&bytes);
    assert_eq!(parsed.frame_lengths.len(), 1);
    assert_eq!(parsed.frame_lengths[0].1, 1000);
    assert_eq!(
        parsed.payloads[0],
        ZstdCodec
            .compress(&input, CompressionLevel::new(3))
            .unwrap()
    );
    let restored = decompress_file(&ZstdCodec, &compressed_path, &restored_path, &options).unwrap();
    assert_eq!(restored.chunks, 1);
    assert_eq!(restored.output_bytes, 1000);
    assert_eq!(restored.input_bytes, stats.output_bytes);
    assert_eq!(std::fs::read(&restored_path).unwrap(), input);
}

#[test]
fn chunked_file_rejects_corrupt_mismatched_and_oversized_inputs() {
    let dir = TempDir::new("reject");
    let input = pattern(5000);
    let input_path = dir.join("input.bin");
    std::fs::write(&input_path, &input).unwrap();
    let options = ChunkedFileOptions::new(CompressionLevel::new(3))
        .with_chunk_size(4096)
        .with_memory_budget(512 * 1024);
    let compressed_path = dir.join("data.ozck");
    compress_file(&ZstdCodec, &input_path, &compressed_path, &options).unwrap();
    let bytes = std::fs::read(&compressed_path).unwrap();
    let out = dir.join("out.bin");

    // Wrong codec wire format.
    let err = decompress_file(&DeflateCodec, &compressed_path, &out, &options).unwrap_err();
    match err {
        ChunkedFileError::CodecMismatch { expected, found } => {
            assert_eq!(expected, omnizip::codecs::CodecId::DEFLATE);
            assert_eq!(found, omnizip::codecs::CodecId::ZSTD);
        }
        other => panic!("expected CodecMismatch, got {other:?}"),
    }

    // Alternative implementations of the same wire format interoperate.
    let deflate_options = ChunkedFileOptions::new(CompressionLevel::new(6))
        .with_chunk_size(4096)
        .with_memory_budget(512 * 1024);
    let deflate_path = dir.join("deflate.ozck");
    compress_file(&DeflateCodec, &input_path, &deflate_path, &deflate_options).unwrap();
    let out_libdeflate = dir.join("out-libdeflate.bin");
    decompress_file(
        &LibdeflateCodec,
        &deflate_path,
        &out_libdeflate,
        &deflate_options,
    )
    .unwrap();
    assert_eq!(std::fs::read(&out_libdeflate).unwrap(), input);

    // Truncated payload.
    let truncated = dir.join("truncated.ozck");
    std::fs::write(&truncated, &bytes[..bytes.len() - 3]).unwrap();
    assert!(decompress_file(&ZstdCodec, &truncated, &out, &options).is_err());

    // Bad magic.
    let bad_magic = dir.join("bad-magic.ozck");
    let mut corrupted = bytes.clone();
    corrupted[0] ^= 0xFF;
    std::fs::write(&bad_magic, &corrupted).unwrap();
    assert!(matches!(
        decompress_file(&ZstdCodec, &bad_magic, &out, &options).unwrap_err(),
        ChunkedFileError::Format(_)
    ));

    // Corrupt frame header: plain_len larger than the header chunk size.
    let bad_frame = dir.join("bad-frame.ozck");
    let mut corrupted = bytes.clone();
    let plain_off = CHUNKED_FILE_HEADER_LEN + 4;
    corrupted[plain_off..plain_off + 4].copy_from_slice(&u32::MAX.to_le_bytes());
    std::fs::write(&bad_frame, &corrupted).unwrap();
    assert!(matches!(
        decompress_file(&ZstdCodec, &bad_frame, &out, &options).unwrap_err(),
        ChunkedFileError::Format(_)
    ));

    // A frame larger than the caller's memory budget is refused.
    let big_budget_options = ChunkedFileOptions::new(CompressionLevel::new(3))
        .with_chunk_size(100_000)
        .with_memory_budget(1024 * 1024);
    let big_input = dir.join("big.bin");
    std::fs::write(&big_input, pattern(150_000)).unwrap();
    let big_compressed = dir.join("big.ozck");
    compress_file(&ZstdCodec, &big_input, &big_compressed, &big_budget_options).unwrap();
    let small_budget =
        ChunkedFileOptions::new(CompressionLevel::new(3)).with_memory_budget(64 * 1024);
    let err = decompress_file(&ZstdCodec, &big_compressed, &out, &small_budget).unwrap_err();
    assert!(
        matches!(err, ChunkedFileError::Memory(_)),
        "expected Memory error, got {err:?}"
    );

    // Missing file is an I/O error.
    let missing = dir.join("nope.ozck");
    assert!(matches!(
        decompress_file(&ZstdCodec, &missing, &out, &options).unwrap_err(),
        ChunkedFileError::Io(_)
    ));
}
