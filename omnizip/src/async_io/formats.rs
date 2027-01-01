//! Format-specific Tokio adapters built on the synchronous streaming
//! codecs (gzip, raw DEFLATE, Zstandard) plus the archive streaming
//! readers' type aliases.
//!
//! See the [module docs](super) for the execution model: decoders and
//! encoders run their CPU-bound work inline on the polling task while the
//! source/sink provides asynchronous I/O.

#![forbid(unsafe_code)]

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::AsyncWrite;

use super::{invalid_data, StreamingDecoderReader};
use crate::archive_core::formats::gzip::{GzipOptions, GzipStreamingDecoder, GzipStreamingEncoder};
use crate::codecs::streaming::{ChunkedStreamEncoder, StreamingEncoder};
use crate::codecs::CompressionLevel;
use crate::libdeflate::deflate_dynamic::DeflateStreamingEncoder;
use crate::libdeflate::streaming::RawDeflateStreamingDecoder;
use crate::zstd::streaming::ZstdBlockStreamingDecoder;

// ============================================================================
// Async streaming decoders
// ============================================================================

/// Async gzip reader: [`StreamingDecoderReader`] over
/// [`GzipStreamingDecoder`].
pub type GzipAsyncReader<S> = StreamingDecoderReader<S, GzipStreamingDecoder>;

/// Async raw-DEFLATE (RFC 1951) reader: [`StreamingDecoderReader`] over
/// [`RawDeflateStreamingDecoder`].
pub type RawDeflateAsyncReader<S> = StreamingDecoderReader<S, RawDeflateStreamingDecoder>;

/// Async Zstandard reader: [`StreamingDecoderReader`] over
/// [`ZstdBlockStreamingDecoder`] (bounded-memory block-level decoding).
pub type ZstdAsyncReader<S> = StreamingDecoderReader<S, ZstdBlockStreamingDecoder>;

/// Decompress a gzip stream arriving from any async source.
///
/// Pulls compressed bytes from `source` with
/// [`AsyncRead`] and feeds the incremental
/// [`GzipStreamingDecoder`] (multi-member, CRC-32/ISIZE verified) inline
/// on the polling task. The returned [`GzipAsyncReader`] is an
/// [`AsyncRead`] of plaintext.
#[must_use]
pub fn gzip_async_reader<S>(source: S) -> GzipAsyncReader<S> {
    StreamingDecoderReader::new(source, GzipStreamingDecoder::new())
}

/// Decompress a raw-DEFLATE (RFC 1951) stream arriving from any async
/// source.
///
/// The returned [`RawDeflateAsyncReader`] is an [`AsyncRead`] of
/// plaintext; truncation is reported as [`io::ErrorKind::InvalidData`].
#[must_use]
pub fn raw_deflate_async_reader<S>(source: S) -> RawDeflateAsyncReader<S> {
    StreamingDecoderReader::new(source, RawDeflateStreamingDecoder::new())
}

/// Decompress a Zstandard stream arriving from any async source with the
/// default 8 MiB back-reference window cap.
///
/// The returned [`ZstdAsyncReader`] is an [`AsyncRead`] of plaintext and
/// decodes block by block with bounded memory; a corrupt frame or
/// checksum mismatch is reported as [`io::ErrorKind::InvalidData`].
#[must_use]
pub fn zstd_async_reader<S>(source: S) -> ZstdAsyncReader<S> {
    StreamingDecoderReader::new(source, ZstdBlockStreamingDecoder::new())
}

/// Like [`zstd_async_reader`] with an explicit back-reference window cap
/// (`max_window` bytes), mirroring
/// [`ZstdBlockStreamingDecoder::with_max_window`].
#[must_use]
pub fn zstd_async_reader_with_max_window<S>(source: S, max_window: usize) -> ZstdAsyncReader<S> {
    StreamingDecoderReader::new(
        source,
        ZstdBlockStreamingDecoder::with_max_window(max_window),
    )
}

// ============================================================================
// Async streaming encoders
// ============================================================================

/// Maximum plaintext accepted by one `poll_write` of the async streaming
/// encoders. Bounding each call bounds the compressed bytes buffered
/// while the inner sink is not ready.
const MAX_INPUT_CHUNK: usize = 64 * 1024;

/// Adapts one of the synchronous streaming encoders to incremental
/// output: `encode` feeds plaintext and appends any completed compressed
/// bytes to `out`; `finish_into` closes the stream and appends the tail.
trait ChunkEncoder {
    fn encode(&mut self, input: &[u8], out: &mut Vec<u8>) -> io::Result<()>;
    fn finish_into(self, out: &mut Vec<u8>) -> io::Result<()>;
}

impl ChunkEncoder for GzipStreamingEncoder {
    fn encode(&mut self, input: &[u8], out: &mut Vec<u8>) -> io::Result<()> {
        out.extend_from_slice(&self.write(input));
        Ok(())
    }

    fn finish_into(self, out: &mut Vec<u8>) -> io::Result<()> {
        let tail = GzipStreamingEncoder::finish(self).map_err(invalid_data)?;
        out.extend_from_slice(&tail);
        Ok(())
    }
}

impl ChunkEncoder for DeflateStreamingEncoder {
    fn encode(&mut self, input: &[u8], out: &mut Vec<u8>) -> io::Result<()> {
        out.extend_from_slice(&self.write(input));
        Ok(())
    }

    fn finish_into(self, out: &mut Vec<u8>) -> io::Result<()> {
        let tail = DeflateStreamingEncoder::finish(self).map_err(invalid_data)?;
        out.extend_from_slice(&tail);
        Ok(())
    }
}

impl ChunkEncoder for ChunkedStreamEncoder {
    fn encode(&mut self, input: &[u8], out: &mut Vec<u8>) -> io::Result<()> {
        StreamingEncoder::write(self, input).map_err(invalid_data)?;
        out.extend_from_slice(&self.take_output());
        Ok(())
    }

    fn finish_into(self, out: &mut Vec<u8>) -> io::Result<()> {
        let tail = StreamingEncoder::finish(self).map_err(invalid_data)?;
        out.extend_from_slice(&tail);
        Ok(())
    }
}

/// Buffered output paired with the inner async sink.
struct PendingSink<W> {
    inner: W,
    pending: Vec<u8>,
    pos: usize,
}

impl<W> PendingSink<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            pending: Vec::new(),
            pos: 0,
        }
    }

    fn push(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if self.pos == self.pending.len() {
            self.pending.clear();
            self.pos = 0;
        }
        self.pending.extend_from_slice(bytes);
    }
}

impl<W: AsyncWrite + Unpin> PendingSink<W> {
    /// Write buffered compressed bytes to the inner sink until empty or
    /// the sink returns [`Poll::Pending`].
    fn poll_drain(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while self.pos < self.pending.len() {
            match Pin::new(&mut self.inner).poll_write(cx, &self.pending[self.pos..]) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Ok(0)) => {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "inner async writer accepted no bytes",
                    )));
                }
                Poll::Ready(Ok(n)) => self.pos += n,
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
            }
        }
        self.pending.clear();
        self.pos = 0;
        Poll::Ready(Ok(()))
    }

    fn poll_flush_inner(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.poll_drain(cx) {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
            Poll::Ready(Ok(())) => {}
        }
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown_inner(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.poll_drain(cx) {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
            Poll::Ready(Ok(())) => {}
        }
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Shared [`AsyncWrite`] state machine over a [`ChunkEncoder`].
struct EncoderWriter<W, E> {
    sink: PendingSink<W>,
    encoder: Option<E>,
    finished: bool,
}

impl<W: AsyncWrite + Unpin, E: ChunkEncoder> EncoderWriter<W, E> {
    fn new(inner: W, encoder: E) -> Self {
        Self {
            sink: PendingSink::new(inner),
            encoder: Some(encoder),
            finished: false,
        }
    }

    fn poll_write(&mut self, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        if self.finished {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "writer is shut down",
            )));
        }
        match self.sink.poll_drain(cx) {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
            Poll::Ready(Ok(())) => {}
        }
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        let take = buf.len().min(MAX_INPUT_CHUNK);
        let mut out = Vec::new();
        let Some(encoder) = self.encoder.as_mut() else {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "writer is shutting down",
            )));
        };
        if let Err(e) = encoder.encode(&buf[..take], &mut out) {
            return Poll::Ready(Err(e));
        }
        self.sink.push(&out);
        // Best-effort: if the inner sink is not ready, the produced bytes
        // stay buffered and the next `poll_write` drains them first. The
        // input was accepted, so this call can still complete.
        let _ = self.sink.poll_drain(cx);
        Poll::Ready(Ok(take))
    }

    fn poll_flush(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.sink.poll_flush_inner(cx)
    }

    fn poll_shutdown(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.sink.poll_drain(cx) {
            Poll::Pending => return Poll::Pending,
            Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
            Poll::Ready(Ok(())) => {}
        }
        if let Some(encoder) = self.encoder.take() {
            let mut out = Vec::new();
            if let Err(e) = encoder.finish_into(&mut out) {
                self.finished = true;
                return Poll::Ready(Err(e));
            }
            self.sink.push(&out);
        }
        match self.sink.poll_shutdown_inner(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(result) => {
                if result.is_ok() {
                    self.finished = true;
                }
                Poll::Ready(result)
            }
        }
    }
}

/// Tokio [`AsyncWrite`] that gzip-compresses everything written into an
/// inner async sink.
///
/// Bytes are produced by the same incremental
/// [`GzipStreamingEncoder`] as the synchronous writer, so the concatenated
/// output is byte-identical to feeding the same plaintext to
/// [`GzipStreamingEncoder`] (or `GzipWriter`) — chunk boundaries never
/// change the output. Encoding is CPU-bound and runs inline on the
/// polling task; the inner async sink provides the I/O.
///
/// [`poll_shutdown`](AsyncWrite::poll_shutdown) (or [`finish`](Self::finish))
/// emits the final DEFLATE block and the CRC-32/ISIZE trailer. Dropping
/// the writer without shutting down leaves the member truncated, matching
/// the synchronous writer. [`poll_flush`](AsyncWrite::poll_flush) flushes
/// compressed bytes already produced and the inner sink, but cannot force
/// the DEFLATE encoder to close a partial block (the synchronous encoder
/// has no sync-flush operation).
pub struct GzipAsyncWriter<W> {
    inner: EncoderWriter<W, GzipStreamingEncoder>,
}

impl<W: AsyncWrite + Unpin> GzipAsyncWriter<W> {
    /// Stream a single gzip member with `options` (same body tier as
    /// [`crate::archive_core::formats::gzip::compress`]).
    #[must_use]
    pub fn new(inner: W, options: &GzipOptions) -> Self {
        Self {
            inner: EncoderWriter::new(inner, GzipStreamingEncoder::new(options)),
        }
    }

    /// Like [`new`](Self::new) with an explicit DEFLATE level tier.
    #[must_use]
    pub fn with_level(inner: W, options: &GzipOptions, level: u8) -> Self {
        Self {
            inner: EncoderWriter::new(inner, GzipStreamingEncoder::with_level(options, level)),
        }
    }

    /// Borrow the inner async writer.
    #[must_use]
    pub const fn get_ref(&self) -> &W {
        &self.inner.sink.inner
    }

    /// Mutably borrow the inner async writer.
    #[must_use]
    pub const fn get_mut(&mut self) -> &mut W {
        &mut self.inner.sink.inner
    }

    /// Emit the final block and trailer and return the inner async
    /// writer.
    ///
    /// # Errors
    ///
    /// Propagates inner-writer I/O errors and encoder failure.
    pub async fn finish(self) -> io::Result<W> {
        let mut this = self;
        std::future::poll_fn(|cx| Pin::new(&mut this).poll_shutdown(cx)).await?;
        Ok(this.inner.sink.inner)
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for GzipAsyncWriter<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.inner.poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.inner.poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.inner.poll_shutdown(cx)
    }
}

/// Tokio [`AsyncWrite`] that raw-DEFLATE-compresses (RFC 1951) everything
/// written into an inner async sink.
///
/// Bytes are produced by the same incremental
/// [`DeflateStreamingEncoder`] as the synchronous streaming writer, so
/// the concatenated output is byte-identical to feeding the same
/// plaintext to it — chunk boundaries never change the output. Encoding
/// is CPU-bound and runs inline on the polling task.
///
/// [`poll_shutdown`](AsyncWrite::poll_shutdown) (or [`finish`](Self::finish))
/// emits the final block and pads to a byte boundary. Dropping without
/// shutting down leaves the stream truncated.
pub struct RawDeflateAsyncWriter<W> {
    inner: EncoderWriter<W, DeflateStreamingEncoder>,
}

impl<W: AsyncWrite + Unpin> RawDeflateAsyncWriter<W> {
    /// Stream raw DEFLATE at the level-6 body tier.
    #[must_use]
    pub fn new(inner: W) -> Self {
        Self {
            inner: EncoderWriter::new(inner, DeflateStreamingEncoder::new()),
        }
    }

    /// Stream raw DEFLATE at an explicit level tier.
    #[must_use]
    pub fn with_level(inner: W, level: u8) -> Self {
        Self {
            inner: EncoderWriter::new(inner, DeflateStreamingEncoder::with_level(level)),
        }
    }

    /// Borrow the inner async writer.
    #[must_use]
    pub const fn get_ref(&self) -> &W {
        &self.inner.sink.inner
    }

    /// Mutably borrow the inner async writer.
    #[must_use]
    pub const fn get_mut(&mut self) -> &mut W {
        &mut self.inner.sink.inner
    }

    /// Emit the final block and return the inner async writer.
    ///
    /// # Errors
    ///
    /// Propagates inner-writer I/O errors and encoder failure.
    pub async fn finish(self) -> io::Result<W> {
        let mut this = self;
        std::future::poll_fn(|cx| Pin::new(&mut this).poll_shutdown(cx)).await?;
        Ok(this.inner.sink.inner)
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for RawDeflateAsyncWriter<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.inner.poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.inner.poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.inner.poll_shutdown(cx)
    }
}

/// Tokio [`AsyncWrite`] that Zstandard-compresses everything written into
/// an inner async sink.
///
/// One independent Zstandard frame is emitted per `chunk_size` plaintext
/// bytes, matching [`crate::zstd::codec::streaming_encoder`]; the
/// concatenated output is byte-identical to that synchronous streaming
/// encoder for the same level, chunk size and plaintext — push
/// partitioning never changes the bytes. Encoding is CPU-bound and runs
/// inline on the polling task.
///
/// [`poll_shutdown`](AsyncWrite::poll_shutdown) (or [`finish`](Self::finish))
/// flushes the final partial chunk and returns the inner async writer.
/// Dropping without shutting down drops the buffered tail.
pub struct ZstdAsyncWriter<W> {
    inner: EncoderWriter<W, ChunkedStreamEncoder>,
}

impl<W: AsyncWrite + Unpin> ZstdAsyncWriter<W> {
    /// Stream multi-frame Zstandard at `level`, one frame per
    /// `chunk_size` plaintext bytes (`chunk_size` clamped to at least 1).
    #[must_use]
    pub fn new(inner: W, level: CompressionLevel, chunk_size: usize) -> Self {
        Self {
            inner: EncoderWriter::new(
                inner,
                crate::zstd::codec::streaming_encoder(level, chunk_size),
            ),
        }
    }

    /// Borrow the inner async writer.
    #[must_use]
    pub const fn get_ref(&self) -> &W {
        &self.inner.sink.inner
    }

    /// Mutably borrow the inner async writer.
    #[must_use]
    pub const fn get_mut(&mut self) -> &mut W {
        &mut self.inner.sink.inner
    }

    /// Emit the final frame and return the inner async writer.
    ///
    /// # Errors
    ///
    /// Propagates inner-writer I/O errors and encoder failure.
    pub async fn finish(self) -> io::Result<W> {
        let mut this = self;
        std::future::poll_fn(|cx| Pin::new(&mut this).poll_shutdown(cx)).await?;
        Ok(this.inner.sink.inner)
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for ZstdAsyncWriter<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.inner.poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.inner.poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.inner.poll_shutdown(cx)
    }
}
