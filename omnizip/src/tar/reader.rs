//! TAR reader — port of `omnizip/formats/tar/reader.rb`, plus GNU
//! long-name/long-link and pax extended-header consumption.
#![forbid(unsafe_code)]

use crate::archive_core::{ArchiveEntry, ArchiveError, ArchiveReader, EntryKind};
use crate::tar::header::{padding_len, parse, to_entry, RawHeader};
use crate::tar::sparse::{self, PaxSparse};
use crate::tar::{
    BLOCK_SIZE, HEADER_SIZE, TYPE_GNU_LONGLINK, TYPE_GNU_LONGNAME, TYPE_GNU_SPARSE,
    TYPE_PAX_EXTENDED,
};
use std::io::{self, Read};
use std::path::Path;

/// Reads a TAR archive held in memory (the Ruby reader reads the file
/// eagerly into entries; same shape).
pub struct TarReader {
    data: Vec<u8>,
    entries: Vec<ArchiveEntry>,
    /// (offset, len) of each entry's data in `data`.
    spans: Vec<(usize, usize)>,
}

impl TarReader {
    /// Parse a TAR from raw bytes.
    ///
    /// # Errors
    ///
    /// [`ArchiveError::InvalidArchive`] on header checksum or
    /// structure errors.
    pub fn from_bytes(data: &[u8]) -> Result<Self, ArchiveError> {
        let mut entries = Vec::new();
        let mut spans = Vec::new();
        let mut cursor = 0usize;

        // Pending overrides from GNU 'L'/'K' and pax 'x' headers.
        let mut pending_long_name: Option<String> = None;
        let mut pending_long_link: Option<String> = None;
        let mut pending_pax_path: Option<String> = None;
        let mut pending_pax_sparse: Option<PaxSparse> = None;

        loop {
            let header_data = match data.get(cursor..cursor + HEADER_SIZE) {
                Some(h) => h,
                None => break,
            };
            let raw = match parse(header_data)? {
                Some(raw) => raw,
                None => break, // end-of-archive marker
            };
            cursor += HEADER_SIZE;

            let data_len = usize::try_from(raw.size)
                .map_err(|_| ArchiveError::InvalidArchive("tar entry size out of range".into()))?;
            let padded = data_len
                .checked_add(padding_len(data_len))
                .ok_or_else(|| ArchiveError::InvalidArchive("tar entry size overflow".into()))?;
            let body_end = cursor.checked_add(padded).ok_or_else(|| {
                ArchiveError::InvalidArchive("tar entry body offset overflow".into())
            })?;
            let body = data
                .get(cursor..body_end)
                .ok_or_else(|| ArchiveError::InvalidArchive("truncated entry body".into()))?;

            match raw.typeflag {
                TYPE_GNU_LONGNAME | TYPE_GNU_LONGLINK => {
                    let text = String::from_utf8_lossy(
                        &body[..body.iter().position(|&b| b == 0).unwrap_or(body.len())],
                    )
                    .into_owned();
                    if raw.typeflag == TYPE_GNU_LONGNAME {
                        pending_long_name = Some(text);
                    } else {
                        pending_long_link = Some(text);
                    }
                }
                TYPE_PAX_EXTENDED => {
                    // pax records: "<len> <key>=<value>\n" repeated.
                    let text = String::from_utf8_lossy(&body[..data_len]).into_owned();
                    let mut pax_sparse = pending_pax_sparse.take().unwrap_or_default();
                    for (key, value) in parse_pax_records(&text) {
                        pax_sparse.record(&key, &value);
                        match key.as_str() {
                            "path" => pending_pax_path = Some(value),
                            "linkpath" => pending_long_link = Some(value),
                            _ => {}
                        }
                    }
                    if pax_sparse.is_sparse() {
                        pending_pax_sparse = Some(pax_sparse);
                    }
                }
                flag => {
                    if raw.typeflag == TYPE_GNU_SPARSE {
                        if pending_pax_sparse.is_some() {
                            return Err(ArchiveError::InvalidArchive(
                                "GNU sparse: both typeflag 'S' and GNU.sparse pax metadata present"
                                    .into(),
                            ));
                        }
                        let header: &[u8; HEADER_SIZE] = header_data.try_into().map_err(|_| {
                            ArchiveError::InvalidArchive("truncated TAR header".into())
                        })?;
                        let following = data.get(cursor..).unwrap_or(&[]);
                        sparse::validate_old_gnu(header, following)?;
                        return Err(sparse::old_gnu_unsupported(Some(&raw.name)));
                    }
                    if let Some(pax_sparse) = pending_pax_sparse.take() {
                        let body = body.get(..data_len).unwrap_or(body);
                        let format = pax_sparse.validate(raw.size, Some(body))?;
                        return Err(sparse::pax_unsupported(&pax_sparse, &format));
                    }
                    let mut entry = to_entry(&raw);
                    if let Some(name) = pending_long_name.take() {
                        entry.name = name;
                        if matches!(entry.kind, crate::archive_core::EntryKind::Directory)
                            && !entry.name.ends_with('/')
                        {
                            entry.name.push('/');
                        }
                    }
                    if let Some(path) = pending_pax_path.take() {
                        entry.name = path;
                    }
                    if let Some(link) = pending_long_link.take() {
                        entry.kind = match entry.kind {
                            crate::archive_core::EntryKind::Symlink(_) => {
                                crate::archive_core::EntryKind::Symlink(link)
                            }
                            crate::archive_core::EntryKind::HardLink(_) => {
                                crate::archive_core::EntryKind::HardLink(link)
                            }
                            other => other,
                        };
                    }
                    let _ = flag;
                    spans.push((cursor, data_len));
                    entries.push(entry);
                }
            }

            cursor = body_end;
        }

        if pending_pax_sparse.is_some() {
            return Err(ArchiveError::InvalidArchive(
                "GNU sparse: pax GNU.sparse metadata without a following entry".into(),
            ));
        }

        Ok(Self {
            data: data.to_vec(),
            entries,
            spans,
        })
    }

    /// Open a TAR file from disk.
    ///
    /// # Errors
    ///
    /// IO or archive structure errors.
    pub fn open(path: &Path) -> Result<Self, ArchiveError> {
        let data = std::fs::read(path).map_err(|e| ArchiveError::io("read", path, e))?;
        Self::from_bytes(&data)
    }
}

fn parse_pax_records(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(space) = rest.find(' ') {
        let Ok(len) = rest[..space].trim().parse::<usize>() else {
            break;
        };
        if len == 0 || len > rest.len() {
            break;
        }
        let record = &rest[space + 1..len.min(rest.len())];
        if let Some(eq) = record.find('=') {
            let raw = &record[eq + 1..];
            let value = raw.strip_suffix('\n').unwrap_or(raw).to_string();
            out.push((record[..eq].to_string(), value));
        }
        rest = &rest[len..];
    }
    out
}

/// Sequential TAR reader over any [`Read`] source: parses entry headers one
/// at a time without buffering the archive. After each
/// [`next_entry`](Self::next_entry), the reader's own [`Read`] impl yields
/// that entry's body, bounded to its declared size; advancing to the next
/// entry skips any unread body and padding.
pub struct TarStreamReader<R: Read> {
    inner: std::io::BufReader<R>,
    body_remaining: u64,
    padding_remaining: u64,
    pending_long_name: Option<String>,
    pending_long_link: Option<String>,
    pending_pax_path: Option<String>,
    ended: bool,
    /// Bytes consumed from the underlying source since `new`: the
    /// absolute stream offset, counting header blocks (including GNU
    /// long-name/link and pax extended headers), entry data and padding.
    position: u64,
    /// Absolute offset of the current entry's data (set by `next_entry`).
    data_offset: Option<u64>,
    /// Declared body length of the current entry (set by `next_entry`).
    data_len: Option<u64>,
    /// Optional cap on metadata bodies consumed while advancing entries
    /// (GNU long-name/long-link, pax extended headers, GNU sparse
    /// extension chains). `None` keeps the historical unbounded
    /// behavior.
    metadata_limit: Option<u64>,
    /// Set when the current entry is a GNU sparse member: the validation
    /// passed and its metadata is returned by `next_entry`, but its body
    /// cannot be reconstructed, so reads refuse with this reason.
    sparse_reason: Option<String>,
}

impl<R: Read> TarStreamReader<R> {
    /// Wrap a TAR byte source.
    #[must_use]
    pub fn new(reader: R) -> Self {
        Self {
            inner: std::io::BufReader::new(reader),
            body_remaining: 0,
            padding_remaining: 0,
            pending_long_name: None,
            pending_long_link: None,
            pending_pax_path: None,
            ended: false,
            position: 0,
            data_offset: None,
            data_len: None,
            metadata_limit: None,
            sparse_reason: None,
        }
    }

    /// Cap the size of TAR metadata bodies consumed by
    /// [`next_entry`](Self::next_entry): GNU long-name/long-link
    /// headers, pax extended headers, and GNU sparse extension-header
    /// chains. Exceeding the limit returns [`ArchiveError::Security`].
    /// `None` (the default) preserves unbounded metadata reads.
    pub fn set_metadata_limit(&mut self, limit: Option<u64>) {
        self.metadata_limit = limit;
    }

    fn check_metadata_len(&self, len: u64, what: &str) -> Result<(), ArchiveError> {
        if let Some(limit) = self.metadata_limit {
            if len > limit {
                return Err(ArchiveError::Security(format!(
                    "TAR {what} is {len} bytes, over the {limit}-byte metadata limit"
                )));
            }
        }
        Ok(())
    }

    /// Open a TAR file from disk for streaming reads.
    ///
    /// # Errors
    ///
    /// IO errors opening the file.
    pub fn open(path: &Path) -> Result<TarStreamReader<std::fs::File>, ArchiveError> {
        let file = std::fs::File::open(path).map_err(|e| ArchiveError::io("open", path, e))?;
        Ok(TarStreamReader::new(file))
    }

    /// Advance to the next TAR entry (skipping any unread data and padding
    /// from the previous entry, and consuming GNU/PAX metadata entries).
    /// Returns `None` at the end-of-archive marker or clean EOF.
    ///
    /// GNU sparse members (old-GNU `typeflag 'S'` and pax `GNU.sparse.*`)
    /// are yielded with their metadata (as [`EntryKind::Other`]`(b'S')`)
    /// after their sparse map validates, so index/stat consumers can list
    /// the archive without reading sparse payload bytes. Their data reads
    /// still fail with [`ArchiveError::UnsupportedFeature`] (sparse
    /// reconstruction is not implemented); malformed sparse maps are
    /// rejected with [`ArchiveError::InvalidArchive`].
    ///
    /// # Errors
    ///
    /// [`ArchiveError::InvalidArchive`] on checksum, sparse-map or
    /// structure errors, or IO errors from the underlying reader.
    pub fn next_entry(&mut self) -> Result<Option<ArchiveEntry>, ArchiveError> {
        self.data_offset = None;
        self.data_len = None;
        self.sparse_reason = None;
        if self.ended {
            return Ok(None);
        }
        self.skip_remaining()?;
        let mut pending_pax_sparse: Option<PaxSparse> = None;
        loop {
            let Some(header_data) = self.read_header_block()? else {
                if pending_pax_sparse.is_some() {
                    return Err(ArchiveError::InvalidArchive(
                        "GNU sparse: pax GNU.sparse metadata without a following entry".into(),
                    ));
                }
                self.ended = true;
                return Ok(None);
            };
            let Some(raw) = parse(&header_data)? else {
                if pending_pax_sparse.is_some() {
                    return Err(ArchiveError::InvalidArchive(
                        "GNU sparse: pax GNU.sparse metadata without a following entry".into(),
                    ));
                }
                self.ended = true;
                return Ok(None);
            };
            let data_len = raw.size;
            let padding = padding_u64(data_len);
            match raw.typeflag {
                TYPE_GNU_LONGNAME | TYPE_GNU_LONGLINK => {
                    self.check_metadata_len(data_len, "GNU long-name/link header")?;
                    let body = self.read_body(data_len)?;
                    self.skip_exact(padding)?;
                    let text = String::from_utf8_lossy(
                        &body[..body.iter().position(|&b| b == 0).unwrap_or(body.len())],
                    )
                    .into_owned();
                    if raw.typeflag == TYPE_GNU_LONGNAME {
                        self.pending_long_name = Some(text);
                    } else {
                        self.pending_long_link = Some(text);
                    }
                }
                TYPE_PAX_EXTENDED => {
                    self.check_metadata_len(data_len, "pax extended header")?;
                    let body = self.read_body(data_len)?;
                    self.skip_exact(padding)?;
                    let text = String::from_utf8_lossy(&body).into_owned();
                    let mut pax_sparse = pending_pax_sparse.take().unwrap_or_default();
                    for (key, value) in parse_pax_records(&text) {
                        pax_sparse.record(&key, &value);
                        match key.as_str() {
                            "path" => self.pending_pax_path = Some(value),
                            "linkpath" => self.pending_long_link = Some(value),
                            _ => {}
                        }
                    }
                    if pax_sparse.is_sparse() {
                        pending_pax_sparse = Some(pax_sparse);
                    }
                }
                _ => {
                    if raw.typeflag == TYPE_GNU_SPARSE {
                        if pending_pax_sparse.is_some() {
                            return Err(ArchiveError::InvalidArchive(
                                "GNU sparse: both typeflag 'S' and GNU.sparse pax metadata present"
                                    .into(),
                            ));
                        }
                        let mut isextended = header_data[482];
                        if isextended > 1 {
                            return Err(ArchiveError::InvalidArchive(format!(
                                "GNU sparse: isextended must be 0 or 1, got {isextended}"
                            )));
                        }
                        let mut ext_bytes = Vec::new();
                        while isextended == 1 {
                            let Some(block) = self.read_header_block()? else {
                                return Err(ArchiveError::InvalidArchive(
                                    "GNU sparse: truncated extension header".into(),
                                ));
                            };
                            ext_bytes.extend_from_slice(&block);
                            if let Some(limit) = self.metadata_limit {
                                if ext_bytes.len() as u64 > limit {
                                    return Err(ArchiveError::Security(format!(
                                        "TAR GNU sparse extension headers exceed the {limit}-byte metadata limit"
                                    )));
                                }
                            }
                            isextended = block[504];
                            if isextended > 1 {
                                return Err(ArchiveError::InvalidArchive(format!(
                                    "GNU sparse: extension isextended must be 0 or 1, got {isextended}"
                                )));
                            }
                        }
                        sparse::validate_old_gnu(&header_data, &ext_bytes)?;
                        let mut entry = self.entry_with_pending_metadata(&raw);
                        let reason = sparse::old_gnu_reason(Some(&entry.name));
                        entry.kind = EntryKind::Other(TYPE_GNU_SPARSE);
                        let pos = self.position;
                        self.set_sparse_entry(reason, pos, data_len, data_len, padding);
                        return Ok(Some(entry));
                    }
                    if let Some(pax_sparse) = pending_pax_sparse.take() {
                        let body_start = self.position;
                        let mut body_remaining = data_len;
                        let body = if pax_sparse.map_in_body() && data_len <= 4 * 1024 * 1024 {
                            let body = self.read_body(data_len)?;
                            // The body (including the 1.0 map block) was
                            // consumed for validation; only padding is
                            // left to skip before the next header.
                            body_remaining = 0;
                            Some(body)
                        } else {
                            None
                        };
                        let format = pax_sparse.validate(raw.size, body.as_deref())?;
                        let mut entry = self.entry_with_pending_metadata(&raw);
                        if let Some(name) = pax_sparse.name() {
                            entry.name = name.to_string();
                        }
                        let reason = sparse::pax_reason(&pax_sparse, &format, &entry.name);
                        entry.kind = EntryKind::Other(TYPE_GNU_SPARSE);
                        self.set_sparse_entry(
                            reason,
                            body_start,
                            data_len,
                            body_remaining,
                            padding,
                        );
                        return Ok(Some(entry));
                    }
                    let entry = self.entry_with_pending_metadata(&raw);
                    self.body_remaining = data_len;
                    self.padding_remaining = padding;
                    self.data_offset = Some(self.position);
                    self.data_len = Some(data_len);
                    return Ok(Some(entry));
                }
            }
        }
    }

    /// Build an entry from `raw`, applying pending GNU long-name and pax
    /// `path` / `linkpath` overrides (consuming them).
    fn entry_with_pending_metadata(&mut self, raw: &RawHeader) -> ArchiveEntry {
        let mut entry = to_entry(raw);
        if let Some(name) = self.pending_long_name.take() {
            entry.name = name;
            if matches!(entry.kind, EntryKind::Directory) && !entry.name.ends_with('/') {
                entry.name.push('/');
            }
        }
        if let Some(path) = self.pending_pax_path.take() {
            entry.name = path;
        }
        if let Some(link) = self.pending_long_link.take() {
            entry.kind = match entry.kind {
                EntryKind::Symlink(_) => EntryKind::Symlink(link),
                EntryKind::HardLink(_) => EntryKind::HardLink(link),
                other => other,
            };
        }
        entry
    }

    /// Record a yielded sparse entry: its metadata is visible through
    /// `next_entry` / `entry_data_offset` / `entry_data_len`, its body is
    /// refused on read, and `body_remaining` / `padding_remaining`
    /// advance the stream past the entry on the next `next_entry`.
    fn set_sparse_entry(
        &mut self,
        reason: String,
        data_offset: u64,
        data_len: u64,
        body_remaining: u64,
        padding_remaining: u64,
    ) {
        self.sparse_reason = Some(reason);
        self.data_offset = Some(data_offset);
        self.data_len = Some(data_len);
        self.body_remaining = body_remaining;
        self.padding_remaining = padding_remaining;
    }

    /// Whether the entry most recently returned by
    /// [`next_entry`](Self::next_entry) is a GNU sparse member whose
    /// payload cannot be read (sparse reconstruction is not implemented).
    #[must_use]
    pub fn current_entry_is_sparse(&self) -> bool {
        self.sparse_reason.is_some()
    }

    /// Why the current sparse entry's data cannot be read, when
    /// [`current_entry_is_sparse`](Self::current_entry_is_sparse) is true.
    pub(crate) fn current_sparse_reason(&self) -> Option<&str> {
        self.sparse_reason.as_deref()
    }

    /// Absolute byte offset of the current entry's data within the
    /// stream (from the start of the source), valid after
    /// [`next_entry`](Self::next_entry) returned `Some` and until the
    /// next call. Accounts for the 512-byte header block of the entry
    /// and of any GNU long-name/link or pax extended headers that
    /// preceded it — so a file-backed stream can seek straight to
    /// `offset` and read `entry_data_len()` bytes.
    #[must_use]
    pub fn entry_data_offset(&self) -> Option<u64> {
        self.data_offset
    }

    /// Declared body length of the current entry, valid after
    /// [`next_entry`](Self::next_entry) returned `Some` (the header's
    /// size field, base-256 included).
    #[must_use]
    pub fn entry_data_len(&self) -> Option<u64> {
        self.data_len
    }

    /// Bytes consumed from the underlying source so far (the header
    /// blocks, bodies and padding the reader has passed).
    #[must_use]
    pub fn stream_position(&self) -> u64 {
        self.position
    }

    fn read_header_block(&mut self) -> Result<Option<[u8; HEADER_SIZE]>, ArchiveError> {
        let mut block = [0u8; HEADER_SIZE];
        let mut filled = 0usize;
        while filled < HEADER_SIZE {
            let n = self
                .inner
                .read(&mut block[filled..])
                .map_err(tar_stream_io)?;
            if n == 0 {
                if filled == 0 {
                    return Ok(None);
                }
                return Err(ArchiveError::InvalidArchive("truncated TAR header".into()));
            }
            filled += n;
            self.position += n as u64;
        }
        Ok(Some(block))
    }

    fn read_body(&mut self, len: u64) -> Result<Vec<u8>, ArchiveError> {
        let mut body = Vec::new();
        let mut remaining = len;
        let mut chunk = [0u8; 8192];
        while remaining > 0 {
            let want = usize::try_from(remaining)
                .unwrap_or(usize::MAX)
                .min(chunk.len());
            let n = self.inner.read(&mut chunk[..want]).map_err(tar_stream_io)?;
            if n == 0 {
                return Err(ArchiveError::InvalidArchive("truncated entry body".into()));
            }
            body.extend_from_slice(&chunk[..n]);
            remaining -= n as u64;
            self.position += n as u64;
        }
        Ok(body)
    }

    fn skip_exact(&mut self, mut n: u64) -> Result<(), ArchiveError> {
        let mut chunk = [0u8; 8192];
        while n > 0 {
            let want = usize::try_from(n).unwrap_or(usize::MAX).min(chunk.len());
            let read = self.inner.read(&mut chunk[..want]).map_err(tar_stream_io)?;
            if read == 0 {
                return Err(ArchiveError::InvalidArchive("truncated TAR archive".into()));
            }
            n -= read as u64;
            self.position += read as u64;
        }
        Ok(())
    }

    fn skip_remaining(&mut self) -> Result<(), ArchiveError> {
        let body = self.body_remaining;
        self.body_remaining = 0;
        let padding = self.padding_remaining;
        self.padding_remaining = 0;
        self.skip_exact(body)?;
        self.skip_exact(padding)
    }
}

fn tar_stream_io(source: io::Error) -> ArchiveError {
    ArchiveError::Io {
        context: "tar stream",
        path: String::new(),
        source,
    }
}

fn padding_u64(size: u64) -> u64 {
    let rem = size % BLOCK_SIZE as u64;
    if rem == 0 {
        0
    } else {
        BLOCK_SIZE as u64 - rem
    }
}

impl<R: Read> Read for TarStreamReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if let Some(reason) = &self.sparse_reason {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                ArchiveError::UnsupportedFeature {
                    reason: reason.clone(),
                },
            ));
        }
        if buf.is_empty() || self.body_remaining == 0 {
            return Ok(0);
        }
        let want = usize::try_from(self.body_remaining)
            .unwrap_or(usize::MAX)
            .min(buf.len());
        let n = self.inner.read(&mut buf[..want])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated TAR entry body",
            ));
        }
        self.body_remaining -= n as u64;
        self.position += n as u64;
        Ok(n)
    }
}

impl ArchiveReader for TarReader {
    fn entries(&mut self) -> Result<Vec<ArchiveEntry>, ArchiveError> {
        Ok(self.entries.clone())
    }

    fn read_entry(&mut self, index: usize) -> Result<Vec<u8>, ArchiveError> {
        let (offset, len) = self
            .spans
            .get(index)
            .ok_or_else(|| ArchiveError::InvalidArchive(format!("no entry {index}")))?;
        let end = offset
            .checked_add(*len)
            .ok_or_else(|| ArchiveError::InvalidArchive("tar entry span overflow".into()))?;
        self.data
            .get(*offset..end)
            .map(<[u8]>::to_vec)
            .ok_or_else(|| ArchiveError::InvalidArchive("tar entry body out of bounds".into()))
    }

    fn read_entry_bounded(
        &mut self,
        index: usize,
        policy: &crate::archive_core::security::SecurityPolicy,
        budget: &crate::archive_core::security::ExtractionBudget,
    ) -> Result<Vec<u8>, ArchiveError> {
        let limit = budget.remaining_stream_limit(policy);
        let (name, declared, span_len) = {
            let entry = self
                .entries
                .get(index)
                .ok_or_else(|| ArchiveError::InvalidArchive(format!("no entry {index}")))?;
            let span_len = self.spans.get(index).map_or(0, |&(_, len)| len as u64);
            (entry.name.clone(), entry.size.unwrap_or(span_len), span_len)
        };
        crate::archive_core::ensure_within_limit(&name, declared.max(span_len), limit)?;
        self.read_entry(index)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive_core::{ArchiveWriter, NewEntry, WriteOptions};
    use crate::tar::TarWriter;

    #[test]
    fn round_trip_via_traits() {
        let opts = WriteOptions::deterministic();
        let mut w = TarWriter::new();
        w.add_directory(&NewEntry::directory("dir", &opts), &opts)
            .unwrap();
        w.add_file(
            &NewEntry::file("dir/hello.txt", &opts),
            b"hello tar\n",
            &opts,
        )
        .unwrap();
        w.add_symlink(&NewEntry::symlink("dir/link", "../hello.txt", &opts), &opts)
            .unwrap();
        let bytes = w.finish_bytes().unwrap();

        let mut r = TarReader::from_bytes(&bytes).unwrap();
        let entries = r.entries().unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].name, "dir/");
        assert!(entries[0].is_directory());
        assert_eq!(entries[1].name, "dir/hello.txt");
        assert_eq!(r.read_entry(1).unwrap(), b"hello tar\n");
        assert_eq!(
            entries[2].kind,
            crate::archive_core::EntryKind::Symlink("../hello.txt".into())
        );
    }

    /// Regression: bsdtar/GNU tar write a `./` root entry for
    /// `tar -c -C dir .` archives; extraction must skip it, not abort
    /// the whole archive with a security error.
    #[test]
    fn extracts_tar_with_dot_root_entry() {
        fn header(name: &str, typeflag: u8, size: u32) -> [u8; 512] {
            let mut h = [0u8; 512];
            h[..name.len()].copy_from_slice(name.as_bytes());
            h[100..108].copy_from_slice(b"0000755\0"); // mode
            h[108..116].copy_from_slice(b"0000000\0"); // uid
            h[116..124].copy_from_slice(b"0000000\0"); // gid
            h[124..136].copy_from_slice(format!("{size:011o}\0").as_bytes());
            h[136..148].copy_from_slice(b"00000000000\0"); // mtime
            h[148..156].copy_from_slice(b"        ");
            h[156] = typeflag;
            let sum: u32 = h.iter().map(|&b| u32::from(b)).sum();
            h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
            h
        }
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&header("./", b'5', 0)); // bsdtar root
        bytes.extend_from_slice(&header("./note.txt", b'0', 6));
        bytes.extend_from_slice(b"hello\n");
        bytes.extend_from_slice(&[0u8; 1024]); // two zero blocks

        let mut r = TarReader::from_bytes(&bytes).unwrap();
        let entries = r.entries().unwrap();
        assert_eq!(entries.len(), 2);
        let dir = std::env::temp_dir().join(format!("omnizip-tar-dotroot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        r.extract_to(
            &dir,
            &crate::archive_core::security::SecurityPolicy::default(),
        )
        .expect("extract archive containing ./ root entry");
        assert_eq!(
            std::fs::read_to_string(dir.join("note.txt")).unwrap(),
            "hello\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_gnu_long_names() {
        let long_name = format!("deep/{}", "x".repeat(120));
        let opts = WriteOptions::deterministic();
        let mut w = TarWriter::new();
        w.add_file(&NewEntry::file(&long_name, &opts), b"data", &opts)
            .unwrap();
        let bytes = w.finish_bytes().unwrap();
        let mut r = TarReader::from_bytes(&bytes).unwrap();
        let entries = r.entries().unwrap();
        assert_eq!(entries[0].name, long_name);
        assert_eq!(r.read_entry(0).unwrap(), b"data");
    }

    struct ChunkedReader<'a> {
        data: &'a [u8],
        pos: usize,
        chunk: usize,
    }

    impl std::io::Read for ChunkedReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let avail = self.data.len() - self.pos;
            let n = buf.len().min(self.chunk).min(avail);
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    #[test]
    fn stream_reader_matches_from_bytes_over_small_chunks() {
        let opts = WriteOptions::deterministic();
        let mut w = TarWriter::new();
        w.add_directory(&NewEntry::directory("dir", &opts), &opts)
            .unwrap();
        w.add_file(
            &NewEntry::file("dir/hello.txt", &opts),
            b"hello tar\n",
            &opts,
        )
        .unwrap();
        let big: Vec<u8> = (0..20_000u32).map(|i| (i % 251) as u8).collect();
        w.add_file(&NewEntry::file("dir/big.bin", &opts), &big, &opts)
            .unwrap();
        let long = format!("dir/{}", "y".repeat(130));
        w.add_file(&NewEntry::file(&long, &opts), b"long\n", &opts)
            .unwrap();
        w.add_symlink(&NewEntry::symlink("dir/link", "hello.txt", &opts), &opts)
            .unwrap();
        let bytes = w.finish_bytes().unwrap();

        let mut reference = TarReader::from_bytes(&bytes).unwrap();
        let ref_entries = reference.entries().unwrap();
        let ref_bodies: Vec<Vec<u8>> = (0..ref_entries.len())
            .map(|i| reference.read_entry(i).unwrap())
            .collect();

        for chunk in [1usize, 7, 512, 4096] {
            let mut sr = TarStreamReader::new(ChunkedReader {
                data: &bytes,
                pos: 0,
                chunk,
            });
            let mut got_entries = Vec::new();
            let mut got_bodies = Vec::new();
            while let Some(entry) = sr.next_entry().unwrap() {
                let mut body = Vec::new();
                std::io::Read::read_to_end(&mut sr, &mut body).unwrap();
                got_entries.push(entry);
                got_bodies.push(body);
            }
            assert_eq!(got_entries, ref_entries, "chunk {chunk}");
            assert_eq!(got_bodies, ref_bodies, "chunk {chunk}");
        }
    }

    #[test]
    fn stream_reader_skips_unread_bodies() {
        let opts = WriteOptions::deterministic();
        let mut w = TarWriter::new();
        w.add_file(
            &NewEntry::file("first.bin", &opts),
            &vec![0xAB; 5000],
            &opts,
        )
        .unwrap();
        w.add_file(&NewEntry::file("second.txt", &opts), b"second body", &opts)
            .unwrap();
        w.add_file(&NewEntry::file("third.txt", &opts), b"third body", &opts)
            .unwrap();
        let bytes = w.finish_bytes().unwrap();
        let mut sr = TarStreamReader::new(ChunkedReader {
            data: &bytes,
            pos: 0,
            chunk: 3,
        });
        let e1 = sr.next_entry().unwrap().unwrap();
        assert_eq!(e1.name, "first.bin");
        let e2 = sr.next_entry().unwrap().unwrap();
        assert_eq!(e2.name, "second.txt");
        let mut body = Vec::new();
        std::io::Read::read_to_end(&mut sr, &mut body).unwrap();
        assert_eq!(body, b"second body");
        let e3 = sr.next_entry().unwrap().unwrap();
        assert_eq!(e3.name, "third.txt");
        assert!(sr.next_entry().unwrap().is_none());
    }

    #[test]
    fn stream_reader_works_over_gzip_reader() {
        let opts = WriteOptions::deterministic();
        let mut w = TarWriter::new();
        let data = b"gzipped tar payload\n".repeat(100);
        w.add_file(&NewEntry::file("inner.txt", &opts), &data, &opts)
            .unwrap();
        let tar = w.finish_bytes().unwrap();
        let gz = crate::archive_core::formats::gzip::compress(
            &tar,
            &crate::archive_core::formats::gzip::GzipOptions::default(),
        )
        .unwrap();
        let mut sr = TarStreamReader::new(crate::archive_core::formats::gzip::gzip_reader(
            std::io::Cursor::new(gz),
        ));
        let entry = sr.next_entry().unwrap().unwrap();
        assert_eq!(entry.name, "inner.txt");
        let mut body = Vec::new();
        std::io::Read::read_to_end(&mut sr, &mut body).unwrap();
        assert_eq!(body, data);
    }

    #[test]
    fn stream_reader_reports_truncated_body() {
        let opts = WriteOptions::deterministic();
        let mut w = TarWriter::new();
        w.add_file(&NewEntry::file("f.bin", &opts), &vec![0x42; 1000], &opts)
            .unwrap();
        let bytes = w.finish_bytes().unwrap();
        let truncated = &bytes[..HEADER_SIZE + 3];
        let mut sr = TarStreamReader::new(truncated);
        assert!(sr.next_entry().unwrap().is_some());
        let mut body = Vec::new();
        assert!(std::io::Read::read_to_end(&mut sr, &mut body).is_err());
    }

    fn pax_record(key: &str, value: &str) -> String {
        let mut record = format!(" {key}={value}\n");
        let mut len = record.len() + 1;
        loop {
            let candidate = format!("{len}{record}");
            if candidate.len() == len {
                return candidate;
            }
            len = candidate.len();
        }
    }

    fn tar_header(name: &str, typeflag: u8, size: usize, linkname: &str) -> [u8; 512] {
        let mut h = [0u8; 512];
        h[..name.len()].copy_from_slice(name.as_bytes());
        h[100..108].copy_from_slice(b"0000755\0"); // mode
        h[108..116].copy_from_slice(b"0000000\0"); // uid
        h[116..124].copy_from_slice(b"0000000\0"); // gid
        h[124..136].copy_from_slice(format!("{size:011o}\0").as_bytes());
        h[136..148].copy_from_slice(b"00000000000\0"); // mtime
        h[148..156].copy_from_slice(b"        ");
        h[156] = typeflag;
        if !linkname.is_empty() {
            h[157..157 + linkname.len()].copy_from_slice(linkname.as_bytes());
        }
        let sum: u32 = h.iter().map(|&b| u32::from(b)).sum();
        h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        h
    }

    /// Regression: pax extended-header values must drop the `key=` prefix
    /// and the trailing newline (`path=...` used to become the entry name)
    /// (issue #914).
    #[test]
    fn pax_extended_header_strips_key_prefix() {
        let path = format!("pax/{}", "p".repeat(120));
        let link = format!("pax/{}", "l".repeat(120));
        let mut records = pax_record("path", &path);
        records.push_str(&pax_record("linkpath", &link));
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&tar_header("pax", b'x', records.len(), ""));
        bytes.extend_from_slice(records.as_bytes());
        let pad = (512 - records.len() % 512) % 512;
        bytes.extend_from_slice(&vec![0u8; pad]);
        bytes.extend_from_slice(&tar_header("placeholder", b'2', 0, "shortlink"));
        bytes.extend_from_slice(&[0u8; 1024]);

        let mut r = TarReader::from_bytes(&bytes).unwrap();
        let entries = r.entries().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, path);
        assert_eq!(
            entries[0].kind,
            crate::archive_core::EntryKind::Symlink(link.clone())
        );

        let mut sr = TarStreamReader::new(std::io::Cursor::new(&bytes));
        let entry = sr.next_entry().unwrap().unwrap();
        assert_eq!(entry.name, path);
        assert_eq!(entry.kind, crate::archive_core::EntryKind::Symlink(link));
        assert!(sr.next_entry().unwrap().is_none());
    }

    /// GNU base-256 size field (the 0x80 high-bit form used for sizes
    /// that do not fit the 11-octal-digit field).
    fn tar_header_base256(name: &str, typeflag: u8, size: u64) -> [u8; 512] {
        let mut h = tar_header(name, typeflag, 0, "");
        let mut field = [0u8; 12];
        field[0] = 0x80;
        field[4..12].copy_from_slice(&size.to_be_bytes());
        h[124..136].copy_from_slice(&field);
        h[148..156].copy_from_slice(b"        ");
        let sum: u32 = h.iter().map(|&b| u32::from(b)).sum();
        h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        h
    }

    /// Issue #925: TarStreamReader exposes the absolute byte offset and
    /// declared length of the current entry's data — locating the body
    /// through GNU long names, pax extended headers (path/linkpath),
    /// base-256 sizes and an unread skipped entry.
    #[test]
    fn stream_reader_exposes_entry_data_offset_and_len() {
        let long_name = format!("gnu/{}", "g".repeat(120));
        let pax_path = format!("pax/{}", "p".repeat(120));
        let pax_link = format!("pax/{}", "l".repeat(120));
        let gnu_body = b"gnu long-name body";
        let pax_symlink_body = b"";
        let base256_body = b"base-256 sized body";
        let skipped_body = b"skip me entirely";
        let tail_body = b"after the skipped entry";

        let mut records = pax_record("path", &pax_path);
        records.push_str(&pax_record("linkpath", &pax_link));
        let mut bytes = Vec::new();
        // pax extended header + symlink entry (size 0)
        bytes.extend_from_slice(&tar_header("pax", b'x', records.len(), ""));
        bytes.extend_from_slice(records.as_bytes());
        let pad = (512 - records.len() % 512) % 512;
        bytes.extend_from_slice(&vec![0u8; pad]);
        bytes.extend_from_slice(&tar_header(
            "placeholder",
            b'2',
            pax_symlink_body.len(),
            "shortlink",
        ));
        // GNU long name header + entry
        let mut lname = long_name.clone().into_bytes();
        lname.push(0);
        bytes.extend_from_slice(&tar_header("././@LongLink", b'L', lname.len(), ""));
        bytes.extend_from_slice(&lname);
        bytes.extend_from_slice(&vec![0u8; (512 - lname.len() % 512) % 512]);
        bytes.extend_from_slice(&tar_header("placeholder", b'0', gnu_body.len(), ""));
        bytes.extend_from_slice(gnu_body);
        bytes.extend_from_slice(&vec![0u8; (512 - gnu_body.len() % 512) % 512]);
        // base-256 size entry
        bytes.extend_from_slice(&tar_header_base256(
            "bin.dat",
            b'0',
            base256_body.len() as u64,
        ));
        bytes.extend_from_slice(base256_body);
        bytes.extend_from_slice(&vec![0u8; (512 - base256_body.len() % 512) % 512]);
        // entry skipped without reading
        bytes.extend_from_slice(&tar_header("skipped.dat", b'0', skipped_body.len(), ""));
        bytes.extend_from_slice(skipped_body);
        bytes.extend_from_slice(&vec![0u8; (512 - skipped_body.len() % 512) % 512]);
        // last entry after the skipped one
        bytes.extend_from_slice(&tar_header("tail.txt", b'0', tail_body.len(), ""));
        bytes.extend_from_slice(tail_body);
        bytes.extend_from_slice(&vec![0u8; (512 - tail_body.len() % 512) % 512]);
        bytes.extend_from_slice(&[0u8; 1024]);

        let mut sr = TarStreamReader::new(std::io::Cursor::new(&bytes));

        // pax symlink: offset points at its (empty) data, right after the headers
        let e = sr.next_entry().unwrap().unwrap();
        assert_eq!(e.name, pax_path);
        assert_eq!(sr.entry_data_len(), Some(0));
        let off = sr.entry_data_offset().unwrap() as usize;
        assert_eq!(off, 512 + records.len() + pad + 512);
        assert_eq!(sr.stream_position(), off as u64);

        // GNU long name: 512-byte name block + 512 name payload + 512 name pad + 512 header
        let e = sr.next_entry().unwrap().unwrap();
        assert_eq!(e.name, long_name);
        let off = sr.entry_data_offset().unwrap() as usize;
        assert_eq!(sr.entry_data_len(), Some(gnu_body.len() as u64));
        assert_eq!(&bytes[off..off + gnu_body.len()], gnu_body);
        let mut got = Vec::new();
        std::io::Read::read_to_end(&mut sr, &mut got).unwrap();
        assert_eq!(got, gnu_body);

        // base-256 size entry
        let e = sr.next_entry().unwrap().unwrap();
        assert_eq!(e.name, "bin.dat");
        let off = sr.entry_data_offset().unwrap() as usize;
        assert_eq!(sr.entry_data_len(), Some(base256_body.len() as u64));
        assert_eq!(&bytes[off..off + base256_body.len()], base256_body);
        let mut got = Vec::new();
        std::io::Read::read_to_end(&mut sr, &mut got).unwrap();
        assert_eq!(got, base256_body);

        // skipped entry: leave the body unread; next_entry skips it
        let e = sr.next_entry().unwrap().unwrap();
        assert_eq!(e.name, "skipped.dat");
        let off = sr.entry_data_offset().unwrap() as usize;
        assert_eq!(sr.entry_data_len(), Some(skipped_body.len() as u64));
        assert_eq!(&bytes[off..off + skipped_body.len()], skipped_body);

        // entry after the skip still reports the right offset
        let e = sr.next_entry().unwrap().unwrap();
        assert_eq!(e.name, "tail.txt");
        let off = sr.entry_data_offset().unwrap() as usize;
        assert_eq!(sr.entry_data_len(), Some(tail_body.len() as u64));
        assert_eq!(&bytes[off..off + tail_body.len()], tail_body);
        let mut got = Vec::new();
        std::io::Read::read_to_end(&mut sr, &mut got).unwrap();
        assert_eq!(got, tail_body);

        assert!(sr.next_entry().unwrap().is_none());
        assert_eq!(sr.entry_data_offset(), None);
        assert_eq!(sr.entry_data_len(), None);
    }
}
