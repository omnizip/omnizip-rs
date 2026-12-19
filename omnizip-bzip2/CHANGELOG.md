# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Other

- Fix q6/q9 single-stream sizes; parallel bzip2 blocks by @[object]

### Other

- Fast Huffman lookup and combined LF table in decoder by @[object]

### Other

- Single-pass cyclic-shift BWT counting sort by @[object]

### Other

- Radix-sort the BWT rank pairs by @[object]

### Added

- Per-member incremental emission for bzip2 + deflate by @[object]
- Bzip2 + deflate streaming decoders ([#712](https://github.com/omnizip/omnizip-rs/pull/712)) by @[object]

### Other

- Remove TODO boards from git — local-only policy; open work to GitHub issues by @[object]
