# 19 — LZFSE container and block format

Normative description of the Apple LZFSE wire format as implemented by
`omnizip::lzfse` (feature `lzfse`). LZFSE has no standalone prose
specification: the format is defined by Apple's reference implementation
(`lzfse/lzfse`, BSD-3-Clause, `src/lzfse_internal.h` and the decode/encode
sources). This document records the same format details so the Rust
implementation can be audited against the reference.

All multi-byte integers are **little-endian**. Bit streams in the FSE
coder are written LSB-first by the encoder and read **backwards** from
the last payload byte by the decoder.

## Stream framing

An LZFSE stream is a sequence of blocks followed by a 4-byte
end-of-stream marker. There is no global header and no total size field.
Each block starts with a 4-byte tag:

| Tag (bytes) | u32 LE | Block |
|---|---|---|
| `bvx$` | `0x24787662` | end of stream (no payload) |
| `bvx-` | `0x2d787662` | uncompressed block |
| `bvx1` | `0x31787662` | LZFSE compressed block, V1 (uncompressed) tables |
| `bvx2` | `0x32787662` | LZFSE compressed block, V2 (compressed) tables |
| `bvxn` | `0x6e787662` | LZVN compressed block |

Decoding stops at `bvx$`; bytes after the marker are ignored (the
reference decoder returns as soon as it reads the marker).

### Uncompressed block (`bvx-`)

```text
u32 magic = "bvx-"
u32 n_raw_bytes
u8  raw_bytes[n_raw_bytes]
```

### LZVN block (`bvxn`)

```text
u32 magic = "bvxn"
u32 n_raw_bytes
u32 n_payload_bytes
u8  lzvn_payload[n_payload_bytes]
```

The LZVN payload is terminated by an 8-byte end-of-stream marker:
`0x06` followed by seven zero bytes. A valid block consumes the entire
payload and produces exactly `n_raw_bytes` bytes.

### Compressed LZFSE blocks (`bvx1` / `bvx2`)

After the magic, both block types decode to the same logical header:

| Field | Width | Meaning |
|---|---|---|
| `magic` | 32 | `bvx1` or `bvx2` |
| `n_raw_bytes` | 32 | decoded output bytes in this block |
| `n_literals` | ≤ 20 | decoded literals (padded to a multiple of 4) |
| `n_matches` | ≤ 20 | L/M/D triplets |
| `n_literal_payload_bytes` | ≤ 20 | literal FSE payload length |
| `n_lmd_payload_bytes` | ≤ 20 | L/M/D FSE payload length |
| `literal_bits` | 3-bit field − 7 | final literal bit count, `[-7, 0]` |
| `literal_state[4]` | 4 × 10 | initial states of the four interleaved literal streams |
| `lmd_bits` | 3-bit field − 7 | final L/M/D bit count, `[-7, 0]` |
| `l_state`, `m_state`, `d_state` | 10 each | initial L/M/D states |
| `l_freq[20]`, `m_freq[20]`, `d_freq[64]`, `literal_freq[256]` | u16 × 360 | normalized FSE frequency tables |

Validation limits (reference `lzfse_check_block_header_v1`):
`n_literals <= 40000`, `n_matches <= 10000`, literal states `< 1024`,
`l_state < 64`, `m_state < 64`, `d_state < 256`, and each frequency
table must sum to at most its state count (`l`: 64, `m`: 64, `d`: 256,
literal: 1024). Encoder-produced tables sum to exactly the state
count. `literal_bits` and `lmd_bits` must be in `[-7, 0]` (enforced by
the FSE input initializer).

The block payload is the literal payload followed by the L/M/D payload.
After the payload, the next block's magic follows immediately.

#### V1 header (`bvx1`) — 772 bytes

Uncompressed C-layout header:

| Offset | Size | Field |
|---:|---:|---|
| 0 | 4 | magic `bvx1` |
| 4 | 4 | `n_raw_bytes` |
| 8 | 4 | `n_payload_bytes` (= `n_literal_payload_bytes + n_lmd_payload_bytes`) |
| 12 | 4 | `n_literals` |
| 16 | 4 | `n_matches` |
| 20 | 4 | `n_literal_payload_bytes` |
| 24 | 4 | `n_lmd_payload_bytes` |
| 28 | 4 | `literal_bits` (i32) |
| 32 | 8 | `literal_state[4]` (u16 × 4) |
| 40 | 4 | `lmd_bits` (i32) |
| 44 | 2 | `l_state` (u16) |
| 46 | 2 | `m_state` (u16) |
| 48 | 2 | `d_state` (u16) |
| 50 | 40 | `l_freq[20]` (u16 LE) |
| 90 | 40 | `m_freq[20]` |
| 130 | 128 | `d_freq[64]` |
| 258 | 512 | `literal_freq[256]` |
| 770 | 2 | struct tail padding (zero) |

The trailing 2 bytes exist because the reference `sizeof` of the C
struct is 772 (4-byte alignment). The reference encoder never emits
`bvx1`; the decoder supports it for completeness.

#### V2 header (`bvx2`) — packed

Fixed 32-byte prefix, then the frequency table bytes up to
`header_size`:

```text
offset  size  field
0       4     magic "bvx2"
4       4     n_raw_bytes
8       8     packed_fields[0]  (u64 LE)
16      8     packed_fields[1]
24      8     packed_fields[2]
32      ...   frequency table bytes (header_size - 32 bytes)
```

Bit packing of the three 64-bit fields (bit 0 = LSB):

```text
packed_fields[0]:  bits 0..20  n_literals
                   bits 20..40 n_literal_payload_bytes
                   bits 40..60 n_matches
                   bits 60..63 literal_bits + 7
packed_fields[1]:  bits 0..10  literal_state[0]
                   bits 10..20 literal_state[1]
                   bits 20..30 literal_state[2]
                   bits 30..40 literal_state[3]
                   bits 40..60 n_lmd_payload_bytes
                   bits 60..63 lmd_bits + 7
packed_fields[2]:  bits 0..32  header_size (total header bytes, >= 32)
                   bits 32..42 l_state
                   bits 42..52 m_state
                   bits 52..62 d_state
                   bits 62..64 unused
```

Frequency tables are stored with a fixed prefix code over the 360
values in order `l_freq[20]`, `m_freq[20]`, `d_freq[64]`,
`literal_freq[256]`. Values are read from a 32-bit accumulator,
LSB-first, refilled byte by byte while fewer than 32 bits are held:

| Value `v` | Bits | Code integer (emitted LSB-first) |
|---|---:|---|
| 0 | 2 | `0b00` |
| 1 | 2 | `0b10` |
| 2 | 3 | `0b001` |
| 3 | 3 | `0b101` |
| 4 | 5 | `0b00011` |
| 5 | 5 | `0b01011` |
| 6 | 5 | `0b10011` |
| 7 | 5 | `0b11011` |
| 8..23 | 8 | `7 + ((v − 8) << 4)` |
| 24..1047 | 14 | `15 + ((v − 24) << 4)` |

After the 360 values the accumulator must hold fewer than 8 bits and
the header bytes must be consumed exactly.

## FSE streams

Each stream uses the tANS tables described by the reference
`fse_init_decoder_table` / `fse_init_value_decoder_table`, with state
counts 1024 (literals), 64 (L), 64 (M) and 256 (D). For a frequency `f`
of symbol `i` and `n = state_count`:

```text
k  = clz(f) − clz(n)
j0 = (2n >> k) − f
for j in 0..f:
    if j < j0: k_bits = k;   delta = ((f + j) << k) − n
    else:      k_bits = k−1; delta = (j − j0) << (k−1)
```

L and M values additionally carry `value_bits` extra bits from the
symbol table; D carries 0–15 extra bits. The symbol tables are:

```text
L (20 symbols): base 0..15, 16, 20, 28, 60;   extra 0×16, 2, 3, 5, 8   (max 315)
M (20 symbols): base 0..15, 16, 24, 56, 312;  extra 0×16, 3, 5, 8, 11 (max 2359)
D (64 symbols): base = 0,1,2,3,4,6,8,10,12,16,20,24,28,...   (extra 0..15)
```

The literal stream is four interleaved states decoded in order
`state0, state1, state2, state3` per group of four symbols, starting
from `literal_state[0..4]`. The L/M/D stream decodes triplets
`(L, M, D_new)` from `l_state`, `m_state`, `d_state`; `D_new == 0`
repeats the previous distance (the first triplet must carry a nonzero
distance). Decoding starts with `D = -1` (invalid), so a first
`D_new == 0` is rejected.

### Bitstream convention

Encoder output accumulates bits in a 64-bit accumulator, LSB-first,
flushing whole bytes as they fill; the final partial byte is padded
with zeros and the number of unused high bits becomes the header's
signed `*_bits` field (`final_bits − 7` in V2). The decoder reads the
payload backwards: it loads the last 8 bytes (or last 7 bytes when the
`*_bits` field is 0), keeps 56–63 valid bits, and pulls bits from the
top before flushing more bytes from the end. The literal payload may
read backwards into the block header when its own payload is shorter
than the initial 8 bytes (the buffer's start bound is the start of the
stream); the L/M/D payload has 8 zero padding bytes prepended by the
encoder and reads back only to the start of the L/M/D payload.

## LZVN block payload

LZVN is a byte-oriented LZ77 instruction set. Opcodes are classified
by the first byte:

| Opcode(s) | Form | Semantics |
|---|---|---|
| `0x06` | EOS (8 bytes) | end of stream: opcode + 7 bytes (zeros when emitted) |
| `0x0E`, `0x16` | NOP | no output |
| `x0..x5`, `x8..xD` (most values) | small distance | `LLMMMDDD DDDDDDDD` + `L` literal bytes: `L = opc>>6`, `M = ((opc>>3)&7)+3`, `D = ((opc&7)<<8) | b1` |
| `0x?7` (valid rows) | large distance | `LLMMM111` + u16 LE distance + literals: `L = opc>>6`, `M = ((opc>>3)&7)+3`, `D = u16` |
| `0xA0..0xBF` | medium distance | 3-byte opcode: `L = (opc>>3)&3`; `opc23` u16 LE; `M = ((opc&7)<<2 | opc23&3)+3`; `D = opc23>>2` (14 bits) |
| `0x46,0x4E,...` | previous distance | `LLMMM110` + literals: `L = opc>>6`, `M = ((opc>>3)&7)+3`, `D` unchanged |
| `0xE0` | large literal | `0xE0 b1` + `L = b1+16` literal bytes |
| `0xE1..0xEF` | small literal | `L = opc&15` + `L` literal bytes |
| `0xF0` | large match | `0xF0 b1`: `M = b1+16`, previous `D` |
| `0xF1..0xFF` | small match | `M = opc&15`, previous `D` |
| `0x1E,0x26,0x2E,0x36,0x3E`, `0x70..0x7F`, `0xD0..0xDF` | undefined | corrupt |

Literal bytes follow the opcode (and distance bytes). Matches copy
byte-by-byte in increasing destination order (overlapping copies
splat repeated patterns). A match distance must be nonzero and at most
the number of bytes output so far in the stream. Each non-EOS
instruction requires at least one further byte in the payload (the
next opcode or the EOS marker). The payload must end exactly after the
EOS marker and produce exactly `n_raw_bytes`.

## Encoder behaviour (omnizip)

- Inputs < 8 bytes: `bvx-` block.
- Inputs 8..4095 bytes: LZVN (`bvxn`) when the payload is smaller than
  the input; otherwise `bvx-`.
- Inputs >= 4096 bytes: `bvx2` blocks at the reference encoder's
  default tunables (`HASH_BITS=14`, `HASH_WIDTH=4`, `GOOD_MATCH=40`,
  10,000 matches / 40,000 literals per block, max match 100 × 2359),
  falling back to `bvx-` when the encoded block is not smaller than
  raw storage.
- Inputs are processed in independent chunks of at most 1 MiB. Inputs
  up to one chunk produce bytes identical to the reference CLI
  (with a non-constraining output buffer); larger inputs do not search
  matches across chunk boundaries, which keeps the one-shot encoder
  byte-identical to the streaming encoder for any write partition.
- The encoder ends the stream with `bvx$`.

## Boundaries

- No external tools or C libraries are used at runtime; the codec is
  pure safe Rust (`#![forbid(unsafe_code)]`).
- The decoder enforces declared block sizes: each compressed block
  must produce exactly its `n_raw_bytes`, each LZVN block must consume
  its payload and end with the EOS marker, and `decompress_with_limit`
  caps total output.
- LZFSE has no compression levels; `LzfseCodec` accepts levels 0–9 and
  returns `LevelOutOfRange` outside that range.
