//! Chunked IO — port of the Ruby gem's `chunked/` subsystem
//! (`omnizip-rs #712`): a bounded-memory writer that splits
//! output into fixed-size chunks (`Writer::DEFAULT_CHUNK_SIZE` =
//! 64 MiB), a chunked file reader, plus a memory budget manager
//! (`MemoryManager`, 256 MiB default) with allocate/release
//! accounting and disk-spill strategy.
//!
//! # Bounded-memory file API
//!
//! [`compress_file`] and [`decompress_file`] are file-to-file codec
//! helpers with an explicit memory budget: input and output are moved
//! through [`ChunkedReader`] and [`ChunkedFileWriter`], frame buffers are
//! accounted by [`MemoryManager`], and a logical chunk that does not fit
//! the budget is staged on disk (`SpillStrategy::Disk`) and encoded in
//! smaller frames — or rejected (`SpillStrategy::Error`). The framed
//! container (`OZCK` v1) is deterministic and self-describing; see
//! [`ChunkedFileOptions`] for the budget semantics.

#![forbid(unsafe_code)]

use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use crate::codecs::{Codec, CodecId, CompressionLevel, OmnizipError};

/// Default chunk size (the Ruby `Writer::DEFAULT_CHUNK_SIZE`).
pub const DEFAULT_CHUNK_SIZE: usize = 64 * 1024 * 1024;
/// Default memory budget (the Ruby `MemoryManager::DEFAULT_MAX_MEMORY`).
pub const DEFAULT_MAX_MEMORY: usize = 256 * 1024 * 1024;
/// Flush a file writer every N chunks (the Ruby `FLUSH_THRESHOLD`).
pub const FLUSH_THRESHOLD: usize = 10;

/// What [`MemoryManager::allocate`] granted: an in-memory budget
/// reservation (the caller holds the buffer) or a disk spill file the
/// manager created and tracks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Allocation {
    /// The reservation fits the budget; `size` bytes are accounted.
    Memory { size: usize },
    /// Over budget with [`SpillStrategy::Disk`]: the caller should
    /// write to this tracked temp file instead.
    Disk { path: PathBuf },
}

/// Overflow behavior when the budget would be exceeded (the Ruby
/// `strategy:` option).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpillStrategy {
    /// Grant a disk spill file.
    Disk,
    /// Report a memory error instead.
    Error,
}

/// Memory budget with allocate/release accounting, disk-spill
/// strategy, and tracked-temp-file cleanup (the Ruby
/// `MemoryManager`, minus the String-buffer identity map — Rust
/// callers own their buffers; only the accounting flows through
/// here).
#[derive(Debug)]
pub struct MemoryManager {
    max: usize,
    live: usize,
    peak: usize,
    temp_dir: Option<PathBuf>,
    strategy: SpillStrategy,
    spilled: Vec<PathBuf>,
    spill_seq: u64,
}

impl MemoryManager {
    #[must_use]
    pub fn new(max: usize) -> Self {
        Self {
            max,
            live: 0,
            peak: 0,
            temp_dir: None,
            strategy: SpillStrategy::Disk,
            spilled: Vec::new(),
            spill_seq: 0,
        }
    }

    /// Set the temp directory for spill files (the Ruby `temp_dir:`).
    #[must_use]
    pub fn temp_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.temp_dir = Some(dir.into());
        self
    }

    /// Set the overflow strategy (the Ruby `strategy:`).
    #[must_use]
    pub fn strategy(mut self, strategy: SpillStrategy) -> Self {
        self.strategy = strategy;
        self
    }

    /// Reserve `size` bytes, or spill to disk / report an error per
    /// the strategy (the Ruby `allocate`).
    ///
    /// # Errors
    ///
    /// `Err(MemoryError)` under [`SpillStrategy::Error`] when the
    /// budget would be exceeded; I/O errors while creating a spill
    /// file under [`SpillStrategy::Disk`].
    pub fn allocate(&mut self, size: usize) -> Result<Allocation, MemoryError> {
        if self.live.saturating_add(size) <= self.max {
            self.live += size;
            if self.live > self.peak {
                self.peak = self.live;
            }
            return Ok(Allocation::Memory { size });
        }
        match self.strategy {
            SpillStrategy::Disk => {
                let path = self.create_spill_file().map_err(|e| MemoryError {
                    reason: format!("spill file creation failed: {e}"),
                })?;
                Ok(Allocation::Disk { path })
            }
            SpillStrategy::Error => Err(MemoryError {
                reason: format!(
                    "Memory limit exceeded: {} > {}",
                    self.live.saturating_add(size),
                    self.max
                ),
            }),
        }
    }

    /// Return `size` reserved bytes.
    pub fn release(&mut self, size: usize) {
        self.live = self.live.saturating_sub(size);
    }

    /// Spill `data` to a new tracked temp file (the Ruby
    /// `spill_to_disk`).
    ///
    /// # Errors
    ///
    /// I/O errors while creating or writing the file.
    pub fn spill_to_disk(&mut self, data: &[u8]) -> io::Result<PathBuf> {
        let path = self.create_spill_file()?;
        fs::write(&path, data)?;
        Ok(path)
    }

    /// Delete a tracked spill file, returning its size (the Ruby
    /// `release_temp_file`). Untracked files are left alone and
    /// report 0.
    ///
    /// # Errors
    ///
    /// I/O errors while statting or removing the file.
    pub fn release_file(&mut self, path: &Path) -> io::Result<u64> {
        if let Some(i) = self.spilled.iter().position(|p| p == path) {
            self.spilled.remove(i);
            let size = fs::metadata(path)?.len();
            fs::remove_file(path)?;
            Ok(size)
        } else {
            Ok(0)
        }
    }

    /// Bytes currently reserved.
    #[must_use]
    pub fn live(&self) -> usize {
        self.live
    }

    /// High-water mark of bytes reserved since construction.
    #[must_use]
    pub fn peak(&self) -> usize {
        self.peak
    }

    /// Configured budget (`MemoryManager::new(max)`).
    #[must_use]
    pub fn budget(&self) -> usize {
        self.max
    }

    /// Budget headroom, floored at 0 (the Ruby `available`).
    #[must_use]
    pub fn available(&self) -> usize {
        self.max.saturating_sub(self.live)
    }

    #[must_use]
    pub fn over_limit(&self) -> bool {
        self.live > self.max
    }

    /// Reserved ÷ budget, 0.0..=1.0+ (the Ruby `usage_ratio`).
    #[must_use]
    pub fn usage_ratio(&self) -> f64 {
        if self.max == 0 {
            0.0
        } else {
            self.live as f64 / self.max as f64
        }
    }

    /// Delete every tracked spill file and reset the accounting (the
    /// Ruby `cleanup`).
    pub fn cleanup(&mut self) {
        for path in self.spilled.drain(..) {
            let _ = fs::remove_file(path);
        }
        self.live = 0;
    }

    fn create_spill_file(&mut self) -> io::Result<PathBuf> {
        self.spill_seq += 1;
        let dir = self.temp_dir.clone().unwrap_or_else(std::env::temp_dir);
        fs::create_dir_all(&dir)?;
        let path = dir.join(format!(
            "omnizip_chunk_{}_{:x}.tmp",
            std::process::id(),
            self.spill_seq
        ));
        // Create (truncate) eagerly so the caller can write immediately.
        fs::File::create(&path)?;
        self.spilled.push(path.clone());
        Ok(path)
    }
}

/// Memory budget exceeded (the Ruby `Chunked::MemoryError`).
#[derive(Debug, Clone)]
pub struct MemoryError {
    /// Human-readable cause.
    pub reason: String,
}

impl std::fmt::Display for MemoryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "memory error: {}", self.reason)
    }
}

impl std::error::Error for MemoryError {}

/// Receives one chunk at a time, in order. Implementations: a file
/// per chunk (`ChunkFiles`), a hash, a network stream — anything
/// that never needs the whole input in memory.
pub trait ChunkSink {
    /// Persist chunk `index` (`data.len() == chunk_size` except for
    /// the final chunk).
    ///
    /// # Errors
    ///
    /// Implementation-specific I/O errors.
    fn write_chunk(&mut self, index: usize, data: &[u8]) -> io::Result<()>;
}

/// Splits a byte stream into fixed-size files under a directory:
/// `NAME.0000`, `NAME.0001`, … (4-digit, zero-padded — sorts
/// lexically up to 10,000 chunks; use a wider pad for more).
pub struct ChunkFiles {
    dir: PathBuf,
    name: String,
}

impl ChunkFiles {
    #[must_use]
    pub fn new(dir: impl Into<PathBuf>, name: impl Into<String>) -> Self {
        Self {
            dir: dir.into(),
            name: name.into(),
        }
    }

    fn path(&self, index: usize) -> PathBuf {
        self.dir.join(format!("{}.{:04}", self.name, index))
    }
}

impl ChunkSink for ChunkFiles {
    fn write_chunk(&mut self, index: usize, data: &[u8]) -> io::Result<()> {
        std::fs::write(self.path(index), data)
    }
}

/// Fixed-size chunked writer (the Ruby `Writer`): `write` buffers
/// into the current chunk; full chunks flush to the sink. `finish`
/// flushes the tail. Chunk boundaries are a pure function of the
/// input — byte order and size are independent of the write
/// partitioning.
pub struct ChunkedWriter<S: ChunkSink> {
    sink: S,
    chunk_size: usize,
    buf: Vec<u8>,
    written_chunks: usize,
    written_bytes: u64,
}

impl<S: ChunkSink> ChunkedWriter<S> {
    #[must_use]
    pub fn new(sink: S, chunk_size: usize) -> Self {
        Self {
            sink,
            chunk_size: chunk_size.max(1),
            buf: Vec::new(),
            written_chunks: 0,
            written_bytes: 0,
        }
    }

    /// Absorb `data`, flushing every full chunk.
    ///
    /// # Errors
    ///
    /// Sink errors propagate.
    pub fn write(&mut self, mut data: &[u8]) -> io::Result<()> {
        loop {
            let room = self.chunk_size - self.buf.len();
            let take = room.min(data.len());
            self.buf.extend_from_slice(&data[..take]);
            data = &data[take..];
            if self.buf.len() == self.chunk_size {
                let chunk = std::mem::take(&mut self.buf);
                self.sink.write_chunk(self.written_chunks, &chunk)?;
                self.written_chunks += 1;
                self.written_bytes += chunk.len() as u64;
            }
            if data.is_empty() {
                return Ok(());
            }
        }
    }

    /// Flush the tail chunk (no-op when the stream was chunk-
    /// aligned) and return `(chunks, bytes)`.
    ///
    /// # Errors
    ///
    /// Sink errors propagate.
    pub fn finish(mut self) -> io::Result<(usize, u64)> {
        if !self.buf.is_empty() {
            let chunk = std::mem::take(&mut self.buf);
            let index = self.written_chunks;
            self.sink.write_chunk(index, &chunk)?;
            self.written_chunks += 1;
            self.written_bytes += chunk.len() as u64;
        }
        Ok((self.written_chunks, self.written_bytes))
    }

    /// Bytes accepted so far (accepted, not necessarily flushed).
    #[must_use]
    pub fn written_bytes(&self) -> u64 {
        self.written_bytes + self.buf.len() as u64
    }
}

/// Incremental file writer (the Ruby `Writer`): appends chunks to an
/// output path, flushing the handle every [`FLUSH_THRESHOLD`] chunks.
pub struct ChunkedFileWriter {
    handle: Option<fs::File>,
    output_path: PathBuf,
    chunk_size: usize,
    written: u64,
    chunks_written: usize,
    chunks_since_flush: usize,
}

impl ChunkedFileWriter {
    /// Target `output_path`, chunking at `chunk_size` (0/default →
    /// [`DEFAULT_CHUNK_SIZE`]).
    #[must_use]
    pub fn new(output_path: impl Into<PathBuf>, chunk_size: usize) -> Self {
        Self {
            handle: None,
            output_path: output_path.into(),
            chunk_size: if chunk_size == 0 {
                DEFAULT_CHUNK_SIZE
            } else {
                chunk_size
            },
            written: 0,
            chunks_written: 0,
            chunks_since_flush: 0,
        }
    }

    fn ensure_open(&mut self) -> io::Result<&mut fs::File> {
        if self.handle.is_none() {
            self.handle = Some(fs::File::create(&self.output_path)?);
        }
        Ok(self.handle.as_mut().expect("just set"))
    }

    /// Append one chunk (the Ruby `write_chunk`); returns bytes
    /// accepted. Flushes the handle every [`FLUSH_THRESHOLD`] chunks.
    ///
    /// # Errors
    ///
    /// I/O errors on create/write/flush.
    pub fn write_chunk(&mut self, chunk: &[u8]) -> io::Result<u64> {
        let handle = self.ensure_open()?;
        handle.write_all(chunk)?;
        self.written += chunk.len() as u64;
        self.chunks_written += 1;
        self.chunks_since_flush += 1;
        if self.chunks_since_flush >= FLUSH_THRESHOLD {
            self.handle.as_mut().expect("open").flush()?;
            self.chunks_since_flush = 0;
        }
        Ok(chunk.len() as u64)
    }

    /// Chunks accepted so far.
    #[must_use]
    pub fn chunks_written(&self) -> usize {
        self.chunks_written
    }

    /// Bytes accepted so far (the Ruby `written`).
    #[must_use]
    pub fn written(&self) -> u64 {
        self.written
    }

    /// Flush and drop the handle (the Ruby close).
    ///
    /// # Errors
    ///
    /// I/O errors on flush.
    pub fn close(&mut self) -> io::Result<()> {
        if let Some(mut f) = self.handle.take() {
            f.flush()?;
        }
        Ok(())
    }
}

/// Read a chunk-file set produced by [`ChunkFiles`] back into one
/// buffer, in index order. (The `Reader` half of the Ruby pair;
/// callers processing chunks one at a time should read the files
/// individually to stay bounded.)
///
/// # Errors
///
/// Missing chunk or I/O error.
pub fn read_chunks(dir: &Path, name: &str) -> io::Result<Vec<u8>> {
    let files = ChunkFiles::new(dir, name);
    let mut out = Vec::new();
    for index in 0.. {
        let path = files.path(index);
        if !path.is_file() {
            if index == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("no chunk 0 under {}", dir.display()),
                ));
            }
            return Ok(out);
        }
        out.extend_from_slice(&std::fs::read(&path)?);
    }
    unreachable!("loop returns")
}

/// Bounded chunked reader over a file (the Ruby `Reader`): hands out
/// one `chunk_size` slice of the file at a time — never the whole
/// file — with progress/count/remaining accessors.
pub struct ChunkedReader {
    inner: Box<dyn Read>,
    chunk_size: usize,
    total: u64,
    position: u64,
}

impl ChunkedReader {
    /// Open `path` for chunked reading. `total` comes from the file
    /// metadata, like the Ruby `File.size`.
    ///
    /// # Errors
    ///
    /// I/O errors on open or stat.
    pub fn from_path(path: impl AsRef<Path>, chunk_size: usize) -> io::Result<Self> {
        let file = fs::File::open(path)?;
        let total = file.metadata()?.len();
        Ok(Self::new(file, chunk_size, total))
    }

    /// Wrap any reader; `total` (when known) powers the progress and
    /// chunk-count accessors.
    #[must_use]
    pub fn new(inner: impl Read + 'static, chunk_size: usize, total: u64) -> Self {
        Self {
            inner: Box::new(inner),
            chunk_size: chunk_size.max(1),
            total,
            position: 0,
        }
    }

    /// Next chunk, or `None` at EOF (the Ruby `read_chunk`).
    ///
    /// # Errors
    ///
    /// I/O errors on read.
    pub fn next_chunk(&mut self) -> io::Result<Option<Vec<u8>>> {
        if self.position >= self.total {
            return Ok(None);
        }
        let want = self.chunk_size.min((self.total - self.position) as usize);
        let mut chunk = Vec::with_capacity(want);
        (&mut self.inner)
            .take(want as u64)
            .read_to_end(&mut chunk)?;
        if chunk.is_empty() {
            return Ok(None);
        }
        self.position += chunk.len() as u64;
        Ok(Some(chunk))
    }

    /// Fraction consumed, 0.0..=1.0 (the Ruby `progress`).
    #[must_use]
    pub fn progress(&self) -> f64 {
        if self.total == 0 {
            1.0
        } else {
            self.position as f64 / self.total as f64
        }
    }

    /// True when everything has been read (the Ruby `eof?`).
    #[must_use]
    pub fn eof(&self) -> bool {
        self.position >= self.total
    }

    /// Chunks the file divides into (the Ruby `chunk_count`).
    #[must_use]
    pub fn chunk_count(&self) -> u64 {
        self.total.div_ceil(self.chunk_size as u64)
    }

    /// Bytes not yet read (the Ruby `remaining`).
    #[must_use]
    pub fn remaining(&self) -> u64 {
        self.total - self.position.min(self.total)
    }
}

// ============================================================================
// Bounded-memory chunked file codec API
// ============================================================================

/// Magic bytes at the start of an `OZCK` chunked file.
pub const CHUNKED_FILE_MAGIC: [u8; 4] = *b"OZCK";
/// Current chunked file format version.
pub const CHUNKED_FILE_VERSION: u8 = 1;
/// Fixed header length: magic (4) + version (1) + wire-format id (2 LE) +
/// level (1) + logical chunk size (4 LE) + reserved (4 zero bytes).
pub const CHUNKED_FILE_HEADER_LEN: usize = 16;
/// Per-frame header length: compressed length (4 LE) + plain length (4 LE).
pub const CHUNKED_FILE_FRAME_HEADER_LEN: usize = 8;

/// Fixed per-frame overhead budgeted for codec headers/tables (16 KiB).
const FRAME_OVERHEAD: usize = 16 * 1024;
/// Minimum compressed-frame expansion headroom (1 KiB) for tiny frames.
const MIN_FRAME_HEADROOM: usize = 1024;
/// Compression expansion headroom cap for large frames (64 KiB).
const MAX_FRAME_HEADROOM: usize = 64 * 1024;

/// Options for [`compress_file`] / [`decompress_file`].
///
/// # Memory budget
///
/// `memory_budget` bounds the resident bytes the helper reserves through
/// [`MemoryManager`] for frame buffers. A frame of `p` plaintext bytes is
/// budgeted as `p` (plaintext) + `p + p/8 + clamp(p, 1 KiB, 64 KiB)`
/// (compressed form, 12.5 % expansion + header headroom) + 16 KiB fixed
/// overhead, plus a small streaming copy window (`budget / 16`, capped at
/// 64 KiB).
///
/// When the logical `chunk_size` does not fit that budget:
///
/// - [`SpillStrategy::Disk`] stages the logical chunk in a tracked temp
///   file (`MemoryManager::spill_to_disk`) and encodes it in smaller
///   frames that do fit, so resident memory stays within the budget while
///   the chunk is read from/written to disk.
/// - [`SpillStrategy::Error`] returns [`ChunkedFileError::Memory`] before
///   creating the output file.
///
/// Decompression requires the budget to hold one frame (plaintext +
/// compressed + overhead); a file written with a larger budget is rejected
/// with a memory error rather than exceeding the caller's budget.
#[derive(Clone, Debug)]
pub struct ChunkedFileOptions {
    /// Compression level passed to the codec encoder.
    pub level: CompressionLevel,
    /// Logical plaintext chunk size used when framing (0 → [`DEFAULT_CHUNK_SIZE`]).
    pub chunk_size: usize,
    /// Resident frame-buffer budget in bytes (0 → [`DEFAULT_MAX_MEMORY`]).
    pub memory_budget: usize,
    /// What to do when a logical chunk exceeds the memory budget.
    pub strategy: SpillStrategy,
    /// Directory for spill files (defaults to the OS temp dir).
    pub temp_dir: Option<PathBuf>,
}

impl ChunkedFileOptions {
    /// Options at `level` with default chunk size (64 MiB), default
    /// budget (256 MiB) and [`SpillStrategy::Disk`].
    #[must_use]
    pub fn new(level: CompressionLevel) -> Self {
        Self {
            level,
            chunk_size: DEFAULT_CHUNK_SIZE,
            memory_budget: DEFAULT_MAX_MEMORY,
            strategy: SpillStrategy::Disk,
            temp_dir: None,
        }
    }

    /// Set the logical plaintext chunk size (0 selects the default).
    #[must_use]
    pub fn with_chunk_size(mut self, chunk_size: usize) -> Self {
        self.chunk_size = chunk_size;
        self
    }

    /// Set the resident frame-buffer budget in bytes (0 selects the default).
    #[must_use]
    pub fn with_memory_budget(mut self, memory_budget: usize) -> Self {
        self.memory_budget = memory_budget;
        self
    }

    /// Set the overflow strategy.
    #[must_use]
    pub fn with_strategy(mut self, strategy: SpillStrategy) -> Self {
        self.strategy = strategy;
        self
    }

    /// Set the spill-file directory.
    #[must_use]
    pub fn with_temp_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.temp_dir = Some(dir.into());
        self
    }

    fn normalized(&self) -> Result<(usize, usize), ChunkedFileError> {
        let chunk_size = if self.chunk_size == 0 {
            DEFAULT_CHUNK_SIZE
        } else {
            self.chunk_size
        };
        let budget = if self.memory_budget == 0 {
            DEFAULT_MAX_MEMORY
        } else {
            self.memory_budget
        };
        if u32::try_from(chunk_size).is_err() {
            return Err(ChunkedFileError::InvalidOptions(format!(
                "chunk_size {chunk_size} exceeds u32::MAX"
            )));
        }
        Ok((chunk_size, budget))
    }
}

impl Default for ChunkedFileOptions {
    fn default() -> Self {
        Self::new(CompressionLevel::default())
    }
}

/// Statistics from one [`compress_file`] / [`decompress_file`] call.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChunkedFileStats {
    /// Frames written (compress) or read (decompress).
    pub chunks: usize,
    /// Bytes read from the input file (header and frame headers included
    /// on decompression).
    pub input_bytes: u64,
    /// Bytes written to the output file (header and frame headers
    /// included on compression).
    pub output_bytes: u64,
    /// Sum of frame plaintext lengths.
    pub plaintext_bytes: u64,
    /// Sum of frame compressed-payload lengths (headers excluded).
    pub compressed_payload_bytes: u64,
    /// Logical chunks staged on disk under [`SpillStrategy::Disk`].
    pub spilled_chunks: usize,
    /// Peak resident bytes accounted by [`MemoryManager`] (`<= memory_budget`).
    pub peak_memory_bytes: usize,
}

/// Errors from the chunked file APIs.
#[derive(Debug, thiserror::Error)]
pub enum ChunkedFileError {
    /// Filesystem I/O failed.
    #[error(transparent)]
    Io(#[from] io::Error),
    /// The memory budget or spill policy rejected an allocation.
    #[error(transparent)]
    Memory(#[from] MemoryError),
    /// The codec encoder/decoder failed.
    #[error(transparent)]
    Codec(#[from] OmnizipError),
    /// Options are invalid for this container.
    #[error("invalid chunked file options: {0}")]
    InvalidOptions(String),
    /// The framed stream is malformed or truncated.
    #[error("chunked file format error: {0}")]
    Format(String),
    /// The file was written for a different codec wire format.
    #[error("codec mismatch: file uses wire format {found}, codec is {expected}")]
    CodecMismatch {
        /// Wire format the caller's codec produces.
        expected: CodecId,
        /// Wire format recorded in the file header.
        found: CodecId,
    },
}

/// Streaming copy window for the file APIs: `budget / 16`, capped at 64 KiB.
fn copy_window(budget: usize) -> usize {
    (budget / 16).clamp(1, 64 * 1024)
}

/// Budgeted resident bytes for one frame of `plain_len` plaintext bytes.
fn frame_resident(plain_len: usize) -> usize {
    let compressed_headroom = plain_len
        .saturating_add(plain_len / 8)
        .saturating_add(plain_len.clamp(MIN_FRAME_HEADROOM, MAX_FRAME_HEADROOM));
    plain_len
        .saturating_add(compressed_headroom)
        .saturating_add(FRAME_OVERHEAD)
}

/// Largest plaintext frame size whose [`frame_resident`] fits `budget`
/// alongside the [`copy_window`].
fn max_frame_plain(budget: usize) -> usize {
    let window = copy_window(budget);
    // p <= 1 KiB: resident = (17/8)p + 16 KiB + 1 KiB (+ window).
    let small_fixed = FRAME_OVERHEAD
        .saturating_add(MIN_FRAME_HEADROOM)
        .saturating_add(window);
    if budget <= small_fixed.saturating_add(17) {
        return 0;
    }
    let p = budget.saturating_sub(small_fixed).saturating_mul(8) / 17;
    if p <= MIN_FRAME_HEADROOM {
        return p;
    }
    // 1 KiB < p <= 64 KiB: resident = (25/8)p + 16 KiB (+ window).
    let mid_fixed = FRAME_OVERHEAD.saturating_add(window);
    if budget <= mid_fixed.saturating_add(25) {
        return 0;
    }
    let p = budget.saturating_sub(mid_fixed).saturating_mul(8) / 25;
    if p <= MAX_FRAME_HEADROOM {
        return p;
    }
    // p > 64 KiB: resident = (17/8)p + 16 KiB + 64 KiB (+ window).
    let large_fixed = mid_fixed.saturating_add(MAX_FRAME_HEADROOM);
    if budget <= large_fixed.saturating_add(17) {
        return 0;
    }
    budget.saturating_sub(large_fixed).saturating_mul(8) / 17
}

fn encode_file_header(
    codec: &dyn Codec,
    level: u8,
    chunk_size: usize,
) -> Result<[u8; CHUNKED_FILE_HEADER_LEN], ChunkedFileError> {
    let chunk_u32 = u32::try_from(chunk_size).map_err(|_| {
        ChunkedFileError::InvalidOptions(format!("chunk_size {chunk_size} exceeds u32::MAX"))
    })?;
    let mut header = [0u8; CHUNKED_FILE_HEADER_LEN];
    header[0..4].copy_from_slice(&CHUNKED_FILE_MAGIC);
    header[4] = CHUNKED_FILE_VERSION;
    header[5..7].copy_from_slice(&codec.wire_format().as_u16().to_le_bytes());
    header[7] = level;
    header[8..12].copy_from_slice(&chunk_u32.to_le_bytes());
    // bytes 12..16 are reserved zero.
    Ok(header)
}

fn write_frame(
    writer: &mut ChunkedFileWriter,
    compressed: &[u8],
    plain_len: usize,
) -> Result<(), ChunkedFileError> {
    let compressed_len = u32::try_from(compressed.len()).map_err(|_| {
        ChunkedFileError::Format(format!(
            "compressed frame length {} exceeds u32::MAX",
            compressed.len()
        ))
    })?;
    let plain_u32 = u32::try_from(plain_len).map_err(|_| {
        ChunkedFileError::Format(format!(
            "plaintext frame length {plain_len} exceeds u32::MAX"
        ))
    })?;
    let mut header = [0u8; CHUNKED_FILE_FRAME_HEADER_LEN];
    header[0..4].copy_from_slice(&compressed_len.to_le_bytes());
    header[4..8].copy_from_slice(&plain_u32.to_le_bytes());
    writer.write_chunk(&header)?;
    writer.write_chunk(compressed)?;
    Ok(())
}

/// Emit one frame from an in-memory plaintext slice, accounting it through
/// `manager` and updating `stats`.
fn emit_frame(
    codec: &dyn Codec,
    plain: &[u8],
    level: CompressionLevel,
    writer: &mut ChunkedFileWriter,
    manager: &mut MemoryManager,
    stats: &mut ChunkedFileStats,
) -> Result<(), ChunkedFileError> {
    let plain_len = plain.len();
    let reserved = match manager.allocate(frame_resident(plain_len))? {
        Allocation::Memory { size } => size,
        Allocation::Disk { path } => {
            let _ = manager.release_file(&path);
            return Err(MemoryError {
                reason: format!(
                    "frame of {plain_len} bytes does not fit the {} byte memory budget",
                    manager.budget()
                ),
            }
            .into());
        }
    };
    let compressed = codec.compress(plain, level)?;
    write_frame(writer, &compressed, plain_len)?;
    stats.chunks += 1;
    stats.plaintext_bytes = stats.plaintext_bytes.saturating_add(plain_len as u64);
    stats.compressed_payload_bytes = stats
        .compressed_payload_bytes
        .saturating_add(compressed.len() as u64);
    stats.input_bytes = stats.input_bytes.saturating_add(plain_len as u64);
    stats.output_bytes = stats
        .output_bytes
        .saturating_add((CHUNKED_FILE_FRAME_HEADER_LEN + compressed.len()) as u64);
    manager.release(reserved);
    Ok(())
}

/// Compress `input` to `output` with an explicit memory budget.
///
/// The output is a deterministic `OZCK` v1 stream: a 16-byte header
/// (magic, version, codec wire-format id, level, logical chunk size,
/// reserved) followed by frames of `[compressed_len u32][plain_len u32]`
/// and the codec-compressed payload of each chunk. Each chunk is encoded
/// as an independent codec stream (like [`ChunkedStreamEncoder`] for
/// codecs that concatenate, but explicitly framed so any codec's output
/// can be decoded chunk by chunk).
///
/// Memory for frame buffers is reserved through [`MemoryManager`]; when a
/// logical chunk exceeds the budget and `options.strategy` is
/// [`SpillStrategy::Disk`], the chunk is spilled to a tracked temp file
/// and encoded in smaller frames sized to fit the budget. With
/// [`SpillStrategy::Error`] the call fails with
/// [`ChunkedFileError::Memory`] before creating `output`.
///
/// On an error raised after the header is written, a partially written
/// `output` file may remain; callers should discard it.
///
/// # Errors
///
/// I/O errors, codec errors, memory-budget violations, and invalid options.
pub fn compress_file(
    codec: &dyn Codec,
    input: &Path,
    output: &Path,
    options: &ChunkedFileOptions,
) -> Result<ChunkedFileStats, ChunkedFileError> {
    let (chunk_size, budget) = options.normalized()?;
    let frame_max = max_frame_plain(budget);
    if frame_max == 0 {
        return Err(MemoryError {
            reason: format!("memory budget {budget} is too small to hold a single frame buffer"),
        }
        .into());
    }
    let spill_mode = chunk_size > frame_max;
    if spill_mode && options.strategy == SpillStrategy::Error {
        return Err(MemoryError {
            reason: format!(
                "chunk size {chunk_size} needs about {} resident bytes, exceeding memory budget {budget}",
                frame_resident(chunk_size)
            ),
        }
        .into());
    }

    let mut manager = MemoryManager::new(budget).strategy(options.strategy);
    if let Some(dir) = &options.temp_dir {
        manager = manager.temp_dir(dir);
    }
    let mut writer = ChunkedFileWriter::new(output, chunk_size);
    let header = encode_file_header(codec, options.level.as_u8(), chunk_size)?;
    writer.write_chunk(&header)?;
    let mut stats = ChunkedFileStats {
        input_bytes: 0,
        output_bytes: CHUNKED_FILE_HEADER_LEN as u64,
        ..ChunkedFileStats::default()
    };

    let outcome: Result<(), ChunkedFileError> = (|| {
        if !spill_mode {
            let mut reader = ChunkedReader::from_path(input, chunk_size)?;
            while let Some(chunk) = reader.next_chunk()? {
                emit_frame(
                    codec,
                    &chunk,
                    options.level,
                    &mut writer,
                    &mut manager,
                    &mut stats,
                )?;
            }
        } else {
            // Disk-spill path: read the input in `copy_window` pieces, stage
            // each logical `chunk_size` chunk in a tracked temp file, then
            // encode it in `frame_max` frames that fit the budget.
            let window = copy_window(budget);
            let copy_reserve = match manager.allocate(window)? {
                Allocation::Memory { size } => size,
                Allocation::Disk { .. } => {
                    return Err(MemoryError {
                        reason: format!("copy window {window} does not fit memory budget {budget}"),
                    }
                    .into());
                }
            };
            let mut reader = ChunkedReader::from_path(input, window)?;
            let mut pending: Vec<u8> = Vec::new();
            let mut at_eof = false;
            loop {
                if pending.is_empty() && at_eof {
                    break;
                }
                let spill_path = manager.spill_to_disk(&[])?;
                let mut spill = fs::File::create(&spill_path)?;
                let mut written = 0usize;
                while written < chunk_size {
                    if pending.is_empty() {
                        match reader.next_chunk()? {
                            Some(chunk) => pending = chunk,
                            None => {
                                at_eof = true;
                                break;
                            }
                        }
                    }
                    let take = (chunk_size - written).min(pending.len());
                    spill.write_all(&pending[..take])?;
                    written += take;
                    pending.drain(..take);
                }
                spill.flush()?;
                drop(spill);
                if written == 0 {
                    let _ = manager.release_file(&spill_path)?;
                    break;
                }
                stats.spilled_chunks += 1;
                let mut spill_file = fs::File::open(&spill_path)?;
                loop {
                    let mut buf = Vec::with_capacity(frame_max);
                    let filled = (&mut spill_file)
                        .take(frame_max as u64)
                        .read_to_end(&mut buf)?;
                    if filled == 0 {
                        break;
                    }
                    emit_frame(
                        codec,
                        &buf,
                        options.level,
                        &mut writer,
                        &mut manager,
                        &mut stats,
                    )?;
                    if filled < frame_max {
                        break;
                    }
                }
                let _ = manager.release_file(&spill_path)?;
            }
            manager.release(copy_reserve);
        }
        Ok(())
    })();

    match outcome {
        Ok(()) => {
            writer.close()?;
            stats.peak_memory_bytes = manager.peak();
            manager.cleanup();
            Ok(stats)
        }
        Err(error) => {
            manager.cleanup();
            Err(error)
        }
    }
}

/// Buffered exact reader over a [`ChunkedReader`] (keeps the read window
/// bounded while parsing header/frame fields).
struct ChunkedInput {
    reader: ChunkedReader,
    buf: Vec<u8>,
    pos: usize,
}

impl ChunkedInput {
    fn new(path: &Path, window: usize) -> io::Result<Self> {
        Ok(Self {
            reader: ChunkedReader::from_path(path, window)?,
            buf: Vec::new(),
            pos: 0,
        })
    }

    /// Unread bytes left in the file (buffered + not yet read).
    fn available(&self) -> u64 {
        let buffered = self.buf.len().saturating_sub(self.pos) as u64;
        buffered.saturating_add(self.reader.remaining())
    }

    /// Fill `out`; returns `Ok(false)` only on a clean EOF with zero bytes
    /// read, and a format error on a partial read.
    fn read_exact_or_eof(&mut self, out: &mut [u8]) -> Result<bool, ChunkedFileError> {
        let mut filled = 0usize;
        while filled < out.len() {
            if self.pos >= self.buf.len() {
                match self.reader.next_chunk()? {
                    Some(chunk) => {
                        self.buf = chunk;
                        self.pos = 0;
                    }
                    None => {
                        if filled == 0 {
                            return Ok(false);
                        }
                        return Err(ChunkedFileError::Format(format!(
                            "truncated chunked file: expected {} more bytes",
                            out.len() - filled
                        )));
                    }
                }
            }
            let n = (self.buf.len() - self.pos).min(out.len() - filled);
            out[filled..filled + n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
            self.pos += n;
            filled += n;
        }
        Ok(true)
    }
}

/// Decompress an `OZCK` stream produced by [`compress_file`] back to
/// `output`, reading one frame at a time under the same memory-budget
/// model.
///
/// The codec must produce the same wire format recorded in the header
/// (`codec.wire_format()`); alternative implementations of the same
/// format (for example `LibdeflateCodec` and `DeflateCodec`) interoperate.
/// `codec.decompress` is always driven with the exact frame plaintext
/// length as `expected_len`.
///
/// On an error raised after the first frame is written, a partially
/// written `output` file may remain; callers should discard it.
///
/// # Errors
///
/// I/O errors, codec errors, malformed/truncated streams, a codec wire
/// format mismatch, and frames that do not fit `options.memory_budget`.
pub fn decompress_file(
    codec: &dyn Codec,
    input: &Path,
    output: &Path,
    options: &ChunkedFileOptions,
) -> Result<ChunkedFileStats, ChunkedFileError> {
    let (chunk_size, budget) = options.normalized()?;
    let window = copy_window(budget);
    if max_frame_plain(budget) == 0 {
        return Err(MemoryError {
            reason: format!("memory budget {budget} is too small to hold a single frame buffer"),
        }
        .into());
    }
    let mut manager = MemoryManager::new(budget).strategy(options.strategy);
    if let Some(dir) = &options.temp_dir {
        manager = manager.temp_dir(dir);
    }
    let mut input_reader = ChunkedInput::new(input, window)?;
    let mut header = [0u8; CHUNKED_FILE_HEADER_LEN];
    if !input_reader.read_exact_or_eof(&mut header)? {
        return Err(ChunkedFileError::Format(
            "missing OZCK chunked file header".into(),
        ));
    }
    if header[0..4] != CHUNKED_FILE_MAGIC {
        return Err(ChunkedFileError::Format("bad magic (expected OZCK)".into()));
    }
    if header[4] != CHUNKED_FILE_VERSION {
        return Err(ChunkedFileError::Format(format!(
            "unsupported version {} (expected {CHUNKED_FILE_VERSION})",
            header[4]
        )));
    }
    let file_codec = CodecId::new(u16::from_le_bytes([header[5], header[6]]));
    if codec.wire_format() != file_codec {
        return Err(ChunkedFileError::CodecMismatch {
            expected: codec.wire_format(),
            found: file_codec,
        });
    }
    let file_chunk_size =
        u32::from_le_bytes([header[8], header[9], header[10], header[11]]) as usize;
    if file_chunk_size == 0 {
        return Err(ChunkedFileError::Format(
            "header chunk size must be non-zero".into(),
        ));
    }
    if header[12..16] != [0u8; 4][..] {
        return Err(ChunkedFileError::Format(
            "reserved header bytes must be zero".into(),
        ));
    }
    let mut stats = ChunkedFileStats {
        input_bytes: CHUNKED_FILE_HEADER_LEN as u64,
        ..ChunkedFileStats::default()
    };
    let mut writer = ChunkedFileWriter::new(output, chunk_size);

    let outcome: Result<(), ChunkedFileError> = (|| {
        loop {
            let mut frame_header = [0u8; CHUNKED_FILE_FRAME_HEADER_LEN];
            if !input_reader.read_exact_or_eof(&mut frame_header)? {
                break;
            }
            let compressed_len = u32::from_le_bytes([
                frame_header[0],
                frame_header[1],
                frame_header[2],
                frame_header[3],
            ]) as usize;
            let plain_len = u32::from_le_bytes([
                frame_header[4],
                frame_header[5],
                frame_header[6],
                frame_header[7],
            ]) as usize;
            if compressed_len == 0 || plain_len == 0 {
                return Err(ChunkedFileError::Format(
                    "frame lengths must be non-zero".into(),
                ));
            }
            if plain_len > file_chunk_size {
                return Err(ChunkedFileError::Format(format!(
                    "frame plain length {plain_len} exceeds header chunk size {file_chunk_size}"
                )));
            }
            if compressed_len as u64 > input_reader.available() {
                return Err(ChunkedFileError::Format(format!(
                    "truncated frame: declared {compressed_len} compressed bytes exceed the remaining input"
                )));
            }
            let resident = plain_len
                .saturating_add(compressed_len)
                .saturating_add(FRAME_OVERHEAD);
            if resident > budget {
                return Err(MemoryError {
                    reason: format!(
                        "frame needs {resident} resident bytes, exceeding memory budget {budget}; decode with a larger budget"
                    ),
                }
                .into());
            }
            let reserved = match manager.allocate(resident)? {
                Allocation::Memory { size } => size,
                Allocation::Disk { .. } => {
                    return Err(MemoryError {
                        reason: format!(
                            "frame of {plain_len} plaintext bytes does not fit memory budget {budget}"
                        ),
                    }
                    .into());
                }
            };
            let mut compressed = vec![0u8; compressed_len];
            if !input_reader.read_exact_or_eof(&mut compressed)? {
                return Err(ChunkedFileError::Format("truncated frame payload".into()));
            }
            let plain_u32 = u32::try_from(plain_len).map_err(|_| {
                ChunkedFileError::Format(format!(
                    "plaintext frame length {plain_len} exceeds u32::MAX"
                ))
            })?;
            let plain = codec.decompress(&compressed, plain_u32)?;
            if plain.len() != plain_len {
                return Err(ChunkedFileError::Format(format!(
                    "codec returned {} plaintext bytes for a frame declaring {plain_len}",
                    plain.len()
                )));
            }
            writer.write_chunk(&plain)?;
            stats.chunks += 1;
            stats.input_bytes = stats
                .input_bytes
                .saturating_add((CHUNKED_FILE_FRAME_HEADER_LEN + compressed_len) as u64);
            stats.output_bytes = stats.output_bytes.saturating_add(plain_len as u64);
            stats.plaintext_bytes = stats.plaintext_bytes.saturating_add(plain_len as u64);
            stats.compressed_payload_bytes = stats
                .compressed_payload_bytes
                .saturating_add(compressed_len as u64);
            manager.release(reserved);
        }
        Ok(())
    })();

    match outcome {
        Ok(()) => {
            if stats.output_bytes == 0 {
                // Ensure an empty output file exists for a header-only stream.
                writer.write_chunk(&[])?;
            }
            writer.close()?;
            stats.peak_memory_bytes = manager.peak();
            manager.cleanup();
            Ok(stats)
        }
        Err(error) => {
            manager.cleanup();
            Err(error)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct VecSink(Vec<Vec<u8>>);
    impl ChunkSink for VecSink {
        fn write_chunk(&mut self, _index: usize, data: &[u8]) -> io::Result<()> {
            self.0.push(data.to_vec());
            Ok(())
        }
    }

    #[test]
    fn chunk_boundaries_are_partition_independent() {
        let input: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        let baseline = {
            let mut w = ChunkedWriter::new(VecSink(Vec::new()), 1024);
            w.write(&input).unwrap();
            w.finish().unwrap()
        };
        // Random-ish partitioning, same output chunking.
        let mut w = ChunkedWriter::new(VecSink(Vec::new()), 1024);
        let mut i = 0;
        while i < input.len() {
            let n = (37 + i % 291).min(input.len() - i);
            w.write(&input[i..i + n]).unwrap();
            i += n;
        }
        assert_eq!(w.finish().unwrap(), baseline);
        assert_eq!(baseline.0, 10); // ceil(10000/1024)
        assert_eq!(baseline.1, 10_000);
    }

    #[test]
    fn memory_manager_accounts() {
        let dir = std::env::temp_dir().join(format!("ozip-mm2-{}", std::process::id()));
        // Default strategy is Disk: over-budget allocations spill.
        let mut m = MemoryManager::new(100).temp_dir(&dir);
        assert!(matches!(
            m.allocate(60).unwrap(),
            Allocation::Memory { size: 60 }
        ));
        m.allocate(40).unwrap();
        let spill = match m.allocate(1).unwrap() {
            Allocation::Disk { path } => path,
            Allocation::Memory { .. } => panic!("over budget must spill"),
        };
        assert_eq!(m.live(), 100); // the spill is not in-memory accounting
        m.release(40);
        m.allocate(1).unwrap();
        assert_eq!(m.live(), 61);
        assert!(!m.over_limit());
        m.cleanup();
        assert!(!spill.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn memory_error_strategy_reports() {
        let mut m = MemoryManager::new(100).strategy(SpillStrategy::Error);
        m.allocate(100).unwrap();
        let err = m.allocate(1).unwrap_err();
        assert!(err.reason.contains("Memory limit exceeded"));
        assert_eq!(m.live(), 100); // nothing reserved on error
    }

    #[test]
    fn memory_manager_tracks_peak_and_budget() {
        let mut m = MemoryManager::new(100);
        assert_eq!(m.budget(), 100);
        assert_eq!(m.peak(), 0);
        m.allocate(40).unwrap();
        m.allocate(50).unwrap();
        m.release(30);
        m.allocate(20).unwrap();
        assert_eq!(m.live(), 80);
        assert_eq!(m.peak(), 90);
        m.cleanup();
        assert_eq!(m.live(), 0);
        assert_eq!(m.peak(), 90); // high-water mark survives cleanup
    }

    #[test]
    fn disk_spill_tracks_and_cleans_up() {
        let dir = std::env::temp_dir().join(format!("ozip-mm-{}", std::process::id()));
        let mut m = MemoryManager::new(16)
            .temp_dir(&dir)
            .strategy(SpillStrategy::Disk);
        let spill = match m.allocate(64).unwrap() {
            Allocation::Disk { path } => path,
            Allocation::Memory { .. } => panic!("over-budget allocation must spill"),
        };
        std::fs::write(&spill, b"spilled payload").unwrap();
        assert_eq!(m.spill_to_disk(b"second").unwrap().exists(), true);
        assert_eq!(m.release_file(&spill).unwrap(), 15);
        assert!(!spill.exists());
        m.cleanup(); // removes the remaining tracked file
        assert!(m.available() == 16 && m.live() == 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn chunked_reader_bounded_and_accurate() {
        let dir = std::env::temp_dir().join(format!("ozip-cr-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("blob.bin");
        let input: Vec<u8> = (0..5000u32).map(|i| (i % 13) as u8).collect();
        std::fs::write(&path, &input).unwrap();

        let mut r = ChunkedReader::from_path(&path, 1024).unwrap();
        assert_eq!(r.chunk_count(), 5);
        let mut got = Vec::new();
        let mut chunks = 0;
        while let Some(chunk) = r.next_chunk().unwrap() {
            got.extend_from_slice(&chunk);
            chunks += 1;
            assert!(r.progress() > 0.0);
        }
        assert_eq!(chunks, 5);
        assert!(r.eof());
        assert_eq!(r.remaining(), 0);
        assert_eq!(got, input);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn chunked_file_writer_appends_and_flushes() {
        let dir = std::env::temp_dir().join(format!("ozip-cw-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("out.bin");
        let mut w = ChunkedFileWriter::new(&path, 0);
        let mut total = 0u64;
        for i in 0..25u32 {
            let chunk = vec![i as u8; 100];
            total += w.write_chunk(&chunk).unwrap();
        }
        w.close().unwrap();
        assert_eq!((w.chunks_written(), w.written()), (25, total));
        assert_eq!(std::fs::read(&path).unwrap().len() as u64, total);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn chunk_files_round_trip() {
        let dir = std::env::temp_dir().join(format!("ozip-chunked-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let input: Vec<u8> = (0..5000u32).map(|i| (i % 7) as u8).collect();
        let files = ChunkFiles::new(&dir, "blob");
        let mut w = ChunkedWriter::new(files, 1024);
        w.write(&input).unwrap();
        let (chunks, bytes) = w.finish().unwrap();
        assert_eq!((chunks, bytes), (5, 5000));
        let restored = read_chunks(&dir, "blob").unwrap();
        assert_eq!(restored, input);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
