# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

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
