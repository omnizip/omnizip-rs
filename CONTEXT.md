# CONTEXT.md — Domain Glossary

Domain vocabulary for omnizip-rs. Architecture reviews and new code
should use these names verbatim; the glossary is the single source of
truth for what a term means (per ADR-0010).

Codified decisions that constrain these concepts live in
[`docs/adr/`](docs/adr/); each entry below cross-references them.

---

## The two product layers

**Codec** — a compression algorithm that maps `plaintext -> compressed`
and back. One module per algorithm family inside the single `omnizip`
crate (ADR-0011, superseding ADR-0002), implemented in pure safe Rust
(ADR-0001), reached only through the `Codec` trait and `CodecRegistry`
(ADR-0003). Wire-format output must interop with the
reference tool (e.g. `bzip2 -d`, `lz4 -d`, `xz -d`).

**Container** — an archive format (zip, 7z, tar, …) that *packages*
members and delegates member payloads to codecs. Containers never
re-implement compression; they call codecs through the registry.
Container crates: `omnizip-zip`, `omnizip-sevenzip`, `omnizip-rar`
(RAR4 + RAR5), `omnizip-tar`, `omnizip-cpio`, `omnizip-xar`,
`omnizip-iso`, `omnizip-rpm`, `omnizip-par2`, `omnizip-ole`.
Single-member file wrappers (`gzip`, `bzip2_file`, `lzip`,
`lzma_alone`) live in `omnizip-archive-core`.

## Codec families and their wire formats

| Family | Module | Wire format |
|---|---|---|
| Deflate | `omnizip::deflate`, `omnizip::deflate64`, `omnizip::libdeflate` | RFC 1951 stream; 64 KB window for deflate64 |
| Brotli | `omnizip::brotli` | RFC 7932 stream (from-spec encoder, ADR-0007) |
| BZip2 | `omnizip::bzip2` | `.bz2` (`BZh`): RLE1 → BWT → MTF → RLE2 → Huffman |
| BZip3 | `omnizip::bzip3` | `.bz3` (`BZ3v1` file or frame): RLE → LZP → BWT → context-mixing arithmetic coder; 65 KiB–511 MiB blocks |
| LZMA | `omnizip::lzma` | LZMA1 / LZMA2 in `.xz`, `.lzma`, `.lz` |
| Zstandard | `omnizip::zstd` | Zstandard frame (block + FSE/Huffman); seekable stream (independent frames + seek-table skippable frame); patch-from (raw content dictionary prefix); RFC 9842 `dcz` framing (40-byte SHA-256 header + raw-dict frame) |
| LZ4 | `omnizip::lz4` | LZ4 block format + frame format (`lz4 -d` compatible) |
| LZFSE | `omnizip::lzfse` | Apple LZFSE block stream (`bvx-`/`bvx1`/`bvx2`/`bvxn`/`bvx$`): LZ77 + FSE literals/LMD and the LZVN sub-codec; ZIP method 99 IPA (no 0x9901 extra) |
| Snappy | `omnizip::snappy` | Snappy raw + framed |
| PPMd | `omnizip::ppmd` | PPMd variant H/I |
| Filters | `omnizip::filters` | BCJ x86, delta (pre/post transforms, not codecs) |
| Research codecs | `omnizip::flac`, `omnizip::fsst`, `omnizip::blosc`, `omnizip::glza`, `omnizip::ricepp`, `omnizip::zpaq` | not in the Ruby omnizip; Rust-original |

## Core domain concepts

**Parity** — behavior equivalence against a *reference*: same decode
bytes for reference-produced files, and encoder output the reference
tool accepts. Verified by the differential harness (ADR-0005).
"Parity" never means byte-identical *encoder* output to the reference
— our encoders choose their own parse — except where a deliberate
line-by-line port makes it so (lz4 fast tier, bzip2 `sendMTFValues`).

**Ratio** — compressed size, ours ÷ reference CLI, at the same level.
Bar: never worse than ~1.02x on the sweep; cells above that get
root-caused, not tuned blind. See *sweep*.

**Sweep** — the 10-corpus broad sweep (`/tmp/sweep`: arial.ttf,
bin1, bin2, csv2m.bin, dbdump.txt, fits4m.bin, rand.bin, rfc.txt,
rustsrc.txt, words.txt) racing ours vs the reference CLI at matched
levels. The sweep is the ratio gate; single fixtures hide bugs that
"passing" suites miss.

**Tier** — a level band inside one codec family selecting a different
*parser*, not just parameters: e.g. LZMA fast parse (port of xz's
`lzma_encoder_optimum_fast`) at level 1 vs optimal parser at 2+;
LZ4 fast tier (`LZ4_compress_generic` port) vs HC tier (hash chain +
lazy). `capabilities()` and `default_{fast,balanced,max_ratio}_level`
define each codec's tiers.

**Match finder / hasher** — the engine locating backward references.
`HashChainMatchFinder` is shared in `omnizip::codecs` (ADR-0008);
codecs with reference-shaped loops keep private ones (lz4 hash5
table, brotli *banks*) when sharing would perturb parity.

**Bank** — Brotli's match-finder storage: `BankMatchFinder` in
`omnizip::codecs`, mirroring C brotli's H5/H6 hash banks — candidate
matches binned by length class into fixed-slot banks, newest-first.
The greedy tier (q4–9) runs a single shared bank; higher tiers split
banks per metablock. See ADR-0007.

**Seekable stream** — a Zstandard stream of independent frames
followed by a trailing seek-table skippable frame (magic `0x184D2A5E`,
footer magic `0x8F92EAB1`) mapping decompressed byte ranges to frames.
`omnizip::zstd::seekable` reads/writes it (`SeekableReader`,
`SeekableWriter`, `compress_seekable`, `decompress_seekable`). See
[`docs/specs/16-zstd-seekable.md`](docs/specs/16-zstd-seekable.md).

**Patch-from / raw dictionary prefix** — compressing a target against a
base supplied as an RFC 8878 §5 raw content dictionary (no
`Dictionary_ID`, target-sized FCS); `zstd::compress_patch_from` and
`zstd::decompress_patch_from`, wire-compatible with `zstd --patch-from`
and `zstd -d -D`. Distinct from `ZstdDictionary` frames (which carry a
numeric ID). See [`docs/specs/18-zstd-patch-from.md`](docs/specs/18-zstd-patch-from.md).

**DCZ** — RFC 9842 §5 "Dictionary-Compressed Zstandard" content
encoding: a 40-byte fixed header (8-byte skippable magic
`0x184D2A5E` + 32-byte length `0x20` + 32-byte SHA-256 of the external
dictionary) followed by raw-dictionary Zstandard frames.
`omnizip::zstd::dcz` (feature `zstd-dcz`) encodes/decodes it. See
[`docs/specs/17-zstd-dcz.md`](docs/specs/17-zstd-dcz.md).

**Parser** — the policy deciding *which* matches to emit: greedy,
lazy (one-byte lookahead, LZ4 HC / deflate), optimal-parse (dynamic
programming, LZMA levels 2+), or reference-shaped fast parse.

**Metablock / block / member** — the unit of re-sync in a stream:
brotli metablocks, zstd blocks, bzip2 blocks (RLE1-budgeted,
`nblockMAX`), xz blocks/LZMA2 chunks, gzip members. Block-splitting
policy is part of parity (bzip2's RLE1-output budget bug is the
cautionary tale).

**Interop gate** — a test piping our output through a reference CLI
(`bzip2 -dc`, `lz4 -d`) and asserting round-trip. Skips when the CLI
is absent; never a substitute for the in-house decoder.

**Determinism recording** — `tests/determinism/determinism_recorded.txt`
pins codec output hashes; drift fails CI. Determinism is a hard
requirement because LimniFS's `DropId = BLAKE3(plaintext)` breaks
dedup otherwise (ADR-0004).

**Deterministic package writer** — `zip::ZipWriter::package()`, the
OCF package mode for IDML / EPUB: fixed DOS timestamp 1980-01-01
00:00:00 (`dos_time = 0`, `dos_date = 0x21`) and fixed unix attrs
(`0644` files, `0755` dirs) regardless of caller metadata, strict
insertion order, per-entry compression methods, and an enforced
stored-first uncompressed unencrypted `mimetype` entry
(`add_mimetype` / `add_epub_mimetype` / `add_idml_mimetype`,
`add_package_file` / `add_package_file_with_method`). Same calls →
byte-identical bytes; independent of `SOURCE_DATE_EPOCH`, clock and
locale. See [`docs/zip-packages.md`](docs/zip-packages.md).

**Streaming archive writer** — `tar::TarStreamWriter<W: Write>` and
`zip::ZipStreamWriter<W: Write + Seek>`: synchronous bounded-memory
writers that emit headers, payloads and padding per entry instead of
assembling the archive in memory. TAR writes sequentially and emits the
two zero end blocks at `finish`; ZIP writes the local header, streams
Store/Deflate payload chunks (`add_file_stream`), seeks back to patch
CRC-32 and sizes (no data descriptors), keeps only per-entry central-
directory metadata, and writes ZIP64/central-directory/EOCD at `finish`.
Byte-identical to `TarWriter` / `ZipWriter` for equivalent calls and
options; package mode shares the stored-first `mimetype` rules. Memory is
bounded by metadata + a fixed copy buffer + the encoder window; any
error poisons the writer and `finish` refuses to emit a valid-looking
partial archive. See [`docs/zip-packages.md`](docs/zip-packages.md).

**Codec capability metadata** — the static `Capabilities` descriptor
returned by `Codec::capabilities()`: inclusive `min_level`/`max_level`,
`streaming` (the codec module ships a `StreamingEncoder`/
`StreamingDecoder` or chunked streaming helper), `has_static_dictionary`
(Brotli built-in dictionary, LZMA warm-start prefix), `content_type_aware`
(Brotli content-driven context modeling), and a ballpark throughput.
Fixed-level codecs report `[0, 0]` and map every profile to level 0.
Every built-in codec overrides it accurately; see
[`docs/codec-capabilities.md`](docs/codec-capabilities.md).

**Memory budget** — the `MemoryBudget` trait: `estimated_compress_memory(
input_len, level)` and `estimated_decompress_memory(original_len)` return
a pure, deterministic peak working-memory estimate derived from the
codec's actual tables/buffers (level-scaled where the working set depends
on level). Every built-in codec implements it; `FilteredCodec` forwards
the inner codec's estimate plus its filter copy.

**Chunked file container (`OZCK`)** — the deterministic framed format of
`omnizip::codecs::chunked::{compress_file, decompress_file}`: a 16-byte
header (magic `OZCK`, version, wire-format id, level, logical chunk size)
followed by independent frames `[compressed_len u32][plain_len u32]` +
codec-compressed payload. `ChunkedFileOptions::memory_budget` bounds the
frame buffers accounted by `MemoryManager`; a logical chunk that does not
fit is staged in a tracked temp file and emitted as smaller frames under
`SpillStrategy::Disk`, or rejected before output creation under
`SpillStrategy::Error`. Input/output move through `ChunkedReader` /
`ChunkedFileWriter`; each frame's payload equals the codec's one-shot
output for that chunk.

**Path streaming archive** — `format_support::streaming::StreamingArchive`:
the bounded-memory CAB/CHM reader. `open`/`from_bytes` retain container
bytes + `StreamEntry` metadata only; `extract_to` decodes one CAB folder
or the CHM compressed section at a time (`Chm::visit_files` yields
borrowed slices) and writes members in fixed-size chunks; `extract_file_to`
extracts one entry. The legacy `StreamParser` remains the in-memory API
(buffers every file in `StreamFile`); its `extract_streaming` writes each
buffered file in chunks without a second whole-file copy.

**Bounded package read** — the ZIP reader contract with a
`SecurityPolicy` (`ZipReader::from_bytes_with_policy`,
`ZipStreamReader::new_with_policy`, `set_policy`): parse-time entry
count / name / duplicate / declared-size / ratio checks, read-time
remaining-budget caps charged through `ExtractionBudget`, compressed
allocation caps, bounded decoders (output capped inside every codec),
and bounded-memory streaming `ZipEntryStream`. Breaches are
`ArchiveError::Security` naming the limit. Legacy `from_bytes` / `new`
stay permissive. See [`docs/zip-packages.md`](docs/zip-packages.md).

**Streaming extraction** — `omnizip::extraction::extract_to_dir` /
`extract_to_dir_with_policy` / `extract_to_dir_with_options`: file-path
extraction of TAR, compressed TAR wrappers (`.tar.gz`/`.tgz`,
`.tar.bz2`/`.tbz2`/`.tbz`, `.tar.zst`/`.tzst`, `.tar.xz`/`.txz`),
single-file compressed streams, and ZIP archives straight to an output
directory through fixed working buffers (no whole archive or
whole-entry materialization for TAR/TAR.GZ/TAR.BZ2/TAR.ZST and ZIP
STORE/DEFLATE/bzip2/Zstd/IPA-LZFSE entries; TAR.XZ is a policy-bounded
buffered fallback). Reuses `TarStreamReader`, `gzip_reader`,
`bzip2::Bz2Reader`, `zstd::streaming::zstd_reader`, `ZipStreamReader` /
`ZipEntryStream`, and the shared `SecurityPolicy` / `ExtractionBudget` /
`PathCollisionTracker` boundary; returns `StreamExtractStats` and
supports cooperative cancellation via `StreamExtractOptions`. See
`docs/EXTRACTION-SECURITY.md`.

**Solid-folder cap** — `SecurityPolicy::max_solid_folder_size`
(default 512 MiB): caps the in-memory size of one solid folder / solid
stream block — a 7z solid folder's decoded bytes, or a RAR solid
stream's dictionary window. Enforced before decoding in 7z
(`SevenZipReader`) and RAR4/RAR5 readers; `extract_to` on those readers
decodes solid folders/streams sequentially in archive order (one folder
or entry at a time, no cache clone). Caps can also be set per reader
with `with_max_solid_folder_size`. See `docs/EXTRACTION-SECURITY.md`.

**Arrolio** — downstream consumer migrating ZIP I/O to
`omnizip::zip::{ZipReader, ZipWriter, ZipStreamReader}` for IDML/EPUB
packages (stored-first `mimetype`, ordered entries, per-entry methods,
deterministic bytes, bounded reads). Uses the deterministic package
writer and bounded-read policy directly, with no wrapper layer.

**Differential harness** — the cross-language gate decoding Ruby +
Rust on the same fixtures and asserting byte-identical output
(ADR-0005; `tests/differential/`, Ruby ref pinned in
`ruby-ref.txt`).

**Release train** — patch-line workspace bumps (0.21.x) merged via
PR, then published by the trusted-publishing Release workflow;
rebase-merge only, never direct pushes (ADR-0006).

## Consumers and references

**LimniFS** — the downstream consumer; content-addressed FS whose
`DropId` is the BLAKE3 of plaintext. Its constraints (determinism,
streaming, memory budgets) are why the `Codec` trait looks the way it
does.

**Reference** — the authoritative implementation for a family:
Ruby omnizip (`../omnizip`) for algorithm structure, the C libraries
(`xz`, `zstd`, `lz4`, `brotli`, `bzip2`) for wire-format detail and
tuning. Ports verify against Ruby first, tune against C second.
