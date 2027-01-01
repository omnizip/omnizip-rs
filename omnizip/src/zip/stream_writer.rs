//! Bounded-memory streaming ZIP writer.
//!
//! [`ZipStreamWriter`] writes the local header and payload of each
//! entry directly to a seekable sink (local header fields are patched
//! in place once the streaming CRC-32 and sizes are known, so no data
//! descriptors are used and no entry is buffered). Only per-entry
//! central-directory metadata is retained; the archive itself is never
//! held in memory.
//!
//! Supported methods are [`ZipMethod::Store`] and [`ZipMethod::Deflate`].
//! Deflate uses the deterministic streaming dynamic-Huffman encoder,
//! whose raw stream is identical to the in-memory
//! [`ZipWriter`](crate::zip::ZipWriter)'s one-shot Deflate output, so
//! equivalent calls produce byte-identical archives.
#![forbid(unsafe_code)]

use crate::archive_core::formats::gzip::Crc32;
use crate::archive_core::{ArchiveError, ArchiveWriter, EntryKind, NewEntry, WriteOptions};
use crate::libdeflate::deflate_dynamic::DeflateStreamingEncoder;
use crate::zip::writer::{
    dos_datetime, validate_mimetype_bytes, ZipMethod, PACKAGE_DOS_DATE, PACKAGE_DOS_TIME,
};
use crate::zip::{
    ATTR_DIRECTORY, CENTRAL_SIG, EOCD_SIG, FLAG_UTF8, LOCAL_SIG, METHOD_STORE, UNIX_DIR_MODE,
    UNIX_EXTRA_FIELD_TAG, UNIX_FILE_MODE, UNIX_SYMLINK_MODE, VERSION_DEFAULT, VERSION_ZIP64,
    ZIP64_EOCD_SIG, ZIP64_EXTRA_TAG, ZIP64_LOCATOR_SIG,
};
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{Cursor, Read, Seek, SeekFrom, Write};
use std::path::Path;

/// Plaintext/copy chunk size for streaming entries (bounded memory).
const STREAM_CHUNK: usize = 64 * 1024;
const ZIP32_MAX: u64 = u32::MAX as u64;

struct StreamWrittenEntry {
    name: String,
    method: u16,
    real_method: u16,
    flags: u16,
    version_needed: u16,
    dos_time: u16,
    dos_date: u16,
    crc32: u32,
    compressed_size: u64,
    uncompressed_size: u64,
    local_offset: u64,
    external_attrs: u32,
    zip64: bool,
    extra_central: Vec<u8>,
}

/// Writes a ZIP sequentially to a seekable sink without buffering the
/// archive.
///
/// Each `add_*` call writes the local header and streams the payload
/// (Store copies chunks; Deflate passes chunks through
/// [`DeflateStreamingEncoder`]), then seeks back to patch the local
/// header CRC-32 and sizes. [`finish`](Self::finish) writes the central
/// directory, optional ZIP64 records, EOCD, and flushes the sink.
///
/// Memory contract: `O(entries)` central-directory metadata plus a
/// fixed 64 KiB copy buffer and the Deflate encoder's bounded window /
/// pending-block state; no entry body or archive image is retained.
///
/// Limitations (documented in `docs/zip-packages.md`):
/// - only [`ZipMethod::Store`] and [`ZipMethod::Deflate`] are accepted
///   for entry payloads;
/// - no encryption (`with_password` is not offered);
/// - ZIP64 local headers are reserved when the declared uncompressed
///   size is at least 4 GiB; a Deflate stream declared below 4 GiB
///   whose compressed size grows past 4 GiB is rejected (use Store);
/// - any IO/stream/encoder error poisons the writer; `finish` then
///   refuses to emit a central directory so the partial output cannot
///   be mistaken for a valid archive.
///
/// ```no_run
/// use omnizip::archive_core::{ArchiveWriter, NewEntry, WriteOptions};
/// use omnizip::zip::ZipStreamWriter;
/// use std::io::Cursor;
///
/// let opts = WriteOptions::deterministic();
/// let mut w = ZipStreamWriter::new(Cursor::new(Vec::new()));
/// w.add_file(&NewEntry::file("hello.txt", &opts), b"hello", &opts)?;
/// w.finish()?;
/// let bytes: Vec<u8> = w.into_inner().into_inner();
/// # Ok::<(), omnizip::archive_core::ArchiveError>(())
/// ```
pub struct ZipStreamWriter<W: Write + Seek> {
    inner: W,
    entries: Vec<StreamWrittenEntry>,
    method: ZipMethod,
    entry_methods: BTreeMap<String, ZipMethod>,
    package: bool,
    finished: bool,
    failed: bool,
    archive_start: Option<u64>,
}

impl<W: Write + Seek> ZipStreamWriter<W> {
    /// Wrap a seekable sink as a general-purpose ZIP stream writer
    /// (default method [`ZipMethod::Deflate`]).
    #[must_use]
    pub fn new(writer: W) -> Self {
        Self {
            inner: writer,
            entries: Vec::new(),
            method: ZipMethod::Deflate,
            entry_methods: BTreeMap::new(),
            package: false,
            finished: false,
            failed: false,
            archive_start: None,
        }
    }

    /// Wrap a seekable sink in deterministic package mode (IDML / EPUB
    /// OCF): fixed 1980-01-01 DOS timestamp and fixed unix attributes,
    /// insertion order, duplicate/traversal rejection, and the
    /// stored-first `mimetype` rule. Same contract as
    /// [`ZipWriter::package`](crate::zip::ZipWriter::package).
    #[must_use]
    pub fn package(writer: W) -> Self {
        Self {
            package: true,
            ..Self::new(writer)
        }
    }

    /// Whether this writer is in deterministic package mode.
    #[must_use]
    pub const fn is_package(&self) -> bool {
        self.package
    }

    /// Select the default compression method for subsequent entries.
    /// Only [`ZipMethod::Store`] and [`ZipMethod::Deflate`] are
    /// supported for payloads.
    #[must_use]
    pub const fn with_method(mut self, method: ZipMethod) -> Self {
        self.method = method;
        self
    }

    /// Override the compression method for one entry name.
    #[must_use]
    pub fn with_entry_method(mut self, name: impl Into<String>, method: ZipMethod) -> Self {
        self.entry_methods.insert(name.into(), method);
        self
    }

    /// Unwrap the underlying sink without writing the central
    /// directory. The output is incomplete unless [`Self::finish`] ran.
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

    /// Append a regular-file entry from an in-memory slice.
    ///
    /// # Errors
    ///
    /// As [`ArchiveWriter::add_file`], plus
    /// [`ArchiveError::UnsupportedFeature`] for methods other than
    /// Store/Deflate.
    pub fn add_file(
        &mut self,
        entry: &NewEntry,
        data: &[u8],
        options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        if matches!(entry.kind, EntryKind::HardLink(_)) {
            // Hard links carry no payload; mirror `add_hardlink`.
            let mut empty = std::io::empty();
            return self.write_entry_stream(entry, 0, 0, &mut empty, options, None, None);
        }
        let mut reader = Cursor::new(data);
        self.write_entry_stream(
            entry,
            0,
            data.len() as u64,
            &mut reader,
            options,
            Some(data),
            None,
        )
    }

    /// Append a regular-file entry, streaming `size` plaintext bytes
    /// from `reader` directly into the archive.
    ///
    /// Exactly `size` bytes are read from `reader`; bytes after those
    /// are left untouched in `reader`. Only fixed-size chunks are held
    /// while Store copies or Deflate encodes them.
    ///
    /// # Errors
    ///
    /// - [`ArchiveError::InvalidArchive`] if `reader` ends before
    ///   `size` bytes, the writer is finished/failed, or package shape
    ///   is invalid;
    /// - [`ArchiveError::Io`] on read/write/seek errors;
    /// - [`ArchiveError::UnsupportedFeature`] for unsupported methods
    ///   or a ZIP64 threshold crossed without a reserved extra field.
    ///
    /// After an error the writer is poisoned: subsequent adds and
    /// `finish` return an error and no central directory is emitted.
    pub fn add_file_stream<R: Read>(
        &mut self,
        entry: &NewEntry,
        size: u64,
        reader: &mut R,
        options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        self.write_entry_stream(entry, 0, size, reader, options, None, None)
    }

    /// Append a directory entry (trailing `/` added as needed); stored
    /// with zero length.
    ///
    /// # Errors
    ///
    /// As [`ArchiveWriter::add_directory`].
    pub fn add_directory(
        &mut self,
        entry: &NewEntry,
        options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        let mut name = entry.name.clone();
        if !name.ends_with('/') {
            name.push('/');
        }
        let dir_entry = NewEntry {
            name,
            ..entry.clone()
        };
        let mut empty = std::io::empty();
        self.write_entry_stream(&dir_entry, 1, 0, &mut empty, options, Some(&[]), None)
    }

    /// Append a symlink entry (target stored as the entry body, stored
    /// uncompressed by default).
    ///
    /// # Errors
    ///
    /// As [`ArchiveWriter::add_symlink`].
    pub fn add_symlink(
        &mut self,
        entry: &NewEntry,
        options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        let target = match &entry.kind {
            EntryKind::Symlink(t) => t.clone(),
            _ => {
                return Err(ArchiveError::InvalidArchive(
                    "add_symlink expects a Symlink entry".into(),
                ));
            }
        };
        let data = target.as_bytes();
        let mut reader = Cursor::new(data);
        self.write_entry_stream(
            entry,
            0,
            data.len() as u64,
            &mut reader,
            options,
            Some(data),
            Some(ZipMethod::Store),
        )
    }

    /// Append a hard-link entry (unix 0x7875 central extra carries the
    /// target; no body).
    ///
    /// # Errors
    ///
    /// As [`ArchiveWriter::add_hardlink`].
    pub fn add_hardlink(
        &mut self,
        entry: &NewEntry,
        options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        if !matches!(entry.kind, EntryKind::HardLink(_)) {
            return Err(ArchiveError::InvalidArchive(
                "add_hardlink expects a HardLink entry".into(),
            ));
        }
        let mut empty = std::io::empty();
        self.write_entry_stream(entry, 0, 0, &mut empty, options, Some(&[]), None)
    }

    /// Append a regular file to a deterministic package using the
    /// writer's default compression method.
    ///
    /// # Errors
    ///
    /// As [`ZipWriter::add_package_file`](crate::zip::ZipWriter::add_package_file).
    pub fn add_package_file(&mut self, name: &str, data: &[u8]) -> Result<(), ArchiveError> {
        self.add_package_file_inner(name, data, None)
    }

    /// Append a regular file to a deterministic package with an
    /// explicit per-entry compression method.
    ///
    /// # Errors
    ///
    /// As [`ZipWriter::add_package_file_with_method`](crate::zip::ZipWriter::add_package_file_with_method).
    pub fn add_package_file_with_method(
        &mut self,
        name: &str,
        data: &[u8],
        method: ZipMethod,
    ) -> Result<(), ArchiveError> {
        self.add_package_file_inner(name, data, Some(method))
    }

    /// Streaming counterpart of [`Self::add_package_file`]: append a
    /// package file whose `size` plaintext bytes are read from `reader`.
    ///
    /// # Errors
    ///
    /// As [`Self::add_file_stream`], plus package validation errors.
    pub fn add_package_file_stream<R: Read>(
        &mut self,
        name: &str,
        size: u64,
        reader: &mut R,
    ) -> Result<(), ArchiveError> {
        self.add_package_file_stream_inner(name, size, reader, None)
    }

    /// Streaming counterpart of [`Self::add_package_file_with_method`].
    ///
    /// # Errors
    ///
    /// As [`Self::add_package_file_stream`].
    pub fn add_package_file_stream_with_method<R: Read>(
        &mut self,
        name: &str,
        size: u64,
        reader: &mut R,
        method: ZipMethod,
    ) -> Result<(), ArchiveError> {
        self.add_package_file_stream_inner(name, size, reader, Some(method))
    }

    /// Write the package `mimetype` entry: name `mimetype`, stored
    /// uncompressed (method 0), first entry, fixed metadata, no extra
    /// field, unencrypted. `media_type` must be visible ASCII with no
    /// whitespace or trailing newline.
    ///
    /// # Errors
    ///
    /// [`ArchiveError::InvalidArchive`] when the writer already has
    /// entries (mimetype must be first) or `media_type` is empty /
    /// contains whitespace or control bytes.
    pub fn add_mimetype(&mut self, media_type: &str) -> Result<(), ArchiveError> {
        validate_mimetype_bytes(media_type.as_bytes())?;
        self.ensure_active()?;
        if !self.entries.is_empty() {
            return Err(ArchiveError::InvalidArchive(
                "package mimetype must be the first entry".into(),
            ));
        }
        let opts = Self::package_options();
        let entry = NewEntry::file("mimetype", &opts);
        let previous = self
            .entry_methods
            .insert("mimetype".to_string(), ZipMethod::Store);
        let data = media_type.as_bytes();
        let mut reader = Cursor::new(data);
        let result = self.write_entry_stream(
            &entry,
            0,
            data.len() as u64,
            &mut reader,
            &opts,
            Some(data),
            None,
        );
        match previous {
            Some(prev) => {
                self.entry_methods.insert("mimetype".to_string(), prev);
            }
            None => {
                self.entry_methods.remove("mimetype");
            }
        }
        result
    }

    /// Write the EPUB 3 / OCF `mimetype` entry
    /// (`application/epub+zip`, stored first).
    ///
    /// # Errors
    ///
    /// As [`Self::add_mimetype`].
    pub fn add_epub_mimetype(&mut self) -> Result<(), ArchiveError> {
        self.add_mimetype(crate::zip::EPUB_MIMETYPE)
    }

    /// Write the IDML `mimetype` entry
    /// (`application/vnd.adobe.indesign-idml-package`, stored first).
    ///
    /// # Errors
    ///
    /// As [`Self::add_mimetype`].
    pub fn add_idml_mimetype(&mut self) -> Result<(), ArchiveError> {
        self.add_mimetype(crate::zip::IDML_MIMETYPE)
    }

    /// Write the central directory, ZIP64 records when needed, EOCD,
    /// and flush the sink. Idempotent on success; after any earlier
    /// error returns an error without emitting a central directory.
    ///
    /// # Errors
    ///
    /// IO errors writing/flushing the sink, or
    /// [`ArchiveError::InvalidArchive`] on an earlier failure or a
    /// broken package invariant.
    pub fn finish(&mut self) -> Result<(), ArchiveError> {
        if self.failed {
            return Err(Self::failed_error());
        }
        if self.finished {
            return Ok(());
        }
        if self.package {
            self.validate_package()?;
        }
        let (_, cd_offset) = self.archive_position()?;
        let mut cd_size = 0u64;
        let zip64_needed = cd_offset >= ZIP32_MAX
            || self.entries.len() >= u16::MAX as usize
            || self
                .entries
                .iter()
                .any(|e| e.zip64 || e.local_offset >= ZIP32_MAX);

        for i in 0..self.entries.len() {
            let rec = {
                let e = &self.entries[i];
                let name = e.name.as_bytes();
                let mut extra: Vec<u8> = e.extra_central.clone();
                if e.zip64 || e.local_offset >= ZIP32_MAX {
                    extra.extend_from_slice(&ZIP64_EXTRA_TAG.to_le_bytes());
                    extra.extend_from_slice(&(if e.zip64 { 24u16 } else { 8u16 }).to_le_bytes());
                    if e.zip64 {
                        extra.extend_from_slice(&e.uncompressed_size.to_le_bytes());
                        extra.extend_from_slice(&e.compressed_size.to_le_bytes());
                    }
                    extra.extend_from_slice(&e.local_offset.to_le_bytes());
                }
                let record_len = 46 + name.len() + extra.len();
                let mut rec = Vec::with_capacity(record_len);
                rec.extend_from_slice(&CENTRAL_SIG.to_le_bytes());
                rec.extend_from_slice(&((3 << 8) | e.version_needed).to_le_bytes());
                rec.extend_from_slice(&e.version_needed.to_le_bytes());
                rec.extend_from_slice(&e.flags.to_le_bytes());
                rec.extend_from_slice(&e.method.to_le_bytes());
                rec.extend_from_slice(&e.dos_time.to_le_bytes());
                rec.extend_from_slice(&e.dos_date.to_le_bytes());
                rec.extend_from_slice(&e.crc32.to_le_bytes());
                rec.extend_from_slice(&(e.compressed_size.min(ZIP32_MAX) as u32).to_le_bytes());
                rec.extend_from_slice(&(e.uncompressed_size.min(ZIP32_MAX) as u32).to_le_bytes());
                rec.extend_from_slice(&(name.len() as u16).to_le_bytes());
                rec.extend_from_slice(&(extra.len() as u16).to_le_bytes());
                rec.extend_from_slice(&0u16.to_le_bytes());
                rec.extend_from_slice(&0u16.to_le_bytes());
                rec.extend_from_slice(&0u16.to_le_bytes());
                rec.extend_from_slice(&e.external_attrs.to_le_bytes());
                rec.extend_from_slice(&(e.local_offset.min(ZIP32_MAX) as u32).to_le_bytes());
                rec.extend_from_slice(name);
                rec.extend_from_slice(&extra);
                rec
            };
            self.write_raw(&rec)?;
            cd_size += rec.len() as u64;
        }

        if zip64_needed {
            let zip64_eocd_offset = cd_offset + cd_size;
            let mut z = Vec::with_capacity(56);
            z.extend_from_slice(&ZIP64_EOCD_SIG.to_le_bytes());
            z.extend_from_slice(&44u64.to_le_bytes());
            z.extend_from_slice(&((3 << 8) | VERSION_ZIP64).to_le_bytes());
            z.extend_from_slice(&VERSION_ZIP64.to_le_bytes());
            z.extend_from_slice(&0u32.to_le_bytes());
            z.extend_from_slice(&0u32.to_le_bytes());
            z.extend_from_slice(&(self.entries.len() as u64).to_le_bytes());
            z.extend_from_slice(&(self.entries.len() as u64).to_le_bytes());
            z.extend_from_slice(&cd_size.to_le_bytes());
            z.extend_from_slice(&cd_offset.to_le_bytes());
            z.extend_from_slice(&ZIP64_LOCATOR_SIG.to_le_bytes());
            z.extend_from_slice(&0u32.to_le_bytes());
            z.extend_from_slice(&zip64_eocd_offset.to_le_bytes());
            z.extend_from_slice(&1u32.to_le_bytes());
            self.write_raw(&z)?;
        }

        let mut eocd = Vec::with_capacity(22);
        eocd.extend_from_slice(&EOCD_SIG.to_le_bytes());
        eocd.extend_from_slice(&0u16.to_le_bytes());
        eocd.extend_from_slice(&0u16.to_le_bytes());
        eocd.extend_from_slice(&(self.entries.len().min(u16::MAX as usize) as u16).to_le_bytes());
        eocd.extend_from_slice(&(self.entries.len().min(u16::MAX as usize) as u16).to_le_bytes());
        eocd.extend_from_slice(&(cd_size.min(ZIP32_MAX) as u32).to_le_bytes());
        eocd.extend_from_slice(&(cd_offset.min(ZIP32_MAX) as u32).to_le_bytes());
        eocd.extend_from_slice(&0u16.to_le_bytes());
        self.write_raw(&eocd)?;

        if let Err(e) = self.inner.flush() {
            self.failed = true;
            return Err(ArchiveError::Io {
                context: "zip stream flush",
                path: String::new(),
                source: e,
            });
        }
        self.finished = true;
        Ok(())
    }

    fn package_options() -> WriteOptions {
        WriteOptions::preserving()
    }

    fn add_package_file_inner(
        &mut self,
        name: &str,
        data: &[u8],
        method: Option<ZipMethod>,
    ) -> Result<(), ArchiveError> {
        self.ensure_active()?;
        let opts = Self::package_options();
        let entry = NewEntry::file(name, &opts);
        let previous = method.map(|m| self.entry_methods.insert(name.to_string(), m));
        let mut reader = Cursor::new(data);
        let result = self.write_entry_stream(
            &entry,
            0,
            data.len() as u64,
            &mut reader,
            &opts,
            Some(data),
            None,
        );
        if method.is_some() {
            match previous {
                Some(Some(prev)) => {
                    self.entry_methods.insert(name.to_string(), prev);
                }
                Some(None) => {
                    self.entry_methods.remove(name);
                }
                None => {}
            }
        }
        result
    }

    fn add_package_file_stream_inner<R: Read>(
        &mut self,
        name: &str,
        size: u64,
        reader: &mut R,
        method: Option<ZipMethod>,
    ) -> Result<(), ArchiveError> {
        self.ensure_active()?;
        let opts = Self::package_options();
        let entry = NewEntry::file(name, &opts);
        let previous = method.map(|m| self.entry_methods.insert(name.to_string(), m));
        let result = self.write_entry_stream(&entry, 0, size, reader, &opts, None, None);
        if method.is_some() {
            match previous {
                Some(Some(prev)) => {
                    self.entry_methods.insert(name.to_string(), prev);
                }
                Some(None) => {
                    self.entry_methods.remove(name);
                }
                None => {}
            }
        }
        result
    }

    fn failed_error() -> ArchiveError {
        ArchiveError::InvalidArchive(
            "ZIP stream writer is unusable after an earlier error; output is incomplete".into(),
        )
    }

    fn ensure_active(&self) -> Result<(), ArchiveError> {
        if self.failed {
            return Err(Self::failed_error());
        }
        if self.finished {
            return Err(ArchiveError::InvalidArchive(
                "ZIP stream writer already finished".into(),
            ));
        }
        Ok(())
    }

    fn write_raw(&mut self, data: &[u8]) -> Result<(), ArchiveError> {
        if let Err(e) = self.inner.write_all(data) {
            self.failed = true;
            return Err(ArchiveError::Io {
                context: "zip stream write",
                path: String::new(),
                source: e,
            });
        }
        Ok(())
    }

    fn seek_raw(&mut self, pos: SeekFrom) -> Result<u64, ArchiveError> {
        match self.inner.seek(pos) {
            Ok(p) => Ok(p),
            Err(e) => {
                self.failed = true;
                Err(ArchiveError::Io {
                    context: "zip stream seek",
                    path: String::new(),
                    source: e,
                })
            }
        }
    }

    /// Current absolute sink position. Requires a working `Seek`.
    fn current_position(&mut self) -> Result<u64, ArchiveError> {
        match self.inner.stream_position() {
            Ok(p) => Ok(p),
            Err(e) => {
                self.failed = true;
                Err(ArchiveError::Io {
                    context: "zip stream seek",
                    path: String::new(),
                    source: e,
                })
            }
        }
    }

    /// Return `(archive_start, offset_from_archive_start)`, fixing the
    /// archive start at the sink's current position on first use so a
    /// writer wrapping a non-zero-position sink still emits correct
    /// relative ZIP offsets.
    fn archive_position(&mut self) -> Result<(u64, u64), ArchiveError> {
        let pos = self.current_position()?;
        let start = if let Some(s) = self.archive_start {
            s
        } else {
            self.archive_start = Some(pos);
            pos
        };
        Ok((start, pos - start))
    }

    fn validate_package_entry(
        &self,
        entry: &NewEntry,
        method: u16,
        is_special: bool,
        data: Option<&[u8]>,
    ) -> Result<(), ArchiveError> {
        crate::archive_core::security::SecurityPolicy::default().validate_entry(&entry.name)?;
        if self.entries.iter().any(|e| e.name == entry.name) {
            return Err(ArchiveError::InvalidArchive(format!(
                "duplicate package entry '{}'",
                entry.name
            )));
        }
        if entry.name == "mimetype" {
            if !self.entries.is_empty() {
                return Err(ArchiveError::InvalidArchive(
                    "package mimetype must be the first entry".into(),
                ));
            }
            if is_special {
                return Err(ArchiveError::InvalidArchive(
                    "package mimetype must be a regular stored file".into(),
                ));
            }
            if method != METHOD_STORE {
                return Err(ArchiveError::InvalidArchive(format!(
                    "package mimetype must be stored uncompressed (method 0), got method {method}"
                )));
            }
            if let Some(data) = data {
                validate_mimetype_bytes(data)?;
            }
        }
        Ok(())
    }

    fn validate_package(&self) -> Result<(), ArchiveError> {
        for (index, entry) in self.entries.iter().enumerate() {
            if entry.name == "mimetype" {
                if index != 0 {
                    return Err(ArchiveError::InvalidArchive(
                        "package mimetype must be the first entry".into(),
                    ));
                }
                if entry.method != METHOD_STORE || entry.real_method != METHOD_STORE {
                    return Err(ArchiveError::InvalidArchive(
                        "package mimetype must be stored uncompressed and unencrypted".into(),
                    ));
                }
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    fn write_entry_stream(
        &mut self,
        entry: &NewEntry,
        kind_marker: u8,
        size: u64,
        reader: &mut dyn Read,
        options: &WriteOptions,
        known_data: Option<&[u8]>,
        default_method_override: Option<ZipMethod>,
    ) -> Result<(), ArchiveError> {
        self.ensure_active()?;
        let is_dir = kind_marker == 1;
        let is_link = matches!(entry.kind, EntryKind::Symlink(_));
        let hardlink_target = match &entry.kind {
            EntryKind::HardLink(t) => Some(t.clone()),
            _ => None,
        };
        let is_hardlink = hardlink_target.is_some();
        // Hard links carry no payload; mirror the in-memory writer's
        // forced empty body.
        let size = if is_hardlink { 0 } else { size };

        let requested_method = if is_dir || is_hardlink {
            ZipMethod::Store
        } else {
            let default = default_method_override.unwrap_or(self.method);
            self.entry_methods
                .get(&entry.name)
                .copied()
                .unwrap_or(default)
        };
        if !matches!(requested_method, ZipMethod::Store | ZipMethod::Deflate) {
            return Err(ArchiveError::UnsupportedFeature {
                reason: format!(
                    "ZipStreamWriter supports Store and Deflate only (entry '{}' requested {requested_method:?})",
                    entry.name
                ),
            });
        }
        let method = if is_dir || is_hardlink {
            METHOD_STORE
        } else {
            requested_method.code()
        };
        if self.package {
            self.validate_package_entry(
                entry,
                method,
                is_dir || is_link || is_hardlink,
                known_data,
            )?;
            if entry.name == "mimetype" && size == 0 && known_data.is_none() {
                validate_mimetype_bytes(&[])?;
            }
        }

        let flags = FLAG_UTF8;
        let version = if is_dir || is_hardlink {
            VERSION_DEFAULT
        } else {
            requested_method.version_needed()
        };
        let (dos_time, dos_date) = if self.package {
            (PACKAGE_DOS_TIME, PACKAGE_DOS_DATE)
        } else {
            let mtime = if options.mtime == 0 {
                entry.mtime
            } else {
                options.mtime
            };
            dos_datetime(mtime)
        };
        let mut extra_central: Vec<u8> = Vec::new();
        if let Some(target) = &hardlink_target {
            let mut body = vec![1u8, 0, 0];
            body.extend_from_slice(target.as_bytes());
            extra_central.extend_from_slice(&UNIX_EXTRA_FIELD_TAG.to_le_bytes());
            extra_central.extend_from_slice(&(body.len() as u16).to_le_bytes());
            extra_central.extend_from_slice(&body);
        }

        let (archive_start, local_offset) = self.archive_position()?;
        // Reserve the ZIP64 local extra field exactly when the final
        // ZipWriter decision will include it: declared uncompressed
        // size >= 4 GiB, or Store (where compressed == uncompressed).
        let reserved_zip64 = size >= ZIP32_MAX;
        let extra_initial = local_zip64_extra(reserved_zip64, size, 0);
        let initial_header = build_local_header(
            &entry.name,
            version,
            flags,
            method,
            dos_time,
            dos_date,
            0,
            0,
            0,
            &extra_initial,
        );
        let header_len = initial_header.len();
        self.write_raw(&initial_header)?;

        let mut crc = Crc32::new();
        let mut csize = 0u64;
        let mut written = 0u64;
        let mut remaining = size;
        let mut buf = vec![0u8; STREAM_CHUNK];
        let use_deflate = requested_method == ZipMethod::Deflate && !is_dir && !is_hardlink;
        let mut deflater = if use_deflate {
            Some(DeflateStreamingEncoder::new())
        } else {
            None
        };
        let check_mimetype = self.package && entry.name == "mimetype";

        while remaining > 0 {
            let want = usize::try_from(remaining.min(STREAM_CHUNK as u64)).unwrap_or(STREAM_CHUNK);
            let n = match reader.read(&mut buf[..want]) {
                Ok(0) => {
                    self.failed = true;
                    return Err(ArchiveError::InvalidArchive(format!(
                        "truncated ZIP entry stream '{}': expected {size} bytes, got {written}",
                        entry.name
                    )));
                }
                Ok(n) => n,
                Err(e) => {
                    self.failed = true;
                    return Err(ArchiveError::Io {
                        context: "zip stream entry read",
                        path: String::new(),
                        source: e,
                    });
                }
            };
            let chunk = &buf[..n];
            if check_mimetype && chunk.iter().any(|&b| !(0x21..=0x7E).contains(&b)) {
                self.failed = true;
                return Err(ArchiveError::InvalidArchive(
                    "package mimetype must be visible ASCII with no whitespace or newline".into(),
                ));
            }
            crc.update(chunk);
            if let Some(enc) = deflater.as_mut() {
                let out = enc.write(chunk);
                if !out.is_empty() {
                    self.write_raw(&out)?;
                    csize += out.len() as u64;
                }
            } else {
                self.write_raw(chunk)?;
                csize += n as u64;
            }
            written += n as u64;
            remaining -= n as u64;
        }
        if let Some(enc) = deflater {
            let tail = match enc.finish() {
                Ok(tail) => tail,
                Err(e) => {
                    self.failed = true;
                    return Err(ArchiveError::InvalidArchive(format!("deflate: {e}")));
                }
            };
            if !tail.is_empty() {
                self.write_raw(&tail)?;
                csize += tail.len() as u64;
            }
        }

        let actual_zip64 = csize >= ZIP32_MAX || size >= ZIP32_MAX;
        if actual_zip64 != reserved_zip64 {
            self.failed = true;
            return Err(ArchiveError::UnsupportedFeature {
                reason: format!(
                    "streaming entry '{}' crossed the ZIP64 size threshold after a non-ZIP64 local header was written (compressed {csize} bytes); use Store or split the entry",
                    entry.name
                ),
            });
        }
        let content_crc = crc.finalize();
        let extra_final = local_zip64_extra(actual_zip64, size, csize);
        let final_header = build_local_header(
            &entry.name,
            version,
            flags,
            method,
            dos_time,
            dos_date,
            content_crc,
            csize,
            size,
            &extra_final,
        );
        debug_assert_eq!(final_header.len(), header_len);
        let data_end = archive_start + local_offset + header_len as u64 + csize;
        self.seek_raw(SeekFrom::Start(archive_start + local_offset))?;
        self.write_raw(&final_header)?;
        self.seek_raw(SeekFrom::Start(data_end))?;

        let external_attrs = if self.package {
            if is_dir {
                UNIX_DIR_MODE | ATTR_DIRECTORY
            } else if is_link {
                UNIX_SYMLINK_MODE
            } else {
                UNIX_FILE_MODE
            }
        } else if is_dir {
            UNIX_DIR_MODE | ATTR_DIRECTORY
        } else if is_link {
            UNIX_SYMLINK_MODE
        } else {
            UNIX_FILE_MODE | (entry.mode << 16)
        };

        self.entries.push(StreamWrittenEntry {
            name: entry.name.clone(),
            method,
            real_method: method,
            flags,
            version_needed: if actual_zip64 {
                VERSION_ZIP64.max(version)
            } else {
                version
            },
            dos_time,
            dos_date,
            crc32: content_crc,
            compressed_size: csize,
            uncompressed_size: size,
            local_offset,
            external_attrs,
            zip64: actual_zip64,
            extra_central,
        });
        Ok(())
    }
}

impl ZipStreamWriter<File> {
    /// Create/truncate `path` and stream a general ZIP into it.
    ///
    /// # Errors
    ///
    /// IO errors creating the file.
    pub fn create(path: &Path) -> Result<ZipStreamWriter<File>, ArchiveError> {
        let file = File::create(path).map_err(|e| ArchiveError::io("create", path, e))?;
        Ok(ZipStreamWriter::new(file))
    }

    /// Create/truncate `path` and stream a deterministic package into
    /// it. See [`Self::package`].
    ///
    /// # Errors
    ///
    /// IO errors creating the file.
    pub fn create_package(path: &Path) -> Result<ZipStreamWriter<File>, ArchiveError> {
        let file = File::create(path).map_err(|e| ArchiveError::io("create", path, e))?;
        Ok(ZipStreamWriter::package(file))
    }

    /// Open an existing file (creating it if absent) and overwrite it
    /// with a general ZIP.
    ///
    /// # Errors
    ///
    /// IO errors opening the file.
    pub fn open(path: &Path) -> Result<ZipStreamWriter<File>, ArchiveError> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .map_err(|e| ArchiveError::io("open", path, e))?;
        Ok(ZipStreamWriter::new(file))
    }

    /// Open an existing file (creating it if absent) and overwrite it
    /// with a deterministic package. See [`Self::package`].
    ///
    /// # Errors
    ///
    /// IO errors opening the file.
    pub fn open_package(path: &Path) -> Result<ZipStreamWriter<File>, ArchiveError> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
            .map_err(|e| ArchiveError::io("open", path, e))?;
        Ok(ZipStreamWriter::package(file))
    }
}

impl<W: Write + Seek> ArchiveWriter for ZipStreamWriter<W> {
    fn add_file(
        &mut self,
        entry: &NewEntry,
        data: &[u8],
        options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        Self::add_file(self, entry, data, options)
    }

    fn add_directory(
        &mut self,
        entry: &NewEntry,
        options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        Self::add_directory(self, entry, options)
    }

    fn add_symlink(
        &mut self,
        entry: &NewEntry,
        options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        Self::add_symlink(self, entry, options)
    }

    fn add_hardlink(
        &mut self,
        entry: &NewEntry,
        options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        Self::add_hardlink(self, entry, options)
    }

    fn finish(&mut self) -> Result<(), ArchiveError> {
        Self::finish(self)
    }
}

fn local_zip64_extra(zip64: bool, uncompressed: u64, compressed: u64) -> Vec<u8> {
    let mut extra = Vec::new();
    if zip64 {
        extra.extend_from_slice(&ZIP64_EXTRA_TAG.to_le_bytes());
        extra.extend_from_slice(&16u16.to_le_bytes());
        extra.extend_from_slice(&uncompressed.to_le_bytes());
        extra.extend_from_slice(&compressed.to_le_bytes());
    }
    extra
}

#[allow(clippy::too_many_arguments)]
fn build_local_header(
    name: &str,
    version: u16,
    flags: u16,
    method: u16,
    dos_time: u16,
    dos_date: u16,
    crc: u32,
    compressed_size: u64,
    uncompressed_size: u64,
    extra: &[u8],
) -> Vec<u8> {
    let name_bytes = name.as_bytes();
    let header_len = 30 + name_bytes.len() + extra.len();
    let mut header = Vec::with_capacity(header_len);
    header.extend_from_slice(&LOCAL_SIG.to_le_bytes());
    header.extend_from_slice(&version.to_le_bytes());
    header.extend_from_slice(&flags.to_le_bytes());
    header.extend_from_slice(&method.to_le_bytes());
    header.extend_from_slice(&dos_time.to_le_bytes());
    header.extend_from_slice(&dos_date.to_le_bytes());
    header.extend_from_slice(&crc.to_le_bytes());
    header.extend_from_slice(&(compressed_size.min(ZIP32_MAX) as u32).to_le_bytes());
    header.extend_from_slice(&(uncompressed_size.min(ZIP32_MAX) as u32).to_le_bytes());
    header.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
    header.extend_from_slice(&(extra.len() as u16).to_le_bytes());
    header.extend_from_slice(name_bytes);
    header.extend_from_slice(extra);
    debug_assert_eq!(header.len(), header_len);
    header
}
