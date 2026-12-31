# Zstd 1.6 / 2027 decoder-hardening review (#981, #998)

Reviewed revision: `main` at `a040bbb5` (omnizip 0.21.160), pure-Rust
decoder stack under `omnizip/src/zstd/` (`decoder.rs`, `streaming.rs`,
`incremental.rs`, `frame/header.rs`, `frame/block.rs`, `literals/mod.rs`,
`sequences.rs`, `fse/from_stream.rs`, `fse/table.rs`, `fse/bitstream.rs`,
`fse/interleaved.rs`, `huffman/mod.rs`, `huffman/weights.rs`, `dict.rs`),
plus the pure-Rust Brotli decoder (`omnizip/src/brotli/decoder.rs`).
The workspace is `#![forbid(unsafe_code)]`: all buffers are safe-Rust
`Vec`/arrays, so there is no uninitialized-memory path.

## Per-advisory verdict

### CVE-2026-124851 (zstd 1.5.1–1.5.7 streaming decompression / flush)

**Not affected.** The upstream bug exposed uninitialized bytes from a
reused 64 KiB streaming buffer when a malformed stream or flush made the
C decoder emit past the regenerated data. In this decoder:

- `ZstdBlockStreamingDecoder` (and `IncrementalDecoder`, `ZstdReader`)
  keeps the back-reference window in an initialized `Vec<u8>`; output is
  copied only from decoded window bytes and truncated-frame data stays
  buffered until `finish`, which returns `Corrupt` (`stream ends
  mid-frame`) without emitting the tail. There is no flush operation
  that emits un-decoded window bytes.
- The sequence fast path zero-fills the fixed-size copy slack and
  truncates back to the exact regenerated length (no stale tail is
  observable).
- The one-shot decoder never exposes slack bytes (`output.truncate(end)`
  is only reached after `copy_sequences` fills exactly the computed
  bytes).

Regression tests:
`omnizip/tests/zstd_1_6_regressions.rs`
(`truncated_frame_flush_emits_only_initialized_bytes`,
`malformed_second_frame_does_not_reuse_stale_window`, content-size
mismatch checks, full truncation + mutation sweep).

### Zstd 1.6 dictionary handling

**No dictionary OOB path; behavior bounded.** Frames with a non-zero
`Dictionary_ID` are rejected unless a dictionary is supplied
(`begin_frame` → `frame requires dictionary`); `decode_stream_with_prefix`
accepts only the caller's raw prefix content. `ZstdDictionary` uses the
documented Phase-1 format (magic + id + raw content) and rejects short /
bad-magic blobs. Preset entropy tables from full zstd dictionaries are
not parsed (boundary). Covered by `dictionary_id_requires_a_dictionary`.

### Zstd 1.6 sequence-context / malformed-table fixes

**Hardened with new validation and one hang fix.**

- `fse/from_stream.rs`: the `previous0` zero-run loop could spin forever
  on a malformed FSE table whose refill window stays all-zero/all-ones
  (e.g. the 4-byte pattern `[0x10, 0, 0, 0]`): `repeats` was recomputed
  after the clamped refill and stayed 16. The loop now fails as soon as
  the 255-symbol alphabet is exhausted. Regression:
  `zero_run_pattern_terminates_with_error` and
  `malformed_sequence_tables_error_without_hanging`.
- `fse/table.rs`: `Table::build` now validates accuracy-log range
  (`FSE_MIN..=FSE_MAX`), alphabet size (≤ 256), and that the
  distribution fills exactly `1 << accuracy_log` cells (no unfilled
  0xFFFF slots, no spread-loop wedge); state arithmetic uses
  `checked_sub`/`try_from` instead of unchecked subtraction/`unwrap_or`.
- `huffman/mod.rs`: `HuffmanTable::from_weights` now rejects weights
  above `MAX_BITS` (previously an index panic in the lookup builder for
  e.g. `[12, 0]`/`[255]`), weights above `tableLog` (zero-length codes),
  and > 256 symbols.
- `sequences.rs`: block size addition uses `checked_add` before the
  fixed-size copy resize; the RFC 8878 Block_Maximum_Size cap remains.
- `literals/mod.rs` and `fse/bitstream.rs` were audited: all slicing is
  bounds-checked or proven by preceding length checks; the fast Huffman
  cursor's `refills()` bound keeps `ptr` within the buffer.
- Frame/block headers: reserved block types, truncated headers, maxed
  skippable sizes and invalid windows return `Corrupt` (fuzzed by
  `zstd_decode` and covered by the sweep test). Raw and RLE blocks whose
  regenerated size exceeds RFC 8878 Block_Maximum_Size
  (`min(Window_Size, 128 KiB)`) are now rejected; previously only
  compressed blocks enforced that cap.

### Malformed frame content size

New: a frame that declares `Frame_Content_Size` now fails with
`Corrupt` when the decoded plaintext length differs (both one-shot and
streaming decoders), matching zstd 1.6 expectations. Enabling that
check exposed a pre-existing header-parsing bug: the 4-byte FCS variant
wrongly added the 256-byte offset that RFC 8878 §3.1.1.1.5 specifies
only for the 2-byte variant; fixed in `frame/header.rs` (regression
cases for both variants in `zstd_1_6_regressions.rs`). The one-shot
output reservation arithmetic uses saturating adds.

### Brotli 1.2.1 decoder review (#998)

The pure-Rust Brotli decoder (`omnizip/src/brotli/decoder.rs`) is safe
Rust with no `unsafe`. Audited panic-prone sites: the only `unwrap` is
guarded by `nonzero_count == 1`; `unreachable!` arms match 2-bit masked
fields; metablock `mlen` is a 24-bit field bounding the initial
`Vec::with_capacity`; every input read is bounds-checked on the
`BitReader`. The existing nightly `brotli_decode_no_panic` target fuzzes
this path. No affected path found.

## Other #981 scope decisions / boundaries

- **libarchive 3.8.7 lzop/grzip filters:** not implemented. The XZ
  container decoder supports LZMA2 with optional delta/BCJ pre-filters;
  lzop and grzip are outside the current filter set and are recorded as
  a boundary (no partial support, loud
  `unsupported XZ filter ...` errors).
- **Windows 11 native archive / 7-Zip 26.x UDF, QCOW, Compound:** OLE
  Compound File (CFB/MSI) is supported (`omnizip/src/ole/`); UDF and
  QCOW have no reader and stay out of scope (documented; no stubs). The
  7z reader covers the 7-Zip 26.x core format; format additions are
  tracked separately.
- **Zstd 1.6 compatibility:** the decoder accepts RFC 8878 frames
  including skippable frames, multi-frame streams, raw/RLE/compressed
  blocks, dictionaries-via-prefix, and content checksums. The encoder's
  byte output is unchanged (deterministic encoder contract); zstd 1.6
  encoder tuning features (new levels, SVE2/Neon paths) are performance
  work, not wire-format changes, and are not adopted here.
- **Fuzz status:** `tests/fuzz/targets/zstd_decode.rs` and
  `zstd_round_trip.rs` run nightly in the `fuzz` workflow alongside the
  archive-parser targets added for #987.
