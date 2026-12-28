# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Other

- Move the RustCrypto stack to the 0.11 line and thiserror to 2 by @[object]

### Changed

- The RustCrypto stack moved to the 0.11 generation — `sha2` 0.11, `sha1` 0.11, `md-5` 0.11, `hmac` 0.13, `pbkdf2` 0.13, `digest` 0.11, `aes` 0.9, `ctr` 0.10 (`cipher` 0.5) — and `thiserror` to 2, so a consumer such as LimniFS resolves one RustCrypto stack instead of two ([#928](https://github.com/omnizip/omnizip-rs/issues/928)). The declared MSRV follows the 0.11 floor: `rust-version` is 1.85; 1.85 toolchains need `aes 0.9.2`, `sha2 0.11.0` and `ctutils 0.4.2` in their lock (newer patches declare 1.87+).

### Other

- Streaming gzip encoder, bounded-memory zstd decoder, tar entry offsets by @[object]

### Added

- Streaming gzip encoder: `GzipStreamingEncoder` (chunk in, compressed bytes out) and `GzipWriter<W: std::io::Write>` emit a single member byte-identical to `compress` for any chunking, with an incremental CRC32 (`Crc32`) and ISIZE trailer; inputs under 32 bytes take the same stored-block fallback as `compress` ([#924](https://github.com/omnizip/omnizip-rs/issues/924)).
- Bounded-memory block-level zstd decoder: `ZstdBlockStreamingDecoder` (implements `StreamingDecoder`) and `zstd_reader` / `zstd_reader_with_max_window` decode a single frame one block at a time, retaining only `min(Window_Size, max_window)` back-reference history (default 8 MiB), with incremental frame-checksum verification (`Xxh64`, also new) and named corrupt/truncated errors ([#923](https://github.com/omnizip/omnizip-rs/issues/923)).
- `TarStreamReader::entry_data_offset()`, `entry_data_len()` and `stream_position()` expose the current entry's absolute data offset and length across GNU long names, pax extended headers, base-256 sizes and skipped bodies ([#925](https://github.com/omnizip/omnizip-rs/issues/925)).

### Other

- Record that compress_with_options honours quality since 0.21.118 ([#919](https://github.com/omnizip/omnizip-rs/pull/919)) by @[object]

### Changed

- `BrotliCodec::compress_with_options` honours `quality` (since 0.21.118): q2–q11 follow the quality tiers again (q0–q1 the fast tiers, q2–q9 the greedy tier, q10–q11 the contest), so q5 output and encode time changed vs 0.21.117, where every quality silently produced the q1-class two-pass stream. Measured on 2.24 MB of text: q5 is 26% smaller (38,477 vs 50,495 B) and encodes at 79 MB/s (reference brotli q5: 84 MB/s); q1 encodes at 389 MB/s. Callers that need the old fast q1-class stream at q2–q9 can set `BROTLI_TP_BAND=1` (or pass `quality: Some(1)`).

### Fixed

- Gate flate2 and the container-crypto deps behind the features that use them by @[object]

### Fixed

- Strip the key prefix from pax extended-header values ([#914](https://github.com/omnizip/omnizip-rs/pull/914)) by @[object]
- Resolve ZIP64 local-header placeholder sizes from the central directory ([#913](https://github.com/omnizip/omnizip-rs/pull/913)) by @[object]

### Fixed

- Reject truncated Huffman streams instead of spinning ([#908](https://github.com/omnizip/omnizip-rs/pull/908)) by @[object]

### Other

- Close ratio and throughput gap vs libFLAC ([#899](https://github.com/omnizip/omnizip-rs/pull/899)) by @[object]

### Fixed

- Gate zip streaming DEFLATE on libdeflate, not the deflate feature by @[object]

### Added

- Streaming readers over Read/Seek for tar, zip, gzip and raw deflate by @[object]
- Resumable raw-DEFLATE decoder with snapshots by @[object]

### Fixed

- Honor xz dictionary property; inline optimal-parser hot paths by @[object]

### Fixed

- Correct PPMd context trie, FLAC stereo bps, Deflate64 64K/lazy parsing by @[object]

### Other

- Use add_observation in suffix-chain test by @[object]

### Other

- Fix unit test invocation and keep integration test at MSRV 1.75 by @[object]
- Merge workspace into single omnizip crate with flat modules by @[object]

### Other

- Updated the following local packages: omnizip-codecs, omnizip-bzip2, omnizip-libdeflate, omnizip-checksum, omnizip-crypto, omnizip-filters, omnizip-lzma, omnizip-archive-core, omnizip-cpio, omnizip-iso, omnizip-par2, omnizip-rar, omnizip-zstd, omnizip-rpm, omnizip-sevenzip, omnizip-tar, omnizip-deflate64, omnizip-zip, omnizip-lz4, cabriolet, omnizip-ole, omnizip-xar, excavate-rs, omnizip-blosc, omnizip-brotli, omnizip-deflate, omnizip-ppmd, omnizip-ffi, omnizip-flac, omnizip-fsst, omnizip-glza, omnizip-ricepp, omnizip-snappy, omnizip-zpaq by @[object]
