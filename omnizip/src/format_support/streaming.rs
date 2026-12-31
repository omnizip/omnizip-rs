//! Streaming API for memory-efficient archive processing.

use std::path::Path;

use crate::cab::Cabinet;
use crate::chm::Chm;
use crate::format_support::detect::{detect_format, FormatKind};
use crate::format_support::error::{Error, Result};

/// Default chunk size (64 KiB).
pub const DEFAULT_CHUNK_SIZE: usize = 65_536;

/// One file surfaced by [`StreamParser`].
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

/// Format-aware streaming reader (CAB and CHM, like the Ruby parser).
pub struct StreamParser {
    format: FormatKind,
    files: Vec<StreamFile>,
    chunk_size: usize,
}

impl StreamParser {
    /// Detect the format and enumerate the archive files.
    ///
    /// # Errors
    ///
    /// Returns a parse error for undetected/corrupt formats.
    pub fn new(data: &[u8]) -> Result<Self> {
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
                let extracted = cabinet.extract_all()?;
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
                let extracted = chm.extract_all()?;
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

    /// The enumerated files.
    #[must_use]
    pub fn files(&self) -> &[StreamFile] {
        &self.files
    }

    /// Iterate over a file's data in chunks.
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
            let write = || -> Result<()> {
                if let Some(parent) = output_path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let mut buffer = Vec::with_capacity(file.data.len());
                for chunk in file.stream_data(self.chunk_size) {
                    buffer.extend_from_slice(chunk);
                }
                std::fs::write(&output_path, &buffer)?;
                Ok(())
            };
            match write() {
                Ok(()) => {
                    stats.extracted += 1;
                    stats.bytes += file.data.len() as u64;
                }
                Err(_) => stats.failed += 1,
            }
        }
        stats
    }
}
