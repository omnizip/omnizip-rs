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

- Expose the RAR4 STORE writer over FFI by @[object]
- Complete RAR writer features and wire Rust tiers through FFI by @[object]

### Fixed

- Keep RAR5 encryption MSRV 1.75 compatible by @[object]
- Tar uname/gname, RAR5 attrs, CPIO odc by @[object]

### Other

- Remove TODO boards from git — local-only policy; open work to GitHub issues by @[object]
