# ADR-0011: Single omnizip crate with per-module features

- **Status:** accepted
- **Date:** 2026-12-21
- **Deciders:** Ronald Tse, omnizip-rs maintainers
- **Supersedes:** [ADR-0002](0002-one-crate-per-family.md)

## Context

ADR-0002 split the workspace into one published crate per algorithm family,
plus abr-crate boundaries: 35 crates on crates.io, one version bump and
changelog per crate per release, and language bindings depending on dozens
of crates at once. Users who wanted "omnizip" had to depend on the umbrella
crate (a thin re-export of the 33 library crates) while the individual
crates became a fragmented public surface.

At the same time the archive-format library (`cabriolet`) and the
recursive archive extractor (`excavate-rs`) were folded into the omnizip
family, keeping legacy library names as their public namespaces.

## Decision

1. **One library crate: `omnizip`.** Every former library crate becomes a
   module under `omnizip/src/<module>/`:
   codecs (`lzma`, `zstd`, ...), containers (`zip`, `tar`, ...), shared
   layers (`codecs`, `filters`, `checksum`, `crypto`, `archive_core`),
   and the two former libraries under domain names:
   - `cabriolet` -> top-level format modules `omnizip::cab`, `chm`, `hlp`,
     `lit`, `kwaj`, `szdd`, `oab` and `installshield` (one module per format;
     the vendor grouping was removed on 2026-12-31)
   - `excavate-rs` (lib `excavate`) -> `omnizip::extraction` (recursive
     recursive archive extraction, a separate feature)
2. **Per-module Cargo features.** `default = ["all"]` preserves the
   one-dependency-gives-everything experience. `default-features = false`
   + any subset of module features builds a trimmed crate; feature
   dependencies encode the real inter-module needs (e.g. `zip` enables
   `archive_core`, `libdeflate`, `crypto`, ...). The optional SIMD
   accelerators (`simd-lpc`, `fft-acf`, `simd-delta`, `simd-huffman`) stay
   opt-in.
3. **The boundary that remains:** `omnizip-ffi` (C-ABI cdylib for the Ruby
   gem, the only crate allowed `unsafe` in a scoped shim), `ozip` (CLI),
   and the unpublished benchmark/test harnesses. `omnizip` itself stays
   `#![forbid(unsafe_code)]`.
4. **No external XML dependency:** the XAR TOC uses a small in-crate XML
   reader/writer (preserving byte-identical output) so the crate's
   dependency closure stays at the declared Rust 1.75 MSRV.

The former crates remain on crates.io frozen at 0.21.136; the workspace no
longer builds or publishes them.

## Consequences

**Positive**
- One dependency, one version, one changelog, one docs.rs page.
- Users can trim compile time/code size via features
  (`omnizip = { version = "0.21", default-features = false, features = ["zstd", "zip"] }`).
- Bindings depend on one crate; crate naming no longer leaks internal
  split history (`cabriolet`, `excavate-rs`).
- Feature graph derived from actual module references — no guessed edges.

**Negative**
- A single package's compilation is monolithic; per-module CI grouping
  uses test filters instead of `-p <crate>`.
- Removing crates from the workspace stops updates for users pinned to an
  individual `omnizip-*` crate at 0.21.136; migration is to
  `omnizip::<module>`.
- Feature unification applies across all modules in one build.

## References

- PR: restructure/single-crate (this change)
- `omnizip/Cargo.toml` — feature table
- `docs/history/crates/` — archived per-crate changelogs
