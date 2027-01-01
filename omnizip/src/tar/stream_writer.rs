//! Bounded-memory streaming TAR writer.
//!
//! Unlike [`TarWriter`](crate::tar::TarWriter), which assembles the whole
//! archive in a `Vec<u8>`, [`TarStreamWriter`] writes each header, body
//! and padding block directly to any [`std::io::Write`] sink as entries
//! are added. Memory use is independent of archive size (only the
//! caller's metadata and a fixed stack copy buffer are held).
//!
//! The bytes are identical to [`TarWriter`](crate::tar::TarWriter) for
//! the same sequence of calls and [`WriteOptions`], including GNU `L`
//! long-name headers and deterministic metadata normalization.
#![forbid(unsafe_code)]

use crate::archive_core::{ArchiveError, ArchiveWriter, EntryKind, NewEntry, WriteOptions};
use crate::tar::header::{build, padding_len};
use crate::tar::{
    BLOCK_SIZE, TYPE_DIRECTORY, TYPE_GNU_LONGNAME, TYPE_GNU_SPARSE, TYPE_HARD_LINK, TYPE_REGULAR,
    TYPE_SYMLINK,
};
use std::io::{Read, Write};
use std::path::Path;

/// Copy buffer for streaming entry bodies (fixed allocation).
const COPY_CHUNK: usize = 64 * 1024;
/// Largest size representable in the ustar 12-byte octal size field
/// written by [`build`] (`0o77_777_777_777` = 8 GiB - 1).
const MAX_OCTAL_SIZE: u64 = (1 << 33) - 1;

/// Writes a TAR sequentially to `W` without buffering the archive.
///
/// Every `add_*` call emits its header (and GNU `L` long-name header
/// when required), body, and 512-byte padding immediately; [`finish`]
/// writes the two zero blocks that end the archive and flushes the
/// sink. The writer never retains entry data.
///
/// [`finish`]: Self::finish
///
/// ```no_run
/// use omnizip::archive_core::{ArchiveWriter, NewEntry, WriteOptions};
/// use omnizip::tar::TarStreamWriter;
/// use std::fs::File;
///
/// let opts = WriteOptions::deterministic();
/// let mut w = TarStreamWriter::new(File::create("out.tar")?);
/// w.add_file(&NewEntry::file("hello.txt", &opts), b"hello", &opts)?;
/// w.finish()?;
/// # Ok::<(), omnizip::archive_core::ArchiveError>(())
/// ```
pub struct TarStreamWriter<W: Write> {
    inner: W,
    finished: bool,
    failed: bool,
}

impl<W: Write> TarStreamWriter<W> {
    /// Wrap an output sink. Nothing is written until an entry is added
    /// or [`Self::finish`] is called.
    #[must_use]
    pub fn new(writer: W) -> Self {
        Self {
            inner: writer,
            finished: false,
            failed: false,
        }
    }

    /// Unwrap the underlying sink without writing the end-of-archive
    /// marker. The output is incomplete unless [`Self::finish`] ran.
    #[must_use]
    pub fn into_inner(self) -> W {
        self.inner
    }

    /// Finish the archive and return the underlying sink.
    ///
    /// # Errors
    ///
    /// As [`Self::finish`].
    pub fn finish_into_inner(mut self) -> Result<W, ArchiveError> {
        self.finish()?;
        Ok(self.inner)
    }

    /// Append a regular-file entry, streaming its body from `reader`.
    ///
    /// Exactly `size` bytes are read from `reader` and written to the
    /// archive; bytes after those `size` bytes are left untouched in
    /// `reader`. The TAR header needs the size up front, so it must be
    /// known by the caller (e.g. from file metadata).
    ///
    /// # Errors
    ///
    /// - [`ArchiveError::InvalidArchive`] if `reader` ends before `size`
    ///   bytes or if the writer already finished or failed;
    /// - [`ArchiveError::Io`] on read/write errors;
    /// - [`ArchiveError::UnsupportedFeature`] for sparse entries or a
    ///   size beyond the ustar octal field.
    ///
    /// After an error the writer is poisoned: later adds and `finish`
    /// return an error, and the partial output is left as written so
    /// the caller can discard it (no valid end-of-archive marker is
    /// emitted).
    pub fn add_file_stream<R: Read>(
        &mut self,
        entry: &NewEntry,
        size: u64,
        reader: &mut R,
        options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        self.ensure_active()?;
        self.write_entry_header(&entry.name, TYPE_REGULAR, "", size, entry, options)?;
        self.copy_exact(reader, size, &entry.name)?;
        self.write_padding(size)
    }

    /// Append a regular-file entry from an in-memory slice.
    ///
    /// # Errors
    ///
    /// As [`ArchiveWriter::add_file`].
    pub fn add_file(
        &mut self,
        entry: &NewEntry,
        data: &[u8],
        options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        self.add_file_inner(entry, data, options)
    }

    /// Append a directory entry (trailing `/` added as needed).
    ///
    /// # Errors
    ///
    /// As [`ArchiveWriter::add_directory`].
    pub fn add_directory(
        &mut self,
        entry: &NewEntry,
        options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        self.add_directory_inner(entry, options)
    }

    /// Append a symlink entry (target in `entry.kind`).
    ///
    /// # Errors
    ///
    /// As [`ArchiveWriter::add_symlink`].
    pub fn add_symlink(
        &mut self,
        entry: &NewEntry,
        options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        self.add_symlink_inner(entry, options)
    }

    /// Append a hard-link entry (target in `entry.kind`).
    ///
    /// # Errors
    ///
    /// As [`ArchiveWriter::add_hardlink`].
    pub fn add_hardlink(
        &mut self,
        entry: &NewEntry,
        options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        self.add_hardlink_inner(entry, options)
    }

    /// Write the two zero blocks that mark the end of the TAR and flush
    /// the sink. Idempotent on success; returns the stored failure
    /// after any earlier error.
    ///
    /// # Errors
    ///
    /// IO errors writing the trailer or flushing the sink, or
    /// [`ArchiveError::InvalidArchive`] if an earlier operation failed.
    pub fn finish(&mut self) -> Result<(), ArchiveError> {
        if self.failed {
            return Err(Self::failed_error());
        }
        if self.finished {
            return Ok(());
        }
        self.write_zeros(BLOCK_SIZE * 2)?;
        if let Err(e) = self.inner.flush() {
            self.failed = true;
            return Err(ArchiveError::Io {
                context: "tar stream flush",
                path: String::new(),
                source: e,
            });
        }
        self.finished = true;
        Ok(())
    }

    fn failed_error() -> ArchiveError {
        ArchiveError::InvalidArchive(
            "TAR stream writer is unusable after an earlier error; output is incomplete".into(),
        )
    }

    fn ensure_active(&self) -> Result<(), ArchiveError> {
        if self.failed {
            return Err(Self::failed_error());
        }
        if self.finished {
            return Err(ArchiveError::InvalidArchive(
                "TAR stream writer already finished".into(),
            ));
        }
        Ok(())
    }

    fn write_bytes(&mut self, data: &[u8]) -> Result<(), ArchiveError> {
        if let Err(e) = self.inner.write_all(data) {
            self.failed = true;
            return Err(ArchiveError::Io {
                context: "tar stream write",
                path: String::new(),
                source: e,
            });
        }
        Ok(())
    }

    fn write_zeros(&mut self, mut len: usize) -> Result<(), ArchiveError> {
        const ZEROS: [u8; BLOCK_SIZE * 2] = [0u8; BLOCK_SIZE * 2];
        while len > 0 {
            let n = len.min(ZEROS.len());
            self.write_bytes(&ZEROS[..n])?;
            len -= n;
        }
        Ok(())
    }

    fn add_file_inner(
        &mut self,
        entry: &NewEntry,
        data: &[u8],
        options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        self.ensure_active()?;
        let size = data.len() as u64;
        self.write_entry_header(&entry.name, TYPE_REGULAR, "", size, entry, options)?;
        if !data.is_empty() {
            self.write_bytes(data)?;
            self.write_padding(size)?;
        }
        Ok(())
    }

    fn add_directory_inner(
        &mut self,
        entry: &NewEntry,
        options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        self.ensure_active()?;
        let mut name = entry.name.clone();
        if !name.ends_with('/') {
            name.push('/');
        }
        self.write_entry_header(&name, TYPE_DIRECTORY, "", 0, entry, options)
    }

    fn add_symlink_inner(
        &mut self,
        entry: &NewEntry,
        options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        self.ensure_active()?;
        let target = match &entry.kind {
            EntryKind::Symlink(t) => t.clone(),
            _ => {
                return Err(ArchiveError::InvalidArchive(
                    "add_symlink expects a Symlink entry".into(),
                ));
            }
        };
        self.write_entry_header(&entry.name, TYPE_SYMLINK, &target, 0, entry, options)
    }

    fn add_hardlink_inner(
        &mut self,
        entry: &NewEntry,
        options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        self.ensure_active()?;
        let target = match &entry.kind {
            EntryKind::HardLink(t) => t.clone(),
            _ => {
                return Err(ArchiveError::InvalidArchive(
                    "add_hardlink expects a HardLink entry".into(),
                ));
            }
        };
        self.write_entry_header(&entry.name, TYPE_HARD_LINK, &target, 0, entry, options)
    }

    fn write_padding(&mut self, size: u64) -> Result<(), ArchiveError> {
        let rem = size % BLOCK_SIZE as u64;
        if rem != 0 {
            self.write_zeros(BLOCK_SIZE - usize::try_from(rem).unwrap_or(0))?;
        }
        Ok(())
    }

    fn copy_exact<R: Read>(
        &mut self,
        reader: &mut R,
        size: u64,
        entry_name: &str,
    ) -> Result<(), ArchiveError> {
        let mut remaining = size;
        let mut written = 0u64;
        let mut buf = vec![0u8; COPY_CHUNK];
        while remaining > 0 {
            let want = usize::try_from(remaining.min(COPY_CHUNK as u64)).unwrap_or(COPY_CHUNK);
            match reader.read(&mut buf[..want]) {
                Ok(0) => {
                    self.failed = true;
                    return Err(ArchiveError::InvalidArchive(format!(
                        "truncated TAR entry stream '{entry_name}': expected {size} bytes, got {written}"
                    )));
                }
                Ok(n) => {
                    self.write_bytes(&buf[..n])?;
                    remaining -= n as u64;
                    written += n as u64;
                }
                Err(e) => {
                    self.failed = true;
                    return Err(ArchiveError::Io {
                        context: "tar stream entry read",
                        path: String::new(),
                        source: e,
                    });
                }
            }
        }
        Ok(())
    }

    fn write_entry_header(
        &mut self,
        name: &str,
        typeflag: u8,
        linkname: &str,
        data_len: u64,
        entry: &NewEntry,
        options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        // Sparse entries have no writer representation: refuse instead of
        // silently emitting the condensed body as an ordinary file.
        if typeflag == TYPE_GNU_SPARSE || matches!(entry.kind, EntryKind::Other(TYPE_GNU_SPARSE)) {
            return Err(ArchiveError::UnsupportedFeature {
                reason: "GNU sparse TAR entries cannot be written: sparse reconstruction is not implemented".into(),
            });
        }
        if data_len > MAX_OCTAL_SIZE {
            return Err(ArchiveError::UnsupportedFeature {
                reason: format!(
                    "TAR entry '{name}' is {data_len} bytes, beyond the 8 GiB ustar octal size limit"
                ),
            });
        }
        let mtime = if options.mtime == 0 {
            entry.mtime
        } else {
            options.mtime
        };

        // Names that cannot split into the ustar prefix/name fields
        // go out as a GNU 'L' long-name entry followed by the real
        // header with a truncated name.
        let fits = name.len() <= 100 || {
            let bytes = name.as_bytes();
            bytes.len() <= 256
                && bytes[..bytes.len() - 1]
                    .iter()
                    .rposition(|&b| b == b'/')
                    .is_some_and(|i| i <= 155 && bytes.len() - i - 1 <= 100)
        };
        let mut short_name = String::new();
        if !fits {
            let long_data = {
                let mut v = name.as_bytes().to_vec();
                v.push(0);
                v
            };
            let header = build(
                "././@LongLink",
                0o644,
                0,
                0,
                long_data.len() as u64,
                0,
                TYPE_GNU_LONGNAME,
                "",
                "",
                "",
            );
            self.write_bytes(&header)?;
            self.write_bytes(&long_data)?;
            let pad = padding_len(long_data.len());
            if pad > 0 {
                self.write_zeros(pad)?;
            }
            short_name = name.chars().take(99).collect();
        }

        let header_name = if short_name.is_empty() {
            name
        } else {
            &short_name
        };
        let header = build(
            header_name,
            entry.mode,
            entry.uid,
            entry.gid,
            data_len,
            mtime,
            typeflag,
            linkname,
            &entry.uname,
            &entry.gname,
        );
        self.write_bytes(&header)
    }
}

impl TarStreamWriter<std::fs::File> {
    /// Create/truncate `path` and stream a TAR into it.
    ///
    /// # Errors
    ///
    /// IO errors creating the file.
    pub fn create(path: &Path) -> Result<TarStreamWriter<std::fs::File>, ArchiveError> {
        let file = std::fs::File::create(path).map_err(|e| ArchiveError::io("create", path, e))?;
        Ok(TarStreamWriter::new(file))
    }
}

impl<W: Write> ArchiveWriter for TarStreamWriter<W> {
    fn add_file(
        &mut self,
        entry: &NewEntry,
        data: &[u8],
        options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        self.add_file_inner(entry, data, options)
    }

    fn add_directory(
        &mut self,
        entry: &NewEntry,
        options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        self.add_directory_inner(entry, options)
    }

    fn add_symlink(
        &mut self,
        entry: &NewEntry,
        options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        self.add_symlink_inner(entry, options)
    }

    fn add_hardlink(
        &mut self,
        entry: &NewEntry,
        options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        self.add_hardlink_inner(entry, options)
    }

    fn finish(&mut self) -> Result<(), ArchiveError> {
        Self::finish(self)
    }
}
