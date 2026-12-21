# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Expose archive entry metadata accessors by @[object]

### Added

- Close write-side parity gaps across zip, tar, cpio, and xar by @[object]

### Fixed

- #[expect(..., reason=)] is post-1.75 syntax — restore the floor by @[object]

### Other

- Remove TODO boards from git — local-only policy; open work to GitHub issues by @[object]

### Fixed

- EOF-checked inflate + 1032:1 expansion cap close a decompression bomb by @[object]

### Added

- Legacy ZipCrypto (PKWARE) read path by @[object]

### Other

- Zipcrypto interop — per-test archive paths by @[object]

### Added

- Parallel_create_with_password — AES zips go parallel by @[object]
