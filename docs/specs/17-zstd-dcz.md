# 17 — ZSTD RFC 9842 `dcz` dictionary framing

Normative specification of the "Dictionary-Compressed Zstandard"
(`dcz`) content encoding from RFC 9842 §5 (Compression Dictionary
Transport), as implemented by `omnizip::zstd::dcz` (feature
`zstd-dcz`).

A `dcz` stream is a 40-byte fixed header followed by a Zstandard stream
compressed with an external raw dictionary.

## 40-byte fixed header

```text
 Offset  Size  Field
 0       8     Magic_Number   = 5E 2A 4D 18 20 00 00 00
 8       32    SHA_256_Hash   = SHA-256(dictionary), raw bytes
```

`Magic_Number` is a Zstandard skippable frame header: little-endian
magic `0x184D2A5E` (the `n = 14` skippable-frame magic) followed by the
little-endian 32-bit frame size `0x00000020` (32). Zstandard decoders
that do not know `dcz` skip the header and arrive at the payload frame.
The magic bytes MUST match exactly; `SHA_256_Hash` is the raw 32-byte
FIPS 180-4 SHA-256 digest of the external dictionary bytes.

## Payload

Immediately after the header is a Zstandard stream (RFC 8878) whose
frames are compressed with the external dictionary as a **raw**
(content-only) dictionary, RFC 8878 §5:

- No frame carries a `Dictionary_ID` (`Dictionary_ID_flag` MUST be 0;
  a raw dictionary has no numeric ID). The dictionary identity is the
  header's SHA-256.
- The dictionary bytes act as prefix history: match offsets in the
  payload may reach into the dictionary. Frame content size and content
  checksum cover the decompressed payload only (not the dictionary).
- Additional Zstandard skippable frames MAY appear before, between or
  after payload frames; they contribute no output bytes.

## Decoder requirements

1. Parse the 40-byte header: reject inputs shorter than 40 bytes and
   inputs whose 8 magic bytes differ.
2. Verify `SHA_256_Hash == SHA-256(dictionary)`. A mismatch is a
   dictionary-mismatch error: the caller selected the wrong dictionary.
3. Walk the payload frames and reject any frame that declares a
   `Dictionary_ID` or whose encoded window size exceeds 128 MiB
   (`0x0800_0000` bytes — RFC 9842 §5's maximum window; "up to a
   maximum of 128 MB"). For a frame with `Single_Segment_flag = 1` the
   window size is `Frame_Content_Size`; otherwise it is the window size
   decoded from the `Window_Descriptor`.
4. At least one Zstandard frame MUST be present in the payload; a
   header-only input is corrupt.
5. Decode the stream with the dictionary as prefix history, verifying
   each frame's `Frame_Content_Size` and content checksum as usual
   (RFC 8878).

RFC 9842 §5 additionally requires clients that announce `dcz` support
to be able to decompress streams with a window size of at least
`max(8 MiB, 1.25 × dictionary size)`, capped at 128 MiB. This
implementation's decoder imposes no lower bound (it decodes any window
up to the 128 MiB ceiling); the ceiling is enforced as permitted by the
RFC.

## Writer behaviour (omnizip)

- `DczHeader::for_dictionary(dictionary)` computes the SHA-256; the
  header is emitted as magic + digest.
- The payload frame is the same raw-content-dictionary frame as
  patch-from (no `Dictionary_ID`, `Frame_Content_Size = plaintext.len()`,
  content checksum over the plaintext, content window = plaintext
  length because the in-house encoder emits single-segment headers for
  inputs up to 4 GiB).
- Because the frame's encoded window size equals the plaintext length
  for in-house frames, the writer rejects a dictionary or plaintext
  larger than the RFC's 128 MiB window ceiling
  (`DczError::SizeLimitExceeded`).

## Wire example

For dictionary `D` and plaintext `P`:

```text
5E 2A 4D 18 20 00 00 00   (skippable magic 0x184D2A5E, size 32)
<SHA-256(D) 32 bytes>
28 B5 2F FD ...           (Zstandard frame, Dictionary_ID_flag = 0)
```

The frozen fixture `omnizip/tests/fixtures/zstd/dcz_ref.{bin,dict,raw}`
was produced by `zstd -D dcz_ref.dict -19 dcz_ref.raw` prefixed with the
header; the stock `zstd` CLI decodes this writer's output via
`zstd -d -D dictionary`, and this reader decodes the CLI's raw-dictionary
frame wrapped in the header.
