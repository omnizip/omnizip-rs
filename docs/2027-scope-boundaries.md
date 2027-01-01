# 2027 scope decisions and boundaries

This note records what the Omnizip 2027 program implemented and which
proposals are explicitly bounded or deferred, with rationale. It is updated
with the master tracker `omnizip-rs#1002`.

## Deep audit (2027)

The memory and capability audit is in
[`2027-memory-capability-audit.md`](2027-memory-capability-audit.md).

## Implemented in the 2027 sweep

- Archive-level benchmark comparison against `bsdtar` and `7zz`, memory
  scaling, and a cross-platform benchmark workflow (`omnizip-rs#977`).
- Feature-powerset CI and documentation fixes (`omnizip-rs#978`); the
  feature-powerset job caught and fixed the standalone `simd-huffman` build.
- Legacy ZIP Zstandard method 20 read compatibility alongside method 93
  (`omnizip-rs#980`, PR #1000).
- Security policy files and private vulnerability reporting across all four
  repositories; SBOM generation and release-provenance steps (`omnizip-rs#982`).
- `ozip` prebuilt binary workflow, manual page and shell completions
  (`omnizip-rs#983`).
- Cross-runtime determinism tests in the Python and TypeScript bindings and
  the Ruby pure-Ruby JRuby smoke (`omnizip-py#28`, `omnizip-ts#28`,
  `omnizip#275`).
- Website ICP/audience IA, comparison, use-case, security, compatibility,
  CLI, changelog, FAQ pages and quality gates (`omnizip.github.io#67`, `#68`,
  `#70`, `#72`, `#74`).

## Decisions and explicit boundaries

### Streaming coverage boundaries (`#1090`)

Implemented:

- ZIP `ZipStreamReader::open_entry` / `ZipEntryStream`: unencrypted
  STORE (0), DEFLATE (8), bzip2 (12), Zstandard (93 and legacy 20) and
  Apple IPA LZFSE (99, no WinZip AES extra) stream through bounded
  incremental decoders with the existing policy / budget / CRC /
  consumed-size accounting. bzip2 uses a new pull-based block reader
  (`bzip2::Bz2Reader`, 16 KiB input buffer, one block at a time);
  Zstandard uses the block-streaming decoder; LZFSE uses its block
  streaming decoder.
- Compressed TAR wrappers in `extraction::extract_to_dir*`: `.tar.gz`/
  `.tgz`, `.tar.zst`/`.tzst` and `.tar.bz2`/`.tbz2`/`.tbz` stream
  through the matching streaming decoder + `TarStreamReader`; single
  file `.gz`/`.zst`/`.bz2`/`.xz` extract to one output file.
- Solid 7z/RAR: `SecurityPolicy::max_solid_folder_size` (default
  512 MiB; per-reader builder `with_max_solid_folder_size`) caps 7z
  solid folder decode size and the RAR solid dictionary window, checked
  before decoding. `SevenZipReader`, `Rar4Reader` and `Rar5Reader`
  `extract_to` decode solid folders/streams sequentially in archive
  order and write each entry without cache clones.

Explicit boundaries (not claimed as streaming):

- **TAR.XZ / `.txz` and ZIP method 95 (XZ)**: the crate has no
  incremental XZ decoder. TAR.XZ is a bounded buffered fallback:
  `xz_decompress_with_limit` under the remaining policy budget
  (`max_entry_size` / remaining `max_total_size` / ratio allowance)
  then `TarStreamReader` from memory. ZIP method 95, LZMA (14),
  Deflate64 (9), PPMd (98), ZEE and encrypted entries stay on
  `ZipEntryStream`'s bounded buffered fallback (`read_entry` under the
  same policy caps). Memory is proportional to the decoded object but
  capped by the policy (2 GiB default per entry), not a fixed constant.
- **Brotli streaming**: no incremental Brotli encoder or decoder is
  added; Brotli remains one-shot (`brotli::compress`/`decompress`).
- **Zstd seekable `Read + Seek` adapter**: not added; the seekable
  reader remains slice-based (`SeekableReader<'_>` over `&[u8]`).
- **Solid 7z/RAR streaming decoder**: solid folders/streams are decoded
  as units (bounded by `max_solid_folder_size`); RAR random access to a
  later solid entry replays the prefix (CPU, not memory). 7z solid
  random access keeps the bounded folder cache.

### Unsafe-free core vs SIMD speed ceiling (`#996`)

Decision: keep `#![forbid(unsafe_code)]` workspace-wide. Architecture-specific
intrinsics are not added; optional portable `wide`/`std::simd`-style
accelerators may be used behind their existing feature flags. This follows the
repository invariant and trades peak SIMD speed against memory safety and
auditability. The benchmark page will report the gap honestly; revisit only
with an explicit owner decision and a separate safety review.

### Async I/O adapters (`#984`, implemented under `#1034`)

The core remains runtime-agnostic and exposes `std::io` streaming readers and
writers (`TarStreamReader`, `ZipStreamReader`, `GzipStreamingEncoder`,
`GzipWriter`, raw DEFLATE streaming and the Zstd block decoder). The owner
dependency decision landed in `#1034`: an opt-in `tokio` Cargo feature (not in
`all` or the default feature set; adds optional `tokio` with
`default-features = false`, features `rt` and `sync`) provides
`omnizip::async_io` — Tokio `AsyncRead`/`AsyncWrite` adapters for gzip, raw
DEFLATE, Zstandard and the TAR/ZIP streaming readers, async streaming encoder
writers byte-identical to the synchronous encoders, and blocking-pool
`BlockingReader` / `BlockingWriter` / `spawn_blocking_io` helpers. Boundaries:
the inline adapters run synchronous CPU-bound work on the polling task (not
non-blocking file I/O), TAR/ZIP streaming readers still require synchronous
`Read`/`Read + Seek` sources (no async-native parser, no `AsyncSeek`), and
`TarWriter`/`ZipWriter` are in-memory builders with no async writer adapter.
The TypeScript package keeps its buffering Web Streams wrappers
(`npm/index.js`), while Python and Ruby stay synchronous (callers offload with
`asyncio.to_thread` / `run_in_executor` or Ruby threads); no runtime
dependency is added to those bindings.

### In-process C library benchmarks (`#989`)

Omnizip does not link C compression libraries; that is a product requirement
rather than an implementation shortcut. The benchmark harness compares against
the reference command-line tools (`xz`, `zstd`, `brotli`, `gzip`, `bzip2`,
`lz4`, `libdeflate-gzip`, `7zz`, `flac`) on Calgary and can download Silesia
and enwik8. The archive comparison and memory-scaling modes report wall time,
throughput and peak RSS. Process startup overhead is called out explicitly in
the published data; a library-to-library C benchmark would require linking C
libraries into a separate harness and is out of scope for the zero-C-dependency
build.

### General format tranche (`#990`, `#1031`)

ZIP Zstandard legacy method 20 read compatibility is implemented.
Issue #1031 added the general-format tranche:

- `ar`/`.deb`: GNU/BSD `ar` reader (GNU `//` and BSD `#1/` long names,
  symbol tables skipped), deterministic `ar` writer (no linker symbol
  table), and `.deb` layout parsing (`debian-binary` 2.0 plus
  `control.tar.*`/`data.tar.*` names and compression suffixes); inner
  tarballs are unpacked through the existing gzip/xz/zstd/bzip2 and tar
  modules.
- `lha`: header levels 0–3 with extended headers and per-entry CRC-16;
  read methods `-lh0-`/`-lz4-` (stored), `-lhd-` (directory) and
  `-lh5-`/`-lh6-`/`-lh7-` (static Huffman + LZSS); writer emits
  deterministic level-2 stored `-lh0-` entries (no `-lh5-`–`-lh7-`
  encoder).
- `warc`: WARC 1.x record reader (bounded headers/blocks, folded
  headers, required-field validation) and deterministic record writer.
- `mtree`: BSD mtree parser (`/set`, `/unset`, relative/full paths,
  escapes, continuations), filesystem verification (type, mode, size,
  link, uid/gid, mtime seconds, md5/sha1/sha256/sha384/sha512/cksum) and
  canonical writer.

Issue #1030 added the ZIP/TAR compatibility tranche:

- `zip` method 98 (PPMd version I, rev 1): read and write using a
  wire-compatible Ppmd8 coder (2-byte packed parameter word, carryless
  range decoder, end marker), verified against `7zz 26.00` fixtures in
  both directions.
- `zip` method 99: WinZip AES (0x9901 extra) remains supported; method
  99 without 0x9901 is the Apple IPA LZFSE convention (APPNOTE E.7) and
  is decoded with the LZFSE codec added in the #1033 follow-up (read and
  write via `ZipMethod::Lzfse`). Method 99 with 0x9901 is always AES.
- `zip` method 91: the 0x9101 ZEE extra field (8-byte body: `"ZE"`,
  SuiteID, inner method, flags) is parsed and validated; method 91
  returns `UnsupportedFeature` for the external Visware ZEE encrypted
  container (APPNOTE 6.3.11 records the layout but no public decryption
  algorithm). Malformed 0x9101 fields are `InvalidArchive`.
- Sparse TAR: old GNU `typeflag 'S'` (with extension headers), pax
  `GNU.sparse.*` 0.0/0.1 and pax 1.0 maps are detected and validated;
  malformed maps are `InvalidArchive`, valid sparse members return
  `UnsupportedFeature` on read/extraction (no sparse reconstruction),
  and the TAR writer rejects sparse entries instead of writing the
  condensed body as an ordinary file.

Still deferred: full GNU sparse reconstruction, ZEE decryption, and LHA
compression output beyond stored `-lh0-` (plus `-lh1-`–`-lh4-`/`-lzs-`
decoding).

### UDF, SquashFS, WIM and RAR 7 fixtures (`#991`, `#1032`)

Read-only UDF/SquashFS/WIM support and RAR 7 long-range fixtures are deferred
for the same effort/attack-surface reasons. `docs/FORMAT-READERS-SCOPING.md`
records the permanent scoping decision and the prerequisites (fixture corpus,
bounded metadata/block handling, fuzz targets, CLI/API integration, and LZO /
LZX / XPRESS / LZMS codecs) for revisiting them. The existing RAR5 corpus and
Windows/7-Zip fixtures remain the priority; new format work is additive and
must not destabilize current readers.

### 7z writer parity and RAR write coverage (`#992`, `#1035`)

`SevenZipWriter` supports Copy, Deflate, BZip2, LZMA2 and PPMd with solid
metadata and now an optional `SevenZipFilter` pipeline (`Delta`, BCJ-x86,
BCJ-ARM, BCJ-ARMThumb, BCJ-ARM64, BCJ-PPC, BCJ-IA64 and BCJ-SPARC), applied
before compression and decoded after decompression in the same folder coder
chain as 7zAES. The writer emits standard archives readable by the in-house
reader and by 7-Zip/7zz; fixtures include BCJ/Delta round trips and optional
7zz validation.

Remaining boundary: `Deflate64`, `LZMA` (alone), `BCJ2` multi-stream folders
and arbitrary 7-Zip 26.x method chains are reader-only or unsupported. RAR
writing remains store-only (`Rar4Writer`); RAR compression methods are
proprietary and covered by RAR licensing, so the project does not implement
RAR compression encoding. RAR5 writing remains out of scope until a compatible
non-proprietary specification and fixture corpus are available. The CLI and
README do not claim full 7-Zip or RAR writer parity.

### Codec additions (`#993`, `#999`)

bzip3, Zstandard seekable format, RFC 9842 dictionary framing, patch-from and
a text-ratio frontier with context-mixing/PPM models are evaluated but not
adopted in 0.21. The existing codec set already includes PPMd7/8, ZPAQ, GLZA,
FLAC and Zstd; learned codecs and new large parsers need benchmarks showing a
deployment-relevant advantage and a maintenance owner. The ratio-frontier
research is tracked as a follow-up rather than merged without evidence.

### Codec tranche `#1033` (Zstandard items, bzip3 and LZFSE implemented)


The Zstandard items from `#993` were adopted and implemented in pure safe
Rust (no external tool at runtime, deterministic output); the full design,
boundaries and evaluation evidence live in
[`codec-tranche-1033.md`](codec-tranche-1033.md).

- **Zstandard seekable format** (`omnizip::zstd::seekable`, part of the
  `zstd` feature): reader and writer for seekable format 0.1.0 — independent
  frames, trailing seek-table skippable frame (magic `0x184D2A5E`, footer
  magic `0x8F92EAB1`), optional per-entry XXH64 checksum flag, random-access
  `decompress_range`, frozen reference fixture plus `zstd` CLI / contrib
  seekable-tool interop tests. Boundary: slice-based in-memory reader/writer
  (no `std::io::Seek` streaming adapter); writer output is deterministic
  per `(input, options)`.
- **Zstandard patch-from / prefix API** (`zstd::compress_patch_from`,
  `zstd::decompress_patch_from`, part of `zstd`): RFC 8878 §5 raw-content
  dictionary frames (`Dictionary_ID_flag = 0`, target-sized FCS, prefix
  back-references), compatible with `zstd --patch-from` and `zstd -d -D`.
  Boundary: reuses the existing prefix match-finder path; the legacy
  lazy/lazy2 prefix finders cap candidate distance at 128 KiB from the
  current position, the Fast strategy searches `1 << window_log`, and
  the optimal-parser tier (`Best`) defers to Lazy2 for prefix frames
  (same policy as warm frames). Decoding always resolves the full
  prefix.
- **RFC 9842 `dcz` framing** (`omnizip::zstd::dcz`, feature `zstd-dcz`,
  included in `all`): 40-byte fixed header (skippable magic `0x184D2A5E` +
  32-byte length + SHA-256 of the dictionary) followed by raw-dictionary
  Zstandard frames; decoder verifies the hash, rejects `Dictionary_ID`
  frames, and enforces the RFC 128 MiB window ceiling; writer rejects inputs
  above the ceiling. `zstd-dcz` pulls the existing `crypto` SHA-256 module,
  so `zstd`-only builds keep their minimal dependency set. Boundary: wire
  framing only — HTTP negotiation headers (`Accept-Encoding`,
  `Available-Dictionary`, `Dictionary-ID`) and `dcb` are out of scope.
- **bzip3** (`omnizip::bzip3`, feature `bzip3`, `CodecId::BZIP3`):
  implemented subsequently in pure safe Rust — RLE, LZP, SA-IS-based BWT
  and the context-mixing arithmetic coder, both the CLI-compatible file
  container and the API frame container, one-shot/streaming APIs, and a
  bounded decoder. Interop is verified against frozen reference 1.5.5
  fixtures and (when available) the reference CLI, including byte-identical
  encoder output. Spec: [`specs/19-bzip3.md`](specs/19-bzip3.md).
- **LZFSE**: implemented in the #1033 follow-up (`omnizip::lzfse`, feature
  `lzfse`, `CodecId::LZFSE = 0x0017`, pure safe Rust, no external tool):
  `bvx-`/`bvx1`/`bvx2`/`bvxn`/`bvx$` decoder, reference-parity encoder
  (`bvx2` FSE + `bvxn` LZVN + `bvx-` fallback), streaming encoder/decoder,
  ZIP method 99 IPA read/write, frozen reference fixtures and the
  optional reference-CLI interop test. Spec:
  [`docs/specs/20-lzfse.md`](specs/20-lzfse.md); details and evidence in
  [`codec-tranche-1033.md`](codec-tranche-1033.md).

### Community and developer experience (`#995`)

Rust edition 2021 and MSRV 1.85 remain the declared policy (see `Cargo.toml`
and CI). `CONTRIBUTING.md` and `CODE_OF_CONDUCT.md` document contribution
expectations. External validation (lzbench/independent roundups) is tracked
as outreach work, not code delivery.

### Archive compatibility follow-up (`#980`)

Implemented: legacy ZIP Zstandard method 20 read compatibility alongside
method 93; encrypted ZIPX round-trip coverage for BZip2, LZMA and Zstd; 7z
Delta/BCJ-X86/ARM/ARMThumb/ARM64/PPC/IA64/SPARC filter decode coverage and
method names. Deferred boundary: the RISC-V BCJ filter is not implemented
(no RISC-V filter exists in the filter layer); archives using it report an
unsupported-method error rather than decoding incorrectly. BCJ2 remains
unsupported as documented in the 7z reader.

