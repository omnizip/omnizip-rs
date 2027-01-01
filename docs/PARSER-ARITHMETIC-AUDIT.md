# Parser arithmetic overflow audit

This page records the overflow-checked arithmetic review of the binary
parsers (XZ/LZMA, Zstandard, DEFLATE/Deflate64, Brotli, LZ4, PPMd, bzip2,
FLAC, GLZA, FSST, Blosc, RICE++, ZPAQ and the archive containers: ZIP, TAR,
7z, RAR, CAB, CHM, HLP, LIT, OLE/MSI, ISO, XAR, RPM, CPIO, PAR2 and the
legacy formats).

## Findings fixed

- `lzma/xz_container.rs` `decode_block`: `input[0] + 1` was evaluated as
  `u8`, so the legal XZ Block Header Size byte `0xFF` (1024-byte header)
  overflowed in checked builds and wrapped to zero in release builds.
  Fixed with `(usize::from(input[0]) + 1) * 4`; the footer backward-size
  error formatting was also widened to `u64`. Regression:
  `block_header_size_255_does_not_overflow_or_panic` (#1024, 0.21.162).
- `sevenzip/writer.rs` `write_number`: the 7z number encoding checked the
  high data part against `8 - k` bits instead of `7 - k`, allowing the high
  bits to set the zero terminator bit for ranges such as `0x4000..=0x7fff`
  and `0x200000..=0x3fffff`. Fixed and pinned with boundary encoding tests
  plus writer/reader roundtrips at 16 KiB and 2 MiB (#1038, 0.21.163).
- Extraction security collections were changed from `HashMap`/`HashSet` to
  `BTreeMap`/`BTreeSet` to avoid `RandomState` initialization inside the
  Windows Ruby native extension and keep path ordering deterministic
  (#1043, 0.21.164).

## Ongoing controls

- `tests/fuzz/Cargo.toml` sets `overflow-checks = true` and
  `debug-assertions = true` for the fuzz release profile, so every libFuzzer
  target catches arithmetic overflow rather than wrapping.
- The `fuzz` workflow runs archive-parser and extraction targets nightly;
  the `overflow-smoke` job in the same workflow runs the hostile-corpus
  and Zstd regression test binaries with `RUSTFLAGS="-C overflow-checks=on"`.
- New parser code should use checked/saturating arithmetic for header lengths
  and offsets, `usize::from` before adding to byte fields, and add a
  boundary regression test for any new length byte or varint decode.
