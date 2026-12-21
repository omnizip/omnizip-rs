# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Expose archive entry metadata accessors by @[object]

### Added

- Close write-side parity gaps across zip, tar, cpio, and xar by @[object]

### Added

- Store-only entry option + FFI writer for .pkg archives by @[object]

### Added

- `XarWriter::with_store_only`: store every entry verbatim
  (`application/octet-stream`) for macOS `.pkg` compatibility; the
  default compressed output is byte-identical to before

### Other

- Remove TODO boards from git — local-only policy; open work to GitHub issues by @[object]

### Fixed

- 32-bit arm compile + musl cdylib emission by @[object]
