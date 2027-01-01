# 18 — ZSTD patch-from / raw content dictionary prefix

Normative specification of the patch-from frame shape produced by
`omnizip::zstd::compress_patch_from` and accepted by
`omnizip::zstd::decompress_patch_from`.

Patch-from compresses a `target` against a known `base` using the
RFC 8878 §5 **raw content dictionary** mechanism: the base bytes are
virtual history placed before the frame's output, and the target's
matches may back-reference them. This is the same frame shape produced
by `zstd --patch-from=base` and `zstd -D base` (for an untrained raw
file).

## Frame contract

```text
 Magic_Number            4 bytes  0x28 0xB5 0x2F 0xFD (RFC 8878)
 Frame_Header            variable
 Block_0 .. Block_N      Zstandard blocks (RFC 8878)
 [Content_Checksum]      4 bytes  low 32 bits of XXH64(target)
```

- `Dictionary_ID_flag` MUST be 0 (no `Dictionary_ID`; raw dictionaries
  have no ID). The base is identified out-of-band (caller-supplied
  prefix), or in HTTP dictionary transport by the RFC 9842 `dcz`
  header's SHA-256.
- `Frame_Content_Size` is `target.len()` — the regenerated payload
  only, excluding the base.
- Content checksum (when present) is over the target only.
- Offsets in sequences may point into `base` (distance greater than the
  number of target bytes emitted so far). Such offsets resolve against
  the prefix: at target position `p`, a match of distance `d` reads
  from `base[base.len() + p - d]` when `d > p`.
- The frame's `Window_Descriptor`/single-segment window applies to
  in-frame output; reference decoders primed with a raw dictionary
  resolve offsets into the full dictionary prefix regardless of that
  window value (verified against `zstd --patch-from` where the base is
  larger than the target).

The in-house encoder emits a single-segment header with
`Frame_Content_Size = target.len()` and a content checksum, matching
the reference `zstd --patch-from` header shape (e.g. descriptor `0xA4`
for a 4-byte FCS).

Encoder boundary: prefix frames use the legacy prefix match finders;
the legacy lazy/lazy2 finders cap candidate distance at 128 KiB from
the current position, the `Fast` strategy searches `1 << window_log`,
and the optimal-parser tier (`Best`) defers to Lazy2 for prefix frames
(same policy as warm frames). Decoding always resolves offsets against
the full prefix at every level.

## Decoding

A decoder MUST be given the same `base` bytes:

1. Seed the output history with `base` (`ZstdDecoder::decode_stream_with_prefix`).
2. Decode blocks per RFC 8878; offsets resolve into the seeded history.
3. Verify `Frame_Content_Size` and content checksum over the target
   bytes only.
4. Return the target bytes (strip the base prefix).

Decoding without the correct base fails: a back-reference into the
prefix resolves outside the available history, or the content checksum
does not match. The frame is therefore **not** standalone-decodable;
use `compress_warm` when prior content must travel inside the frame.

## Relationship to `ZstdDictionary`

`compress_with_dict` uses a `ZstdDictionary` (magic + ID + content in
this crate's Phase-1 form) and writes its numeric `id` into the frame's
`Dictionary_ID` field; decoders use `decompress_with_dict`. Patch-from
is the dictionary-ID-free raw-prefix form used for delta compression
(`zstd --patch-from`) and by RFC 9842 `dcz` framing. Both share the
same prefix match-finder path in the encoder
(`encoder::block::encode_frame_with_prefix`).

## Interoperability

- `zstd --patch-from=base -19 target` output decodes through
  `decompress_patch_from(patch, base)` (frozen fixture
  `omnizip/tests/fixtures/zstd/patch_ref.{base,target,zst}`).
- `compress_patch_from(base, target, level)` output decodes through
  `zstd -d --patch-from=base` and `zstd -d -D base` (tested when the
  `zstd` CLI is available).
