//! Streaming API for memory-efficient archive processing.
//!
//! Two layers live here:
//!
//! - [`StreamingArchive`] — the **path-backed, bounded-memory** reader for
//!   CAB and CHM files. It parses the container into entry metadata only
//!   and extracts one folder/section (or one entry) at a time, streaming
//!   each file to disk in fixed-size chunks. It never materializes every
//!   file's payload.
//! - [`StreamParser`] — the **legacy in-memory** parser,
//!   kept for API compatibility. [`StreamParser::new`] buffers the archive
//!   and decodes every file into a `Vec<StreamFile>` (one `Vec<u8>` per
//!   file); [`StreamParser::stream_file_data`] iterates those already
//!   materialized slices, and [`StreamParser::extract_streaming`] writes
//!   them chunk by chunk without making another whole-file copy. Use
//!   [`StreamingArchive`] for large archives where memory must stay
//!   bounded.

use std::io::Write;
use std::path::Path;

use crate::cab::Cabinet;
use crate::chm::Chm;
use crate::format_support::detect::{detect_format, FormatKind};
use crate::format_support::error::{Error, Result};

/// Default chunk size (64 KiB).
pub const DEFAULT_CHUNK_SIZE: usize = 65_536;

/// One file surfaced by [`StreamParser`].
///
/// # Memory
///
/// `data` is the complete file content, materialized by
/// [`StreamParser::new`]; legacy in-memory API.
#[derive(Debug, Clone)]
pub struct StreamFile {
    pub name: String,
    pub size: u64,
    pub attributes: u16,
    pub date: u16,
    pub time: u16,
    data: Vec<u8>,
}

impl StreamFile {
    /// The file content.
    #[must_use]
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// Iterate the content in chunks of at most `chunk_size` bytes.
    pub fn stream_data(&self, chunk_size: usize) -> impl Iterator<Item = &[u8]> {
        let chunk_size = chunk_size.max(1);
        self.data.chunks(chunk_size)
    }
}

/// Extraction statistics.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StreamExtractStats {
    pub extracted: usize,
    pub bytes: u64,
    pub failed: usize,
}

/// Write `data` to `path` in `chunk_size` pieces, creating parent
/// directories. No full-file copy is allocated: each piece is written
/// directly from the borrowed slice. Returns the bytes written.
fn write_slice_chunks(path: &Path, data: &[u8], chunk_size: usize) -> Result<u64> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    let mut file = std::fs::File::create(path)?;
    let chunk_size = chunk_size.max(1);
    let mut written = 0u64;
    for chunk in data.chunks(chunk_size) {
        file.write_all(chunk)?;
        written += chunk.len() as u64;
    }
    file.flush()?;
    Ok(written)
}

/// Format-aware **legacy in-memory** streaming parser (CAB and CHM, like
/// the Ruby parser).
///
/// # Memory contract
///
/// This type is named "stream" for historical reasons, but
/// [`StreamParser::new`] is a whole-archive, whole-files API: it copies
/// the archive bytes, parses the container, and materializes every entry
/// into a [`StreamFile`] holding a `Vec<u8>`. [`stream_file_data`]
/// iterates those already-buffered slices and [`extract_streaming`]
/// writes each file chunk by chunk with a fixed-size buffer (no extra
/// whole-file copy), but the file contents remain resident in `self.files`.
///
/// For bounded memory use [`StreamingArchive`], which keeps only entry
/// metadata and decodes one folder/section at a time.
///
/// [`stream_file_data`]: StreamParser::stream_file_data
/// [`extract_streaming`]: StreamParser::extract_streaming
pub struct StreamParser {
    format: FormatKind,
    files: Vec<StreamFile>,
    chunk_size: usize,
}

impl StreamParser {
    /// Detect the format and enumerate the archive files.
    ///
    /// This buffers `data` and every extracted file in memory; see the
    /// type-level memory contract and prefer [`StreamingArchive`] for
    /// bounded memory.
    ///
    /// # Errors
    ///
    /// Returns a parse error for undetected/corrupt formats.
    pub fn new(data: &[u8]) -> Result<Self> {
        Self::new_with_limit(data, None)
    }

    /// [`Self::new`] with a hard cap on each decoded file/folder
    /// stream (`max_output` is passed to the CAB/CHM extractors so a
    /// hostile declared size cannot allocate past it).
    ///
    /// # Errors
    ///
    /// As [`Self::new`], plus an error when a decoded stream exceeds
    /// `max_output`.
    pub fn new_with_limit(data: &[u8], max_output: Option<usize>) -> Result<Self> {
        let format = detect_format(data);
        if !matches!(format, FormatKind::Cab | FormatKind::Chm) {
            return Err(Error::InvalidSignature {
                expected: "CAB or CHM".to_string(),
                got: data
                    .get(..8)
                    .map(|b| format!("{b:x?}"))
                    .unwrap_or_else(|| "empty".to_string()),
            });
        }
        let files = match format {
            FormatKind::Cab => {
                let cabinet = Cabinet::parse(data.to_vec())?;
                let limit = max_output.map(|l| u64::try_from(l).unwrap_or(u64::MAX));
                let extracted = cabinet.extract_all_with_limit(limit)?;
                let mut contents: Vec<Vec<u8>> = vec![Vec::new(); cabinet.files.len()];
                for (index, content) in extracted {
                    if let Some(slot) = contents.get_mut(index) {
                        *slot = content;
                    }
                }
                cabinet
                    .files
                    .iter()
                    .zip(contents)
                    .map(|(file, content)| StreamFile {
                        name: file.name.clone(),
                        size: u64::from(file.size),
                        attributes: file.attributes,
                        date: file.date,
                        time: file.time,
                        data: content,
                    })
                    .collect()
            }
            FormatKind::Chm => {
                let chm = Chm::parse(data.to_vec())?;
                let extracted = chm.extract_all_with_limit(max_output)?;
                chm.files
                    .iter()
                    .zip(extracted)
                    .map(|(file, (_, content))| StreamFile {
                        name: file.filename.clone(),
                        size: file.length,
                        attributes: 0,
                        date: 0,
                        time: 0,
                        data: content,
                    })
                    .collect()
            }
            other => {
                return Err(Error::Unsupported {
                    what: format!("streaming for {other:?} is not supported"),
                })
            }
        };
        Ok(Self {
            format,
            files,
            chunk_size: DEFAULT_CHUNK_SIZE,
        })
    }

    /// The detected archive format.
    #[must_use]
    pub fn format(&self) -> FormatKind {
        self.format
    }

    /// Set the chunk size used by `stream_file_data` / extraction.
    pub fn set_chunk_size(&mut self, chunk_size: usize) -> &mut Self {
        self.chunk_size = chunk_size.max(1);
        self
    }

    /// The enumerated files (all payloads are resident in memory).
    #[must_use]
    pub fn files(&self) -> &[StreamFile] {
        &self.files
    }

    /// Iterate over a file's already-buffered data in chunks.
    pub fn stream_file_data(&self, index: usize) -> Result<impl Iterator<Item = &[u8]>> {
        let file = self.files.get(index).ok_or(Error::OutOfRange {
            kind: "file",
            index,
            count: self.files.len(),
        })?;
        Ok(file.stream_data(self.chunk_size))
    }

    /// Extract every file into `output_dir` chunk by chunk; returns
    /// `(extracted, bytes, failed)` statistics. Per-file failures are
    /// counted rather than aborting the run (Ruby `extract_streaming`).
    ///
    /// Each file is written straight from its buffered slice in
    /// `chunk_size` pieces; no additional whole-file copy is allocated.
    /// The buffered payloads themselves stay in [`StreamParser::files`].
    pub fn extract_streaming(&self, output_dir: &Path) -> StreamExtractStats {
        let mut stats = StreamExtractStats::default();
        for file in &self.files {
            let relative = file.name.replace('\\', "/");
            let relative = relative.trim_start_matches('/');
            if relative.split('/').any(|part| part == "..") {
                stats.failed += 1;
                continue;
            }
            let output_path = output_dir.join(relative);
            match write_slice_chunks(&output_path, file.data(), self.chunk_size) {
                Ok(bytes) => {
                    stats.extracted += 1;
                    stats.bytes += bytes;
                }
                Err(_) => stats.failed += 1,
            }
        }
        stats
    }
}

/// Metadata for one entry of a [`StreamingArchive`] (no payload).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamEntry {
    /// Entry name as stored in the archive.
    pub name: String,
    /// Uncompressed size in bytes.
    pub size: u64,
    /// DOS attribute bits for CAB entries (0 for CHM).
    pub attributes: u16,
    /// DOS date field for CAB entries (0 for CHM).
    pub date: u16,
    /// DOS time field for CAB entries (0 for CHM).
    pub time: u16,
}

enum ArchiveSource {
    Cab(Cabinet),
    Chm(Chm),
}

/// Path-backed, bounded-memory streaming reader for CAB and CHM files.
///
/// # Memory contract
///
/// Unlike [`StreamParser`], `StreamingArchive` never materializes every
/// file at once:
///
/// - [`StreamingArchive::open`] / [`from_bytes`](Self::from_bytes) parse
///   the container and keep the archive bytes (the CAB/CHM parsers read
///   from the archive buffer) plus entry metadata only. No file payload
///   is extracted at construction.
/// - [`extract_to`](Self::extract_to) decodes one CAB folder (or the CHM
///   compressed section) at a time and writes each member's slice to disk
///   in `chunk_size` pieces through a fixed write buffer; peak memory is
///   the archive bytes + the largest single decoded folder/section + one
///   chunk buffer.
/// - [`extract_file_to`](Self::extract_file_to) extracts one entry and
///   releases it before returning.
///
/// The legacy [`StreamParser`] remains available for callers that want all
/// payloads in memory.
pub struct StreamingArchive {
    source: ArchiveSource,
    entries: Vec<StreamEntry>,
    chunk_size: usize,
}

/// Validate an archive member name as a relative path under the output
/// directory: backslashes become `/`, leading slashes are stripped, and
/// empty / `.` / `..` components are rejected.
fn safe_relative(name: &str) -> Option<String> {
    let relative = name.replace('\\', "/");
    let relative = relative.trim_start_matches('/').to_string();
    if relative.is_empty() {
        return None;
    }
    if relative
        .split('/')
        .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return None;
    }
    Some(relative)
}

impl StreamingArchive {
    /// Open a CAB or CHM file from `path` and parse its entry metadata.
    ///
    /// The archive bytes are read once (the CAB/CHM parsers require the
    /// container bytes); entry payloads are not extracted until
    /// [`extract_to`](Self::extract_to) / [`extract_file_to`](Self::extract_file_to).
    ///
    /// # Errors
    ///
    /// I/O errors, signature/format errors for non-CAB/CHM input, or
    /// container parse errors.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let data = std::fs::read(path)?;
        Self::from_bytes(data)
    }

    /// Parse a CAB or CHM archive from owned bytes (no extra archive copy)
    /// and keep entry metadata only.
    ///
    /// # Errors
    ///
    /// Signature/format errors for non-CAB/CHM input or container parse
    /// errors.
    pub fn from_bytes(data: Vec<u8>) -> Result<Self> {
        let format = detect_format(&data);
        let (source, entries) = match format {
            FormatKind::Cab => {
                let cabinet = Cabinet::parse(data)?;
                let entries = cabinet
                    .files
                    .iter()
                    .map(|file| StreamEntry {
                        name: file.name.clone(),
                        size: u64::from(file.size),
                        attributes: file.attributes,
                        date: file.date,
                        time: file.time,
                    })
                    .collect();
                (ArchiveSource::Cab(cabinet), entries)
            }
            FormatKind::Chm => {
                let chm = Chm::parse(data)?;
                let entries = chm
                    .files
                    .iter()
                    .map(|file| StreamEntry {
                        name: file.filename.clone(),
                        size: file.length,
                        attributes: 0,
                        date: 0,
                        time: 0,
                    })
                    .collect();
                (ArchiveSource::Chm(chm), entries)
            }
            _ => {
                return Err(Error::InvalidSignature {
                    expected: "CAB or CHM".to_string(),
                    got: data
                        .get(..8)
                        .map(|b| format!("{b:x?}"))
                        .unwrap_or_else(|| "empty".to_string()),
                })
            }
        };
        Ok(Self {
            source,
            entries,
            chunk_size: DEFAULT_CHUNK_SIZE,
        })
    }

    /// The detected archive format.
    #[must_use]
    pub fn format(&self) -> FormatKind {
        match &self.source {
            ArchiveSource::Cab(_) => FormatKind::Cab,
            ArchiveSource::Chm(_) => FormatKind::Chm,
        }
    }

    /// Set the chunk size used when writing extracted files.
    pub fn set_chunk_size(&mut self, chunk_size: usize) -> &mut Self {
        self.chunk_size = chunk_size.max(1);
        self
    }

    /// Entry metadata in archive order (no payloads are retained).
    #[must_use]
    pub fn entries(&self) -> &[StreamEntry] {
        &self.entries
    }

    /// Extract one entry (by index) to `output_path`, writing it chunk by
    /// chunk through a fixed buffer. Returns the bytes written.
    ///
    /// # Errors
    ///
    /// Out-of-range index, decode errors, or I/O errors.
    pub fn extract_file_to(&self, index: usize, output_path: &Path) -> Result<u64> {
        if index >= self.entries.len() {
            return Err(Error::OutOfRange {
                kind: "file",
                index,
                count: self.entries.len(),
            });
        }
        match &self.source {
            ArchiveSource::Cab(cabinet) => {
                let file = cabinet.files.get(index).ok_or(Error::OutOfRange {
                    kind: "file",
                    index,
                    count: cabinet.files.len(),
                })?;
                let stream = cabinet.folder_stream(usize::from(file.folder))?;
                let start = file.folder_offset as usize;
                let end = start
                    .checked_add(file.size as usize)
                    .ok_or(Error::InvalidField {
                        field: "folder_offset + size",
                        value: file.size,
                    })?;
                let slice = stream.get(start..end).ok_or(Error::UnexpectedEof {
                    what: "file data inside folder stream",
                })?;
                write_slice_chunks(output_path, slice, self.chunk_size)
            }
            ArchiveSource::Chm(chm) => {
                let bytes = chm.extract_file(index)?;
                write_slice_chunks(output_path, &bytes, self.chunk_size)
            }
        }
    }

    /// Extract every entry into `output_dir`.
    ///
    /// CAB folders are decoded once each (members are sliced out and
    /// written in chunks); the CHM compressed section is decoded once
    /// through the borrowed-slice visitor. Per-file failures (unsafe
    /// names, decode errors, I/O errors) are counted in
    /// [`StreamExtractStats::failed`] rather than aborting the run.
    pub fn extract_to(&self, output_dir: &Path) -> StreamExtractStats {
        match &self.source {
            ArchiveSource::Cab(cabinet) => extract_cab_to(cabinet, output_dir, self.chunk_size),
            ArchiveSource::Chm(chm) => extract_chm_to(chm, output_dir, self.chunk_size),
        }
    }
}

fn extract_cab_to(cabinet: &Cabinet, output_dir: &Path, chunk_size: usize) -> StreamExtractStats {
    let mut stats = StreamExtractStats::default();
    let mut seen = vec![false; cabinet.files.len()];
    for (folder_index, _folder) in cabinet.folders.iter().enumerate() {
        let indices: Vec<usize> = cabinet
            .files
            .iter()
            .enumerate()
            .filter(|(_, file)| usize::from(file.folder) == folder_index)
            .map(|(index, _)| index)
            .collect();
        if indices.is_empty() {
            continue;
        }
        match cabinet.folder_stream(folder_index) {
            Ok(stream) => {
                for index in indices {
                    seen[index] = true;
                    let file = &cabinet.files[index];
                    let Some(relative) = safe_relative(&file.name) else {
                        stats.failed += 1;
                        continue;
                    };
                    let start = file.folder_offset as usize;
                    let Some(end) = start.checked_add(file.size as usize) else {
                        stats.failed += 1;
                        continue;
                    };
                    let Some(slice) = stream.get(start..end) else {
                        stats.failed += 1;
                        continue;
                    };
                    let output_path = output_dir.join(relative);
                    match write_slice_chunks(&output_path, slice, chunk_size) {
                        Ok(bytes) => {
                            stats.extracted += 1;
                            stats.bytes += bytes;
                        }
                        Err(_) => stats.failed += 1,
                    }
                }
            }
            Err(_) => {
                for index in indices {
                    seen[index] = true;
                    stats.failed += 1;
                }
            }
        }
    }
    // Files referencing a folder index that does not exist.
    stats.failed += seen.iter().filter(|&&visited| !visited).count();
    stats
}

fn extract_chm_to(chm: &Chm, output_dir: &Path, chunk_size: usize) -> StreamExtractStats {
    let mut stats = StreamExtractStats::default();
    let total = chm.files.len();
    let mut processed = 0usize;
    let result = chm.visit_files(|_index, file, data| {
        processed += 1;
        let Some(relative) = safe_relative(&file.filename) else {
            stats.failed += 1;
            return Ok(());
        };
        let output_path = output_dir.join(relative);
        match write_slice_chunks(&output_path, data, chunk_size) {
            Ok(bytes) => {
                stats.extracted += 1;
                stats.bytes += bytes;
            }
            Err(_) => stats.failed += 1,
        }
        Ok(())
    });
    if result.is_err() {
        // A decode error aborts the visitor; the not-yet-visited entries
        // are counted as failed.
        stats.failed += total.saturating_sub(processed);
    }
    stats
}
