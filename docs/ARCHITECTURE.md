# omnizip-rs Architecture

> **Note (2026-12-21):** the workspace was consolidated into a single
> `omnizip` crate with one module per family (ADR-0011). Paths below map
> `omnizip-foo/` → `omnizip/src/foo/` and `omnizip::foo` modules;
> cabriolet → top-level format modules (`omnizip::{cab,chm,hlp,lit,kwaj,szdd,oab,installshield}`), excavate-rs → `omnizip::extraction`.
> Per-crate changelogs are archived in `docs/history/crates/`.

**Last updated:** 2026-12-21

This document records the architectural decisions in omnizip-rs and
flags areas that need future work. It complements `CLAUDE.md` (which
captures *invariants* and *workflow*) and `TUNABLE.md` (which
catalogues the user-facing tunability surface).

## Workspace layout

```
omnizip-rs/
├── omnizip/src/codecs/       — shared Codec trait + CodecRegistry + helpers
│   ├── codec.rs           (CodecId, Codec trait)
│   ├── registry.rs        (CodecRegistry, dispatch)
│   ├── error.rs           (OmnizipError)
│   ├── level.rs           (CompressionLevel u8 newtype)
│   ├── arith.rs           (binary ArithEncoder/ArithDecoder)
│   └── hash.rs            (FNV-1a, DJB2, tagged variants)
├── omnizip/src/filters/      — BCJ, delta, shuffle (Filter trait)
├── omnizip/src/lzma/         — LZMA / LZMA2 / XZ / lzip containers
├── omnizip/src/zstd/         — Zstd (frame, FSE, Huffman, sequences, dict)
├── omnizip/src/deflate/      — DEFLATE (miniz_oxide wrapper)
├── omnizip/src/deflate64/    — DEFLATE64 (true 64KB window)
├── omnizip/src/brotli/       — Brotli (brotli crate wrapper)
├── omnizip/src/snappy/       — Snappy (snap wrapper)
├── omnizip/src/lz4/          — LZ4 + LZ4 HC (lz4_flex wrapper)
├── omnizip/src/bzip2/        — BZip2 (BWT + MTF + RLE + Huffman)
├── omnizip/src/flac/         — FLAC (verbatim + FIXED + LPC + Rice)
├── omnizip/src/fsst/         — FSST (Fast Static Symbol Table)
├── omnizip/src/ricepp/       — Rice++ (DwarFS ricepp)
├── omnizip/src/blosc/        — BLOSC2 (multi-codec container)
├── omnizip/src/glza/         — GLZA (grammar-based LZ)
├── omnizip/src/ppmd/         — PPMd7 + PPMd8 (byte-level PPM)
│   ├── ppmd7/             (arena-allocated context trie)
│   └── ppmd8/             (recursive trie + glue count + RLE)
├── omnizip/src/zpaq/         — ZPAQ (context mixing)
└── tests/differential/   — cross-language parity harness
```

## Layered design

Three strict layers, dependencies always downward:

1. **`omnizip::codecs`** — shared trait + utilities. No codec deps.
2. **Codec crates** — implement `Codec` trait. Depend on `omnizip::codecs`
   only. Never reach into each other's internals.
3. **Consumer (LimniFS, etc.)** — picks codecs via `CodecRegistry`,
   never imports codec-internal modules.

Violating this layering (e.g., a codec crate that depends on another
codec crate) is a hard error.

## Adding a codec — open/closed principle

The `Codec` trait + `CodecRegistry` pattern means adding a codec
requires:

1. A new crate (e.g. `omnizip-foo/`).
2. Add to `members` in root `Cargo.toml`.
3. Implement `Codec` for a unit struct (e.g. `pub struct FooCodec;`).
4. Caller registers it: `registry.register(FooCodec::new())`.

No edits to dispatch code, no edits to `omnizip::codecs`. This is the
open/closed principle applied to codecs.

The single place that DOES require editing when adding a codec is
`omnizip/src/codecs/src/codec.rs` — to allocate a new `CodecId` constant.
This is a known minor OCP violation; it's only a few lines per codec
and centralises ID assignment (preventing collisions). The
architecture-audit record in git history has the full discussion.

## Shared utilities (DRY)

These live in `omnizip::codecs` and are used by multiple codec crates:

- **`omnizip_codecs::arith`** — binary arithmetic encoder/decoder.
  Used by PPMd7 and PPMd8 (both previously had their own copy).
- **`omnizip_codecs::hash`** — FNV-1a, DJB2, and tagged variants.
  Used by PPMd8 (was inline); other codecs that need a hash should
  reuse, not re-implement.

If you find yourself copy-pasting a hash function or arithmetic
coder, extract it here.

## Codec-specific options

Each codec has its own tunables (see `TUNABLE.md`). The `Codec`
trait's `compress(level)` is the entry point for the 90% case;
`compress_with_options(...)` is the escape hatch for power users.

The decision NOT to add a generic `compress_with_options(input, &dyn
Any)` to the `Codec` trait is deliberate: type-erased options give
bad UX (no compile-time checks, runtime panics). Each codec's options
struct stays concrete at its call site.

## Container creation options

Container writers own their creation options the same way codecs own
their tunables. XAR is the first writer with an entry-encoding switch:
`XarWriter::with_store_only(true)` stores every entry verbatim and
declares `application/octet-stream` in the TOC — macOS `.pkg`
installers reject any top-level entry compressed at the XAR level
(issue #739). The TOC itself stays zlib-compressed; the switch applies
to the heap entries only, and the default (`false`) output is
byte-identical to the pre-option writer.

The FFI mirrors this as an opaque writer handle
(`ozip_xar_writer_new(store_only)`, `ozip_xar_writer_add_file` /
`_add_directory` / `_add_symlink`, `ozip_xar_writer_finish`,
`ozip_xar_writer_close`): all symbols are additive, and `store_only =
0` preserves the compressed default, so older gem callers and newer
dylibs stay compatible in both directions.

## Error types

Each codec has its own error type (`LzmaError`, `Ppmd7Error`, etc.).
The `OmnizipError` enum unifies them at the trait boundary.

Future: consider `thiserror` for ergonomics. Low priority — the
current pattern works and is explicit.

## Determinism invariant

**Every** codec MUST be deterministic: same input + same parameters
⇒ byte-identical output across runs, machines, and Rust versions.

This is enforced by:
- `#![forbid(unsafe_code)]` workspace-wide (no platform-specific
  integer widths, no uninit memory).
- Dedicated determinism tests in each codec (encode twice, assert
  byte-equal).
- No `HashSet`/`HashMap` iteration in encode paths (use `Vec` with
  deterministic insertion order).
- No time-seeded RNGs.

A codec that violates this invariant breaks content-addressed
storage (LimniFS `DropId = BLAKE3(plaintext)`).

## Known smells (audit pending)

The full audit list is in git history.
Current status:

- **PPMd7 / PPMd8 context-trie duplication** — still separate
  implementations with similar shape. The shared `arith` coder is
  already extracted; the trie itself remains per-codec. PPMd8 uses
  a recursive trie with glue counts and RLE; PPMd7 uses an
  arena-allocated trie. The structural differences are large enough
  that a `PpmCore` extraction is high-effort/low-payoff.
- **Adding a codec requires editing `codec.rs` for an ID constant**
  (minor OCP violation). Tracked in TODO 88.
- ~~No benchmark suite~~ — DONE (TODO 86). `omnizip::bench` runs 13
  codecs against Silesia/Enwik8/Calgary/Canterbury + 9 synthetic
  corpora (zeros, random, text, mixed, LLM-chat, LLM-code, LLM-JSON,
  LLM-mixed, AIT-mix).

## Performance notes

- **ZSTD encoder** now caps `hash_log` against input size
  (`cap_hash_log_for_input` in `omnizip/src/zstd/src/encoder/block.rs`).
  Mirrors the C reference's `ZSTD_adjustCParams_internal`. Without
  the cap, a 4 KB input at level 22 allocated a 128 MB hash table
  per call (TODO 101).
- **ZSTD level 22 direct compress of 4 KB** — 110 µs after the cap
  (was effectively hung before).
- **Reusable compressor state** (TODO 101 follow-up) — the current
  API allocates a fresh `MatchState` per call. A `ZstdCompressor`
  struct that caches the table would amortise this for batched
  workloads.

## Convergent encryption boundary

omnizip-rs is the **codec layer only**. Convergent encryption (CE) —
where the encryption key is derived deterministically from the
plaintext hash, enabling cross-user dedup while preserving
confidentiality — lives in the **storage layer** (e.g. LimniFS).

The boundary is deliberate:

- omnizip-rs codecs are **content-defined**: same input + same params
  ⇒ byte-identical output. This is the foundation that CE builds on.
- `DropId = BLAKE3(plaintext)` (LimniFS) is convergent in spirit: the
  identity is a pure function of the content, so two clients storing
  the same plaintext converge on the same id. That property enables
  dedup at the storage layer without coordination.
- omnizip-rs codecs never see keys, IVs, or authentication tags.
  Adding crypto here would couple two orthogonal concerns and break
  the layered design.

**Reference:** *Convergent Encryption Enabled Secure Data Deduplication*
(Wiley 2024, https://onlinelibrary.wiley.com/doi/10.1002/cpe.8205)
surveys modern CE schemes (CE-1, CE-2, Dekey) and the known attacks
they address. The architectural split documented here means omnizip-rs
can be dropped into any of these schemes — the codec layer is
agnostic to which CE variant the storage layer picks.

## References

- `CLAUDE.md` — project invariants and workflow
- `TUNABLE.md` — user-facing tunability reference
- `RESEARCH.md` — 2024–2026 academic compression literature review
- `PLAN.md` — original Ruby → Rust port plan
- GitHub issues — the enhancement backlog
