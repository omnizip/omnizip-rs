# Spec Coverage — omnizip-zstd

**Spec:** RFC 8878 (Zstandard), https://datatracker.ietf.org/doc/html/rfc8878
**Last updated:** 2027-01-01

## Coverage matrix

| Section | Clause | Description | Test file | Status |
|---------|--------|-------------|-----------|--------|
| §3.1.1 | Magic number | 0xFD2FB528 (4 bytes LE) | zstd/src/constants.rs | ✅ |
| §3.1.1 | Frame header | Descriptor + frame content size + dict ID + window | zstd/src/frame.rs | ✅ |
| §3.1.2 | Block header | Last block + block type + block size | zstd/src/frame.rs | ✅ |
| §3.1.2 | Raw block (type 0) | Uncompressed data | zstd/src/decoder.rs | ✅ |
| §3.1.2 | RLE block (type 1) | Single byte repeated | zstd/src/decoder.rs | ✅ |
| §3.1.2 | Compressed block (type 2) | Literals + sequences | zstd/src/decoder.rs | ✅ |
| §3.1.3 | Frame checksum | XXH64 truncated to 32 bits | zstd/src/xxhash.rs | ✅ |
| §3.2 | Literals section | Raw/RLE/Compressed/Treeless | zstd/src/literals.rs | ✅ |
| §3.2 | Huffman decode | Direct weights + FSE-compressed weights | zstd/src/huffman.rs | ✅ |
| §3.2 | FSE decode | NCount table + bitstream | zstd/src/fse.rs | ✅ |
| §3.3 | Sequences section | Literal lengths + offsets + match lengths | zstd/src/sequences.rs | ✅ |
| §3.3 | Sequence execution | Copy literals + match from history | zstd/src/sequences.rs | ✅ |
| §4 | Dictionary format | Magic + dict ID + entropy tables + content | zstd/src/dict.rs | ✅ |
| §5 | Raw content dictionary / prefix | Patch-from frame (no Dictionary_ID, target FCS, prefix back-references) | zstd/src/patch_from.rs, docs/specs/18-zstd-patch-from.md | ✅ |
| — | Encoder | Frame/block/literals/sequences/FSE/Huffman | zstd/src/encoder/ | ✅ |
| — | Dictionary trainer | Frequency + FastCover algorithms | zstd/src/dict_trainer.rs | ✅ |
| — | Skippable frames | Magic 0x184D2A5n skipped by decoders | zstd/src/decoder.rs, zstd/src/streaming.rs | ✅ |
| — | Seekable format 0.1.0 | Independent frames + trailing seek-table skippable frame (0x184D2A5E / 0x8F92EAB1), range access, checksum flag | zstd/src/seekable.rs, docs/specs/16-zstd-seekable.md | ✅ |
| — | RFC 9842 §5 `dcz` framing | 40-byte SHA-256 dictionary header + raw-dict Zstandard payload, raw-dictionary and 128 MiB window validation | zstd/src/dcz.rs, docs/specs/17-zstd-dcz.md | ✅ |

## Gaps

1. **Multi-byte FSE (TODO 84)**: The single-symbol-per-step FSE
   decoder could process 2-4 bytes per step via precomputed tables
   (ACM 2024 paper). Not implemented. **Priority: medium**.

2. **Window size enforcement**: The core decoder doesn't strictly enforce
   the window size from the frame header. Could cause issues on
   memory-constrained devices. (The RFC 9842 `dcz` reader separately
   enforces the 128 MiB ceiling on its payload frames.) **Priority: low**.

3. **Patch-from prefix reach**: the legacy lazy/lazy2 prefix match
   finders used by the shared prefix path cap candidate distance at
   128 KiB from the current position; the `Fast` strategy searches
   `1 << window_log`, and the optimal-parser tier (`Best`) defers to
   Lazy2 for prefix frames (same policy as warm frames). Raw-dictionary
   frames still decode correctly at every level (decoders resolve
   offsets against the full prefix); only encoder match reach is
   bounded. See `docs/codec-tranche-1033.md`. **Priority: low**. 
