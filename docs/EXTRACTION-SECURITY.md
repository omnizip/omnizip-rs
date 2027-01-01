# Extraction security policy

The extraction boundary lives in `omnizip::archive_core::security`
(`SecurityPolicy`, `PathCollisionTracker`, `ExtractionBudget`) and is
enforced by both `ArchiveReader::extract_to` / `extract_parallel` and the
recursive `omnizip::extraction` walker. Formats do not re-implement
guards.

## Default limits (`SecurityPolicy::default`)

| Knob | Default | Behavior |
| --- | --- | --- |
| `max_entry_count` | `Some(100_000)` | Maximum entries across one extraction operation (cumulative across nested archives when one `ExtractionBudget` is shared). |
| `max_entry_size` | `Some(2 GiB)` | Maximum decompressed size of a single entry. |
| `max_total_size` | `Some(4 GiB)` | Cumulative decompressed bytes across the extraction (now enforced cumulatively, not merely per entry). |
| `max_ratio` | `Some(1000)` | Maximum `decompressed / archive_input` ratio. |
| `ratio_grace_bytes` | `1 MiB` | Decompressed-byte floor below which `max_ratio` is not enforced, so tiny highly-compressible archives do not false-positive. |
| `allow_duplicate_paths` | `false` | Duplicate sanitized entry paths are rejected. |
| `allow_case_collisions` | `false` | Paths that collide only under Unicode lowercase folding (`README`/`readme`) are rejected. |
| `allow_traversal` | `false` | `..` in entry names is rejected. |
| `allow_absolute_paths` | `false` | Leading `/`, drive letters and UNC paths are rejected. |
| `allow_symlink_escape` | `false` | Symlink targets escaping the output tree and writes through symlink ancestors are rejected. |

Every guard is an explicit opt-out field. Setting a limit to `None`
disables it.

### Entry-name and collision pre-pass

`extract_to` and `extract_parallel` run a pre-pass before any filesystem
write: the entry count is charged, every name is sanitized, and
duplicates/case collisions are rejected with `ArchiveError::Security`.
`ParallelReader` workers run behind the same path with an atomic
`ExtractionBudget`, so cumulative size accounting is shared across
threads.

### Shared budget across nested archives

`ExtractionBudget` (atomic counters, `&self` methods) tracks entries,
decompressed bytes, and ratio input. The recursive walker creates one
budget per top-level archive and passes it through every nesting level;
a security-policy violation (`ArchiveError::Security`) inside a nested
archive aborts the extraction instead of being swallowed by the
leaf-fallback rescue rule. `extract_recursive_with_policy` and
`extract_once_with_policy` expose the policy-aware entry points.

The walker also bounds gzip decompression (streaming `Read::take` at the
remaining budget) and xz decompression (`xz_decompress_with_limit`,
which rejects over-budget LZMA2 chunks from their declared sizes before
decoding them).

## Streaming extraction to a directory (`extraction::extract_to_dir`)

`omnizip::extraction` exposes a file-path, bounded-memory streaming
extractor for TAR, TAR.GZ (`.tgz`), single-file gzip, and ZIP archives:

- `extract_to_dir(archive, output_dir) -> Result<StreamExtractStats>`
- `extract_to_dir_with_policy(archive, output_dir, &SecurityPolicy)`
- `extract_to_dir_with_options(archive, output_dir, &StreamExtractOptions)`

`StreamExtractOptions` carries the `SecurityPolicy`, a cooperative
`Arc<AtomicBool>` cancellation flag (`Error::Cancelled`), and the entry
copy `buffer_size` (default 64 KiB). `StreamExtractStats` reports the
detected `StreamFormat` plus entry/file/directory/symlink/hard-link/
skipped counts and bytes written. `output_dir` is created when missing
and existing files are overwritten, matching
`ArchiveReader::extract_to`.

### Memory contract

TAR, TAR.GZ and ZIP STORE/DEFLATE entries stream without materializing
the archive or whole entries:

- Entry bodies are copied with a single fixed `buffer_size` buffer
  (default 64 KiB) to the destination file.
- TAR reads through `TarStreamReader` (8 KiB input buffer, 512-byte
  header), with GNU long-name/long-link, pax extended, and GNU sparse
  extension metadata bodies capped at `MAX_TAR_METADATA_BYTES` (1 MiB)
  before they are read. TAR.GZ wraps the file in `gzip_reader`;
  compressed reads are capped at 1 KiB per decoder call so one deflate
  block's expansion cannot grow without bound.
- ZIP parses the central directory through `ZipStreamReader` (metadata
  in memory, bounded by the archive and `max_entry_count`) and copies
  each entry through `ZipEntryStream` (fixed 16 KiB deflate input
  chunk whose worst-case expansion is bounded by DEFLATE's ratio and
  independent of entry size). STORE and DEFLATE entries stream
  incrementally.
- ZIP entries using other methods, or encrypted entries, fall back to
  `ZipEntryStream`'s buffered decode: bounded by the policy's
  `max_entry_size` but held wholly in memory. Set `max_entry_size` to
  your memory budget when those entries are expected.
- Gzip payloads are treated as TAR when the decompressed prefix carries
  a TAR signature or the file name ends `.tar.gz`/`.tgz`; otherwise the
  decoded member is written to a single file named after the archive
  without its last extension. Extraction is single-level: nested
  archives stay as leaf files.

### Enforcement parity with `extract_to`

- Entry count is charged against `ExtractionBudget` per entry (TAR) or
  validated at parse time (ZIP) against `max_entry_count`.
- Entry names are sanitized: traversal (`..`), absolute paths, drive
  letters and UNC names are rejected according to `SecurityPolicy`.
- Duplicate and case-folded colliding paths are rejected through
  `PathCollisionTracker` before a second path is written.
- Declared per-entry sizes are checked before creating a file, and
  actual streamed bytes are charged chunk-by-chunk against the shared
  `ExtractionBudget` (remaining per-entry cap, cumulative total, and
  `max_ratio` with its grace floor). A ZIP header that lies about its
  declared size is still stopped by the bounded decoder/output limit.
  For TAR, TAR.GZ and gzip the ratio denominator is the archive file
  size on disk; ZIP reuses `ZipStreamReader`'s declared compressed-total
  accounting.
- Symlinks are validated with `validate_symlink_target`; writes through
  a previously extracted symlink ancestor are rejected
  (`ensure_no_symlink_ancestor`), and symlink creation requires unix.
  Info-ZIP symlink targets stored in the entry body are read with a
  64 KiB cap (`MAX_SYMLINK_TARGET_BYTES`).
- Hard links are deferred until after the entry pass (targets may appear
  later in the archive), matching `extract_to`.
- Root-denoting entries (`./`, `.`) are skipped and counted in
  `stats.skipped`.
- A mid-entry failure (budget breach, cancellation, I/O error) removes
  the partially written destination file.

Violations are reported as `Error::Archive(ArchiveError::Security(_))`;
ZIP stream-limit violations that `ZipEntryStream` surfaces as I/O
errors are mapped back to `ArchiveError::Security` (policy) or
`ArchiveError::InvalidArchive` (checksum/truncation/decoder errors).

The dirfd TOCTOU note below applies to the streaming writer as well;
all lexical, collision, symlink-target/ancestor and budget guards are
the same safe-Rust boundary.

## dirfd-relative no-follow writes: accepted-risk decision

`extract_to` rejects symlink ancestors with a pre-write
`symlink_metadata` walk of every path component (`ensure_no_symlink_ancestor`,
including the final component) before calling `std::fs::create_dir_all` /
`std::fs::write`. This leaves a TOCTOU window between the check and the
write.

The project accepts this residual risk rather than adding dirfd-relative
no-follow writes (`openat`/`openat2` with `O_NOFOLLOW`/`RESOLVE_BENEATH`)
for now. The decision is recorded permanently here:

- The workspace is `#![forbid(unsafe_code)]`, and `std` exposes no
  `*at`/dirfd APIs; `std::os::unix::fs::OpenOptionsExt` can set
  `O_NOFOLLOW` only through a numeric flag via libc constants, and
  `rustix`/`cap-std` would add a new runtime dependency to the library.
- Closing the race completely needs a capability-style descriptor walk
  (open root once, open each component with `O_NOFOLLOW | O_DIRECTORY`,
  create the final file with `O_CREAT | O_EXCL | O_NOFOLLOW` relative to
  the parent descriptor), which is a dependency/requirements decision.
- The accepted boundary: callers extracting untrusted archives should
  extract into a fresh directory that has no concurrent writers. All
  lexical, path-collision, symlink-target, size, ratio, entry-count and
  shared-budget checks remain enforced in safe Rust. Revisit this
  decision only if an owner-approved dependency or a safe-Rust dirfd
  abstraction becomes available; cross-platform parity (including
  Windows) would also need a separate design.

## FFI

`ozip_arch_extract_to` uses the hardened defaults automatically.
`ozip_arch_set_extract_policy` (with the `#[repr(C)] OzipExtractPolicy`
struct) lets bindings override the limits and opt-out flags per
`ArchHandle`; negative optional limits disable that guard.
