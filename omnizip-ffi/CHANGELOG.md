# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Other

- Add pure-Rust LZFSE codec with streaming and ZIP method 99 IPA support by @[object]
- Add pure-Rust bzip3 codec (encode/decode, file+frame, streaming) by @[object]

### Other

- Expose LZ4 and LZ4HC through the omnizip-ffi codec dispatch by @[object]

### Other

- Harden extraction policy: entry count, ratio grace, collisions, shared budget by @[object]

### Fixed

- Read the PPMd7 size from the 14-byte container header by @[object]

### Fixed

- Honor xz dictionary property; inline optimal-parser hot paths by @[object]

### Other

- Merge workspace into single omnizip crate with flat modules by @[object]

### Added

- Expose archive entry metadata accessors by @[object]

### Added

- Expose raw LZMA/LZMA2, Ruby-compatible filters, and checksum surfaces by @[object]
- Expose the RAR4 STORE writer over FFI by @[object]
- Complete RAR writer features and wire Rust tiers through FFI by @[object]

### Other

- MSI install-level surface (ozip_msi_*) ([#770](https://github.com/omnizip/omnizip-rs/pull/770)) by @[object]

### Added

- Store-only entry option + FFI writer for .pkg archives by @[object]

### Added

- XAR writer handle (`ozip_xar_writer_new` / `add_file` /
  `add_directory` / `add_symlink` / `finish` / `close`) with a
  `store_only` flag for `.pkg`-compatible archives; the flag defaults
  to compressed output when 0

### Fixed

- Self-sufficient MSRV leg, dead ffi dep, fmt by @[object]

### Other

- Remove TODO boards from git — local-only policy; open work to GitHub issues by @[object]

### Other

- Cross-build the cdylib for 11 platforms + ozip_version symbol by @[object]

### Added

- Archive-level tier — ArchHandle over every multi-entry reader by @[object]

### Added

- Ppmd7/ppmd8 param-carrying codec names by @[object]

### Added

- Ten-codec acceleration surface by @[object]
