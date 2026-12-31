# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What this repo is

Pure-Rust ports of omnizip's Ruby compression codecs. The Ruby implementations at
[`../omnizip`](https://github.com/omnizip/omnizip) (sibling directory) are the
**algorithmic reference**; every Rust module is a line-by-line translation of the
corresponding Ruby file. The C reference libraries (`tukaani-project/xz`,
`facebook/zstd`) are consulted only for perf tuning **after** the Ruby port is
verified correct.

Consumer: [LimniFS](https://github.com/limnifs/limnifs) — content-addressed FS
where `DropId = BLAKE3(plaintext)`. Codec non-determinism breaks dedup, so
**every encoder must produce byte-identical output for the same input + level
across runs, machines, and Rust versions.**

Three source-of-truth docs you must read before any porting work:
- [`PLAN.md`](PLAN.md) — Ruby → Rust module map and phased delivery for LZMA + ZSTD.
- GitHub issues — open work tracked at
  https://github.com/omnizip/omnizip-rs/issues (TODO boards are local-only,
  gitignored, never committed; their history lives in git).
- [`CONTEXT.md`](CONTEXT.md) — domain glossary (codec families, containers,
  parity/ratio/sweep/tier/bank vocabulary) with ADR cross-references.

## Build, test, lint

```bash
cargo build --workspace                 # build every workspace member
cargo test -p omnizip                   # all unit + integration tests
cargo test -p omnizip --lib lzma::      # unit tests for one module (substring filter)
cargo test -p omnizip --lib lzma::bit_model  # single test module
cargo test -p omnizip --test zip_zip64  # one integration test target
cargo test -p omnizip --no-default-features --features zstd,zip --lib  # tailored build
cargo test --workspace                  # also runs the harness crates
cargo clippy --workspace --all-targets -- -A clippy::pedantic
cargo fmt --all -- --check
```

Toolchain: stable Rust ≥ 1.85 (per `Cargo.toml` `rust-version` — the RustCrypto 0.11 floor, #928); edition 2021;
`resolver = "2"`.

## Workspace architecture

One published library crate, `omnizip`, with one module per family (ADR-0011
supersedes the old one-crate-per-family layout). `omnizip/src/<module>/`:

```
omnizip/src/codecs/       Codec trait, CodecRegistry, CodecId, CompressionLevel, OmnizipError
omnizip/src/lzma/         LZMA / LZMA2 / XZ / lzip
omnizip/src/zstd/         Zstandard
omnizip/src/filters/      BCJ-x86, delta, shuffle (Filter trait)
omnizip/src/deflate/      DEFLATE (delegates to libdeflate)
omnizip/src/brotli/       Brotli
omnizip/src/snappy/       Snappy
omnizip/src/lz4/          LZ4 + LZ4 HC
omnizip/src/zip/ tar/ sevenzip/ rar/ cpio/ iso/ xar/ rpm/ ole/ par2/
omnizip/src/archive_core/ shared container layer
omnizip/src/cab/ chm/ hlp/ lit/ kwaj.rs oab.rs szdd.rs installshield.rs
                          archive formats — CAB, CHM, HLP, LIT, KWAJ, SZDD, OAB, InstallShield
omnizip/src/format_support/ shared format detection, errors, validation, streaming
omnizip/src/nested/       recursive nested-archive extraction
```

Every module is also a Cargo feature; `default = ["all"]` enables everything,
and `default-features = false, features = ["zstd", "zip"]` builds a trimmed
crate (feature dependencies are declared in `omnizip/Cargo.toml`).
`omnizip-ffi` is the C-ABI cdylib for the Ruby gem; `ozip` the CLI;
`omnizip-bench` and `tests/*` are unpublished harnesses.

`#![forbid(unsafe_code)]` is crate-wide (`[workspace.lints.rust]`); SIMD
acceleration plans use `std::simd` / `wide`, never raw `unsafe`.

### Adding a codec = one new module + one `register()` call

1. New module dir under `omnizip/src/` with a `pub mod` + feature entry in
   `omnizip/Cargo.toml` (dependencies listed in the feature).
2. Implement `Codec` from `crate::codecs` (or `Filter` from `crate::filters`).
3. Caller registers it on a `CodecRegistry`; dispatch code never changes. This
   is the OCP applied to codecs — don't add per-codec branches in dispatch sites.

`CodecId` is a `u16` newtype with assigned constants in
`omnizip/src/codecs/codec.rs`. Allocate new ids there, in task-README order.
`CompressionLevel` is a `u8` newtype; per-codec clamping happens at compress
time, returning `OmnizipError::LevelOutOfRange` for out-of-range values.

## Porting LZMA / ZSTD — the workflow that matters

The original priority — porting `../omnizip`'s Ruby codecs to Rust — is
complete: every codec family is ported and released. The phase discipline
that governed the port (decode parity first — the decoder is the encoder
port's oracle — then encoder core, then optimal parsing and containers) is
how NEW codecs should land:

- **Phase A — decoder + range coder + match finder.** Decode parity with the
  Ruby first. The decoder is the encoder port's oracle, so porting it first
  means every later encoder test can ask "does my output decode correctly?"
- **Phase B — encoder core (level 0–3 equivalent).**
- **Phase C — optimal parser + LZMA2 chunking + XZ container (LZMA) /
  FSE + multi-block (ZSTD).**

All phases shipped: every codec family is ported and released. Historical
phase records live in git history; current architecture notes:
[`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md), format specs:
[`docs/specs/`](docs/specs/).

### Ruby source layout (the authoritative reference)

```
../omnizip/lib/omnizip/algorithms/lzma/      31 files, 7,558 LOC — core LZMA
  ├── constants.rb, bit_model.rb, probability_models.rb, state.rb, lzma_state.rb, xz_state.rb
  ├── range_coder.rb, range_decoder.rb, range_encoder.rb
  ├── xz_range_encoder.rb, xz_range_encoder_exact.rb, xz_buffered_range_encoder.rb
  ├── match_finder.rb, match_finder_config.rb, match_finder_factory.rb, xz_match_finder_adapter.rb
  ├── literal_encoder.rb, literal_decoder.rb, length_coder.rb, distance_coder.rb
  ├── decoder.rb, lzip_decoder.rb, lzma_alone_decoder.rb, xz_utils_decoder.rb   ← decoders
  ├── encoder.rb, xz_encoder.rb, xz_encoder_fast.rb, optimal_encoder.rb          ← encoders (Phase B/C)
  ├── xz_probability_models.rb, xz_price_calculator.rb, match.rb, dictionary.rb
../omnizip/lib/omnizip/algorithms/lzma2/      7 files, 906 LOC — LZMA2 chunking + container adapter
../omnizip/lib/omnizip/algorithms/zstandard/  11 files, 3,150 LOC — ZSTD
  ├── constants.rb, encoder.rb, decoder.rb, sequences.rb
  ├── frame.rb + frame/   (frame, header, block)
  ├── fse.rb + fse/        (FSE entropy coder)
  ├── huffman.rb, huffman_encoder.rb
  ├── literals.rb, literals_encoder.rb
```

The per-task files (`10-…`, `13-…`) contain the precise Ruby → Rust module
See [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) for the current
module structure.

### Differential conformance gate (release blocker)

The harness (location: `tests/differential/`) works as follows:

1. CI clones `omnizip/omnizip` at a pinned Ruby ref (recorded in
   `tests/differential/ruby-ref.txt` so a Ruby change can't silently break Rust).
2. For each fixture under `../omnizip/spec/fixtures/{xz,lzma,zst}/`:
   - Decode through Ruby → capture bytes.
   - Decode through Rust → capture bytes.
   - Assert byte-identical.
3. For encoder PRs: encode through both at the same level, then run both
   outputs through reference `xz -d` / `zstd -d`, assert byte-identical.
4. Any divergence blocks merge.

The Ruby runner is a small subprocess invoked as
`ruby tests/differential/ruby_runner.rb <mode> <fixture>` that prints
hex-encoded output to stdout. Level mapping for encoder parity lives in
`tests/differential/level_map.toml`.

### Porting idioms (Ruby → Rust)

These are the traps noted in the task files:

- **Range coder arithmetic.** Ruby uses bignum `Integer`; Rust must use `u32`/
  `u64` explicitly with deliberate carry handling. Don't rely on auto-promotion.
- **Match finder hash chains.** Ruby rebuilds on every call; Rust should reuse
  allocations via a `reset()` method. Hash table is `Vec<u32>` head pointers,
  chain is `Vec<u32>` of positions.
- **XZ-utils decoder** (`xz_utils_decoder.rb`, 1,311 LOC) is the largest single
  file — port it last, after simpler alone + lzip decoders validate the coder
  pieces.
- Keep methods named after the Ruby method they translate, modulo snake_case
  conventions being identical in both languages.
- Source-file copyright headers from Ruby (Ribose Inc., MIT) carry over. The
  Rust port is dual MIT OR Apache-2.0; see [`LICENSE-NOTICE.md`](LICENSE-NOTICE.md).

## Invariants

1. **Bounded-work changes need worst-case analysis, not fixture
   benchmarks.** Any change that raises or removes a bound on DP/loop
   work (match-length caps, chain budgets, sweep limits) must be
   analyzed on pathological content — all-zeros, long-period periodic,
   small repetitive structured text — because "measured safe on my
   corpus" hung downstream CI twice (#388: cap 1951→65,536;
   #408: uncapped 16.7M default). Large values ship as opt-in env
   knobs, never as defaults. LimniFS is the downstream gate: its
   fixture class belongs in our regression tests before shipping.
2. **`#![forbid(unsafe_code)]` is workspace-wide** and pre-existing in every
   crate. Don't add `unsafe` blocks; if a hot path genuinely needs SIMD, use
   `std::simd` (see `.github/workflows/simd-gate.yml`).
3. **Determinism is a hard requirement.** No thread-scheduling-dependent block
   boundaries, no `HashSet` iteration in encode paths, no time-seeded RNGs.
4. **One in-flight task per crate at a time.** Track work in GitHub
   issues; done means acceptance criteria pass in CI on linux + macOS +
   stable Rust with the differential harness green.
5. **No shims, no stubs.** Placeholder functions (like the current
   `lzma2_compress` returning `LevelUnavailable`) are scaffolding to keep the
   crate compiling between phases; replace them with the real implementation
   when the corresponding phase ships.
6. **Spec-first.** Wire-format changes update `docs/specs/` before code.
7. **Rebase-merge all PRs.** No direct pushes to `main` (also enforced by the
   user's global git rules — never push tags, never push to main, never merge
   to main without explicit approval).
