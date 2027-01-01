# 2027 memory and capability audit

This audit answers one question: where does Omnizip stand against the
competition on **memory behavior** and **format/codec capability**, and what
must change for Omnizip to lead those dimensions rather than merely compete?

## Method and evidence

- Source review of `omnizip/src` at the 0.21.168 engine state (the same engine
  behind Ruby 0.4.68, Python 0.21.168 and TypeScript 0.21.168), including the
  archive traits, extraction walker, ZIP/TAR stream readers, codec capabilities
  and all four binding surfaces.
- Published proof data on `/benchmarks` and `/data` (0.21.163 five-platform
  archive and memory runs), plus the fresh Linux-X64 archive/memory artifact
  from workflow run `53124408930` on main at 0.21.168 with the streaming
  archive-extract benchmark worker from PR #1076.
- Reference comparisons: libarchive/bsdtar 3.8.x, 7-Zip/7zz 26.00 and the
  standard-library codecs in CPython/Node.js. Claims about competitors are
  limited to observable tool behavior and public format/codec support.

## Executive verdict

Omnizip already has a defensible **capability** lead that no single competitor
matches: one pure-safe-Rust (`#![forbid(unsafe_code)]`) implementation, one
deterministic codec and container layer behind Rust, Ruby, Python and
TypeScript, a deep codec catalog (LZMA/LZMA2, Zstd including seekable,
patch-from and RFC 9842 `dcz`, Brotli including large-window, bzip2, bzip3,
LZFSE, LZ4/LZ4HC, Snappy, PPMd7/8, ZPAQ, GLZA, FSST, Rice++, FLAC, BLOSC2,
Deflate/Deflate64/libdeflate) and a broad container layer (ZIP/ZIP64 incl.
methods 95/98/99 IPA and WinZip AES, TAR incl. sparse validation, 7z,
RAR4/RAR5 read, CPIO, ISO, XAR, RPM, OLE/MSI, PAR2, CAB/CHM/HLP/LIT/KWAJ/SZDD/OAB,
InstallShield, ar/deb, LHA/LZH read, WARC, mtree).

On **memory**, Omnizip does not yet lead. The streaming primitives exist
(`TarStreamReader`, `ZipStreamReader`/`ZipEntryStream`, gzip/raw-DEFLATE/Zstd
streaming codecs, `ChunkedFileWriter`, `MemoryManager`), and bounded read
policy is strong for ZIP, but the public high-level APIs mostly still
materialize whole archives, whole entry bodies or whole directory trees in
memory. The gap is architectural and fixable; it is not a limit of the codec
engine.

## Memory audit by layer

### 1. Codecs

| Capability | Current state | Audit result |
|---|---|---|
| Streaming encoders/decoders | Zstd, LZMA, LZ4, bzip2, bzip3 and LZFSE have streaming implementations; gzip/raw DEFLATE have streaming encoders/decoders; Brotli has no streaming path | Strong but uneven; Brotli is one-shot only |
| Capability metadata | `Codec::capabilities()` is overridden by only Brotli, LZ4, Zstd, LZMA and bzip3; most codecs inherit conservative defaults (`min_level=1`, `max_level=9`, `streaming=false`, throughput 10 MB/s) | **Stale/incorrect metadata gap** for deflate64, deflate/libdeflate, bzip2, LZFSE, Snappy, PPMd7/8, ZPAQ, GLZA, FSST, Rice++, FLAC, BLOSC2 |
| Memory planning | `MemoryBudget` estimates are implemented by only Brotli, LZ4, Zstd and LZMA | Callers cannot plan peak memory for most codecs |
| One-shot vs streaming memory | Fresh Linux-X64 gzip memory run: 64 MiB one-shot peak RSS 332,956 KB vs streaming 5,876 KB (56.7× lower); 16 MiB: 86,392 KB vs 6,076 KB; 1 MiB: 9,192 KB vs 6,260 KB | Streaming paths deliver the needed flat-memory profile; one-shot APIs should be labelled as whole-buffer operations |
| Encoder output | Deterministic; bzip3 and LZFSE are reference-byte-identical on fixtures, Zstd/LZMA/libdeflate/Brotli/LZ4 meet ratio targets | Capability strength; preserve these contracts |

### 2. Archive readers and writers

| Layer | Memory behavior | Gap |
|---|---|---|
| `TarStreamReader<R>` | Streams one TAR entry at a time from any `Read` | Good; not yet the default public extraction path |
| `ZipStreamReader<R>` / `ZipEntryStream` | Streams STORE/DEFLATE unencrypted entries with bounded buffers and policy caps; other methods and encrypted entries call `read_entry` and buffer the whole entry | Medium/high: PPMd/XZ/Zstd/BZip2/LZMA/AES entries are whole-entry in memory |
| `ArchiveReader::extract_to` | `entries()` pre-pass, then `read_entry(index) -> Vec<u8>` per file; decompression budget is checked after the `Vec` is allocated (`write_entry_secured`); only ZIP has decoder-level bounded policy | **P0**: declared-size and decoder-level caps are not uniformly enforced before allocation; per-entry peak is up to `max_entry_size` (2 GiB default) |
| `extraction::extract_once` / `extract_*` walker | Returns `Vec<ExtractedFile>` with every extracted file's `content: Vec<u8>` in memory; recursive extraction holds the whole tree | **P0** for large trees/multi-file archives; budget bounds total at 4 GiB by default but that is still a multi-GiB RAM ceiling |
| `format_support::streaming::StreamParser` | Named streaming API but parses CAB/CHM into `Vec<StreamFile>` and `extract_streaming` allocates a `Vec` equal to each file before `fs::write` | Misleading memory contract; should be fixed or marked legacy |
| `TarWriter`, `ZipWriter`, `SevenZipWriter`, `XarWriter`, `RpmWriter`, `CpioWriter`, `ArWriter`, `WarcWriter`, … | Build the archive in a `Vec<u8>` in memory (`finish_bytes`); no public streaming `Write` writer for TAR/ZIP/containers | **P0**: archive creation RSS scales with archive size; the fresh Linux-X64 benchmark shows create RSS 12.9 MB (TAR), 29.5 MB (TAR.GZ), 20.2 MB (ZIP), 25.7 MB (7z) for a 4.06 MiB input versus bsdtar 4.6–4.8 MB |
| `gzip::GzipWriter<W: Write>` | True streaming file writer exists | Good; the model for TAR/ZIP writers |
| `MemoryManager` / `ChunkedFileWriter` / `ChunkedReader` | Exist in `codecs/chunked.rs` with 256 MiB budget and disk-spill strategy | Not integrated into any archive or extraction path |

### 3. Measured archive behavior (Linux-X64, workflow 53124408930)

The streaming extract worker (PR #1076) is a benchmark-only private path; it
shows what public streaming extraction will buy. Same 4.06 MiB synthetic tree:

| Format | Operation | omnizip | bsdtar / 7zz | omnizip RSS | competitor RSS |
|---|---|---:|---:|---:|---:|
| TAR | create | 562.3 MiB/s | 616.2 MiB/s | 12,892 KB | 4,624 KB |
| TAR | extract | 710.2 MiB/s | 880.3 MiB/s | 4,528 KB | 4,360 KB |
| TAR.GZ | create | 101.2 MiB/s | 146.4 MiB/s | 29,520 KB | 4,836 KB |
| TAR.GZ | extract | 157.0 MiB/s | 534.6 MiB/s | 7,776 KB | 4,552 KB |
| ZIP | create | 108.0 MiB/s | 145.5 MiB/s | 20,248 KB | 4,720 KB |
| ZIP | extract | 170.7 MiB/s | 503.0 MiB/s | 6,716 KB | 4,528 KB |
| 7z | create | 101.5 MiB/s | 15.1 MiB/s | 25,664 KB | 7,624 KB |
| 7z | extract | 465.6 MiB/s | 371.9 MiB/s | 11,136 KB | 6,620 KB |

Extraction RSS dropped from the 0.21.163 in-memory-worker values (TAR 15,480
→ 4,528 KB; TAR.GZ 13,052 → 7,776 KB; ZIP 7,676 → 6,716 KB) and 7z extraction
throughput now exceeds 7zz (465.6 vs 371.9 MiB/s), while creation RSS remains
2.7–6.1× higher than bsdtar/7zz because public writers still build whole
buffers. Extraction speed for TAR.GZ and ZIP remains below bsdtar and is a
section-level optimization target.

### 4. Bindings and WebAssembly

| Runtime | File/stream memory behavior | Gap |
|---|---|---|
| Python (`omnizip-py`) | `compress_file`, `decompress_file` and `compress_directory` use `std::fs::read` for the whole input/file set, then compress in memory and write; one-shot bytes API only | **P0 capability/memory**: no streaming file-to-file codec or archive writer/extractor |
| TypeScript (`omnizip-ts`) | `compressTransform` / `decompressTransform` collect every chunk into an array, concatenate, then call one-shot WASM; `createArchiveStream` resolves every File/ReadableStream into full bytes before `create_archive`; `extractStream` collects the whole archive first | **P0**: Web Streams give backpressure semantics but zero memory reduction; browser/WASM OOM risk for large archives |
| Ruby (`omnizip`) | `Omnizip::Pipe::StreamCompressor` chunks I/O for ZIP but `7z` pipe is `NotImplementedError`; Rust-backed APIs cross the ffi boundary as whole byte strings; pure-Ruby fallback is slower and can duplicate buffers | Streaming exists for ZIP/gzip paths but is not uniform across formats or the engine tier |
| WASM core | All `compress`, `decompress`, archive create/extract exports are one-shot `&[u8]` → `Vec<u8>`; wasm32 linear memory is finite (~4 GiB address space, practical browser limits lower) | True streaming needs chunked WASM state objects or a documented bounded-input contract per API |

## Capability audit

### Capability strengths to amplify

- **Pure safe Rust, no C toolchain at runtime**: a differentiator versus
  libarchive/7-Zip C ecosystems and many Rust crates that link C or use unsafe.
- **Determinism as a product contract**: frozen vectors, deterministic writers
  (ZIP package mode, TAR/ZIP, 7z, bzip3/LZFSE byte parity on fixtures) and a
  cross-runtime vector matrix.
- **One engine, four runtimes**: same engine and vocabulary in Rust, Ruby,
  Python and TypeScript, with precompiled platform packages.
- **Bounded ZIP contract** (`from_bytes_with_policy`, `open_with_policy`,
  `new_with_policy`, `set_policy`) and extraction `SecurityPolicy` defaults:
  100,000 entries, 2 GiB/entry, 4 GiB total, 1000:1 ratio with 1 MiB grace,
  traversal/duplicate/case/symlink rules.
- **Legacy and document formats as first-class modules**: CAB/CHM/HLP/LIT/
  KWAJ/SZDD/OAB/InstallShield, OLE/MSI, ar/deb, LHA/LZH, WARC, mtree, PAR2,
  RPM, ISO, XAR, bzip3, LZFSE, Zstd seekable/dcz/patch-from.
- **Broad codec catalog with reference interop fixtures** and reproducible
  benchmarks on Calgary, Silesia and enwik8.

### Capability gaps and boundaries (ranked)

| Priority | Gap | Why it matters | Required direction |
|---|---|---|---|
| P0 | Public streaming extraction/write APIs are missing or buffer whole archives | Memory leadership requires O(1) archive memory for file paths, not just benchmark-worker shortcuts | Promote bounded streaming extract-to-dir and streaming TAR/ZIP writers to public APIs; update benchmarks to use them; make policy enforce pre-read limits |
| P0 | Python/TypeScript/Ruby bindings expose whole-buffer file/directory APIs | Users of the non-Rust runtimes cannot get the memory profile the engine is capable of | Add chunked file APIs (Python file objects, TS true streaming/WASM state, Ruby pipe parity), or publish hard documented limits |
| P0 | Decoder-level memory bounds are only wired into ZIP policy | A hostile TAR/7z/RAR/ISO/XAR/RPM/legacy/container header can request large allocations before `extract_to` checks data length | Pass limits into every reader/decoder used by extraction; reject declared sizes before allocation; add allocation-counting fuzz tests |
| P1 | Capability metadata (`Capabilities`, `MemoryBudget`) is incomplete for most codecs | Callers cannot discover streaming availability, level ranges or memory cost programmatically | Populate accurate metadata for every codec and assert coverage in tests; expose streaming class and peak-memory estimate |
| P1 | ZIP stream path buffers non-STORE/DEFLATE and encrypted entries; TAR compressed wrappers lack one-call streaming readers; 7z/RAR solid folders materialize whole folders | Real archives use BZip2/LZMA/XZ/Zstd/AES and solid blocks | Add streaming decoders for remaining ZIP methods/encryption, compressed-TAR wrappers (xz/zst/bz2), and bounded solid-folder streaming or explicit caps |
| P1 | `format_support::streaming::StreamParser` is not streaming; `MemoryManager`/`ChunkedFileWriter` unused | Misleading API is worse than no API; disk-spill infrastructure is stranded | Reimplement or rename `StreamParser`; integrate `ChunkedFileWriter`/disk-spill into file APIs and expose memory budgets |
| P1 | Brotli streaming absent; Zstd seekable lacks `Seek` streaming adapter; Zstd full dictionary entropy tables not parsed | Capability parity with reference tools and large-input memory | Implement streaming Brotli, seekable `Read+Seek` adapter, full dictionary entropy tables or document the boundary |
| P2 | Format/codec boundaries: UDF/SquashFS/WIM readers scoped out; ZEE decryption; full GNU sparse reconstruction; LHA compression; 7z writer lacks LZMA1/Deflate64/BCJ2; RAR write compression proprietary; ZIP audio/image methods; lzop/grzip/lrzip filters; WARC digest verification | Broad format coverage is part of capability leadership, but some items are licensing/proprietary or huge | Keep explicit scoping decisions; prioritize additive general formats and codecs with fixture corpora; never claim blocked formats |
| P2 | Benchmark proof gaps: macOS jobs queue; Windows RSS null; no automated memory regression gate; website data still 0.21.163 pre-streaming | Claims must be complete and reproducible | Add cross-platform RSS, allocator-counting tests and regression thresholds; publish fresh 0.21.168 data |
| P2 | Cross-runtime archive determinism is only partially exercised (codec vectors cover 16 rows; Ruby LZ4 skipped; package determinism has Rust tests) | Determinism must cover archive bytes and all four runtimes | Add archive/package vectors across Rust, Python, Ruby and TypeScript; expose Ruby LZ4 and remaining codec gaps |

## 2027 targets: what "blow the competition out of water" means

1. **Memory class per operation, documented and enforced.** Every public API
   states its peak-memory class: streaming O(1) in input/archive size, bounded
   by configured limits, or whole-buffer. File-path APIs for TAR, TAR.GZ, ZIP,
   7z extraction and creation should have steady-state RSS comparable to
   bsdtar/7zz on large inputs (target: within 1.5× of bsdtar on the archive
   benchmark, and absolutely flat across input sizes in memory-scaling runs).
2. **Bounded reads everywhere.** No reader allocates based on an untrusted
   header before policy checks; every codec accepts an explicit output limit;
   extraction from every format participates in one shared `SecurityPolicy`
   and `ExtractionBudget`.
3. **True streaming across all four runtimes.** Rust file APIs, Python file
   objects/directory walks, Ruby pipe/stream paths and TypeScript Web Streams
   should move chunks incrementally (or publish a hard input-size contract if
   the WASM boundary cannot stream).
4. **Discoverable capabilities.** `Codec::capabilities()`, `MemoryBudget`,
   format/reader/writer feature matrix and package-streaming support are
   accurate and tested for every registered codec and container.
5. **Evidence-driven capability roadmap.** Publish fresh cross-platform
   memory + throughput + determinism + interop evidence for every release;
   close format/codec boundaries only with fixtures, fuzzing and bounded
   memory design.

## Immediate action list

- [done] Public streaming extraction-to-directory API for TAR, TAR.GZ,
  single-file gzip and ZIP (STORE/DEFLATE) in `omnizip::extraction`
  (`extract_to_dir`, `extract_to_dir_with_policy`,
  `extract_to_dir_with_options`) with shared `SecurityPolicy`, budgets,
  symlink checks and cancellation (PR #1095). Boundary: non-STORE/DEFLATE or
  encrypted ZIP entries use the bounded buffered fallback; extraction is
  single-level.
- Tracking issues: #1088 (pre-allocation bounds), #1089 (capability metadata),
  #1090 (streaming coverage), #1091 (StreamParser/chunked APIs), #1092
  (memory proof/CI), omnizip-py#43, omnizip-ts#46, omnizip#299 (bindings).
- [done] Public streaming TAR and ZIP writers: `TarStreamWriter<W: Write>`
  and `ZipStreamWriter<W: Write + Seek>` emit each entry as added, support
  deterministic metadata and ZIP package mode, and are byte-identical to the
  in-memory writers for equivalent options (PR #1096). Boundary: ZIP streaming
  supports STORE/DEFLATE without encryption; other containers still build in
  memory.
- [done] Streaming coverage extension (#1090). ZIP
  `ZipStreamReader::open_entry` / `ZipEntryStream` stream unencrypted
  bzip2 (method 12), Zstandard (methods 20/93) and Apple IPA LZFSE
  (method 99, no AES extra) entries through bounded block decoders in
  addition to STORE/DEFLATE, with the same policy / budget / CRC /
  consumed-size accounting; encrypted entries and LZMA/XZ/Deflate64/
  PPMd/ZEE stay on the policy-bounded buffered fallback.
  `extraction::extract_to_dir*` supports `.tar.zst`/`.tzst` (multi-frame
  zstd), `.tar.bz2`/`.tbz2`/`.tbz` (block bzip2 via `Bz2Reader`),
  `.tar.xz`/`.txz` (policy-bounded buffered fallback), and single-file
  `.zst`/`.bz2`/`.xz` streams. Solid 7z/RAR:
  `SecurityPolicy::max_solid_folder_size` (default 512 MiB) caps the
  decoded solid folder / RAR solid dictionary window before decode, and
  `extract_to` decodes solid folders/streams sequentially without the
  cache clone. Remaining boundaries: no incremental XZ decoder (so
  TAR.XZ/ZIP method 95 buffer under the policy budget), no streaming
  Brotli encoder/decoder, no Zstd seekable `Read + Seek` adapter, no
  incremental solid 7z/RAR decoder.
- [next] Add bounded streaming file APIs to Python and true chunked streaming
  to TypeScript (`compressTransform`/`decompressTransform` currently buffer).
- [next] Pre-validate declared sizes/ratios and pass decoder limits in
  `ArchiveReader::extract_to` for all formats; add allocator-counting hostile
  tests.
- [done] Populate `Capabilities`/`MemoryBudget` for every built-in codec:
  each codec overrides `capabilities()` with its real level range,
  streaming availability, static-dictionary/content-type flags and
  ballpark throughput (Zstd/LZMA/LZ4-HC streaming flags and Zstd content
  awareness corrected), and implements `MemoryBudget` with level-aware
  structure estimates for compress and decompress. Coverage test
  `omnizip/tests/codec_capabilities.rs`; per-codec matrix and memory
  models in [`codec-capabilities.md`](codec-capabilities.md) (#1089).
- [done] Fix `format_support::streaming` and integrate the chunked
  memory-spill APIs: `StreamingArchive` is a path-backed bounded-memory
  CAB/CHM reader (metadata + one folder/section at a time, chunked writes;
  `Chm::visit_files` yields borrowed slices), the legacy `StreamParser` is
  documented as in-memory and its `extract_streaming` no longer copies
  each whole file; `codecs::chunked::{compress_file, decompress_file}`
  wrap any `Codec` in the deterministic `OZCK` v1 framed container with
  `ChunkedFileOptions` memory budget and `MemoryManager` disk spill via
  `ChunkedReader`/`ChunkedFileWriter`. Tests in
  `omnizip/tests/streaming_archive.rs` and `omnizip/tests/chunked_file.rs`
  cover bounded peak accounting, spill cleanup and round-trip parity
  (#1091).
- [next] Add macOS/Windows RSS measurement and automated benchmark memory
  regression gates.
- [later] Evaluate UDF/SquashFS/WIM, full sparse reconstruction, ZEE and
  remaining ZIP/7z/RAR boundaries only with fixture corpora and bounded
  designs; keep the existing scoping document honest.


## Reader pre-allocation bounds (issue #1088)

Status 2027-01-01: declared-size, ratio and decoder output bounds are
enforced before allocation across the archive readers used by extraction,
and `ArchiveReader::extract_to` / `extract_parallel` (plus the recursive
`extraction::walker`) now pre-validate every entry's declared size and
the archive-wide ratio before any `read_entry` call.

### Shared contract

- `ArchiveReader::read_entry_bounded(index, policy, budget)` is the
  budgeted read seam used by `extract_to` and the walker; it receives
  the remaining per-entry / total / ratio allowance from
  `ExtractionBudget::remaining_stream_limit`. Readers that can bound
  decode before allocation override it and pass the cap into their
  decoders. `ParallelReader::read_entry_shared_bounded` is the parallel
  equivalent; `extract_parallel` pre-validates entries with the same
  pre-pass.
- `ArchiveReader::set_extraction_policy(policy)` lets `extract_to`
  announce the policy before `entries()` so readers whose metadata or
  payload is decoded while listing (RPM, XAR, 7z headers) bound that
  work too.
- `prepare_extraction` (shared by `extract_to` / `extract_parallel`)
  checks every data entry's declared size against `max_entry_size`
  (`check_decompression_budget`), sums declared sizes against
  `max_total_size`, and checks the declared archive-wide ratio whenever
  every data entry records a compressed size. The walker's
  `extract_entries` performs the same cumulative pre-pass.
- `SecurityPolicy::stream_output_limit(compressed_bytes)` computes the
  stream cap (per-entry, total and ratio allowance) for whole-stream
  decoders whose metadata/payload must expand before entries are known.

### Per-format enforcement

| Format | Pre-allocation / decoder enforcement |
|---|---|
| ZIP | Existing bounded policy (`from_bytes_with_policy` / `set_policy`) plus `read_entry_bounded` with an explicit decoder cap; declared size and compressed payload cap checked before decode; symlink-target listing decode capped at 64 KiB when no policy; `extract_to`/`extract_parallel` pre-pass. |
| 7z | Encoded metadata header capped at 64 MiB (tightened by policy when `from_bytes_with_policy` / walker are used); user folders decode bounded by the remaining total budget AND the sum of declared entry sizes (`decode_folder_uncached` / `decode_folder_with_limit`); coder-level caps: LZMA1 `decode_with_limit`, LZMA2 `decode_lzma2_stream_with_limit`, BZIP2 `decompress_framed_with_limit`, DEFLATE `inflate_with_limit`, PPMd model arena capped at 64 MiB and unpack size checked, AES/BCJ2 packed input capped, copy/filter output checked. |
| RAR4 / RAR5 | Declared entry size, packed payload cap and window size are checked against the remaining read limit before allocation; decoder output cannot exceed the declared size; `read_mini`/window/out pre-reserves capped; solid prefixes bound every entry decoded along the way. |
| XAR | Compressed TOC decode bounded at 64 MiB (or the policy stream limit in `from_bytes_with_policy`); entry gzip/bzip2/lzma/xz decode uses limited codecs; declared size and compressed payload cap checked before heap decode. |
| RPM | Payload decompression (gzip/bzip2/xz/zstd/raw) bounded by `stream_output_limit` via `set_extraction_policy` / `from_bytes_with_policy`; `read_entry_bounded` checks the stored payload entry size. |
| OLE / MSI | `read_mini` no longer pre-reserves the untrusted directory size; stream reads stop at `entry.size`; `read_stream_with_limit` and `read_entry_bounded` reject declared sizes over the budget before reading sectors; MSI delegates to its OLE reader. |
| CAB | `folder_output_length` validated against the remaining budget before decode; `folder_stream_with_limit` / `extract_all_with_limit` / `extract_file_with_limit` cap declared folder length and decoder output; MSZIP already limited; LZX/Quantum initial reserves capped at 64 KiB; walker CAB/MSI paths use the limited APIs. |
| CHM | `decode_section1_limited` checks the declared uncompressed length before LZX decode; `extract_file_with_limit` / `extract_all_with_limit` check per-file lengths and cap the section stream; LZX window validated 15..=21; initial reserves capped. |
| LIT | `section_data_limited` checks the declared section length before LZX decode; `extract_file_with_limit` checks entry size and caps the section stream; LZX window validated; initial reserves capped. |
| HLP | QuickHelp topic output length is a u16 (≤ 64 KiB); `zeck_lz77_decompress` no longer pre-reserves a caller-declared `output_size` (reserve bounded by input expansion and 1 MiB); WinHelp file extraction slices the archive buffer only. |
| TAR / CPIO / ISO / LHA / WARC / ar / mtree | In-memory readers keep spans bounded by the archive buffer (checked arithmetic, no silent truncation); `read_entry_bounded` rejects declared sizes over the budget before cloning/decoding; LHA decode stops at the declared target; mtree has no payload decoder. |
| PAR2 | `verify_file` / `repair_file` reject a block size that dwarfs the available payload (zero-padding bound); `reconstruct` requires recovery blocks at least `block_size`; `repair_file` no longer reserves the declared file length and rejects a length beyond its slice geometry; packet parsing bounds-checks lengths. |
| Single-file codecs | gzip (`decompress_with_limit`, metadata variant), bzip2, xz, zstd, lzma-alone and lzfse have limited decode wrappers; RPM/XAR and `ozip` single-file views use them. |

### Remaining exceptions (documented boundaries)

- Legacy unbounded entry points (`ZipReader::from_bytes`,
  `SevenZipReader::from_bytes`, `Rar4Reader::read_entry`,
  `Rar5Reader::read_entry`, `XarReader::read_entry`,
  `RpmReader::from_bytes`, `Cabinet::folder_stream`,
  `Chm::extract_all`, `Lit::section_data`) remain permissive for API
  compatibility; the policy-aware extraction and `*_with_limit` /
  `*_bounded` APIs are the memory-bounded surface. `ozip` installs the
  default policy on RPM readers and bounds its single-file views.
- Archive-wide ratio checks require recorded compressed sizes; TAR,
  RAR4/5, ISO and OLE entries do not record them, so those formats rely
  on declared per-entry/total caps plus decoder-level output bounds and
  the input-relative stream cap where a stream size is known.
- Solid 7z/RAR folders decode a whole block at once; peak memory equals
  the folder size, bounded by the remaining archive-wide total budget and
  the declared entry sum.
- Block codecs may overshoot an output cap by at most one internal block
  before rejecting (bzip2 ≤ 900 KiB, zstd ≤ 128 KiB, LZMA match ≤ 273
  bytes, DEFLATE 1032× input safety bound).
- `.lzip` and the legacy OAB/InstallShield readers keep structural
  ratio/initial-reserve guards but are not wired to `SecurityPolicy`
  (LZIP single-file decompression remains one-shot unbounded; OAB caps
  its initial reserve at 64 KiB; InstallShield rejects declared LZX
  expansion beyond 1024× the compressed payload + 1 MiB).
- PAR2 is a parity/repair API rather than an archive reader and has no
  `SecurityPolicy` parameter; its bounds are evidence-based (block size
  vs actual payload, recovery block length).
- `format_support::streaming::StreamParser` gained `new_with_limit`
  (CAB/CHM use the limited extractors) and `extract_streaming` no longer
  duplicates each file into a second buffer; `new` keeps the legacy
  unbounded behavior for compatibility.
