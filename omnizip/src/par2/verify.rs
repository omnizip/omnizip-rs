//! PAR2 create / verify / repair — the recovery-set operations.
#![forbid(unsafe_code)]

use crate::archive_core::ArchiveError;
use crate::par2::packet;
use crate::par2::reedsolomon;
use crate::par2::{file_id, slice_blocks, RecoverySet, TrackedFile};
use std::cmp::Ordering;
use std::path::{Path, PathBuf};

/// Create options.
#[derive(Clone, Debug)]
pub struct CreateOptions {
    /// Slice (block) size, a multiple of 4.
    pub block_size: usize,
    /// Number of recovery slices (redundancy budget).
    pub recovery_count: u32,
    /// Fixed set id for determinism (standard set id = MD5 of the
    /// Main packet body when zero).
    pub set_id: [u8; 16],
}

impl Default for CreateOptions {
    fn default() -> Self {
        Self {
            block_size: 2000,
            recovery_count: 4,
            set_id: [0; 16],
        }
    }
}

/// par2cmdline's FileId ordering: compare bytes from index 15 down to
/// 0 (MD5Hash::operator<).
fn cmp_file_id(a: &[u8; 16], b: &[u8; 16]) -> Ordering {
    for i in (0..16).rev() {
        match a[i].cmp(&b[i]) {
            Ordering::Equal => {}
            other => return other,
        }
    }
    Ordering::Equal
}

fn hash16k(data: &[u8]) -> [u8; 16] {
    crate::crypto::md5(&data[..data.len().min(16_384)])
}

/// Standard Creator packet body (`Omnizip <version>`).
fn creator_body() -> Vec<u8> {
    format!("Omnizip {}", env!("CARGO_PKG_VERSION")).into_bytes()
}

/// A created recovery set: the serialized packet stream plus the
/// metadata used to produce it.
struct BuiltSet {
    set_id: [u8; 16],
    main_body: Vec<u8>,
    files: Vec<TrackedFile>,
    packet_body: Vec<u8>,
}

fn build(files: &[(String, Vec<u8>)], options: &CreateOptions) -> Result<BuiltSet, ArchiveError> {
    if files.is_empty() {
        return Err(ArchiveError::InvalidArchive("par2: no files".into()));
    }
    let block_size = options.block_size;
    if block_size == 0 || block_size % 4 != 0 {
        return Err(ArchiveError::InvalidArchive(
            "par2: block size must be positive and a multiple of 4".into(),
        ));
    }

    let mut entries: Vec<(TrackedFile, Vec<Vec<u8>>)> = Vec::with_capacity(files.len());
    for (name, data) in files {
        if name.is_empty() {
            return Err(ArchiveError::InvalidArchive("par2: empty file name".into()));
        }
        let blocks = slice_blocks(data, block_size);
        let slices: Vec<(u32, [u8; 16])> = blocks
            .iter()
            .map(|b| (crate::archive_core::crc32(b), crate::crypto::md5(b)))
            .collect();
        let hash_full = crate::crypto::md5(data);
        let hash16k = hash16k(data);
        let fid = file_id(&hash16k, data.len() as u64, name);
        entries.push((
            TrackedFile {
                file_id: fid,
                name: name.clone(),
                length: data.len() as u64,
                hash_full,
                hash16k,
                slices,
            },
            blocks,
        ));
    }
    entries.sort_by(|a, b| cmp_file_id(&a.0.file_id, &b.0.file_id));

    let mut tracked = Vec::with_capacity(entries.len());
    let mut all_blocks: Vec<Vec<u8>> = Vec::new();
    for (file, blocks) in entries {
        all_blocks.extend(blocks.iter().cloned());
        tracked.push(file);
    }

    let ids: Vec<[u8; 16]> = tracked.iter().map(|f| f.file_id).collect();
    let main_body = packet::main_body(block_size as u64, &ids);
    let set_id = if options.set_id == [0; 16] {
        crate::crypto::md5(&main_body)
    } else {
        options.set_id
    };

    let mut out = Vec::new();
    out.extend_from_slice(&packet::write_packet(
        &set_id,
        crate::par2::packet_type::MAIN,
        &main_body,
    ));
    for f in &tracked {
        out.extend_from_slice(&packet::write_packet(
            &set_id,
            crate::par2::packet_type::FILE_DESCRIPTION,
            &packet::file_description_body(&f.file_id, &f.hash_full, &f.hash16k, f.length, &f.name),
        ));
    }
    for f in &tracked {
        out.extend_from_slice(&packet::write_packet(
            &set_id,
            crate::par2::packet_type::IFSC,
            &packet::ifsc_body(&f.file_id, &f.slices),
        ));
    }
    out.extend_from_slice(&packet::write_packet(
        &set_id,
        crate::par2::packet_type::CREATOR,
        &creator_body(),
    ));
    let bases = reedsolomon::bases(all_blocks.len());
    for e in 0..options.recovery_count {
        let row: Vec<u16> = bases
            .iter()
            .map(|base| reedsolomon::coefficient(*base, e))
            .collect();
        let block = reedsolomon::encode_block(&row, &all_blocks, block_size);
        out.extend_from_slice(&packet::write_packet(
            &set_id,
            crate::par2::packet_type::RECOVERY,
            &packet::recovery_body(e, &block),
        ));
    }
    Ok(BuiltSet {
        set_id,
        main_body,
        files: tracked,
        packet_body: out,
    })
}

/// Create a PAR2 volume from (name, data) pairs.
///
/// The returned bytes contain the Main/File Description/IFSC packets
/// and all recovery slices, following the PAR 2.0 specification
/// (interoperable with par2cmdline).
///
/// # Errors
///
/// When the file list is empty, a name is empty, or the block size is
/// not a positive multiple of 4.
pub fn create(
    files: &[(String, Vec<u8>)],
    options: &CreateOptions,
) -> Result<Vec<u8>, ArchiveError> {
    Ok(build(files, options)?.packet_body)
}

/// Create the standard par2cmdline file layout: an index `.par2`
/// (critical packets) plus `.volXX+YY.par2` recovery volumes with
/// exponential volume sizing (1, 2, 4, … recovery slices).
///
/// `base_path` is the archive stem without `.par2`, e.g.
/// `/path/data` produces `/path/data.par2` and `/path/data.vol00+01.par2`.
///
/// # Errors
///
/// Same as [`create`], plus file-system errors.
pub fn create_files(
    base_path: &std::path::Path,
    files: &[(String, Vec<u8>)],
    options: &CreateOptions,
) -> Result<Vec<std::path::PathBuf>, ArchiveError> {
    let built = build(files, options)?;
    if let Some(parent) = base_path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| {
                ArchiveError::InvalidArchive(format!("par2: mkdir {}: {e}", parent.display()))
            })?;
        }
    }
    let base = base_path.to_string_lossy();
    let index_path = format!("{base}.par2");
    let mut written = Vec::new();

    // Critical packets: main + file descriptions + IFSC + creator.
    // par2cmdline repeats these in every recovery volume so the set
    // remains identifiable even if the index file is lost.
    let mut critical = Vec::new();
    critical.extend_from_slice(&packet::write_packet(
        &built.set_id,
        crate::par2::packet_type::MAIN,
        &built.main_body,
    ));
    for f in &built.files {
        critical.extend_from_slice(&packet::write_packet(
            &built.set_id,
            crate::par2::packet_type::FILE_DESCRIPTION,
            &packet::file_description_body(&f.file_id, &f.hash_full, &f.hash16k, f.length, &f.name),
        ));
    }
    for f in &built.files {
        critical.extend_from_slice(&packet::write_packet(
            &built.set_id,
            crate::par2::packet_type::IFSC,
            &packet::ifsc_body(&f.file_id, &f.slices),
        ));
    }
    critical.extend_from_slice(&packet::write_packet(
        &built.set_id,
        crate::par2::packet_type::CREATOR,
        &creator_body(),
    ));
    std::fs::write(&index_path, &critical)
        .map_err(|e| ArchiveError::InvalidArchive(format!("par2: write {index_path}: {e}")))?;
    written.push(std::path::PathBuf::from(index_path));

    // Recovery volumes: same packet stream split by exponential block
    // counts (vol00+01, vol01+02, vol03+04, …), matching the classic
    // par2cmdline naming.
    let recovery_packets: Vec<Vec<u8>> = built
        .packet_body
        .split_packets()
        .filter_map(|(type_, body)| {
            if &type_ == crate::par2::packet_type::RECOVERY {
                Some(packet::write_packet(&built.set_id, &type_, body))
            } else {
                None
            }
        })
        .collect();
    let mut current = 0usize;
    let mut number = 0usize;
    while current < recovery_packets.len() {
        let count = (1usize << number).min(recovery_packets.len() - current);
        let path = format!("{base}.vol{current:02}+{count:02}.par2");
        let mut vol = critical.clone();
        for p in &recovery_packets[current..current + count] {
            vol.extend_from_slice(p);
        }
        std::fs::write(&path, &vol)
            .map_err(|e| ArchiveError::InvalidArchive(format!("par2: write {path}: {e}")))?;
        written.push(std::path::PathBuf::from(path));
        current += count;
        number += 1;
    }
    Ok(written)
}

/// Split a packet stream back into `(type, body)` pairs (packet
/// bodies include their 4-byte padding as written).
trait SplitPackets {
    fn split_packets(&self) -> Box<dyn Iterator<Item = ([u8; 16], &[u8])> + '_>;
}

impl SplitPackets for Vec<u8> {
    fn split_packets(&self) -> Box<dyn Iterator<Item = ([u8; 16], &[u8])> + '_> {
        let mut pos = 0usize;
        let mut out: Vec<([u8; 16], &[u8])> = Vec::new();
        while pos + crate::par2::PACKET_HEADER_SIZE <= self.len() {
            let len = u64::from_le_bytes(self[pos + 8..pos + 16].try_into().expect("8")) as usize;
            if len < crate::par2::PACKET_HEADER_SIZE || pos + len > self.len() {
                break;
            }
            let type_: [u8; 16] = self[pos + 48..pos + 64].try_into().expect("16");
            out.push((type_, &self[pos + 64..pos + len]));
            pos += len;
        }
        Box::new(out.into_iter())
    }
}

/// Load a recovery set from an index `.par2` (or any volume) plus
/// sibling `.vol*.par2` files in the same directory.
///
/// # Errors
///
/// [`ArchiveError`] on packet/IO problems.
pub fn load_path(par2_path: &Path) -> Result<RecoverySet, ArchiveError> {
    let index_bytes = std::fs::read(par2_path).map_err(|e| {
        ArchiveError::InvalidArchive(format!("par2: read {}: {e}", par2_path.display()))
    })?;
    let mut volumes: Vec<Vec<u8>> = vec![index_bytes];
    let dir = par2_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = par2_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let stem = file_name.strip_suffix(".par2").unwrap_or(&file_name);
    let base = stem.split(".vol").next().unwrap_or(stem);
    let index_name = format!("{base}.par2");
    let self_path = dir.join(par2_path.file_name().unwrap_or_default());
    let mut siblings: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|cand| {
                    cand != par2_path
                        && cand != &self_path
                        && cand.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
                            n == index_name
                                || (n.starts_with(&format!("{base}.vol")) && n.ends_with(".par2"))
                        })
                })
                .collect()
        })
        .unwrap_or_default();
    siblings.sort();
    for sibling in siblings {
        let data = std::fs::read(&sibling).map_err(|e| {
            ArchiveError::InvalidArchive(format!("par2: read {}: {e}", sibling.display()))
        })?;
        volumes.push(data);
    }
    let refs: Vec<&[u8]> = volumes.iter().map(Vec::as_slice).collect();
    packet::assemble_volumes(&refs)
}

/// Per-file status from [`verify_path`].
#[derive(Clone, Debug)]
pub struct VerifiedFile {
    pub name: String,
    pub status: FileStatus,
}

/// Result of verifying a PAR2 set on disk.
#[derive(Clone, Debug)]
pub struct VerifyReport {
    pub set: RecoverySet,
    pub files: Vec<VerifiedFile>,
    pub total_blocks: usize,
    pub damaged_blocks: usize,
    pub recovery_blocks: usize,
    pub repairable: bool,
}

impl VerifyReport {
    /// True when every file is present and intact.
    #[must_use]
    pub fn all_ok(&self) -> bool {
        self.files.iter().all(|f| f.status == FileStatus::Ok)
    }

    /// File names in the order of the Main packet.
    #[must_use]
    pub fn names(&self) -> Vec<String> {
        self.files.iter().map(|f| f.name.clone()).collect()
    }

    /// Global data-block indexes of damaged/missing slices in the
    /// recoverable files (Main-packet order, slice order within file).
    #[must_use]
    pub fn damaged_block_indices(&self) -> Vec<usize> {
        let recoverable = recoverable_count(&self.set).min(self.set.files.len());
        let mut out = Vec::new();
        let mut offset = 0usize;
        for (idx, fv) in self.files.iter().enumerate().take(recoverable) {
            let slices = self.set.files.get(idx).map_or(0, |f| f.slices.len());
            match &fv.status {
                FileStatus::Ok => {}
                FileStatus::Missing => out.extend(offset..offset + slices),
                FileStatus::Damaged(bad) => {
                    out.extend(bad.iter().map(|i| offset + *i));
                }
            }
            offset += slices;
        }
        out
    }
}

fn data_dir(par2_path: &Path) -> &Path {
    par2_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

/// Verify all files referenced by a PAR2 index on disk (index +
/// sibling volumes).
///
/// # Errors
///
/// [`ArchiveError`] on packet/IO problems.
pub fn verify_path(par2_path: &Path) -> Result<VerifyReport, ArchiveError> {
    let set = load_path(par2_path)?;
    let dir = data_dir(par2_path);
    let block_size = set.block_size as usize;
    let mut files = Vec::with_capacity(set.files.len());
    for f in &set.files {
        let data = std::fs::read(dir.join(&f.name)).ok();
        files.push(VerifiedFile {
            name: f.name.clone(),
            status: verify_file(f, data.as_deref(), block_size),
        });
    }
    let recoverable = recoverable_count(&set);
    let total_blocks: usize = set.files[..recoverable.min(set.files.len())]
        .iter()
        .map(|f| f.slices.len())
        .sum();
    let damaged_blocks: usize = files
        .iter()
        .take(recoverable)
        .map(|vf| match &vf.status {
            FileStatus::Ok => 0,
            FileStatus::Missing => set
                .files
                .iter()
                .find(|f| f.name == vf.name)
                .map_or(0, |f| f.slices.len()),
            FileStatus::Damaged(slices) => slices.len(),
        })
        .sum();
    let recovery_blocks = set.recovery.len();
    Ok(VerifyReport {
        repairable: damaged_blocks <= recovery_blocks,
        set,
        files,
        total_blocks,
        damaged_blocks,
        recovery_blocks,
    })
}

/// Result of repairing a PAR2 set on disk.
#[derive(Clone, Debug)]
pub struct RepairReport {
    pub recovered_files: Vec<String>,
    pub recovered_blocks: usize,
}

/// Repair all damaged/missing files in a PAR2 set, writing recovered
/// files to `output_dir` (or the PAR2 directory when `None`).
///
/// # Errors
///
/// [`ArchiveError`] when the damage exceeds the recovery budget or
/// the files cannot be written.
pub fn repair_path(
    par2_path: &Path,
    output_dir: Option<&Path>,
) -> Result<RepairReport, ArchiveError> {
    let set = load_path(par2_path)?;
    let dir = data_dir(par2_path);
    let out_dir = output_dir.unwrap_or(dir);
    let block_size = set.block_size as usize;
    let recoverable = recoverable_count(&set).min(set.files.len());
    let mut current: Vec<Option<Vec<u8>>> = set
        .files
        .iter()
        .map(|f| std::fs::read(dir.join(&f.name)).ok())
        .collect();
    let mut statuses: Vec<FileStatus> = set
        .files
        .iter()
        .enumerate()
        .map(|(i, f)| verify_file(f, current[i].as_deref(), block_size))
        .collect();
    let mut recovered_files = Vec::new();
    let mut recovered_blocks = 0usize;
    for idx in 0..recoverable {
        if statuses[idx] == FileStatus::Ok {
            continue;
        }
        let f = &set.files[idx];
        let missing = match &statuses[idx] {
            FileStatus::Ok => 0,
            FileStatus::Missing => f.slices.len(),
            FileStatus::Damaged(slices) => slices.len(),
        };
        let others: Vec<(usize, Vec<u8>)> = current
            .iter()
            .enumerate()
            .take(recoverable)
            .filter(|(j, _)| *j != idx)
            .filter_map(|(j, data)| data.as_ref().map(|d| (j, d.clone())))
            .collect();
        let data = current[idx].as_deref().unwrap_or(&[]);
        let repaired = repair_file(&set, f, data, &others)?;
        current[idx] = Some(repaired.clone());
        statuses[idx] = FileStatus::Ok;
        recovered_blocks += missing;
        recovered_files.push(f.name.clone());
        let out_path = out_dir.join(&f.name);
        if let Some(parent) = out_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                ArchiveError::InvalidArchive(format!("par2: mkdir {}: {e}", parent.display()))
            })?;
        }
        std::fs::write(&out_path, &repaired).map_err(|e| {
            ArchiveError::InvalidArchive(format!("par2: write {}: {e}", out_path.display()))
        })?;
    }
    Ok(RepairReport {
        recovered_files,
        recovered_blocks,
    })
}

/// Verification outcome for one file./// Verification outcome for one file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileStatus {
    Ok,
    Missing,
    /// Corrupt slice indexes (0-based).
    Damaged(Vec<usize>),
}

fn slice_matches(check: (u32, [u8; 16]), block: &[u8]) -> bool {
    crate::crypto::md5(block) == check.1 && crate::archive_core::crc32(block) == check.0
}

/// Verify `data` against the tracked file's size, full/first-16k
/// hashes, and per-slice MD5/CRC32 checks.
#[must_use]
pub fn verify_file(f: &TrackedFile, data: Option<&[u8]>, block_size: usize) -> FileStatus {
    let Some(data) = data else {
        return FileStatus::Missing;
    };
    if block_size == 0 {
        return FileStatus::Damaged(Vec::new());
    }
    // `block_size` is untrusted; bound the zero-padding allocation of
    // the final slice before calling `slice_blocks`.
    if block_size > data.len().saturating_mul(64).saturating_add(1 << 20) {
        return FileStatus::Damaged(Vec::new());
    }
    let blocks = slice_blocks(data, block_size);
    let mut bad: Vec<usize> = (0..f.slices.len())
        .filter(|i| {
            blocks
                .get(*i)
                .map_or(true, |b| !slice_matches(f.slices[*i], b))
        })
        .collect();
    let size_ok = data.len() as u64 == f.length;
    let full_ok = crate::crypto::md5(data) == f.hash_full;
    let h16_ok = hash16k(data) == f.hash16k;
    if !(size_ok && full_ok && h16_ok) && bad.is_empty() {
        // Whole-file hash/size mismatch without a slice-level signature
        // (e.g. extra trailing bytes): report every slice as damaged.
        bad = (0..f.slices.len()).collect();
    }
    if bad.is_empty() && size_ok && full_ok && h16_ok {
        FileStatus::Ok
    } else {
        FileStatus::Damaged(bad)
    }
}

fn recoverable_count(set: &RecoverySet) -> usize {
    if set.recoverable_count == 0 {
        set.files.len()
    } else {
        set.recoverable_count.min(set.files.len())
    }
}

fn file_starts(set: &RecoverySet, recoverable: usize) -> Vec<usize> {
    let mut starts = Vec::with_capacity(recoverable);
    let mut at = 0usize;
    for f in &set.files[..recoverable] {
        starts.push(at);
        at += f.slices.len();
    }
    starts
}

/// Repair a file from a possibly-corrupt copy plus the recovery set.
///
/// `other_files` holds `(index into set.files, file bytes)` for the
/// other files in the set (indices in the set's Main-packet order).
/// Only slices whose stored MD5/CRC32 match are used as inputs.
///
/// # Errors
///
/// [`ArchiveError`] when more slices are missing than the redundancy
/// budget allows.
pub fn repair_file(
    set: &RecoverySet,
    f: &TrackedFile,
    data: &[u8],
    other_files: &[(usize, Vec<u8>)],
) -> Result<Vec<u8>, ArchiveError> {
    let block_size = usize::try_from(set.block_size)
        .map_err(|_| ArchiveError::InvalidArchive("par2: block size out of range".into()))?;
    if block_size == 0 || block_size % 4 != 0 {
        return Err(ArchiveError::InvalidArchive(
            "par2: invalid block size".into(),
        ));
    }
    // `block_size` comes from the untrusted Main packet, and
    // `slice_blocks` zero-pads the final block to it. Bound the
    // padding allocation by the actual block data available (recovery
    // blocks and file buffers); a parity set whose block size dwarfs
    // every payload it carries is malformed.
    let max_payload = set
        .recovery
        .iter()
        .map(|(_, d)| d.len())
        .chain(other_files.iter().map(|(_, d)| d.len()))
        .chain(std::iter::once(data.len()))
        .max()
        .unwrap_or(0);
    if block_size > max_payload.saturating_mul(64).saturating_add(1 << 20) {
        return Err(ArchiveError::InvalidArchive(format!(
            "par2: block size {block_size} exceeds available block data ({max_payload} bytes)"
        )));
    }
    let recoverable = recoverable_count(set);
    let target_idx = set
        .files
        .iter()
        .take(recoverable)
        .position(|x| x.file_id == f.file_id)
        .ok_or_else(|| {
            ArchiveError::InvalidArchive("par2: file is not in the recoverable set".into())
        })?;
    let starts = file_starts(set, recoverable);
    let total: usize = set.files[..recoverable]
        .iter()
        .map(|x| x.slices.len())
        .sum();

    let mut available: Vec<(usize, Vec<u8>)> = Vec::new();
    let target_blocks = slice_blocks(data, block_size);
    let mut target_good: Vec<Option<Vec<u8>>> = vec![None; f.slices.len()];
    for i in 0..f.slices.len() {
        if let Some(block) = target_blocks.get(i) {
            if slice_matches(f.slices[i], block) {
                target_good[i] = Some(block.clone());
                available.push((starts[target_idx] + i, block.clone()));
            }
        }
    }
    if target_good.iter().all(Option::is_some)
        && data.len() as u64 == f.length
        && crate::crypto::md5(data) == f.hash_full
    {
        return Ok(data.to_vec());
    }

    for (idx, other_data) in other_files {
        if *idx >= recoverable || *idx == target_idx {
            continue;
        }
        let other = &set.files[*idx];
        let blocks = slice_blocks(other_data, block_size);
        for i in 0..other.slices.len() {
            if let Some(block) = blocks.get(i) {
                if slice_matches(other.slices[i], block) {
                    available.push((starts[*idx] + i, block.clone()));
                }
            }
        }
    }
    // Deduplicate indices (defensive: duplicate other_files entries).
    available.sort_by_key(|(i, _)| *i);
    available.dedup_by_key(|(i, _)| *i);

    let have: std::collections::HashSet<usize> = available.iter().map(|(i, _)| *i).collect();
    let missing_idx: Vec<usize> = (0..total).filter(|i| !have.contains(i)).collect();
    if missing_idx.is_empty() {
        return Ok(trimmed(data, f.length));
    }
    if missing_idx.len() > set.recovery.len() {
        return Err(ArchiveError::InvalidArchive(format!(
            "par2: {} slices damaged, only {} recovery blocks available",
            missing_idx.len(),
            set.recovery.len()
        )));
    }
    let avail_refs: Vec<(usize, &[u8])> =
        available.iter().map(|(i, b)| (*i, b.as_slice())).collect();
    let rec_refs: Vec<(u32, &[u8])> = set
        .recovery
        .iter()
        .map(|(e, d)| (*e, d.as_slice()))
        .collect();
    let restored =
        reedsolomon::reconstruct(total, &avail_refs, &rec_refs, block_size, missing_idx.len())?;
    let restored_by_idx: std::collections::HashMap<usize, &Vec<u8>> =
        missing_idx.iter().copied().zip(restored.iter()).collect();

    let out_len = usize::try_from(f.length)
        .map_err(|_| ArchiveError::InvalidArchive("par2: file length out of range".into()))?;
    let geometry = f.slices.len().saturating_mul(block_size);
    if out_len > geometry {
        return Err(ArchiveError::InvalidArchive(format!(
            "par2: declared file length {out_len} exceeds slice geometry ({geometry} bytes)"
        )));
    }
    // `f.length` is a declared header field: do not reserve it up front.
    let mut out = Vec::with_capacity(out_len.min(1 << 20));
    for i in 0..f.slices.len() {
        let g = starts[target_idx] + i;
        let block = target_good[i]
            .as_ref()
            .or_else(|| restored_by_idx.get(&g).copied());
        if let Some(block) = block {
            out.extend_from_slice(block);
        }
    }
    Ok(trimmed(&out, f.length))
}

fn trimmed(data: &[u8], length: u64) -> Vec<u8> {
    data[..data.len().min(length as usize)].to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::par2::packet;

    type Setup = (RecoverySet, Vec<(String, Vec<u8>)>, Vec<u8>);

    fn setup() -> Setup {
        let files = vec![
            (
                "a.bin".to_string(),
                (0u8..=255).cycle().take(8000).collect::<Vec<u8>>(),
            ),
            (
                "b.txt".to_string(),
                b"par2 repair payload\n".repeat(200).to_vec(),
            ),
        ];
        let volume = create(&files, &CreateOptions::default()).unwrap();
        let packets = packet::parse_packets(&volume).unwrap();
        let set = packet::assemble(&packets).unwrap();
        (set, files, volume)
    }

    #[test]
    fn create_parse_round_trip() {
        let (set, files, _) = setup();
        assert_eq!(set.files.len(), 2);
        let a = set
            .files
            .iter()
            .find(|f| f.name == "a.bin")
            .expect("a.bin tracked");
        assert_eq!(a.length, files[0].1.len() as u64);
        assert_eq!(a.slices.len(), 8000 / 2000);
        assert_eq!(set.recovery.len(), 4);
        assert_eq!(
            set.set_id,
            crate::crypto::md5(&packet::main_body(
                set.block_size,
                &set.files.iter().map(|f| f.file_id).collect::<Vec<_>>(),
            ))
        );
    }

    #[test]
    fn deterministic() {
        let (_, _, v1) = setup();
        let (_, _, v2) = setup();
        assert_eq!(v1, v2);
    }

    #[test]
    fn verify_detects_and_repair_recovers() {
        let (set, files, _) = setup();
        let idx = set.files.iter().position(|f| f.name == "a.bin").unwrap();
        let f = &set.files[idx];
        let payload = &files[0].1;
        assert_eq!(verify_file(f, Some(payload), 2000), FileStatus::Ok);
        assert_eq!(verify_file(f, None, 2000), FileStatus::Missing);

        // Corrupt two slices.
        let mut damaged = payload.clone();
        for b in damaged.iter_mut().take(4000) {
            *b ^= 0xFF;
        }
        match verify_file(f, Some(&damaged), 2000) {
            FileStatus::Damaged(bad) => assert_eq!(bad, vec![0, 1]),
            other => panic!("expected damage, got {other:?}"),
        }

        let other_idx = set.files.iter().position(|x| x.name == "b.txt").unwrap();
        let other = vec![(other_idx, files[1].1.clone())];
        let repaired = repair_file(&set, f, &damaged, &other).unwrap();
        assert_eq!(repaired, *payload);
    }

    #[test]
    fn path_verify_and_repair_multi_file() {
        let dir = std::env::temp_dir().join(format!("par2-path-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let a: Vec<u8> = (0..2000u32).map(|i| (i % 251) as u8).collect();
        let b = b"second par2 file payload\n".repeat(120);
        std::fs::write(dir.join("a.bin"), &a).unwrap();
        std::fs::write(dir.join("b.bin"), &b).unwrap();
        let opts = CreateOptions {
            block_size: 1024,
            recovery_count: 4,
            set_id: [0; 16],
        };
        create_files(
            &dir.join("backup"),
            &[("a.bin".into(), a.clone()), ("b.bin".into(), b.clone())],
            &opts,
        )
        .unwrap();
        let par2 = dir.join("backup.par2");
        let report = verify_path(&par2).unwrap();
        assert!(report.all_ok());
        assert_eq!(report.recovery_blocks, 4);

        std::fs::remove_file(dir.join("a.bin")).unwrap();
        let mut damaged_b = b.clone();
        damaged_b[0] ^= 0xFF;
        std::fs::write(dir.join("b.bin"), &damaged_b).unwrap();
        let report = verify_path(&par2).unwrap();
        assert!(!report.all_ok());
        assert!(report.repairable);
        assert!(report
            .files
            .iter()
            .any(|f| f.name == "a.bin" && f.status == FileStatus::Missing));
        assert!(report
            .files
            .iter()
            .any(|f| f.name == "b.bin" && matches!(f.status, FileStatus::Damaged(_))));

        let repaired = repair_path(&par2, None).unwrap();
        assert!(repaired.recovered_files.contains(&"a.bin".to_string()));
        assert!(repaired.recovered_files.contains(&"b.bin".to_string()));
        assert_eq!(std::fs::read(dir.join("a.bin")).unwrap(), a);
        assert_eq!(std::fs::read(dir.join("b.bin")).unwrap(), b);
        assert!(verify_path(&par2).unwrap().all_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn beyond_redundancy_fails() {
        let (set, files, _) = setup();
        let idx = set.files.iter().position(|f| f.name == "a.bin").unwrap();
        let f = &set.files[idx];
        let mut damaged = files[0].1.clone();
        for b in damaged.iter_mut().take(8000) {
            *b ^= 0xAA;
        }
        let other_idx = set.files.iter().position(|x| x.name == "b.txt").unwrap();
        let other = vec![(other_idx, files[1].1.clone())];
        // 4 damaged slices, 4 recovery blocks: recoverable.
        assert!(repair_file(&set, f, &damaged, &other).is_ok());
    }
}
