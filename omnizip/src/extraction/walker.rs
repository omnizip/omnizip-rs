//! Single-level archive extraction: the Rust port of the Ruby
//! extraction `Archive#extract` (non-recursive) flow.
//!
//! Mirrors the Ruby extractor registry: gzip/xz decompress and chain
//! into the inner format (raw fallback named after the source file);
//! container formats (zip/tar/cpio/ole/xar) list entries at the root;
//! rpm writes its raw payload under the `{base}.{format}.{ext}` rule;
//! cab extracts directly or, for self-extracting executables, via the
//! embedded-cabinet search. Nested archive entries stay as raw leaf
//! files, exactly like the Ruby single-level flow.
//!
//! Every produced file passes the shared
//! [`SecurityPolicy`](crate::archive_core::security::SecurityPolicy)
//! guards (entry count, duplicate/case collisions, per-entry and
//! cumulative size budgets, ratio with grace floor) and a shared
//! [`ExtractionBudget`] that recursive extraction threads through
//! nested archives.

use crate::archive_core::security::{ExtractionBudget, PathCollisionTracker, SecurityPolicy};
use crate::archive_core::{ArchiveEntry, ArchiveError};
use crate::extraction::detect_bytes;
use crate::extraction::error::{Error, Result};
use std::io::Read;

/// Maximum composite-chain depth (gz/xz wrapping), bounding hostile
/// inputs.
pub const MAX_DEPTH: usize = 16;

/// One extracted file: `path` relative to the extraction root
/// (`/`-separated) and its decoded content.
#[derive(Debug, Clone, PartialEq)]
pub struct ExtractedFile {
    pub path: String,
    pub content: Vec<u8>,
}

/// Shared policy + budget sink for files produced at one extraction
/// layer. Receives files in production order, enforcing collision
/// rules and decompression budgets before any entry is appended.
struct WalkSink<'a> {
    out: &'a mut Vec<ExtractedFile>,
    policy: &'a SecurityPolicy,
    budget: &'a ExtractionBudget,
    tracker: PathCollisionTracker,
}

impl<'a> WalkSink<'a> {
    fn new(
        out: &'a mut Vec<ExtractedFile>,
        policy: &'a SecurityPolicy,
        budget: &'a ExtractionBudget,
    ) -> Self {
        Self {
            out,
            policy,
            budget,
            tracker: PathCollisionTracker::new(),
        }
    }

    /// Push one file, enforcing collisions and decompression budgets.
    /// `entry` supplies the format-declared metadata (compressed size,
    /// name) when available; synthetic metadata is used otherwise.
    fn push(&mut self, path: String, content: Vec<u8>, entry: Option<&ArchiveEntry>) -> Result<()> {
        self.tracker.register(self.policy, &path)?;
        let len = content.len() as u64;
        if let Some(entry) = entry {
            self.policy.check_decompression_budget(len, entry)?;
        } else {
            let synthetic = ArchiveEntry::file(path.clone(), len);
            self.policy.check_decompression_budget(len, &synthetic)?;
        }
        self.budget.charge_bytes(self.policy, &path, len)?;
        self.out.push(ExtractedFile { path, content });
        Ok(())
    }
}

/// Extract `data` (whose file name is `source_name`) into `out`, once.
/// Nested archive entries stay as raw leaf files.
pub fn extract_once(
    data: &[u8],
    source_name: &str,
    depth: usize,
    out: &mut Vec<ExtractedFile>,
) -> Result<()> {
    let policy = SecurityPolicy::default();
    let budget = ExtractionBudget::new();
    budget.set_input_bytes(data.len() as u64);
    extract_once_inner(data, source_name, depth, out, &policy, &budget)
}

/// [`extract_once`] under an explicit policy and shared budget. The
/// caller is responsible for arming ratio accounting on `budget`
/// (`set_input_bytes` / `add_input_bytes`) when it knows the archive
/// input size.
///
/// # Errors
///
/// Propagates extraction and security-policy errors.
pub fn extract_once_with_policy(
    data: &[u8],
    source_name: &str,
    depth: usize,
    out: &mut Vec<ExtractedFile>,
    policy: &SecurityPolicy,
    budget: &ExtractionBudget,
) -> Result<()> {
    extract_once_inner(data, source_name, depth, out, policy, budget)
}

fn extract_once_inner(
    data: &[u8],
    source_name: &str,
    depth: usize,
    out: &mut Vec<ExtractedFile>,
    policy: &SecurityPolicy,
    budget: &ExtractionBudget,
) -> Result<()> {
    if depth > MAX_DEPTH {
        return Err(Error::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("composite chain exceeds {MAX_DEPTH}"),
        )));
    }
    match detect_bytes(data) {
        Some("gzip") => {
            let limit = budget.remaining_stream_limit(policy);
            let decoder = flate2::read::GzDecoder::new(data);
            let inner = read_bounded(decoder, limit, "gzip payload")?;
            extract_inner(&inner, source_name, depth + 1, out, policy, budget)
        }
        Some("xz") => {
            let inner = decompress_xz(data, budget.remaining_stream_limit(policy))?;
            extract_inner(&inner, source_name, depth + 1, out, policy, budget)
        }
        Some("zip") => {
            let mut sink = WalkSink::new(out, policy, budget);
            extract_entries(crate::zip::ZipReader::from_bytes(data)?, &mut sink, |p| p)
        }
        Some("tar") => {
            let mut sink = WalkSink::new(out, policy, budget);
            extract_entries(crate::tar::TarReader::from_bytes(data)?, &mut sink, |p| p)
        }
        Some("cpio") => {
            let mut sink = WalkSink::new(out, policy, budget);
            extract_entries(crate::cpio::CpioReader::from_bytes(data)?, &mut sink, |p| p)
        }
        Some("ar") => {
            let mut sink = WalkSink::new(out, policy, budget);
            extract_entries(crate::ar::ArReader::from_bytes(data)?, &mut sink, |p| p)
        }
        Some("lha") => {
            let mut sink = WalkSink::new(out, policy, budget);
            extract_entries(crate::lha::LhaReader::from_bytes(data)?, &mut sink, |p| p)
        }
        Some("warc") => {
            let mut sink = WalkSink::new(out, policy, budget);
            extract_entries(crate::warc::WarcReader::from_bytes(data)?, &mut sink, |p| p)
        }
        Some("xar") => {
            let mut sink = WalkSink::new(out, policy, budget);
            extract_entries(
                crate::xar::reader::XarReader::from_bytes_with_policy(data, policy)?,
                &mut sink,
                |path| {
                    // Ruby XarExtractor renames every extracted
                    // "Payload" file to "Payload.cpio.gz" after
                    // extraction.
                    if path.rsplit('/').next() == Some("Payload") {
                        format!("{path}.cpio.gz")
                    } else {
                        path
                    }
                },
            )
        }
        Some("ole") => {
            let mut sink = WalkSink::new(out, policy, budget);
            extract_ole(data, &mut sink)
        }
        Some("rpm") => {
            let mut sink = WalkSink::new(out, policy, budget);
            extract_rpm(data, source_name, &mut sink)
        }
        Some("cab") => {
            let mut sink = WalkSink::new(out, policy, budget);
            extract_cab_data(data, &mut sink)
        }
        // Ruby `SevenZipExtractor` handles both: a plain 7z parses at
        // offset zero, a self-extracting executable is located through
        // the embedded-signature scan, and older cab-SFX
        // toolchains fall back to the cab search (NestedCabFallback).
        Some("seven_zip" | "exe") => {
            let mut sink = WalkSink::new(out, policy, budget);
            extract_seven_zip_or_cab(data, &mut sink)
        }
        _ => Err(Error::UnknownArchive {
            path: source_name.to_string(),
        }),
    }
}

/// Ruby `Extractor#extract_inner`: the decompressed data is extracted
/// again when its format has an extractor, or written raw under the
/// source's basename minus its last extension.
fn extract_inner(
    data: &[u8],
    source_name: &str,
    depth: usize,
    out: &mut Vec<ExtractedFile>,
    policy: &SecurityPolicy,
    budget: &ExtractionBudget,
) -> Result<()> {
    match detect_bytes(data) {
        Some("gzip") | Some("xz") | Some("zip") | Some("tar") | Some("cpio") | Some("ar")
        | Some("lha") | Some("warc") | Some("xar") | Some("ole") | Some("rpm") | Some("cab")
        | Some("seven_zip") | Some("exe") => {
            extract_once_inner(data, source_name, depth, out, policy, budget)
        }
        _ => {
            let base = source_name.rsplit_once('.').map_or(source_name, |(b, _)| b);
            let mut sink = WalkSink::new(out, policy, budget);
            sink.push(base.to_string(), data.to_vec(), None)
        }
    }
}

/// Read a stream to end, refusing to allocate more than `limit + 1`
/// bytes when a limit is active.
fn read_bounded<R: std::io::Read>(reader: R, limit: Option<u64>, what: &str) -> Result<Vec<u8>> {
    let mut inner = Vec::new();
    if let Some(limit) = limit {
        let mut limited = reader.take(limit.saturating_add(1));
        limited.read_to_end(&mut inner)?;
        if inner.len() as u64 > limit {
            return Err(Error::Archive(ArchiveError::Security(format!(
                "{what} exceeds the remaining decompression budget of {limit} bytes"
            ))));
        }
    } else {
        let mut reader = reader;
        reader.read_to_end(&mut inner)?;
    }
    Ok(inner)
}

/// Decompress an XZ payload under an optional output cap.
fn decompress_xz(data: &[u8], limit: Option<u64>) -> Result<Vec<u8>> {
    let result = if let Some(limit) = limit {
        let cap = usize::try_from(limit).unwrap_or(usize::MAX);
        crate::lzma::xz_container::xz_decompress_with_limit(data, cap)
    } else {
        crate::lzma::xz_container::xz_decompress(data)
    };
    match result {
        Ok(inner) => Ok(inner),
        Err(e) if limit.is_some() && e.to_string().contains("-byte limit") => {
            Err(Error::Archive(ArchiveError::Security(format!(
                "xz payload exceeds the remaining decompression budget: {e}"
            ))))
        }
        Err(e) => Err(Error::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("xz: {e}"),
        ))),
    }
}

/// Reject path traversal and absolute components; join with `/`.
fn join_path(name: &str) -> Option<String> {
    let name = name.replace('\\', "/");
    if name.starts_with('/') || name.split('/').any(|seg| seg == "..") || name.contains(':') {
        return None;
    }
    Some(name)
}

fn is_dir_entry(kind: &crate::archive_core::EntryKind) -> bool {
    kind == &crate::archive_core::EntryKind::Directory
}

fn extract_entries<R, F>(mut reader: R, sink: &mut WalkSink<'_>, transform: F) -> Result<()>
where
    R: crate::archive_core::ArchiveReader,
    F: Fn(String) -> String,
{
    let entries = crate::archive_core::ArchiveReader::entries(&mut reader)?;
    sink.budget
        .charge_entries(sink.policy, entries.len() as u64)?;
    // Pre-pass: validate every member name and its declared size
    // before reading any entry data, so hostile duplicates/declared
    // bombs fail without materialising payloads. The cumulative
    // declared total and archive-wide ratio are checked here too, so
    // an archive whose entries are each under the per-entry cap but
    // whose total exceeds the shared budget fails before the first
    // payload is decoded.
    let mut member_tracker = PathCollisionTracker::new();
    let mut planned: Vec<Option<String>> = Vec::with_capacity(entries.len());
    let mut declared_total = 0u64;
    let mut compressed_total = Some(0u64);
    for entry in &entries {
        if is_dir_entry(&entry.kind) {
            planned.push(None);
            continue;
        }
        let Some(full) = join_path(&entry.name) else {
            planned.push(None);
            continue;
        };
        let full = transform(full);
        member_tracker.register(sink.policy, &full)?;
        if let Some(declared) = entry.size {
            sink.policy.check_decompression_budget(declared, entry)?;
            declared_total = declared_total.saturating_add(declared);
        }
        match (entry.compressed_size, compressed_total.as_mut()) {
            (Some(compressed), Some(total)) => {
                *total = total.saturating_add(compressed);
            }
            _ => compressed_total = None,
        }
        planned.push(Some(full));
    }
    if let Some(cap) = sink.policy.max_total_size {
        if declared_total > cap {
            return Err(Error::Archive(ArchiveError::Security(format!(
                "archive declares {declared_total} decompressed bytes, over the {cap}-byte budget"
            ))));
        }
    }
    if let Some(total) = compressed_total {
        if let Err(err) = sink.policy.check_ratio(declared_total, total) {
            return Err(Error::Archive(err));
        }
    }
    for (i, entry) in entries.iter().enumerate() {
        let Some(full) = planned[i].as_ref() else {
            continue;
        };
        // Re-check the declared size against the CURRENT remaining
        // budget (after earlier entries were charged) so the cumulative
        // budget error is reported with the shared budget wording.
        if let Some(declared) = entry.size {
            let limit = sink.budget.remaining_stream_limit(sink.policy);
            crate::archive_core::ensure_within_limit(&entry.name, declared, limit)?;
        }
        let content = crate::archive_core::ArchiveReader::read_entry_bounded(
            &mut reader,
            i,
            sink.policy,
            sink.budget,
        )?;
        sink.push(full.clone(), content, Some(entry))?;
    }
    Ok(())
}

fn extract_ole(data: &[u8], sink: &mut WalkSink<'_>) -> Result<()> {
    // MSI databases extract their File-table files through the Media
    // cabinets (embedded `#name` streams); other OLE compound
    // documents keep the raw stream dump (Ruby OleExtractor).
    let limit = sink.budget.remaining_stream_limit(sink.policy);
    if let Ok(files) = extract_msi_files(data, limit) {
        if !files.is_empty() {
            for file in files {
                sink.push(file.path, file.content, None)?;
            }
            return Ok(());
        }
    }
    let reader = crate::ole::reader::OleReader::from_bytes(data)?;
    let mut lookups: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    let mut dumped = Vec::new();
    for (name, is_dir, declared) in reader.stream_paths() {
        if is_dir {
            continue;
        }
        let limit = sink.budget.remaining_stream_limit(sink.policy);
        crate::archive_core::ensure_within_limit(&name, declared, limit)?;
        let content = reader.read_stream_with_limit(&name, limit)?;
        crate::archive_core::ensure_within_limit(&name, content.len() as u64, limit)?;
        let base = sanitize_ole_filename(&name);
        let count = lookups.entry(base.clone()).or_insert(0);
        *count += 1;
        let filename = if *count > 1 {
            format!("{base}{count}")
        } else {
            base
        };
        dumped.push((filename, content));
    }
    // Ruby `rename_archives`: CAB payloads get a `.cab` suffix.
    for (mut filename, content) in dumped {
        if is_cab(&content) {
            filename.push_str(".cab");
        }
        sink.push(filename, content, None)?;
    }
    Ok(())
}

fn extract_msi_files(
    data: &[u8],
    limit: Option<u64>,
) -> std::result::Result<Vec<ExtractedFile>, ()> {
    use crate::ole::msi::MsiReader;

    let msi = MsiReader::from_bytes(data).map_err(|_| ())?;
    let entries = msi.install_entries();
    let media = msi.media_rows();
    if media.is_empty() {
        return Ok(Vec::new());
    }
    let ole = crate::ole::reader::OleReader::from_bytes(data).map_err(|_| ())?;
    let streams = ole.stream_paths();
    let mut by_key: std::collections::BTreeMap<&str, &crate::ole::msi::MsiFileEntry> =
        std::collections::BTreeMap::new();
    for entry in &entries {
        by_key.insert(entry.file_key.as_str(), entry);
    }
    let mut out = Vec::new();
    for row in &media {
        if row.cabinet.is_empty() {
            continue;
        }
        let Some(cab_data) = embedded_cabinet(&ole, &streams, &row.cabinet, limit) else {
            continue;
        };
        let Ok(cab) = crate::cab::Cabinet::parse(cab_data) else {
            continue;
        };
        let Ok(contents) = cab.extract_all_with_limit(limit) else {
            continue;
        };
        for (idx, content) in contents {
            let Some(cab_file) = cab.files.get(idx) else {
                continue;
            };
            let key = basename_of(&cab_file.name);
            let matched = by_key.get(key.as_str()).copied();
            let rel = matched
                .map(|e| e.path.as_str())
                .filter(|p| !p.is_empty())
                .unwrap_or(&key);
            let Some(path) = join_path(rel) else {
                continue;
            };
            out.push(ExtractedFile {
                path: path.clone(),
                content: content.clone(),
            });
            if let Some(entry) = matched {
                let key_name = basename_of(&entry.file_key);
                let target_name = basename_of(&path);
                if !key_name.is_empty() && !key_name.eq_ignore_ascii_case(&target_name) {
                    let alias = match path.rsplit_once('/') {
                        Some((dir, _)) => format!("{dir}/{key_name}"),
                        None => key_name,
                    };
                    if alias != path && !out.iter().any(|f| f.path == alias) {
                        out.push(ExtractedFile {
                            path: alias,
                            content,
                        });
                    }
                }
            }
        }
    }
    Ok(out)
}

fn embedded_cabinet(
    ole: &crate::ole::reader::OleReader,
    streams: &[(String, bool, u64)],
    cabinet: &str,
    limit: Option<u64>,
) -> Option<Vec<u8>> {
    let name = cabinet.strip_prefix('#')?;
    for (path, is_dir, _) in streams {
        if *is_dir {
            continue;
        }
        let encoded: Vec<u16> = path.encode_utf16().collect();
        if crate::ole::msi::decode_stream_name(&encoded) == name {
            if let Ok(data) = ole.read_stream_with_limit(path, limit) {
                if is_cab(&data) {
                    return Some(data);
                }
            }
        }
    }
    for probe in [name.to_string(), cabinet.to_string()] {
        if let Ok(data) = ole.read_stream_with_limit(&probe, limit) {
            if is_cab(&data) {
                return Some(data);
            }
        }
    }
    for prefix in [0x01u8, 0x05u8] {
        let mut units: Vec<u16> = vec![u16::from(prefix)];
        units.extend(
            name.chars()
                .map(|c| u16::try_from(c as u32).unwrap_or(u16::MAX)),
        );
        let probe = String::from_utf16_lossy(&units);
        if let Ok(data) = ole.read_stream_with_limit(&probe, limit) {
            if is_cab(&data) {
                return Some(data);
            }
        }
    }
    None
}

fn basename_of(name: &str) -> String {
    name.rsplit(['/', '\\']).next().unwrap_or(name).to_string()
}

fn is_cab(data: &[u8]) -> bool {
    data.len() >= 8 && &data[0..8] == b"MSCF\x00\x00\x00\x00"
}

fn sanitize_ole_filename(name: &str) -> String {
    let base = basename_of(name);
    base.trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Extract `data` and recursively expand nested archives (detected by
/// content): a nested archive's contents replace it under a directory
/// named after its path. Nested archives that fail to expand stay as
/// leaf files (Ruby `extract_and_replace` rescue rule), except
/// security-policy violations (duplicate paths, entry/size/ratio
/// budgets), which abort the extraction.
///
/// # Errors
///
/// Returns the top-level extraction error, or a security-policy
/// violation surfaced from any nesting level.
pub fn extract_recursive(data: &[u8], source_name: &str) -> Result<Vec<ExtractedFile>> {
    let policy = SecurityPolicy::default();
    extract_recursive_with_policy(data, source_name, &policy)
}

/// [`extract_recursive`] under an explicit policy. One
/// [`ExtractionBudget`] is shared across every nesting level, so the
/// entry-count, total-size and ratio limits bound the whole tree.
///
/// # Errors
///
/// Propagates extraction and security-policy errors.
pub fn extract_recursive_with_policy(
    data: &[u8],
    source_name: &str,
    policy: &SecurityPolicy,
) -> Result<Vec<ExtractedFile>> {
    let budget = ExtractionBudget::new();
    budget.set_input_bytes(data.len() as u64);
    let mut once = Vec::new();
    extract_once_inner(data, source_name, 0, &mut once, policy, &budget)?;
    expand_recursive(once, 0, policy, &budget)
}

/// Recursive expansion over already-extracted files (also used by the
/// directory-walk path in `extraction::archive`). The budget is shared
/// across all nested archives.
pub(crate) fn expand_recursive(
    files: Vec<ExtractedFile>,
    depth: usize,
    policy: &SecurityPolicy,
    budget: &ExtractionBudget,
) -> Result<Vec<ExtractedFile>> {
    let mut out = Vec::new();
    for file in files {
        if depth >= MAX_DEPTH || detect_bytes(&file.content).is_none() {
            out.push(file);
            continue;
        }
        let child_name = basename_of(&file.path);
        let result = (|| -> Result<Vec<ExtractedFile>> {
            let mut once = Vec::new();
            extract_once_inner(&file.content, &child_name, 0, &mut once, policy, budget)?;
            expand_recursive(once, depth + 1, policy, budget)
        })();
        match result {
            Ok(children) => {
                for child in children {
                    out.push(ExtractedFile {
                        path: format!("{}/{}", file.path, child.path),
                        content: child.content,
                    });
                }
            }
            Err(e @ Error::Archive(ArchiveError::Security(_))) => return Err(e),
            Err(_) => out.push(file),
        }
    }
    Ok(out)
}

/// Ruby `RpmExtractor`: the raw payload under
/// `{basename}.{payloadformat}.{compression_ext}` (defaults cpio/gz;
/// "gzip" compresses to the "gz" extension).
fn extract_rpm(data: &[u8], source_name: &str, sink: &mut WalkSink<'_>) -> Result<()> {
    let reader = crate::rpm::reader::RpmReader::from_bytes(data)?;
    let base = source_name.rsplit_once('.').map_or(source_name, |(b, _)| b);
    let compressor = reader.payload_compressor();
    let ext = if compressor == "gzip" {
        "gz"
    } else {
        compressor.as_str()
    };
    let path = format!("{base}.cpio.{ext}");
    sink.push(path, reader.raw_payload().to_vec(), None)
}

/// Ruby `CabExtractor`: search for an embedded cabinet first
/// (self-extracting archives), then parse directly.
fn extract_cab_data(data: &[u8], sink: &mut WalkSink<'_>) -> Result<()> {
    let mut cabinets = crate::cab::Cabinet::search(data);
    if cabinets.is_empty() {
        cabinets.push(crate::cab::Cabinet::parse(data.to_vec()).map_err(cab_error)?);
    }
    for cabinet in &cabinets {
        extract_cabinet(cabinet, sink)?;
    }
    Ok(())
}

/// Ruby `SevenZipExtractor` (handles `seven_zip` and `exe`): extract
/// the 7z at the first embedded signature (offset zero for plain
/// archives), falling back to the cab search for cab-based SFX
/// executables. Signature-less data with neither payload surfaces as
/// an unknown archive.
fn extract_seven_zip_or_cab(data: &[u8], sink: &mut WalkSink<'_>) -> Result<()> {
    let mut seven_zip_error = None;
    if let Some(pos) = seven_zip_signature_offset(data) {
        match crate::sevenzip::reader::SevenZipReader::from_bytes_with_policy(
            &data[pos..],
            sink.policy,
        )
        .map_err(Error::from)
        .and_then(|reader| extract_entries(reader, sink, |p| p))
        {
            Ok(()) => return Ok(()),
            Err(e @ Error::Archive(ArchiveError::Security(_))) => return Err(e),
            Err(e) => seven_zip_error = Some(e),
        }
    }
    let cabinets = crate::cab::Cabinet::search(data);
    if cabinets.is_empty() {
        return Err(seven_zip_error.unwrap_or(Error::UnknownArchive {
            path: "7z or embedded cab payload".to_string(),
        }));
    }
    for cabinet in &cabinets {
        extract_cabinet(cabinet, sink)?;
    }
    Ok(())
}

/// Byte position of the first 7z signature header, if present.
fn seven_zip_signature_offset(data: &[u8]) -> Option<usize> {
    const SIGNATURE: [u8; 6] = [0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C];
    (0..data.len().saturating_sub(SIGNATURE.len()))
        .find(|&i| data[i..i + SIGNATURE.len()] == SIGNATURE)
}

fn extract_cabinet(cabinet: &crate::cab::Cabinet, sink: &mut WalkSink<'_>) -> Result<()> {
    for folder_idx in 0..cabinet.folders.len() {
        let declared: u64 = cabinet
            .files
            .iter()
            .filter(|f| usize::from(f.folder) == folder_idx)
            .fold(0u64, |acc, f| acc.saturating_add(u64::from(f.size)));
        let output_length = cabinet
            .folder_output_length(folder_idx)
            .map_err(cab_error)?;
        let limit = sink.budget.remaining_stream_limit(sink.policy);
        if let Some(limit) = limit {
            let needed = declared.max(output_length);
            if needed > limit {
                return Err(Error::Archive(ArchiveError::Security(format!(
                    "cab folder {folder_idx} declares {needed} bytes, over the remaining {limit}-byte budget"
                ))));
            }
        }
        let stream = match limit {
            Some(limit) => cabinet
                .folder_stream_with_limit(folder_idx, limit)
                .map_err(cab_error)?,
            None => cabinet.folder_stream(folder_idx).map_err(cab_error)?,
        };
        for file in cabinet
            .files
            .iter()
            // Resolved folder links: continuation files land in the
            // folder their member cabinet points at.
            .filter(|f| usize::from(f.folder) == folder_idx)
        {
            let Some(full) = join_path(&file.name) else {
                continue;
            };
            let start = usize::try_from(file.folder_offset).unwrap_or(usize::MAX);
            let size = usize::try_from(file.size).unwrap_or(0);
            // Continuation files carry their full declared size but only
            // their member-local slice of data lives in this cabinet.
            let Some(content) = stream
                .get(start..start.saturating_add(size))
                .map(<[u8]>::to_vec)
            else {
                continue;
            };
            sink.push(full, content, None)?;
        }
    }
    Ok(())
}

fn cab_error(e: impl std::fmt::Display) -> Error {
    Error::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!("cab: {e}"),
    ))
}
