//! Bounded-memory streaming extraction from an archive file to a
//! directory.
//!
//! Supported inputs are TAR, TAR.GZ (and `.tgz`), single-file gzip, and
//! ZIP archives read from a file path. TAR and TAR.GZ stream through
//! [`TarStreamReader`](crate::tar::TarStreamReader) (wrapped in
//! [`gzip_reader`](crate::archive_core::formats::gzip::gzip_reader) for
//! the gzip layer); ZIP streams entry bodies through
//! [`ZipStreamReader`](crate::zip::ZipStreamReader) and
//! [`ZipEntryStream`](crate::zip::ZipEntryStream). Entry bodies are
//! copied through a fixed-size buffer to files under the output
//! directory under the shared [`SecurityPolicy`] / [`ExtractionBudget`]
//! / [`PathCollisionTracker`] boundary.
//!
//! # Memory contract
//!
//! For TAR, TAR.GZ and ZIP STORE/DEFLATE entries the working set is
//! independent of archive and entry size:
//!
//! - one entry copy buffer of `buffer_size` bytes (default 64 KiB),
//! - the TAR streaming reader's 8 KiB input buffer and 512-byte header,
//!   with metadata bodies (GNU long-name/long-link, pax extended,
//!   GNU sparse extension chains) capped at
//!   [`MAX_TAR_METADATA_BYTES`] (1 MiB),
//! - for gzip, the decoder's 32 KiB input chunk, bounded further by a
//!   1 KiB cap on compressed reads so a single deflate block's
//!   expansion cannot grow without bound,
//! - for ZIP, the parsed central-directory metadata (bounded by the
//!   archive and `max_entry_count`) plus the streaming deflate
//!   decoder's fixed 16 KiB input chunk (its worst-case expansion is
//!   bounded by DEFLATE's ratio and independent of entry size).
//!
//! ZIP entries using methods other than STORE/DEFLATE (and encrypted
//! entries) are decoded by [`ZipEntryStream`](crate::zip::ZipEntryStream)'s
//! buffered fallback, which is bounded by the policy's per-entry cap
//! but does hold the whole decoded entry in memory; choose
//! `max_entry_size` accordingly when those methods are expected.
//!
//! # Security boundary
//!
//! The same policy guards as `ArchiveReader::extract_to`: entry-count
//! cap, traversal / absolute / drive-letter / UNC rejection, duplicate
//! and case-folded path collisions, declared and streamed per-entry /
//! total-size / ratio limits, symlink-target validation, symlink
//! ancestor rejection, and hard links deferred until after the entry
//! pass. Violations surface as
//! [`Error::Archive(ArchiveError::Security)`](crate::archive_core::ArchiveError::Security).
//! Partial destination files are removed when a body fails mid-stream
//! (budget breach, cancellation, or I/O error).
//!
//! Extraction is single-level: nested archives stay as leaf files (the
//! recursive walker lives in [`crate::extraction::extract_recursive`]).

use crate::archive_core::ensure_no_symlink_ancestor;
use crate::archive_core::formats::gzip::gzip_reader;
use crate::archive_core::security::{ExtractionBudget, PathCollisionTracker, SecurityPolicy};
use crate::archive_core::{ArchiveEntry, ArchiveError, EntryKind};
use crate::extraction::detect_bytes;
use crate::extraction::error::{Error, Result};
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Default entry copy-buffer size for streaming extraction: 64 KiB.
pub const DEFAULT_STREAM_BUFFER_SIZE: usize = 64 * 1024;

/// Largest symlink target (in bytes) read from a ZIP entry body under
/// the Info-ZIP convention before extraction aborts.
pub const MAX_SYMLINK_TARGET_BYTES: u64 = 64 * 1024;

/// Cap on TAR metadata bodies consumed while advancing entries: GNU
/// long-name/long-link headers, pax extended headers, and GNU sparse
/// extension-header chains. Metadata declaring more than this is
/// rejected before it is read.
pub const MAX_TAR_METADATA_BYTES: u64 = 1024 * 1024;

/// Compressed-input chunk cap for gzip decoding: bounds how much
/// decompressed output a single streaming-decoder call can buffer
/// (DEFLATE's 1032:1 maximum ratio caps one chunk at roughly 1 MiB).
const GZIP_INPUT_CHUNK: usize = 1024;

/// Detected archive format of a streaming extraction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamFormat {
    /// Uncompressed TAR archive.
    Tar,
    /// Gzip-compressed TAR archive (also `.tgz`).
    TarGz,
    /// Single-file gzip member (no inner TAR).
    Gzip,
    /// ZIP archive.
    Zip,
}

/// Options controlling [`extract_to_dir_with_options`].
#[derive(Clone, Debug)]
pub struct StreamExtractOptions {
    /// Security policy enforced at every step (same defaults as
    /// [`SecurityPolicy::default`]).
    pub policy: SecurityPolicy,
    /// Cooperative cancellation flag, checked between reads. When set,
    /// extraction stops with [`Error::Cancelled`] and removes any
    /// partially written file.
    pub cancel: Option<Arc<AtomicBool>>,
    /// Size in bytes of the fixed copy buffer (default
    /// [`DEFAULT_STREAM_BUFFER_SIZE`], clamped to at least 1).
    pub buffer_size: usize,
}

impl Default for StreamExtractOptions {
    fn default() -> Self {
        Self {
            policy: SecurityPolicy::default(),
            cancel: None,
            buffer_size: DEFAULT_STREAM_BUFFER_SIZE,
        }
    }
}

impl StreamExtractOptions {
    /// Default options: default policy, no cancellation, 64 KiB buffer.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Replace the security policy.
    #[must_use]
    pub fn with_policy(mut self, policy: SecurityPolicy) -> Self {
        self.policy = policy;
        self
    }

    /// Attach a cooperative cancellation flag.
    #[must_use]
    pub fn with_cancel(mut self, cancel: Arc<AtomicBool>) -> Self {
        self.cancel = Some(cancel);
        self
    }

    /// Set the entry copy-buffer size in bytes (clamped to at least 1).
    #[must_use]
    pub fn with_buffer_size(mut self, buffer_size: usize) -> Self {
        self.buffer_size = buffer_size.max(1);
        self
    }
}

/// Summary of one successful streaming extraction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StreamExtractStats {
    /// Detected archive format.
    pub format: StreamFormat,
    /// Archive entries (or the single decoded gzip member) processed,
    /// including files, directories, links and root-denoting entries.
    pub entries: u64,
    /// Regular files written.
    pub files: u64,
    /// Directories created.
    pub directories: u64,
    /// Symlinks created.
    pub symlinks: u64,
    /// Hard links created (deferred until after the entry pass).
    pub hard_links: u64,
    /// Root-denoting entries (for example `./`) skipped.
    pub skipped: u64,
    /// Decompressed bytes written to regular files.
    pub bytes_written: u64,
}

impl StreamExtractStats {
    fn new(format: StreamFormat) -> Self {
        Self {
            format,
            entries: 0,
            files: 0,
            directories: 0,
            symlinks: 0,
            hard_links: 0,
            skipped: 0,
            bytes_written: 0,
        }
    }
}

/// Extract `archive` into `output_dir` with the default policy,
/// streaming TAR, TAR.GZ, single-file gzip, and ZIP archives from the
/// file path without loading the archive or its entries into memory.
///
/// `output_dir` is created when missing and existing files are
/// overwritten, matching `ArchiveReader::extract_to`.
///
/// # Errors
///
/// [`Error::UnknownArchive`] for unrecognized inputs,
/// [`Error::Archive`] for archive structure or security-policy
/// violations, and [`Error::Io`] for source I/O errors. Destination
/// I/O errors surface as [`Error::Archive`] with an
/// [`ArchiveError::Io`] payload.
pub fn extract_to_dir(
    archive: impl AsRef<Path>,
    output_dir: impl AsRef<Path>,
) -> Result<StreamExtractStats> {
    extract_to_dir_with_options(archive, output_dir, &StreamExtractOptions::default())
}

/// [`extract_to_dir`] under an explicit [`SecurityPolicy`].
///
/// # Errors
///
/// As [`extract_to_dir`].
pub fn extract_to_dir_with_policy(
    archive: impl AsRef<Path>,
    output_dir: impl AsRef<Path>,
    policy: &SecurityPolicy,
) -> Result<StreamExtractStats> {
    let options = StreamExtractOptions {
        policy: policy.clone(),
        ..StreamExtractOptions::default()
    };
    extract_to_dir_with_options(archive, output_dir, &options)
}

/// [`extract_to_dir`] with full options (policy, cancellation, buffer
/// size).
///
/// # Errors
///
/// As [`extract_to_dir`], plus [`Error::Cancelled`] when the
/// cancellation flag is observed.
pub fn extract_to_dir_with_options(
    archive: impl AsRef<Path>,
    output_dir: impl AsRef<Path>,
    options: &StreamExtractOptions,
) -> Result<StreamExtractStats> {
    let archive = archive.as_ref();
    let output_dir = output_dir.as_ref();
    check_cancel(options.cancel.as_deref())?;
    let detected = detect_input(archive)?;
    std::fs::create_dir_all(output_dir).map_err(|e| ArchiveError::io("mkdir", output_dir, e))?;
    let input_len = std::fs::metadata(archive)
        .map_err(|e| ArchiveError::io("metadata", archive, e))?
        .len();
    let buffer_size = options.buffer_size.max(1);
    match detected {
        Detected::Tar => {
            let file = File::open(archive).map_err(|e| ArchiveError::io("open", archive, e))?;
            extract_tar_reader(
                file,
                output_dir,
                StreamFormat::Tar,
                input_len,
                buffer_size,
                options,
            )
        }
        Detected::Zip => extract_zip(archive, output_dir, buffer_size, options),
        Detected::Gzip => extract_gzip(
            archive,
            output_dir,
            &source_basename(archive),
            input_len,
            buffer_size,
            options,
        ),
    }
}

enum Detected {
    Tar,
    Gzip,
    Zip,
}

fn check_cancel(cancel: Option<&AtomicBool>) -> Result<()> {
    if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        return Err(Error::Cancelled);
    }
    Ok(())
}

fn source_basename(path: &Path) -> String {
    path.file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("archive")
        .to_string()
}

fn read_up_to<R: Read>(reader: &mut R, buf: &mut [u8]) -> Result<usize> {
    let mut filled = 0usize;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(Error::Io(e)),
        }
    }
    Ok(filled)
}

fn is_zip_magic(bytes: &[u8]) -> bool {
    bytes.len() >= 4
        && bytes[0] == b'P'
        && bytes[1] == b'K'
        && matches!(&bytes[2..4], [0x03, 0x04] | [0x05, 0x06] | [0x07, 0x08])
}

fn detect_input(path: &Path) -> Result<Detected> {
    let mut file = File::open(path).map_err(|e| ArchiveError::io("open", path, e))?;
    let mut probe = [0u8; 512];
    let n = read_up_to(&mut file, &mut probe)?;
    let head = &probe[..n];
    if head.len() >= 2 && head[0] == 0x1F && head[1] == 0x8B {
        return Ok(Detected::Gzip);
    }
    if is_zip_magic(head) {
        return Ok(Detected::Zip);
    }
    if detect_bytes(head) == Some("tar") {
        return Ok(Detected::Tar);
    }
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase);
    match extension.as_deref() {
        Some("tar") => Ok(Detected::Tar),
        Some("zip" | "epub" | "idml" | "jar") => Ok(Detected::Zip),
        _ => Err(Error::UnknownArchive {
            path: path.display().to_string(),
        }),
    }
}

// ---- TAR / TAR.GZ / gzip ------------------------------------------------

/// `Read` wrapper returning at most `cap` bytes per call. The gzip
/// `DecoderReader` reads in fixed 32 KiB chunk requests; capping each
/// underlying read bounds the decompressed output a single decoder
/// call may buffer.
struct ChunkCapReader<R> {
    inner: R,
    cap: usize,
}

impl<R: Read> ChunkCapReader<R> {
    fn new(inner: R, cap: usize) -> Self {
        Self {
            inner,
            cap: cap.max(1),
        }
    }
}

impl<R: Read> Read for ChunkCapReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let want = buf.len().min(self.cap);
        self.inner.read(&mut buf[..want])
    }
}

/// Decompressed stream with a pre-read prefix, used to sniff whether a
/// gzip payload is a TAR archive without buffering the payload.
struct PrefixReader<R: Read> {
    inner: R,
    prefix: Vec<u8>,
    pos: usize,
}

impl<R: Read> PrefixReader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            prefix: Vec::new(),
            pos: 0,
        }
    }

    fn fill_prefix(&mut self, max: usize) -> Result<()> {
        let mut chunk = [0u8; 512];
        while self.prefix.len() < max {
            let want = (max - self.prefix.len()).min(chunk.len());
            let n = self.inner.read(&mut chunk[..want]).map_err(Error::Io)?;
            if n == 0 {
                break;
            }
            self.prefix.extend_from_slice(&chunk[..n]);
        }
        Ok(())
    }

    fn prefix(&self) -> &[u8] {
        &self.prefix
    }
}

impl<R: Read> Read for PrefixReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos < self.prefix.len() {
            let n = (self.prefix.len() - self.pos).min(buf.len());
            buf[..n].copy_from_slice(&self.prefix[self.pos..self.pos + n]);
            self.pos += n;
            return Ok(n);
        }
        self.inner.read(buf)
    }
}

fn gzip_name_is_tar(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".tar.gz") {
        return true;
    }
    Path::new(&lower)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("tgz"))
}

fn gzip_output_name(name: &str) -> String {
    match name.rsplit_once('.') {
        Some((base, _)) if !base.is_empty() => base.to_string(),
        _ => name.to_string(),
    }
}

fn extract_gzip(
    archive: &Path,
    output_dir: &Path,
    source_name: &str,
    input_len: u64,
    buffer_size: usize,
    options: &StreamExtractOptions,
) -> Result<StreamExtractStats> {
    let file = File::open(archive).map_err(|e| ArchiveError::io("open", archive, e))?;
    let capped = ChunkCapReader::new(file, GZIP_INPUT_CHUNK);
    let decoder = gzip_reader(capped);
    let mut chain = PrefixReader::new(decoder);
    chain.fill_prefix(512)?;
    let tar_payload = detect_bytes(chain.prefix()) == Some("tar") || gzip_name_is_tar(source_name);
    if tar_payload {
        return extract_tar_reader(
            chain,
            output_dir,
            StreamFormat::TarGz,
            input_len,
            buffer_size,
            options,
        );
    }
    extract_gzip_single(
        chain,
        output_dir,
        source_name,
        input_len,
        buffer_size,
        options,
    )
}

fn extract_gzip_single<R: Read>(
    mut reader: R,
    output_dir: &Path,
    source_name: &str,
    input_len: u64,
    buffer_size: usize,
    options: &StreamExtractOptions,
) -> Result<StreamExtractStats> {
    let policy = &options.policy;
    let cancel = options.cancel.as_deref();
    let out_name = gzip_output_name(source_name);
    let safe = policy.validate_entry(&out_name)?;
    let mut stats = StreamExtractStats::new(StreamFormat::Gzip);
    stats.entries = 1;
    let budget = ExtractionBudget::new();
    budget.set_input_bytes(input_len);
    budget.charge_entries(policy, 1)?;
    let mut tracker = PathCollisionTracker::new();
    tracker.register(policy, &safe)?;
    let limit = budget.remaining_stream_limit(policy);
    let dest = prepare_file_dest(output_dir, policy, &safe)?;
    let mut file = File::create(&dest).map_err(|e| ArchiveError::io("write", &dest, e))?;
    let mut buffer = vec![0u8; buffer_size];
    let outcome = copy_bounded(
        &mut reader,
        &mut file,
        &mut buffer,
        &budget,
        policy,
        &safe,
        limit,
        cancel,
        &dest,
    );
    drop(file);
    match outcome {
        Ok(bytes) => {
            stats.files = 1;
            stats.bytes_written = bytes;
            Ok(stats)
        }
        Err(err) => {
            let _ = std::fs::remove_file(&dest);
            Err(err)
        }
    }
}

fn extract_tar_reader<R: Read>(
    reader: R,
    output_dir: &Path,
    format: StreamFormat,
    input_len: u64,
    buffer_size: usize,
    options: &StreamExtractOptions,
) -> Result<StreamExtractStats> {
    let policy = &options.policy;
    let cancel = options.cancel.as_deref();
    let mut stats = StreamExtractStats::new(format);
    let budget = ExtractionBudget::new();
    budget.set_input_bytes(input_len);
    let mut tracker = PathCollisionTracker::new();
    let mut tar = crate::tar::TarStreamReader::new(reader);
    tar.set_metadata_limit(Some(MAX_TAR_METADATA_BYTES));
    let mut buffer = vec![0u8; buffer_size];
    let mut hardlinks: Vec<(String, String)> = Vec::new();
    while let Some(entry) = tar.next_entry()? {
        check_cancel(cancel)?;
        if let Some(reason) = tar.current_sparse_reason() {
            return Err(Error::Archive(ArchiveError::UnsupportedFeature {
                reason: reason.to_string(),
            }));
        }
        stats.entries += 1;
        budget.charge_entries(policy, 1)?;
        let Some(safe) = policy.sanitize_entry(&entry.name)? else {
            stats.skipped += 1;
            continue;
        };
        tracker.register(policy, &safe)?;
        match &entry.kind {
            EntryKind::Directory => {
                create_entry_dir(output_dir, policy, &safe)?;
                stats.directories += 1;
            }
            EntryKind::Symlink(target) => {
                create_entry_symlink(output_dir, policy, &safe, target)?;
                stats.symlinks += 1;
            }
            EntryKind::HardLink(target) => {
                hardlinks.push((safe, target.clone()));
            }
            _ => {
                let declared = entry.size.unwrap_or(0);
                policy.check_decompression_budget(declared, &entry)?;
                let limit = budget.remaining_stream_limit(policy);
                if let Some(limit) = limit {
                    if declared > limit {
                        return Err(Error::Archive(ArchiveError::Security(format!(
                            "entry '{}' declares {declared} bytes, over the {limit}-byte remaining budget",
                            entry.name
                        ))));
                    }
                }
                let dest = prepare_file_dest(output_dir, policy, &safe)?;
                let mut file =
                    File::create(&dest).map_err(|e| ArchiveError::io("write", &dest, e))?;
                let outcome = copy_bounded(
                    &mut tar,
                    &mut file,
                    &mut buffer,
                    &budget,
                    policy,
                    &entry.name,
                    limit,
                    cancel,
                    &dest,
                );
                drop(file);
                match outcome {
                    Ok(bytes) => {
                        stats.files += 1;
                        stats.bytes_written += bytes;
                    }
                    Err(err) => {
                        let _ = std::fs::remove_file(&dest);
                        return Err(err);
                    }
                }
            }
        }
    }
    finalize_hardlinks(output_dir, policy, &hardlinks, &mut stats)?;
    Ok(stats)
}

/// Copy an entry body through the fixed buffer to `file`, enforcing the
/// remaining per-entry / total / ratio allowance (when `limit` is
/// `Some`) and charging every chunk to the shared [`ExtractionBudget`].
#[allow(clippy::too_many_arguments)]
fn copy_bounded<R: Read>(
    reader: &mut R,
    file: &mut File,
    buf: &mut [u8],
    budget: &ExtractionBudget,
    policy: &SecurityPolicy,
    name: &str,
    limit: Option<u64>,
    cancel: Option<&AtomicBool>,
    dest: &Path,
) -> Result<u64> {
    let mut produced: u64 = 0;
    loop {
        check_cancel(cancel)?;
        let want = match limit {
            Some(lim) => {
                let remaining = lim.saturating_sub(produced);
                usize::try_from(remaining.saturating_add(1))
                    .unwrap_or(usize::MAX)
                    .min(buf.len())
            }
            None => buf.len(),
        }
        .max(1);
        let n = reader.read(&mut buf[..want]).map_err(Error::Io)?;
        if n == 0 {
            break;
        }
        if let Some(lim) = limit {
            if produced.saturating_add(n as u64) > lim {
                return Err(Error::Archive(ArchiveError::Security(format!(
                    "entry '{name}' decompresses past the {lim}-byte read limit"
                ))));
            }
        }
        budget.charge_bytes(policy, name, n as u64)?;
        file.write_all(&buf[..n])
            .map_err(|e| ArchiveError::io("write", dest, e))?;
        produced += n as u64;
    }
    Ok(produced)
}

// ---- ZIP ----------------------------------------------------------------

fn extract_zip(
    archive: &Path,
    output_dir: &Path,
    buffer_size: usize,
    options: &StreamExtractOptions,
) -> Result<StreamExtractStats> {
    let policy = &options.policy;
    let cancel = options.cancel.as_deref();
    let mut reader = crate::zip::ZipStreamReader::<File>::open_with_policy(archive, policy)?;
    let entries = reader.entries();
    let mut stats = StreamExtractStats::new(StreamFormat::Zip);
    stats.entries = entries.len() as u64;
    let mut buffer = vec![0u8; buffer_size];
    let mut hardlinks: Vec<(String, String)> = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        check_cancel(cancel)?;
        let Some(safe) = policy.sanitize_entry(&entry.name)? else {
            stats.skipped += 1;
            continue;
        };
        match &entry.kind {
            EntryKind::Directory => {
                create_entry_dir(output_dir, policy, &safe)?;
                stats.directories += 1;
            }
            EntryKind::Symlink(target) => {
                let resolved = if target.is_empty() {
                    read_zip_symlink_target(&mut reader, index, entry, &mut buffer, cancel)?
                } else {
                    target.clone()
                };
                create_entry_symlink(output_dir, policy, &safe, &resolved)?;
                stats.symlinks += 1;
            }
            EntryKind::HardLink(target) => {
                hardlinks.push((safe, target.clone()));
            }
            _ => {
                let mut stream = reader.open_entry(index)?;
                let dest = prepare_file_dest(output_dir, policy, &safe)?;
                let mut file =
                    File::create(&dest).map_err(|e| ArchiveError::io("write", &dest, e))?;
                let outcome = copy_zip_entry(&mut stream, &mut file, &mut buffer, cancel);
                drop(stream);
                drop(file);
                match outcome {
                    Ok(bytes) => {
                        stats.files += 1;
                        stats.bytes_written += bytes;
                    }
                    Err(err) => {
                        let _ = std::fs::remove_file(&dest);
                        return Err(err);
                    }
                }
            }
        }
    }
    finalize_hardlinks(output_dir, policy, &hardlinks, &mut stats)?;
    Ok(stats)
}

fn read_zip_symlink_target(
    reader: &mut crate::zip::ZipStreamReader<File>,
    index: usize,
    entry: &ArchiveEntry,
    buffer: &mut [u8],
    cancel: Option<&AtomicBool>,
) -> Result<String> {
    let declared = entry.size.unwrap_or(0);
    if declared > MAX_SYMLINK_TARGET_BYTES {
        return Err(Error::Archive(ArchiveError::Security(format!(
            "symlink entry '{}' target body is {declared} bytes, over the {MAX_SYMLINK_TARGET_BYTES}-byte limit",
            entry.name
        ))));
    }
    let mut stream = reader.open_entry(index)?;
    let mut target = Vec::new();
    loop {
        check_cancel(cancel)?;
        let n = stream.read(buffer).map_err(map_zip_stream_error)?;
        if n == 0 {
            break;
        }
        if target.len() as u64 + n as u64 > MAX_SYMLINK_TARGET_BYTES {
            return Err(Error::Archive(ArchiveError::Security(format!(
                "symlink entry '{}' target body exceeds the {MAX_SYMLINK_TARGET_BYTES}-byte limit",
                entry.name
            ))));
        }
        target.extend_from_slice(&buffer[..n]);
    }
    Ok(String::from_utf8_lossy(&target).into_owned())
}

fn copy_zip_entry<R: Read>(
    stream: &mut R,
    file: &mut File,
    buf: &mut [u8],
    cancel: Option<&AtomicBool>,
) -> Result<u64> {
    let mut written: u64 = 0;
    loop {
        check_cancel(cancel)?;
        let n = stream.read(buf).map_err(map_zip_stream_error)?;
        if n == 0 {
            break;
        }
        file.write_all(&buf[..n])?;
        written += n as u64;
    }
    Ok(written)
}

fn map_zip_stream_error(err: io::Error) -> Error {
    if let Some(crate::zip::EntryStreamError::Security(message)) = err
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<crate::zip::EntryStreamError>())
    {
        return Error::Archive(ArchiveError::Security(message.clone()));
    }
    if let Some(crate::zip::EntryStreamError::Integrity(message)) = err
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<crate::zip::EntryStreamError>())
    {
        return Error::Archive(ArchiveError::InvalidArchive(message.clone()));
    }
    match err.kind() {
        io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof => {
            Error::Archive(ArchiveError::InvalidArchive(err.to_string()))
        }
        _ => Error::Io(err),
    }
}

// ---- shared filesystem helpers -----------------------------------------

fn create_entry_dir(output_dir: &Path, policy: &SecurityPolicy, safe: &str) -> Result<()> {
    if !policy.allow_symlink_escape {
        ensure_no_symlink_ancestor(output_dir, safe).map_err(Error::Archive)?;
    }
    let dest = output_dir.join(safe);
    std::fs::create_dir_all(&dest).map_err(|e| ArchiveError::io("create_dir", &dest, e))?;
    Ok(())
}

fn create_entry_symlink(
    output_dir: &Path,
    policy: &SecurityPolicy,
    safe: &str,
    target: &str,
) -> Result<()> {
    if !policy.allow_symlink_escape {
        ensure_no_symlink_ancestor(output_dir, safe).map_err(Error::Archive)?;
    }
    policy.validate_symlink_target(target, safe)?;
    let dest = output_dir.join(safe);
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|e| ArchiveError::io("mkdir", parent, e))?;
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, &dest)
            .map_err(|e| ArchiveError::io("symlink", &dest, e))?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = (&dest, target);
        Err(Error::Archive(ArchiveError::UnsupportedFeature {
            reason: "symlink extraction requires a unix host".into(),
        }))
    }
}

fn prepare_file_dest(output_dir: &Path, policy: &SecurityPolicy, safe: &str) -> Result<PathBuf> {
    if !policy.allow_symlink_escape {
        ensure_no_symlink_ancestor(output_dir, safe).map_err(Error::Archive)?;
    }
    let dest = output_dir.join(safe);
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(|e| ArchiveError::io("mkdir", parent, e))?;
    }
    Ok(dest)
}

fn finalize_hardlinks(
    output_dir: &Path,
    policy: &SecurityPolicy,
    hardlinks: &[(String, String)],
    stats: &mut StreamExtractStats,
) -> Result<()> {
    for (safe, target) in hardlinks {
        let Some(target_safe) = policy.sanitize_entry(target)? else {
            continue;
        };
        if !policy.allow_symlink_escape {
            ensure_no_symlink_ancestor(output_dir, safe).map_err(Error::Archive)?;
        }
        let dest = output_dir.join(safe);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| ArchiveError::io("mkdir", parent, e))?;
        }
        let src = output_dir.join(&target_safe);
        if dest.exists() {
            std::fs::remove_file(&dest).map_err(|e| ArchiveError::io("remove", &dest, e))?;
        }
        std::fs::hard_link(&src, &dest).map_err(|e| ArchiveError::io("hard link", &dest, e))?;
        stats.hard_links += 1;
    }
    Ok(())
}
