# ZIP packages (IDML / EPUB): deterministic writing and bounded reading

This document is the contract for creating IDML and EPUB (OCF) ZIP
packages and for reading untrusted ZIP packages with explicit limits.
It is the API Arrolio consumes directly from
`omnizip::zip::{ZipReader, ZipWriter, ZipStreamReader}` — no wrapper
module and no hand-rolled ZIP framing is required.

Issue: omnizip/omnizip-rs#1070.

## Quick start (Arrolio)

```rust
use omnizip::archive_core::security::SecurityPolicy;
use omnizip::zip::{ZipMethod, ZipReader, ZipStreamReader, ZipWriter};

// ---- write an EPUB package (deterministic, mimetype stored first) ----
let mut w = ZipWriter::package();
w.add_epub_mimetype()?;                                   // "mimetype", STORED, first
w.add_package_file("META-INF/container.xml", container_xml)?;
w.add_package_file("OEBPS/content.opf", content_opf)?;
w.add_package_file_with_method("OEBPS/cover.png", png_bytes, ZipMethod::Store)?;
let epub_bytes: Vec<u8> = w.finish_bytes()?;

// ---- write an IDML package ----
let mut w = ZipWriter::package();
w.add_idml_mimetype()?;                                   // "mimetype", STORED, first
w.add_package_file("META-INF/container.xml", container_xml)?;
w.add_package_file("designmap.xml", designmap_xml)?;
w.add_package_file("Stories/Story_ub1.xml", story_xml)?;
let idml_bytes: Vec<u8> = w.finish_bytes()?;

// ---- read an untrusted package with bounded reads ----
let policy = SecurityPolicy::default(); // see limits table below
let mut reader = ZipReader::from_bytes_with_policy(&bytes, &policy)?;
for entry in reader.entries()? {
    println!("{} ({} bytes)", entry.name, entry.size.unwrap_or(0));
}
let mimetype = reader.read_entry(0)?; // capped by the policy budget

// Streaming reader: central directory parsed lazily, entries streamed
// with bounded memory and chunk-by-chunk budget enforcement.
let mut stream = ZipStreamReader::new_with_policy(std::io::Cursor::new(&bytes), &policy)?;
let mut first = Vec::new();
std::io::Read::read_to_end(&mut stream.open_entry(0)?, &mut first)?;
```

For large packages a tighter policy is usually appropriate:

```rust
let policy = SecurityPolicy {
    max_entry_count: Some(4_096),
    max_entry_size: Some(64 << 20),   // 64 MiB per part
    max_total_size: Some(256 << 20),  // 256 MiB per package
    ..SecurityPolicy::default()
};
```

The legacy constructors (`ZipReader::from_bytes`, `ZipReader::open`,
`ZipStreamReader::new`, `ZipStreamReader::open`) keep their permissive
behavior; the policy-bearing constructors and `set_policy` are the
bounded-read entry points.

## Deterministic package writer

`ZipWriter::package()` starts a deterministic package writer. For the
same sequence of calls it produces byte-identical output across runs,
machines, and Rust versions — independent of wall clock,
`SOURCE_DATE_EPOCH`, locale, and filesystem metadata.

### Guaranteed metadata

| Field | Package-mode value |
|---|---|
| DOS time | `0` (00:00:00) |
| DOS date | `0x21` (1980-01-01) |
| Unix mode (regular files) | `0o644` → external attrs `0o644 << 16` |
| Unix mode (directories) | `0o755 << 16 \| 0x10` (DOS directory bit) |
| Symlink attrs | `0o120777 << 16` |
| Entry order | strict insertion order (local headers and central directory) |
| Data descriptor (flag bit 3) | never emitted |
| Local extra fields | only ZIP64 (sizes ≥ 4 GiB) / WinZip AES 0x9901; never on `mimetype` |
| Flags | `0x0800` (UTF-8 name); `mimetype` is unencrypted and has no extra field |
| Default method | Deflate (`ZipMethod::Deflate`), overridable per writer or per entry |

These values are fixed regardless of the `WriteOptions` / `NewEntry`
metadata passed to the generic `ArchiveWriter` methods
(`add_file`, `add_directory`, …), so package output cannot drift with
caller metadata or the environment. The compression codecs themselves
are deterministic, so repeated builds are byte-identical (asserted in
`omnizip/tests/zip_packages.rs`).

### Mimetype rule (OCF / IDML)

EPUB 3 (OCF) and IDML both require the first ZIP entry to be a file
named `mimetype`, stored uncompressed, with the exact media-type bytes
and no extra field:

| Package | Media type constant | Bytes | Size |
|---|---|---|---|
| EPUB | `zip::EPUB_MIMETYPE` | `application/epub+zip` | 20 |
| IDML | `zip::IDML_MIMETYPE` | `application/vnd.adobe.indesign-idml-package` | 43 |

The first local header produced for `mimetype` is:

- signature `PK\x03\x04`, version needed 20, flags `0x0800` (no data
  descriptor), method `0` (stored),
- DOS time `0`, DOS date `0x21`,
- CRC-32 of the media-type bytes,
- compressed size = uncompressed size = 20 (EPUB) or 43 (IDML),
- name length 8 (`mimetype`), extra length 0.

### Package API

```rust
impl ZipWriter {
    pub fn package() -> Self;
    pub fn is_package(&self) -> bool;

    // Mimetype helpers (must be the first entry):
    pub fn add_mimetype(&mut self, media_type: &str) -> Result<(), ArchiveError>;
    pub fn add_epub_mimetype(&mut self) -> Result<(), ArchiveError>;
    pub fn add_idml_mimetype(&mut self) -> Result<(), ArchiveError>;

    // Package file entries (direct name + bytes, no archive_core types needed):
    pub fn add_package_file(&mut self, name: &str, data: &[u8]) -> Result<(), ArchiveError>;
    pub fn add_package_file_with_method(
        &mut self, name: &str, data: &[u8], method: ZipMethod,
    ) -> Result<(), ArchiveError>;
}
```

`with_method` changes the default method for the whole writer;
`with_entry_method(name, method)` overrides one name; and
`add_package_file_with_method` overrides one entry directly.

### Package validation (errors)

Package mode rejects, with `ArchiveError::InvalidArchive` (or
`ArchiveError::Security` for unsafe names):

- a `mimetype` entry that is not the first entry (`"package mimetype
  must be the first entry"`),
- a `mimetype` entry not stored uncompressed (`"package mimetype must
  be stored uncompressed (method 0), got method N"`),
- a `mimetype` entry encrypted (`"package mimetype must not be
  encrypted"`),
- a `mimetype` body that is empty or not visible ASCII with no
  whitespace/newline (`"package mimetype must be visible ASCII with no
  whitespace or newline"`),
- duplicate entry names (`"duplicate package entry '...'"`),
- entry names that are empty, absolute, drive-letter, UNC, or contain
  `..` traversal (delegated to `SecurityPolicy::validate_entry`),
- a `mimetype` entry added as a directory/symlink.

`finish` re-checks the stored-first/unencrypted mimetype invariant
before emitting the central directory.

Non-package writers (`ZipWriter::new()`) are unchanged and remain
permissive; existing callers are unaffected.

## Bounded reader contract

Both readers apply the shared
`archive_core::security::SecurityPolicy`. Entry points:

| Reader | Bounded constructor | Policy setter |
|---|---|---|
| `ZipReader` (in-memory bytes) | `from_bytes_with_policy(&bytes, &policy)`, `open_with_policy(path, &policy)` | `set_policy(&policy)` |
| `ZipStreamReader<R: Read + Seek>` | `new_with_policy(reader, &policy)`, `open_with_policy(path, &policy)` | `set_policy(&policy)` |

`set_policy` validates the already-parsed entry list and resets the
cumulative read budget.

### Default limits (`SecurityPolicy::default()`)

| Cap | Default | Enforced at |
|---|---|---|
| `max_entry_count` | 100,000 | parse time, before the central directory is read (`ZipStreamReader`) / before allocating the entry list |
| `max_entry_size` | 2 GiB (`1 << 31`) | declared size at parse; actual compressed-decode cap at read |
| `max_total_size` | 4 GiB (`1 << 32`) | declared total at parse; cumulative actual output per reader |
| `max_ratio` | 1000:1 | declared ratio at parse; cumulative ratio against compressed input at read |
| `ratio_grace_bytes` | 1 MiB (`1 << 20`) | ratio is not enforced below this floor |
| `allow_traversal` | `false` | parse-time name sanitization |
| `allow_absolute_paths` | `false` | parse-time name sanitization (also rejects drive letters and UNC roots) |
| `allow_duplicate_paths` | `false` | parse-time path collision tracker |
| `allow_case_collisions` | `false` | parse-time path collision tracker |

Each field is `Option<u64>`: `None` disables that cap explicitly.

### Parse/open-time enforcement

At open, the policy validates every entry before any entry data is
decoded:

1. `check_entry_count(entries.len())` — `ArchiveError::Security`
   `"archive has N entries, over the M-entry limit"`.
2. Every entry name through `SecurityPolicy::sanitize_entry` —
   traversal, absolute paths, drive letters, UNC roots, and empty names
   are rejected with `ArchiveError::Security`.
3. `PathCollisionTracker::register` — duplicate paths
   (`"duplicate entry path: ..."`) and case-folded collisions
   (`"entry path case collision: ..."`).
4. `check_decompression_budget(declared_size, entry)` per entry —
   per-entry cap, single-entry archive cap, and per-entry ratio against
   the recorded compressed size.
5. Declared total uncompressed size against `max_total_size`
   (`"... over the N-byte total limit"`), and archive-level
   `check_ratio(total_declared, total_compressed)`.

`ZipStreamReader` additionally validates the central directory's
structure **before allocating its buffer**:

- every central-directory record is at least 46 bytes, so
  `n_total > cd_len / 46` is rejected (`InvalidArchive`),
- every record is at most 196,651 bytes (46 + three `u16`-length
  fields), so `cd_len > n_total * 196651` is rejected,
- `cd_start + cd_len <= archive_len`,
- the policy's `max_entry_count` is checked against the EOCD/ZIP64
  count before the directory buffer is allocated.

Together with the `parse_central_directory` count check these prevent a
tiny archive from requesting a huge entries `Vec` or directory buffer.

### Read-time enforcement

For every entry read (`read_entry`, `open_entry`, streaming `Read`):

- The effective limit is `ExtractionBudget::remaining_stream_limit`
  = min(`max_entry_size`, remaining `max_total_size`, ratio allowance
  `max(grace, input * max_ratio) - produced`).
- Declared uncompressed size above the remaining limit is rejected
  before decoding with `ArchiveError::Security`:
  `"entry '...' declares N uncompressed bytes, over the M-byte read limit"`.
- Compressed payloads are bounded before allocation:
  `compressed_size > 2 * limit + 1 MiB` is rejected with
  `ArchiveError::Security` (`"... compressed data (...) exceeds the
  N-byte read limit"`). This also bounds decryption buffers (WinZip AES
  / ZipCrypto) and the streaming `read_entry` buffer.
- `ZipStreamReader::read_local_info` rejects headers whose
  `data_start + compressed_size` runs past the end of the source
  (`InvalidArchive`, `"entry '...' data runs past end of archive"`),
  so the compressed buffer is bounded by the real archive length.
- Actual decompressed output is bounded **inside the decoders** — a
  header that lies about its size cannot allocate past the cap:

| Method | Bounded decode path |
|---|---|
| STORE (0) | raw length checked against the limit |
| DEFLATE (8) | `libdeflate::inflate::inflate_with_limit` — cap checked on stored blocks, literals and matches |
| DEFLATE64 (9) | `Deflate64Codec::decompress_with_limit` — wire and legacy-container paths bounded |
| BZIP2 (12) | `bzip2::decompress_framed_with_limit` — checked per block before append |
| LZMA (14) | declared size checked ≤ limit; `Lzma1Decoder::decode` stops at the declared size |
| XZ (95) | `lzma::xz_decompress_with_limit` |
| PPMD (98) | declared size ≤ limit; model arena capped at 64 MiB under bounded reads |
| LZFSE (99 IPA) | `lzfse::decompress_with_limit` |
| ZSTD (93/20) | `zstd::decompress_with_limit` — per-block check and clamped reserve |

- Successful output is charged to the reader's shared
  `ExtractionBudget` against `max_total_size` and `max_ratio`; a second
  entry read sees the reduced remaining allowance. Streaming
  `ZipEntryStream` charges each produced chunk as it is read and stops
  at the per-entry limit with
  `io::ErrorKind::InvalidData`
  `"entry '...' decompresses past the N-byte read limit"`.
  (Symlink target resolution inside `entries()` is bounded by the
  per-entry cap but does not consume the read budget.)
- Limit breaches surface as `ArchiveError::Security` with the limit in
  the message (e.g. `"DEFLATE: output exceeds the 4096-byte limit"`).
  Structural corruption remains `ArchiveError::InvalidArchive` /
  `ArchiveError::Checksum` with the historic messages.

### Streaming memory guarantees

- `ZipStreamReader::new` reads only a 22 + 65535-byte EOCD window and
  the central directory (bounded as above); entry payloads are never
  loaded up front.
- `read_entry` allocates at most the compressed payload size, which is
  bounded by both the archive length and the policy's compressed cap.
- `open_entry` streams STORE entries directly and DEFLATE entries in
  16 KiB compressed chunks through the 32 KiB-window raw DEFLATE
  streaming decoder; it never preallocates the declared uncompressed
  size. Other methods (and encrypted entries) decode through
  `read_entry` under the same bounded decoder.
- No decoder allocates proportional to the declared uncompressed size
  before the output cap is applied (DEFLATE's hint is clamped, ZSTD's
  reserve is clamped, PPMd's arena is capped, LZMA verifies against the
  declared size as it decodes).

## Interop verification

`omnizip/tests/zip_packages.rs` builds EPUB and IDML packages with the
public API and:

- asserts the raw local header of entry 0 (`mimetype`, method 0,
  extra length 0, no data-descriptor flag, exact sizes/bytes),
- asserts entry order, per-entry methods, fixed timestamps/attrs, and
  double-create byte equality,
- round-trips through `ZipReader`, `ZipStreamReader::read_entry`, and
  `ZipStreamReader::open_entry`,
- verifies the packages with Python `zipfile` (`infolist`,
  `compress_type`, `extra == b""`, `testzip() == None`, first entry
  properties, flag bits) and `unzip -t` when those tools are installed,
- exercises bounded-read rejection: entry count, duplicates, traversal,
  absolute paths, declared per-entry/total/ratio caps, lying-header
  DEFLATE bombs (in-memory and streaming), shared cumulative budgets,
  and lying compressed sizes / central-directory counts that must fail
  before large allocations.
