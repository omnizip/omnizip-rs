//! Shared archive-container layer — the container analogue of
//! `omnizip-codecs`: the `ArchiveEntry` model, `ArchiveReader` /
//! `ArchiveWriter` traits, the extraction security boundary, format
//! detection, and the deterministic-write rules.
//!
//! Ported from the Ruby reference (`omnizip/entry.rb`,
//! `archive_handler.rb`, `error.rb`, `io.rb`, `file_type.rb`,
//! `extraction/`) per the container extraction design; the gzip/bzip2
//! single-file formats (task 03) live in [`formats`].

#![forbid(unsafe_code)]

/// CRC-32 (IEEE, reflected) — shared by the gzip trailer, ZIP, and
/// any other container needing the zlib polynomial.
pub use formats::gzip::crc32;

pub mod detect;
pub mod error;
pub mod formats;
pub mod password;
pub mod security;
pub mod write_options;

use std::path::Path;

pub use error::ArchiveError;
pub use write_options::WriteOptions;

/// Entry kind, unified across formats.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EntryKind {
    Regular,
    Directory,
    /// Symbolic link with its target.
    Symlink(String),
    /// Hard link with its target.
    HardLink(String),
    /// Any other typeflag/attribute (devices, FIFOs, …).
    Other(u8),
}

/// One archive member — name, size, times, ownership, method. The
/// single narrow interface the Ruby `Omnizip::Entry` mix-in
/// established; per-format extras live in the format crates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveEntry {
    /// In-archive path (`entry_name` in Ruby).
    pub name: String,
    /// Uncompressed size in bytes, if known.
    pub size: Option<u64>,
    /// Modification time, unix seconds.
    pub mtime: Option<u64>,
    /// Permission bits.
    pub mode: Option<u32>,
    pub kind: EntryKind,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub uname: String,
    pub gname: String,
    /// Format-specific compression method id (e.g. ZIP method).
    pub method: Option<u16>,
    /// Compressed size in bytes, if recorded by the format.
    pub compressed_size: Option<u64>,
    /// CRC-32 of the uncompressed data, if recorded.
    pub crc32: Option<u32>,
    /// Raw DOS modification time field (ZIP central directory).
    pub dos_time: Option<u16>,
    /// Raw DOS modification date field (ZIP central directory).
    pub dos_date: Option<u16>,
    /// Raw format attributes bitmask (ZIP external attributes, 7z
    /// Windows attributes, …).
    pub attributes: Option<u32>,
    /// Whether the format records a data stream for the entry (7z
    /// empty-stream flag).
    pub has_stream: Option<bool>,
    /// Whether the entry is an empty file without a stream (7z).
    pub is_empty: Option<bool>,
    /// Whether the entry is an anti-entry (7z).
    pub is_anti: Option<bool>,
    /// Hard-link count (CPIO/TAR metadata when available).
    pub nlink: Option<u32>,
    /// Device major/minor numbers (CPIO/TAR metadata).
    pub dev_major: Option<u32>,
    pub dev_minor: Option<u32>,
    /// Special-device major/minor numbers (CPIO/TAR metadata).
    pub rdev_major: Option<u32>,
    pub rdev_minor: Option<u32>,
}

impl ArchiveEntry {
    /// A regular-file entry with just a name and size.
    #[must_use]
    pub fn file(name: impl Into<String>, size: u64) -> Self {
        Self {
            name: name.into(),
            size: Some(size),
            mtime: None,
            mode: None,
            kind: EntryKind::Regular,
            uid: None,
            gid: None,
            uname: String::new(),
            gname: String::new(),
            method: None,
            compressed_size: None,
            crc32: None,
            dos_time: None,
            dos_date: None,
            attributes: None,
            has_stream: None,
            is_empty: None,
            is_anti: None,
            nlink: None,
            dev_major: None,
            dev_minor: None,
            rdev_major: None,
            rdev_minor: None,
        }
    }

    /// A directory entry (conventionally trailing `/`).
    #[must_use]
    pub fn directory(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            size: Some(0),
            mtime: None,
            mode: None,
            kind: EntryKind::Directory,
            uid: None,
            gid: None,
            uname: String::new(),
            gname: String::new(),
            method: None,
            compressed_size: None,
            crc32: None,
            dos_time: None,
            dos_date: None,
            attributes: None,
            has_stream: None,
            is_empty: None,
            is_anti: None,
            nlink: None,
            dev_major: None,
            dev_minor: None,
            rdev_major: None,
            rdev_minor: None,
        }
    }

    #[must_use]
    pub const fn is_directory(&self) -> bool {
        matches!(self.kind, EntryKind::Directory)
    }
}

/// Read side of a format, mirroring the Ruby handler contract
/// (`list` / `extract_to`). Entries are materialized up front (the
/// Ruby reader parses the whole central directory first); data is
/// fetched per index.
pub trait ArchiveReader {
    /// Parsed entries, in archive order.
    fn entries(&mut self) -> Result<Vec<ArchiveEntry>, ArchiveError>;

    /// Read one entry's uncompressed bytes (`entries()[index]`).
    fn read_entry(&mut self, index: usize) -> Result<Vec<u8>, ArchiveError>;

    /// Announce the extraction policy before [`Self::entries`] runs.
    ///
    /// Readers whose metadata/payload is decoded while listing entries
    /// (RPM's compressed CPIO payload, XAR's compressed TOC, 7z's
    /// encoded header) use this to bound that decode with the same
    /// policy the extraction enforces. Stateless readers keep the
    /// no-op default.
    ///
    /// # Errors
    ///
    /// [`ArchiveError::Security`] when the supplied policy refuses the
    /// archive's declared metadata.
    fn set_extraction_policy(
        &mut self,
        policy: &security::SecurityPolicy,
    ) -> Result<(), ArchiveError> {
        let _ = policy;
        Ok(())
    }

    /// Read one entry under the extraction budget: reject a declared or
    /// decoded size over the remaining per-entry / total / ratio
    /// allowance. Readers that can bound decoding before allocation
    /// override this method to pass the limit into their decoders; the
    /// default is a post-read guard for readers whose decode is already
    /// bounded by the archive buffer.
    ///
    /// # Errors
    ///
    /// Reader-specific decode errors, or [`ArchiveError::Security`]
    /// when the entry exceeds the remaining budget.
    fn read_entry_bounded(
        &mut self,
        index: usize,
        policy: &security::SecurityPolicy,
        budget: &security::ExtractionBudget,
    ) -> Result<Vec<u8>, ArchiveError> {
        let limit = budget.remaining_stream_limit(policy);
        let data = self.read_entry(index)?;
        ensure_within_limit(&format!("entry {index}"), data.len() as u64, limit)?;
        Ok(data)
    }

    /// Extract every entry under `output_dir`, guarded by `policy`.
    /// Security lives here — no format re-implements it.
    fn extract_to(
        &mut self,
        output_dir: &Path,
        policy: &security::SecurityPolicy,
    ) -> Result<(), ArchiveError> {
        self.set_extraction_policy(policy)?;
        let entries = self.entries()?;
        let (sanitized, budget) = prepare_extraction(&entries, policy)?;
        // Serialized path through the SHARED security helper — the
        // same write_entry_secured the parallel extractor uses.
        // Symlinks stay ordered after their containing entries in
        // archive order (entry list order preserved). Hard links run
        // last so targets later in the archive already exist.
        for (index, entry) in entries.iter().enumerate() {
            if matches!(entry.kind, EntryKind::HardLink(_)) {
                continue;
            }
            let Some(safe) = sanitized[index].as_deref() else {
                continue;
            };
            if matches!(entry.kind, EntryKind::Directory | EntryKind::Symlink(_)) {
                write_entry_secured(output_dir, policy, &budget, safe, entry, None)?;
            } else {
                let data = self.read_entry_bounded(index, policy, &budget)?;
                write_entry_secured(output_dir, policy, &budget, safe, entry, Some(&data))?;
            }
        }
        for (entry, safe) in entries.iter().zip(&sanitized) {
            if matches!(entry.kind, EntryKind::HardLink(_)) {
                if let Some(safe) = safe.as_deref() {
                    write_entry_secured(output_dir, policy, &budget, safe, entry, None)?;
                }
            }
        }
        Ok(())
    }
}

/// Reject a read whose declared or decoded size exceeds `limit`
/// (the remaining allowance computed by
/// [`security::ExtractionBudget::remaining_stream_limit`]).
pub fn ensure_within_limit(what: &str, bytes: u64, limit: Option<u64>) -> Result<(), ArchiveError> {
    if let Some(limit) = limit {
        if bytes > limit {
            return Err(ArchiveError::Security(format!(
                "{what} needs {bytes} bytes, over the {limit}-byte budget"
            )));
        }
    }
    Ok(())
}

/// Largest compressed payload a bounded read will buffer for an entry
/// whose uncompressed output is capped at `limit`: compression overhead
/// (stored blocks, frame headers, encryption) is well under 2× plus
/// 1 MiB, so anything larger cannot legitimately decode under the cap
/// and is rejected before allocation.
#[must_use]
pub fn compressed_payload_cap(limit: u64) -> u64 {
    limit.saturating_mul(2).saturating_add(1 << 20)
}

/// Entry-name pre-pass shared by [`ArchiveReader::extract_to`] and
/// [`extract_parallel`]: charges the entry count, sanitizes every name,
/// enforces the duplicate-path / case-collision rules, and validates
/// every declared entry size and the archive-wide declared ratio BEFORE
/// any payload is decoded or any filesystem write happens. Returns the
/// sanitized name per entry (`None` for root-denoting entries to skip)
/// and the shared budget, armed with the archive's declared compressed
/// size when every data entry records one.
pub(crate) fn prepare_extraction(
    entries: &[ArchiveEntry],
    policy: &security::SecurityPolicy,
) -> Result<(Vec<Option<String>>, security::ExtractionBudget), ArchiveError> {
    let budget = security::ExtractionBudget::new();
    budget.charge_entries(policy, entries.len() as u64)?;
    let mut tracker = security::PathCollisionTracker::new();
    let mut sanitized = Vec::with_capacity(entries.len());
    let mut compressed_total = Some(0u64);
    let mut declared_total = 0u64;
    for entry in entries {
        let safe = policy.sanitize_entry(&entry.name)?;
        if let Some(path) = &safe {
            tracker.register(policy, path)?;
        }
        if matches!(
            entry.kind,
            EntryKind::Directory | EntryKind::Symlink(_) | EntryKind::HardLink(_)
        ) {
            // Control entries produce no decompressed payload; their
            // compressed size is not part of the ratio denominator.
        } else {
            if let Some(declared) = entry.size {
                policy.check_decompression_budget(declared, entry)?;
                declared_total = declared_total.saturating_add(declared);
            }
            match (entry.compressed_size, compressed_total.as_mut()) {
                (Some(compressed), Some(total)) => {
                    *total = total.saturating_add(compressed);
                }
                _ => compressed_total = None,
            }
        }
        sanitized.push(safe);
    }
    if let Some(cap) = policy.max_total_size {
        if declared_total > cap {
            return Err(ArchiveError::Security(format!(
                "archive declares {declared_total} decompressed bytes, over the {cap}-byte budget"
            )));
        }
    }
    if let Some(total) = compressed_total {
        policy.check_ratio(declared_total, total)?;
        budget.set_input_bytes(total);
    }
    Ok((sanitized, budget))
}

/// Write one entry under `output_dir`, behind the full security
/// boundary (sanitize, symlink-ancestor guard, symlink validation,
/// decompression budget). Shared by the serial default
/// [`ArchiveReader::extract_to`] and [`extract_parallel`] — ONE
/// security path, never two.
pub(crate) fn write_entry_secured(
    output_dir: &Path,
    policy: &security::SecurityPolicy,
    budget: &security::ExtractionBudget,
    safe: &str,
    entry: &ArchiveEntry,
    data: Option<&[u8]>,
) -> Result<(), ArchiveError> {
    let dest = output_dir.join(safe);
    if !policy.allow_symlink_escape {
        ensure_no_symlink_ancestor(output_dir, safe)?;
    }
    match entry.kind {
        EntryKind::Directory => {
            std::fs::create_dir_all(&dest).map_err(|e| ArchiveError::io("create_dir", &dest, e))?;
        }
        EntryKind::Symlink(ref target) => {
            policy.validate_symlink_target(target, safe)?;
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| ArchiveError::io("mkdir", parent, e))?;
            }
            #[cfg(unix)]
            std::os::unix::fs::symlink(target, &dest)
                .map_err(|e| ArchiveError::io("symlink", &dest, e))?;
            #[cfg(not(unix))]
            return Err(ArchiveError::UnsupportedFeature {
                reason: "symlink extraction requires a unix host".into(),
            });
        }
        EntryKind::HardLink(ref target) => {
            let Some(safe_target) = policy.sanitize_entry(target)? else {
                return Ok(());
            };
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| ArchiveError::io("mkdir", parent, e))?;
            }
            let src = output_dir.join(safe_target);
            if dest.exists() {
                std::fs::remove_file(&dest).map_err(|e| ArchiveError::io("remove", &dest, e))?;
            }
            std::fs::hard_link(&src, &dest).map_err(|e| ArchiveError::io("hard link", &dest, e))?;
        }
        _ => {
            let data = data.ok_or_else(|| {
                ArchiveError::InvalidArchive(format!("entry '{}' has no data reader", entry.name))
            })?;
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| ArchiveError::io("mkdir", parent, e))?;
            }
            policy.check_decompression_budget(data.len() as u64, entry)?;
            budget.charge_bytes(policy, &entry.name, data.len() as u64)?;
            std::fs::write(&dest, data).map_err(|e| ArchiveError::io("write", &dest, e))?;
        }
    }
    Ok(())
}

/// Readers whose entry decode needs no mutable state can expose it
/// through `&self`, unlocking [`extract_parallel`]. Implementing
/// this is OPTIONAL per reader (OCP): only readers proven
/// mutation-free in their decode path qualify.
pub trait ParallelReader {
    /// Decode entry `index` (from `entries()[index]`) through a
    /// shared reference.
    ///
    /// # Errors
    ///
    /// Reader-specific decode errors.
    fn read_entry_shared(&self, index: usize) -> Result<Vec<u8>, ArchiveError>;

    /// [`ParallelReader::read_entry_shared`] under the extraction
    /// budget: reject a declared or decoded size over the remaining
    /// allowance. Readers whose decode can be bounded before allocation
    /// override this (ZIP passes the limit into its decoders); the
    /// default is a post-read guard.
    ///
    /// # Errors
    ///
    /// Reader-specific decode errors, or [`ArchiveError::Security`]
    /// when the entry exceeds the remaining budget.
    fn read_entry_shared_bounded(
        &self,
        index: usize,
        policy: &security::SecurityPolicy,
        budget: &security::ExtractionBudget,
    ) -> Result<Vec<u8>, ArchiveError> {
        let limit = budget.remaining_stream_limit(policy);
        let data = self.read_entry_shared(index)?;
        ensure_within_limit(&format!("entry {index}"), data.len() as u64, limit)?;
        Ok(data)
    }
}

/// Parallel extraction for [`ParallelReader`] readers: entries
/// decode across worker threads, each write behind the SAME
/// security boundary as the serial path (`write_entry_secured`).
///
/// Directory creation is a serialized PRE-PASS in entry order —
/// workers never race mkdir, and every `dest.parent()` exists
/// before any file write begins.
///
/// Output equivalence: the set of files on disk equals the serial
/// extraction exactly (same bytes, same modes/symlinks); order of
/// creation is the only difference and is unobservable.
///
/// # Errors
///
/// First worker error in job order, or the same security errors
/// the serial path raises.
pub fn extract_parallel<R: ParallelReader + Sync>(
    reader: &R,
    entries: &[ArchiveEntry],
    output_dir: &Path,
    policy: &security::SecurityPolicy,
    threads: usize,
) -> Result<(), ArchiveError> {
    // `entries` comes from the caller's `entries()` call — parsing
    // completes (and any `&mut` reader use ends) before threads
    // begin.
    std::fs::create_dir_all(output_dir).map_err(|e| ArchiveError::io("mkdir", output_dir, e))?;
    let (sanitized, budget) = prepare_extraction(entries, policy)?;

    // Serialized directory pre-pass, in entry order.
    for (entry, safe) in entries.iter().zip(&sanitized) {
        if matches!(entry.kind, EntryKind::Directory) {
            if let Some(safe) = safe.as_deref() {
                write_entry_secured(output_dir, policy, &budget, safe, entry, None)?;
            }
        }
    }

    let files: Vec<usize> = entries
        .iter()
        .enumerate()
        .filter(|(_, e)| {
            !matches!(
                e.kind,
                EntryKind::Directory | EntryKind::Symlink(_) | EntryKind::HardLink(_)
            )
        })
        .map(|(i, _)| i)
        .collect();
    if threads <= 1 || files.len() <= 1 {
        for &index in &files {
            let Some(safe) = sanitized[index].as_deref() else {
                continue;
            };
            let data = reader.read_entry_shared_bounded(index, policy, &budget)?;
            write_entry_secured(
                output_dir,
                policy,
                &budget,
                safe,
                &entries[index],
                Some(&data),
            )?;
        }
        for (entry, safe) in entries.iter().zip(&sanitized) {
            if matches!(entry.kind, EntryKind::HardLink(_)) {
                if let Some(safe) = safe.as_deref() {
                    write_entry_secured(output_dir, policy, &budget, safe, entry, None)?;
                }
            }
        }
        return Ok(());
    }

    let workers = threads.min(files.len());
    let per = files.len().div_ceil(workers);
    let mut failures: Vec<Option<ArchiveError>> = (0..files.len()).map(|_| None).collect();
    let sanitized_ref = &sanitized;
    let budget_ref = &budget;
    std::thread::scope(|scope| {
        let handles: Vec<_> = failures
            .chunks_mut(per)
            .zip(files.chunks(per))
            .map(|(slot, chunk)| {
                scope.spawn(move || {
                    for (slot, &index) in slot.iter_mut().zip(chunk) {
                        let Some(safe) = sanitized_ref[index].as_deref() else {
                            continue;
                        };
                        *slot = reader
                            .read_entry_shared_bounded(index, policy, budget_ref)
                            .and_then(|data| {
                                write_entry_secured(
                                    output_dir,
                                    policy,
                                    budget_ref,
                                    safe,
                                    &entries[index],
                                    Some(&data),
                                )
                            })
                            .err();
                    }
                })
            })
            .collect();
        for h in handles {
            let _ = h.join();
        }
    });
    for (i, err) in failures.into_iter().enumerate() {
        if let Some(e) = err {
            let _ = i; // first failure in job order wins
            return Err(e);
        }
    }
    for (entry, safe) in entries.iter().zip(&sanitized) {
        if matches!(entry.kind, EntryKind::HardLink(_)) {
            if let Some(safe) = safe.as_deref() {
                write_entry_secured(output_dir, policy, &budget, safe, entry, None)?;
            }
        }
    }
    Ok(())
}

/// Reject `safe` paths (relative to `root`) whose intermediate
/// components contain a symlink: `alias/file.txt` after `alias ->
/// elsewhere` would be written through the link.
pub(crate) fn ensure_no_symlink_ancestor(root: &Path, safe: &str) -> Result<(), ArchiveError> {
    let mut current = root.to_path_buf();
    for component in Path::new(safe).components() {
        current = current.join(component.as_os_str());
        if let Ok(meta) = std::fs::symlink_metadata(&current) {
            if meta.file_type().is_symlink() {
                // The final component counts too: overwriting a
                // symlink with a file writes through it.
                return Err(ArchiveError::Security(format!(
                    "entry path traverses a symlink: {safe} (at {})",
                    current.display()
                )));
            }
        }
    }
    Ok(())
}

/// Metadata describing an entry to write, consumed by format writers.
#[derive(Clone, Debug)]
pub struct NewEntry {
    pub name: String,
    pub kind: EntryKind,
    pub mode: u32,
    pub mtime: u64,
    pub uid: u32,
    pub gid: u32,
    pub uname: String,
    pub gname: String,
    pub nlink: u32,
    pub dev_major: u32,
    pub dev_minor: u32,
    pub rdev_major: u32,
    pub rdev_minor: u32,
}

impl NewEntry {
    /// A regular-file entry with normalized defaults from `options`.
    #[must_use]
    pub fn file(name: impl Into<String>, options: &WriteOptions) -> Self {
        Self::new(name, EntryKind::Regular, options)
    }

    /// A directory entry (trailing `/` added by format writers as needed).
    #[must_use]
    pub fn directory(name: impl Into<String>, options: &WriteOptions) -> Self {
        Self::new(name, EntryKind::Directory, options)
    }

    /// A symlink entry.
    #[must_use]
    pub fn symlink(
        name: impl Into<String>,
        target: impl Into<String>,
        options: &WriteOptions,
    ) -> Self {
        Self::new(name, EntryKind::Symlink(target.into()), options)
    }

    /// A hard-link entry pointing at another archive member.
    #[must_use]
    pub fn hardlink(
        name: impl Into<String>,
        target: impl Into<String>,
        options: &WriteOptions,
    ) -> Self {
        Self::new(name, EntryKind::HardLink(target.into()), options)
    }

    #[must_use]
    pub fn new(name: impl Into<String>, kind: EntryKind, options: &WriteOptions) -> Self {
        Self {
            name: name.into(),
            mode: match kind {
                EntryKind::Directory => options.dir_mode,
                _ => options.file_mode,
            },
            kind,
            mtime: options.mtime,
            uid: options.uid,
            gid: options.gid,
            uname: options.uname.clone(),
            gname: options.gname.clone(),
            nlink: 1,
            dev_major: 0,
            dev_minor: 0,
            rdev_major: 0,
            rdev_minor: 0,
        }
    }
}

/// Write side of a format (the Ruby writer contract: `add_file`,
/// `add_directory`, `add_symlink`, `add_data`, `close`).
pub trait ArchiveWriter {
    /// Append a regular-file entry.
    ///
    /// # Errors
    ///
    /// Format-specific (header overflow, IO, …).
    fn add_file(
        &mut self,
        entry: &NewEntry,
        data: &[u8],
        options: &WriteOptions,
    ) -> Result<(), ArchiveError>;

    /// Append a directory entry.
    ///
    /// # Errors
    ///
    /// Format-specific.
    fn add_directory(
        &mut self,
        entry: &NewEntry,
        options: &WriteOptions,
    ) -> Result<(), ArchiveError>;

    /// Append a symlink entry (target in `entry.kind`).
    ///
    /// # Errors
    ///
    /// Format-specific.
    fn add_symlink(&mut self, entry: &NewEntry, options: &WriteOptions)
        -> Result<(), ArchiveError>;

    /// Append a hard-link entry (target in `entry.kind`). Formats
    /// without a hard-link representation return
    /// [`ArchiveError::UnsupportedFeature`].
    ///
    /// # Errors
    ///
    /// Format-specific.
    fn add_hardlink(
        &mut self,
        entry: &NewEntry,
        options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        let _ = (entry, options);
        Err(ArchiveError::UnsupportedFeature {
            reason: "hard links are not supported by this archive format".into(),
        })
    }

    /// Finish the archive (trailers, central directory, …). Consuming.
    ///
    /// # Errors
    ///
    /// Format-specific.
    fn finish(&mut self) -> Result<(), ArchiveError>;
}
