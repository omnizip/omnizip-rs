# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Emit Creator packet and repeat critical packets in volume files by @[object]
- Complete RAR writer features and wire Rust tiers through FFI by @[object]

### Fixed

- Avoid re-reading the index when discovering sibling volumes from a relative path by @[object]
- Standard PAR 2.0 packet, GF(2^16) RS, verify and repair parity with par2cmdline by @[object]

### Other

- Remove TODO boards from git — local-only policy; open work to GitHub issues by @[object]
