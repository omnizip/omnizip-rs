# 16 — ZSTD seekable format

Normative specification of the Zstandard Seekable Format, version 0.1.0
(`contrib/seekable_format/zstd_seekable_compression_format.md` in the
reference `zstd` tree), as implemented by `omnizip::zstd::seekable`.

A seekable stream is a sequence of independent Zstandard frames followed
by a trailing skippable frame holding a seek table. Each frame is a
complete Zstandard frame decodable on its own; the seek table lets a
reader locate and decompress any decompressed byte range without
decompressing the whole stream.

## Stream layout

```text
 Frame_0 | Frame_1 | ... | Frame_{N-1} | Seek_Table_Frame
```

The seek-table frame is a Zstandard skippable frame with magic
`0x184D2A5E` (`0x184D2A50 | 0x0E`), so a decoder that does not implement
this format skips it and decodes `Frame_0..Frame_{N-1}` as an ordinary
concatenated Zstandard stream.

## Seek table frame

```text
 Skippable_Magic_Number  u32 LE  0x184D2A5E  (bytes 5E 2A 4D 18)
 Frame_Size              u32 LE  byte length of everything after this field
 Seek_Table_Entries      N × (8 or 12 bytes)
 Seek_Table_Footer       9 bytes
```

`Frame_Size = N * entry_size + 9`, where `entry_size = 8` when the
checksum flag is clear and `12` when it is set. There is no padding.

### Seek table footer

```text
 Number_Of_Frames         u32 LE  number of stored frames (not counting the seek table)
 Seek_Table_Descriptor    u8      bitfield, see below
 Seekable_Magic_Number    u32 LE  0x8F92EAB1  (bytes B1 EA 92 8F)
```

`Seekable_Magic_Number` MUST be the last four bytes of the stream.

### Seek table descriptor

| Bit | Field | Meaning |
|---|---|---|
| 7 | `Checksum_Flag` | entries carry a 4-byte checksum |
| 6-2 | `Reserved_Bits` | MUST be 0; a compliant decoder rejects non-zero |
| 1-0 | `Unused_Bits` | reserved for non-breaking changes; decoders ignore |

### Seek table entries

Entries appear in frame order, one per stored frame:

```text
 Compressed_Size          u32 LE  compressed byte size of the frame
 Decompressed_Size        u32 LE  decompressed byte size (0 for empty/skippable frames)
 [Checksum]               u32 LE  present iff Checksum_Flag = 1
```

- `Compressed_Size` of a stored frame MUST be greater than 0. The
  cumulative sum of all `Compressed_Size` fields equals the offset of
  the seek-table frame (the frames occupy the whole stream prefix).
- A stored frame is a complete Zstandard frame (or skippable frame);
  decoding it MUST yield exactly `Decompressed_Size` bytes. The
  cumulative sum of `Decompressed_Size` fields is the total
  decompressed length of the stream.
- `Checksum` is the least significant 32 bits of `XXH64(uncompressed
  frame bytes, seed = 0)` stored little-endian. This is the same
  digest/truncation as the Zstandard frame checksum, but computed over
  the seek table's frame-level uncompressed bytes independently of any
  frame-header checksum flag.

## Limits

| Constant | Value | Source |
|---|---|---|
| `MAX_FRAMES` | `0x0800_0000` (134,217,728) | reference `ZSTD_SEEKABLE_MAXFRAMES` |
| `MAX_FRAME_DECOMPRESSED_SIZE` | `0x4000_0000` (1 GiB) | reference `ZSTD_SEEKABLE_MAX_FRAME_DECOMPRESSED_SIZE`; writer bound |
| checksum | low 32 bits of XXH64 | format spec |

A decoder rejects `Number_Of_Frames > MAX_FRAMES` before allocating or
multiplying entry sizes, and rejects tables whose computed size exceeds
the input.

## Reader semantics

- Streams whose last four bytes are not `0x8F92EAB1` (including plain
  Zstandard frames) have no seek table.
- `Decompress_Range(offset, len)`:
  - `offset > decompressed_size` is an error;
  - `len` is clamped to `decompressed_size - offset`;
  - `offset == decompressed_size` or `len == 0` yields no bytes;
  - only frames overlapping `[offset, offset+len)` are decoded, each at
    most once, and their frame-level checksum and decompressed length
    are verified.
- `Decompress_Frame(i)` requires `i < Number_Of_Frames`, verifies the
  entry's `Decompressed_Size` against the decoded frame length and, when
  `Checksum_Flag = 1`, verifies the entry checksum.

## Writer behaviour (omnizip)

- Input is split into chunks of `chunk_size` decompressed bytes (default
  1 MiB, valid range `1..=1 GiB`); each chunk is encoded as an
  independent Zstandard frame at the selected level and written in
  order.
- Empty input produces one empty Zstandard frame (`Decompressed_Size =
  0`) followed by the seek table, matching the reference seekable
  example compressor.
- With `checksum = true` (default), each entry carries the low 32 bits
  of XXH64 of its chunk; with `checksum = false`, entries are 8 bytes
  and the descriptor's bit 7 is 0.
- Output is deterministic: it depends only on `(input, options)`.

## Interoperability

The reference `contrib/seekable_format` example compressor
(`seekable_compression.c` + `zstdseek_compress.c`) produces files this
reader decodes; the frozen fixture
`omnizip/tests/fixtures/zstd/seekable_ref.{zst,raw}` (frame size 4096,
level 5, checksum flag set) pins that direction. The reference
`seekable_decompression` tool and the stock `zstd -d` CLI (which skips
the seek-table frame) accept this writer's output; the CLI leg is tested
without the tool (skipping when `zstd` is absent), and the reference
seekable-decompressor leg is opt-in via
`OMNIZIP_ZSTDSEEK_DECOMPRESS`.
