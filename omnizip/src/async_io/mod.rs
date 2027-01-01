//! Tokio async I/O adapters for omnizip's streaming paths.
//!
//! This module is compiled only with the opt-in `tokio` Cargo feature
//! (which is deliberately **not** part of the default feature set). It
//! wraps the crate's synchronous streaming APIs — the ones that already
//! exist in `std::io` — so they can be driven from a Tokio runtime. The
//! core crate stays runtime-agnostic; nothing outside this module knows
//! about Tokio.
//!
//! # What is provided
//!
//! | Path | Read (async) | Write (async) |
//! |---|---|---|
//! | generic sync stream | [`AsyncReadAdapter`] (inline), [`BlockingReader`] (blocking pool) | [`AsyncWriteAdapter`] (inline), [`BlockingWriter`] (blocking pool) |
//! | gzip | [`gzip_async_reader`] over any [`tokio::io::AsyncRead`], or [`AsyncReadAdapter`] over [`crate::archive_core::formats::gzip::GzipReader`] | [`GzipAsyncWriter`] over any [`tokio::io::AsyncWrite`] |
//! | raw DEFLATE (RFC 1951) | [`raw_deflate_async_reader`] over any [`tokio::io::AsyncRead`], or [`AsyncReadAdapter`] over [`crate::libdeflate::streaming::RawDeflateReader`] | [`RawDeflateAsyncWriter`] over any [`tokio::io::AsyncWrite`] |
//! | Zstandard | [`zstd_async_reader`] over any [`tokio::io::AsyncRead`], or [`AsyncReadAdapter`] over [`crate::zstd::streaming::ZstdReader`] | [`ZstdAsyncWriter`] over any [`tokio::io::AsyncWrite`] |
//! | TAR | [`AsyncReadAdapter`] over [`crate::tar::TarStreamReader`] | none (in-memory [`crate::tar::TarWriter`] only; see below) |
//! | ZIP | [`AsyncReadAdapter`] over [`crate::zip::ZipEntryStream`] | none (in-memory [`crate::zip::ZipWriter`] only; see below) |
//!
//! # Execution model and boundaries
//!
//! * **Inline adapters** ([`AsyncReadAdapter`], [`AsyncWriteAdapter`]) and
//!   the streaming decoders/encoders ([`StreamingDecoderReader`],
//!   [`GzipAsyncWriter`], [`RawDeflateAsyncWriter`], [`ZstdAsyncWriter`])
//!   perform the synchronous read/write/encode/decode call *directly on
//!   the polling task*. They never block on a file descriptor or a socket
//!   — the async source/sink passed in is what yields — but compression
//!   and decompression are CPU-bound and run inline. Use them with
//!   in-memory sources (`Cursor`, `Vec`), or with async sources/sinks
//!   such as [`tokio::fs::File`] and [`tokio::net::TcpStream`]. They do
//!   **not** turn `std::fs::File` or other blocking handles into
//!   non-blocking I/O.
//! * **Blocking-pool adapters** ([`BlockingReader`], [`BlockingWriter`])
//!   move ownership of a synchronous [`std::io::Read`] / [`std::io::Write`]
//!   handle (for example a `std::fs::File`) to one
//!   [`tokio::task::spawn_blocking`] worker that performs every blocking
//!   operation off the runtime threads. Use [`spawn_blocking_io`] to drive
//!   synchronous streaming APIs whose state machine must run on the
//!   blocking pool as a whole (for example `TarStreamReader<std::fs::File>`).
//! * **TAR and ZIP readers** are incremental only over a synchronous
//!   source ([`crate::tar::TarStreamReader`] takes `Read`,
//!   [`crate::zip::ZipStreamReader`] takes `Read + Seek`). The adapters
//!   here wrap those synchronous readers with [`AsyncReadAdapter`], so
//!   they are in-memory/CPU-bound adapters: for a file on disk read it
//!   into memory, or drive the synchronous reader on the blocking pool.
//!   There is no async-native TAR/ZIP parser and no `AsyncSeek`.
//! * **TAR and ZIP writers** are in-memory builders
//!   ([`crate::tar::TarWriter`], [`crate::zip::ZipWriter`]) with no
//!   synchronous streaming `Write` API; there is consequently no async
//!   writer adapter for them. Build the archive and write the resulting
//!   bytes to an async sink with `write_all`, or offload the build to
//!   [`spawn_blocking_io`] for large archives.
//! * **Cross-runtime parity**: the Python and Ruby bindings remain
//!   synchronous (callers offload with `asyncio.to_thread` /
//!   `run_in_executor` or Ruby threads), and the TypeScript package
//!   provides buffering Web Streams wrappers. See the "Streaming
//!   boundary across language bindings" section of
//!   `docs/ARCHITECTURE.md` for the exact boundary. No async runtime
//!   dependency is added to those bindings.
//!
//! # Example
//!
//! ```
//! use omnizip::async_io::{gzip_async_reader, AsyncReadAdapter, AsyncWriteAdapter, GzipAsyncWriter};
//! use omnizip::archive_core::formats::gzip::GzipOptions;
//! use std::io::Cursor;
//! use tokio::io::{AsyncReadExt, AsyncWriteExt};
//!
//! # #[tokio::main(flavor = "current_thread")]
//! # async fn main() -> std::io::Result<()> {
//! let data = b"hello async omnizip".repeat(100);
//!
//! // Compress into an in-memory async sink. `Vec<u8>` is a synchronous
//! // std::io::Write, so AsyncWriteAdapter bridges it to AsyncWrite.
//! let mut writer = GzipAsyncWriter::new(
//!     AsyncWriteAdapter::new(Vec::<u8>::new()),
//!     &GzipOptions::default(),
//! );
//! writer.write_all(&data).await?;
//! let gz = writer.finish().await?.into_inner();
//!
//! // Decompress from an async source: the decoded stream is an AsyncRead.
//! let mut reader = gzip_async_reader(AsyncReadAdapter::new(Cursor::new(gz)));
//! let mut out = Vec::new();
//! reader.read_to_end(&mut out).await?;
//! assert_eq!(out, data);
//! # Ok(())
//! # }
//! ```

#![forbid(unsafe_code)]

mod formats;

pub use formats::{
    gzip_async_reader, raw_deflate_async_reader, zstd_async_reader,
    zstd_async_reader_with_max_window, GzipAsyncReader, GzipAsyncWriter, RawDeflateAsyncReader,
    RawDeflateAsyncWriter, ZstdAsyncReader, ZstdAsyncWriter,
};

use std::future::Future;
use std::io::{self, Read, Write};
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::codecs::streaming::StreamingDecoder;

/// Default chunk size used by [`StreamingDecoderReader`] when pulling
/// compressed input from the async source.
pub const READ_CHUNK_SIZE: usize = 32 * 1024;

/// Default chunk size used by [`BlockingReader`].
pub const BLOCKING_CHUNK_SIZE: usize = 32 * 1024;

/// Map an omnizip error to an [`io::Error`] of kind
/// [`io::ErrorKind::InvalidData`].
pub(crate) fn invalid_data(err: impl std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, err.to_string())
}

/// Expose a synchronous [`Read`] as a Tokio [`AsyncRead`].
///
/// Every [`poll_read`](AsyncRead::poll_read) calls the inner synchronous
/// `read` **directly on the calling task**. This is an in-memory /
/// CPU-bound adapter: it is appropriate for sources that never block
/// (`std::io::Cursor`, decoded buffers, [`crate::tar::TarStreamReader`]
/// over in-memory bytes, [`crate::zip::ZipEntryStream`] over an in-memory
/// archive) and *not* for files or sockets. For a blocking source use
/// [`BlockingReader`], or pass an async source to
/// [`gzip_async_reader`] / [`raw_deflate_async_reader`] /
/// [`zstd_async_reader`].
///
/// The adapter also accepts `&mut R` because `&mut R: Read` whenever
/// `R: Read`; this lets a caller keep driving a synchronous streaming
/// reader's metadata methods (for example
/// [`crate::tar::TarStreamReader::next_entry`]) between async reads:
///
/// ```
/// use omnizip::async_io::AsyncReadAdapter;
/// use omnizip::archive_core::ArchiveWriter;
/// use omnizip::archive_core::{NewEntry, WriteOptions};
/// use omnizip::tar::{TarStreamReader, TarWriter};
/// use std::io::Cursor;
/// use tokio::io::AsyncReadExt;
///
/// # #[tokio::main(flavor = "current_thread")]
/// # async fn main() -> std::io::Result<()> {
/// let opts = WriteOptions::deterministic();
/// let mut writer = TarWriter::new();
/// writer
///     .add_file(&NewEntry::file("a.txt", &opts), b"payload", &opts)
///     .unwrap();
/// let bytes = writer.finish_bytes().unwrap();
///
/// let mut tar = TarStreamReader::new(Cursor::new(bytes));
/// while let Some(entry) = tar.next_entry().unwrap() {
///     let mut body = Vec::new();
///     AsyncReadAdapter::new(&mut tar)
///         .read_to_end(&mut body)
///         .await?;
///     assert_eq!(entry.name, "a.txt");
///     assert_eq!(body, b"payload");
/// }
/// # Ok(())
/// # }
/// ```
pub struct AsyncReadAdapter<R> {
    inner: R,
}

impl<R> AsyncReadAdapter<R> {
    /// Wrap `inner` as a Tokio [`AsyncRead`].
    #[must_use]
    pub const fn new(inner: R) -> Self {
        Self { inner }
    }

    /// Borrow the wrapped synchronous reader.
    #[must_use]
    pub const fn get_ref(&self) -> &R {
        &self.inner
    }

    /// Mutably borrow the wrapped synchronous reader.
    #[must_use]
    pub const fn get_mut(&mut self) -> &mut R {
        &mut self.inner
    }

    /// Recover the wrapped synchronous reader.
    #[must_use]
    pub fn into_inner(self) -> R {
        self.inner
    }
}

impl<R: Read + Unpin> AsyncRead for AsyncReadAdapter<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.as_mut().get_mut();
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        loop {
            match this.inner.read(buf.initialize_unfilled()) {
                Ok(n) => {
                    buf.advance(n);
                    return Poll::Ready(Ok(()));
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Poll::Ready(Err(e)),
            }
        }
    }
}

/// Expose a synchronous [`Write`] as a Tokio [`AsyncWrite`].
///
/// Every [`poll_write`](AsyncWrite::poll_write) and
/// [`poll_flush`](AsyncWrite::poll_flush) calls the inner synchronous
/// method **directly on the calling task** — an in-memory / CPU-bound
/// adapter for sinks that never block (for example `Vec<u8>`). For a
/// blocking sink use [`BlockingWriter`].
///
/// [`poll_shutdown`](AsyncWrite::poll_shutdown) maps to a flush because
/// `std::io::Write` has no shutdown operation. This means wrapping a
/// finalizing encoder such as
/// [`crate::archive_core::formats::gzip::GzipWriter`] does **not** finish
/// the stream on shutdown: either recover it with
/// [`into_inner`](Self::into_inner) and call its `finish`, or use the
/// dedicated [`GzipAsyncWriter`], [`RawDeflateAsyncWriter`] or
/// [`ZstdAsyncWriter`], which finalize on shutdown.
pub struct AsyncWriteAdapter<W> {
    inner: W,
}

impl<W> AsyncWriteAdapter<W> {
    /// Wrap `inner` as a Tokio [`AsyncWrite`].
    #[must_use]
    pub const fn new(inner: W) -> Self {
        Self { inner }
    }

    /// Borrow the wrapped synchronous writer.
    #[must_use]
    pub const fn get_ref(&self) -> &W {
        &self.inner
    }

    /// Mutably borrow the wrapped synchronous writer.
    #[must_use]
    pub const fn get_mut(&mut self) -> &mut W {
        &mut self.inner
    }

    /// Recover the wrapped synchronous writer.
    #[must_use]
    pub fn into_inner(self) -> W {
        self.inner
    }
}

impl<W: Write + Unpin> AsyncWrite for AsyncWriteAdapter<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.as_mut().get_mut();
        loop {
            match this.inner.write(buf) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                other => return Poll::Ready(other),
            }
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.as_mut().get_mut();
        loop {
            match this.inner.flush() {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                other => return Poll::Ready(other),
            }
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.as_mut().poll_flush(cx)
    }
}

/// Incremental decoder driven by a Tokio [`AsyncRead`] source.
///
/// Pulls compressed input from `source` in [`READ_CHUNK_SIZE`] chunks and
/// feeds an omnizip [`StreamingDecoder`] (the same decoders behind the
/// synchronous `DecoderReader` types). Decoding is CPU-bound and runs
/// inline on the polling task; the async source provides the
/// non-blocking I/O. Output is produced incrementally with bounded
/// memory, matching the synchronous readers byte for byte.
///
/// Construct one with [`new`](Self::new) or the format helpers
/// [`gzip_async_reader`], [`raw_deflate_async_reader`] and
/// [`zstd_async_reader`].
pub struct StreamingDecoderReader<S, D> {
    source: S,
    decoder: Option<D>,
    pending: Vec<u8>,
    pos: usize,
    eof: bool,
    in_buf: Vec<u8>,
}

impl<S, D> StreamingDecoderReader<S, D> {
    /// Wrap `source` with the incremental `decoder`.
    #[must_use]
    pub fn new(source: S, decoder: D) -> Self {
        Self {
            source,
            decoder: Some(decoder),
            pending: Vec::new(),
            pos: 0,
            eof: false,
            in_buf: vec![0u8; READ_CHUNK_SIZE],
        }
    }

    /// Borrow the compressed async source.
    #[must_use]
    pub const fn get_ref(&self) -> &S {
        &self.source
    }

    /// Mutably borrow the compressed async source.
    #[must_use]
    pub const fn get_mut(&mut self) -> &mut S {
        &mut self.source
    }

    /// Recover the compressed async source, discarding any decoder state
    /// and buffered plaintext.
    #[must_use]
    pub fn into_inner(self) -> S {
        self.source
    }
}

impl<S: AsyncRead + Unpin, D: StreamingDecoder + Unpin> AsyncRead for StreamingDecoderReader<S, D> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.as_mut().get_mut();
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        loop {
            if this.pos < this.pending.len() {
                let n = (this.pending.len() - this.pos).min(buf.remaining());
                buf.put_slice(&this.pending[this.pos..this.pos + n]);
                this.pos += n;
                if this.pos == this.pending.len() {
                    this.pending.clear();
                    this.pos = 0;
                }
                return Poll::Ready(Ok(()));
            }
            if this.eof {
                return Poll::Ready(Ok(()));
            }

            // Move the scratch buffer out so the source and the buffer can
            // be borrowed independently during `poll_read`.
            let mut in_buf = std::mem::take(&mut this.in_buf);
            let (poll, filled) = {
                let mut rb = ReadBuf::new(&mut in_buf);
                let poll = Pin::new(&mut this.source).poll_read(cx, &mut rb);
                (poll, rb.filled().len())
            };
            this.in_buf = in_buf;

            match poll {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(e)) => {
                    this.eof = true;
                    this.decoder = None;
                    return Poll::Ready(Err(e));
                }
                Poll::Ready(Ok(())) if filled == 0 => {
                    // Source EOF: finish the decoder, which validates
                    // truncation and flushes any remaining plaintext.
                    this.eof = true;
                    if let Some(decoder) = this.decoder.take() {
                        match decoder.finish() {
                            Ok(tail) => {
                                this.pending = tail;
                                this.pos = 0;
                            }
                            Err(e) => return Poll::Ready(Err(invalid_data(e))),
                        }
                    }
                }
                Poll::Ready(Ok(())) => {
                    let Some(decoder) = this.decoder.as_mut() else {
                        this.eof = true;
                        return Poll::Ready(Err(io::Error::other("decoder already finished")));
                    };
                    match decoder.write(&this.in_buf[..filled]) {
                        Ok(out) => {
                            this.pending = out;
                            this.pos = 0;
                        }
                        Err(e) => {
                            this.eof = true;
                            this.decoder = None;
                            return Poll::Ready(Err(invalid_data(e)));
                        }
                    }
                }
            }
        }
    }
}

/// Tokio [`AsyncRead`] over a synchronous [`Read`] driven on Tokio's
/// blocking pool.
///
/// Constructing a `BlockingReader` spawns one
/// [`tokio::task::spawn_blocking`] worker that owns `reader` and reads
/// [`BLOCKING_CHUNK_SIZE`] bytes at a time into a bounded channel
/// (capacity 2), so the calling runtime thread never performs a blocking
/// read. Use this for `std::fs::File`, pipes and other blocking handles.
///
/// Dropping the handle closes the channel; the worker exits after its
/// in-flight `read` returns and the next send fails. A blocking `read`
/// itself cannot be cancelled, and while the worker is blocked inside
/// `read` its blocking-pool thread stays occupied. Ordering of bytes is
/// preserved.
///
/// Construct this from within a Tokio runtime context (it uses
/// `spawn_blocking`).
pub struct BlockingReader {
    rx: Option<tokio::sync::mpsc::Receiver<io::Result<Vec<u8>>>>,
    pending: Vec<u8>,
    pos: usize,
    eof: bool,
}

impl BlockingReader {
    /// Wrap `reader`, reading in [`BLOCKING_CHUNK_SIZE`] chunks.
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime context (the
    /// `spawn_blocking` worker requires one).
    #[must_use]
    pub fn new<R: Read + Send + 'static>(reader: R) -> Self {
        Self::with_chunk_size(reader, BLOCKING_CHUNK_SIZE)
    }

    /// Wrap `reader` with an explicit read-chunk size (clamped to at
    /// least 1 byte).
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime context.
    #[must_use]
    pub fn with_chunk_size<R: Read + Send + 'static>(mut reader: R, chunk_size: usize) -> Self {
        let chunk_size = chunk_size.max(1);
        let (tx, rx) = tokio::sync::mpsc::channel(2);
        drop(tokio::task::spawn_blocking(move || {
            loop {
                let mut buf = vec![0u8; chunk_size];
                match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.truncate(n);
                        if tx.blocking_send(Ok(buf)).is_err() {
                            break; // receiver dropped: stop reading
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => {
                        let _ = tx.blocking_send(Err(e));
                        break;
                    }
                }
            }
        }));
        Self {
            rx: Some(rx),
            pending: Vec::new(),
            pos: 0,
            eof: false,
        }
    }
}

/// Wrap a synchronous [`Read`] in a Tokio [`AsyncRead`] driven on the
/// blocking pool. Shorthand for [`BlockingReader::new`].
///
/// # Panics
///
/// Panics when called outside a Tokio runtime context.
#[must_use]
pub fn blocking_reader<R: Read + Send + 'static>(reader: R) -> BlockingReader {
    BlockingReader::new(reader)
}

impl AsyncRead for BlockingReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.as_mut().get_mut();
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        loop {
            if this.pos < this.pending.len() {
                let n = (this.pending.len() - this.pos).min(buf.remaining());
                buf.put_slice(&this.pending[this.pos..this.pos + n]);
                this.pos += n;
                if this.pos == this.pending.len() {
                    this.pending.clear();
                    this.pos = 0;
                }
                return Poll::Ready(Ok(()));
            }
            if this.eof {
                return Poll::Ready(Ok(()));
            }
            let Some(rx) = this.rx.as_mut() else {
                this.eof = true;
                return Poll::Ready(Ok(()));
            };
            match rx.poll_recv(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(None) => {
                    this.eof = true;
                    this.rx = None;
                    return Poll::Ready(Ok(()));
                }
                Poll::Ready(Some(Ok(chunk))) => {
                    this.pending = chunk;
                    this.pos = 0;
                }
                Poll::Ready(Some(Err(e))) => {
                    this.eof = true;
                    this.rx = None;
                    return Poll::Ready(Err(e));
                }
            }
        }
    }
}

enum WriteCommand {
    Write {
        data: Vec<u8>,
        reply: tokio::sync::oneshot::Sender<io::Result<usize>>,
    },
    Flush {
        reply: tokio::sync::oneshot::Sender<io::Result<usize>>,
    },
    Shutdown {
        reply: tokio::sync::oneshot::Sender<io::Result<usize>>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PendingKind {
    Write,
    Flush,
    Shutdown,
}

struct PendingOp {
    rx: tokio::sync::oneshot::Receiver<io::Result<usize>>,
    kind: PendingKind,
}

/// Tokio [`AsyncWrite`] over a synchronous [`Write`] driven on Tokio's
/// blocking pool.
///
/// Constructing a `BlockingWriter` spawns one
/// [`tokio::task::spawn_blocking`] worker that owns `writer` and executes
/// write / flush / shutdown commands in order. Each `poll_write` copies
/// the caller's buffer and waits for the worker to accept it, so at most
/// one write is in flight and buffering is bounded by the buffer passed to
/// `poll_write`. Blocking operations never run on the runtime threads.
///
/// Dropping the handle closes the command channel; the worker exits after
/// finishing the in-flight command and drops the writer. Dropping does
/// not flush, so call
/// [`AsyncWriteExt::shutdown`](tokio::io::AsyncWriteExt::shutdown) (or
/// `flush`) first when that matters. The writer itself is not recoverable
/// (`BlockingWriter` owns it on the worker thread).
///
/// Construct this from within a Tokio runtime context (it uses
/// `spawn_blocking`).
pub struct BlockingWriter {
    tx: Option<tokio::sync::mpsc::UnboundedSender<WriteCommand>>,
    pending: Option<PendingOp>,
    shutdown: bool,
    broken: bool,
}

impl BlockingWriter {
    /// Wrap `writer` on a blocking-pool worker.
    ///
    /// # Panics
    ///
    /// Panics when called outside a Tokio runtime context (the
    /// `spawn_blocking` worker requires one).
    #[must_use]
    pub fn new<W: Write + Send + 'static>(mut writer: W) -> Self {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<WriteCommand>();
        drop(tokio::task::spawn_blocking(move || {
            while let Some(cmd) = rx.blocking_recv() {
                match cmd {
                    WriteCommand::Write { data, reply } => {
                        let result = loop {
                            match writer.write(&data) {
                                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                                other => break other,
                            }
                        };
                        let _ = reply.send(result);
                    }
                    WriteCommand::Flush { reply } => {
                        let result = loop {
                            match writer.flush() {
                                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                                other => break other,
                            }
                        };
                        let _ = reply.send(result.map(|()| 0));
                    }
                    WriteCommand::Shutdown { reply } => {
                        let result = loop {
                            match writer.flush() {
                                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                                other => break other,
                            }
                        };
                        let _ = reply.send(result.map(|()| 0));
                        break;
                    }
                }
            }
        }));
        Self {
            tx: Some(tx),
            pending: None,
            shutdown: false,
            broken: false,
        }
    }

    /// Poll the in-flight command, clearing it once it completes.
    fn poll_pending(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<(PendingKind, usize)>> {
        let Some(op) = self.pending.as_mut() else {
            return Poll::Ready(Ok((PendingKind::Flush, 0)));
        };
        match Pin::new(&mut op.rx).poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(result) => {
                let op = self.pending.take().expect("pending operation exists");
                match result {
                    Ok(Ok(n)) => Poll::Ready(Ok((op.kind, n))),
                    Ok(Err(e)) => Poll::Ready(Err(e)),
                    Err(_) => {
                        self.broken = true;
                        Poll::Ready(Err(io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            "blocking writer worker ended",
                        )))
                    }
                }
            }
        }
    }

    /// Send `cmd` and record its reply as the in-flight operation.
    fn start(
        &mut self,
        make: impl FnOnce(tokio::sync::oneshot::Sender<io::Result<usize>>) -> WriteCommand,
        kind: PendingKind,
    ) -> io::Result<()> {
        let Some(tx) = self.tx.as_ref() else {
            self.broken = true;
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "blocking writer is shut down",
            ));
        };
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        if tx.send(make(reply_tx)).is_err() {
            self.broken = true;
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "blocking writer worker ended",
            ));
        }
        self.pending = Some(PendingOp { rx: reply_rx, kind });
        Ok(())
    }
}

/// Wrap a synchronous [`Write`] in a Tokio [`AsyncWrite`] driven on the
/// blocking pool. Shorthand for [`BlockingWriter::new`].
///
/// # Panics
///
/// Panics when called outside a Tokio runtime context.
#[must_use]
pub fn blocking_writer<W: Write + Send + 'static>(writer: W) -> BlockingWriter {
    BlockingWriter::new(writer)
}

impl AsyncWrite for BlockingWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.as_mut().get_mut();
        if this.pending.is_some() {
            return match this.poll_pending(cx) {
                Poll::Pending => Poll::Pending,
                Poll::Ready(Ok((PendingKind::Write, n))) => Poll::Ready(Ok(n)),
                Poll::Ready(Ok(_)) => Poll::Ready(Err(io::Error::other(
                    "blocking writer had a non-write operation pending",
                ))),
                Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
            };
        }
        if this.shutdown || this.broken {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "blocking writer is shut down",
            )));
        }
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let data = buf.to_vec();
        if let Err(e) = this.start(
            move |reply| WriteCommand::Write { data, reply },
            PendingKind::Write,
        ) {
            return Poll::Ready(Err(e));
        }
        match this.poll_pending(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok((_, n))) => Poll::Ready(Ok(n)),
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.as_mut().get_mut();
        if this.pending.is_some() {
            match this.poll_pending(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Ready(Ok((PendingKind::Flush | PendingKind::Shutdown, _))) => {
                    return Poll::Ready(Ok(()));
                }
                Poll::Ready(Ok((PendingKind::Write, _))) => {}
            }
        }
        if this.broken {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "blocking writer worker ended",
            )));
        }
        if this.shutdown {
            return Poll::Ready(Ok(()));
        }
        if let Err(e) = this.start(|reply| WriteCommand::Flush { reply }, PendingKind::Flush) {
            return Poll::Ready(Err(e));
        }
        match this.poll_pending(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(_)) => Poll::Ready(Ok(())),
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.as_mut().get_mut();
        if this.pending.is_some() {
            match this.poll_pending(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Ready(Ok((PendingKind::Shutdown, _))) => {
                    this.shutdown = true;
                    this.tx = None;
                    return Poll::Ready(Ok(()));
                }
                Poll::Ready(Ok(_)) => {}
            }
        }
        if this.shutdown {
            return Poll::Ready(Ok(()));
        }
        if this.broken {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "blocking writer worker ended",
            )));
        }
        if let Err(e) = this.start(
            |reply| WriteCommand::Shutdown { reply },
            PendingKind::Shutdown,
        ) {
            return Poll::Ready(Err(e));
        }
        match this.poll_pending(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Ok(_)) => {
                this.shutdown = true;
                this.tx = None;
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
        }
    }
}

/// Run a synchronous closure on Tokio's blocking pool and await its
/// result.
///
/// Use this to drive streaming APIs whose synchronous state machine needs
/// a blocking source or sink as a whole — for example
/// [`crate::tar::TarStreamReader::open`] or
/// [`crate::zip::ZipStreamReader::open`] (which require `Read` /
/// `Read + Seek` and cannot be fed directly by [`BlockingReader`]).
///
/// # Errors
///
/// Returns the closure's panic / cancellation as an [`io::Error`] of kind
/// [`io::ErrorKind::Other`]; errors returned by the closure are carried
/// in `T`.
pub async fn spawn_blocking_io<F, T>(f: F) -> io::Result<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| io::Error::other(format!("blocking task failed: {e}")))
}
