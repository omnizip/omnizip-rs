# omnizip-rs — pure-Rust compression engine

The omnizip engine in pure Rust: compression codecs, archive formats
(including CAB, CHM, HLP, LIT, KWAJ, SZDD, OAB and InstallShield), and
recursive archive extraction — all in **one crate**, `omnizip`, with one
module per format. Ported line-by-line from the
[omnizip](https://github.com/omnizip/omnizip) Ruby reference
implementations (the C references — xz, zstd — were consulted for
performance tuning only, never as the porting basis). MIT OR Apache-2.0.

Every encoder is **byte-deterministic**: the same input + level produces
byte-identical output across runs, machines, and Rust versions. The
crate is `#![forbid(unsafe_code)]` (sole exception: the raw-pointer shim
inside `omnizip-ffi`).

## Usage

### From Rust

```toml
[dependencies]
omnizip = "1.0"
```

The default feature set includes every module. Tailor the build with
`default-features = false` and the module features you need:

```toml
[dependencies]
omnizip = { version = "1.0", default-features = false, features = ["zstd", "zip"] }
```

Modules (each is a Cargo feature; cross-module needs are pulled in
automatically):

- **codecs** — `lzma`, `zstd` (Zstandard frames plus the seekable-format
  reader/writer and patch-from/prefix API; `zstd-dcz` — included in `all` —
  adds RFC 9842 `dcz` framing and pulls the `crypto` SHA-256 stack),
  `brotli`, `deflate`, `deflate64`, `libdeflate`, `bzip2`, `bzip3`, `lz4`,
  `snappy`, `ppmd`, `zpaq`, `glza`, `fsst`, `ricepp`, `flac`, `blosc`
- **archive formats** — `zip`, `tar`, `sevenzip`, `rar`, `cpio`, `ar`
  (GNU/BSD `ar` + `.deb` layout), `lha` (LHA/LZH), `warc`, `mtree`,
  `iso`, `xar`, `rpm`, `ole`, `par2`, `cab` (none/MSZIP/LZX/Quantum/LZSS),
  `chm`, `hlp`, `lit`, `kwaj`, `szdd`, `oab`, `installshield`,
  `archive_core`
- **extraction** — `extraction` (recursive archive extraction over
  zip/tar/gzip/xz/cpio/ar/lha/warc/rpm/xar/OLE/CAB/7z)
- **infrastructure** — `codecs` (trait + registry), `filters` (BCJ, delta,
  shuffle), `checksum`, `crypto` (the sha2 base the xz container needs;
  `crypto-sha1`, `crypto-aes` and `crypto-md5` add SHA-1, the AES/HMAC/PBKDF2
  stack and MD5, and the containers that use them pull them in)
- **optional accelerators** — `simd-lpc`, `fft-acf`, `simd-delta`,
  `simd-huffman` (off by default; each implies its module)
- **optional async I/O** — `tokio` (off by default and not part of
  `all`): Tokio `AsyncRead`/`AsyncWrite` adapters for the gzip, raw
  DEFLATE, Zstandard and TAR/ZIP streaming paths. Enabling it adds the
  optional `tokio` dependency (`default-features = false`, features
  `rt` and `sync`). See [Async I/O](#async-io-tokio-feature-opt-in).

Codecs implement the `Codec` trait and register on a `CodecRegistry`;
dispatch never branches per codec:

```rust
use omnizip::codecs::{Codec, CodecRegistry, CompressionLevel};
use omnizip::zstd::ZstdCodec;

let codec = ZstdCodec::default();
let compressed = codec.compress(data, CompressionLevel::new(3))?;
assert_eq!(codec.decompress(&compressed, data.len() as u32)?, data);
```

### Codec capabilities and memory planning

Every built-in codec reports what it supports (`Codec::capabilities()`:
level range, streaming availability, static-dictionary and content-type
flags, ballpark throughput) and estimates its peak working memory
(`MemoryBudget`), so callers can plan bounded-memory operations without
try/except or docs lookup:

```rust
use omnizip::codecs::{Codec, CompressionLevel, MemoryBudget};
use omnizip::zstd::ZstdCodec;

let caps = ZstdCodec.capabilities();
assert!(caps.supports_level(3));
assert!(caps.streaming); // ZstdStreamingDecoder / chunked encoder exist
let compress_peak = ZstdCodec.estimated_compress_memory(64 * 1024 * 1024, CompressionLevel::new(3));
let decompress_peak = ZstdCodec.estimated_decompress_memory(64 * 1024 * 1024);
```

The full per-codec capability matrix and memory-budget models (derived
from each codec's actual tables and buffers) are in
[`docs/codec-capabilities.md`](docs/codec-capabilities.md); the coverage
test `omnizip/tests/codec_capabilities.rs` asserts every built-in codec
reports accurate non-default metadata and memory estimates.

### Chunked file compression with memory budget and disk spill

`omnizip::codecs::chunked::{compress_file, decompress_file}` are
file-to-file helpers around any `Codec` with an explicit memory budget.
Frames are individually codec-compressed chunks in a deterministic `OZCK`
v1 container; frame buffers are accounted through `MemoryManager` and
input/output move through `ChunkedReader` / `ChunkedFileWriter`. A logical
chunk that does not fit the budget is staged on disk and emitted as
smaller frames (`SpillStrategy::Disk`), or rejected before creating the
output (`SpillStrategy::Error`):

```rust
use omnizip::codecs::chunked::{compress_file, decompress_file, ChunkedFileOptions};
use omnizip::codecs::CompressionLevel;
use omnizip::zstd::ZstdCodec;
use std::path::Path;

let options = ChunkedFileOptions::new(CompressionLevel::new(3))
    .with_chunk_size(4 * 1024 * 1024)
    .with_memory_budget(256 * 1024)
    .with_temp_dir("/tmp");
let stats = compress_file(&ZstdCodec, Path::new("in.bin"), Path::new("out.ozck"), &options)?;
assert!(stats.peak_memory_bytes <= 256 * 1024);
decompress_file(&ZstdCodec, Path::new("out.ozck"), Path::new("restored.bin"), &options)?;
```

Each chunk's payload is byte-identical to the codec's one-shot output for
that chunk, output is deterministic for fixed options, and decompression
requires a budget that can hold one frame (a file written with a larger
budget is rejected with a memory error rather than exceeding the
caller's). Tests in `omnizip/tests/chunked_file.rs` cover round-trip
parity, spill cleanup and bounded peak accounting.

### ZIP packages: deterministic IDML / EPUB writing and bounded reading

`omnizip::zip::ZipWriter::package()` is a first-class deterministic
package writer for OCF containers (EPUB 3 / IDML): fixed DOS timestamp
(1980-01-01 00:00:00) and unix attrs, strict insertion order,
per-entry compression methods, and the stored-first uncompressed
`mimetype` rule enforced (no wrapper code needed):

```rust
use omnizip::archive_core::security::SecurityPolicy;
use omnizip::zip::{ZipMethod, ZipReader, ZipStreamReader, ZipWriter};

let mut w = ZipWriter::package();
w.add_epub_mimetype()?; // "mimetype", STORED, first entry
w.add_package_file("META-INF/container.xml", container_xml)?;
w.add_package_file("OEBPS/content.opf", content_opf)?;
w.add_package_file_with_method("OEBPS/cover.png", png, ZipMethod::Store)?;
let bytes = w.finish_bytes()?; // byte-identical on every build

// Bounded, zip-bomb-safe reading with shared SecurityPolicy limits:
let policy = SecurityPolicy::default(); // 100k entries, 2 GiB/entry, 4 GiB total, 1000:1 ratio
let mut r = ZipReader::from_bytes_with_policy(&bytes, &policy)?;
let mimetype = r.read_entry(0)?;
let mut s = ZipStreamReader::new_with_policy(std::io::Cursor::new(&bytes), &policy)?;
let mut first = Vec::new();
std::io::Read::read_to_end(&mut s.open_entry(0)?, &mut first)?;
```

`add_idml_mimetype()` writes the IDML media type
(`application/vnd.adobe.indesign-idml-package`); `add_mimetype()` takes
any media type. Package mode rejects a `mimetype` that is not first,
not stored, encrypted, or malformed, and rejects duplicate or unsafe
names. `ZipReader::from_bytes_with_policy` / `open_with_policy` and
`ZipStreamReader::new_with_policy` / `open_with_policy` enforce entry
count, per-entry and total uncompressed size, ratio, duplicate and
traversal checks at parse and decode time (with per-decoder output
caps so lying headers cannot allocate past the limit); streaming
`ZipEntryStream` reads charge chunks to the shared budget. The full
contract, exact limits, and Arrolio consumption example are in
[`docs/zip-packages.md`](docs/zip-packages.md).

### Streaming extraction to disk (bounded memory)

`omnizip::extraction::extract_to_dir` extracts TAR, compressed TAR
wrappers (`.tar.gz`/`.tgz`, `.tar.bz2`/`.tbz2`/`.tbz`,
`.tar.zst`/`.tzst`, `.tar.xz`/`.txz`), single-file compressed streams
(`.gz`, `.bz2`, `.zst`, `.xz`), and ZIP archives from a file path
straight into an output directory without materializing the archive or
its entries:

```rust
use omnizip::archive_core::security::SecurityPolicy;
use omnizip::extraction::{extract_to_dir, extract_to_dir_with_policy};

let stats = extract_to_dir("archive.tar.gz", "out/")?;
assert_eq!(stats.files, 3);

let policy = SecurityPolicy::default();
let stats = extract_to_dir_with_policy("archive.zip", "out/", &policy)?;
```

Entry bodies are copied through one fixed-size buffer (default 64 KiB;
`StreamExtractOptions::with_buffer_size`); TAR, TAR.GZ, TAR.BZ2 and
TAR.ZST stream through `TarStreamReader` wrapped in the gzip, block
bzip2 (`Bz2Reader`) or block zstd streaming decoder, and ZIP streams
through `ZipStreamReader` + `ZipEntryStream` for STORE/DEFLATE/bzip2
(method 12)/Zstandard (20/93)/Apple IPA LZFSE (99) entries. The same
`SecurityPolicy` guards apply (entry count, traversal/absolute/
duplicate/case collisions, per-entry/total/ratio budgets, symlink
target and ancestor checks) and violations return
`Error::Archive(ArchiveError::Security)`. `StreamExtractOptions` also
accepts a cooperative cancellation flag (`Arc<AtomicBool>`, returning
`Error::Cancelled`), and `StreamExtractStats` reports counts and bytes
written. The memory contract and boundaries (TAR.XZ and ZIP LZMA/XZ/
Deflate64/PPMd/encrypted entries use policy-bounded buffered decoders;
no recursive nesting) are in
[`docs/EXTRACTION-SECURITY.md`](docs/EXTRACTION-SECURITY.md).

### Bounded CAB/CHM streaming (and the legacy `StreamParser`)

`omnizip::format_support::streaming::StreamingArchive` is the path-backed,
bounded-memory reader for CAB and CHM files. `StreamingArchive::open(path)`
keeps the container bytes and entry metadata only; `extract_to(dir)` decodes
one CAB folder / the CHM compressed section at a time and writes each
member in fixed-size chunks, and `extract_file_to(index, path)` extracts a
single entry:

```rust
use omnizip::format_support::streaming::StreamingArchive;

let archive = StreamingArchive::open("help.chm")?;
for entry in archive.entries() {
    println!("{} ({} bytes)", entry.name, entry.size);
}
let stats = archive.extract_to(std::path::Path::new("out/"));
```

The older `StreamParser` / `StreamFile` APIs are retained as the
**legacy in-memory** layer: `StreamParser::new` buffers the archive and
every file payload, `stream_file_data` iterates those resident slices, and
`extract_streaming` now writes each file chunk by chunk directly from its
buffered slice without allocating a second whole-file copy. For bounded
memory over large CAB/CHM archives use `StreamingArchive`; see
`omnizip/tests/streaming_archive.rs`.

### Streaming TAR / ZIP writers (bounded memory)

`TarWriter` / `ZipWriter` build archives in memory (`finish_bytes`). For
large or unbounded inputs, the synchronous streaming writers emit each
entry as it is added and never retain the archive image:

```rust
use omnizip::archive_core::{ArchiveWriter, NewEntry, WriteOptions};
use omnizip::tar::TarStreamWriter;
use omnizip::zip::{ZipMethod, ZipStreamWriter};
use std::fs::File;

let opts = WriteOptions::deterministic();

// TAR: header, body and padding go straight to the sink; finish writes
// the two zero blocks and flushes.
let mut tar = TarStreamWriter::new(File::create("out.tar")?);
tar.add_file(&NewEntry::file("hello.txt", &opts), b"hello", &opts)?;
let mut reader = File::open("big.bin")?;
let size = reader.metadata()?.len();
tar.add_file_stream(&NewEntry::file("big.bin", &opts), size, &mut reader, &opts)?;
tar.finish()?;

// ZIP: local header + streamed Store/Deflate payload; CRC/sizes are
// patched in place via Seek (no data descriptors). finish writes the
// central directory and EOCD.
let mut zip = ZipStreamWriter::create(std::path::Path::new("out.zip"))?;
zip.add_file(&NewEntry::file("hello.txt", &opts), b"hello", &opts)?;
let mut reader = File::open("big.bin")?;
zip.add_file_stream(&NewEntry::file("big.bin", &opts), size, &mut reader, &opts)?;
zip.finish()?;

// Deterministic OCF/IDML package in streaming mode (stored-first mimetype).
let mut epub = ZipStreamWriter::create_package(std::path::Path::new("book.epub"))?;
epub.add_epub_mimetype()?;
epub.add_package_file("META-INF/container.xml", b"<container/>")?;
epub.add_package_file_with_method("OEBPS/cover.png", b"png", ZipMethod::Store)?;
epub.finish()?;
```

Memory contract:

- `TarStreamWriter<W: Write>` holds no archive state: each add writes
  the ustar/GNU-long-name header, body and 512-byte padding immediately;
  `add_file_stream` reads exactly the declared size through a fixed
  64 KiB copy buffer; `finish` writes the two zero blocks and flushes.
  Output is byte-identical to `TarWriter` for the same calls and
  `WriteOptions`. Sparse entries and sizes beyond the ustar octal field
  are rejected.
- `ZipStreamWriter<W: Write + Seek>` holds `O(entries)` central-
  directory metadata plus a 64 KiB copy buffer and the Deflate encoder's
  bounded window/pending-block state; no entry payload or archive image
  is retained. Local headers are patched in place (CRC-32, sizes), so
  no data descriptors are emitted. Output is byte-identical to
  `ZipWriter` for Store/Deflate payloads, per-entry methods, metadata
  normalization, directories/symlinks/hard links and deterministic
  package mode (stored-first `mimetype`). Supported payload methods are
  `ZipMethod::Store` and `ZipMethod::Deflate`; encryption is not offered.
  A Deflate entry declared below 4 GiB whose compressed size crosses the
  ZIP64 threshold is rejected; declared sizes >= 4 GiB reserve local
  ZIP64 extras up front.
- Failure semantics: any IO, stream, encoder or streaming validation
  error poisons the writer; later adds and `finish` return an error, and
  `finish` never emits a trailer/central directory over partial data.
  `add_file_stream` reads exactly `size` bytes and leaves any following
  reader bytes untouched; a short reader is an error. `open` /
  `open_package` truncate an existing file; `create` / `create_package`
  create or truncate. Partial files are left for the caller to discard.

The full package/streaming contract and limitations are in
[`docs/zip-packages.md`](docs/zip-packages.md).

### Zstandard seekable, patch-from and `dcz`

- **Seekable format** (`omnizip::zstd::seekable`): `SeekableWriter` /
  `compress_seekable` split input into independent Zstandard frames and
  append the standard seek-table skippable frame; `SeekableReader` /
  `decompress_seekable` validate the table (with optional XXH64 entry
  checksums) and decode arbitrary `decompress_range(offset, len)` ranges
  from only the overlapping frames. Streams remain readable by plain
  `zstd -d` (the skippable table is ignored). Spec:
  [`docs/specs/16-zstd-seekable.md`](docs/specs/16-zstd-seekable.md).
- **Patch-from / prefix** (`zstd::compress_patch_from`,
  `zstd::decompress_patch_from`): compress a target against a base using
  an RFC 8878 §5 raw-content-dictionary frame (no `Dictionary_ID`),
  wire-compatible with `zstd --patch-from` and `zstd -d -D`. Spec:
  [`docs/specs/18-zstd-patch-from.md`](docs/specs/18-zstd-patch-from.md).
- **RFC 9842 `dcz` framing** (`omnizip::zstd::dcz`, feature `zstd-dcz`):
  `dcz::encode` / `dcz::decode` wrap a raw-dictionary Zstandard frame in
  the 40-byte fixed header (skippable magic `0x184D2A5E` + 32-byte
  length + SHA-256 of the dictionary), verifying the hash and the RFC
  128 MiB window ceiling. Spec:
  [`docs/specs/17-zstd-dcz.md`](docs/specs/17-zstd-dcz.md).

bzip3 (`omnizip::bzip3`, feature `bzip3`, `CodecId::BZIP3`) is a pure-Rust,
deterministic encode/decode implementation of the `BZ3v1` file and frame
containers with CLI- and frame-level interop against reference bzip3 1.5.5;
the spec is [`docs/specs/19-bzip3.md`](docs/specs/19-bzip3.md).

LZFSE (`omnizip::lzfse`, feature `lzfse`, `CodecId::LZFSE`) implements the
Apple LZFSE container (`bvx-` uncompressed, `bvx1`/`bvx2` FSE blocks, `bvxn`
LZVN and `bvx$` end-of-stream) with a decoder, reference-parity encoder and
streaming APIs; ZIP method 99 without the AES 0x9901 extra field uses it for
Apple IPA entries. The spec is
[`docs/specs/20-lzfse.md`](docs/specs/20-lzfse.md). Evaluated vs implemented
boundaries for the 2027 codec tranche are recorded in
[`docs/codec-tranche-1033.md`](docs/codec-tranche-1033.md).

### Async I/O (`tokio` feature, opt-in)

The default build is synchronous and runtime-agnostic: the core keeps
`std::io` streaming readers and writers and pulls no async runtime. An
opt-in Cargo feature, `tokio`, enables `omnizip::async_io`:

```toml
[dependencies]
omnizip = { version = "1.0", features = ["tokio"] }
```

- **Async streaming decoders** over any `tokio::io::AsyncRead` — gzip
  (`gzip_async_reader`), raw DEFLATE (`raw_deflate_async_reader`) and
  Zstandard (`zstd_async_reader`) — decode incrementally with bounded
  memory; decoding is CPU-bound and runs inline on the polling task.
- **Async streaming encoders** over any `tokio::io::AsyncWrite` —
  `GzipAsyncWriter`, `RawDeflateAsyncWriter` and `ZstdAsyncWriter` —
  produce the same bytes as their synchronous streaming encoders and
  finalize on `shutdown` / `finish`.
- **Adapters for the synchronous streaming types** — `AsyncReadAdapter`
  / `AsyncWriteAdapter` wrap, for example, `TarStreamReader` over
  in-memory bytes, `ZipEntryStream` from a `ZipStreamReader`, or the
  synchronous `GzipWriter`. These are in-memory / CPU-bound adapters;
  TAR and ZIP provide synchronous streaming readers and writers
  (`TarStreamReader`, `ZipStreamReader`, `TarStreamWriter`,
  `ZipStreamWriter`) over `std::io::{Read, Write, Seek}`, and there is
  no async archive-writer adapter (ZIP's in-place header patch requires
  `Seek`).
- **Blocking-pool helpers** — `BlockingReader` / `BlockingWriter` move a
  blocking `std::io::Read` / `Write` handle (e.g. `std::fs::File`) to one
  `tokio::task::spawn_blocking` worker; `spawn_blocking_io` runs a
  synchronous closure there. `async_io` does not claim non-blocking file
  I/O: inline adapters call the synchronous operation on the calling
  task.
- **Cross-runtime parity** — the Python and Ruby bindings remain
  synchronous (callers offload with `asyncio.to_thread` /
  `run_in_executor` or Ruby threads), and the TypeScript package
  provides buffering Web Streams wrappers. No async runtime dependency
  is added to those bindings; the exact boundary is recorded in
  [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md).

### The `ozip` CLI

```sh
ozip c archive.tar.zst dir/          # create (deterministic by default)
ozip x archive.tar.zst               # extract
ozip t archive.zip                   # list
ozip l file.xz                       # single-file codecs: xz zstd gzip bzip2 bzip3 lzip lzma-alone
```

### Prebuilt `ozip` binaries

Release tarballs for Linux (x86_64/aarch64, glibc and musl), macOS
(arm64/x86_64) and Windows x64 are attached to `omnizip-v*` releases together
with `SHA256SUMS` and build-provenance attestations. The tarballs include the
manual page (`ozip.1`) and bash/zsh/fish completions; see `ozip/docs/ozip.1`.
Install from source with `cargo install --git https://github.com/omnizip/omnizip-rs --bin ozip`.
`ozip metadata ARCHIVE` prints the entry table as JSON.

### From Ruby / Python / TypeScript

The language runtimes build on the same engine: the Ruby gem rides the
`omnizip-ffi` cdylib via prebuilt platform gems, Python wraps it through
PyO3, and the TypeScript package compiles it to WebAssembly. Releases go
to crates.io via OIDC trusted publishing.

## Versioning

Omnizip uses [Semantic Versioning](https://semver.org/) per package. The
1.0.0 release is a lockstep release train: the Rust engine (`omnizip`,
`omnizip-ffi`), Python, TypeScript and Ruby packages all publish `1.0.0`
on engine `1.0.0`.

After 1.0.0, engine changes bump the engine version and every runtime
package that bundles the same engine. A runtime-only iteration bumps that
binding's patch version independently — for example Ruby `1.0.1` still
bundling engine `1.0.0`. The exact engine version is recorded in package
metadata/SBOM and exposed in code (`omnizip::version()`, FFI
`ozip_version()`, Ruby `Omnizip.engine_version`, Python
`omnizip.__engine_version__`, TypeScript `engineVersion()`), so runtime
iteration numbers are never encoded in the package version. Composite
`{engine}-{runtime}` versions (hyphenated SemVer pre-releases) and
four-part versions such as `1.0.0.1` are not valid SemVer and are not used.

## Workspace layout

| Path | What it is |
|---|---|
| `omnizip/` | The single published library crate (all modules above) |
| `omnizip-ffi/` | C-ABI cdylib (`libomnizip_ffi`) bound by the Ruby gem through the `ffi` gem |
| `ozip/` | CLI (not published) |
| `omnizip-bench/` | Benchmark suite (not published) |
| `tests/` | Differential, determinism, property, conformance, security, fuzz-smoke harnesses |

Bit-level format specifications live in [`docs/specs/`](docs/specs/);
architecture notes in [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md).
Per-crate changelogs from before the single-crate consolidation live in
[`docs/history/crates/`](docs/history/crates/).

## Conformance

A divergence between Rust and the Ruby reference — or between Rust and the
`xz`/`zstd`/`7zz` CLI oracles — is a release blocker. CI runs:

- **Differential** (`tests/differential`): every codec against the Ruby
  reference on shared fixtures, both decode and encode directions.
- **Determinism** (`tests/determinism`): archive creation byte-stability.
- **Property + fuzz**: malformed-input safety across all decoders
  (including the extraction-security corpus in `tests/security`).
- **Downstream**: the LimniFS consumer's suite runs against every PR.
- **Performance**: the codec sweep board gates regressions per codec/level.

## Contributing, security and scope

- [Contributing](CONTRIBUTING.md)
- [Security policy](SECURITY.md)
- [Security advisories and CVD runbook](docs/security-advisories.md)
- [Security assurance: SBOMs, provenance, Scorecard and OSS-Fuzz](docs/security-assurance.md)
- [Code of conduct](CODE_OF_CONDUCT.md)
- [2027 scope decisions and boundaries](docs/2027-scope-boundaries.md)

## License

MIT OR Apache-2.0. The Ruby ports inherit Ribose Inc.'s MIT headers; see
[`LICENSE-NOTICE.md`](LICENSE-NOTICE.md) for attribution.
