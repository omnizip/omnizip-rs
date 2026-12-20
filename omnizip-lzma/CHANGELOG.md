# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Add greedy_match_len and skip_insert_stride optimal-parser knobs by @[object]

### Other

- Raise block-parallel worker cap to 16 and work-steal blocks by @[object]

### Added

- Add block_size and depth options to LzmaOptions by @[object]

### Other

- Word-at-a-time BT4 walk and slice-window match lengths by @[object]

### Added

- Expose raw LZMA/LZMA2, Ruby-compatible filters, and checksum surfaces by @[object]

### Fixed

- Decode lzip v0 trailer boundaries and verify member CRCs by @[object]
- Say "unsupported" for unsupported check/filter/header cases by @[object]

### Other

- Expose LzmaOptions on LzmaCompressor by @[object]

### Other

- BCJ2 folders + cpio: old portable (odc) — the last excavate corpus gaps ([#759](https://github.com/omnizip/omnizip-rs/pull/759)) by @[object]

### Fixed

- Self-sufficient MSRV leg, dead ffi dep, fmt by @[object]

### Other

- Remove TODO boards from git — local-only policy; open work to GitHub issues by @[object]

### Fixed

- Exact chunk-tail rule closes the last xz corpus case by @[object]

### Fixed

- Bounds-check xz block padding on truncated input by @[object]
- Xz container validation + zstd dictionary-ID gate by @[object]
