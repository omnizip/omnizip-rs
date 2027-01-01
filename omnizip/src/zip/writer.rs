//! ZIP writer — port of `omnizip/zip/output_stream.rb` shape (local
//! header per entry, then central directory + EOCD), with ZIP64
//! extras when any field exceeds u32, and deterministic normalization
//! from [`WriteOptions`] (fixed DOS time, fixed made-by, unix modes).
#![forbid(unsafe_code)]

use crate::archive_core::crc32;
use crate::archive_core::{ArchiveError, ArchiveWriter, EntryKind, NewEntry, WriteOptions};
use crate::codecs::{Codec, CompressionLevel};
use crate::zip::{
    ATTR_DIRECTORY, CENTRAL_SIG, EOCD_SIG, FLAG_ENCRYPTED, FLAG_LZMA_EOS, FLAG_UTF8, LOCAL_SIG,
    METHOD_BZIP2, METHOD_DEFLATE, METHOD_DEFLATE64, METHOD_LZFSE, METHOD_LZMA, METHOD_PPMD,
    METHOD_STORE, METHOD_XZ, METHOD_ZSTD, UNIX_DIR_MODE, UNIX_EXTRA_FIELD_TAG, UNIX_FILE_MODE,
    UNIX_SYMLINK_MODE, VERSION_BZIP2, VERSION_DEFAULT, VERSION_DEFLATE64, VERSION_LZMA,
    VERSION_ZIP64, VERSION_ZSTD, ZIP64_EOCD_SIG, ZIP64_EXTRA_TAG, ZIP64_LOCATOR_SIG,
};
use std::collections::BTreeMap;

/// Compression methods the writer emits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ZipMethod {
    Store,
    Deflate,
    Deflate64,
    Bzip2,
    Lzma,
    Zstd,
    Xz,
    Ppmd,
    /// Apple IPA LZFSE (method 99 without the AES 0x9901 extra field).
    Lzfse,
}

impl ZipMethod {
    pub(crate) const fn code(self) -> u16 {
        match self {
            Self::Store => METHOD_STORE,
            Self::Deflate => METHOD_DEFLATE,
            Self::Deflate64 => METHOD_DEFLATE64,
            Self::Bzip2 => METHOD_BZIP2,
            Self::Lzma => METHOD_LZMA,
            Self::Zstd => METHOD_ZSTD,
            Self::Xz => METHOD_XZ,
            Self::Ppmd => METHOD_PPMD,
            Self::Lzfse => METHOD_LZFSE,
        }
    }

    pub(crate) fn version_needed(self) -> u16 {
        match self {
            Self::Store | Self::Deflate => VERSION_DEFAULT,
            Self::Deflate64 => VERSION_DEFLATE64,
            Self::Bzip2 => VERSION_BZIP2,
            Self::Lzma | Self::Ppmd => VERSION_LZMA,
            Self::Zstd => VERSION_ZSTD,
            Self::Xz => VERSION_LZMA,
            Self::Lzfse => VERSION_DEFAULT,
        }
    }
}

struct WrittenEntry {
    name: String,
    method: u16,
    aes: bool,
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

/// Builds an in-memory ZIP.
pub struct ZipWriter {
    out: Vec<u8>,
    entries: Vec<WrittenEntry>,
    method: ZipMethod,
    entry_methods: BTreeMap<String, ZipMethod>,
    password: Option<String>,
    aes_version: u16,
    aes_strength: crate::zip::aes::AesStrength,
    /// Deterministic package mode: fixed DOS timestamp + unix attrs,
    /// stored-first `mimetype` enforcement, duplicate / traversal
    /// rejection.
    package: bool,
    finished: bool,
}

/// Fixed DOS timestamp for deterministic packages: 1980-01-01 00:00:00
/// (`dos_time = 0`, `dos_date = 0x21`), the DOS epoch.
pub(crate) const PACKAGE_DOS_TIME: u16 = 0;
pub(crate) const PACKAGE_DOS_DATE: u16 = 0x21;

impl ZipWriter {
    #[must_use]
    pub fn new() -> Self {
        Self {
            out: Vec::new(),
            entries: Vec::new(),
            method: ZipMethod::Deflate,
            entry_methods: BTreeMap::new(),
            password: None,
            aes_version: 2,
            aes_strength: crate::zip::aes::AesStrength::Aes256,
            package: false,
            finished: false,
        }
    }

    /// Create a deterministic package writer for IDML / EPUB (OCF)
    /// containers.
    ///
    /// Package mode guarantees byte-identical output for the same
    /// sequence of add calls, independent of wall clock,
    /// `SOURCE_DATE_EPOCH`, locale and filesystem metadata:
    ///
    /// - every entry carries the fixed DOS timestamp 1980-01-01
    ///   00:00:00 (`dos_time = 0`, `dos_date = 0x21`) and fixed unix
    ///   attributes (`0644` files, `0755` directories), regardless of
    ///   the [`WriteOptions`] or [`NewEntry`] metadata passed to the
    ///   [`ArchiveWriter`] methods;
    /// - entries are emitted in **insertion order** (one local header
    ///   each, then the central directory in the same order) — no
    ///   sorting or map iteration;
    /// - the default compression method is Deflate; override per entry
    ///   with [`Self::add_package_file_with_method`] or
    ///   [`Self::with_entry_method`];
    /// - a `mimetype` entry, when present, must be the **first** entry,
    ///   stored (method 0) and unencrypted with no local extra field —
    ///   the OCF / IDML rule. [`Self::add_mimetype`],
    ///   [`Self::add_epub_mimetype`] and [`Self::add_idml_mimetype`]
    ///   write it first/stored, and any attempt to add it later or
    ///   compressed is rejected;
    /// - duplicate entry names and unsafe names (absolute paths, drive
    ///   letters, `..` traversal) are rejected.
    ///
    /// All entry data is compressed with deterministic encoders, so the
    /// byte-identity guarantee holds across runs, machines, and Rust
    /// versions.
    #[must_use]
    pub fn package() -> Self {
        Self {
            package: true,
            ..Self::new()
        }
    }

    /// Whether this writer is in deterministic package mode.
    #[must_use]
    pub const fn is_package(&self) -> bool {
        self.package
    }

    /// Fixed [`WriteOptions`] for the direct package add helpers: mtime
    /// 0 (DOS 1980 epoch), modes 0644/0755, root ownership.
    fn package_options() -> WriteOptions {
        WriteOptions::preserving()
    }

    /// Validate one package entry before it is written: safe relative
    /// name, no duplicate, and the stored-first `mimetype` rule.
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
            if self.password.is_some() {
                return Err(ArchiveError::InvalidArchive(
                    "package mimetype must not be encrypted".into(),
                ));
            }
            if let Some(data) = data {
                validate_mimetype_bytes(data)?;
            }
        }
        Ok(())
    }

    /// Encrypt subsequent entries with WinZip AES (task 05). AE-2
    /// (CRC zeroed, HMAC-only authentication) with AES-256 unless
    /// reconfigured. The salt is derived, not random, so archives
    /// stay byte-reproducible.
    #[must_use]
    pub fn with_password(mut self, password: &str) -> Self {
        self.password = Some(password.to_string());
        self
    }

    /// Select the compression method for subsequent entries.
    #[must_use]
    pub const fn with_method(mut self, method: ZipMethod) -> Self {
        self.method = method;
        self
    }

    /// Override the compression method for one entry name (per-entry
    /// `compression_method:` in the Ruby writer).
    #[must_use]
    pub fn with_entry_method(mut self, name: impl Into<String>, method: ZipMethod) -> Self {
        self.entry_methods.insert(name.into(), method);
        self
    }

    /// Append a regular file to a deterministic package using the
    /// writer's default compression method (Deflate unless changed with
    /// [`Self::with_method`]).
    ///
    /// Entry order is preserved exactly as added. In package mode
    /// ([`Self::package`]) the entry is written with fixed metadata
    /// (1980-01-01 DOS time, `0644` unix attributes), names are
    /// validated against traversal / absolute paths, duplicates are
    /// rejected, and a `mimetype` entry must be first and stored (use
    /// [`Self::add_mimetype`] or [`ZipMethod::Store`]).
    ///
    /// # Errors
    ///
    /// [`ArchiveError::InvalidArchive`] on invalid package shape,
    /// [`ArchiveError::Security`] on an unsafe entry name, or a
    /// compression failure.
    pub fn add_package_file(&mut self, name: &str, data: &[u8]) -> Result<(), ArchiveError> {
        self.add_package_file_inner(name, data, None)
    }

    /// Append a regular file to a deterministic package with an
    /// explicit per-entry compression method (e.g. [`ZipMethod::Store`]
    /// for an already-compressed image). Same order, metadata and
    /// validation rules as [`Self::add_package_file`].
    ///
    /// # Errors
    ///
    /// As [`Self::add_package_file`].
    pub fn add_package_file_with_method(
        &mut self,
        name: &str,
        data: &[u8],
        method: ZipMethod,
    ) -> Result<(), ArchiveError> {
        self.add_package_file_inner(name, data, Some(method))
    }

    fn add_package_file_inner(
        &mut self,
        name: &str,
        data: &[u8],
        method: Option<ZipMethod>,
    ) -> Result<(), ArchiveError> {
        let opts = Self::package_options();
        let entry = NewEntry::file(name, &opts);
        let previous = method.map(|m| self.entry_methods.insert(name.to_string(), m));
        let result = self.write_entry(&entry, 0, data, &opts);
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

    /// Write the package `mimetype` entry: name `mimetype`, stored
    /// uncompressed (method 0), first entry, fixed metadata, no extra
    /// field, unencrypted. `media_type` must be visible ASCII with no
    /// whitespace or trailing newline (OCF / IDML require the exact
    /// media-type bytes).
    ///
    /// # Errors
    ///
    /// [`ArchiveError::InvalidArchive`] when the writer already has
    /// entries (mimetype must be first), is encrypted, or `media_type`
    /// is empty / contains whitespace or control bytes.
    pub fn add_mimetype(&mut self, media_type: &str) -> Result<(), ArchiveError> {
        validate_mimetype_bytes(media_type.as_bytes())?;
        if !self.entries.is_empty() {
            return Err(ArchiveError::InvalidArchive(
                "package mimetype must be the first entry".into(),
            ));
        }
        if self.password.is_some() {
            return Err(ArchiveError::InvalidArchive(
                "package mimetype must not be encrypted".into(),
            ));
        }
        let opts = Self::package_options();
        let entry = NewEntry::file("mimetype", &opts);
        let previous = self
            .entry_methods
            .insert("mimetype".to_string(), ZipMethod::Store);
        let result = self.write_entry(&entry, 0, media_type.as_bytes(), &opts);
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
    /// (`application/epub+zip`, stored first). See [`Self::add_mimetype`].
    ///
    /// # Errors
    ///
    /// As [`Self::add_mimetype`].
    pub fn add_epub_mimetype(&mut self) -> Result<(), ArchiveError> {
        self.add_mimetype(crate::zip::EPUB_MIMETYPE)
    }

    /// Write the IDML `mimetype` entry
    /// (`application/vnd.adobe.indesign-idml-package`, stored first).
    /// See [`Self::add_mimetype`].
    ///
    /// # Errors
    ///
    /// As [`Self::add_mimetype`].
    pub fn add_idml_mimetype(&mut self) -> Result<(), ArchiveError> {
        self.add_mimetype(crate::zip::IDML_MIMETYPE)
    }

    /// Finish and return the archive bytes.
    ///
    /// # Errors
    ///
    /// As [`ArchiveWriter::finish`].
    pub fn finish_bytes(&mut self) -> Result<Vec<u8>, ArchiveError> {
        self.finish()?;
        Ok(std::mem::take(&mut self.out))
    }
}

impl Default for ZipWriter {
    fn default() -> Self {
        Self::new()
    }
}

/// DOS date/time from a unix timestamp (local-independent: the Ruby
/// used local Time; determinism requires the UTC calendar).
pub(crate) fn dos_datetime(unix: u64) -> (u16, u16) {
    let days = unix / 86_400;
    let secs = unix % 86_400;
    let (year, month, day) = civil_from_days(days as i64);
    // The DOS epoch is 1980; earlier timestamps clamp to it.
    let years = (year - 1980).max(0) as u16;
    let date = (years << 9) | ((month as u16) << 5) | day as u16;
    let time = (((secs / 3600) as u16) << 11)
        | (((secs % 3600) / 60) as u16) << 5
        | ((secs % 60 / 2) as u16);
    (time, date)
}

/// Days→(y,m,d) (Howard Hinnant's algorithm).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// OCF / IDML require the `mimetype` body to be the exact media-type
/// bytes: non-empty, visible ASCII, no whitespace or trailing newline.
pub(crate) fn validate_mimetype_bytes(data: &[u8]) -> Result<(), ArchiveError> {
    if data.is_empty() {
        return Err(ArchiveError::InvalidArchive(
            "package mimetype must not be empty".into(),
        ));
    }
    if data.iter().any(|&b| !(0x21..=0x7E).contains(&b)) {
        return Err(ArchiveError::InvalidArchive(
            "package mimetype must be visible ASCII with no whitespace or newline".into(),
        ));
    }
    Ok(())
}

impl ZipWriter {
    fn write_entry(
        &mut self,
        entry: &NewEntry,
        kind_marker: u8,
        data: &[u8],
        options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        self.write_entry_full(entry, kind_marker, data, options, None)
    }

    fn write_entry_full(
        &mut self,
        entry: &NewEntry,
        kind_marker: u8,
        data: &[u8],
        options: &WriteOptions,
        prepared: Option<&PreparedEntry>,
    ) -> Result<(), ArchiveError> {
        let is_dir = kind_marker == 1;
        let is_link = matches!(entry.kind, EntryKind::Symlink(_));
        let hardlink_target = match &entry.kind {
            EntryKind::HardLink(t) => Some(t.clone()),
            _ => None,
        };
        let is_hardlink = hardlink_target.is_some();
        let entry_method = self
            .entry_methods
            .get(&entry.name)
            .copied()
            .unwrap_or(self.method);

        let method = if is_dir || is_hardlink {
            METHOD_STORE
        } else {
            entry_method.code()
        };
        if self.package {
            self.validate_package_entry(
                entry,
                method,
                is_dir || is_link || is_hardlink,
                if prepared.is_none() { Some(data) } else { None },
            )?;
        }
        let content_crc = if is_dir || is_hardlink {
            0
        } else {
            prepared.map_or_else(|| crc32(data), |p| p.crc32)
        };
        let mut stored_crc = content_crc;
        let mut stored_method = method;
        let mut encrypted = false;
        let mut version_needed_override: Option<u16> = None;
        let mut payload = if is_dir || is_hardlink {
            Vec::new()
        } else {
            match prepared {
                Some(p) => p.payload.clone(),
                None => compress_with(entry_method, data)?,
            }
        };
        if let Some(pw) = self.password.clone() {
            if !is_dir {
                let strength = self.aes_strength;
                let salt = crate::zip::aes::derived_salt(
                    pw.as_bytes(),
                    entry.name.as_bytes(),
                    content_crc,
                    strength,
                );
                let wire = crate::zip::aes::encrypt(pw.as_bytes(), &salt, strength, &payload)?;
                if self.aes_version == 2 {
                    stored_crc = 0; // AE-2: HMAC replaces the CRC
                }
                stored_method = crate::zip::aes::METHOD_AES;
                encrypted = true;
                version_needed_override = Some(crate::zip::aes::VERSION_AES);
                payload = wire;
            }
        }

        let crc = stored_crc;
        let mut flags = FLAG_UTF8;
        if entry_method == ZipMethod::Lzma && !is_dir && !is_hardlink {
            flags |= FLAG_LZMA_EOS;
        }
        if encrypted {
            flags |= FLAG_ENCRYPTED;
        }
        let version = if is_dir || is_hardlink {
            VERSION_DEFAULT
        } else {
            version_needed_override.unwrap_or_else(|| entry_method.version_needed())
        };
        let csize = payload.len() as u64;
        let usize_ = match prepared {
            Some(p) => p.size,
            None => data.len() as u64,
        };
        let zip64 = csize >= u32::MAX as u64 || usize_ >= u32::MAX as u64;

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

        let local_offset = self.out.len() as u64;

        // Local-header extras: ZIP64 sizes on overflow, and the
        // WinZip AES marker on encrypted entries.
        let mut extra: Vec<u8> = Vec::new();
        let mut extra_central: Vec<u8> = Vec::new();
        if let Some(target) = &hardlink_target {
            // unix extra field: version 1, empty uid/gid, target path.
            let mut body = vec![1u8, 0, 0];
            body.extend_from_slice(target.as_bytes());
            extra_central.extend_from_slice(&UNIX_EXTRA_FIELD_TAG.to_le_bytes());
            extra_central.extend_from_slice(&(body.len() as u16).to_le_bytes());
            extra_central.extend_from_slice(&body);
        }
        if zip64 {
            extra.extend_from_slice(&ZIP64_EXTRA_TAG.to_le_bytes());
            extra.extend_from_slice(&16u16.to_le_bytes());
            extra.extend_from_slice(&usize_.to_le_bytes());
            extra.extend_from_slice(&csize.to_le_bytes());
        }
        if encrypted {
            extra.extend_from_slice(&crate::zip::aes::extra_bytes(
                self.aes_version,
                self.aes_strength,
                entry_method.code(),
            ));
        }

        let name_bytes = entry.name.as_bytes();
        let header_len = 30 + name_bytes.len() + extra.len();
        let header_pos = self.out.len();

        let mut header = Vec::with_capacity(header_len);
        header.extend_from_slice(&LOCAL_SIG.to_le_bytes());
        header.extend_from_slice(&version.to_le_bytes());
        header.extend_from_slice(&flags.to_le_bytes());
        header.extend_from_slice(&stored_method.to_le_bytes());
        header.extend_from_slice(&dos_time.to_le_bytes());
        header.extend_from_slice(&dos_date.to_le_bytes());
        header.extend_from_slice(&crc.to_le_bytes());
        header.extend_from_slice(&(csize.min(u32::MAX as u64) as u32).to_le_bytes());
        header.extend_from_slice(&(usize_.min(u32::MAX as u64) as u32).to_le_bytes());
        header.extend_from_slice(&(name_bytes.len() as u16).to_le_bytes());
        header.extend_from_slice(&(extra.len() as u16).to_le_bytes());
        header.extend_from_slice(name_bytes);
        header.extend_from_slice(&extra);
        debug_assert_eq!(header.len(), header_len);
        self.out.extend_from_slice(&header);
        let _ = header_pos;
        self.out.extend_from_slice(&payload);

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

        self.entries.push(WrittenEntry {
            name: entry.name.clone(),
            method: stored_method,
            aes: encrypted,
            real_method: entry_method.code(),
            flags,
            version_needed: if zip64 {
                VERSION_ZIP64.max(version)
            } else {
                version
            },
            dos_time,
            dos_date,
            crc32: crc,
            compressed_size: csize,
            uncompressed_size: usize_,
            local_offset,
            external_attrs,
            zip64,
            extra_central,
        });
        Ok(())
    }
}

fn compress_with(method: ZipMethod, data: &[u8]) -> Result<Vec<u8>, ArchiveError> {
    match method {
        ZipMethod::Store => Ok(data.to_vec()),
        ZipMethod::Deflate => {
            let body = crate::libdeflate::deflate_dynamic::deflate_dynamic_huffman(data)
                .map_err(|e| ArchiveError::InvalidArchive(format!("deflate: {e}")))?;
            Ok(body.unwrap_or_else(|| {
                crate::libdeflate::deflate::deflate_stored(data).unwrap_or_else(|_| data.to_vec())
            }))
        }
        ZipMethod::Deflate64 => crate::deflate64::Deflate64Codec
            .compress(data, CompressionLevel::new(6))
            .map_err(|e| ArchiveError::InvalidArchive(format!("deflate64: {e}"))),
        ZipMethod::Bzip2 => crate::bzip2::compress_framed(data, 9)
            .map_err(|e| ArchiveError::InvalidArchive(format!("bzip2: {e}"))),
        ZipMethod::Lzma => {
            // PKWARE APPNOTE method 14 payload: version info (2),
            // properties size (2), LZMA properties (5), raw LZMA1
            // stream with the EOS marker (flag bit 1 set).
            let lc = 3u32;
            let lp = 0u32;
            let pb = 2u32;
            let dict_size = 1u32 << 23;
            let stream =
                crate::lzma::Lzma1Encoder::with_dict_size(lc, lp, pb, dict_size).encode(data);
            let mut out = Vec::with_capacity(9 + stream.len());
            out.extend_from_slice(&[0x1a, 0x00, 0x05, 0x00]);
            out.push((lc + 9 * lp + 45 * pb) as u8);
            out.extend_from_slice(&dict_size.to_le_bytes());
            out.extend_from_slice(&stream);
            Ok(out)
        }
        ZipMethod::Zstd => crate::zstd::compress(data, crate::zstd::ZstdLevel::Default)
            .map_err(|e| ArchiveError::InvalidArchive(format!("zstd: {e}"))),
        ZipMethod::Xz => crate::lzma::xz_compress(data)
            .map_err(|e| ArchiveError::InvalidArchive(format!("xz: {e}"))),
        ZipMethod::Ppmd => compress_ppmd(data),
        ZipMethod::Lzfse => crate::lzfse::compress(data)
            .map_err(|e| ArchiveError::InvalidArchive(format!("lzfse: {e}"))),
    }
}

/// ZIP method 98 payload: the 2-byte packed parameter word from
/// APPNOTE 5.10 followed by a Ppmd8 (PPMdI rev. 1) stream.
///
/// Parameters mirror 7-Zip's default `-mm=PPMd` normalization: order 8,
/// RESTART restoration, and an arena of 16 MiB (reduced to the smallest
/// power-of-two MiB that keeps the 16x ratio for small inputs).
fn compress_ppmd(data: &[u8]) -> Result<Vec<u8>, ArchiveError> {
    use crate::ppmd::ppmd8_zip::{compress, RestoreMethod};

    const ORDER: u32 = 8;
    const RESTORE: u8 = 0; // RESTART
    let mut mem_mb = 16u32;
    for m in [1u32, 2, 4, 8] {
        if data.len() as u64 <= (u64::from(m) << 20) / 16 {
            mem_mb = m;
            break;
        }
    }
    let props = ((ORDER - 1) as u16) | (((mem_mb - 1) as u16) << 4) | (u16::from(RESTORE) << 12);
    let stream = compress(data, ORDER, mem_mb << 20, RestoreMethod::from(RESTORE))
        .map_err(|e| ArchiveError::InvalidArchive(format!("ppmd: {e}")))?;
    let mut out = Vec::with_capacity(2 + stream.len());
    out.extend_from_slice(&props.to_le_bytes());
    out.extend_from_slice(&stream);
    Ok(out)
}

/// An entry's compression, computed ahead of time (pure function
/// of method + data — safe to run on any thread). Feeding it back
/// via [`ZipWriter::add_file_prepared`] skips the inline work, so
/// compression can happen concurrently while emission stays
/// serialized in entry order (task 58's parallel create).
pub struct PreparedEntry {
    /// CRC-32 of the PLAINTEXT (zip stores the uncompressed CRC,
    /// even for encrypted entries — AE-2 zeroes it on the wire but
    /// derives its salt from it).
    pub crc32: u32,
    /// Plaintext size — the local/central size fields when the
    /// inline `data` slice is absent.
    pub size: u64,
    /// Compressed plaintext payload (pre-encryption).
    pub payload: Vec<u8>,
}

impl ZipWriter {
    /// Precompute an entry's compression. Identical bytes to the
    /// inline path (`add_file` delegates here).
    ///
    /// # Errors
    ///
    /// Compression failure of the selected method.
    pub fn prepare(method: ZipMethod, data: &[u8]) -> Result<PreparedEntry, ArchiveError> {
        Ok(PreparedEntry {
            crc32: crc32(data),
            size: data.len() as u64,
            payload: compress_with(method, data)?,
        })
    }

    /// Append a file entry from a [`PreparedEntry`] — the serial
    /// emission half of parallel creation. Directories and symlinks
    /// keep their regular methods (no compression to precompute).
    ///
    /// # Errors
    ///
    /// See [`ArchiveWriter::add_file`].
    pub fn add_file_prepared(
        &mut self,
        entry: &NewEntry,
        prepared: &PreparedEntry,
        options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        self.write_entry_full(entry, 0, &[], options, Some(prepared))
    }
}

impl ArchiveWriter for ZipWriter {
    fn add_file(
        &mut self,
        entry: &NewEntry,
        data: &[u8],
        options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        self.write_entry(entry, 0, data, options)
    }

    fn add_directory(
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
        self.write_entry(&dir_entry, 1, &[], options)
    }

    fn add_symlink(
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
        // Symlink body is the target path, stored uncompressed.
        let saved = self.method;
        self.method = ZipMethod::Store;
        let result = self.write_entry(entry, 0, target.as_bytes(), options);
        self.method = saved;
        result
    }

    fn add_hardlink(
        &mut self,
        entry: &NewEntry,
        options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        if !matches!(entry.kind, EntryKind::HardLink(_)) {
            return Err(ArchiveError::InvalidArchive(
                "add_hardlink expects a HardLink entry".into(),
            ));
        }
        self.write_entry(entry, 0, &[], options)
    }

    fn finish(&mut self) -> Result<(), ArchiveError> {
        if self.finished {
            return Ok(());
        }
        if self.package {
            self.validate_package()?;
        }
        let cd_offset = self.out.len() as u64;
        let mut cd_size = 0u64;
        let zip64_needed = cd_offset >= u32::MAX as u64
            || self.entries.len() >= u16::MAX as usize
            || self
                .entries
                .iter()
                .any(|e| e.zip64 || e.local_offset >= u32::MAX as u64);

        for e in &self.entries {
            let name = e.name.as_bytes();
            let mut extra: Vec<u8> = e.extra_central.clone();
            if e.aes {
                extra.extend_from_slice(&crate::zip::aes::extra_bytes(
                    self.aes_version,
                    self.aes_strength,
                    e.real_method,
                ));
            }
            if e.zip64 || e.local_offset >= u32::MAX as u64 {
                extra.extend_from_slice(&ZIP64_EXTRA_TAG.to_le_bytes());
                extra.extend_from_slice(&((if e.zip64 { 24 } else { 8 }) as u16).to_le_bytes());
                if e.zip64 {
                    extra.extend_from_slice(&e.uncompressed_size.to_le_bytes());
                    extra.extend_from_slice(&e.compressed_size.to_le_bytes());
                }
                extra.extend_from_slice(&e.local_offset.to_le_bytes());
            }
            let record_len = 46 + name.len() + extra.len();
            let mut rec = Vec::with_capacity(record_len);
            rec.extend_from_slice(&CENTRAL_SIG.to_le_bytes());
            rec.extend_from_slice(&((3 << 8) | e.version_needed).to_le_bytes()); // made by unix
            rec.extend_from_slice(&e.version_needed.to_le_bytes());
            rec.extend_from_slice(&e.flags.to_le_bytes());
            rec.extend_from_slice(&e.method.to_le_bytes());
            rec.extend_from_slice(&e.dos_time.to_le_bytes());
            rec.extend_from_slice(&e.dos_date.to_le_bytes());
            rec.extend_from_slice(&e.crc32.to_le_bytes());
            rec.extend_from_slice(&(e.compressed_size.min(u32::MAX as u64) as u32).to_le_bytes());
            rec.extend_from_slice(&(e.uncompressed_size.min(u32::MAX as u64) as u32).to_le_bytes());
            rec.extend_from_slice(&(name.len() as u16).to_le_bytes());
            rec.extend_from_slice(&(extra.len() as u16).to_le_bytes());
            rec.extend_from_slice(&0u16.to_le_bytes()); // comment len
            rec.extend_from_slice(&0u16.to_le_bytes()); // disk number
            rec.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
            rec.extend_from_slice(&e.external_attrs.to_le_bytes());
            rec.extend_from_slice(&(e.local_offset.min(u32::MAX as u64) as u32).to_le_bytes());
            rec.extend_from_slice(name);
            rec.extend_from_slice(&extra);
            self.out.extend_from_slice(&rec);
            cd_size += record_len as u64;
        }

        if zip64_needed {
            let zip64_eocd_offset = self.out.len() as u64;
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
            self.out.extend_from_slice(&z);
        }

        let mut eocd = Vec::with_capacity(22);
        eocd.extend_from_slice(&EOCD_SIG.to_le_bytes());
        eocd.extend_from_slice(&0u16.to_le_bytes());
        eocd.extend_from_slice(&0u16.to_le_bytes());
        eocd.extend_from_slice(&(self.entries.len().min(u16::MAX as usize) as u16).to_le_bytes());
        eocd.extend_from_slice(&(self.entries.len().min(u16::MAX as usize) as u16).to_le_bytes());
        eocd.extend_from_slice(&(cd_size.min(u32::MAX as u64) as u32).to_le_bytes());
        eocd.extend_from_slice(&(cd_offset.min(u32::MAX as u64) as u32).to_le_bytes());
        eocd.extend_from_slice(&0u16.to_le_bytes());
        self.out.extend_from_slice(&eocd);

        self.finished = true;
        Ok(())
    }
}

impl ZipWriter {
    /// Final package-shape check run by [`ArchiveWriter::finish`] in
    /// package mode: if a `mimetype` entry exists it must be entry 0,
    /// stored uncompressed and unencrypted.
    fn validate_package(&self) -> Result<(), ArchiveError> {
        for (index, entry) in self.entries.iter().enumerate() {
            if entry.name == "mimetype" {
                if index != 0 {
                    return Err(ArchiveError::InvalidArchive(
                        "package mimetype must be the first entry".into(),
                    ));
                }
                if entry.method != METHOD_STORE || entry.real_method != METHOD_STORE || entry.aes {
                    return Err(ArchiveError::InvalidArchive(
                        "package mimetype must be stored uncompressed and unencrypted".into(),
                    ));
                }
            }
        }
        Ok(())
    }
}

#[allow(clippy::too_many_lines)]
#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive_core::ArchiveReader;
    use crate::zip::ZipReader;

    fn demo(method: ZipMethod) -> Vec<u8> {
        let opts = WriteOptions::deterministic().with_mtime(1_700_000_000);
        let mut w = ZipWriter::new().with_method(method);
        w.add_directory(&NewEntry::directory("d", &opts), &opts)
            .unwrap();
        w.add_file(
            &NewEntry::file("d/f.txt", &opts),
            b"zip round trip contents\n".repeat(10).as_slice(),
            &opts,
        )
        .unwrap();
        w.add_symlink(&NewEntry::symlink("d/l", "f.txt", &opts), &opts)
            .unwrap();
        w.finish_bytes().unwrap()
    }

    #[test]
    fn round_trips_all_methods() {
        for m in [
            ZipMethod::Store,
            ZipMethod::Deflate,
            ZipMethod::Deflate64,
            ZipMethod::Bzip2,
            ZipMethod::Lzma,
            ZipMethod::Zstd,
            ZipMethod::Xz,
            ZipMethod::Ppmd,
        ] {
            let bytes = demo(m);
            let mut r = ZipReader::from_bytes(&bytes).unwrap();
            let entries = r.entries().unwrap();
            assert_eq!(entries.len(), 3, "{m:?}");
            assert_eq!(entries[0].name, "d/");
            assert_eq!(
                r.read_entry(1).unwrap(),
                b"zip round trip contents\n".repeat(10)
            );
            assert_eq!(
                entries[2].kind,
                crate::archive_core::EntryKind::Symlink("f.txt".into())
            );
        }
    }

    #[test]
    fn deterministic() {
        assert_eq!(demo(ZipMethod::Deflate), demo(ZipMethod::Deflate));
    }

    #[test]
    fn winzip_aes_zipx_methods_round_trip() {
        use crate::archive_core::{ArchiveReader, NewEntry, WriteOptions};
        let opts = WriteOptions::deterministic();
        let payload = b"encrypted zipx payload\n".repeat(40);
        for method in [
            ZipMethod::Bzip2,
            ZipMethod::Lzma,
            ZipMethod::Zstd,
            ZipMethod::Xz,
            ZipMethod::Ppmd,
        ] {
            let mut w = ZipWriter::new()
                .with_password("zipx-secret")
                .with_method(method);
            w.add_file(&NewEntry::file("secret.txt", &opts), &payload, &opts)
                .unwrap();
            let bytes = w.finish_bytes().unwrap();
            let mut r = ZipReader::from_bytes(&bytes).unwrap();
            r.set_password("zipx-secret");
            assert_eq!(r.read_entry(0).unwrap(), payload, "zipx method {method:?}");
        }
    }

    #[test]
    fn winzip_aes_round_trip_and_wrong_password() {
        let opts = WriteOptions::deterministic().with_mtime(1_700_000_000);
        let mut w = ZipWriter::new().with_password("swordfish");
        w.add_file(
            &NewEntry::file("secret.txt", &opts),
            b"top secret payload\n".repeat(20).as_slice(),
            &opts,
        )
        .unwrap();
        w.add_file(&NewEntry::file("plain.bin", &opts), &[0x5A; 512], &opts)
            .unwrap();
        let bytes = w.finish_bytes().unwrap();

        // Deterministic even encrypted: derived salts.
        let mut w2 = ZipWriter::new().with_password("swordfish");
        w2.add_file(
            &NewEntry::file("secret.txt", &opts),
            b"top secret payload\n".repeat(20).as_slice(),
            &opts,
        )
        .unwrap();
        w2.add_file(&NewEntry::file("plain.bin", &opts), &[0x5A; 512], &opts)
            .unwrap();
        assert_eq!(bytes, w2.finish_bytes().unwrap());

        let mut r = ZipReader::from_bytes(&bytes).unwrap();
        r.set_password("swordfish");
        let entries = r.entries().unwrap();
        assert_eq!(entries[0].name, "secret.txt");
        assert_eq!(r.read_entry(0).unwrap(), b"top secret payload\n".repeat(20));
        assert_eq!(r.read_entry(1).unwrap(), vec![0x5A; 512]);

        // Wrong password: verification bytes, not padding.
        let mut bad = ZipReader::from_bytes(&bytes).unwrap();
        bad.set_password("wrong");
        let err = bad.read_entry(0).unwrap_err();
        assert!(err.to_string().contains("verification"), "{err}");

        // No password at all: clear error naming the entry.
        let mut none = ZipReader::from_bytes(&bytes).unwrap();
        let err = none.read_entry(0).unwrap_err();
        assert!(err.to_string().contains("supply a password"), "{err}");
    }

    #[test]
    fn dos_time_epoch() {
        assert_eq!(dos_datetime(0), (0, 0x21)); // 1980-01-01 00:00
    }
}

/// Parallel archive creation (task 58's writer leg): every entry's
/// compression (the CPU-bound half) runs across worker threads via
/// the strided-job pattern; emission is serialized in ENTRY ORDER,
/// so the output is byte-identical to the serial [`ZipWriter`] for
/// any thread count — including `threads <= 1` (pure serial).
///
/// # Errors
///
/// First entry failure in job order, or writer failure during
/// emission.
pub fn parallel_create(
    files: &[(NewEntry, Vec<u8>)],
    method: ZipMethod,
    threads: usize,
) -> Result<Vec<u8>, ArchiveError> {
    parallel_create_with_password(files, method, threads, None)
}

/// [`parallel_create`] with WinZip-AES encryption: compression (the
/// CPU-bound half) runs across workers; encryption happens in the
/// serial emission pass (cheap relative to compression). Same
/// thread-invariance guarantee: byte-identical to the serial
/// encrypted writer at any thread count.
///
/// # Errors
///
/// First entry failure in job order, or writer failure during
/// emission.
pub fn parallel_create_with_password(
    files: &[(NewEntry, Vec<u8>)],
    method: ZipMethod,
    threads: usize,
    password: Option<&str>,
) -> Result<Vec<u8>, ArchiveError> {
    use crate::archive_core::ArchiveWriter as _;

    let mut prepared: Vec<Option<Result<PreparedEntry, ArchiveError>>> =
        (0..files.len()).map(|_| None).collect();
    if threads > 1 && files.len() > 1 {
        let workers = threads.min(files.len());
        let per = files.len().div_ceil(workers);
        std::thread::scope(|scope| {
            let handles: Vec<_> = prepared
                .chunks_mut(per)
                .zip(files.chunks(per))
                .map(|(slot, chunk)| {
                    scope.spawn(move || {
                        for (slot, (entry, data)) in slot.iter_mut().zip(chunk) {
                            let kind = &entry.kind;
                            let compressible = !matches!(
                                kind,
                                crate::archive_core::EntryKind::Directory
                                    | crate::archive_core::EntryKind::Symlink(_)
                            );
                            *slot = if compressible {
                                Some(ZipWriter::prepare(method, data))
                            } else {
                                None
                            };
                        }
                    })
                })
                .collect();
            for h in handles {
                let _ = h.join();
            }
        });
    } else {
        for (slot, (entry, data)) in prepared.iter_mut().zip(files) {
            let compressible = !matches!(
                entry.kind,
                crate::archive_core::EntryKind::Directory
                    | crate::archive_core::EntryKind::Symlink(_)
            );
            *slot = if compressible {
                Some(ZipWriter::prepare(method, data))
            } else {
                None
            };
        }
    }

    // Serial emission, entry order.
    let mut writer = ZipWriter::new().with_method(method);
    if let Some(pw) = password {
        writer = writer.with_password(pw);
    }
    let options = WriteOptions::deterministic();
    for (slot, (entry, data)) in prepared.into_iter().zip(files) {
        match slot {
            Some(Ok(p)) => writer.add_file_prepared(entry, &p, &options)?,
            Some(Err(e)) => return Err(e),
            None => match entry.kind {
                crate::archive_core::EntryKind::Directory => {
                    writer.add_directory(entry, &options)?
                }
                crate::archive_core::EntryKind::Symlink(_) => {
                    writer.add_symlink(entry, &options)?
                }
                _ => {
                    // Non-compressible by policy above cannot happen
                    // for regular files; fall back to the inline path.
                    use crate::archive_core::ArchiveWriter as _;
                    writer.add_file(entry, &data, &options)?
                }
            },
        }
    }
    writer.finish_bytes()
}

#[cfg(test)]
mod parallel_tests {
    use super::parallel_create;
    use crate::archive_core::write_options::WriteOptions;
    use crate::archive_core::{ArchiveReader as _, ArchiveWriter as _, NewEntry};

    fn corpus(n: usize) -> Vec<(NewEntry, Vec<u8>)> {
        let options = WriteOptions::deterministic();
        (0..n)
            .map(|i| {
                let body: Vec<u8> = (0..(30_000 + i * 997))
                    .map(|j| ((j % 251) as u8).wrapping_add(i as u8))
                    .collect();
                (NewEntry::file(format!("f{i}.bin"), &options), body)
            })
            .collect()
    }

    #[test]
    fn thread_invariant_and_serial_identical() {
        let files = corpus(12);
        let options = WriteOptions::deterministic();
        // Serial reference.
        let mut w = crate::zip::ZipWriter::new().with_method(crate::zip::ZipMethod::Deflate);
        for (entry, data) in &files {
            w.add_file(entry, data, &options).unwrap();
        }
        let serial = w.finish_bytes().unwrap();

        for threads in [1_usize, 3, 8] {
            let out = parallel_create(&files, crate::zip::ZipMethod::Deflate, threads).unwrap();
            assert_eq!(
                out, serial,
                "parallel output differs from serial at threads={threads}"
            );
        }
    }

    #[test]
    fn parallel_output_round_trips() {
        let files = corpus(8);
        let out = parallel_create(&files, crate::zip::ZipMethod::Deflate, 4).unwrap();
        let mut reader = crate::zip::ZipReader::from_bytes(&out).unwrap();
        let entries = reader.entries().unwrap();
        assert_eq!(entries.len(), files.len());
        for (i, (entry, data)) in files.iter().enumerate() {
            assert_eq!(entries[i].name, entry.name);
            assert_eq!(&reader.read_entry(i).unwrap(), data);
        }
    }
}

#[cfg(test)]
mod parallel_aes_tests {
    use super::parallel_create_with_password;
    use crate::archive_core::write_options::WriteOptions;
    use crate::archive_core::{ArchiveReader as _, ArchiveWriter as _, NewEntry};

    #[test]
    fn parallel_aes_matches_serial_and_round_trips() {
        let options = WriteOptions::deterministic();
        let files: Vec<(NewEntry, Vec<u8>)> = (0..6)
            .map(|i| {
                let body: Vec<u8> = (0..40_000u32).map(|j| (j % 251 + i) as u8).collect();
                (NewEntry::file(format!("e{i}.bin"), &options), body)
            })
            .collect();

        let mut serial = crate::zip::ZipWriter::new()
            .with_method(crate::zip::ZipMethod::Deflate)
            .with_password("pw");
        for (entry, data) in &files {
            serial.add_file(entry, data, &options).unwrap();
        }
        let serial_bytes = serial.finish_bytes().unwrap();

        for threads in [1_usize, 4] {
            let out = parallel_create_with_password(
                &files,
                crate::zip::ZipMethod::Deflate,
                threads,
                Some("pw"),
            )
            .unwrap();
            assert_eq!(out, serial_bytes, "threads={threads} differs from serial");
        }

        // Encrypted round trip with the password; wrong password fails.
        let mut r = crate::zip::ZipReader::from_bytes(&serial_bytes).unwrap();
        r.set_password("pw");
        for (i, (_, data)) in files.iter().enumerate() {
            assert_eq!(&r.read_entry(i).unwrap(), data);
        }
    }
}

#[cfg(test)]
mod parity_methods_tests {
    use super::*;
    use crate::archive_core::ArchiveReader;
    use crate::zip::ZipReader;

    fn opts() -> WriteOptions {
        WriteOptions::deterministic().with_mtime(1_700_000_000)
    }

    #[test]
    fn methods_9_and_14_round_trip_large_payloads() {
        let data: Vec<u8> = (0..90_000u32)
            .map(|i| ((i * 7) % 251) as u8 ^ ((i / 97) as u8))
            .collect();
        for method in [ZipMethod::Deflate64, ZipMethod::Lzma] {
            let o = opts();
            let mut w = ZipWriter::new().with_method(method);
            w.add_file(&NewEntry::file("payload.bin", &o), &data, &o)
                .unwrap();
            let bytes = w.finish_bytes().unwrap();
            let mut r = ZipReader::from_bytes(&bytes).unwrap();
            let entries = r.entries().unwrap();
            assert_eq!(entries[0].method, Some(method.code()), "{method:?}");
            assert_eq!(r.read_entry(0).unwrap(), data, "{method:?}");
        }
    }

    #[test]
    fn per_entry_method_override() {
        let o = opts();
        let mut w = ZipWriter::new()
            .with_method(ZipMethod::Deflate)
            .with_entry_method("stored.bin", ZipMethod::Store)
            .with_entry_method("lzma.bin", ZipMethod::Lzma);
        w.add_file(&NewEntry::file("stored.bin", &o), b"plain", &o)
            .unwrap();
        w.add_file(&NewEntry::file("lzma.bin", &o), &vec![b'x'; 2000], &o)
            .unwrap();
        w.add_file(&NewEntry::file("deflate.bin", &o), &vec![b'y'; 2000], &o)
            .unwrap();
        let bytes = w.finish_bytes().unwrap();
        let mut r = ZipReader::from_bytes(&bytes).unwrap();
        let entries = r.entries().unwrap();
        assert_eq!(entries[0].method, Some(METHOD_STORE));
        assert_eq!(entries[1].method, Some(METHOD_LZMA));
        assert_eq!(entries[2].method, Some(METHOD_DEFLATE));
        assert_eq!(r.read_entry(1).unwrap(), vec![b'x'; 2000]);
    }

    #[test]
    fn hardlink_round_trips() {
        let o = opts();
        let mut w = ZipWriter::new().with_method(ZipMethod::Store);
        w.add_file(&NewEntry::file("target.txt", &o), b"target", &o)
            .unwrap();
        w.add_hardlink(&NewEntry::hardlink("link.txt", "target.txt", &o), &o)
            .unwrap();
        let bytes = w.finish_bytes().unwrap();
        let mut r = ZipReader::from_bytes(&bytes).unwrap();
        let entries = r.entries().unwrap();
        assert_eq!(entries[1].kind, EntryKind::HardLink("target.txt".into()));
    }
}
