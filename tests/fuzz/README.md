# Differential fuzzer scaffold (TODO 253)

This directory contains **differential fuzz targets** that verify
omnizip-rs encoders/decoders against reference implementations.

## What it tests

Three categories of bugs:

1. **Round-trip**: encode → decode must equal original.
2. **Decode-only safety**: malformed input must never panic.
3. **Cross-implementation**: encode via Rust → decode via C reference
   (and vice versa) must produce identical output.

## Setup

`cargo-fuzz` uses libFuzzer under the hood. Install with:

```bash
cargo install cargo-fuzz
```

## Running

Each target lives in `targets/<name>.rs`. Run with:

```bash
# Run brotli round-trip fuzzer for 60 seconds
cargo fuzz run brotli_round_trip -- -max_total_time=60

# Run all targets
cargo fuzz run --all -- -max_total_time=300
```

Crash artifacts go to `tests/fuzz/artifacts/` (gitignored).

## CI integration

A nightly GHA workflow runs each fuzzer for 5 minutes. Crashes
automatically open issues with the failing input attached.

## Why fuzz?

Hand-written tests catch bugs the author thought to test. Fuzzers
find bugs the author didn't think of — especially:

- Edge cases at byte boundaries
- Off-by-one errors in length encoding
- Integer overflow in distance/length arithmetic
- Decoder panics on truncated/malformed input
- Wire-format divergences between encoder and reference decoder

The brotli encoder currently shows DECODE-FAIL on vendored C decoder
output for some inputs (see `brotli_benchmark.rs`). A fuzzer would
have caught this earlier.

## Archive-parser and extraction targets (#987)

The codec targets above are joined by archive-parser no-panic targets,
one per format surface, registered in `Cargo.toml` and in the nightly
`fuzz.yml` matrix:

| Target | Surface exercised |
| --- | --- |
| `zip` | `ZipReader` entries + bounded entry reads |
| `tar` | `TarReader` entries + bounded entry reads |
| `sevenzip` | `parse_start_header` + `SevenZipReader` |
| `rar` | `Rar5Reader` and `Rar4Reader` |
| `cab` | `Cabinet::parse`, folder blocks/stream, salvage, search |
| `chm` | `Chm::from_bytes`, directory lookup, bounded extraction |
| `hlp` | `detect_format`, `QuickHelp`, `WinHelp`, `Hlp` |
| `lit` | `Lit::from_bytes`, directory listing, bounded extraction |
| `ole_msi` | OLE header/reader, MSI table readers |
| `iso` | `IsoReader` |
| `xar` | `parse_header` + `XarReader` |
| `rpm` | `parse_lead`, `parse_header`, `RpmReader` |
| `extraction` | `extract_once` + `extract_recursive` walker (inputs ≤ 4 KiB) |

`targets/support.rs` holds the shared bounded-read helper: entries whose
declared size is missing or over 1 MiB are not materialized, so random
headers cannot OOM the fuzzer. The extraction target caps inputs at
4 KiB; budget-aware extraction (entry count, total size, ratio grace,
collision guards) is covered by the Rust tests added with the extraction
policy work.

### Hostile-corpus regressions and boundaries

- `omnizip/tests/archive_parser_regressions.rs` synthesizes malformed
  headers (ZIP local/EOCD/ZIP64, TAR ustar/base-256/GNU longname, 7z
  start header, RAR4/5, CAB, CHM, HLP, LIT, OLE, ISO, XAR, RPM) and
  sweeps truncations of small valid archives across every parser and the
  extraction walker.
- Real 2026 CVE PoC binaries (libmspack 0.12alpha CHM/CAB/LZX/MS-ZIP,
  zstd 1.6.0 CVE-2026-124851, 7-Zip 26.01–26.03, libarchive 3.8.10+,
  zip2 CVE-2026-115905) are **not vendored** in this repository: they
  are third-party binaries of unclear redistribution status. Their
  shapes are covered by the deterministic mutation/truncation tests and
  the fuzz targets; drop seeds into `tests/fuzz/corpus/<target>/`
  (gitignored) or pass them with `cargo fuzz run`.

### OSS-Fuzz evaluation and fuzz status

OSS-Fuzz onboarding happens in the `google/oss-fuzz` repository, which is
outside the omnizip organizations — per project policy we do not file or
fork there. The nightly `fuzz` workflow (schedule `17 3 * * *`) is the
published fuzz status: it runs every target in the matrix for five
minutes, uploads crash artifacts, and files an issue on a real crash.
`cargo fuzz list` in this directory enumerates all targets.
