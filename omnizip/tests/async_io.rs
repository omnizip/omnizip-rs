#![cfg(feature = "tokio")]

//! Round-trip tests for the opt-in Tokio async I/O adapters.
//!
//! These compile only with `--features tokio`; the file is empty under
//! the default feature set so the default build and test suite do not
//! depend on Tokio.

use std::io::{self, Cursor, Read, Write};
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use omnizip::archive_core::formats::gzip::{
    gzip_reader, GzipOptions, GzipStreamingEncoder, GzipWriter,
};
use omnizip::archive_core::{ArchiveWriter, NewEntry, WriteOptions};
use omnizip::async_io::{
    blocking_reader, blocking_writer, gzip_async_reader, raw_deflate_async_reader,
    spawn_blocking_io, zstd_async_reader, zstd_async_reader_with_max_window, AsyncReadAdapter,
    AsyncWriteAdapter, BlockingReader, BlockingWriter, GzipAsyncWriter, RawDeflateAsyncWriter,
    ZstdAsyncWriter,
};
use omnizip::codecs::streaming::StreamingEncoder;
use omnizip::codecs::CompressionLevel;
use omnizip::libdeflate::deflate_dynamic::DeflateStreamingEncoder;
use omnizip::libdeflate::streaming::raw_deflate_reader;
use omnizip::tar::{TarStreamReader, TarWriter};
use omnizip::zip::{ZipMethod, ZipStreamReader, ZipWriter};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

/// Deterministic mixed text/binary payload.
fn sample(len: usize) -> Vec<u8> {
    let words: [&[u8]; 4] = [b"async ", b"stream ", b"omnizip ", b"\n"];
    let mut out = Vec::with_capacity(len);
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    while out.len() < len {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        if state & 3 == 0 {
            out.push((state >> 32) as u8);
        } else {
            out.extend_from_slice(words[(state >> 40) as usize % words.len()]);
        }
    }
    out.truncate(len);
    out
}

/// Async writer that returns `Pending` every other call to exercise the
/// backpressure path of the streaming encoders.
struct YieldingWriter {
    buf: Vec<u8>,
    allow: bool,
}

impl YieldingWriter {
    fn new() -> Self {
        Self {
            buf: Vec::new(),
            allow: false,
        }
    }
}

impl AsyncWrite for YieldingWriter {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.allow {
            self.allow = false;
            let take = data.len().min(1021);
            self.buf.extend_from_slice(&data[..take]);
            Poll::Ready(Ok(take))
        } else {
            self.allow = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        }
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// Async reader that yields `Pending` every other call to exercise the
/// decoder state machine across wakeups.
struct YieldingReader {
    data: Vec<u8>,
    pos: usize,
    yield_next: bool,
}

impl YieldingReader {
    fn new(data: Vec<u8>) -> Self {
        Self {
            data,
            pos: 0,
            yield_next: false,
        }
    }
}

impl AsyncRead for YieldingReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.pos >= self.data.len() {
            return Poll::Ready(Ok(()));
        }
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        if self.yield_next {
            self.yield_next = false;
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        self.yield_next = true;
        let n = (self.data.len() - self.pos).min(buf.remaining()).min(757);
        buf.put_slice(&self.data[self.pos..self.pos + n]);
        self.pos += n;
        Poll::Ready(Ok(()))
    }
}

/// Shared in-memory `std::io::Write` sink for the blocking-pool writer.
#[derive(Clone)]
struct SharedSink {
    buf: Arc<Mutex<Vec<u8>>>,
    flushes: Arc<AtomicUsize>,
    max_write: usize,
}

impl SharedSink {
    fn new(max_write: usize) -> Self {
        Self {
            buf: Arc::new(Mutex::new(Vec::new())),
            flushes: Arc::new(AtomicUsize::new(0)),
            max_write,
        }
    }

    fn bytes(&self) -> Vec<u8> {
        self.buf.lock().unwrap().clone()
    }

    fn flush_count(&self) -> usize {
        self.flushes.load(Ordering::SeqCst)
    }
}

impl Write for SharedSink {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let n = data.len().min(self.max_write.max(1));
        self.buf.lock().unwrap().extend_from_slice(&data[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.flushes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

/// Synchronous reader that fails after `fail_after` bytes.
struct FailingReader {
    data: Vec<u8>,
    pos: usize,
    fail_after: usize,
}

impl Read for FailingReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.fail_after {
            return Err(io::Error::other("synthetic failure"));
        }
        let n = (self.data.len() - self.pos)
            .min(buf.len())
            .min(self.fail_after - self.pos);
        buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

#[tokio::test]
async fn gzip_async_round_trip_and_byte_identity() {
    for len in [0usize, 1, 1000, 300_000] {
        let data = sample(len);
        let options = GzipOptions::default();

        let mut writer = GzipAsyncWriter::new(AsyncWriteAdapter::new(Vec::<u8>::new()), &options);
        for chunk in data.chunks(7777) {
            if chunk.is_empty() {
                continue;
            }
            writer.write_all(chunk).await.unwrap();
        }
        let gz = writer.finish().await.unwrap().into_inner();

        // Byte-identical to the synchronous streaming encoder.
        let mut sync_enc = GzipStreamingEncoder::new(&options);
        let mut expected = Vec::new();
        for chunk in data.chunks(7777) {
            expected.extend_from_slice(&sync_enc.write(chunk));
        }
        expected.extend_from_slice(&sync_enc.finish().unwrap());
        assert_eq!(gz, expected, "len {len}");

        // Async decode from an in-memory source.
        let mut reader = gzip_async_reader(AsyncReadAdapter::new(Cursor::new(gz.clone())));
        let mut out = Vec::new();
        reader.read_to_end(&mut out).await.unwrap();
        assert_eq!(out, data, "len {len}");

        // From a source that yields Pending between chunks.
        let mut reader = gzip_async_reader(YieldingReader::new(gz.clone()));
        let mut out = Vec::new();
        reader.read_to_end(&mut out).await.unwrap();
        assert_eq!(out, data, "yielding len {len}");

        // Synchronous reader agrees.
        let mut sync_reader = gzip_reader(Cursor::new(gz));
        let mut sync_out = Vec::new();
        sync_reader.read_to_end(&mut sync_out).unwrap();
        assert_eq!(sync_out, data, "sync len {len}");
    }
}

#[tokio::test]
async fn gzip_async_writer_handles_inner_backpressure() {
    let data = sample(200_000);
    let options = GzipOptions::default();
    let mut writer = GzipAsyncWriter::new(YieldingWriter::new(), &options);
    for chunk in data.chunks(4099) {
        writer.write_all(chunk).await.unwrap();
    }
    let gz = writer.finish().await.unwrap().buf;

    let mut reader = gzip_async_reader(AsyncReadAdapter::new(Cursor::new(gz)));
    let mut out = Vec::new();
    reader.read_to_end(&mut out).await.unwrap();
    assert_eq!(out, data);
}

#[tokio::test]
async fn gzip_async_reader_reports_truncated_stream() {
    let data = sample(10_000);
    let mut writer =
        GzipAsyncWriter::new(AsyncWriteAdapter::new(Vec::new()), &GzipOptions::default());
    writer.write_all(&data).await.unwrap();
    let gz = writer.finish().await.unwrap().into_inner();
    let cut = &gz[..gz.len() / 2];

    let mut reader = gzip_async_reader(AsyncReadAdapter::new(Cursor::new(cut.to_vec())));
    let mut out = Vec::new();
    let err = reader.read_to_end(&mut out).await.unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::InvalidData);
}

#[tokio::test]
async fn raw_deflate_async_round_trip_and_byte_identity() {
    for len in [0usize, 1, 1000, 150_000] {
        let data = sample(len);

        let mut writer = RawDeflateAsyncWriter::new(AsyncWriteAdapter::new(Vec::<u8>::new()));
        for chunk in data.chunks(5003) {
            if chunk.is_empty() {
                continue;
            }
            writer.write_all(chunk).await.unwrap();
        }
        let compressed = writer.finish().await.unwrap().into_inner();

        let mut sync_enc = DeflateStreamingEncoder::new();
        let mut expected = Vec::new();
        for chunk in data.chunks(5003) {
            expected.extend_from_slice(&sync_enc.write(chunk));
        }
        expected.extend_from_slice(&sync_enc.finish().unwrap());
        assert_eq!(compressed, expected, "len {len}");

        let mut reader =
            raw_deflate_async_reader(AsyncReadAdapter::new(Cursor::new(compressed.clone())));
        let mut out = Vec::new();
        reader.read_to_end(&mut out).await.unwrap();
        assert_eq!(out, data, "len {len}");

        let mut sync_reader = raw_deflate_reader(Cursor::new(compressed));
        let mut sync_out = Vec::new();
        sync_reader.read_to_end(&mut sync_out).unwrap();
        assert_eq!(sync_out, data, "sync len {len}");
    }
}

#[tokio::test]
async fn zstd_async_round_trip_and_byte_identity() {
    let level = CompressionLevel::default();
    for (len, chunk_size) in [(0usize, 64usize), (1, 64), (5000, 1024), (8192, 1024)] {
        let data = sample(len);

        let mut writer =
            ZstdAsyncWriter::new(AsyncWriteAdapter::new(Vec::<u8>::new()), level, chunk_size);
        for chunk in data.chunks(37) {
            writer.write_all(chunk).await.unwrap();
        }
        let compressed = writer.finish().await.unwrap().into_inner();

        let mut sync_enc = omnizip::zstd::codec::streaming_encoder(level, chunk_size);
        sync_enc.write(&data).unwrap();
        let expected = sync_enc.finish().unwrap();
        assert_eq!(compressed, expected, "len {len} chunk {chunk_size}");

        let mut reader = zstd_async_reader(AsyncReadAdapter::new(Cursor::new(compressed.clone())));
        let mut out = Vec::new();
        reader.read_to_end(&mut out).await.unwrap();
        assert_eq!(out, data, "len {len} chunk {chunk_size}");

        let mut reader = zstd_async_reader_with_max_window(
            AsyncReadAdapter::new(Cursor::new(compressed)),
            8 << 20,
        );
        let mut out = Vec::new();
        reader.read_to_end(&mut out).await.unwrap();
        assert_eq!(out, data, "window len {len}");
    }
}

#[tokio::test]
async fn tar_stream_reader_adapts_to_async_read() {
    let opts = WriteOptions::deterministic();
    let payloads = [b"first entry".to_vec(), sample(3000), sample(500)];
    let names = ["a.txt", "b.bin", "c.bin"];

    let mut writer = TarWriter::new();
    for (name, data) in names.iter().zip(&payloads) {
        writer
            .add_file(&NewEntry::file(*name, &opts), data, &opts)
            .unwrap();
    }
    let bytes = writer.finish_bytes().unwrap();

    let mut tar = TarStreamReader::new(Cursor::new(bytes));
    let mut seen = 0usize;
    while let Some(entry) = tar.next_entry().unwrap() {
        let mut body = Vec::new();
        {
            let mut reader = AsyncReadAdapter::new(&mut tar);
            reader.read_to_end(&mut body).await.unwrap();
        }
        assert_eq!(entry.name, names[seen]);
        assert_eq!(body, payloads[seen]);
        seen += 1;
    }
    assert_eq!(seen, names.len());
}

#[tokio::test]
async fn zip_entry_stream_adapts_to_async_read() {
    let opts = WriteOptions::deterministic();
    let payloads = [sample(20_000), b"small stored entry".to_vec()];
    let mut writer = ZipWriter::new()
        .with_method(ZipMethod::Deflate)
        .with_entry_method("stored.bin", ZipMethod::Store);
    writer
        .add_file(&NewEntry::file("a.bin", &opts), &payloads[0], &opts)
        .unwrap();
    writer
        .add_file(&NewEntry::file("stored.bin", &opts), &payloads[1], &opts)
        .unwrap();
    let bytes = writer.finish_bytes().unwrap();

    let mut archive = ZipStreamReader::new(Cursor::new(&bytes)).unwrap();
    for (i, expected) in payloads.iter().enumerate() {
        let mut got = Vec::new();
        {
            let stream = archive.open_entry(i).unwrap();
            let mut reader = AsyncReadAdapter::new(stream);
            reader.read_to_end(&mut got).await.unwrap();
        }
        assert_eq!(&got, expected, "entry {i}");
    }
}

#[tokio::test]
async fn sync_gzip_writer_through_async_write_adapter() {
    let data = sample(50_000);
    let mut writer =
        AsyncWriteAdapter::new(GzipWriter::new(Vec::<u8>::new(), &GzipOptions::default()));
    writer.write_all(&data).await.unwrap();
    let gz = writer.into_inner().finish().unwrap();

    let mut reader = gzip_async_reader(AsyncReadAdapter::new(Cursor::new(gz)));
    let mut out = Vec::new();
    reader.read_to_end(&mut out).await.unwrap();
    assert_eq!(out, data);
}

#[tokio::test]
async fn blocking_reader_streams_from_blocking_pool() {
    let data = sample(100_000);

    let mut reader = BlockingReader::with_chunk_size(Cursor::new(data.clone()), 1024);
    let mut out = Vec::new();
    reader.read_to_end(&mut out).await.unwrap();
    assert_eq!(out, data);

    let mut reader = blocking_reader(Cursor::new(data.clone()));
    let mut out = Vec::new();
    reader.read_to_end(&mut out).await.unwrap();
    assert_eq!(out, data);

    // Errors from the blocking source propagate through the async reader.
    let failing = FailingReader {
        data: data.clone(),
        pos: 0,
        fail_after: 1500,
    };
    let mut reader = BlockingReader::with_chunk_size(failing, 512);
    let mut out = Vec::new();
    let err = reader.read_to_end(&mut out).await.unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::Other);
    assert!(err.to_string().contains("synthetic failure"));
}

#[tokio::test]
async fn blocking_writer_streams_to_blocking_pool_with_partial_writes() {
    let data = sample(50_000);
    let sink = SharedSink::new(4096);
    let mut writer = blocking_writer(sink.clone());
    writer.write_all(&data).await.unwrap();
    writer.flush().await.unwrap();
    writer.shutdown().await.unwrap();
    assert_eq!(sink.bytes(), data);
    assert!(sink.flush_count() >= 2, "flush + shutdown flush");

    // Writes after shutdown are rejected.
    let err = writer.write_all(b"more").await.unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::BrokenPipe);

    // The `BlockingWriter` wrapper and a shared sink agree too.
    let sink2 = SharedSink::new(usize::MAX);
    let mut writer = BlockingWriter::new(sink2.clone());
    writer.write_all(&data).await.unwrap();
    let inner = sink2.clone();
    writer.shutdown().await.unwrap();
    assert_eq!(inner.bytes(), data);
}

#[tokio::test]
async fn spawn_blocking_io_runs_closure_off_runtime() {
    let n = spawn_blocking_io(|| 40 + 2).await.unwrap();
    assert_eq!(n, 42);

    // A closure returning a Result is carried through unchanged.
    let res: io::Result<u8> = spawn_blocking_io(|| Err(io::Error::other("inner")))
        .await
        .unwrap();
    assert!(res.is_err());
}
