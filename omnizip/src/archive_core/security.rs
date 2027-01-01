//! Extraction security boundary: path
//! traversal, absolute paths, drive letters, symlink escapes, and
//! decompression-bomb budgets — enforced once, in `ArchiveReader::
//! extract_to`, never per-format.
#![forbid(unsafe_code)]

use crate::archive_core::error::ArchiveError;
use crate::archive_core::ArchiveEntry;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Default cap on archive entries in one extraction operation.
pub const DEFAULT_MAX_ENTRY_COUNT: u64 = 100_000;
/// Default decompressed-byte floor below which `max_ratio` is not
/// enforced — tiny archives legitimately expand (headers, CRCs,
/// small stored blocks) at high ratios.
pub const DEFAULT_RATIO_GRACE_BYTES: u64 = 1 << 20; // 1 MiB
/// Default cap on the in-memory size of one solid folder/block:
/// 512 MiB. 7z solid folders decode whole; a RAR solid stream allocates
/// its dictionary window. Large enough for real archives, far below the
/// multi-GiB allocations a hostile header can request.
pub const DEFAULT_MAX_SOLID_FOLDER_SIZE: u64 = 512 << 20;

/// Enforce a solid-folder / solid-window cap (`None` disables the cap).
///
/// # Errors
///
/// [`ArchiveError::Security`] when `size` exceeds `cap`.
pub fn enforce_solid_folder_size(
    cap: Option<u64>,
    size: u64,
    what: &str,
) -> Result<(), ArchiveError> {
    if let Some(cap) = cap {
        if size > cap {
            return Err(ArchiveError::Security(format!(
                "{what} is {size} bytes, over the {cap}-byte solid-folder limit"
            )));
        }
    }
    Ok(())
}

/// Extraction policy. All guards are ON by default; each can be
/// relaxed explicitly by the caller that wants the footgun.
#[derive(Clone, Debug)]
pub struct SecurityPolicy {
    /// Reject entries escaping the output dir (`../`, `/`, `C:\`).
    pub allow_traversal: bool,
    /// Cap total decompressed bytes across the archive (cumulative —
    /// [`ExtractionBudget`] tracks the running total).
    pub max_total_size: Option<u64>,
    /// Cap single-entry decompressed size.
    pub max_entry_size: Option<u64>,
    /// Cap the archive-wide compression ratio (total_out / archive_in),
    /// enforced only once decompressed output exceeds
    /// [`Self::ratio_grace_bytes`].
    pub max_ratio: Option<u64>,
    /// Decompressed bytes at or below which `max_ratio` is not enforced.
    pub ratio_grace_bytes: u64,
    /// Cap on the number of entries across one extraction operation
    /// (including nested archives when the [`ExtractionBudget`] is shared).
    pub max_entry_count: Option<u64>,
    /// Cap on the in-memory size of one solid folder / solid stream
    /// block: a 7z solid folder's decoded bytes, or a RAR solid stream's
    /// dictionary window. Solid formats decode a folder/stream as a
    /// unit; this keeps a hostile header from requesting a multi-GiB
    /// allocation before the per-entry budget is consulted. `None`
    /// disables the cap (not recommended for untrusted archives).
    pub max_solid_folder_size: Option<u64>,
    /// Permit absolute entry names (leading `/`).
    pub allow_absolute_paths: bool,
    /// Permit symlink targets pointing outside the output tree, and
    /// paths that traverse a previously extracted symlink.
    pub allow_symlink_escape: bool,
    /// Permit duplicate entry paths (after sanitization).
    pub allow_duplicate_paths: bool,
    /// Permit entries whose sanitized paths collide only under case
    /// folding (e.g. `README` and `readme`), which alias on
    /// case-insensitive filesystems.
    pub allow_case_collisions: bool,
}

impl Default for SecurityPolicy {
    fn default() -> Self {
        Self {
            allow_traversal: false,
            max_total_size: Some(1 << 32), // 4 GiB
            max_entry_size: Some(1 << 31), // 2 GiB
            max_ratio: Some(1000),
            ratio_grace_bytes: DEFAULT_RATIO_GRACE_BYTES,
            max_entry_count: Some(DEFAULT_MAX_ENTRY_COUNT),
            max_solid_folder_size: Some(DEFAULT_MAX_SOLID_FOLDER_SIZE),
            allow_absolute_paths: false,
            allow_symlink_escape: false,
            allow_duplicate_paths: false,
            allow_case_collisions: false,
        }
    }
}

impl SecurityPolicy {
    /// Validate one entry name, returning the sanitized relative path
    /// to join onto the output directory.
    ///
    /// # Errors
    ///
    /// [`ArchiveError::Security`] on traversal or absolute paths.
    pub fn validate_entry(&self, name: &str) -> Result<String, ArchiveError> {
        match self.sanitize_entry(name)? {
            Some(safe) => Ok(safe),
            None => Err(ArchiveError::Security(format!(
                "entry name reduces to nothing: {name}"
            ))),
        }
    }

    /// [`Self::validate_entry`] without rejecting names that normalize
    /// to nothing. `Ok(None)` marks an entry that denotes the output
    /// directory itself — e.g. the `./` root entry bsdtar and GNU tar
    /// write for `tar -c -C dir .` archives — which extraction skips
    /// rather than fails on.
    ///
    /// # Errors
    ///
    /// [`ArchiveError::Security`] on traversal or absolute paths.
    pub fn sanitize_entry(&self, name: &str) -> Result<Option<String>, ArchiveError> {
        if name.is_empty() {
            return Err(ArchiveError::Security("entry has an empty name".into()));
        }
        if self.allow_absolute_paths {
            return Ok(Some(name.to_string()));
        }
        let path = Path::new(name);
        if path.is_absolute() {
            return Err(ArchiveError::Security(format!(
                "absolute entry name not allowed: {name}"
            )));
        }
        // Windows drive letters and UNC roots smuggle absolute paths
        // through components on unix hosts.
        if name.len() >= 2 && name.as_bytes()[1] == b':' && name.as_bytes()[0].is_ascii_alphabetic()
        {
            return Err(ArchiveError::Security(format!(
                "drive-letter entry name not allowed: {name}"
            )));
        }
        if name.starts_with("\\\\") {
            return Err(ArchiveError::Security(format!(
                "UNC entry name not allowed: {name}"
            )));
        }
        if self.allow_traversal {
            return Ok(Some(name.to_string()));
        }
        // Walk components: anything but Normal is suspect; ParentDir
        // escapes, CurDir is noise, RootDir/Prefix are absolute.
        let mut clean = Vec::new();
        for component in path.components() {
            match component {
                Component::Normal(part) => clean.push(part.to_string_lossy().into_owned()),
                Component::CurDir => {}
                Component::ParentDir => {
                    return Err(ArchiveError::Security(format!(
                        "path traversal (..) in entry name: {name}"
                    )));
                }
                Component::RootDir | Component::Prefix(_) => {
                    return Err(ArchiveError::Security(format!(
                        "absolute component in entry name: {name}"
                    )));
                }
            }
        }
        Ok((!clean.is_empty()).then(|| clean.join("/")))
    }

    /// Validate a symlink target against the entry's sanitized name.
    /// The target is resolved lexically relative to the entry's
    /// directory: it may point anywhere *within* the output tree, but
    /// not above it (and not at an absolute path, drive letter, or
    /// UNC root, which bypass the tree entirely).
    ///
    /// # Errors
    ///
    /// [`ArchiveError::Security`] when the target escapes the output
    /// tree.
    pub fn validate_symlink_target(
        &self,
        target: &str,
        sanitized_entry_name: &str,
    ) -> Result<(), ArchiveError> {
        if self.allow_symlink_escape || self.allow_absolute_paths {
            return Ok(());
        }
        if target.is_empty() {
            return Err(ArchiveError::Security(format!(
                "symlink entry '{sanitized_entry_name}' has an empty target"
            )));
        }
        if Path::new(target).is_absolute() {
            return Err(ArchiveError::Security(format!(
                "symlink entry '{sanitized_entry_name}' has an absolute target: {target}"
            )));
        }
        if target.len() >= 2
            && target.as_bytes()[1] == b':'
            && target.as_bytes()[0].is_ascii_alphabetic()
        {
            return Err(ArchiveError::Security(format!(
                "symlink entry '{sanitized_entry_name}' has a drive-letter target: {target}"
            )));
        }
        if target.starts_with("\\\\") {
            return Err(ArchiveError::Security(format!(
                "symlink entry '{sanitized_entry_name}' has a UNC target: {target}"
            )));
        }
        // Depth = directories between the output root and the link.
        // The link itself sits at that depth; each target `..` must
        // stay at or above the root.
        let mut depth = Path::new(sanitized_entry_name)
            .components()
            .filter(|c| matches!(c, Component::Normal(_)))
            .count()
            .saturating_sub(1) as i64;
        for component in Path::new(target).components() {
            match component {
                Component::Normal(_) => depth += 1,
                Component::CurDir => {}
                Component::ParentDir => {
                    depth -= 1;
                    if depth < 0 {
                        return Err(ArchiveError::Security(format!(
                            "symlink entry '{sanitized_entry_name}' target escapes the output tree: {target}"
                        )));
                    }
                }
                Component::RootDir | Component::Prefix(_) => {
                    return Err(ArchiveError::Security(format!(
                        "absolute component in symlink target of '{sanitized_entry_name}': {target}"
                    )));
                }
            }
        }
        Ok(())
    }

    /// Enforce per-entry and archive-wide decompression budgets.
    ///
    /// # Errors
    ///
    /// [`ArchiveError::Security`] on budget violations.
    pub fn check_decompression_budget(
        &self,
        entry_bytes: u64,
        entry: &ArchiveEntry,
    ) -> Result<(), ArchiveError> {
        if let Some(cap) = self.max_entry_size {
            if entry_bytes > cap {
                return Err(ArchiveError::Security(format!(
                    "entry '{}' decompresses to {entry_bytes} bytes, over the {cap}-byte limit",
                    entry.name
                )));
            }
        }
        if let Some(cap) = self.max_total_size {
            if entry_bytes > cap {
                return Err(ArchiveError::Security(format!(
                    "entry '{}' exceeds the archive-wide {cap}-byte budget",
                    entry.name
                )));
            }
        }
        // Per-entry ratio check when the format records the compressed
        // size. The grace floor keeps tiny stored/header-heavy entries
        // from tripping the ratio guard.
        if let Some(compressed) = entry.compressed_size {
            self.check_ratio(entry_bytes, compressed)?;
        }
        Ok(())
    }

    /// Enforce [`Self::max_entry_count`] against an entry count.
    ///
    /// # Errors
    ///
    /// [`ArchiveError::Security`] when the count exceeds the cap.
    pub fn check_entry_count(&self, count: u64) -> Result<(), ArchiveError> {
        if let Some(cap) = self.max_entry_count {
            if count > cap {
                return Err(ArchiveError::Security(format!(
                    "archive has {count} entries, over the {cap}-entry limit"
                )));
            }
        }
        Ok(())
    }

    /// Enforce [`Self::max_solid_folder_size`] against a solid folder /
    /// solid stream block size.
    ///
    /// # Errors
    ///
    /// [`ArchiveError::Security`] when the size exceeds the cap.
    pub fn check_solid_folder_size(&self, size: u64, what: &str) -> Result<(), ArchiveError> {
        enforce_solid_folder_size(self.max_solid_folder_size, size, what)
    }

    /// Largest output a whole-stream decoder may produce for an input of
    /// `compressed_bytes` under this policy: the tightest of the
    /// per-entry cap, the archive-wide total cap and the ratio allowance
    /// (with its grace floor). Used by readers whose metadata or payload
    /// must be decoded before individual entries are known (RPM payload
    /// CPIO, XAR TOC, 7z encoded header) so expansion is bounded before
    /// it is allocated.
    ///
    /// Returns `None` only when every relevant cap is disabled.
    #[must_use]
    pub fn stream_output_limit(&self, compressed_bytes: u64) -> Option<u64> {
        let mut limit: Option<u64> = None;
        let mut tighten = |cap: u64| {
            limit = Some(limit.map_or(cap, |current| current.min(cap)));
        };
        if let Some(cap) = self.max_entry_size {
            tighten(cap);
        }
        if let Some(cap) = self.max_total_size {
            tighten(cap);
        }
        if let Some(ratio) = self.max_ratio {
            let allowed = compressed_bytes
                .saturating_mul(ratio)
                .max(self.ratio_grace_bytes);
            tighten(allowed);
        }
        limit
    }

    /// Enforce [`Self::max_ratio`] with the [`Self::ratio_grace_bytes`]
    /// floor: outputs at or below the floor always pass, so small
    /// archives never false-positive; above it, `decompressed_bytes`
    /// must not exceed `compressed_bytes * max_ratio`.
    ///
    /// # Errors
    ///
    /// [`ArchiveError::Security`] when the ratio exceeds the cap.
    pub fn check_ratio(
        &self,
        decompressed_bytes: u64,
        compressed_bytes: u64,
    ) -> Result<(), ArchiveError> {
        let Some(max_ratio) = self.max_ratio else {
            return Ok(());
        };
        if decompressed_bytes <= self.ratio_grace_bytes {
            return Ok(());
        }
        if decompressed_bytes > compressed_bytes.saturating_mul(max_ratio) {
            let ratio = if compressed_bytes == 0 {
                u64::MAX
            } else {
                decompressed_bytes / compressed_bytes
            };
            return Err(ArchiveError::Security(format!(
                "compression ratio {ratio}:1 ({decompressed_bytes} bytes out of {compressed_bytes} bytes in) exceeds the {max_ratio}:1 limit (grace floor {} bytes)",
                self.ratio_grace_bytes
            )));
        }
        Ok(())
    }
}

/// Tracks registered sanitized entry paths to enforce the duplicate
/// and case-insensitive collision rules of [`SecurityPolicy`].
///
/// Case folding uses Unicode lowercase (`str::to_lowercase`), which
/// catches the common `README`/`readme` aliasing case; full platform
/// case tables (e.g. NTFS invariant upper-case) are not modelled.
#[derive(Debug, Default)]
pub struct PathCollisionTracker {
    exact: BTreeSet<String>,
    folded: BTreeMap<String, String>,
}

impl PathCollisionTracker {
    /// A fresh, empty tracker.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a sanitized relative path, rejecting duplicates and
    /// case-folded collisions per `policy`.
    ///
    /// # Errors
    ///
    /// [`ArchiveError::Security`] on a duplicate or case collision.
    pub fn register(
        &mut self,
        policy: &SecurityPolicy,
        safe_path: &str,
    ) -> Result<(), ArchiveError> {
        if !policy.allow_duplicate_paths && !self.exact.insert(safe_path.to_string()) {
            return Err(ArchiveError::Security(format!(
                "duplicate entry path: {safe_path}"
            )));
        }
        if !policy.allow_case_collisions {
            let key = safe_path.to_lowercase();
            if let Some(previous) = self.folded.get(&key) {
                if previous != safe_path {
                    return Err(ArchiveError::Security(format!(
                        "entry path case collision: '{previous}' and '{safe_path}'"
                    )));
                }
            } else {
                self.folded.insert(key, safe_path.to_string());
            }
        }
        Ok(())
    }
}

/// Shared, thread-safe resource budget for one extraction operation.
///
/// Pass the same budget through nested-archive extraction (and across
/// parallel workers) so entry-count, total-size and ratio guards apply
/// to the whole tree rather than per archive. All methods take `&self`.
#[derive(Debug, Default)]
pub struct ExtractionBudget {
    entries: AtomicU64,
    decompressed_bytes: AtomicU64,
    input_bytes: AtomicU64,
    ratio_tracked: AtomicBool,
}

impl ExtractionBudget {
    /// A fresh budget with zero usage.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Entries charged so far.
    #[must_use]
    pub fn entries(&self) -> u64 {
        self.entries.load(Ordering::Relaxed)
    }

    /// Decompressed bytes charged so far.
    #[must_use]
    pub fn decompressed_bytes(&self) -> u64 {
        self.decompressed_bytes.load(Ordering::Relaxed)
    }

    /// Archive input bytes charged as the ratio denominator.
    #[must_use]
    pub fn input_bytes(&self) -> u64 {
        self.input_bytes.load(Ordering::Relaxed)
    }

    /// Whether the ratio guard is armed for this budget.
    #[must_use]
    pub fn ratio_tracked(&self) -> bool {
        self.ratio_tracked.load(Ordering::Relaxed)
    }

    /// Arm ratio accounting with the total archive input size. Call
    /// once at the top-level extraction.
    pub fn set_input_bytes(&self, bytes: u64) {
        self.input_bytes.store(bytes, Ordering::Relaxed);
        self.ratio_tracked.store(true, Ordering::Relaxed);
    }

    /// Add archive input bytes to the ratio denominator (for formats
    /// whose compressed size is summed per entry).
    pub fn add_input_bytes(&self, bytes: u64) {
        add_saturating(&self.input_bytes, bytes);
        self.ratio_tracked.store(true, Ordering::Relaxed);
    }

    /// Charge `count` entries against [`SecurityPolicy::max_entry_count`].
    ///
    /// # Errors
    ///
    /// [`ArchiveError::Security`] when the cumulative count exceeds the cap.
    pub fn charge_entries(&self, policy: &SecurityPolicy, count: u64) -> Result<(), ArchiveError> {
        let total = add_saturating(&self.entries, count);
        policy.check_entry_count(total)
    }

    /// Charge decompressed output bytes: enforces the cumulative
    /// [`SecurityPolicy::max_total_size`] and, when ratio accounting is
    /// armed, [`SecurityPolicy::max_ratio`] against the input bytes.
    ///
    /// # Errors
    ///
    /// [`ArchiveError::Security`] on a total-size or ratio violation.
    pub fn charge_bytes(
        &self,
        policy: &SecurityPolicy,
        entry_name: &str,
        bytes: u64,
    ) -> Result<(), ArchiveError> {
        let total = add_saturating(&self.decompressed_bytes, bytes);
        if let Some(cap) = policy.max_total_size {
            if total > cap {
                return Err(ArchiveError::Security(format!(
                    "extraction of '{entry_name}' reaches {total} decompressed bytes, over the {cap}-byte budget"
                )));
            }
        }
        if self.ratio_tracked() {
            let input = self.input_bytes();
            policy.check_ratio(total, input).map_err(|err| match err {
                ArchiveError::Security(msg) => {
                    ArchiveError::Security(format!("extraction of '{entry_name}': {msg}"))
                }
                other => other,
            })?;
        }
        Ok(())
    }

    /// Like [`Self::remaining_stream_limit`] but without the per-entry
    /// cap: the remaining archive-wide total and ratio allowance. Used
    /// for solid multi-entry folders (7z, RAR) whose whole-block decode
    /// legitimately spans several entries yet must stay within the
    /// shared extraction budget.
    #[must_use]
    pub fn remaining_total_limit(&self, policy: &SecurityPolicy) -> Option<u64> {
        let mut limit: Option<u64> = None;
        let mut tighten = |cap: u64| {
            limit = Some(limit.map_or(cap, |current| current.min(cap)));
        };
        if let Some(total) = policy.max_total_size {
            tighten(total);
        }
        if self.ratio_tracked() {
            if let Some(ratio) = policy.max_ratio {
                let allowed = self
                    .input_bytes()
                    .saturating_mul(ratio)
                    .max(policy.ratio_grace_bytes);
                tighten(allowed);
            }
        }
        limit.map(|cap| cap.saturating_sub(self.decompressed_bytes()))
    }

    /// Largest number of additional decompressed bytes a single
    /// bounded stream decompression may produce under `policy`,
    /// combining the per-entry cap, remaining total budget and ratio
    /// allowance. `None` means no limit is active.
    #[must_use]
    pub fn remaining_stream_limit(&self, policy: &SecurityPolicy) -> Option<u64> {
        let mut limit: Option<u64> = policy.max_entry_size;
        let mut tighten = |cap: u64| {
            limit = Some(limit.map_or(cap, |current| current.min(cap)));
        };
        if let Some(total) = policy.max_total_size {
            tighten(total.saturating_sub(self.decompressed_bytes()));
        }
        if self.ratio_tracked() {
            if let Some(ratio) = policy.max_ratio {
                // check_ratio allows totals up to max(grace, input * ratio).
                let allowed = self
                    .input_bytes()
                    .saturating_mul(ratio)
                    .max(policy.ratio_grace_bytes);
                tighten(allowed.saturating_sub(self.decompressed_bytes()));
            }
        }
        limit
    }
}

fn add_saturating(counter: &AtomicU64, delta: u64) -> u64 {
    let previous = match counter.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |current| {
        Some(current.saturating_add(delta))
    }) {
        Ok(previous) => previous,
        Err(current) => current,
    };
    previous.saturating_add(delta)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_dot_dot() {
        let p = SecurityPolicy::default();
        assert!(p.validate_entry("../etc/passwd").is_err());
        assert!(p.validate_entry("good/../../escape").is_err());
        assert!(p.validate_entry("a/./b/..").is_err());
    }

    #[test]
    fn rejects_absolute_and_drives() {
        let p = SecurityPolicy::default();
        assert!(p.validate_entry("/etc/passwd").is_err());
        assert!(p.validate_entry("C:\\Windows\\evil").is_err());
        assert!(p.validate_entry("\\\\server\\share").is_err());
    }

    #[test]
    fn root_denoting_names_sanitize_to_skip() {
        let p = SecurityPolicy::default();
        assert_eq!(p.sanitize_entry("./").unwrap(), None);
        assert_eq!(p.sanitize_entry(".").unwrap(), None);
        assert_eq!(p.sanitize_entry("././.").unwrap(), None);
        // validate_entry keeps rejecting them (unchanged public face).
        assert!(p.validate_entry("./").is_err());
        // Real members still resolve.
        assert_eq!(
            p.sanitize_entry("./file.txt").unwrap().as_deref(),
            Some("file.txt")
        );
    }

    #[test]
    fn accepts_clean_names() {
        let p = SecurityPolicy::default();
        assert_eq!(p.validate_entry("dir/file.txt").unwrap(), "dir/file.txt");
        assert_eq!(p.validate_entry("./dir/./f").unwrap(), "dir/f");
    }

    #[test]
    fn opt_outs_work() {
        let p = SecurityPolicy {
            allow_traversal: true,
            ..SecurityPolicy::default()
        };
        assert!(p.validate_entry("../out").is_ok());
    }

    #[test]
    fn rejects_escaping_symlink_targets() {
        let p = SecurityPolicy::default();
        assert!(p.validate_symlink_target("/etc/passwd", "link").is_err());
        assert!(p.validate_symlink_target("..", "link").is_err());
        assert!(p.validate_symlink_target("../sibling", "link").is_err());
        assert!(p.validate_symlink_target("../../x", "dir/link").is_err());
        assert!(p.validate_symlink_target("C:\\evil", "link").is_err());
        assert!(p.validate_symlink_target("\\\\srv\\share", "link").is_err());
        assert!(p.validate_symlink_target("", "link").is_err());
    }

    #[test]
    fn accepts_in_tree_symlink_targets() {
        let p = SecurityPolicy::default();
        assert!(p.validate_symlink_target("data.txt", "link").is_ok());
        assert!(p.validate_symlink_target("./data.txt", "link").is_ok());
        assert!(p
            .validate_symlink_target("other/file.txt", "dir/link")
            .is_ok());
        // ../ tops out at the archive root, still inside the tree.
        assert!(p.validate_symlink_target("../top.txt", "dir/link").is_ok());
    }

    #[test]
    fn symlink_escape_opt_out_works() {
        let p = SecurityPolicy {
            allow_symlink_escape: true,
            ..SecurityPolicy::default()
        };
        assert!(p.validate_symlink_target("/etc/passwd", "link").is_ok());
        assert!(p.validate_symlink_target("../../x", "link").is_ok());
    }

    #[test]
    fn bomb_budgets_fire() {
        let p = SecurityPolicy::default();
        let e = ArchiveEntry::file("big.bin", 0);
        assert!(p.check_decompression_budget((1 << 31) + 1, &e).is_err());
        assert!(p.check_decompression_budget(1024, &e).is_ok());
    }

    #[test]
    fn entry_count_limit_fires_and_can_be_disabled() {
        let p = SecurityPolicy::default();
        assert!(p.check_entry_count(DEFAULT_MAX_ENTRY_COUNT).is_ok());
        assert!(p.check_entry_count(DEFAULT_MAX_ENTRY_COUNT + 1).is_err());
        let unlimited = SecurityPolicy {
            max_entry_count: None,
            ..SecurityPolicy::default()
        };
        assert!(unlimited.check_entry_count(u64::MAX).is_ok());
    }

    #[test]
    fn ratio_grace_floor_avoids_tiny_input_false_positives() {
        let p = SecurityPolicy {
            max_ratio: Some(5),
            ratio_grace_bytes: 1024,
            ..SecurityPolicy::default()
        };
        // 100 bytes out of 1 byte in is a 100:1 ratio, but below the
        // grace floor so it must pass.
        assert!(p.check_ratio(100, 1).is_ok());
        assert!(p.check_ratio(1024, 1).is_ok());
        // One byte past the floor enforces the ratio.
        assert!(p.check_ratio(1025, 1).is_err());
        // Within the ratio above the floor.
        assert!(p.check_ratio(2000, 1000).is_ok());
        assert!(p.check_ratio(5001, 1000).is_err());
        // Zero compressed bytes with output above the floor is an
        // infinite ratio.
        assert!(p.check_ratio(2048, 0).is_err());
    }

    #[test]
    fn ratio_check_can_be_disabled() {
        let p = SecurityPolicy {
            max_ratio: None,
            ..SecurityPolicy::default()
        };
        assert!(p.check_ratio(u64::MAX, 0).is_ok());
    }

    #[test]
    fn per_entry_ratio_uses_declared_compressed_size() {
        let p = SecurityPolicy {
            max_ratio: Some(10),
            ratio_grace_bytes: 64,
            ..SecurityPolicy::default()
        };
        let mut e = ArchiveEntry::file("bomb.bin", 100_000);
        e.compressed_size = Some(10);
        assert!(p.check_decompression_budget(100_000, &e).is_err());
        // Tiny entries under the grace floor still pass.
        e.compressed_size = Some(1);
        assert!(p.check_decompression_budget(32, &e).is_ok());
        // No compressed size recorded -> per-entry ratio skipped.
        e.compressed_size = None;
        assert!(p.check_decompression_budget(100_000, &e).is_ok());
    }

    #[test]
    fn duplicate_and_case_collision_rules() {
        let p = SecurityPolicy::default();
        let mut tracker = PathCollisionTracker::new();
        tracker.register(&p, "dir/file.txt").unwrap();
        assert!(tracker.register(&p, "dir/file.txt").is_err());
        assert!(tracker.register(&p, "DIR/File.txt").is_err());
        assert!(tracker.register(&p, "dir/other.txt").is_ok());
    }

    #[test]
    fn collision_opt_outs_are_independent() {
        let dup_ok = SecurityPolicy {
            allow_duplicate_paths: true,
            ..SecurityPolicy::default()
        };
        let mut tracker = PathCollisionTracker::new();
        tracker.register(&dup_ok, "file").unwrap();
        // Exact duplicate allowed, case collision still rejected.
        assert!(tracker.register(&dup_ok, "file").is_ok());
        assert!(tracker.register(&dup_ok, "FILE").is_err());

        let case_ok = SecurityPolicy {
            allow_case_collisions: true,
            ..SecurityPolicy::default()
        };
        let mut tracker = PathCollisionTracker::new();
        tracker.register(&case_ok, "file").unwrap();
        assert!(tracker.register(&case_ok, "FILE").is_ok());
        assert!(tracker.register(&case_ok, "file").is_err());
    }

    #[test]
    fn shared_budget_tracks_total_entries_and_bytes() {
        let p = SecurityPolicy {
            max_entry_count: Some(3),
            max_total_size: Some(100),
            max_ratio: None,
            ..SecurityPolicy::default()
        };
        let budget = ExtractionBudget::new();
        budget.charge_entries(&p, 2).unwrap();
        assert!(budget.charge_entries(&p, 2).is_err());
        assert_eq!(budget.entries(), 4);

        let budget = ExtractionBudget::new();
        budget.charge_bytes(&p, "a", 60).unwrap();
        assert!(budget.charge_bytes(&p, "b", 41).is_err());
        assert_eq!(budget.decompressed_bytes(), 101);
        // The second charge failed but later smaller charges reflect
        // the cumulative total (the extraction is already aborted).
        assert!(budget.charge_bytes(&p, "c", 0).is_err());
    }

    #[test]
    fn shared_budget_applies_ratio_across_nested_charges() {
        let p = SecurityPolicy {
            max_total_size: None,
            max_ratio: Some(10),
            ratio_grace_bytes: 100,
            ..SecurityPolicy::default()
        };
        let budget = ExtractionBudget::new();
        budget.set_input_bytes(50);
        // 50 * 10 = 500 bytes allowed above the grace floor.
        budget.charge_bytes(&p, "outer", 300).unwrap();
        assert!(budget.charge_bytes(&p, "inner", 300).is_err());
        assert!(budget.ratio_tracked());
    }

    #[test]
    fn stream_limit_accounts_for_every_budget() {
        let p = SecurityPolicy {
            max_total_size: Some(1000),
            max_entry_size: Some(400),
            max_ratio: None,
            ..SecurityPolicy::default()
        };
        let budget = ExtractionBudget::new();
        assert_eq!(budget.remaining_stream_limit(&p), Some(400));
        budget.charge_bytes(&p, "a", 700).unwrap();
        // Total remaining (300) is tighter than the per-entry cap (400).
        assert_eq!(budget.remaining_stream_limit(&p), Some(300));

        let p = SecurityPolicy {
            max_total_size: None,
            max_entry_size: None,
            max_ratio: Some(4),
            ratio_grace_bytes: 100,
            ..SecurityPolicy::default()
        };
        let budget = ExtractionBudget::new();
        budget.set_input_bytes(50);
        // max(grace 100, 50 * 4) = 200.
        assert_eq!(budget.remaining_stream_limit(&p), Some(200));
        budget.charge_bytes(&p, "a", 150).unwrap();
        assert_eq!(budget.remaining_stream_limit(&p), Some(50));
    }
}
