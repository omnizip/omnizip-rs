#![cfg(feature = "zstd")]
//! Zstd 1.6 hardening regressions (#981 / #998).
//!
//! Models the CVE-2026-124851 class (malformed stream / flush exposing
//! uninitialised or stale buffer bytes) against the pure-Rust decoder
//! and its block-streaming counterpart, plus malformed sequence /
//! dictionary / content-size handling and a truncation/mutation sweep.

use omnizip::codecs::StreamingDecoder;
use omnizip::zstd::streaming::ZstdBlockStreamingDecoder;
use omnizip::zstd::{ZstdDecoder, ZstdLevel};

const MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];

fn block_header(last: bool, block_type: u8, size: u32) -> [u8; 3] {
    let raw = u32::from(last) | (u32::from(block_type) << 1) | (size << 3);
    [raw as u8, (raw >> 8) as u8, (raw >> 16) as u8]
}

/// Frame with no FCS and a 128 KiB window descriptor.
fn frame_with_blocks(blocks: &[u8]) -> Vec<u8> {
    let mut out = MAGIC.to_vec();
    out.push(0x00); // descriptor: no FCS, not single-segment, no checksum
    out.push(0x38); // window descriptor: 128 KiB window
    out.extend_from_slice(blocks);
    out
}

fn raw_block(payload: &[u8], last: bool) -> Vec<u8> {
    let mut out = block_header(last, 0, payload.len() as u32).to_vec();
    out.extend_from_slice(payload);
    out
}

fn rle_block(byte: u8, size: u32, last: bool) -> Vec<u8> {
    let mut out = block_header(last, 1, size).to_vec();
    out.push(byte);
    out
}

fn compressed_block(payload: &[u8], last: bool) -> Vec<u8> {
    let mut out = block_header(last, 2, payload.len() as u32).to_vec();
    out.extend_from_slice(payload);
    out
}

fn decode_streaming(stream: &[u8]) -> Result<Vec<u8>, String> {
    let mut dec = ZstdBlockStreamingDecoder::new();
    let mut out = dec.write(stream).map_err(|e| format!("write: {e}"))?;
    match dec.finish() {
        Ok(tail) => {
            out.extend_from_slice(&tail);
            Ok(out)
        }
        Err(e) => Err(format!("finish: {e}")),
    }
}

#[test]
fn content_size_mismatch_is_rejected() {
    // Single-segment frame, FCS = 10 bytes, but the raw block holds 5.
    let mut mismatched = MAGIC.to_vec();
    mismatched.push(0x20); // single_segment=1, fcs_flag=0 (1-byte FCS)
    mismatched.push(10);
    mismatched.extend_from_slice(&raw_block(b"hello", true));
    let err = ZstdDecoder::new().decode_stream(&mismatched).unwrap_err();
    assert!(err.to_string().contains("content size mismatch"), "{err}");
    assert!(decode_streaming(&mismatched).is_err());

    // Same frame with the correct declared size decodes.
    let mut matched = mismatched.clone();
    matched[5] = 5;
    assert_eq!(
        ZstdDecoder::new().decode_stream(&matched).unwrap(),
        b"hello"
    );
    assert_eq!(decode_streaming(&matched).unwrap(), b"hello");

    // Multi-block mismatch: 3 + 2 decoded vs declared 6.
    let mut multi = MAGIC.to_vec();
    multi.push(0x20);
    multi.push(6);
    multi.extend_from_slice(&raw_block(b"abc", false));
    multi.extend_from_slice(&raw_block(b"de", true));
    assert!(ZstdDecoder::new().decode_stream(&multi).is_err());
    assert!(decode_streaming(&multi).is_err());

    // FCS variants: 2-byte FCS adds 256 (stored 10 -> 266), 4-byte FCS
    // is exact (stored 300 -> 300). Regression for the old 4-byte +256
    // misdecode.
    let mut two_byte = MAGIC.to_vec();
    two_byte.push(0x60); // fcs_flag=1, single_segment=1
    two_byte.extend_from_slice(&10u16.to_le_bytes());
    two_byte.extend_from_slice(&raw_block(&vec![b'x'; 266], true));
    assert_eq!(
        ZstdDecoder::new().decode_stream(&two_byte).unwrap(),
        vec![b'x'; 266]
    );
    assert_eq!(decode_streaming(&two_byte).unwrap(), vec![b'x'; 266]);

    let mut four_byte = MAGIC.to_vec();
    four_byte.push(0xA0); // fcs_flag=2, single_segment=1
    four_byte.extend_from_slice(&300u32.to_le_bytes());
    four_byte.extend_from_slice(&raw_block(&vec![b'y'; 300], true));
    assert_eq!(
        ZstdDecoder::new().decode_stream(&four_byte).unwrap(),
        vec![b'y'; 300]
    );
    assert_eq!(decode_streaming(&four_byte).unwrap(), vec![b'y'; 300]);
}

#[test]
fn truncated_frame_flush_emits_only_initialized_bytes() {
    // First block expands 64 KiB of 'A' (non-last), second block is
    // truncated. The CVE-2026-124851 class is a malformed stream or
    // flush exposing uninitialized buffer bytes; the streaming decoder
    // must either error or emit only the genuinely decoded 'A' bytes.
    let mut stream = frame_with_blocks(&[]);
    stream.extend_from_slice(&rle_block(b'A', 65_536, false));
    stream.extend_from_slice(&block_header(true, 0, 100));
    stream.extend_from_slice(b"0123456789");

    assert!(ZstdDecoder::new().decode_stream(&stream).is_err());

    // Default streaming decoder retains the full 128 KiB window, so the
    // 64 KiB non-last block is not released before the truncation error.
    assert!(decode_streaming(&stream).is_err());

    // With a 1 KiB retention cap the decoder must release the already-
    // decoded prefix; every released byte must be a decoded 'A'.
    let mut dec = ZstdBlockStreamingDecoder::with_max_window(1024);
    let mut emitted = dec.write(&stream).unwrap_or_default();
    assert!(dec.finish().is_err());
    assert!(
        emitted.iter().all(|&b| b == b'A'),
        "emitted bytes must all be decoded 'A' payload, not stale/zero memory"
    );
    assert_eq!(emitted.len(), 65_536 - 1024);

    // Byte-at-a-time feeding produces the same initialized prefix.
    let mut dec = ZstdBlockStreamingDecoder::with_max_window(1024);
    let mut chunked = Vec::new();
    for byte in &stream {
        match dec.write(std::slice::from_ref(byte)) {
            Ok(part) => chunked.extend_from_slice(&part),
            Err(_) => break,
        }
    }
    assert!(dec.finish().is_err());
    assert!(chunked.iter().all(|&b| b == b'A'));
    assert_eq!(chunked.len(), emitted.len());
    emitted.clear();
}

#[test]
fn malformed_second_frame_does_not_reuse_stale_window() {
    let mut first = MAGIC.to_vec();
    first.push(0x00);
    first.push(0x00);
    first.extend_from_slice(&rle_block(b'B', 64, true));

    let mut second = MAGIC.to_vec();
    second.push(0x00);
    second.push(0x00);
    second.extend_from_slice(&block_header(true, 0, 100));
    second.extend_from_slice(b"trunc");

    let mut combined = first.clone();
    combined.extend_from_slice(&second);

    assert_eq!(
        ZstdDecoder::new().decode_stream(&first).unwrap(),
        vec![b'B'; 64]
    );
    assert!(ZstdDecoder::new().decode_stream(&combined).is_err());

    let mut dec = ZstdBlockStreamingDecoder::new();
    let emitted = dec.write(&combined).unwrap_or_default();
    assert!(dec.finish().is_err());
    assert_eq!(emitted, vec![b'B'; 64]);
}

#[test]
fn malformed_sequence_tables_error_without_hanging() {
    // Literals: raw, empty (header byte 0x00). Sequences: 1 sequence,
    // LL mode = FSE, OF/ML predefined. The FSE table bytes are the
    // zero-run pattern that used to loop forever in read_fse_table.
    let payload = [0x00, 0x01, 0x80, 0x10, 0x00, 0x00, 0x00];
    let frame = frame_with_blocks(&compressed_block(&payload, true));
    assert!(ZstdDecoder::new().decode_stream(&frame).is_err());
    assert!(decode_streaming(&frame).is_err());

    // Repeat mode with no prior table in the frame.
    let payload = [0x00, 0x01, 0xC0];
    let frame = frame_with_blocks(&compressed_block(&payload, true));
    assert!(ZstdDecoder::new().decode_stream(&frame).is_err());

    // RLE mode with an out-of-range LL symbol.
    let payload = [0x00, 0x01, 0x40, 0xFF];
    let frame = frame_with_blocks(&compressed_block(&payload, true));
    assert!(ZstdDecoder::new().decode_stream(&frame).is_err());

    // Treeless literals block with no previous Huffman table.
    let payload = [0x03, 0x00, 0x00, 0x00, 0x00];
    let frame = frame_with_blocks(&compressed_block(&payload, true));
    assert!(ZstdDecoder::new().decode_stream(&frame).is_err());
}

#[test]
fn dictionary_id_requires_a_dictionary() {
    let mut frame = MAGIC.to_vec();
    frame.push(0x01); // did_flag=1, no FCS, not single-segment
    frame.push(0x00); // window descriptor
    frame.push(5); // Dictionary_ID
    frame.extend_from_slice(&raw_block(b"", true));

    let err = ZstdDecoder::new().decode_stream(&frame).unwrap_err();
    assert!(err.to_string().contains("requires dictionary"), "{err}");
    assert!(decode_streaming(&frame).is_err());
    assert_eq!(
        ZstdDecoder::new()
            .decode_stream_with_prefix(&frame, b"dictionary")
            .unwrap(),
        b""
    );

    assert!(omnizip::zstd::ZstdDictionary::deserialize(&[]).is_err());
    assert!(omnizip::zstd::ZstdDictionary::deserialize(b"not-a-dict").is_err());
}

#[test]
fn truncation_and_mutation_sweep_never_panics() {
    let payload: Vec<u8> = b"the quick brown fox jumps over the lazy dog. "
        .iter()
        .copied()
        .cycle()
        .take(4096)
        .collect();
    let compressed = omnizip::zstd::compress(&payload, ZstdLevel::Default).expect("compress");
    assert_eq!(
        ZstdDecoder::new().decode_stream(&compressed).unwrap(),
        payload
    );
    assert_eq!(decode_streaming(&compressed).unwrap(), payload);

    // Every strict prefix is a truncated frame: one-shot errors and
    // streaming errors on finish (or on write) without panicking.
    for len in 1..compressed.len() {
        let prefix = &compressed[..len];
        assert!(
            ZstdDecoder::new().decode_stream(prefix).is_err(),
            "prefix {len} decoded unexpectedly"
        );
        let mut dec = ZstdBlockStreamingDecoder::new();
        let write_res = dec.write(prefix);
        if write_res.is_ok() {
            assert!(dec.finish().is_err(), "prefix {len} finished unexpectedly");
        }
    }

    // Deterministic single-byte mutations of header/block bytes (which
    // exercise literals, FSE/Huffman tables, and sequence contexts)
    // must never panic.
    for seed in 0..512u64 {
        let mut mutated = compressed.clone();
        let mut state = seed
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        let flips = 1 + (seed as usize % 4);
        for _ in 0..flips {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            let index = ((state >> 33) as usize) % mutated.len();
            mutated[index] = (state >> 8) as u8;
        }
        let _ = ZstdDecoder::new().decode_stream(&mutated);
        let mut dec = ZstdBlockStreamingDecoder::new();
        if dec.write(&mutated).is_ok() {
            let _ = dec.finish();
        }
    }
}
