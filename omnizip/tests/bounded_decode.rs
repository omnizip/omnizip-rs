#![cfg(all(
    feature = "brotli",
    feature = "bzip2",
    feature = "deflate64",
    feature = "snappy",
    feature = "lzma"
))]
//! Bounded-output decode regressions for omnizip-rs #1116.
//!
//! Covers the caller-supplied output ceilings added for Brotli, BZip2,
//! Deflate64, the XZ warm-start prefix path, and Snappy:
//!
//! - exact-limit succeeds;
//! - limit - 1 fails;
//! - a lying / huge length header is rejected before allocation;
//! - `Codec::decompress` enforces `expected_len` as a hard ceiling and
//!   still reports `LengthMismatch` when the output is shorter.

#![forbid(unsafe_code)]

use omnizip::codecs::{Codec, CompressionLevel, OmnizipError};

// ---------------------------------------------------------------------------
// Brotli
// ---------------------------------------------------------------------------

#[test]
fn brotli_bounded_decode() {
    use omnizip::brotli::decoder::decode_with_limit as decoder_decode_with_limit;
    use omnizip::brotli::{decode_with_limit, decompress_with_limit, BrotliCodec};

    let data = b"The quick brown fox jumps over the lazy dog. ".repeat(400);
    let codec = BrotliCodec::new();
    let compressed = codec
        .compress(&data, CompressionLevel::new(11))
        .expect("brotli compress");
    let fast = omnizip::brotli::fast_encoder::vendored_compress(&data);
    assert_ne!(compressed, fast, "the two encoders should differ");

    for stream in [&compressed, &fast] {
        assert_eq!(
            decoder_decode_with_limit(stream, data.len()).expect("exact limit"),
            data
        );
        assert_eq!(
            decode_with_limit(stream, data.len()).expect("module exact"),
            data
        );
        assert_eq!(
            decompress_with_limit(stream, data.len()).expect("decompress exact"),
            data
        );

        let err = decoder_decode_with_limit(stream, data.len() - 1).expect_err("limit-1");
        assert!(err.contains("limit"), "unexpected error: {err}");
        assert!(decode_with_limit(stream, data.len() - 1).is_err());
        assert!(decompress_with_limit(stream, data.len() - 1).is_err());
    }

    // Codec trait: expected_len is the hard ceiling during decode.
    assert_eq!(
        codec
            .decompress(&compressed, data.len() as u32)
            .expect("codec exact"),
        data
    );
    let too_small = codec
        .decompress(&compressed, data.len() as u32 - 1)
        .expect_err("codec expected_len too small must fail during decode");
    assert!(
        matches!(too_small, OmnizipError::LengthMismatch { .. }),
        "unexpected error: {too_small}"
    );
    let too_large = codec
        .decompress(&compressed, data.len() as u32 + 1)
        .expect_err("codec expected_len too large");
    assert!(matches!(too_large, OmnizipError::LengthMismatch { .. }));
}

#[test]
fn brotli_huge_metablock_header_is_rejected_before_allocation() {
    use omnizip::brotli::decoder::decode_with_limit;

    // Frame header: WBITS=0 (window 16, 1 bit).
    // Metablock header: ISLAST=0, MNIBBLES raw=2 (24-bit MLEN),
    // MLEN=0xFF_FFFF (=> 16_777_216 bytes), IS_UNCOMPRESSED=0.
    let compressed_meta = [0xF8u8, 0xFF, 0xFF, 0x0F];
    let err = decode_with_limit(&compressed_meta, 1024).expect_err("huge compressed header");
    assert!(err.contains("limit"), "unexpected error: {err}");

    // Same header with IS_UNCOMPRESSED=1: must reject before the
    // truncated-input check and without reading a body.
    let uncompressed_meta = [0xF8u8, 0xFF, 0xFF, 0x1F];
    let err = decode_with_limit(&uncompressed_meta, 1024).expect_err("huge stored header");
    assert!(err.contains("limit"), "unexpected error: {err}");
}

// ---------------------------------------------------------------------------
// BZip2
// ---------------------------------------------------------------------------

#[test]
fn bzip2_bounded_decode() {
    use omnizip::bzip2::{
        compress_framed, decompress_framed_with_limit, decompress_multi_stream,
        decompress_multi_stream_with_limit, decompress_one_stream_with_limit, Bzip2Codec,
    };

    let data = b"the quick brown fox jumps over the lazy dog. ".repeat(400);
    let stream = compress_framed(&data, 9).expect("bzip2 compress");

    assert_eq!(
        decompress_framed_with_limit(&stream, data.len()).expect("exact limit"),
        data
    );
    let err = decompress_framed_with_limit(&stream, data.len() - 1).expect_err("limit-1");
    assert!(err.to_string().contains("limit"), "unexpected error: {err}");
    assert!(decompress_one_stream_with_limit(&stream, data.len()).is_ok());
    assert!(decompress_one_stream_with_limit(&stream, data.len() - 1).is_err());

    let codec = Bzip2Codec::new();
    assert_eq!(
        codec
            .decompress(&stream, data.len() as u32)
            .expect("codec exact"),
        data
    );
    let too_small = codec
        .decompress(&stream, data.len() as u32 - 1)
        .expect_err("codec expected_len too small must fail during decode");
    assert!(too_small.to_string().contains("limit"), "{too_small}");
    let too_large = codec
        .decompress(&stream, data.len() as u32 + 1)
        .expect_err("codec expected_len too large");
    assert!(matches!(too_large, OmnizipError::LengthMismatch { .. }));

    // Multi-stream: the cap applies across all concatenated members.
    let a = compress_framed(b"alpha ", 1).expect("member a");
    let b = compress_framed(b"beta beta beta", 1).expect("member b");
    let mut both = a;
    both.extend_from_slice(&b);
    let combined = b"alpha beta beta beta";
    assert_eq!(decompress_multi_stream(&both).expect("multi"), combined);
    assert_eq!(
        decompress_multi_stream_with_limit(&both, combined.len()).expect("multi exact"),
        combined
    );
    assert!(decompress_multi_stream_with_limit(&both, combined.len() - 1).is_err());
    assert_eq!(
        codec
            .decompress(&both, combined.len() as u32)
            .expect("codec multi"),
        combined
    );
    assert!(codec.decompress(&both, combined.len() as u32 - 1).is_err());
}

#[test]
fn bzip2_decompression_bomb_is_bounded() {
    use omnizip::bzip2::{compress_framed, decompress_framed_with_limit, Bzip2Codec};

    // Highly RLE1-compressible input: tiny stream, large output.
    let zeros = vec![b'a'; 50_000];
    let stream = compress_framed(&zeros, 9).expect("compress zeros");
    assert!(
        stream.len() < 2_000,
        "bomb fixture too large: {}",
        stream.len()
    );

    let err = decompress_framed_with_limit(&stream, 1024).expect_err("bounded decode");
    assert!(err.to_string().contains("limit"), "unexpected error: {err}");
    let err = Bzip2Codec::new()
        .decompress(&stream, 1024)
        .expect_err("codec bounded decode");
    assert!(err.to_string().contains("limit"), "unexpected error: {err}");
}

#[test]
fn bzip2_legacy_container_bounded_and_lying_header() {
    use omnizip::bzip2::{decompress_unknown_len, decompress_unknown_len_with_limit, Bzip2Codec};

    let data = b"legacy block payload ".repeat(100);
    let codec = Bzip2Codec::new();
    let legacy = codec
        .compress_with_block_size(&data, 100_000)
        .expect("legacy compress");

    assert_eq!(
        decompress_unknown_len(&legacy).expect("legacy decode"),
        data
    );
    assert_eq!(
        decompress_unknown_len_with_limit(&legacy, data.len()).expect("legacy exact"),
        data
    );
    let err =
        decompress_unknown_len_with_limit(&legacy, data.len() - 1).expect_err("legacy limit-1");
    assert!(err.to_string().contains("limit"), "unexpected error: {err}");

    // Lie about the block's original length: must be rejected before
    // any allocation from the declared size.
    let mut lie = legacy;
    lie[8..12].copy_from_slice(&u32::MAX.to_be_bytes());
    let err =
        decompress_unknown_len_with_limit(&lie, 1024).expect_err("lying original_len under limit");
    assert!(err.to_string().contains("limit"), "unexpected error: {err}");
    assert!(
        decompress_unknown_len(&lie).is_err(),
        "lying original_len must also be rejected without a limit"
    );
}

// ---------------------------------------------------------------------------
// Deflate64
// ---------------------------------------------------------------------------

#[test]
fn deflate64_bounded_decode() {
    use omnizip::deflate64::wire::inflate64_with_limit as wire_inflate64_with_limit;
    use omnizip::deflate64::{decompress_with_limit, inflate64_with_limit, Deflate64Codec};

    let data = b"round and round the deflate64 garden we go. ".repeat(300);
    let codec = Deflate64Codec;
    let compressed = codec
        .compress(&data, CompressionLevel::new(6))
        .expect("deflate64 compress");

    assert_eq!(
        wire_inflate64_with_limit(&compressed, data.len()).expect("wire exact"),
        data
    );
    assert_eq!(
        inflate64_with_limit(&compressed, data.len()).expect("module exact"),
        data
    );
    assert_eq!(
        decompress_with_limit(&compressed, data.len()).expect("root module exact"),
        data
    );
    assert!(decompress_with_limit(&compressed, data.len() - 1).is_err());
    let err = wire_inflate64_with_limit(&compressed, data.len() - 1).expect_err("wire limit-1");
    assert!(err.contains("limit"), "unexpected error: {err}");
    assert!(inflate64_with_limit(&compressed, data.len() - 1).is_err());

    assert_eq!(
        codec
            .decompress(&compressed, data.len() as u32)
            .expect("codec exact"),
        data
    );
    assert_eq!(
        codec
            .decompress_with_limit(&compressed, data.len() as u32, data.len())
            .expect("codec limit exact"),
        data
    );
    assert!(codec
        .decompress_with_limit(&compressed, data.len() as u32, data.len() - 1)
        .is_err());

    let too_small = codec
        .decompress(&compressed, data.len() as u32 - 1)
        .expect_err("codec expected_len too small");
    assert!(too_small.to_string().contains("limit"), "{too_small}");
    let too_large = codec
        .decompress(&compressed, data.len() as u32 + 1)
        .expect_err("codec expected_len too large");
    assert!(matches!(too_large, OmnizipError::LengthMismatch { .. }));
}

#[test]
fn deflate64_bomb_and_lying_stored_header_are_bounded() {
    use omnizip::deflate64::wire::inflate64_with_limit;
    use omnizip::deflate64::Deflate64Codec;

    let zeros = vec![0u8; 200_000];
    let codec = Deflate64Codec;
    let compressed = codec
        .compress(&zeros, CompressionLevel::new(6))
        .expect("compress zeros");
    let err = inflate64_with_limit(&compressed, 4096).expect_err("bomb");
    assert!(err.contains("4096-byte limit"), "unexpected error: {err}");
    assert!(codec.decompress(&compressed, 4096).is_err());

    // Stored block (BFINAL=1, BTYPE=00) claiming a 65_535-byte body
    // while the input stops right after the header.
    let lying = [0x01u8, 0xFF, 0xFF, 0x00, 0x00];
    assert!(inflate64_with_limit(&lying, 100).is_err());

    // Same stored header with a body present, but a cap far below LEN.
    let mut stored = lying.to_vec();
    stored.extend(std::iter::repeat(0u8).take(65_535));
    let err = inflate64_with_limit(&stored, 100).expect_err("stored limit");
    assert!(err.contains("100-byte limit"), "unexpected error: {err}");
}

// ---------------------------------------------------------------------------
// Snappy
// ---------------------------------------------------------------------------

fn write_varint(mut value: u64) -> Vec<u8> {
    let mut out = Vec::new();
    while value >= 0x80 {
        out.push((value as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
    out
}

#[test]
fn snappy_bounded_decode_and_hostile_preamble() {
    use omnizip::snappy::{codec, decode_with_limit, decompress_with_limit, SnappyCodec};

    let data = b"the quick brown fox jumps over the lazy dog. ".repeat(100);
    let encoded = codec::encode(&data);

    assert_eq!(
        codec::decode_with_limit(&encoded, data.len()).expect("codec exact"),
        data
    );
    assert_eq!(
        decode_with_limit(&encoded, data.len()).expect("module exact"),
        data
    );
    assert_eq!(
        decompress_with_limit(&encoded, data.len()).expect("decompress exact"),
        data
    );
    let err = codec::decode_with_limit(&encoded, data.len() - 1).expect_err("limit-1");
    assert!(err.contains("limit"), "unexpected error: {err}");
    assert!(codec::decode_with_limit(&encoded, data.len() - 1).is_err());

    let snap = SnappyCodec;
    assert_eq!(
        snap.decompress(&encoded, data.len() as u32)
            .expect("codec exact"),
        data
    );
    let too_small = snap
        .decompress(&encoded, data.len() as u32 - 1)
        .expect_err("codec expected_len too small must fail during decode");
    assert!(too_small.to_string().contains("limit"), "{too_small}");
    let too_large = snap
        .decompress(&encoded, data.len() as u32 + 1)
        .expect_err("codec expected_len too large");
    assert!(matches!(too_large, OmnizipError::LengthMismatch { .. }));

    // Hostile preamble: a tiny frame declaring a terabyte of output.
    // Before the hardening this reached `Vec::with_capacity(1 << 40)`.
    let mut hostile = write_varint(1u64 << 40);
    hostile.extend_from_slice(&[0x00, b'A']);
    assert!(codec::decode(&hostile).is_err());
    let err = codec::decode_with_limit(&hostile, 1024).expect_err("hostile limit");
    assert!(err.contains("limit"), "unexpected error: {err}");
    assert!(snap.decompress(&hostile, 1024).is_err());

    // u64::MAX (ten-byte varint) is likewise rejected without panicking
    // on a capacity overflow.
    let mut max = write_varint(u64::MAX);
    max.push(0x00);
    assert!(codec::decode(&max).is_err());
    assert!(codec::decode_with_limit(&max, 1024).is_err());
}

// ---------------------------------------------------------------------------
// XZ warm-start prefix
// ---------------------------------------------------------------------------

fn push_vli(mut value: u64, out: &mut Vec<u8>) {
    loop {
        if value < 0x80 {
            out.push(value as u8);
            return;
        }
        out.push(((value as u8) & 0x7F) | 0x80);
        value >>= 7;
    }
}

/// Build an XZ stream whose single block header declares
/// `declared_uncompressed` bytes (with valid header CRC) but has no
/// payload. Used to prove the declared size is checked before any
/// allocation/decode.
fn xz_stream_with_declared_size(declared_uncompressed: u64) -> Vec<u8> {
    let mut stream = Vec::new();
    // Stream header: magic, descriptor=0, flags=0 (no check), CRC32.
    stream.extend_from_slice(&[0xFD, b'7', b'z', b'X', b'Z', 0x00, 0x00, 0x00]);
    let header_crc = omnizip::lzma::crc32(&stream[6..8]);
    stream.extend_from_slice(&header_crc.to_le_bytes());

    // Block header: 16 bytes total (first byte 3). Flags: compressed
    // size + uncompressed size present, one LZMA2 filter.
    let mut hdr = vec![3u8, 0xC0];
    push_vli(10, &mut hdr);
    push_vli(declared_uncompressed, &mut hdr);
    push_vli(0x21, &mut hdr); // LZMA2 filter id
    push_vli(1, &mut hdr); // props size
    hdr.push(0x00); // dict size 4 KiB
    assert_eq!(hdr.len(), 12, "header layout assumption");
    let crc = omnizip::lzma::crc32(&hdr);
    hdr.extend_from_slice(&crc.to_le_bytes());
    stream.extend_from_slice(&hdr);
    stream
}

#[test]
fn xz_prefix_bounded_decode() {
    use omnizip::lzma::encoder::lzma2::encode_lzma2_stream_with_prefix;
    use omnizip::lzma::lzma2::decode_lzma2_stream_with_prefix_limit;
    use omnizip::lzma::{
        xz_compress_with_options_and_prefix, xz_decompress_with_prefix,
        xz_decompress_with_prefix_limit, LzmaOptions,
    };

    let prefix: Vec<u8> = (0..20_000u32).map(|i| ((i * 31 + 7) % 251) as u8).collect();
    let mut data = prefix[10_000..20_000].to_vec();
    data.extend_from_slice(b"tail material not present in the prefix ");
    data.extend((0..5_000u32).map(|i| ((i * 17 + 3) % 241) as u8));

    let opts = LzmaOptions {
        dict_size: 1 << 20,
        ..LzmaOptions::default()
    };
    let stream = xz_compress_with_options_and_prefix(&data, &opts, &prefix).expect("warm xz");
    assert_eq!(
        xz_decompress_with_prefix(&stream, &prefix).expect("unbounded prefix decode"),
        data
    );
    assert_eq!(
        xz_decompress_with_prefix_limit(&stream, &prefix, data.len()).expect("prefix exact limit"),
        data
    );
    let err = xz_decompress_with_prefix_limit(&stream, &prefix, data.len() - 1)
        .expect_err("prefix limit-1");
    assert!(err.to_string().contains("limit"), "unexpected error: {err}");

    // Raw LZMA2 warm-start path, bounded and unbounded.
    let raw = encode_lzma2_stream_with_prefix(&data, &opts, &prefix).expect("warm lzma2");
    let (decoded, consumed) =
        decode_lzma2_stream_with_prefix_limit(&raw, opts.dict_size, &prefix, data.len())
            .expect("raw prefix exact");
    assert_eq!(decoded, data);
    assert_eq!(consumed, raw.len());
    assert!(
        decode_lzma2_stream_with_prefix_limit(&raw, opts.dict_size, &prefix, data.len() - 1)
            .is_err()
    );

    // Codec warm-start and cold paths also enforce expected_len as a
    // ceiling during decode.
    let codec = omnizip::lzma::LzmaCodec::new();
    let level = CompressionLevel::new(3);
    let warm = codec
        .compress_with_prefix(&data, level, &prefix)
        .expect("codec warm");
    assert_eq!(
        codec
            .decompress_with_prefix(&warm, data.len() as u32, &prefix)
            .expect("codec warm exact"),
        data
    );
    assert!(codec
        .decompress_with_prefix(&warm, data.len() as u32 - 1, &prefix)
        .is_err());
    let cold = codec.compress(&data, level).expect("codec cold");
    assert_eq!(
        codec
            .decompress(&cold, data.len() as u32)
            .expect("codec cold exact"),
        data
    );
    assert!(codec.decompress(&cold, data.len() as u32 - 1).is_err());
}

#[test]
fn xz_prefix_lying_block_header_is_rejected_before_decode() {
    use omnizip::lzma::xz_decompress_with_prefix_limit;

    let stream = xz_stream_with_declared_size(1u64 << 40);
    let err = xz_decompress_with_prefix_limit(&stream, b"prefix", 1024)
        .expect_err("declared size must be rejected");
    let msg = err.to_string();
    assert!(
        msg.contains("over the 1024-byte limit"),
        "unexpected error: {msg}"
    );
}
