# bzip3 format specification

Normative description of the bzip3 container, block layout, filters
and context-mixing arithmetic coder as implemented by
`omnizip::bzip3` and interoperable with the reference bzip3 1.5.5 CLI
and `bz3_compress`/`bz3_decompress` API.

Derived from the reference format description (`doc/bzip3_format.md`)
and observable reference behaviour; no reference source code is
included. All multi-byte integers are **little-endian** (`u32`).

## 1. Containers

### 1.1 File format (CLI `.bz3`)

```text
+----------------------+----------+----------+-----+
| Header (9 bytes)     | Chunk 1  | Chunk 2  | ... |
+----------------------+----------+----------+-----+
```

Header:

| Offset | Size | Field |
|---|---|---|
| 0 | 5 | signature `BZ3v1` (ASCII) |
| 5 | 4 | `block_size` u32: maximum original block size |

The block size must satisfy `65 KiB (66560) <= block_size <= 511 MiB
(535822336)`. A stream with no chunks (header only) decodes to the
empty byte string.

### 1.2 Frame format (API)

```text
+----------------------+----------+----------+-----+
| Header (13 bytes)    | Chunk 1  | Chunk 2  | ... |
+----------------------+----------+----------+-----+
```

Header: signature `BZ3v1`, `block_size` u32, `block_count` u32. The
stream contains exactly `block_count` chunks; `block_count` may be 0
for empty input. The reference `bz3_compress` clamps `block_size`
before writing the header: if the requested size exceeds the input
length it is replaced with `bz3_bound(input_len)`, then raised to the
65 KiB minimum; the result must be at most 511 MiB.

### 1.3 Chunks

Each chunk is:

| Size | Field |
|---|---|
| 4 | `compressed_size` u32: byte length of the block payload |
| 4 | `orig_size` u32: uncompressed size of this block |
| `compressed_size` | block payload (Section 2) |

Validation: `compressed_size <= bz3_bound(block_size)` and
`orig_size <= block_size`, where

```text
bz3_bound(n) = n + n / 50 + 32
```

`compressed_size` includes the block header fields below but not the
8-byte chunk header.

## 2. Block payload

### 2.1 Small blocks

If `orig_size < 64`, the encoder stores the bytes verbatim:

| Offset | Size | Field |
|---|---|---|
| 0 | 4 | CRC (Section 3) |
| 4 | 4 | `bwt_index = 0xFFFFFFFF` (marker) |
| 8 | `orig_size` | raw bytes |

Decoders also accept a marker block with `8 <= compressed_size` and
`compressed_size - 8 == orig_size <= 64`. `compressed_size` for a
small block equals `orig_size + 8`.

### 2.2 Regular blocks

| Offset | Size | Field |
|---|---|---|
| 0 | 4 | CRC of the original data |
| 4 | 4 | `bwt_index` |
| 8 | 1 | `model` bit flags |
| 9 | 0/4 | `lzp_size` present iff `model & 0x02 != 0` |
| next | 0/4 | `rle_size` present iff `model & 0x04 != 0` |
| next | .. | context-mixing coded payload |

The fields are written in the order `lzp_size` then `rle_size`
regardless of which filter was applied first. Other `model` bits are
reserved and ignored by decoders.

Model flags:

* `0x02` — LZP filter was applied.
* `0x04` — RLE filter was applied.

Encoder pipeline order is RLE, then LZP, then BWT, then CM:

1. Apply RLE to the original block; adopt it only if its output is
   strictly smaller, setting `0x04` and recording `rle_size`.
2. Apply LZP to the current data; adopt it only if it succeeds and
   its output is strictly smaller, setting `0x02` and recording
   `lzp_size`.
3. Apply the BWT (Section 5) to the current data, producing
   `size_before_bwt` bytes (`lzp_size` if LZP, else `rle_size` if RLE,
   else `orig_size`) and `bwt_index`.
4. Encode the BWT output with the context-mixing coder (Section 6).

Decoders undo the steps in reverse: CM decode to `size_before_bwt`
bytes, inverse BWT, inverse LZP if flagged, inverse RLE if flagged.
`bwt_index` must be `0` for an empty pre-BWT block, `1` for a 1-byte
block, and in `1..=n` for an `n`-byte block (`n >= 2`). The final
plaintext length must equal `orig_size` and its CRC must match.

Resource bound: `lzp_size` and `rle_size` are each bounded by
`bz3_bound(orig_size)` (and by `bz3_bound(block_size)`); the reference
encoder only adopts shrinking filters, so streams from the reference
CLI/library satisfy this bound. Rejecting larger intermediates keeps
decoder allocations and work proportional to the block's original
size rather than to attacker-inflated fields.

## 3. CRC

bzip3 uses reflected CRC-32C (Castagnoli polynomial `0x82F63B78`,
normal `0x1EDC6F41`) with initial register `1` and no final XOR:

```text
crc = 1
for each byte b:
    crc = TABLE[(crc ^ b) & 0xFF] ^ (crc >> 8)
```

For example `CRC("hello bzip3") = 0x2728D0CB`, `CRC("") = 1`.

## 4. Filters

### 4.1 RLE (`model & 0x04`)

The RLE output begins with a 32-byte bitmap (bit `c` set iff byte `c`
has a positive score). The remaining bytes encode runs.

Scoring pass (over the input):

```text
score[256] = 0; prev = -1; run = 0
for each byte c:
    if c == prev:
        run += 1
        if run % 255 != 0: score[c] += 1
    else:
        score[c] -= 1
        run = 0
    prev = c
```

Bitmap byte `i` (0..31) has bit `j` (0..7) set iff
`score[i * 8 + j] > 0`.

Emission pass (with a virtual `-1` byte after the input):

```text
prev = -1; run = 0
loop over c = next input byte, or -1 at end:
    if c == prev:
        run += 1
    else if run > 0 and score[prev] > 0:
        emit prev
        while run > 255: emit 255; run -= 255
        emit (run - 1)
        run = 1
    else:
        run += 1
        while run > 1: emit prev; run -= 1
    prev = c
    stop when c == -1
```

Decoding reads the bitmap; for a byte whose bit is set it reads a
run length `run = 1 + sum(bytes until a byte != 255)` (each 255 adds
255) and emits `run` copies of the byte, clamped to `orig_size`; for
unmarked bytes it copies the literal. The stream must produce exactly
`orig_size` bytes; at least 32 input bytes are required.

### 4.2 LZP (`model & 0x02`)

Constants: `LZP_DICTIONARY = 18` (table of `2^18` 32-bit entries),
`LZP_MIN_MATCH = 40`, marker byte `0xF2`, escape byte `0xFF`.
LZP is only attempted when the input is at least `40 + 32 = 72` bytes
and is adopted only when its output length is strictly less than
`input_len - 8`.

The predictor table is incrementally populated, not precomputed by
hashing the whole input. `ctx` is the little-endian read of the four
preceding bytes: `b[-1] | b[-2]<<8 | b[-3]<<16 | b[-4]<<24`.
`idx = ((ctx >> 15) ^ ctx ^ (ctx >> 3)) & 0x3FFFF`.

Encoder:

1. Copy the first four bytes; initialise `ctx` from them.
2. While `in_pos < len - 72` and `out_len < len - 8`:
   * `val = lut[idx]; lut[idx] = in_pos`.
   * If `val > 0` and the four bytes at `in_pos` equal those at `val`
     and the four bytes at `in_pos + 36` equal those at `val + 36`:
     * If `heur > in_pos`, the four bytes at `heur` must equal those
       at `val + (heur - in_pos)` or the match is abandoned.
     * Extend `len` from 4 by whole 4-byte groups while
       `in_pos + len < len - 72` and the groups are equal; then add
       up to three single equal bytes.
     * If `len < 40`: set `heur = max(heur, in_pos + len)` and treat
       as a literal.
     * Otherwise emit `0xF2`, then `(len - 40)` encoded as repeated
       `254` bytes (each adding 254) followed by a final byte < 254;
       advance `in_pos += len` and recompute `ctx`.
   * Literal path (either `val <= 0` or no match): emit the byte and
     update `ctx`; if `val > 0` and the byte is `0xF2`, also emit
     `0xFF`.
   * If `val <= 0`, a literal `0xF2` is not escaped.
3. Tail while `in_pos < len` and `out_len < len - 8`: literal copy with
   the same `lut` update; escape `0xF2` as `0xF2 0xFF` when
   `val > 0`.
4. If the output reaches `len - 8` bytes the filter fails (not
   adopted).

Decoder mirrors the table updates: store `out_pos` before consuming
each symbol; on `0xF2` with `val > 0`, read the next byte: `0xFF`
emits a literal `0xF2`, otherwise accumulate length starting at 40
(repeated `254` bytes add 254, final byte terminates) and copy bytes
from `val` forward one byte at a time (overlapping copies repeat the
pattern). A missing length byte is an error. Output is clamped to the
declared intermediate size.

## 5. Burrows-Wheeler transform

Suffixes of the input `T` are ordered lexicographically with shorter
prefixes first (equivalent to appending a unique sentinel smaller than
all bytes). Let `r0` be the 0-based rank of suffix `T[0..]` and `n`
the length. The transformed array `U` has `n` bytes:

```text
U[0] = T[n-1]
U[1 + r] = T[sa[r] - 1]   for 0 <= r < r0
U[r]     = T[sa[r] - 1]   for r0 < r < n
bwt_index = r0 + 1         (1..=n)
```

This equals the BWT of `T + '$'` with the sentinel removed. For
`n = 1`, `U = T` and `bwt_index = 1`. The inverse reconstructs `L` of
length `n + 1` by inserting the virtual sentinel at index
`bwt_index`, computes the LF mapping
`LF(row) = 1 + sum(count[b] for b < L[row]) + rank(L[row], row)`
with the sentinel mapped to row 0, and walks from row 0 for `n`
steps, emitting `L[row]` from the end of the output backwards.

Encoders may use any suffix-array algorithm (omnizip uses SA-IS, O(n)).
Decoders must accept arbitrary `bwt_index` in range without treating
invalid BWT permutations as fatal; the CRC check catches corruption.

## 6. Context-mixing arithmetic coder

### 6.1 Model state

Fixed state, reset for every block:

* `C0[256]`: order-0 counters, initialised to `1 << 15` (32768).
* `C1[256][256]`: order-1 counters keyed by previous byte,
  initialised to 32768.
* `C2[512][17]`: adaptive probability map. Row `2*ctx + f`
  (`ctx` = binary-tree prefix 1..255, `f` = run flag 0/1), column
  `k` (0..16) initialised to `k << 12` for `k < 16` and `65535` for
  `k = 16`.

Counters are 16-bit. Updates with shift `x`:

```text
update0(p, x): p = p - (p >> x)
update1(p, x): p = p + ((p ^ 0xFFFF) >> x)
```

Encoder and decoder maintain `c1`, `c2` (previous two decoded bytes,
initially 0), and `run` (initially 0). For each byte: if
`c1 == c2`, increment `run`, else set `run = 0`; `f = (run > 2) ? 1 : 0`.

### 6.2 Prediction

Per bit of the byte (MSB first), with `ctx` starting at 1:

```text
p0 = C0[ctx]; p1 = C1[c1][ctx]; p2 = C1[c2][ctx]
p = ((p0 + p1) * 7 + p2 + p2) >> 4
j = p >> 12
x1 = C2[2*ctx + f][j]; x2 = C2[2*ctx + f][j + 1]
ssep = x1 + (((x2 - x1) * (p & 4095)) >> 12)      // signed shift
prob = ssep * 3 + p                                // 0 .. 262140
```

`prob` is an 18-bit probability of a 1 bit.

### 6.3 Range coder

State: `low = 0`, `high = 0xFFFFFFFF`, 32-bit wrapping arithmetic.
For each bit:

* If bit is 1:
  `high = low + (((high - low) * prob) >> 18)` (unsigned 64-bit
  product, truncate to 32 bits).
* If bit is 0:
  `low = low + (((high - low) * prob) >> 18) + 1` (wrapping).
* Renormalise while `(low ^ high) < 0x01000000`: emit `low >> 24`,
  `low <<= 8`, `high = (high << 8) + 0xFF`.
* Update the model entries for the observed bit: for bit 1 apply
  `update1` with shifts 2 (C0), 4 (C1), 6 (C2 at columns `j` and
  `j+1`); for bit 0 apply `update0` with the same shifts.
* `ctx = ctx * 2 + bit`.

After the 8 bits: `c2 = c1; c1 = ctx & 255`.

After the final byte, the encoder flushes 4 bytes equal to the
big-endian representation of `low` (equivalently write `low >> 24`
four times, shifting `low <<= 8` after each).

The decoder maintains `code` (32 bits). Initially it shifts in four
input bytes: `code = (code << 8) + byte`. Once the input cursor is past
the end, each further read contributes `0xFFFFFFFF` (i.e.
`code = (code << 8) - 1` wrapping). Per bit:

```text
mid = low + (((high - low) * prob) >> 18)
bit = (code <= mid)
if bit: high = mid  else: low = mid + 1
renormalise: while (low ^ high) < 0x01000000:
    low <<= 8; high = (high << 8) + 0xFF
    code = (code << 8) + next_input_or_0xFFFFFFFF
```

The decoder decodes exactly `size_before_bwt` bytes; work is bounded by
that count (≤ 4 renormalisation iterations per bit).

## 7. Reference fixtures and interop

Frozen fixtures in `omnizip/tests/fixtures/bzip3/` were produced by
bzip3 1.5.5 (`bzip3 -c`, default 16 MiB block; `multi_frame.bz3` via
`bz3_compress` with block size 66560 to exercise four chunks). They
cover small blocks, model `0x00`, `0x02` (LZP), `0x04` (RLE), `0x06`
(RLE+LZP), and the frame container.

`omnizip/tests/bzip3_interop.rs` verifies:

* frozen reference streams decode to the frozen plaintext;
* our encoder emits **byte-identical** output to the reference CLI and
  `bz3_compress` for the fixtures (matching pipeline decisions, BWT
  layout and coder arithmetic);
* with a reference `bzip3` binary available (`OMNIZIP_BZIP3_CLI` or on
  `PATH`), live CLI encodes decode with us, our encodes decode with the
  CLI, and sizes match;
* round-trip and determinism across all levels and block sizes,
  streaming parity, malformed-input rejection, declared-size
  allocation bounds, and output-limit enforcement.
