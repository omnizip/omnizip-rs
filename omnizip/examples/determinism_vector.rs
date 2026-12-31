//! Determinism vector encoder for the cross-runtime matrix.
//! Reads bytes on stdin and writes the compressed output for one codec/level.

use omnizip::codecs::{Codec, CompressionLevel};
use std::io::{Read, Write};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let codec = args.first().map(String::as_str).unwrap_or("zstd");
    let level: u8 = args.get(1).and_then(|s| s.parse().ok()).unwrap_or(6);
    let cl = CompressionLevel::new(level);
    let mut data = Vec::new();
    std::io::stdin().read_to_end(&mut data).expect("stdin");
    let out = match codec {
        "zstd" => omnizip::zstd::ZstdCodec
            .compress(&data, cl)
            .map_err(|e| e.to_string()),
        "xz" => omnizip::lzma::LzmaCodec
            .compress(&data, cl)
            .map_err(|e| e.to_string()),
        "bzip2" => omnizip::bzip2::Bzip2Codec
            .compress(&data, cl)
            .map_err(|e| e.to_string()),
        "deflate" => omnizip::libdeflate::compress_raw(&data, level).map_err(|e| e.to_string()),
        "gzip" => {
            let opts = omnizip::archive_core::formats::gzip::GzipOptions {
                level: level.min(9),
                ..Default::default()
            };
            omnizip::archive_core::formats::gzip::compress(&data, &opts).map_err(|e| e.to_string())
        }
        "lz4" => omnizip::lz4::Lz4FastCodec
            .compress(&data, cl)
            .map_err(|e| e.to_string()),
        other => {
            eprintln!("unsupported codec {other}");
            std::process::exit(2);
        }
    }
    .expect("compress");
    std::io::stdout().write_all(&out).expect("stdout");
}
