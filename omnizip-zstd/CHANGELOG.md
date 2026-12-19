# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Other

- Tighten row finder and entropy-encode hot paths ([#840](https://github.com/omnizip/omnizip-rs/pull/840)) by @[object]

### Other

- Row-based match finder for lazy levels 5-12 ([#840](https://github.com/omnizip/omnizip-rs/pull/840)) by @[object]
- Slice-based sequence executor match copy ([#841](https://github.com/omnizip/omnizip-rs/pull/841)) by @[object]

### Other

- Reference DoubleFast parser for levels 2-4 by @[object]
- Use the reference mls-5/6 hash primes in the lazy parser by @[object]

### Fixed

- Plain decode rejects Dictionary_ID frames again by @[object]

### Other

- Cargo fmt by @[object]
- Merge pull request #793 from omnizip/fix/zstd-block-max-size by @[object]
- Enforce Block_Maximum_Size on compressed block output by @[object]

### Other

- Table-drive the LL/ML code lookups below 256 by @[object]

### Other

- Entropy-model table selection for large blocks ([#710](https://github.com/omnizip/omnizip-rs/pull/710)) by @[object]

### Other

- U32 wrapping state transitions in the FSE writer by @[object]

### Other

- Kill the per-hash memmove in the mls=5/6/7 hash by @[object]

### Fixed

- Self-sufficient MSRV leg, dead ffi dep, fmt by @[object]

### Other

- Remove TODO boards from git — local-only policy; open work to GitHub issues by @[object]

### Fixed

- Xz container validation + zstd dictionary-ID gate by @[object]

### Other

- Memoize split trials; OMNIZIP_ZSTD_SEQ_SPLIT opt-in for low strategies by @[object]
- Issue #315 residual regression gates — verified cleared by @[object]
