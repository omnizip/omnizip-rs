# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [1.0.0] - 2027-01-02

### Added

- Bounded-output decode APIs and streaming writers/extraction surface
- Pure-Rust LZFSE and bzip3 codecs; Zstandard seekable/patch-from/dcz framing
- SemVer 1.0 compatibility baseline; runtime packages may iterate their
  binding patch independently while recording and exposing the exact engine
  version (`omnizip::version()`, FFI `ozip_version()`)

## [Unreleased]

### Fixed

- Bound RAR3 VM code refill and getbits reads ([#1125](https://github.com/omnizip/omnizip-rs/pull/1125)) by @[object]

### Added

- Add bounded-output decode APIs (#1116 part 1) by @[object]

### Fixed

- Bound decoded output for zpaq, glza, flac and ricepp ([#1116](https://github.com/omnizip/omnizip-rs/pull/1116)) by @[object]

### Other

- Preserve LengthMismatch for Brotli expected_len ceiling by @[object]
- Import xz_decompress in lzma codec tests by @[object]

### Other

- Keep range-decoder state local and bulk-copy matches by @[object]

### Added

- Enforce pre-allocation memory bounds in readers ([#1088](https://github.com/omnizip/omnizip-rs/pull/1088)) by @[object]
- Extend ZIP methods, compressed TAR wrappers and solid caps by @[object]
- Populate capabilities/MemoryBudget and add chunked file APIs by @[object]
- Add bounded-memory TAR and ZIP stream writers by @[object]
- Add bounded-memory streaming extraction API by @[object]

### Other

- Fix TarStreamEntry size Option assertion in memory gate by @[object]
- Fix streaming writer memory test API types by @[object]
- Add bounded streaming writer memory gate and CI workflow by @[object]
- Fix nightly fuzz crashes and list GNU sparse TAR metadata by @[object]
- Build FSE sequence tables without heap allocations by @[object]

### Other

- Speed up DEFLATE inflate hot paths by @[object]
- Optimize Deflate64 encode hot paths and stream archive extraction by @[object]
- Add deterministic IDML/EPUB package writer and bounded ZIP reads by @[object]
- Fix ZIP AES extra assertion and handle Lzfse in ozip create match by @[object]
- Add pure-Rust LZFSE codec with streaming and ZIP method 99 IPA support by @[object]
- Add pure-Rust bzip3 codec (encode/decode, file+frame, streaming) by @[object]
- Speed up archive CRC32 with slicing-by-8 tables by @[object]

### Other

- Use distinct dictionary bytes in dcz mismatch assertion by @[object]
- Use non-word test dictionary bytes in dcz test by @[object]
- Add Zstandard seekable format, patch-from and RFC 9842 dcz framing by @[object]
- Add ZIP methods 98/99/91 boundaries and sparse TAR validation ([#1030](https://github.com/omnizip/omnizip-rs/pull/1030)) by @[object]
- Pass Option password in 7z filter encryption test by @[object]
- Fix moved plain length in solid 7z filter branch by @[object]
- Fix 7z writer filtered data clone type by @[object]
- Add 7z writer Delta/BCJ filter pipeline and document RAR boundary by @[object]

### Other

- Add opt-in Tokio async I/O adapters ([#1034](https://github.com/omnizip/omnizip-rs/pull/1034)) by @[object]
- Fix Windows mtree verify test by omitting Unix-only symlink entry by @[object]
- Fix LHA CRC test target and BSD ar interop expectation by @[object]
- Fix unstable slice call in general formats test by @[object]
- Fix wasm32 ar size check, rustfmt and mtree test expectations by @[object]
- Add ar/deb, LHA/LZH, WARC and mtree format support by @[object]
- Add ZIP method 95 (XZ) read and write support by @[object]

### Other

- Use ordered collections in extraction path to avoid Windows RandomState crash by @[object]
- Use neutral wording for Hutter Prize and decoder review references by @[object]

### Other

- Fix 7z number encoding at varint boundary values by @[object]

### Other

- Format XZ overflow regression test by @[object]
- Fix XZ block header size overflow on 0xFF header byte by @[object]

### Other

- Unify determinism vector error types by @[object]
- Format determinism vector example by @[object]
- Use a library-matched Rust helper for determinism matrix vectors by @[object]
- Fix zero-run regression test inputs to match the clamped-refill hang by @[object]
- Use explicit format arguments in zstd table error messages by @[object]
- Harden Zstd 1.6 decoder paths and document the Zstd 1.6 / 2027 decoder-hardening review by @[object]
- Harden header arithmetic and OLE directory walk against crafted archives by @[object]
- Fuzz archive parsers and extraction walker; add hostile-corpus regressions by @[object]
- Import ArchiveWriter trait in extraction policy tests by @[object]
- Harden extraction policy: entry count, ratio grace, collisions, shared budget by @[object]
- Add 7z ARM64/ARMThumb filters and encrypted ZIPX tests; document remaining filters by @[object]
- Read legacy ZIP Zstandard method 20 entries by @[object]
- Fix simd-huffman standalone feature build by @[object]

### Other

- Rename nested extraction feature to extraction by @[object]

### Other

- Flatten archive formats into the top-level omnizip modules by @[object]

### Other

- Widen block type switch codes to u16 by @[object]

### Other

- Fix pre-block-split level mapping by @[object]
- Recalculate min match length per block by @[object]
- Raise level 9 nice_len to 273 (xz -9e extreme) by @[object]
- Port the reference pre-block splitter and use 128 KiB blocks by @[object]

### Other

- Faster level 3 packing and Huffman coding, same output bytes by @[object]
- Keep the Huffman loop in registers and rerun it to the end of the stream by @[object]
- Cheaper prices, tree updates and probes when packing, same output bytes by @[object]
- Decode literals, sequences and matches in batches, safe code only by @[object]
- Check the parser's distance code against the ring before writing it by @[object]

### Other

- History-only far matcher with improving-length ladder for large window by @[object]
- Encode large-window distances beyond the 24-bit cap by @[object]
- Add large-window encoding for WBITS 25..=30 by @[object]
- Make codec timing clock-free and add wasm smoke test by @[object]
- Preserve legacy stride>1 prefix output and add fast prefix mode by @[object]
- Prime the preset-dictionary prefix once and speed up BT4 store-only inserts by @[object]
- Mirror libdeflate adaptive block split in streaming encoder by @[object]

### Other

- Close remaining ratio parity gaps by @[object]

### Other

- Record that omnizip's zpaq is its own format by @[object]

### Changed

- Document that `omnizip::zpaq` is omnizip's own context-mixing codec and wire format (`ZPAQ\0` container) — it is not wire-compatible with the third-party `zpaq` 7.15 CLI format, and interop with the reference zpaq tool is out of scope ([#900](https://github.com/omnizip/omnizip-rs/issues/900)). No behavior change.

### Other

- Warm-start preset-dictionary LZMA2/xz + max-ratio walk speedups by @[object]

### Added

- Warm-start (preset dictionary) LZMA / LZMA2 / XZ compression ([#902](https://github.com/omnizip/omnizip-rs/issues/902)): `encode_lzma2_stream_with_prefix` / `decode_lzma2_stream_with_prefix`, `xz_compress_with_options_and_prefix` / `xz_decompress_with_prefix`, and the level API `LzmaCodec::compress_with_prefix` / `decompress_with_prefix` (`capabilities().has_static_dictionary` is now `true`). Match-finder API: `HashChainMatchFinder::new_seeded` / `Bt4MatchFinder::new_seeded` build primed finders from a prefix without re-hashing. The semantics follow liblzma's `preset_dict`: only the last `dict_size` prefix bytes are used, positions count from the start of that tail, and the first chunk is a reset-level-2 chunk (no dictionary reset). `.xz` has no marker for a preset dictionary, so warmed streams decode with the same prefix through `xz_decompress_with_prefix`; cold streams stay standard `xz -d`-compatible. Verified against liblzma 5.8.4 raw LZMA2 both directions; see `docs/lzma-warm-start.md`.

### Changed

- LZMA max-ratio encoder throughput (output byte-identical): the BT4 match finder sizes its cyclic window to the buffer instead of the dictionary (a level-9 4 MiB input no longer allocates and zeroes 512 MiB of tree slots; the 4-byte fixed cost drops 64 ms → 8 ms), and the tree-walk / optimal-parser hot loops hoist their locals and drop the per-node `Option` and stride checks. On a 6.36 MiB source corpus level 9 measured 3.76 s → 3.11 s and the LimniFS max-ratio option set 3.85 s → 2.94 s (best-of-3, shared host); the remaining bound (memory-latency-bound BT4 tree walk, no unsafe/prefetch, output-preserving constraint) is documented in `docs/lzma-warm-start.md`.

### Other

- Port 7-Zip's Ppmd7 (PPMdH) for ratio and speed parity by @[object]

### Changed

- PPMd7 is now the 7-Zip Ppmd7 (PPMdH) codec: the codec stream is the 7-Zip `Ppmd7z` format (port of 7-Zip's public-domain `Ppmd7.c`/`Ppmd7Enc.c`/`Ppmd7Dec.c`), so for the same order and arena size the encoder is byte-identical to 7-Zip and 7-Zip decodes our streams directly. On the 14-file Calgary corpus the packed sizes equal `7zz -m0=PPMd:o=4` (808,507 bytes) and `o=6` (768,940 bytes) exactly — closing the ratio gap vs 7-Zip — and decode runs at > 10 MiB/s in release (was ~0.3–0.5 MiB/s). The `PPMD\0` container carries the arena size after the order byte (14-byte header; old custom-format streams are no longer decoded). The 7z reader decodes `PPMd` folders and `SevenZipMethod::Ppmd` writes them ([#897](https://github.com/omnizip/omnizip-rs/issues/897)).

### Other

- Rustfmt the phase-2 selection test by @[object]
- Batch rule extraction, Manber-Myers SA, shared Huffman lengths by @[object]

### Changed

- GLZA encoder throughput: the grammar builder now batches rule extraction (occurrence positions come from the suffix array, a covered-position map resolves overlaps, and the working sequence is rebuilt once per pass), builds the suffix array with Manber-Myers doubling over symbol codes, finds LCP runs with a monotonic stack, and delegates Huffman code lengths to the shared package-merge builder. A 32 KiB corpus encodes in ~10–30 ms (was ~5–20 s) and a 1 MiB corpus at about 1 MiB/s; rule extraction stops once the best gain drops below 16. Ratios improve on every corpus tested against the previous encoder (32 KiB text 0.168 vs 0.182, DNA 0.297 vs 0.299) and periodic/constant inputs collapse far further (32 KiB all-zero 79 B vs 1303 B, repeated HTML 112 B vs 1142 B). The wire format is unchanged and existing streams decode as before ([#901](https://github.com/omnizip/omnizip-rs/issues/901)).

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
