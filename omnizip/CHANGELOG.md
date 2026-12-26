# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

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
