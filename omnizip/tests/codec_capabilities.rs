//! Coverage test for `Codec::capabilities()` and `MemoryBudget` on every
//! built-in codec (issues #1089).
//!
//! Every codec registered in the engine must return accurate, non-default
//! capability metadata (level range, streaming support, dictionary /
//! content-type flags, throughput) and a level-aware memory estimate.

#![cfg(feature = "all")]

use omnizip::blosc::BloscCodec;
use omnizip::brotli::BrotliCodec;
use omnizip::bzip2::Bzip2Codec;
use omnizip::bzip3::Bzip3Codec;
use omnizip::codecs::{Capabilities, Codec, CodecId, CompressionLevel, MemoryBudget};
use omnizip::deflate::DeflateCodec;
use omnizip::deflate64::Deflate64Codec;
use omnizip::filters::{BcjX86Filter, FilteredCodec};
use omnizip::flac::FlacCodec;
use omnizip::fsst::FsstCodec;
use omnizip::glza::GlzaCodec;
use omnizip::libdeflate::LibdeflateCodec;
use omnizip::lz4::{Lz4FastCodec, Lz4HcCodec};
use omnizip::lzfse::LzfseCodec;
use omnizip::lzma::LzmaCodec;
use omnizip::ppmd::{Ppmd7Codec, Ppmd8Codec};
use omnizip::ricepp::RiceppCodec;
use omnizip::snappy::SnappyCodec;
use omnizip::zpaq::ZpaqCodec;
use omnizip::zstd::ZstdCodec;

#[derive(Clone, Copy)]
struct Expected {
    min_level: u8,
    max_level: u8,
    streaming: bool,
    has_static_dictionary: bool,
    content_type_aware: bool,
    approx_throughput_mbps: u32,
}

fn sample() -> Vec<u8> {
    let phrase = b"The quick brown fox jumps over the lazy dog. ";
    phrase.iter().copied().cycle().take(1024).collect()
}

fn check<C: Codec + MemoryBudget>(codec: &C, expected: Expected) -> CodecId {
    let name = codec.name();
    let caps = codec.capabilities();
    assert_ne!(
        caps,
        Capabilities::default(),
        "{name} must override capabilities"
    );
    assert_eq!(caps.min_level, expected.min_level, "{name} min_level");
    assert_eq!(caps.max_level, expected.max_level, "{name} max_level");
    assert_eq!(caps.streaming, expected.streaming, "{name} streaming");
    assert_eq!(
        caps.has_static_dictionary, expected.has_static_dictionary,
        "{name} has_static_dictionary"
    );
    assert_eq!(
        caps.content_type_aware, expected.content_type_aware,
        "{name} content_type_aware"
    );
    assert_eq!(
        caps.approx_throughput_mbps, expected.approx_throughput_mbps,
        "{name} approx_throughput_mbps"
    );
    assert!(caps.parallel_batch, "{name} parallel_batch");

    // supports_level agrees with the bounds.
    assert!(caps.supports_level(caps.min_level), "{name} min level");
    assert!(caps.supports_level(caps.max_level), "{name} max level");
    if caps.min_level > 0 {
        assert!(
            !caps.supports_level(caps.min_level - 1),
            "{name} below min level"
        );
    }
    if caps.max_level < u8::MAX {
        assert!(
            !caps.supports_level(caps.max_level + 1),
            "{name} above max level"
        );
    }
    // The codec's own profile mappings must fall inside its advertised range.
    for level in [
        codec.default_fast_level(),
        codec.default_balanced_level(),
        codec.default_max_ratio_level(),
    ] {
        assert!(
            caps.supports_level(level),
            "{name} default level {level} outside {:?}",
            (caps.min_level, caps.max_level)
        );
    }

    // A round trip at the minimum and balanced levels (skipping the maximum
    // for very expensive tiers keeps the coverage test quick).
    let data = sample();
    let mut levels = vec![caps.min_level, codec.default_balanced_level()];
    levels.sort_unstable();
    levels.dedup();
    for level in levels {
        let compressed = codec
            .compress(&data, CompressionLevel::new(level))
            .unwrap_or_else(|error| panic!("{name} compress at level {level}: {error}"));
        let plain = codec
            .decompress(&compressed, data.len() as u32)
            .unwrap_or_else(|error| panic!("{name} decompress at level {level}: {error}"));
        assert_eq!(plain, data, "{name} round trip at level {level}");
    }

    // Deterministic, non-zero, monotonic memory estimates that cover the
    // input length.
    let level = CompressionLevel::new(codec.default_balanced_level());
    let small = codec.estimated_compress_memory(0, level);
    let mid = codec.estimated_compress_memory(1024, level);
    let big = codec.estimated_compress_memory(1 << 20, level);
    assert!(small > 0, "{name} compress estimate at 0 bytes");
    assert!(
        small <= mid && mid <= big,
        "{name} compress estimate not monotonic: {small} {mid} {big}"
    );
    assert!(
        big >= 1 << 20,
        "{name} compress estimate {big} below input length"
    );
    let dec0 = codec.estimated_decompress_memory(0);
    let dec1 = codec.estimated_decompress_memory(1024);
    let decb = codec.estimated_decompress_memory(1 << 20);
    assert!(dec0 > 0, "{name} decompress estimate at 0 bytes");
    assert!(
        dec0 <= dec1 && dec1 <= decb,
        "{name} decompress estimate not monotonic: {dec0} {dec1} {decb}"
    );
    assert!(
        decb >= 1 << 20,
        "{name} decompress estimate {decb} below original length"
    );
    // Estimates must be pure functions of (input_len, level).
    assert_eq!(big, codec.estimated_compress_memory(1 << 20, level));
    assert_eq!(decb, codec.estimated_decompress_memory(1 << 20));

    codec.id()
}

#[test]
fn every_builtin_codec_reports_accurate_capabilities_and_memory() {
    let mut ids = Vec::new();

    ids.push(check(
        &Lz4FastCodec,
        Expected {
            min_level: 1,
            max_level: 1,
            streaming: true,
            has_static_dictionary: false,
            content_type_aware: false,
            approx_throughput_mbps: 500,
        },
    ));
    ids.push(check(
        &Lz4HcCodec,
        Expected {
            min_level: 1,
            max_level: 12,
            streaming: true,
            has_static_dictionary: false,
            content_type_aware: false,
            approx_throughput_mbps: 75,
        },
    ));
    ids.push(check(
        &ZstdCodec,
        Expected {
            min_level: 1,
            max_level: 22,
            streaming: true,
            has_static_dictionary: false,
            content_type_aware: false,
            approx_throughput_mbps: 100,
        },
    ));
    ids.push(check(
        &LzmaCodec,
        Expected {
            min_level: 0,
            max_level: 9,
            streaming: true,
            has_static_dictionary: true,
            content_type_aware: false,
            approx_throughput_mbps: 10,
        },
    ));
    ids.push(check(
        &BrotliCodec,
        Expected {
            min_level: 0,
            max_level: 11,
            streaming: false,
            has_static_dictionary: true,
            content_type_aware: true,
            approx_throughput_mbps: 50,
        },
    ));
    ids.push(check(
        &DeflateCodec,
        Expected {
            min_level: 0,
            max_level: 9,
            streaming: true,
            has_static_dictionary: false,
            content_type_aware: false,
            approx_throughput_mbps: 120,
        },
    ));
    ids.push(check(
        &LibdeflateCodec,
        Expected {
            min_level: 0,
            max_level: 9,
            streaming: true,
            has_static_dictionary: false,
            content_type_aware: false,
            approx_throughput_mbps: 120,
        },
    ));
    ids.push(check(
        &Deflate64Codec,
        Expected {
            min_level: 0,
            max_level: 9,
            streaming: false,
            has_static_dictionary: false,
            content_type_aware: false,
            approx_throughput_mbps: 40,
        },
    ));
    ids.push(check(
        &Bzip2Codec,
        Expected {
            min_level: 1,
            max_level: 9,
            streaming: true,
            has_static_dictionary: false,
            content_type_aware: false,
            approx_throughput_mbps: 15,
        },
    ));
    ids.push(check(
        &Bzip3Codec,
        Expected {
            min_level: 1,
            max_level: 9,
            streaming: true,
            has_static_dictionary: false,
            content_type_aware: false,
            approx_throughput_mbps: 4,
        },
    ));
    ids.push(check(
        &LzfseCodec,
        Expected {
            min_level: 0,
            max_level: 9,
            streaming: true,
            has_static_dictionary: false,
            content_type_aware: false,
            approx_throughput_mbps: 150,
        },
    ));
    ids.push(check(
        &SnappyCodec,
        Expected {
            min_level: 0,
            max_level: 0,
            streaming: false,
            has_static_dictionary: false,
            content_type_aware: false,
            approx_throughput_mbps: 400,
        },
    ));
    ids.push(check(
        &Ppmd7Codec,
        Expected {
            min_level: 0,
            max_level: 22,
            streaming: false,
            has_static_dictionary: false,
            content_type_aware: false,
            approx_throughput_mbps: 5,
        },
    ));
    ids.push(check(
        &Ppmd8Codec,
        Expected {
            min_level: 0,
            max_level: 22,
            streaming: false,
            has_static_dictionary: false,
            content_type_aware: false,
            approx_throughput_mbps: 3,
        },
    ));
    ids.push(check(
        &ZpaqCodec,
        Expected {
            min_level: 0,
            max_level: 9,
            streaming: false,
            has_static_dictionary: false,
            content_type_aware: false,
            approx_throughput_mbps: 1,
        },
    ));
    ids.push(check(
        &GlzaCodec,
        Expected {
            min_level: 0,
            max_level: 0,
            streaming: false,
            has_static_dictionary: false,
            content_type_aware: false,
            approx_throughput_mbps: 1,
        },
    ));
    ids.push(check(
        &FsstCodec,
        Expected {
            min_level: 0,
            max_level: 0,
            streaming: false,
            has_static_dictionary: false,
            content_type_aware: false,
            approx_throughput_mbps: 400,
        },
    ));
    ids.push(check(
        &RiceppCodec::new(),
        Expected {
            min_level: 0,
            max_level: 0,
            streaming: false,
            has_static_dictionary: false,
            content_type_aware: false,
            approx_throughput_mbps: 200,
        },
    ));
    ids.push(check(
        &FlacCodec,
        Expected {
            min_level: 0,
            max_level: 0,
            streaming: false,
            has_static_dictionary: false,
            content_type_aware: false,
            approx_throughput_mbps: 50,
        },
    ));
    ids.push(check(
        &BloscCodec,
        Expected {
            min_level: 0,
            max_level: 0,
            streaming: false,
            has_static_dictionary: false,
            content_type_aware: false,
            approx_throughput_mbps: 400,
        },
    ));

    // Coverage: every non-reserved CodecId constant is exercised.
    let mut expected_ids = vec![
        CodecId::LZ4,
        CodecId::LZ4_HC,
        CodecId::ZSTD,
        CodecId::LZMA,
        CodecId::BROTLI,
        CodecId::DEFLATE,
        CodecId::LIBDEFLATE,
        CodecId::DEFLATE64,
        CodecId::BZIP2,
        CodecId::BZIP3,
        CodecId::LZFSE,
        CodecId::SNAPPY,
        CodecId::PPMD7,
        CodecId::PPMD8,
        CodecId::ZPAQ,
        CodecId::GLZA,
        CodecId::FSST,
        CodecId::RICEPP,
        CodecId::FLAC,
        CodecId::BLOSC,
    ];
    expected_ids.sort_unstable_by_key(|id| id.as_u16());
    ids.sort_unstable_by_key(|id| id.as_u16());
    assert_eq!(ids, expected_ids, "every built-in codec id must be covered");
}

#[test]
fn level_dependent_memory_estimates_scale_with_level() {
    fn assert_scales<C: MemoryBudget>(codec: &C, name: &str, low: u8, high: u8) {
        let len = 2 * 1024 * 1024;
        let low_mem = codec.estimated_compress_memory(len, CompressionLevel::new(low));
        let high_mem = codec.estimated_compress_memory(len, CompressionLevel::new(high));
        assert!(
            high_mem > low_mem,
            "{name}: level {high} estimate {high_mem} should exceed level {low} estimate {low_mem}"
        );
    }
    assert_scales(&ZstdCodec, "zstd", 1, 19);
    assert_scales(&LzmaCodec, "lzma", 1, 9);
    assert_scales(&BrotliCodec, "brotli", 1, 11);
    assert_scales(&DeflateCodec, "deflate", 0, 9);
    assert_scales(&LibdeflateCodec, "libdeflate", 0, 9);
    assert_scales(&Bzip2Codec, "bzip2", 1, 9);
    assert_scales(&Bzip3Codec, "bzip3", 1, 6);
    assert_scales(&ZpaqCodec, "zpaq", 0, 9);
    // PPMd8's context-trie estimate scales with the order selected by level.
    let ppmd8_low = Ppmd8Codec.estimated_compress_memory(64 * 1024, CompressionLevel::new(0));
    let ppmd8_high = Ppmd8Codec.estimated_compress_memory(64 * 1024, CompressionLevel::new(22));
    assert!(ppmd8_high > ppmd8_low);
}

#[test]
fn fixed_level_codecs_report_single_level() {
    // Codecs whose encoder ignores CompressionLevel advertise [0, 0] and map
    // every profile to 0.
    fn fixed<C: Codec>(codec: &C, name: &str) {
        let caps = codec.capabilities();
        assert_eq!((caps.min_level, caps.max_level), (0, 0), "{name}");
        assert_eq!(codec.default_fast_level(), 0, "{name}");
        assert_eq!(codec.default_balanced_level(), 0, "{name}");
        assert_eq!(codec.default_max_ratio_level(), 0, "{name}");
    }
    fixed(&SnappyCodec, "snappy");
    fixed(&FsstCodec, "fsst");
    fixed(&GlzaCodec, "glza");
    fixed(&RiceppCodec::new(), "ricepp");
    fixed(&FlacCodec, "flac");
    fixed(&BloscCodec, "blosc");
}

#[test]
fn filtered_codec_forwards_inner_metadata_and_memory() {
    let filtered = FilteredCodec::new(ZstdCodec, BcjX86Filter);
    let inner = ZstdCodec.capabilities();
    assert_eq!(filtered.capabilities(), inner);
    let level = CompressionLevel::new(6);
    assert!(
        filtered.estimated_compress_memory(4096, level)
            > ZstdCodec.estimated_compress_memory(4096, level)
    );
    assert!(
        filtered.estimated_decompress_memory(4096) > ZstdCodec.estimated_decompress_memory(4096)
    );
}
