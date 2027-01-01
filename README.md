# omnizip-rs — pure-Rust compression engine

The omnizip engine in pure Rust: compression codecs, archive formats
(including CAB, CHM, HLP, LIT, KWAJ, SZDD, OAB and InstallShield), and
recursive archive extraction — all in **one crate**, `omnizip`, with one
module per format. Ported line-by-line from the
[omnizip](https://github.com/omnizip/omnizip) Ruby reference
implementations (the C references — xz, zstd — were consulted for
performance tuning only, never as the porting basis). MIT OR Apache-2.0.

Every encoder is **byte-deterministic**: the same input + level produces
byte-identical output across runs, machines, and Rust versions. The
crate is `#![forbid(unsafe_code)]` (sole exception: the raw-pointer shim
inside `omnizip-ffi`).

## Usage

### From Rust

```toml
[dependencies]
omnizip = "0.21"
```

The default feature set includes every module. Tailor the build with
`default-features = false` and the module features you need:

```toml
[dependencies]
omnizip = { version = "0.21", default-features = false, features = ["zstd", "zip"] }
```

Modules (each is a Cargo feature; cross-module needs are pulled in
automatically):

- **codecs** — `lzma`, `zstd`, `brotli`, `deflate`, `deflate64`,
  `libdeflate`, `bzip2`, `lz4`, `snappy`, `ppmd`, `zpaq`, `glza`, `fsst`,
  `ricepp`, `flac`, `blosc`
- **archive formats** — `zip`, `tar`, `sevenzip`, `rar`, `cpio`, `ar`
  (GNU/BSD `ar` + `.deb` layout), `lha` (LHA/LZH), `warc`, `mtree`,
  `iso`, `xar`, `rpm`, `ole`, `par2`, `cab` (none/MSZIP/LZX/Quantum/LZSS),
  `chm`, `hlp`, `lit`, `kwaj`, `szdd`, `oab`, `installshield`,
  `archive_core`
- **extraction** — `extraction` (recursive archive extraction over
  zip/tar/gzip/xz/cpio/ar/lha/warc/rpm/xar/OLE/CAB/7z)
- **infrastructure** — `codecs` (trait + registry), `filters` (BCJ, delta,
  shuffle), `checksum`, `crypto` (the sha2 base the xz container needs;
  `crypto-sha1`, `crypto-aes` and `crypto-md5` add SHA-1, the AES/HMAC/PBKDF2
  stack and MD5, and the containers that use them pull them in)
- **optional accelerators** — `simd-lpc`, `fft-acf`, `simd-delta`,
  `simd-huffman` (off by default; each implies its module)

Codecs implement the `Codec` trait and register on a `CodecRegistry`;
dispatch never branches per codec:

```rust
use omnizip::codecs::{Codec, CodecRegistry, CompressionLevel};
use omnizip::zstd::ZstdCodec;

let codec = ZstdCodec::default();
let compressed = codec.compress(data, CompressionLevel::new(3))?;
assert_eq!(codec.decompress(&compressed, data.len() as u32)?, data);
```

### The `ozip` CLI

```sh
ozip c archive.tar.zst dir/          # create (deterministic by default)
ozip x archive.tar.zst               # extract
ozip t archive.zip                   # list
ozip l file.xz                       # single-file codecs: xz zstd gzip bzip2 lzip lzma-alone
```

### Prebuilt `ozip` binaries

Release tarballs for Linux (x86_64/aarch64, glibc and musl), macOS
(arm64/x86_64) and Windows x64 are attached to `omnizip-v*` releases together
with `SHA256SUMS` and build-provenance attestations. The tarballs include the
manual page (`ozip.1`) and bash/zsh/fish completions; see `ozip/docs/ozip.1`.
Install from source with `cargo install --git https://github.com/omnizip/omnizip-rs --bin ozip`.
`ozip metadata ARCHIVE` prints the entry table as JSON.

### From Ruby / Python / TypeScript

The language runtimes build on the same engine: the Ruby gem rides the
`omnizip-ffi` cdylib via prebuilt platform gems, Python wraps it through
PyO3, and the TypeScript package compiles it to WebAssembly. Releases go
to crates.io via OIDC trusted publishing.

## Workspace layout

| Path | What it is |
|---|---|
| `omnizip/` | The single published library crate (all modules above) |
| `omnizip-ffi/` | C-ABI cdylib (`libomnizip_ffi`) bound by the Ruby gem through the `ffi` gem |
| `ozip/` | CLI (not published) |
| `omnizip-bench/` | Benchmark suite (not published) |
| `tests/` | Differential, determinism, property, conformance, security, fuzz-smoke harnesses |

Bit-level format specifications live in [`docs/specs/`](docs/specs/);
architecture notes in [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md).
Per-crate changelogs from before the single-crate consolidation live in
[`docs/history/crates/`](docs/history/crates/).

## Conformance

A divergence between Rust and the Ruby reference — or between Rust and the
`xz`/`zstd`/`7zz` CLI oracles — is a release blocker. CI runs:

- **Differential** (`tests/differential`): every codec against the Ruby
  reference on shared fixtures, both decode and encode directions.
- **Determinism** (`tests/determinism`): archive creation byte-stability.
- **Property + fuzz**: malformed-input safety across all decoders
  (including the extraction-security corpus in `tests/security`).
- **Downstream**: the LimniFS consumer's suite runs against every PR.
- **Performance**: the codec sweep board gates regressions per codec/level.

## Contributing, security and scope

- [Contributing](CONTRIBUTING.md)
- [Security policy](SECURITY.md)
- [Security advisories and CVD runbook](docs/security-advisories.md)
- [Security assurance: SBOMs, provenance, Scorecard and OSS-Fuzz](docs/security-assurance.md)
- [Code of conduct](CODE_OF_CONDUCT.md)
- [2027 scope decisions and boundaries](docs/2027-scope-boundaries.md)

## License

MIT OR Apache-2.0. The Ruby ports inherit Ribose Inc.'s MIT headers; see
[`LICENSE-NOTICE.md`](LICENSE-NOTICE.md) for attribution.
