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

- Tar uname/gname, RAR5 attrs, CPIO odc by @[object]
- CRC in the header check field, zero trailer fields by @[object]

### Other

- BCJ2 folders + cpio: old portable (odc) — the last excavate corpus gaps ([#759](https://github.com/omnizip/omnizip-rs/pull/759)) by @[object]
