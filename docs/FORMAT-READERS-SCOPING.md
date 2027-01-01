# UDF, SquashFS and WIM reader scoping decision (`#1032`)

This note records the evaluation requested by `omnizip-rs#1032` and the
permanent scoping decision for read-only UDF, SquashFS and WIM support.

## Evaluation

| Format | On-disk complexity | Required codecs / layers | Why it is large |
| --- | --- | --- | --- |
| UDF (ECMA-167 / ISO/IEC 13346) | Anchor/volume recognition, primary and partition descriptors, logical volumes, file sets, file identifiers, allocation descriptors, sparing/revision variants, UDF 1.02–2.60 | None for uncompressed files; metadata partitions and VAT for many mastered images | Multi-descriptor filesystem with tag/checksum validation, partition maps, extent trees and revision differences; a reader must reject malformed descriptor chains safely and can be used as an unbounded allocation surface. |
| SquashFS (v4) | Superblock, ID/export/inode/directory/fragment tables, gzip/xz/lz4/zstd/lzo/zstd variants, metadata and data block compression, sparse and tail packing | gzip, xz/lzma, lz4 and zstd are present; lzo is absent | Random-access metadata compression, inode/directory fragment tables, block maps and many compression combinations; supporting only a subset would give false confidence unless clearly bounded. |
| WIM (Windows Imaging Format) | Header/resource table, XML metadata, image descriptors, file/folder metadata resources, solid and non-solid resources, LZX/XPRESS/LZMS compression, split/ESD containers | LZX, XPRESS and LZMS are absent | Resource-table redirection, solid block compression and Windows-specific compression codecs; implementing the container without its codecs would not open real Windows images. |

## Decision

The project does not add read-only UDF, SquashFS or WIM readers to the core
crate in the 2027 line. The permanent boundary is:

- `omnizip` remains focused on its existing archive, compression and legacy
  document format set; no stubbed reader, partial parser or detection-only
  promise is exposed for these filesystems.
- The three formats are outside the safe-Rust core until an implementation
  can cover the full descriptor/table validation, compression codecs and
  hostile-input bounds required for a trustworthy reader.
- No external command-line tools are invoked by the library, so supporting
  these formats cannot be delegated to `7zz` or system mounts.

## Prerequisites if revisited

A future implementation must provide, before merge:

1. A fixture corpus per format covering empty/single/multi-file images,
   metadata/fragment blocks, solid blocks and at least one compressed
   variant, with provenance and checksums.
2. Memory bounds for descriptor/table/materialized output sizes and a
   bounded-work guarantee for compressed metadata and block maps.
3. A dedicated fuzz target under `tests/fuzz/targets/` for each reader,
   seeded from the fixture headers and malformed descriptor/block variants,
   wired into the nightly fuzz matrix.
4. CLI and public API integration (`FormatKind` detection, `ozip list`/
   `extract`, recursive extraction policy participation) with explicit
   unsupported-codec errors where the underlying codec is absent.
5. Codec implementation or a documented codec boundary: LZO for SquashFS and
   LZX/XPRESS/LZMS for WIM are required for real-world coverage.

## Evaluation result

Deferred with a permanent boundary. This decision is linked from
`docs/2027-scope-boundaries.md`; no API, CLI or format-detection claim is
made for UDF, SquashFS or WIM.
