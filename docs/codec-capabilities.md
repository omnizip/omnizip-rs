# Codec capabilities and memory budgets

Every built-in codec reports what it supports through
`Codec::capabilities()` (`Capabilities`) and estimates its peak working
memory through the `MemoryBudget` trait. Both are pure functions of the
codec's static configuration and (for `MemoryBudget`) `(input_len, level)`
— the same call always returns the same value, so callers can plan memory
before committing to an operation.

```rust
use omnizip::codecs::{Codec, CompressionLevel, MemoryBudget};
use omnizip::zstd::ZstdCodec;

let codec = ZstdCodec;
let caps = codec.capabilities();
assert!(caps.supports_level(3));
assert!(caps.streaming);
assert_eq!(caps.max_level, 22);

let peak = codec.estimated_compress_memory(64 * 1024 * 1024, CompressionLevel::new(3));
let decoded = codec.estimated_decompress_memory(64 * 1024 * 1024);
```

## Capability fields

| Field | Meaning |
|---|---|
| `min_level` / `max_level` | Inclusive compression-level range the encoder accepts (effective range where the codec clamps). Fixed-level codecs use `[0, 0]` and map every profile to level 0. |
| `streaming` | The codec module provides a `StreamingEncoder` / `StreamingDecoder` path (or a chunked streaming helper) that can process input incrementally. |
| `parallel_batch` | `ParallelBatch` support (true for every built-in codec via the blanket impl). |
| `has_static_dictionary` | A built-in/preset dictionary feature: Brotli's RFC 7932 static dictionary, LZMA's warm-start prefix (`compress_with_prefix`). User-supplied dictionaries (Zstd) do not set this flag. |
| `content_type_aware` | The encoder inspects content to tune its model (Brotli's text/binary context selection and literal splitting). Codecs that accept the `ContentType` hint but do not act on it report false. |
| `approx_throughput_mbps` | Ballpark best-case throughput on modern hardware, for caller-side planning only — not a benchmark guarantee. |

## Capability matrix

| Codec | `CodecId` | Levels | Streaming | Static dict | Content-aware | ≈ MB/s |
|---|---|---:|---|---|---|---:|
| `Lz4FastCodec` | `LZ4` | 1–1 | yes | no | no | 500 |
| `Lz4HcCodec` | `LZ4_HC` | 1–12 | yes | no | no | 75 |
| `ZstdCodec` | `ZSTD` | 1–22 | yes | no | no | 100 |
| `LzmaCodec` | `LZMA` | 0–9 | yes | yes | no | 10 |
| `BrotliCodec` | `BROTLI` | 0–11 | no | yes | yes | 50 |
| `DeflateCodec` | `DEFLATE` | 0–9 | yes | no | no | 120 |
| `LibdeflateCodec` | `LIBDEFLATE` (wire `DEFLATE`) | 0–9 | yes | no | no | 120 |
| `Deflate64Codec` | `DEFLATE64` | 0–9 | no | no | no | 40 |
| `Bzip2Codec` | `BZIP2` | 1–9 | yes | no | no | 15 |
| `Bzip3Codec` | `BZIP3` | 1–9 | yes | no | no | 4 |
| `LzfseCodec` | `LZFSE` | 0–9 | yes | no | no | 150 |
| `SnappyCodec` | `SNAPPY` | 0–0 | no | no | no | 400 |
| `Ppmd7Codec` | `PPMD7` | 0–22 | no | no | no | 5 |
| `Ppmd8Codec` | `PPMD8` | 0–22 | no | no | no | 3 |
| `ZpaqCodec` | `ZPAQ` | 0–9 | no | no | no | 1 |
| `GlzaCodec` | `GLZA` | 0–0 | no | no | no | 1 |
| `FsstCodec` | `FSST` | 0–0 | no | no | no | 400 |
| `RiceppCodec` | `RICEPP` | 0–0 | no | no | no | 200 |
| `FlacCodec` | `FLAC` | 0–0 | no | no | no | 50 |
| `BloscCodec` | `BLOSC` | 0–0 | no | no | no | 400 |

Notes:

- **Levels.** Fixed-level codecs (`Snappy`, `FSST`, `GLZA`, `Rice++`,
  `FLAC`, `BLOSC`) ignore `CompressionLevel`; their `default_*_level`
  methods return 0 and their capability range is `[0, 0]`. `Lz4FastCodec`
  is the single-level `LZ4` variant at level 1. Codecs that clamp (Brotli,
  Deflate/Libdeflate, Zstd) advertise the effective range; codecs that
  validate (Bzip2, Bzip3, Deflate64, LZFSE, ZPAQ) reject levels outside it
  with `LevelOutOfRange`.
- **Streaming.** `streaming: true` means the codec module ships an
  incremental encoder/decoder (or chunked streaming helper), not that every
  one-shot API is incremental:
  - LZ4: `lz4::streaming::{Lz4StreamingEncoder, Lz4StreamingDecoder}`
    (the encoder dispatches to the HC parser at level ≥ 4, so both LZ4
    codecs report streaming).
  - Zstd: `zstd::codec::ZstdStreamingDecoder` /
    `zstd::streaming::ZstdBlockStreamingDecoder` (decode) and
    `zstd::codec::streaming_encoder` (chunked frames).
  - LZMA: `lzma::streaming::{LzmaStreamingEncoder, LzmaStreamingDecoder}`
    and `lzma::codec::streaming_encoder` (concatenated xz streams).
  - Deflate: `deflate::streaming::DeflateStreamingDecoder` and
    `deflate::streaming_encoder`; libdeflate:
    `libdeflate::streaming::RawDeflateStreamingDecoder` and
    `libdeflate::deflate_dynamic::DeflateStreamingEncoder`.
  - Bzip2: `bzip2::streaming::Bzip2StreamingDecoder` and
    `bzip2::codec::streaming_encoder`.
  - Bzip3: `bzip3::{Bzip3StreamingEncoder, Bzip3StreamingDecoder}`.
  - LZFSE: `lzfse::{LzfseStreamingEncoder, LzfseStreamingDecoder}`.
- **Static dictionary / content awareness.** Only Brotli has a built-in
  dictionary and content-type-aware context modeling. LZMA's flag reflects
  its preset-dictionary (warm-start) prefix API; Zstd dictionaries are
  caller-supplied and do not set `has_static_dictionary`.
- **`FilteredCodec`** forwards its inner codec's capabilities and adds the
  filter copy to the inner memory estimate.

## Memory budget models

`MemoryBudget::estimated_compress_memory(input_len, level)` and
`estimated_decompress_memory(original_len)` return peak working-memory
estimates derived from the structures each codec actually allocates. They
include input/output buffers and codec tables but not the caller's shared
buffers or allocator overhead.

| Codec | Compress estimate (bytes) | Decompress estimate (bytes) |
|---|---|---|
| LZ4 fast | `input + input/2` + 16 KiB hash table | `original + 4 KiB` |
| LZ4 HC | `input + input/2` + 4 B/byte chain + 128 KiB hash table + 4 KiB | `original + 4 KiB` |
| Zstd | `input + input/2` + level's `ZSTD_defaultCParameters` tables (`4·2^hash_log` + `4·2^chain_log` + `2^hash_log` tag bytes) + 512 KiB chain scratch + 4 KiB | `original` + 256 KiB window + 4 KiB |
| LZMA | `input + input/2` + level dictionary matcher tables (`4·2^hash_log` head + `4·prev_size` chain) + parser tables (24 B/byte fast, 96 B/byte optimal at level ≥ 2) + 4 KiB | `original` + max dictionary (64 MiB at level 9) + 64 KiB + 4 KiB |
| Brotli | `input + input/2` + quality-scaled hash table (`2^15..2^18` × 4 B) + 16 MiB match-finder prev array + 3 MiB dictionary hash | `original` + 64 KiB + 4 KiB |
| Deflate / Libdeflate | level 0: `input + input/128` + 4 KiB (stored blocks); level ≥ 1: `11·input` + match-finder tables (384 KiB at levels ≥ 5, else 128 KiB) + 4 KiB | `original` + 64 KiB + 4 KiB |
| Deflate64 | `10·input` + 4 MiB (tokens, 64 KiB BT4/hash-chain tables, optimal-parse DP per 128 KiB block) | `original` + 128 KiB + 4 KiB |
| Bzip2 | `input + input/2` + `32 × block_size × min(blocks, 8)` + 4 KiB; `block_size = level × 100 000` (up to 8 parallel block workers) | `original` + `8 × 900 000` (largest block) + 4 KiB |
| Bzip3 | `input + input/2` + `48 × min(input, block_size)` + 1 MiB LZP LUT + ~164 KiB CM tables + 4 KiB; `block_size = 1 MiB << (level-1)` (1–256 MiB) | `original` + `16 × min(original, 256 MiB)` + 1 MiB + ~164 KiB + 4 KiB |
| LZFSE | `input + input/2` + `min(2 MiB, input/4 + 64 KiB)` chunk workspace | `original` + 512 KiB (history/literal buffers) |
| Snappy | `2·input` + 64 KiB + 4 KiB | `original` + 64 KiB + 4 KiB |
| PPMd7 | `input + input/2` + arena from `mem_size_for(input, 80 MiB)` + 4 KiB | `original` + arena (default-budget proxy) + 4 KiB |
| PPMd8 | `input + input/2` + `40 B × min(input × order, max_nodes)` + `4 B × table_slots` + 4 KiB (64 MiB default budget) | `original` + `40 B × min(8 × original, max_nodes)` + `4 B × table_slots` + 4 KiB |
| ZPAQ | `input + input/2` + `4/32/64 × input` for Fast/Default/Best + 256 KiB | `original` + `32 × original` + 256 KiB |
| GLZA | `input + input/2` + `64 × min(input, 512 KiB)` + 64 KiB | `original` + `8 × min(original, 512 KiB)` + 64 KiB |
| FSST | `2·input` + `50 B × 8 × (input / step)` symbol-table entries (`step = 4` above 1 MiB, else 1) + 32 KiB | `2·original` + 64 KiB + 4 KiB |
| Rice++ | `5·input` + 16 KiB + 4 KiB (u64 pixel array + output) | `5·original` + 16 KiB + 4 KiB |
| FLAC | `3·input` + 64 KiB + 4 KiB (deinterleaved channel vectors + bitstream) | `2·original` + 64 KiB + 4 KiB |
| BLOSC | `3·input` + 16 KiB + 4 KiB (shuffle copy + LZ4 block + frame) | `2·original` + 16 KiB + 4 KiB |

These estimates are planning ballparks, not hard caps; the coverage test
`omnizip/tests/codec_capabilities.rs` asserts every built-in codec reports
non-default metadata, a consistent level range, streaming/dictionary/
content flags, monotonic estimates and level scaling where a codec's
working set depends on level.

## Bounded-memory file APIs

Two public file-path APIs build on these concepts:

- `omnizip::codecs::chunked::{compress_file, decompress_file}` compress a
  file to/from the deterministic `OZCK` v1 framed container with an explicit
  `ChunkedFileOptions::memory_budget`. Frame buffers are accounted through
  `MemoryManager`; when a logical chunk exceeds the budget the
  `SpillStrategy::Disk` path stages it in a tracked temp file and emits
  smaller frames (or `SpillStrategy::Error` rejects it), while
  `ChunkedReader` and `ChunkedFileWriter` stream the file in bounded windows.
- `omnizip::format_support::streaming::StreamingArchive` reads CAB/CHM files
  path-backed: it keeps metadata and the container bytes, and extracts one
  folder/section at a time to disk in fixed-size chunks. The older
  `StreamParser` remains available as the documented in-memory legacy API.
