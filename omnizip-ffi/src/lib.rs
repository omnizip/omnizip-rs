//! omnizip-ffi — the C ABI over the omnizip codecs: the Rust side of
//! the Ruby gem's Rust-accelerated path.
//!
//! The surface is deliberately tiny and stable: three codecs
//! (zstd, bzip2, lzma/xz), explicit lengths, one call each way, a
//! thread-local last-error, and one deallocator. Ruby binds it with
//! stdlib `Fiddle` — no compiled extension, no rake-compiler:
//!
//! ```ruby
//! require 'fiddle'
//! lib = Fiddle.dlopen('libomnizip_ffi.dylib')
//! compress = Fiddle::Function.new(lib['ozip_compress'],
//!   [Fiddle::TYPE_VOIDP, Fiddle::TYPE_VOIDP, Fiddle::TYPE_SIZE_T,
//!    Fiddle::TYPE_INT, Fiddle::TYPE_VOIDP], Fiddle::TYPE_VOIDP)
//! ```
//!
//! ## Safety model
//!
//! Every entry point is `pub extern "C"` with a documented SAFETY
//! contract; panics never cross the boundary (`catch_unwind` at
//! every entry); errors surface as `NULL` returns plus
//! [`ozip_last_error`]. Buffer ownership is explicit: returned
//! buffers are Rust-allocated and MUST be freed by [`ozip_free`] —
//! nothing else may touch them.
//!
//! ## Determinism
//!
//! The codecs' contracts carry through: same input + level ⇒ same
//! bytes, on every machine — the tier swap in the gem cannot
//! disturb downstream content addressing.
//!
//! ## Archive tier
//!
//! Whole-archive reads ride an opaque [`ArchHandle`] (`ozip_arch_*`).
//! XAR creation rides an opaque [`XarWriteHandle`]
//! (`ozip_xar_writer_*`); its `store_only` flag writes every entry as
//! `application/octet-stream` for macOS `.pkg` installers, while `0`
//! keeps the default compressed output.

// The workspace `forbid` cannot be scoped; this crate keeps the
// strictest enforceable form and allows it ONLY in the `shim`
// module, where each unsafe block carries its contract.
#![deny(unsafe_code)]
#![allow(clippy::missing_safety_doc)]

use std::cell::RefCell;
use std::ffi::c_char;
use std::ffi::CString;

use omnizip::archive_core::ArchiveWriter;
use omnizip::codecs::level::CompressionLevel;
use omnizip::codecs::{Codec, OmnizipError};

thread_local! {
    static LAST_ERROR: RefCell<CString> = RefCell::new(CString::new("no error").expect("static"));
}

fn set_last_error(msg: String) {
    let sanitized = msg.replace('\0', " ");
    LAST_ERROR.with(|e| {
        *e.borrow_mut() =
            CString::new(sanitized).unwrap_or_else(|_| CString::new("error").expect("static"));
    });
}

fn codec_by_name(name: &str) -> Result<Box<dyn Codec>, String> {
    let (base, rest) = match name.split_once(':') {
        Some((b, r)) => (b, r),
        None => (name, ""),
    };
    match base {
        "zstd" => Ok(Box::new(omnizip::zstd::ZstdCodec)),
        "bzip2" => Ok(Box::new(omnizip::bzip2::Bzip2Codec)),
        "bzip3" => Ok(Box::new(omnizip::bzip3::Bzip3Codec)),
        "lz4" => Ok(Box::new(omnizip::lz4::Lz4FastCodec)),
        "lz4hc" => Ok(Box::new(omnizip::lz4::Lz4HcCodec)),
        "lzfse" => Ok(Box::new(omnizip::lzfse::LzfseCodec)),
        "lzma" | "xz" => Ok(Box::new(omnizip::lzma::LzmaCodec)),
        "deflate" => Ok(Box::new(RawDeflateAdapter)),
        "deflate64" => Ok(Box::new(omnizip::deflate64::Deflate64Codec)),
        "lzma-alone" => Ok(Box::new(LzmaAloneAdapter::parse(rest)?)),
        "lzma1" => Ok(Box::new(Lzma1Adapter::parse(rest)?)),
        "lzma2" => Ok(Box::new(Lzma2Adapter::parse(rest)?)),
        "lzip" => Ok(Box::new(LzipAdapter)),
        "zlib" => Ok(Box::new(omnizip::libdeflate::LibdeflateCodec)),
        "gzip" => Ok(Box::new(GzipAdapter)),
        "ppmd7" | "ppmd8" => {
            let (variant, order, mem) = parse_ppmd_name(name)?;
            match variant {
                7 => Ok(Box::new(PpmdAdapter7 { order, mem })),
                _ => Ok(Box::new(PpmdAdapter8 { order, mem })),
            }
        }
        other => Err(format!(
            "unknown codec '{other}' (available: zstd, bzip2, bzip3, lzfse, lz4, lz4hc, lzma, xz, deflate, deflate64, lzma-alone, lzma1, lzma2, lzip, zlib, gzip, ppmd7:*, ppmd8:*)"
        )),
    }
}

/// The error from the most recent FFI call on this thread, as a
/// NUL-terminated C string valid until the next call. Never NULL.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn ozip_last_error() -> *const c_char {
    LAST_ERROR.with(|e| e.borrow().as_ptr())
}

/// The library's semver (`env!("CARGO_PKG_VERSION")`) as a
/// NUL-terminated C string. Static for the process lifetime — the
/// gem's platform-gem smoke gate asserts the vendored dylib matches
/// the gem's expected Rust release.
#[allow(unsafe_code)]
#[no_mangle]
pub extern "C" fn ozip_version() -> *const c_char {
    concat!(env!("CARGO_PKG_VERSION"), "\0").as_ptr().cast()
}

/// Free a buffer returned by `ozip_compress`/`ozip_decompress`.
///
/// # Safety
///
/// `buf` must have been returned by this library on the same
/// thread-era allocation (Rust global allocator), `len` must be the
/// length reported at return time, and the buffer must not have
/// been freed already. Passing NULL is a no-op.
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_free(buf: *mut u8, len: usize) {
    if buf.is_null() {
        return;
    }
    // SAFETY: the caller satisfies the contract above — the pointer
    // came from Vec::into_raw_parts (below) with this exact length,
    // and ownership transfers back here exactly once.
    drop(unsafe { Vec::from_raw_parts(buf, len, len) });
}

/// Compress `input` (`input_len` bytes) with `codec` at `level`.
/// Returns a Rust-allocated buffer and writes its length through
/// `out_len`, or NULL on error (see `ozip_last_error`).
///
/// # Safety
///
/// `codec` must be a readable NUL-terminated string; `input` must
/// be readable for `input_len` bytes; `out_len` must be writable.
/// The returned buffer must be freed with `ozip_free`.
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_compress(
    codec: *const c_char,
    input: *const u8,
    input_len: usize,
    level: u8,
    out_len: *mut usize,
) -> *mut u8 {
    // SAFETY: caller contract above.
    #[allow(unsafe_code)]
    match unsafe { try_compress(codec, input, input_len, level, out_len) } {
        Ok(ptr) => ptr,
        Err(()) => std::ptr::null_mut(),
    }
}

#[allow(unsafe_code)]
unsafe fn try_compress(
    codec: *const c_char,
    input: *const u8,
    input_len: usize,
    level: u8,
    out_len: *mut usize,
) -> Result<*mut u8, ()> {
    let name = unsafe { std::ffi::CStr::from_ptr(codec) }
        .to_string_lossy()
        .into_owned();
    let data = if input_len == 0 {
        &[][..]
    } else {
        // SAFETY: caller guarantees readability for input_len.
        unsafe { std::slice::from_raw_parts(input, input_len) }
    };
    let result = std::panic::catch_unwind(|| {
        codec_by_name(&name).and_then(|c| {
            c.compress(data, CompressionLevel::new(level))
                .map_err(|e| e.to_string())
        })
    });
    match result {
        Ok(Ok(out)) => {
            unsafe { *out_len = out.len() };
            Ok(ozip_take(out))
        }
        Ok(Err(msg)) => {
            set_last_error(msg);
            Err(())
        }
        Err(_) => {
            set_last_error("codec panicked".into());
            Err(())
        }
    }
}

/// Decompress `input` (`input_len` bytes). `expected_len` is the
/// exact plaintext size (the codecs verify it); use the value
/// recorded at compress time. Returns a buffer + length via
/// `out_len`, or NULL on error.
///
/// # Safety
///
/// Same contract as `ozip_compress`.
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_decompress(
    codec: *const c_char,
    input: *const u8,
    input_len: usize,
    expected_len: usize,
    out_len: *mut usize,
) -> *mut u8 {
    #[allow(unsafe_code)]
    match unsafe { try_decompress(codec, input, input_len, expected_len, out_len) } {
        Ok(ptr) => ptr,
        Err(()) => std::ptr::null_mut(),
    }
}

#[allow(unsafe_code)]
unsafe fn try_decompress(
    codec: *const c_char,
    input: *const u8,
    input_len: usize,
    expected_len: usize,
    out_len: *mut usize,
) -> Result<*mut u8, ()> {
    let name = unsafe { std::ffi::CStr::from_ptr(codec) }
        .to_string_lossy()
        .into_owned();
    let data = if input_len == 0 {
        &[][..]
    } else {
        // SAFETY: caller guarantees readability for input_len.
        unsafe { std::slice::from_raw_parts(input, input_len) }
    };
    // expected_len == usize::MAX means "unknown": streaming
    // callers (the Ruby tier) cannot know the plaintext size. The
    // Codec trait enforces exact lengths, so this routes to each
    // codec's length-agnostic free function instead.
    let result = if expected_len == usize::MAX {
        std::panic::catch_unwind(|| {
            let (base, rest) = match name.split_once(':') {
                Some((b, r)) => (b, r),
                None => (name.as_str(), ""),
            };
            match base {
            "zstd" => omnizip::zstd::decompress(data, u32::MAX).map_err(|e| e.to_string()),
            "bzip2" => omnizip::bzip2::decompress_framed(data).map_err(|e| e.to_string()),
            "bzip3" => omnizip::bzip3::decompress_auto(data).map_err(|e| e.to_string()),
            "lz4" | "lz4hc" => {
                if data.len() < 4 {
                    return Err("lz4 input too short for size prefix".to_string());
                }
                let expected = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                if base == "lz4hc" {
                    omnizip::lz4::Lz4HcCodec
                        .decompress(data, expected)
                        .map_err(|e| e.to_string())
                } else {
                    omnizip::lz4::Lz4FastCodec
                        .decompress(data, expected)
                        .map_err(|e| e.to_string())
                }
            }
            "lzfse" => omnizip::lzfse::decompress(data).map_err(|e| e.to_string()),
            "lzma" | "xz" => omnizip::lzma::xz_decompress(data).map_err(|e| e.to_string()),
            "deflate" => omnizip::libdeflate::decompress_raw_unknown_len(data)
                .map_err(|e| e.to_string()),
            "deflate64" => omnizip::deflate64::Deflate64Codec
                .decompress(data, u32::MAX)
                .map_err(|e| e.to_string()),
            "lzma-alone" => omnizip::lzma::lzma_alone_decompress(data).map_err(|e| e.to_string()),
            "lzma1" => Lzma1Adapter::parse(rest)
                .and_then(|a| a.decompress_unknown(data).map_err(|e| e.to_string())),
            "lzma2" => Lzma2Adapter::parse(rest)
                .and_then(|a| a.decompress_unknown(data).map_err(|e| e.to_string())),
            "lzip" => omnizip::lzma::lzip_decompress(data).map_err(|e| e.to_string()),
            "zlib" => omnizip::libdeflate::decompress_zlib_unknown_len(data)
                .map_err(|e| e.to_string()),
            "gzip" => omnizip::archive_core::formats::gzip::decompress(data).map_err(|e| e.to_string()),
            "ppmd7" | "ppmd8" => {
                let (variant, _order, mem) = parse_ppmd_name(&name)
                    .map_err(|e| e.to_string())?;
                // The container carries its own size; expected_len is a
                // cross-check there, so feed the container's value, not
                // a sentinel. PPMd7's 14-byte container (7-Zip-compatible
                // header) stores the arena size at bytes 6..10 and the
                // uncompressed size at 10..14; PPMd8's container keeps
                // the uncompressed size at 6..10.
                if variant == 7 {
                    if data.len() < 14 {
                        return Err("ppmd7 container too short".to_string());
                    }
                    let expected =
                        u32::from_le_bytes([data[10], data[11], data[12], data[13]]) as usize;
                    omnizip::ppmd::ppmd7::codec::decompress_with_budget(data, expected, mem)
                        .map_err(|e| e.to_string())
                } else {
                    if data.len() < 10 {
                        return Err("ppmd8 container too short".to_string());
                    }
                    let expected =
                        u32::from_le_bytes([data[6], data[7], data[8], data[9]]) as usize;
                    omnizip::ppmd::ppmd8::codec::decompress_with_budget(data, expected, mem)
                        .map_err(|e| e.to_string())
                }
            }
            other => Err(format!(
                "unknown codec '{other}' (available: zstd, bzip2, bzip3, lzfse, lz4, lz4hc, lzma, xz, deflate, deflate64, lzma-alone, lzma1, lzma2, lzip, zlib, gzip, ppmd7:*, ppmd8:*)"
            )),
        }
        })
    } else {
        let Ok(expected) = u32::try_from(expected_len) else {
            set_last_error(format!("expected_len {expected_len} exceeds u32"));
            return Err(());
        };
        std::panic::catch_unwind(|| {
            codec_by_name(&name).and_then(|c| {
                c.decompress(data, expected)
                    .map_err(|e: OmnizipError| e.to_string())
            })
        })
    };
    match result {
        Ok(Ok(out)) => {
            unsafe { *out_len = out.len() };
            Ok(ozip_take(out))
        }
        Ok(Err(msg)) => {
            set_last_error(msg);
            Err(())
        }
        Err(_) => {
            set_last_error("codec panicked".into());
            Err(())
        }
    }
}

/// Hand a Vec's buffer to the caller: leaks capacity semantics are
/// fine — `ozip_free` reconstructs the Vec with len == capacity.
fn ozip_take(mut v: Vec<u8>) -> *mut u8 {
    let ptr = v.as_mut_ptr();
    let len = v.len();
    let cap = v.capacity();
    // Normalization: reallocating to cap == len guarantees
    // `Vec::from_raw_parts(buf, len, len)` in `ozip_free` is always
    // sound, whatever the growth history was.
    if cap != len {
        let exact = v.clone();
        drop(v);
        return ozip_take(exact);
    }
    std::mem::forget(v);
    ptr
}

/// An opened archive: one `ArchiveReader` (any supported format,
/// auto-detected) plus its materialized entry list. Opaque handle for
/// the archive-level FFI surface — the gem's whole-archive
/// operations (list entries, read entry) ride this instead of
/// decoding entry-by-entry through codec names.
pub struct ArchHandle {
    reader: Box<dyn omnizip::archive_core::ArchiveReader>,
    entries: Vec<omnizip::archive_core::ArchiveEntry>,
    last_name: CString,
    last_link: CString,
    policy: omnizip::archive_core::security::SecurityPolicy,
}

fn open_archive_reader(
    data: &[u8],
    password: Option<&str>,
) -> Result<Box<dyn omnizip::archive_core::ArchiveReader>, String> {
    use omnizip::archive_core::detect::{detect_format, FormatKind};
    let pw = password;
    match detect_format(data) {
        FormatKind::Zip => Ok(Box::new(
            omnizip::zip::ZipReader::from_bytes(data).map_err(|e| e.to_string())?,
        )),
        FormatKind::Tar => Ok(Box::new(
            omnizip::tar::TarReader::from_bytes(data).map_err(|e| e.to_string())?,
        )),
        FormatKind::Cpio => Ok(Box::new(
            omnizip::cpio::CpioReader::from_bytes(data).map_err(|e| e.to_string())?,
        )),
        FormatKind::SevenZip => Ok(Box::new(
            omnizip::sevenzip::reader::SevenZipReader::from_bytes_with_password(data, pw)
                .map_err(|e| e.to_string())?,
        )),
        FormatKind::Rar5 => match pw {
            Some(p) => omnizip::rar::rar5::Rar5Reader::from_bytes_with_password(data, p)
                .map(|r| Box::new(r) as Box<dyn omnizip::archive_core::ArchiveReader>)
                .map_err(|e| e.to_string()),
            None => omnizip::rar::rar5::Rar5Reader::from_bytes(data)
                .map(|r| Box::new(r) as Box<dyn omnizip::archive_core::ArchiveReader>)
                .map_err(|e| e.to_string()),
        },
        FormatKind::Rar4 => match pw {
            Some(p) => omnizip::rar::rar3::Rar4Reader::from_bytes_with_password(data, p)
                .map(|r| Box::new(r) as Box<dyn omnizip::archive_core::ArchiveReader>)
                .map_err(|e| e.to_string()),
            None => omnizip::rar::rar3::Rar4Reader::from_bytes(data)
                .map(|r| Box::new(r) as Box<dyn omnizip::archive_core::ArchiveReader>)
                .map_err(|e| e.to_string()),
        },
        // ISO/RPM/XAR/OLE have magic sniffing in their own crates'
        // readers; detect_format's enum predates them. Try them in a
        // fixed order for kinds the enum cannot express.
        _ => {
            for probe in [
                omnizip::iso::reader::IsoReader::from_bytes(data)
                    .ok()
                    .map(|r| Box::new(r) as Box<dyn omnizip::archive_core::ArchiveReader>),
                omnizip::rpm::reader::RpmReader::from_bytes(data)
                    .ok()
                    .map(|r| Box::new(r) as Box<dyn omnizip::archive_core::ArchiveReader>),
                omnizip::xar::reader::XarReader::from_bytes(data)
                    .ok()
                    .map(|r| Box::new(r) as Box<dyn omnizip::archive_core::ArchiveReader>),
                omnizip::ole::reader::OleReader::from_bytes(data)
                    .ok()
                    .map(|r| Box::new(r) as Box<dyn omnizip::archive_core::ArchiveReader>),
            ] {
                if let Some(reader) = probe {
                    return Ok(reader);
                }
            }
            Err("unsupported archive format kind".into())
        }
    }
}

/// Open an archive from raw bytes (format auto-detected; optional
/// NUL-terminated password). Returns NULL on error
/// ([`ozip_last_error`]). Free with [`ozip_arch_close`].
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_arch_open(
    data: *const u8,
    len: usize,
    password: *const c_char,
) -> *mut ArchHandle {
    #[allow(unsafe_code)]
    match unsafe { try_arch_open(data, len, password) } {
        Ok(h) => Box::into_raw(h),
        Err(()) => std::ptr::null_mut(),
    }
}

#[allow(unsafe_code)]
unsafe fn try_arch_open(
    data: *const u8,
    len: usize,
    password: *const c_char,
) -> Result<Box<ArchHandle>, ()> {
    if data.is_null() {
        set_last_error("arch data pointer is null".into());
        return Err(());
    }
    // SAFETY: caller guarantees readability for `len` bytes.
    let bytes = unsafe { std::slice::from_raw_parts(data, len) };
    let pw = if password.is_null() {
        None
    } else {
        // SAFETY: caller guarantees NUL termination.
        Some(
            unsafe { std::ffi::CStr::from_ptr(password) }
                .to_string_lossy()
                .into_owned(),
        )
    };
    let result = std::panic::catch_unwind(|| {
        let mut reader = open_archive_reader(bytes, pw.as_deref())?;
        let entries = reader.entries().map_err(|e| format!("entries: {e}"))?;
        Ok::<_, String>(ArchHandle {
            reader,
            entries,
            last_name: CString::new("no entry").expect("static"),
            last_link: CString::new("").expect("static"),
            policy: omnizip::archive_core::security::SecurityPolicy::default(),
        })
    });
    match result {
        Ok(Ok(mut h)) => {
            h.last_name = CString::new("ok").expect("static");
            Ok(Box::new(h))
        }
        Ok(Err(msg)) => {
            set_last_error(msg);
            Err(())
        }
        Err(_) => {
            set_last_error("archive open panicked".into());
            Err(())
        }
    }
}

/// Number of entries in the opened archive. 0 on NULL handle.
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_arch_count(handle: *const ArchHandle) -> usize {
    if handle.is_null() {
        return 0;
    }
    // SAFETY: handle came from ozip_arch_open and was not closed.
    (unsafe { &*handle }).entries.len()
}

/// Entry name (NUL-terminated, valid until the next call on this
/// handle). NULL on out-of-range index.
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_arch_entry_name(
    handle: *mut ArchHandle,
    index: usize,
) -> *const c_char {
    if handle.is_null() {
        return std::ptr::null();
    }
    // SAFETY: handle came from ozip_arch_open and was not closed.
    let h = unsafe { &mut *handle };
    match h.entries.get(index) {
        Some(e) => {
            h.last_name = CString::new(e.name.clone())
                .unwrap_or_else(|_| CString::new("bad name").expect("static"));
            h.last_name.as_ptr()
        }
        None => std::ptr::null(),
    }
}

/// Entry uncompressed size (u64). 0 on out-of-range.
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_arch_entry_size(handle: *const ArchHandle, index: usize) -> u64 {
    if handle.is_null() {
        return 0;
    }
    // SAFETY: handle from ozip_arch_open.
    (unsafe { &*handle })
        .entries
        .get(index)
        .and_then(|e| e.size)
        .unwrap_or(0)
}

/// Entry compressed size (u64). 0 when the format records none or
/// the index is out of range.
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_arch_entry_compressed_size(
    handle: *const ArchHandle,
    index: usize,
) -> u64 {
    if handle.is_null() {
        return 0;
    }
    // SAFETY: handle from ozip_arch_open.
    (unsafe { &*handle })
        .entries
        .get(index)
        .and_then(|e| e.compressed_size)
        .unwrap_or(0)
}

/// Entry CRC-32, or -1 when the format records none.
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_arch_entry_crc32(handle: *const ArchHandle, index: usize) -> i64 {
    if handle.is_null() {
        return -1;
    }
    // SAFETY: handle from ozip_arch_open.
    (unsafe { &*handle })
        .entries
        .get(index)
        .and_then(|e| e.crc32)
        .map_or(-1, i64::from)
}

/// Entry modification time (unix seconds), or -1 when the format
/// records none.
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_arch_entry_mtime(handle: *const ArchHandle, index: usize) -> i64 {
    if handle.is_null() {
        return -1;
    }
    // SAFETY: handle from ozip_arch_open.
    (unsafe { &*handle })
        .entries
        .get(index)
        .and_then(|e| e.mtime)
        .and_then(|v| i64::try_from(v).ok())
        .unwrap_or(-1)
}

/// Entry DOS modification time field (u16), or -1 when absent.
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_arch_entry_dos_time(handle: *const ArchHandle, index: usize) -> i32 {
    if handle.is_null() {
        return -1;
    }
    // SAFETY: handle from ozip_arch_open.
    (unsafe { &*handle })
        .entries
        .get(index)
        .and_then(|e| e.dos_time)
        .map_or(-1, i32::from)
}

/// Entry DOS modification date field (u16), or -1 when absent.
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_arch_entry_dos_date(handle: *const ArchHandle, index: usize) -> i32 {
    if handle.is_null() {
        return -1;
    }
    // SAFETY: handle from ozip_arch_open.
    (unsafe { &*handle })
        .entries
        .get(index)
        .and_then(|e| e.dos_date)
        .map_or(-1, i32::from)
}

/// Entry permission mode, or -1 when absent.
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_arch_entry_mode(handle: *const ArchHandle, index: usize) -> i64 {
    if handle.is_null() {
        return -1;
    }
    // SAFETY: handle from ozip_arch_open.
    (unsafe { &*handle })
        .entries
        .get(index)
        .and_then(|e| e.mode)
        .map_or(-1, i64::from)
}

/// Entry format compression method id, or -1 when absent.
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_arch_entry_method(handle: *const ArchHandle, index: usize) -> i32 {
    if handle.is_null() {
        return -1;
    }
    // SAFETY: handle from ozip_arch_open.
    (unsafe { &*handle })
        .entries
        .get(index)
        .and_then(|e| e.method)
        .map_or(-1, i32::from)
}

/// Entry kind code: 0 regular, 1 directory, 2 symlink, 3 hard link,
/// 4 other. -1 on out-of-range.
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_arch_entry_kind(handle: *const ArchHandle, index: usize) -> i32 {
    if handle.is_null() {
        return -1;
    }
    // SAFETY: handle from ozip_arch_open.
    match (unsafe { &*handle }).entries.get(index) {
        None => -1,
        Some(e) => match &e.kind {
            omnizip::archive_core::EntryKind::Regular => 0,
            omnizip::archive_core::EntryKind::Directory => 1,
            omnizip::archive_core::EntryKind::Symlink(_) => 2,
            omnizip::archive_core::EntryKind::HardLink(_) => 3,
            omnizip::archive_core::EntryKind::Other(_) => 4,
        },
    }
}

/// Link target of a symlink/hard-link entry (NUL-terminated, valid
/// until the next call on this handle). NULL when the entry is not a
/// link or has no target.
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_arch_entry_link_target(
    handle: *mut ArchHandle,
    index: usize,
) -> *const c_char {
    if handle.is_null() {
        return std::ptr::null();
    }
    // SAFETY: handle came from ozip_arch_open and was not closed.
    let h = unsafe { &mut *handle };
    match h.entries.get(index) {
        Some(e) => match &e.kind {
            omnizip::archive_core::EntryKind::Symlink(t)
            | omnizip::archive_core::EntryKind::HardLink(t)
                if !t.is_empty() =>
            {
                h.last_link = CString::new(t.clone())
                    .unwrap_or_else(|_| CString::new("bad link target").expect("static"));
                h.last_link.as_ptr()
            }
            _ => std::ptr::null(),
        },
        None => std::ptr::null(),
    }
}

/// Raw format attributes bitmask, or -1 when absent.
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_arch_entry_attributes(
    handle: *const ArchHandle,
    index: usize,
) -> i64 {
    if handle.is_null() {
        return -1;
    }
    // SAFETY: handle from ozip_arch_open.
    (unsafe { &*handle })
        .entries
        .get(index)
        .and_then(|e| e.attributes)
        .map_or(-1, i64::from)
}

/// Optional entry-state flags: bit 0 = has_stream, bit 1 = is_empty,
/// bit 2 = is_anti. -1 when the format reports none of them.
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_arch_entry_flags(handle: *const ArchHandle, index: usize) -> i32 {
    if handle.is_null() {
        return -1;
    }
    // SAFETY: handle from ozip_arch_open.
    let Some(e) = (unsafe { &*handle }).entries.get(index) else {
        return -1;
    };
    if e.has_stream.is_none() && e.is_empty.is_none() && e.is_anti.is_none() {
        return -1;
    }
    let mut flags = 0;
    if e.has_stream == Some(true) {
        flags |= 1;
    }
    if e.is_empty == Some(true) {
        flags |= 2;
    }
    if e.is_anti == Some(true) {
        flags |= 4;
    }
    flags
}

/// Read one entry's uncompressed bytes; free the buffer with
/// [`ozip_free`]. NULL on error.
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_arch_read_entry(
    handle: *mut ArchHandle,
    index: usize,
    out_len: *mut usize,
) -> *mut u8 {
    #[allow(unsafe_code)]
    match unsafe { try_arch_read_entry(handle, index, out_len) } {
        Ok(ptr) => ptr,
        Err(()) => std::ptr::null_mut(),
    }
}

#[allow(unsafe_code)]
unsafe fn try_arch_read_entry(
    handle: *mut ArchHandle,
    index: usize,
    out_len: *mut usize,
) -> Result<*mut u8, ()> {
    if handle.is_null() || out_len.is_null() {
        set_last_error("arch read: null handle or out_len".into());
        return Err(());
    }
    // SAFETY: handle from ozip_arch_open.
    let h = unsafe { &mut *handle };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        h.reader.read_entry(index).map_err(|e| e.to_string())
    }));
    match result {
        Ok(Ok(out)) => {
            // SAFETY: caller-provided writable slot.
            unsafe { *out_len = out.len() };
            Ok(ozip_take(out))
        }
        Ok(Err(msg)) => {
            set_last_error(msg);
            Err(())
        }
        Err(_) => {
            set_last_error("entry read panicked".into());
            Err(())
        }
    }
}

/// Close an archive handle (freeing it). NULL is a no-op.
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_arch_close(handle: *mut ArchHandle) {
    if !handle.is_null() {
        // SAFETY: ownership transfers back exactly once.
        drop(unsafe { Box::from_raw(handle) });
    }
}

/// C layout for extraction-policy overrides on an [`ArchHandle`].
///
/// Optional limits are encoded as signed integers: a negative value
/// disables that limit, zero or positive sets it. The default policy
/// (used when this function is never called) enables every guard:
/// max 100,000 entries, 2 GiB per entry, 4 GiB total, ratio 1000:1
/// with a 1 MiB grace floor, duplicate and case-collision rejection,
/// traversal/absolute/symlink-escape rejection.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OzipExtractPolicy {
    /// Maximum entries; negative disables.
    pub max_entries: i64,
    /// Maximum total decompressed bytes; negative disables.
    pub max_total_size: i64,
    /// Maximum single-entry decompressed bytes; negative disables.
    pub max_entry_size: i64,
    /// Maximum compression ratio; negative disables.
    pub max_ratio: i64,
    /// Decompressed-byte grace floor below which the ratio is not enforced.
    pub ratio_grace_bytes: u64,
    /// Opt-out bitmask: 1 allow duplicate paths, 2 allow case
    /// collisions, 4 allow traversal, 8 allow absolute paths, 16 allow
    /// symlink escape.
    pub allow_flags: u32,
}

/// Opt-out flag bit: permit duplicate entry paths.
pub const OZIP_ALLOW_DUPLICATE_PATHS: u32 = 1;
/// Opt-out flag bit: permit case-insensitive path collisions.
pub const OZIP_ALLOW_CASE_COLLISIONS: u32 = 2;
/// Opt-out flag bit: permit `..` traversal in entry names.
pub const OZIP_ALLOW_TRAVERSAL: u32 = 4;
/// Opt-out flag bit: permit absolute entry names.
pub const OZIP_ALLOW_ABSOLUTE_PATHS: u32 = 8;
/// Opt-out flag bit: permit symlink targets outside the output tree.
pub const OZIP_ALLOW_SYMLINK_ESCAPE: u32 = 16;

const fn optional_limit(value: i64) -> Option<u64> {
    if value < 0 {
        None
    } else {
        Some(value as u64)
    }
}

/// Override the extraction security policy for this archive handle
/// (used by [`ozip_arch_extract_to`]). Returns 0 on success, -1 on a
/// NULL handle or NULL config.
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_arch_set_extract_policy(
    handle: *mut ArchHandle,
    config: *const OzipExtractPolicy,
) -> i32 {
    if handle.is_null() || config.is_null() {
        set_last_error("arch policy: null handle or config".into());
        return -1;
    }
    // SAFETY: caller provides a valid config pointer and live handle.
    let cfg = unsafe { *config };
    // SAFETY: handle came from ozip_arch_open and has not been closed.
    let h = unsafe { &mut *handle };
    let policy = &mut h.policy;
    policy.max_entry_count = optional_limit(cfg.max_entries);
    policy.max_total_size = optional_limit(cfg.max_total_size);
    policy.max_entry_size = optional_limit(cfg.max_entry_size);
    policy.max_ratio = optional_limit(cfg.max_ratio);
    policy.ratio_grace_bytes = cfg.ratio_grace_bytes;
    policy.allow_duplicate_paths = cfg.allow_flags & OZIP_ALLOW_DUPLICATE_PATHS != 0;
    policy.allow_case_collisions = cfg.allow_flags & OZIP_ALLOW_CASE_COLLISIONS != 0;
    policy.allow_traversal = cfg.allow_flags & OZIP_ALLOW_TRAVERSAL != 0;
    policy.allow_absolute_paths = cfg.allow_flags & OZIP_ALLOW_ABSOLUTE_PATHS != 0;
    policy.allow_symlink_escape = cfg.allow_flags & OZIP_ALLOW_SYMLINK_ESCAPE != 0;
    0
}

/// Extract every entry of the opened archive under `output_dir`
/// through the shared security boundary (path sanitization, symlink
/// guards, decompression budget). Returns 0 on success, -1 on error.
///
/// # Safety
///
/// `handle` must come from [`ozip_arch_open`] and not have been
/// closed; `output_dir` must be a readable NUL-terminated UTF-8 path.
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_arch_extract_to(
    handle: *mut ArchHandle,
    output_dir: *const c_char,
) -> i32 {
    #[allow(unsafe_code)]
    match unsafe { try_arch_extract_to(handle, output_dir) } {
        Ok(()) => 0,
        Err(()) => -1,
    }
}

#[allow(unsafe_code)]
unsafe fn try_arch_extract_to(
    handle: *mut ArchHandle,
    output_dir: *const c_char,
) -> Result<(), ()> {
    if handle.is_null() {
        set_last_error("arch extract: null handle".into());
        return Err(());
    }
    if output_dir.is_null() {
        set_last_error("arch extract: null output dir".into());
        return Err(());
    }
    // SAFETY: caller guarantees NUL termination.
    let Ok(dir) = (unsafe { std::ffi::CStr::from_ptr(output_dir) }).to_str() else {
        set_last_error("arch extract: output dir is not valid UTF-8".into());
        return Err(());
    };
    // SAFETY: handle came from ozip_arch_open and is live.
    let h = unsafe { &mut *handle };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let path = std::path::Path::new(dir);
        std::fs::create_dir_all(path)
            .map_err(|e| format!("arch extract: create dir {}: {e}", path.display()))?;
        let policy = h.policy.clone();
        h.reader
            .extract_to(path, &policy)
            .map_err(|e| e.to_string())
    }));
    match result {
        Ok(Ok(())) => Ok(()),
        Ok(Err(msg)) => {
            set_last_error(msg);
            Err(())
        }
        Err(_) => {
            set_last_error("arch extract panicked".into());
            Err(())
        }
    }
}

// ---- PAR2 recovery-set surface (`ozip_par2_*`) ----
//
// Handles mirror the XAR writer pattern: stage data, finish into
// files (paths returned NUL-separated), or iterate verification /
// repair results through getters.

/// An in-progress PAR2 recovery set: staged (name, data) pairs plus
/// creation options.
pub struct Par2WriteHandle {
    files: Vec<(String, Vec<u8>)>,
    block_size: u64,
    recovery_count: u32,
}

/// Create a PAR2 writer handle. Returns NULL only on panic.
///
/// # Safety
///
/// Free with EXACTLY ONE of [`ozip_par2_writer_finish_files`]
/// (consumes) or [`ozip_par2_writer_close`].
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_par2_writer_new(
    block_size: u64,
    recovery_count: u32,
) -> *mut Par2WriteHandle {
    let handle = std::panic::catch_unwind(|| Par2WriteHandle {
        files: Vec::new(),
        block_size,
        recovery_count,
    });
    match handle {
        Ok(h) => Box::into_raw(Box::new(h)),
        Err(_) => {
            set_last_error("par2 writer new panicked".into());
            std::ptr::null_mut()
        }
    }
}

/// Stage one file. `name` is the NUL-terminated in-set file name;
/// `data`/`data_len` is the file body. Returns 0 on success, -1 on
/// error.
///
/// # Safety
///
/// `handle` must come from [`ozip_par2_writer_new`] and be live;
/// `name` must be a readable NUL-terminated string; `data` must be
/// readable for `data_len` bytes (or NULL when 0).
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_par2_writer_add_file(
    handle: *mut Par2WriteHandle,
    name: *const c_char,
    data: *const u8,
    data_len: usize,
) -> i32 {
    #[allow(unsafe_code)]
    match unsafe { try_par2_writer_add_file(handle, name, data, data_len) } {
        Ok(()) => 0,
        Err(()) => -1,
    }
}

#[allow(unsafe_code)]
unsafe fn try_par2_writer_add_file(
    handle: *mut Par2WriteHandle,
    name: *const c_char,
    data: *const u8,
    data_len: usize,
) -> Result<(), ()> {
    if handle.is_null() {
        set_last_error("par2 writer: null handle".into());
        return Err(());
    }
    let Some(name) = (unsafe { par2_cstr(name, "entry name") }) else {
        return Err(());
    };
    let body = if data_len == 0 {
        &[][..]
    } else {
        if data.is_null() {
            set_last_error("par2 writer: null data pointer".into());
            return Err(());
        }
        // SAFETY: caller guarantees readability for data_len bytes.
        unsafe { std::slice::from_raw_parts(data, data_len) }
    };
    // SAFETY: handle came from ozip_par2_writer_new and is live.
    let h = unsafe { &mut *handle };
    h.files.push((name.to_string(), body.to_vec()));
    Ok(())
}

/// Serialize the recovery set to `base_path`.par2 and its
/// `.volXX+YY.par2` volumes, consuming the handle. Returns a
/// NUL-separated path list (free with [`ozip_free`]) and writes its
/// byte length to `out_len`; NULL on error.
///
/// # Safety
///
/// `handle` must come from [`ozip_par2_writer_new`] and be live;
/// `base_path` is a NUL-terminated UTF-8 stem without `.par2`;
/// `out_len` must be writable.
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_par2_writer_finish_files(
    handle: *mut Par2WriteHandle,
    base_path: *const c_char,
    out_len: *mut usize,
) -> *mut u8 {
    if handle.is_null() {
        set_last_error("par2 writer: null handle".into());
        return std::ptr::null_mut();
    }
    if out_len.is_null() {
        set_last_error("par2 writer: null out_len".into());
        // SAFETY: ownership transfers back exactly once.
        drop(unsafe { Box::from_raw(handle) });
        return std::ptr::null_mut();
    }
    if base_path.is_null() {
        set_last_error("par2 writer: null base path".into());
        // SAFETY: ownership transfers back exactly once.
        drop(unsafe { Box::from_raw(handle) });
        return std::ptr::null_mut();
    }
    // SAFETY: caller guarantees NUL termination; ownership moves in.
    let base = match (unsafe { std::ffi::CStr::from_ptr(base_path) }).to_str() {
        Ok(s) => s.to_string(),
        Err(_) => {
            set_last_error("par2 writer: base path is not valid UTF-8".into());
            // SAFETY: ownership transfers back exactly once.
            drop(unsafe { Box::from_raw(handle) });
            return std::ptr::null_mut();
        }
    };
    // SAFETY: ownership transfers back exactly once; consumed below.
    let h = unsafe { Box::from_raw(handle) };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if h.block_size == 0 || h.block_size % 4 != 0 {
            return Err("par2: block size must be positive and a multiple of 4".to_string());
        }
        let options = omnizip::par2::verify::CreateOptions {
            block_size: usize::try_from(h.block_size)
                .map_err(|_| "par2: block size too large".to_string())?,
            recovery_count: h.recovery_count,
            set_id: [0; 16],
        };
        let paths =
            omnizip::par2::verify::create_files(std::path::Path::new(&base), &h.files, &options)
                .map_err(|e| e.to_string())?;
        let mut joined = Vec::new();
        for (i, p) in paths.iter().enumerate() {
            if i > 0 {
                joined.push(0);
            }
            joined.extend_from_slice(p.to_string_lossy().as_bytes());
        }
        Ok::<Vec<u8>, String>(joined)
    }));
    match result {
        Ok(Ok(bytes)) => {
            // SAFETY: caller-provided writable slot.
            unsafe { *out_len = bytes.len() };
            ozip_take(bytes)
        }
        Ok(Err(msg)) => {
            set_last_error(msg);
            std::ptr::null_mut()
        }
        Err(_) => {
            set_last_error("par2 writer finish panicked".into());
            std::ptr::null_mut()
        }
    }
}

/// Abort a PAR2 writer without writing anything. NULL is a no-op.
///
/// # Safety
///
/// `handle` must come from [`ozip_par2_writer_new`] and not have
/// been finished (double-free guard).
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_par2_writer_close(handle: *mut Par2WriteHandle) {
    if !handle.is_null() {
        // SAFETY: ownership transfers back exactly once.
        drop(unsafe { Box::from_raw(handle) });
    }
}

/// An opened PAR2 verification report.
pub struct Par2VerifyHandle {
    report: omnizip::par2::verify::VerifyReport,
    last_name: CString,
}

/// Verify a PAR2 set on disk (`par2_path` is the `.par2` index or a
/// volume path). Returns NULL on error.
///
/// # Safety
///
/// `par2_path` must be a readable NUL-terminated UTF-8 path; free the
/// handle with [`ozip_par2_verify_close`].
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_par2_verify_open(par2_path: *const c_char) -> *mut Par2VerifyHandle {
    let Some(path) = (unsafe { par2_cstr(par2_path, "par2 path") }) else {
        return std::ptr::null_mut();
    };
    let result = std::panic::catch_unwind(|| {
        omnizip::par2::verify::verify_path(std::path::Path::new(path)).map_err(|e| e.to_string())
    });
    match result {
        Ok(Ok(report)) => Box::into_raw(Box::new(Par2VerifyHandle {
            report,
            last_name: CString::new("ok").expect("static"),
        })),
        Ok(Err(msg)) => {
            set_last_error(msg);
            std::ptr::null_mut()
        }
        Err(_) => {
            set_last_error("par2 verify panicked".into());
            std::ptr::null_mut()
        }
    }
}

/// Number of files in the set.
///
/// # Safety
/// `handle` must come from [`ozip_par2_verify_open`].
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_par2_verify_file_count(handle: *const Par2VerifyHandle) -> usize {
    if handle.is_null() {
        return 0;
    }
    // SAFETY: live handle.
    (unsafe { &*handle }).report.files.len()
}

/// File name at `index` (valid until the next call on this handle),
/// or NULL when out of range.
///
/// # Safety
/// `handle` must come from [`ozip_par2_verify_open`].
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_par2_verify_file_name(
    handle: *mut Par2VerifyHandle,
    index: usize,
) -> *const c_char {
    if handle.is_null() {
        return std::ptr::null();
    }
    // SAFETY: live handle.
    let h = unsafe { &mut *handle };
    match h.report.files.get(index) {
        Some(f) => {
            h.last_name = CString::new(f.name.clone())
                .unwrap_or_else(|_| CString::new("bad name").expect("static"));
            h.last_name.as_ptr()
        }
        None => std::ptr::null(),
    }
}

/// File size at `index` (0 out of range).
///
/// # Safety
/// `handle` must come from [`ozip_par2_verify_open`].
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_par2_verify_file_size(
    handle: *const Par2VerifyHandle,
    index: usize,
) -> u64 {
    if handle.is_null() {
        return 0;
    }
    // SAFETY: live handle.
    let h = unsafe { &*handle };
    h.report.set.files.get(index).map_or(0, |f| f.length)
}

/// File status: 0 == ok, 1 == missing, 2 == damaged, -1 out of range.
///
/// # Safety
/// `handle` must come from [`ozip_par2_verify_open`].
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_par2_verify_file_status(
    handle: *const Par2VerifyHandle,
    index: usize,
) -> i32 {
    if handle.is_null() {
        return -1;
    }
    // SAFETY: live handle.
    let h = unsafe { &*handle };
    match h.report.files.get(index).map(|f| &f.status) {
        Some(omnizip::par2::verify::FileStatus::Ok) => 0,
        Some(omnizip::par2::verify::FileStatus::Missing) => 1,
        Some(omnizip::par2::verify::FileStatus::Damaged(_)) => 2,
        None => -1,
    }
}

/// Number of damaged slices in file `index` (missing file counts all
/// its slices; whole-file hash mismatch reports every slice).
///
/// # Safety
/// `handle` must come from [`ozip_par2_verify_open`].
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_par2_verify_file_damaged_count(
    handle: *const Par2VerifyHandle,
    index: usize,
) -> usize {
    if handle.is_null() {
        return 0;
    }
    // SAFETY: live handle.
    let h = unsafe { &*handle };
    match h.report.files.get(index).map(|f| &f.status) {
        Some(omnizip::par2::verify::FileStatus::Ok) => 0,
        Some(omnizip::par2::verify::FileStatus::Missing) => {
            h.report.set.files.get(index).map_or(0, |f| f.slices.len())
        }
        Some(omnizip::par2::verify::FileStatus::Damaged(s)) => s.len(),
        None => 0,
    }
}

/// Hex MD5 field for file `index`; `which` 0 = file id, 1 = full
/// hash, 2 = 16 KiB hash. Valid until the next call on this handle.
///
/// # Safety
/// `handle` must come from [`ozip_par2_verify_open`].
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_par2_verify_file_hash(
    handle: *mut Par2VerifyHandle,
    index: usize,
    which: i32,
) -> *const c_char {
    if handle.is_null() {
        return std::ptr::null();
    }
    // SAFETY: live handle.
    let h = unsafe { &mut *handle };
    let Some(f) = h.report.set.files.get(index) else {
        return std::ptr::null();
    };
    let digest = match which {
        0 => f.file_id,
        1 => f.hash_full,
        2 => f.hash16k,
        _ => return std::ptr::null(),
    };
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    h.last_name = CString::new(hex).unwrap_or_else(|_| CString::new("").expect("static"));
    h.last_name.as_ptr()
}

/// Slice (data block) size from the Main packet.
///
/// # Safety
/// `handle` must come from [`ozip_par2_verify_open`].
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_par2_verify_block_size(handle: *const Par2VerifyHandle) -> u64 {
    if handle.is_null() {
        return 0;
    }
    // SAFETY: live handle.
    (unsafe { &*handle }).report.set.block_size
}

/// Total recoverable data blocks.
///
/// # Safety
/// `handle` must come from [`ozip_par2_verify_open`].
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_par2_verify_total_blocks(handle: *const Par2VerifyHandle) -> usize {
    if handle.is_null() {
        return 0;
    }
    // SAFETY: live handle.
    (unsafe { &*handle }).report.total_blocks
}

/// Available recovery blocks.
///
/// # Safety
/// `handle` must come from [`ozip_par2_verify_open`].
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_par2_verify_recovery_blocks(
    handle: *const Par2VerifyHandle,
) -> usize {
    if handle.is_null() {
        return 0;
    }
    // SAFETY: live handle.
    (unsafe { &*handle }).report.set.recovery.len()
}

/// Number of damaged/missing global data block indexes.
///
/// # Safety
/// `handle` must come from [`ozip_par2_verify_open`].
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_par2_verify_damaged_total(handle: *const Par2VerifyHandle) -> usize {
    if handle.is_null() {
        return 0;
    }
    // SAFETY: live handle.
    (unsafe { &*handle }).report.damaged_block_indices().len()
}

/// One damaged global data block index (0 out of range).
///
/// # Safety
/// `handle` must come from [`ozip_par2_verify_open`].
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_par2_verify_damaged_block(
    handle: *const Par2VerifyHandle,
    index: usize,
) -> u64 {
    if handle.is_null() {
        return 0;
    }
    // SAFETY: live handle.
    (unsafe { &*handle })
        .report
        .damaged_block_indices()
        .get(index)
        .map_or(0, |i| *i as u64)
}

/// Recovery block exponent at `index` (0 out of range).
///
/// # Safety
/// `handle` must come from [`ozip_par2_verify_open`].
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_par2_verify_recovery_exponent(
    handle: *const Par2VerifyHandle,
    index: usize,
) -> u32 {
    if handle.is_null() {
        return 0;
    }
    // SAFETY: live handle.
    (unsafe { &*handle })
        .report
        .set
        .recovery
        .get(index)
        .map_or(0, |(e, _)| *e)
}

/// Copy one recovery block's bytes (free with [`ozip_free`]); NULL on
/// error/out of range.
///
/// # Safety
/// `handle` must come from [`ozip_par2_verify_open`]; `out_len`
/// writable; returned buffer freed with [`ozip_free`].
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_par2_verify_recovery_data(
    handle: *const Par2VerifyHandle,
    index: usize,
    out_len: *mut usize,
) -> *mut u8 {
    if handle.is_null() || out_len.is_null() {
        set_last_error("par2 verify: null handle or out_len".into());
        return std::ptr::null_mut();
    }
    // SAFETY: live handle.
    let h = unsafe { &*handle };
    match h.report.set.recovery.get(index) {
        Some((_, data)) => {
            let bytes = data.clone();
            // SAFETY: writable out_len.
            unsafe { *out_len = bytes.len() };
            ozip_take(bytes)
        }
        None => {
            set_last_error("par2 verify: recovery block out of range".into());
            std::ptr::null_mut()
        }
    }
}

/// 1 when damage is within the recovery budget, else 0.
///
/// # Safety
/// `handle` must come from [`ozip_par2_verify_open`].
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_par2_verify_repairable(handle: *const Par2VerifyHandle) -> i32 {
    if handle.is_null() {
        return 0;
    }
    i32::from((unsafe { &*handle }).report.repairable)
}

/// 1 when every file is intact, else 0.
///
/// # Safety
/// `handle` must come from [`ozip_par2_verify_open`].
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_par2_verify_all_ok(handle: *const Par2VerifyHandle) -> i32 {
    if handle.is_null() {
        return 1;
    }
    i32::from((unsafe { &*handle }).report.all_ok())
}

/// Close a verification handle.
///
/// # Safety
/// `handle` must come from [`ozip_par2_verify_open`] and not be
/// used afterwards. NULL is a no-op.
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_par2_verify_close(handle: *mut Par2VerifyHandle) {
    if !handle.is_null() {
        // SAFETY: ownership transfers back exactly once.
        drop(unsafe { Box::from_raw(handle) });
    }
}

/// An opened PAR2 repair result.
pub struct Par2RepairHandle {
    success: bool,
    recovered: Vec<String>,
    recovered_blocks: usize,
    unrecoverable: Vec<String>,
    error: Option<String>,
    last_name: CString,
}

/// Repair a PAR2 set on disk, writing recovered files to
/// `output_dir` (NULL = same directory as the PAR2 index). Returns
/// NULL only on panic.
///
/// # Safety
/// Both paths are readable NUL-terminated UTF-8 strings (output_dir
/// NULL allowed); free with [`ozip_par2_repair_close`].
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_par2_repair_run(
    par2_path: *const c_char,
    output_dir: *const c_char,
) -> *mut Par2RepairHandle {
    let Some(path) = (unsafe { par2_cstr(par2_path, "par2 path") }) else {
        return std::ptr::null_mut();
    };
    let out_dir = if output_dir.is_null() {
        None
    } else {
        match unsafe { std::ffi::CStr::from_ptr(output_dir) }.to_str() {
            Ok(s) => Some(s.to_string()),
            Err(_) => {
                set_last_error("par2 repair: output dir is not valid UTF-8".into());
                return std::ptr::null_mut();
            }
        }
    };
    let result = std::panic::catch_unwind(|| {
        let p = std::path::Path::new(path);
        let out = out_dir.as_deref().map(std::path::Path::new);
        match omnizip::par2::verify::repair_path(p, out) {
            Ok(report) => Par2RepairHandle {
                success: true,
                recovered: report.recovered_files,
                recovered_blocks: report.recovered_blocks,
                unrecoverable: Vec::new(),
                error: None,
                last_name: CString::new("ok").expect("static"),
            },
            Err(e) => {
                let raw = e.to_string();
                let friendly = if raw.contains("slices damaged")
                    || raw.contains("not enough")
                    || raw.contains("independent")
                    || raw.contains("singular")
                {
                    "Insufficient recovery blocks to repair damage".to_string()
                } else {
                    raw
                };
                let unrecoverable = omnizip::par2::verify::verify_path(p)
                    .map(|r| {
                        r.files
                            .into_iter()
                            .filter(|f| !matches!(f.status, omnizip::par2::verify::FileStatus::Ok))
                            .map(|f| f.name)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                Par2RepairHandle {
                    success: false,
                    recovered: Vec::new(),
                    recovered_blocks: 0,
                    unrecoverable,
                    error: Some(friendly),
                    last_name: CString::new("error").expect("static"),
                }
            }
        }
    });
    match result {
        Ok(h) => Box::into_raw(Box::new(h)),
        Err(_) => {
            set_last_error("par2 repair panicked".into());
            std::ptr::null_mut()
        }
    }
}

/// 1 when repair succeeded, else 0.
///
/// # Safety
/// `handle` must come from [`ozip_par2_repair_run`].
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_par2_repair_success(handle: *const Par2RepairHandle) -> i32 {
    if handle.is_null() {
        return 0;
    }
    i32::from((unsafe { &*handle }).success)
}

/// Error text for a failed repair (empty string on success); valid
/// until the next call on this handle.
///
/// # Safety
/// `handle` must come from [`ozip_par2_repair_run`].
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_par2_repair_error(handle: *mut Par2RepairHandle) -> *const c_char {
    if handle.is_null() {
        return std::ptr::null();
    }
    // SAFETY: live handle.
    let h = unsafe { &mut *handle };
    h.last_name = CString::new(h.error.clone().unwrap_or_default())
        .unwrap_or_else(|_| CString::new("error").expect("static"));
    h.last_name.as_ptr()
}

/// Number of recovered files.
///
/// # Safety
/// `handle` must come from [`ozip_par2_repair_run`].
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_par2_repair_recovered_count(
    handle: *const Par2RepairHandle,
) -> usize {
    if handle.is_null() {
        return 0;
    }
    (unsafe { &*handle }).recovered.len()
}

/// Name of recovered file `index` (valid until next call on this
/// handle), or NULL.
///
/// # Safety
/// `handle` must come from [`ozip_par2_repair_run`].
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_par2_repair_recovered_name(
    handle: *mut Par2RepairHandle,
    index: usize,
) -> *const c_char {
    if handle.is_null() {
        return std::ptr::null();
    }
    // SAFETY: live handle.
    let h = unsafe { &mut *handle };
    match h.recovered.get(index) {
        Some(name) => {
            h.last_name = CString::new(name.clone())
                .unwrap_or_else(|_| CString::new("bad name").expect("static"));
            h.last_name.as_ptr()
        }
        None => std::ptr::null(),
    }
}

/// Number of recovered blocks.
///
/// # Safety
/// `handle` must come from [`ozip_par2_repair_run`].
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_par2_repair_recovered_blocks(
    handle: *const Par2RepairHandle,
) -> usize {
    if handle.is_null() {
        return 0;
    }
    (unsafe { &*handle }).recovered_blocks
}

/// Number of unrecoverable files on failure.
///
/// # Safety
/// `handle` must come from [`ozip_par2_repair_run`].
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_par2_repair_unrecoverable_count(
    handle: *const Par2RepairHandle,
) -> usize {
    if handle.is_null() {
        return 0;
    }
    (unsafe { &*handle }).unrecoverable.len()
}

/// Name of unrecoverable file `index`, or NULL.
///
/// # Safety
/// `handle` must come from [`ozip_par2_repair_run`].
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_par2_repair_unrecoverable_name(
    handle: *mut Par2RepairHandle,
    index: usize,
) -> *const c_char {
    if handle.is_null() {
        return std::ptr::null();
    }
    // SAFETY: live handle.
    let h = unsafe { &mut *handle };
    match h.unrecoverable.get(index) {
        Some(name) => {
            h.last_name = CString::new(name.clone())
                .unwrap_or_else(|_| CString::new("bad name").expect("static"));
            h.last_name.as_ptr()
        }
        None => std::ptr::null(),
    }
}

/// Close a repair handle.
///
/// # Safety
/// `handle` must come from [`ozip_par2_repair_run`]; NULL is a no-op.
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_par2_repair_close(handle: *mut Par2RepairHandle) {
    if !handle.is_null() {
        // SAFETY: ownership transfers back exactly once.
        drop(unsafe { Box::from_raw(handle) });
    }
}

#[allow(unsafe_code)]
unsafe fn par2_cstr<'a>(ptr: *const c_char, what: &str) -> Option<&'a str> {
    if ptr.is_null() {
        set_last_error(format!("par2: null {what}"));
        return None;
    }
    // SAFETY: caller guarantees NUL termination.
    match unsafe { std::ffi::CStr::from_ptr(ptr) }.to_str() {
        Ok(s) => Some(s),
        Err(_) => {
            set_last_error(format!("par2: {what} is not valid UTF-8"));
            None
        }
    }
}

// ---- RAR4 writer surface (`ozip_rar4_writer_*`) ----

/// An in-progress RAR4 STORE archive.
pub struct Rar4WriteHandle {
    writer: omnizip::rar::rar3_writer::Rar4Writer,
    options: omnizip::archive_core::WriteOptions,
}

/// Create a RAR4 STORE writer handle. Returns NULL only on panic.
///
/// # Safety
/// Free with EXACTLY ONE of [`ozip_rar4_writer_finish`] (consumes) or
/// [`ozip_rar4_writer_close`].
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_rar4_writer_new() -> *mut Rar4WriteHandle {
    let handle = std::panic::catch_unwind(|| Rar4WriteHandle {
        writer: omnizip::rar::rar3_writer::Rar4Writer::new(),
        options: omnizip::archive_core::WriteOptions::deterministic(),
    });
    match handle {
        Ok(h) => Box::into_raw(Box::new(h)),
        Err(_) => {
            set_last_error("rar4 writer new panicked".into());
            std::ptr::null_mut()
        }
    }
}

/// Stage one regular file with its mtime (unix seconds) and Unix
/// permission mode. Returns 0 on success, -1 on error.
///
/// # Safety
/// `handle` from [`ozip_rar4_writer_new`], live; `name` NUL-terminated
/// UTF-8; `data` readable for `data_len` bytes (or NULL when 0).
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_rar4_writer_add_file(
    handle: *mut Rar4WriteHandle,
    name: *const c_char,
    data: *const u8,
    data_len: usize,
    mtime: u64,
    mode: u32,
) -> i32 {
    #[allow(unsafe_code)]
    match unsafe { try_rar4_writer_add(handle, name, data, data_len, mtime, mode, false) } {
        Ok(()) => 0,
        Err(()) => -1,
    }
}

/// Stage one directory entry. Same contract as
/// [`ozip_rar4_writer_add_file`] minus `data`.
///
/// # Safety
/// Same as [`ozip_rar4_writer_add_file`].
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_rar4_writer_add_directory(
    handle: *mut Rar4WriteHandle,
    name: *const c_char,
    mtime: u64,
    mode: u32,
) -> i32 {
    #[allow(unsafe_code)]
    match unsafe { try_rar4_writer_add(handle, name, std::ptr::null(), 0, mtime, mode, true) } {
        Ok(()) => 0,
        Err(()) => -1,
    }
}

#[allow(unsafe_code)]
#[allow(clippy::too_many_arguments)]
unsafe fn try_rar4_writer_add(
    handle: *mut Rar4WriteHandle,
    name: *const c_char,
    data: *const u8,
    data_len: usize,
    mtime: u64,
    mode: u32,
    is_dir: bool,
) -> Result<(), ()> {
    if handle.is_null() {
        set_last_error("rar4 writer: null handle".into());
        return Err(());
    }
    if name.is_null() {
        set_last_error("rar4 writer: null entry name".into());
        return Err(());
    }
    // SAFETY: caller guarantees NUL termination and UTF-8.
    let name = match (unsafe { std::ffi::CStr::from_ptr(name) }).to_str() {
        Ok(s) => s,
        Err(_) => {
            set_last_error("rar4 writer: entry name is not valid UTF-8".into());
            return Err(());
        }
    };
    let body = if data_len == 0 || data.is_null() {
        &[][..]
    } else {
        // SAFETY: caller guarantees readability for data_len bytes.
        unsafe { std::slice::from_raw_parts(data, data_len) }
    };
    // SAFETY: live handle from ozip_rar4_writer_new.
    let h = unsafe { &mut *handle };
    let mut entry = if is_dir {
        omnizip::archive_core::NewEntry::directory(name, &h.options)
    } else {
        omnizip::archive_core::NewEntry::file(name, &h.options)
    };
    entry.mtime = mtime;
    entry.mode = mode & 0o7777;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if is_dir {
            h.writer.add_directory(&entry, &h.options)
        } else {
            h.writer.add_file(&entry, body, &h.options)
        }
    }));
    match result {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => {
            set_last_error(e.to_string());
            Err(())
        }
        Err(_) => {
            set_last_error("rar4 writer add panicked".into());
            Err(())
        }
    }
}

/// Serialize a RAR4 archive, consuming the handle. Returns NULL on
/// error. Free the returned buffer with [`ozip_free`].
///
/// # Safety
/// `handle` from [`ozip_rar4_writer_new`], live; `out_len` writable.
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_rar4_writer_finish(
    handle: *mut Rar4WriteHandle,
    out_len: *mut usize,
) -> *mut u8 {
    if handle.is_null() || out_len.is_null() {
        set_last_error("rar4 writer finish: null handle or out_len".into());
        if !handle.is_null() {
            // SAFETY: ownership transfers back exactly once.
            drop(unsafe { Box::from_raw(handle) });
        }
        return std::ptr::null_mut();
    }
    // SAFETY: ownership moves into the Box.
    let mut h = unsafe { Box::from_raw(handle) };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        h.writer.finish_bytes(&h.options)
    }));
    match result {
        Ok(Ok(bytes)) => {
            // SAFETY: writable out_len.
            unsafe { *out_len = bytes.len() };
            ozip_take(bytes)
        }
        Ok(Err(e)) => {
            set_last_error(e.to_string());
            std::ptr::null_mut()
        }
        Err(_) => {
            set_last_error("rar4 writer finish panicked".into());
            std::ptr::null_mut()
        }
    }
}

/// Close a RAR4 writer without producing bytes. NULL is a no-op.
///
/// # Safety
/// `handle` from [`ozip_rar4_writer_new`], not already finished.
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_rar4_writer_close(handle: *mut Rar4WriteHandle) {
    if !handle.is_null() {
        // SAFETY: ownership transfers back exactly once.
        drop(unsafe { Box::from_raw(handle) });
    }
}

// ---- RAR5 writer surface (`ozip_rar5_writer_*`) ----

/// An in-progress RAR5 archive: the Rust writer plus deterministic
/// write options.
pub struct Rar5WriteHandle {
    writer: omnizip::rar::rar5::Rar5Writer,
    options: omnizip::archive_core::WriteOptions,
}

/// Create a RAR5 writer handle. `include_mtime`/`include_crc32` are
/// 0/1 flags matching the Ruby writer options; `password` is a
/// NUL-terminated UTF-8 string or NULL; `kdf_count` is log2 of the
/// PBKDF2 iteration count. Returns NULL on error.
///
/// # Safety
/// `password` must be NULL or a readable NUL-terminated string. Free
/// with EXACTLY ONE of [`ozip_rar5_writer_finish`] /
/// [`ozip_rar5_writer_finish_volumes_files`] (consume) or
/// [`ozip_rar5_writer_close`].
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_rar5_writer_new(
    include_mtime: u32,
    include_crc32: u32,
    password: *const c_char,
    kdf_count: u32,
) -> *mut Rar5WriteHandle {
    let password = if password.is_null() {
        None
    } else {
        // SAFETY: caller guarantees NUL termination.
        match unsafe { std::ffi::CStr::from_ptr(password) }.to_str() {
            Ok(s) if !s.is_empty() => Some(s.to_string()),
            Ok(_) => None,
            Err(_) => {
                set_last_error("rar5 writer: password is not valid UTF-8".into());
                return std::ptr::null_mut();
            }
        }
    };
    if kdf_count > 24 {
        set_last_error("rar5 writer: kdf_count out of range".into());
        return std::ptr::null_mut();
    }
    let result = std::panic::catch_unwind(|| {
        let mut writer = omnizip::rar::rar5::Rar5Writer::new()
            .with_include_mtime(include_mtime != 0)
            .with_include_crc32(include_crc32 != 0);
        if let Some(pw) = password {
            writer = writer.with_password(&pw).with_kdf_count(kdf_count as u8);
        }
        Rar5WriteHandle {
            writer,
            options: omnizip::archive_core::WriteOptions::deterministic(),
        }
    });
    match result {
        Ok(h) => Box::into_raw(Box::new(h)),
        Err(_) => {
            set_last_error("rar5 writer new panicked".into());
            std::ptr::null_mut()
        }
    }
}

/// Stage one regular file with its mtime (unix seconds) and Unix
/// permission mode. Returns 0 on success, -1 on error.
///
/// # Safety
/// `handle` from [`ozip_rar5_writer_new`], live; `name` NUL-terminated
/// UTF-8; `data` readable for `data_len` bytes (or NULL when 0).
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_rar5_writer_add_file(
    handle: *mut Rar5WriteHandle,
    name: *const c_char,
    data: *const u8,
    data_len: usize,
    mtime: u64,
    mode: u32,
) -> i32 {
    #[allow(unsafe_code)]
    match unsafe { try_rar5_writer_add(handle, name, data, data_len, mtime, mode, false) } {
        Ok(()) => 0,
        Err(()) => -1,
    }
}

/// Stage one directory entry. Same contract as
/// [`ozip_rar5_writer_add_file`] minus `data`.
///
/// # Safety
/// Same as [`ozip_rar5_writer_add_file`] (data ignored).
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_rar5_writer_add_directory(
    handle: *mut Rar5WriteHandle,
    name: *const c_char,
    mtime: u64,
    mode: u32,
) -> i32 {
    #[allow(unsafe_code)]
    match unsafe { try_rar5_writer_add(handle, name, std::ptr::null(), 0, mtime, mode, true) } {
        Ok(()) => 0,
        Err(()) => -1,
    }
}

#[allow(unsafe_code)]
#[allow(clippy::too_many_arguments)]
unsafe fn try_rar5_writer_add(
    handle: *mut Rar5WriteHandle,
    name: *const c_char,
    data: *const u8,
    data_len: usize,
    mtime: u64,
    mode: u32,
    is_dir: bool,
) -> Result<(), ()> {
    if handle.is_null() {
        set_last_error("rar5 writer: null handle".into());
        return Err(());
    }
    if name.is_null() {
        set_last_error("rar5 writer: null entry name".into());
        return Err(());
    }
    // SAFETY: caller guarantees NUL termination and UTF-8.
    let name = match (unsafe { std::ffi::CStr::from_ptr(name) }).to_str() {
        Ok(s) => s,
        Err(_) => {
            set_last_error("rar5 writer: entry name is not valid UTF-8".into());
            return Err(());
        }
    };
    let body = if data_len == 0 || data.is_null() {
        &[][..]
    } else {
        // SAFETY: caller guarantees readability for data_len bytes.
        unsafe { std::slice::from_raw_parts(data, data_len) }
    };
    // SAFETY: live handle from ozip_rar5_writer_new.
    let h = unsafe { &mut *handle };
    let mut entry = if is_dir {
        omnizip::archive_core::NewEntry::directory(name, &h.options)
    } else {
        omnizip::archive_core::NewEntry::file(name, &h.options)
    };
    entry.mtime = mtime;
    entry.mode = mode & 0o7777;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if is_dir {
            h.writer.add_directory(&entry, &h.options)
        } else {
            h.writer.add_file(&entry, body, &h.options)
        }
    }));
    match result {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => {
            set_last_error(e.to_string());
            Err(())
        }
        Err(_) => {
            set_last_error("rar5 writer add panicked".into());
            Err(())
        }
    }
}

/// Serialize a single archive, consuming the handle. Returns NULL on
/// error. Free the returned buffer with [`ozip_free`].
///
/// # Safety
/// `handle` from [`ozip_rar5_writer_new`], live; `out_len` writable.
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_rar5_writer_finish(
    handle: *mut Rar5WriteHandle,
    out_len: *mut usize,
) -> *mut u8 {
    if handle.is_null() || out_len.is_null() {
        set_last_error("rar5 writer finish: null handle or out_len".into());
        if !handle.is_null() {
            // SAFETY: ownership transfers back exactly once.
            drop(unsafe { Box::from_raw(handle) });
        }
        return std::ptr::null_mut();
    }
    // SAFETY: ownership moves into the Box.
    let mut h = unsafe { Box::from_raw(handle) };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        h.writer.finish_bytes(&h.options)
    }));
    match result {
        Ok(Ok(bytes)) => {
            // SAFETY: writable out_len.
            unsafe { *out_len = bytes.len() };
            ozip_take(bytes)
        }
        Ok(Err(e)) => {
            set_last_error(e.to_string());
            std::ptr::null_mut()
        }
        Err(_) => {
            set_last_error("rar5 writer finish panicked".into());
            std::ptr::null_mut()
        }
    }
}

/// Write a multi-volume set to disk, consuming the handle. Returns a
/// NUL-separated path list (free with [`ozip_free`]) and writes its
/// byte length to `out_len`; NULL on error.
///
/// # Safety
/// `handle` live; `base_path`/`naming` NUL-terminated UTF-8;
/// `out_len` writable.
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_rar5_writer_finish_volumes_files(
    handle: *mut Rar5WriteHandle,
    base_path: *const c_char,
    max_volume_size: u64,
    naming: *const c_char,
    out_len: *mut usize,
) -> *mut u8 {
    if handle.is_null() || out_len.is_null() || base_path.is_null() || naming.is_null() {
        set_last_error("rar5 writer volumes: null argument".into());
        if !handle.is_null() {
            // SAFETY: ownership transfers back exactly once.
            drop(unsafe { Box::from_raw(handle) });
        }
        return std::ptr::null_mut();
    }
    // SAFETY: caller guarantees NUL-terminated UTF-8.
    let base = match (unsafe { std::ffi::CStr::from_ptr(base_path) }).to_str() {
        Ok(s) => s.to_string(),
        Err(_) => {
            set_last_error("rar5 writer volumes: base path is not valid UTF-8".into());
            // SAFETY: ownership transfers back exactly once.
            drop(unsafe { Box::from_raw(handle) });
            return std::ptr::null_mut();
        }
    };
    // SAFETY: caller guarantees NUL-terminated UTF-8.
    let naming = match (unsafe { std::ffi::CStr::from_ptr(naming) }).to_str() {
        Ok(s) => s.to_string(),
        Err(_) => {
            set_last_error("rar5 writer volumes: naming is not valid UTF-8".into());
            // SAFETY: ownership transfers back exactly once.
            drop(unsafe { Box::from_raw(handle) });
            return std::ptr::null_mut();
        }
    };
    // SAFETY: ownership moves into the Box.
    let mut h = unsafe { Box::from_raw(handle) };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let size = usize::try_from(max_volume_size)
            .map_err(|_| "rar5: volume size too large".to_string())?;
        let paths = h
            .writer
            .write_volumes(std::path::Path::new(&base), &h.options, size, &naming)
            .map_err(|e| e.to_string())?;
        let mut joined = Vec::new();
        for (i, p) in paths.iter().enumerate() {
            if i > 0 {
                joined.push(0);
            }
            joined.extend_from_slice(p.to_string_lossy().as_bytes());
        }
        Ok::<Vec<u8>, String>(joined)
    }));
    match result {
        Ok(Ok(bytes)) => {
            // SAFETY: writable out_len.
            unsafe { *out_len = bytes.len() };
            ozip_take(bytes)
        }
        Ok(Err(msg)) => {
            set_last_error(msg);
            std::ptr::null_mut()
        }
        Err(_) => {
            set_last_error("rar5 writer volumes panicked".into());
            std::ptr::null_mut()
        }
    }
}

/// Close a RAR5 writer without producing bytes. NULL is a no-op.
///
/// # Safety
/// `handle` from [`ozip_rar5_writer_new`], not already finished;
/// NULL is a no-op.
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_rar5_writer_close(handle: *mut Rar5WriteHandle) {
    if !handle.is_null() {
        // SAFETY: ownership transfers back exactly once.
        drop(unsafe { Box::from_raw(handle) });
    }
}

// ---- MSI install-level surface (`ozip_msi_*`) ----
//
// The whole-archive surface above lists an MSI's OLE *streams*; this
// surface lists the installer's *files* — File-table entries resolved
// through the Directory/Component tables to their install paths — and
// extracts them from the embedded/external cabinets. This is the
// engine behind the Ruby `Formats::Msi` reader's tier.

/// An opened MSI: the parsed database plus its resolved install
/// entries.
pub struct MsiHandle {
    reader: omnizip::ole::msi::MsiReader,
    entries: Vec<omnizip::ole::msi::MsiFileEntry>,
    last_path: CString,
}

/// Open an MSI from raw bytes. Returns NULL on error
/// ([`ozip_last_error`]). Free with [`ozip_msi_close`].
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_msi_open(data: *const u8, len: usize) -> *mut MsiHandle {
    if data.is_null() {
        set_last_error("msi data pointer is null".into());
        return std::ptr::null_mut();
    }
    // SAFETY: caller guarantees readability for `len` bytes.
    let bytes = unsafe { std::slice::from_raw_parts(data, len) };
    let result = std::panic::catch_unwind(|| {
        let reader = omnizip::ole::msi::MsiReader::from_bytes(bytes)
            .map_err(|e| format!("msi open: {e}"))?;
        let entries = reader.install_entries();
        Ok::<_, String>(MsiHandle {
            reader,
            entries,
            last_path: CString::new("ok").expect("static"),
        })
    });
    match result {
        Ok(Ok(h)) => Box::into_raw(Box::new(h)),
        Ok(Err(msg)) => {
            set_last_error(msg);
            std::ptr::null_mut()
        }
        Err(_) => {
            set_last_error("msi open panicked".into());
            std::ptr::null_mut()
        }
    }
}

/// Number of install entries (File-table rows). 0 on NULL handle.
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_msi_count(handle: *const MsiHandle) -> usize {
    if handle.is_null() {
        return 0;
    }
    // SAFETY: handle came from ozip_msi_open and was not closed.
    (unsafe { &*handle }).entries.len()
}

/// Install path of entry `index` (NUL-terminated, valid until the next
/// call on this handle). NULL on out-of-range index.
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_msi_entry_path(
    handle: *mut MsiHandle,
    index: usize,
) -> *const c_char {
    if handle.is_null() {
        return std::ptr::null();
    }
    // SAFETY: handle came from ozip_msi_open and was not closed.
    let h = unsafe { &mut *handle };
    match h.entries.get(index) {
        Some(e) => {
            h.last_path = CString::new(e.path.clone())
                .unwrap_or_else(|_| CString::new("bad path").expect("static"));
            h.last_path.as_ptr()
        }
        None => std::ptr::null(),
    }
}

/// Install size of entry `index` (File.FileSize). 0 on out-of-range.
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_msi_entry_size(handle: *const MsiHandle, index: usize) -> u64 {
    if handle.is_null() {
        return 0;
    }
    // SAFETY: handle from ozip_msi_open.
    (unsafe { &*handle })
        .entries
        .get(index)
        .map(|e| e.size)
        .unwrap_or(0)
}

/// Extract every file from the Media cabinets into `output_dir`, at
/// the resolved install paths. `msi_path` (nullable) locates EXTERNAL
/// cabinets next to the MSI; embedded-only packages pass NULL.
/// Returns the number of files written, or -1 on error
/// ([`ozip_last_error`]).
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_msi_extract_to_dir(
    handle: *const MsiHandle,
    output_dir: *const c_char,
    msi_path: *const c_char,
) -> isize {
    if handle.is_null() || output_dir.is_null() {
        set_last_error("msi extract: null handle or output dir".into());
        return -1;
    }
    // SAFETY: handle from ozip_msi_open; CStr pointers are NUL-
    // terminated per the documented contract.
    let result = unsafe {
        let h = &*handle;
        let dir = std::ffi::CStr::from_ptr(output_dir)
            .to_string_lossy()
            .into_owned();
        let msi = if msi_path.is_null() {
            String::new()
        } else {
            std::ffi::CStr::from_ptr(msi_path)
                .to_string_lossy()
                .into_owned()
        };
        h.reader
            .extract(std::path::Path::new(&msi), std::path::Path::new(&dir))
            .map(|written| written.len())
            .map_err(|e| format!("msi extract: {e}"))
    };
    match result {
        Ok(count) => isize::try_from(count).unwrap_or(isize::MAX),
        Err(msg) => {
            set_last_error(msg);
            -1
        }
    }
}

/// Close an MSI handle (freeing it). NULL is a no-op.
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_msi_close(handle: *mut MsiHandle) {
    if !handle.is_null() {
        // SAFETY: ownership transfers back exactly once.
        drop(unsafe { Box::from_raw(handle) });
    }
}

// ---- XAR archive creation (store-only .pkg support) ----
//
// An opaque writer handle, mirroring the read-side ArchHandle: create,
// stage entries, finish into a Rust-allocated buffer. The
// `store_only` flag is the whole reason this surface exists — macOS
// `.pkg` installers require their top-level XAR entries stored
// (`application/octet-stream`) rather than zlib-compressed. The flag
// defaults to 0 in every caller, so building a compressed XAR through
// the FFI keeps working; the gem only takes this path when the user
// asked for STORE.

/// An in-progress XAR archive: staged entries plus the deterministic
/// write options shared by every entry.
pub struct XarWriteHandle {
    writer: omnizip::xar::writer::XarWriter,
    options: omnizip::archive_core::WriteOptions,
}

/// Create a XAR writer. `store_only != 0` stores every entry verbatim
/// (`application/octet-stream`); `0` keeps the default zlib heap
/// compression. Returns NULL only on panic (see [`ozip_last_error`]).
/// Free with EXACTLY ONE of [`ozip_xar_writer_finish`] (consumes) or
/// [`ozip_xar_writer_close`].
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_xar_writer_new(store_only: u32) -> *mut XarWriteHandle {
    let handle = std::panic::catch_unwind(|| XarWriteHandle {
        writer: omnizip::xar::writer::XarWriter::new().with_store_only(store_only != 0),
        options: omnizip::archive_core::WriteOptions::deterministic(),
    });
    match handle {
        Ok(h) => Box::into_raw(Box::new(h)),
        Err(_) => {
            set_last_error("xar writer new panicked".into());
            std::ptr::null_mut()
        }
    }
}

/// Stage one regular file. `name` is a NUL-terminated UTF-8 path;
/// `data`/`data_len` is the plain body. Returns 0 on success, -1 on
/// error (see [`ozip_last_error`]).
///
/// # Safety
///
/// `handle` must come from [`ozip_xar_writer_new`] and must not have
/// been finished or closed; `name` must be a readable NUL-terminated
/// string; `data` must be readable for `data_len` bytes (or NULL when
/// `data_len` is 0).
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_xar_writer_add_file(
    handle: *mut XarWriteHandle,
    name: *const c_char,
    data: *const u8,
    data_len: usize,
) -> i32 {
    #[allow(unsafe_code)]
    match unsafe { try_xar_writer_add_file(handle, name, data, data_len) } {
        Ok(()) => 0,
        Err(()) => -1,
    }
}

#[allow(unsafe_code)]
unsafe fn try_xar_writer_add_file(
    handle: *mut XarWriteHandle,
    name: *const c_char,
    data: *const u8,
    data_len: usize,
) -> Result<(), ()> {
    if handle.is_null() {
        set_last_error("xar writer: null handle".into());
        return Err(());
    }
    let Some(name) = (unsafe { cstr_utf8(name, "entry name") }) else {
        return Err(());
    };
    let body = if data_len == 0 {
        &[][..]
    } else {
        if data.is_null() {
            set_last_error("xar writer: null data pointer".into());
            return Err(());
        }
        // SAFETY: caller guarantees readability for data_len bytes.
        unsafe { std::slice::from_raw_parts(data, data_len) }
    };
    // SAFETY: handle came from ozip_xar_writer_new and is not finished.
    let h = unsafe { &mut *handle };
    let entry = omnizip::archive_core::NewEntry::file(name, &h.options);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        h.writer.add_file(&entry, body, &h.options)
    }));
    match result {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => {
            set_last_error(e.to_string());
            Err(())
        }
        Err(_) => {
            set_last_error("xar writer add_file panicked".into());
            Err(())
        }
    }
}

/// Stage one directory. Same contract as [`ozip_xar_writer_add_file`].
///
/// # Safety
///
/// Same as [`ozip_xar_writer_add_file`], minus `data`.
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_xar_writer_add_directory(
    handle: *mut XarWriteHandle,
    name: *const c_char,
) -> i32 {
    #[allow(unsafe_code)]
    match unsafe { try_xar_writer_add_directory(handle, name) } {
        Ok(()) => 0,
        Err(()) => -1,
    }
}

#[allow(unsafe_code)]
unsafe fn try_xar_writer_add_directory(
    handle: *mut XarWriteHandle,
    name: *const c_char,
) -> Result<(), ()> {
    if handle.is_null() {
        set_last_error("xar writer: null handle".into());
        return Err(());
    }
    let Some(name) = (unsafe { cstr_utf8(name, "directory name") }) else {
        return Err(());
    };
    // SAFETY: handle came from ozip_xar_writer_new and is not finished.
    let h = unsafe { &mut *handle };
    let entry = omnizip::archive_core::NewEntry::directory(name, &h.options);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        h.writer.add_directory(&entry, &h.options)
    }));
    match result {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => {
            set_last_error(e.to_string());
            Err(())
        }
        Err(_) => {
            set_last_error("xar writer add_directory panicked".into());
            Err(())
        }
    }
}

/// Stage one symlink (`target` is a NUL-terminated UTF-8 string).
/// Same return contract as [`ozip_xar_writer_add_file`].
///
/// # Safety
///
/// `handle` must be live-as-above; both strings must be readable
/// NUL-terminated strings.
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_xar_writer_add_symlink(
    handle: *mut XarWriteHandle,
    name: *const c_char,
    target: *const c_char,
) -> i32 {
    #[allow(unsafe_code)]
    match unsafe { try_xar_writer_add_symlink(handle, name, target) } {
        Ok(()) => 0,
        Err(()) => -1,
    }
}

#[allow(unsafe_code)]
unsafe fn try_xar_writer_add_symlink(
    handle: *mut XarWriteHandle,
    name: *const c_char,
    target: *const c_char,
) -> Result<(), ()> {
    if handle.is_null() {
        set_last_error("xar writer: null handle".into());
        return Err(());
    }
    let Some(name) = (unsafe { cstr_utf8(name, "symlink name") }) else {
        return Err(());
    };
    let Some(target) = (unsafe { cstr_utf8(target, "symlink target") }) else {
        return Err(());
    };
    // SAFETY: handle came from ozip_xar_writer_new and is not finished.
    let h = unsafe { &mut *handle };
    let entry = omnizip::archive_core::NewEntry::symlink(name, target, &h.options);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        h.writer.add_symlink(&entry, &h.options)
    }));
    match result {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => {
            set_last_error(e.to_string());
            Err(())
        }
        Err(_) => {
            set_last_error("xar writer add_symlink panicked".into());
            Err(())
        }
    }
}

/// Serialize the archive and hand the bytes back (free with
/// [`ozip_free`]). CONSUMES the handle: do not close it afterwards.
/// Returns NULL on error.
///
/// # Safety
///
/// `handle` must come from [`ozip_xar_writer_new`] and must not have
/// been finished or closed; `out_len` must be writable. The returned
/// buffer must be freed with `ozip_free`.
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_xar_writer_finish(
    handle: *mut XarWriteHandle,
    out_len: *mut usize,
) -> *mut u8 {
    if handle.is_null() {
        set_last_error("xar writer: null handle".into());
        return std::ptr::null_mut();
    }
    if out_len.is_null() {
        set_last_error("xar writer: null out_len".into());
        // SAFETY: ownership transfers back exactly once.
        drop(unsafe { Box::from_raw(handle) });
        return std::ptr::null_mut();
    }
    // SAFETY: ownership transfers back exactly once; consumed below.
    let mut h = unsafe { Box::from_raw(handle) };
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        h.writer.finish_bytes(&h.options)
    }));
    match result {
        Ok(Ok(bytes)) => {
            // SAFETY: caller-provided writable slot.
            unsafe { *out_len = bytes.len() };
            ozip_take(bytes)
        }
        Ok(Err(e)) => {
            set_last_error(e.to_string());
            std::ptr::null_mut()
        }
        Err(_) => {
            set_last_error("xar writer finish panicked".into());
            std::ptr::null_mut()
        }
    }
}

/// Abort a writer without producing bytes (freeing it). NULL is a
/// no-op. [`ozip_xar_writer_finish`] CONSUMES the handle, so a
/// finished handle must never be passed here (double free).
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_xar_writer_close(handle: *mut XarWriteHandle) {
    if !handle.is_null() {
        // SAFETY: ownership transfers back exactly once.
        drop(unsafe { Box::from_raw(handle) });
    }
}

/// Read a NUL-terminated UTF-8 string, or set last-error and return
/// None. `what` names the parameter in the error.
#[allow(unsafe_code)]
unsafe fn cstr_utf8<'a>(ptr: *const c_char, what: &str) -> Option<&'a str> {
    if ptr.is_null() {
        set_last_error(format!("xar writer: null {what}"));
        return None;
    }
    // SAFETY: caller guarantees NUL termination.
    match unsafe { std::ffi::CStr::from_ptr(ptr) }.to_str() {
        Ok(s) => Some(s),
        Err(_) => {
            set_last_error(format!("xar writer: {what} is not valid UTF-8"));
            None
        }
    }
}

/// `ppmd7:o{order}:m{mem}` / `ppmd8:o{order}:m{mem}` — the gem's
/// PPMd algorithms carry their parameters in the codec name (the FFI
/// ABI has no params argument); `mem` is bytes.
fn parse_ppmd_name(name: &str) -> Result<(u8, u8, usize), String> {
    let bad = || format!("invalid ppmd codec name '{name}'");
    let mut parts = name.split(':');
    let variant = match parts.next() {
        Some("ppmd7") => 7,
        Some("ppmd8") => 8,
        _ => return Err(bad()),
    };
    let order = parts
        .next()
        .and_then(|p| p.strip_prefix('o'))
        .ok_or_else(bad)?;
    let mem = parts
        .next()
        .and_then(|p| p.strip_prefix('m'))
        .ok_or_else(bad)?;
    if parts.next().is_some() {
        return Err(bad());
    }
    let order: u8 = order.parse().map_err(|_| bad())?;
    let mem: usize = mem.parse().map_err(|_| bad())?;
    Ok((variant, order, mem))
}

struct PpmdAdapter7 {
    order: u8,
    mem: usize,
}

impl Codec for PpmdAdapter7 {
    fn id(&self) -> omnizip::codecs::CodecId {
        omnizip::codecs::CodecId::PPMD7
    }
    fn name(&self) -> &'static str {
        "ppmd7"
    }
    fn compress(
        &self,
        plaintext: &[u8],
        _level: CompressionLevel,
    ) -> Result<Vec<u8>, OmnizipError> {
        omnizip::ppmd::ppmd7::codec::compress_with_budget(plaintext, self.order, self.mem)
            .map_err(map_ppmd_err)
    }
    fn decompress(&self, compressed: &[u8], expected_len: u32) -> Result<Vec<u8>, OmnizipError> {
        omnizip::ppmd::ppmd7::codec::decompress_with_budget(
            compressed,
            expected_len as usize,
            self.mem,
        )
        .map_err(map_ppmd_err)
    }
}

struct PpmdAdapter8 {
    order: u8,
    mem: usize,
}

impl Codec for PpmdAdapter8 {
    fn id(&self) -> omnizip::codecs::CodecId {
        omnizip::codecs::CodecId::PPMD8
    }
    fn name(&self) -> &'static str {
        "ppmd8"
    }
    fn compress(
        &self,
        plaintext: &[u8],
        _level: CompressionLevel,
    ) -> Result<Vec<u8>, OmnizipError> {
        omnizip::ppmd::ppmd8::codec::compress_with_budget(plaintext, self.order, self.mem)
            .map_err(map_ppmd_err)
    }
    fn decompress(&self, compressed: &[u8], expected_len: u32) -> Result<Vec<u8>, OmnizipError> {
        omnizip::ppmd::ppmd8::codec::decompress_with_budget(
            compressed,
            expected_len as usize,
            self.mem,
        )
        .map_err(map_ppmd_err)
    }
}

fn map_ppmd_err(e: impl std::fmt::Display) -> OmnizipError {
    OmnizipError::DecodeFailed {
        codec: omnizip::codecs::CodecId::PPMD8,
        reason: e.to_string(),
    }
}

/// The gzip container (RFC 1952): header + raw deflate + CRC/ISIZE
/// trailer — the Ruby gzip format wraps Zlib streams, and this name
/// accelerates that whole-container path.
struct GzipAdapter;

impl Codec for GzipAdapter {
    fn id(&self) -> omnizip::codecs::CodecId {
        omnizip::codecs::CodecId::DEFLATE
    }
    fn name(&self) -> &'static str {
        "gzip"
    }
    fn compress(&self, plaintext: &[u8], level: CompressionLevel) -> Result<Vec<u8>, OmnizipError> {
        let opts = omnizip::archive_core::formats::gzip::GzipOptions {
            level: level.as_u8().min(9),
            ..Default::default()
        };
        omnizip::archive_core::formats::gzip::compress(plaintext, &opts).map_err(map_gzip_err)
    }
    fn decompress(&self, compressed: &[u8], expected_len: u32) -> Result<Vec<u8>, OmnizipError> {
        let out =
            omnizip::archive_core::formats::gzip::decompress(compressed).map_err(map_gzip_err)?;
        let want = usize::try_from(expected_len).unwrap_or(usize::MAX);
        if out.len() != want {
            return Err(OmnizipError::LengthMismatch {
                codec: omnizip::codecs::CodecId::DEFLATE,
                expected: expected_len,
                actual: out.len(),
            });
        }
        Ok(out)
    }
}

fn map_gzip_err(e: omnizip::archive_core::ArchiveError) -> OmnizipError {
    OmnizipError::DecodeFailed {
        codec: omnizip::codecs::CodecId::DEFLATE,
        reason: e.to_string(),
    }
}

/// The Ruby gem's Deflate algorithm speaks RAW RFC 1951 (its gzip
/// format wraps the same raw stream in Ruby) — distinct from
/// `DeflateCodec`, which wraps in zlib.
struct RawDeflateAdapter;

impl Codec for RawDeflateAdapter {
    fn id(&self) -> omnizip::codecs::CodecId {
        omnizip::codecs::CodecId::DEFLATE
    }
    fn name(&self) -> &'static str {
        "deflate"
    }
    fn compress(&self, plaintext: &[u8], level: CompressionLevel) -> Result<Vec<u8>, OmnizipError> {
        omnizip::libdeflate::compress_raw(plaintext, level.as_u8())
    }
    fn decompress(&self, compressed: &[u8], expected_len: u32) -> Result<Vec<u8>, OmnizipError> {
        let out = omnizip::libdeflate::decompress_raw_unknown_len(compressed)?;
        let want = usize::try_from(expected_len).unwrap_or(usize::MAX);
        if out.len() != want {
            return Err(OmnizipError::LengthMismatch {
                codec: omnizip::codecs::CodecId::DEFLATE,
                expected: expected_len,
                actual: out.len(),
            });
        }
        Ok(out)
    }
}

// ---- LZMA parameterized codecs -------------------------------------
//
// Ruby's LZMA/LZMA2 algorithms carry lc/lp/pb/dict/standalone/raw flags
// that the FFI's codec-name ABI encodes as a `:k=v,k=v` suffix.

fn parse_codec_params(rest: &str) -> Result<Vec<(&str, &str)>, String> {
    if rest.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for item in rest.split(',') {
        let Some((k, v)) = item.split_once('=') else {
            return Err(format!(
                "invalid codec parameter '{item}' (expected key=value)"
            ));
        };
        out.push((k, v));
    }
    Ok(out)
}

fn reject_unknown_params(params: &[(&str, &str)], allowed: &[&str]) -> Result<(), String> {
    for (k, _) in params {
        if !allowed.contains(k) {
            return Err(format!(
                "unknown codec parameter '{k}' (allowed: {})",
                allowed.join(", ")
            ));
        }
    }
    Ok(())
}

fn param_u32(params: &[(&str, &str)], key: &str, default: u32) -> Result<u32, String> {
    match params.iter().find(|(k, _)| *k == key) {
        Some((_, v)) => v
            .parse::<u32>()
            .map_err(|_| format!("invalid integer for '{key}': '{v}'")),
        None => Ok(default),
    }
}

fn param_u64_opt(params: &[(&str, &str)], key: &str) -> Result<Option<u64>, String> {
    match params.iter().find(|(k, _)| *k == key) {
        Some((_, v)) if *v == "unknown" => Ok(Some(u64::MAX)),
        Some((_, v)) => v
            .parse::<u64>()
            .map(Some)
            .map_err(|_| format!("invalid integer for '{key}': '{v}'")),
        None => Ok(None),
    }
}

fn param_bool(params: &[(&str, &str)], key: &str, default: bool) -> Result<bool, String> {
    match params.iter().find(|(k, _)| *k == key) {
        Some((_, "1" | "true" | "yes")) => Ok(true),
        Some((_, "0" | "false" | "no")) => Ok(false),
        Some((_, v)) => Err(format!("invalid boolean for '{key}': '{v}'")),
        None => Ok(default),
    }
}

fn validate_lzma_params(lc: u32, lp: u32, pb: u32, dict_size: u32) -> Result<(), OmnizipError> {
    if lc > 8 || lp > 4 || pb > 4 || lc + lp > 4 {
        return Err(OmnizipError::Corrupt {
            codec: omnizip::codecs::CodecId::LZMA,
            reason: format!("invalid LZMA parameters lc={lc} lp={lp} pb={pb}"),
        });
    }
    if dict_size < 4096 {
        return Err(OmnizipError::Corrupt {
            codec: omnizip::codecs::CodecId::LZMA,
            reason: format!("dictionary size {dict_size} below minimum 4096"),
        });
    }
    Ok(())
}

fn lzma2_prop_decode(prop: u8) -> Result<u32, String> {
    omnizip::lzma::lzma2::lzma2_dict_size_from_prop(prop)
        .ok_or_else(|| format!("invalid LZMA2 property byte {prop}"))
}

fn lzma2_prop_encode(dict_size: u32) -> u8 {
    omnizip::lzma::lzma2::lzma2_dict_size_to_prop(dict_size)
}

/// Raw LZMA1 stream (no 13-byte `.lzma` header). Used by the Ruby
/// `Algorithms::LZMA` raw/LZMA2 paths and by callers that manage the
/// container/header themselves.
struct Lzma1Adapter {
    lc: u32,
    lp: u32,
    pb: u32,
    dict_size: u32,
    eopm: bool,
    size: Option<u64>,
    optimal: bool,
}

impl Lzma1Adapter {
    fn parse(rest: &str) -> Result<Self, String> {
        let params = parse_codec_params(rest)?;
        reject_unknown_params(
            &params,
            &["lc", "lp", "pb", "dict", "eopm", "size", "optimal"],
        )?;
        Ok(Self {
            lc: param_u32(&params, "lc", 3)?,
            lp: param_u32(&params, "lp", 0)?,
            pb: param_u32(&params, "pb", 2)?,
            dict_size: param_u32(&params, "dict", 4 * 1024 * 1024)?,
            eopm: param_bool(&params, "eopm", true)?,
            size: param_u64_opt(&params, "size")?,
            optimal: param_bool(&params, "optimal", false)?,
        })
    }

    fn decompress_unknown(&self, compressed: &[u8]) -> Result<Vec<u8>, OmnizipError> {
        let size = match self.size {
            Some(u64::MAX) => None,
            Some(n) => Some(n),
            None if self.eopm => None,
            None => {
                return Err(OmnizipError::Corrupt {
                    codec: omnizip::codecs::CodecId::LZMA,
                    reason: "raw LZMA1 decode needs size= or eopm=1".into(),
                })
            }
        };
        let mut decoder =
            omnizip::lzma::Lzma1Decoder::new(self.lc, self.lp, self.pb, self.dict_size);
        decoder.decode(compressed, size, true).map_err(map_lzma_err)
    }
}

impl Codec for Lzma1Adapter {
    fn id(&self) -> omnizip::codecs::CodecId {
        omnizip::codecs::CodecId::LZMA
    }
    fn name(&self) -> &'static str {
        "lzma1"
    }
    fn compress(
        &self,
        plaintext: &[u8],
        _level: CompressionLevel,
    ) -> Result<Vec<u8>, OmnizipError> {
        validate_lzma_params(self.lc, self.lp, self.pb, self.dict_size)?;
        let mut encoder =
            omnizip::lzma::Lzma1Encoder::with_dict_size(self.lc, self.lp, self.pb, self.dict_size);
        if !self.eopm {
            encoder = encoder.without_eopm();
        }
        Ok(if self.optimal {
            encoder.encode_optimal(plaintext)
        } else {
            encoder.encode(plaintext)
        })
    }
    fn decompress(&self, compressed: &[u8], expected_len: u32) -> Result<Vec<u8>, OmnizipError> {
        let out = self.decompress_unknown(compressed)?;
        check_expected(out.len(), expected_len, "lzma1")?;
        Ok(out)
    }
}

/// Raw/standalone LZMA2 chunk stream. `standalone=1` prefixes the
/// property byte (dictionary-size code) exactly as Ruby's standalone
/// LZMA2 files do; `standalone=0` is the raw chunk stream used inside
/// XZ/7z and Ruby's `LZMA2Encoder(standalone: false)`.
struct Lzma2Adapter {
    lc: u32,
    lp: u32,
    pb: u32,
    dict_size: u32,
    standalone: bool,
    optimal: bool,
}

impl Lzma2Adapter {
    fn parse(rest: &str) -> Result<Self, String> {
        let params = parse_codec_params(rest)?;
        reject_unknown_params(
            &params,
            &["lc", "lp", "pb", "dict", "standalone", "optimal"],
        )?;
        Ok(Self {
            lc: param_u32(&params, "lc", 3)?,
            lp: param_u32(&params, "lp", 0)?,
            pb: param_u32(&params, "pb", 2)?,
            dict_size: param_u32(&params, "dict", 8 * 1024 * 1024)?,
            standalone: param_bool(&params, "standalone", true)?,
            optimal: param_bool(&params, "optimal", false)?,
        })
    }

    fn decompress_unknown(&self, compressed: &[u8]) -> Result<Vec<u8>, OmnizipError> {
        decode_lzma2_with_consumed(self.standalone, self.dict_size, compressed)
            .map(|(out, _consumed)| out)
    }
}

fn decode_lzma2_with_consumed(
    standalone: bool,
    dict_size: u32,
    compressed: &[u8],
) -> Result<(Vec<u8>, usize), OmnizipError> {
    let (body, offset, actual_dict) = if standalone {
        let Some((&prop, rest)) = compressed.split_first() else {
            return Err(OmnizipError::Corrupt {
                codec: omnizip::codecs::CodecId::LZMA,
                reason: "LZMA2 stream is empty (missing property byte)".into(),
            });
        };
        let decoded = lzma2_prop_decode(prop).map_err(|reason| OmnizipError::Corrupt {
            codec: omnizip::codecs::CodecId::LZMA,
            reason,
        })?;
        (rest, 1, decoded)
    } else {
        let d = if dict_size == 0 { 1 << 24 } else { dict_size };
        (compressed, 0, d)
    };
    let (out, consumed) =
        omnizip::lzma::decode_lzma2_stream_with_dict(body, actual_dict).map_err(map_lzma_err)?;
    Ok((out, offset + consumed))
}

impl Codec for Lzma2Adapter {
    fn id(&self) -> omnizip::codecs::CodecId {
        omnizip::codecs::CodecId::LZMA
    }
    fn name(&self) -> &'static str {
        "lzma2"
    }
    fn compress(
        &self,
        plaintext: &[u8],
        _level: CompressionLevel,
    ) -> Result<Vec<u8>, OmnizipError> {
        validate_lzma_params(self.lc, self.lp, self.pb, self.dict_size)?;
        let opts = omnizip::lzma::LzmaOptions {
            lc: self.lc,
            lp: self.lp,
            pb: self.pb,
            dict_size: self.dict_size,
            use_optimal_parser: self.optimal,
            ..Default::default()
        };
        let body = omnizip::lzma::encode_lzma2_stream_with_options(plaintext, &opts)
            .map_err(map_lzma_err)?;
        if self.standalone {
            let mut out = Vec::with_capacity(body.len() + 1);
            out.push(lzma2_prop_encode(self.dict_size));
            out.extend_from_slice(&body);
            Ok(out)
        } else {
            Ok(body)
        }
    }
    fn decompress(&self, compressed: &[u8], expected_len: u32) -> Result<Vec<u8>, OmnizipError> {
        let out = self.decompress_unknown(compressed)?;
        check_expected(out.len(), expected_len, "lzma2")?;
        Ok(out)
    }
}

/// The Ruby gem's LZMA algorithm emits LZMA1-alone streams (the
/// 13-byte header carries lc/lp/pb/dict) — distinct from the XZ
/// container that `LzmaCodec` speaks, hence a dedicated FFI name.
/// The parameter suffix carries explicit lc/lp/pb/dict/size flags
/// (Ruby `Algorithms::LZMA` writes the unknown-size header; Ruby
/// `Formats::LzmaAlone` writes the actual size unless overridden).
struct LzmaAloneAdapter {
    lc: Option<u32>,
    lp: Option<u32>,
    pb: Option<u32>,
    dict_size: Option<u32>,
    size: Option<u64>,
    optimal: bool,
}

impl LzmaAloneAdapter {
    fn parse(rest: &str) -> Result<Self, String> {
        let params = parse_codec_params(rest)?;
        reject_unknown_params(&params, &["lc", "lp", "pb", "dict", "size", "optimal"])?;
        let opt_u32 = |key: &str| -> Result<Option<u32>, String> {
            match params.iter().find(|(k, _)| *k == key) {
                Some((_, v)) => v
                    .parse::<u32>()
                    .map(Some)
                    .map_err(|_| format!("invalid integer for '{key}': '{v}'")),
                None => Ok(None),
            }
        };
        Ok(Self {
            lc: opt_u32("lc")?,
            lp: opt_u32("lp")?,
            pb: opt_u32("pb")?,
            dict_size: opt_u32("dict")?,
            size: param_u64_opt(&params, "size")?,
            optimal: param_bool(&params, "optimal", false)?,
        })
    }
}

impl Codec for LzmaAloneAdapter {
    fn id(&self) -> omnizip::codecs::CodecId {
        omnizip::codecs::CodecId::LZMA
    }
    fn name(&self) -> &'static str {
        "lzma-alone"
    }
    fn compress(&self, plaintext: &[u8], level: CompressionLevel) -> Result<Vec<u8>, OmnizipError> {
        let lv = level.as_u8().min(9);
        let lc = self.lc.unwrap_or(3);
        let lp = self.lp.unwrap_or(0);
        let pb = self.pb.unwrap_or(2);
        let dict_size = self.dict_size.unwrap_or(
            [
                1 << 16,
                1 << 20,
                1 << 21,
                1 << 22,
                1 << 22,
                1 << 23,
                1 << 23,
                1 << 24,
                1 << 25,
                1 << 26,
            ][usize::from(lv)],
        );
        validate_lzma_params(lc, lp, pb, dict_size)?;
        let header_size = match self.size {
            Some(u64::MAX) => u64::MAX,
            Some(n) => n,
            None => plaintext.len() as u64,
        };
        let encoder = omnizip::lzma::Lzma1Encoder::with_dict_size(lc, lp, pb, dict_size);
        let stream = if self.optimal {
            encoder.encode_optimal(plaintext)
        } else {
            encoder.encode(plaintext)
        };
        let mut out = Vec::with_capacity(13 + stream.len());
        out.push((lc + 9 * lp + 45 * pb) as u8);
        out.extend_from_slice(&dict_size.to_le_bytes());
        out.extend_from_slice(&header_size.to_le_bytes());
        out.extend_from_slice(&stream);
        Ok(out)
    }
    fn decompress(&self, compressed: &[u8], expected_len: u32) -> Result<Vec<u8>, OmnizipError> {
        let out = omnizip::lzma::lzma_alone_decompress(compressed).map_err(map_lzma_err)?;
        check_expected(out.len(), expected_len, "lzma-alone")?;
        Ok(out)
    }
}

/// lzip member codec: header/footer wrapping LZMA1.
struct LzipAdapter;

impl Codec for LzipAdapter {
    fn id(&self) -> omnizip::codecs::CodecId {
        omnizip::codecs::CodecId::LZMA
    }
    fn name(&self) -> &'static str {
        "lzip"
    }
    fn compress(
        &self,
        plaintext: &[u8],
        _level: CompressionLevel,
    ) -> Result<Vec<u8>, OmnizipError> {
        omnizip::lzma::lzip_compress(plaintext).map_err(map_lzma_err)
    }
    fn decompress(&self, compressed: &[u8], expected_len: u32) -> Result<Vec<u8>, OmnizipError> {
        let out = omnizip::lzma::lzip_decompress(compressed).map_err(map_lzma_err)?;
        check_expected(out.len(), expected_len, "lzip")?;
        Ok(out)
    }
}

fn map_lzma_err(e: omnizip::lzma::LzmaError) -> OmnizipError {
    OmnizipError::DecodeFailed {
        codec: omnizip::codecs::CodecId::LZMA,
        reason: e.to_string(),
    }
}

fn check_expected(got: usize, expected: u32, codec: &str) -> Result<(), OmnizipError> {
    let want = usize::try_from(expected).unwrap_or(usize::MAX);
    if got != want {
        return Err(OmnizipError::Corrupt {
            codec: omnizip::codecs::CodecId::LZMA,
            reason: format!("{codec}: expected {want} bytes, decoded {got}"),
        });
    }
    Ok(())
}

// ---- Filters & checksums (Ruby filter/checksum tier) -----------------

fn filter_param<'a>(params: &[(&'a str, &'a str)], key: &str) -> Option<&'a str> {
    params.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
}

fn apply_filter_name(
    name: &str,
    encode: bool,
    position: i64,
    data: &[u8],
) -> Result<Vec<u8>, String> {
    let (base, rest) = match name.split_once(':') {
        Some((b, r)) => (b, r),
        None => (name, ""),
    };
    match base {
        "bcj-x86" => Ok(omnizip::filters::ruby_compat::ruby_bcj_x86(data, position, encode)),
        "bcj-arm" => Ok(omnizip::filters::ruby_compat::ruby_bcj_arm(data, position, encode)),
        "bcj-arm64" => Ok(omnizip::filters::ruby_compat::ruby_bcj_arm64(data, position, encode)),
        "bcj-ppc" => Ok(omnizip::filters::ruby_compat::ruby_bcj_ppc(data, position, encode)),
        "bcj-sparc" => Ok(omnizip::filters::ruby_compat::ruby_bcj_sparc(data, position, encode)),
        "bcj-ia64" => Ok(omnizip::filters::ruby_compat::ruby_bcj_ia64(data, position, encode)),
        "bcj" => {
            let params = parse_codec_params(rest)?;
            reject_unknown_params(&params, &["arch"])?;
            let arch = filter_param(&params, "arch")
                .ok_or_else(|| "bcj filter requires arch=<architecture>".to_string())?;
            omnizip::filters::ruby_compat::ruby_bcj_generic(arch, data, position, encode)
        }
        "delta" => {
            let params = parse_codec_params(rest)?;
            reject_unknown_params(&params, &["dist"])?;
            let dist = match filter_param(&params, "dist") {
                Some(v) => v
                    .parse::<usize>()
                    .map_err(|_| format!("invalid delta distance '{v}'"))?,
                None => 1,
            };
            if !(1..=256).contains(&dist) {
                return Err(format!("distance must be between 1 and 256, got {dist}"));
            }
            use omnizip::filters::Filter as _;
            let filter = omnizip::filters::DeltaFilter::new(dist);
            Ok(if encode { filter.encode(data) } else { filter.decode(data) })
        }
        other => Err(format!(
            "unknown filter '{other}' (available: bcj-x86, bcj-arm, bcj-arm64, bcj-ppc, bcj-sparc, bcj-ia64, bcj, delta)"
        )),
    }
}

/// Apply a Ruby-compatible preprocessing filter to `input`.
///
/// `name` may carry a `:key=value` parameter suffix (`bcj:arch=arm64`,
/// `delta:dist=3`). `encode` is non-zero for the forward transform,
/// zero for the inverse; `position` is the stream offset for BCJ
/// filters. Returns a Rust-allocated buffer; free with `ozip_free`.
///
/// # Safety
///
/// `name` must be a readable NUL-terminated string; `input` must be
/// readable for `input_len` bytes; `out_len` must be writable.
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_filter(
    name: *const c_char,
    encode: i32,
    position: i64,
    input: *const u8,
    input_len: usize,
    out_len: *mut usize,
) -> *mut u8 {
    #[allow(unsafe_code)]
    let result = std::panic::catch_unwind(|| {
        if name.is_null() {
            return Err("filter name is null".to_string());
        }
        if out_len.is_null() {
            return Err("filter out_len is null".to_string());
        }
        let name = unsafe { std::ffi::CStr::from_ptr(name) }
            .to_str()
            .map_err(|_| "filter name is not valid UTF-8".to_string())?;
        let data = if input_len == 0 {
            &[][..]
        } else {
            if input.is_null() {
                return Err("filter input is null".to_string());
            }
            // SAFETY: caller guarantees readability for input_len.
            unsafe { std::slice::from_raw_parts(input, input_len) }
        };
        apply_filter_name(name, encode != 0, position, data)
    });
    match result {
        Ok(Ok(out)) => {
            unsafe { *out_len = out.len() };
            ozip_take(out)
        }
        Ok(Err(msg)) => {
            set_last_error(msg);
            std::ptr::null_mut()
        }
        Err(_) => {
            set_last_error("filter panicked".into());
            std::ptr::null_mut()
        }
    }
}

/// Decode the four-stream 7z BCJ2 representation (main/call/jump/rc).
///
/// # Safety
///
/// Each stream pointer must be readable for its length; `out_len` must
/// be writable. Returns a Rust-allocated buffer; free with `ozip_free`.
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_bcj2_decode(
    main: *const u8,
    main_len: usize,
    call: *const u8,
    call_len: usize,
    jump: *const u8,
    jump_len: usize,
    rc: *const u8,
    rc_len: usize,
    position: i64,
    expected_size: usize,
    out_len: *mut usize,
) -> *mut u8 {
    #[allow(unsafe_code)]
    let result = std::panic::catch_unwind(|| {
        if out_len.is_null() {
            return Err("bcj2 decode out_len is null".to_string());
        }
        let copy = |p: *const u8, len: usize, what: &str| -> Result<Vec<u8>, String> {
            if len == 0 {
                return Ok(Vec::new());
            }
            if p.is_null() {
                return Err(format!("bcj2 {what} pointer is null"));
            }
            // SAFETY: caller guarantees readability for len.
            Ok(unsafe { std::slice::from_raw_parts(p, len) }.to_vec())
        };
        let streams = omnizip::filters::Bcj2StreamData {
            main: copy(main, main_len, "main")?,
            call: copy(call, call_len, "call")?,
            jump: copy(jump, jump_len, "jump")?,
            rc: copy(rc, rc_len, "rc")?,
        };
        Ok(omnizip::filters::Bcj2Decoder::new_at(streams, position as u32).decode(expected_size))
    });
    match result {
        Ok(Ok(out)) => {
            unsafe { *out_len = out.len() };
            ozip_take(out)
        }
        Ok(Err(msg)) => {
            set_last_error(msg);
            std::ptr::null_mut()
        }
        Err(_) => {
            set_last_error("bcj2 decode panicked".into());
            std::ptr::null_mut()
        }
    }
}

/// Opaque handle for the stateful XZ delta filter.
pub struct XzDeltaHandle {
    filter: omnizip::filters::XzDeltaFilter,
}

/// Create a stateful XZ delta filter for `distance` 1..=256.
///
/// # Safety
///
/// None — returns a newly allocated handle or NULL with last-error.
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_xz_delta_new(distance: u32) -> *mut XzDeltaHandle {
    let result = std::panic::catch_unwind(|| {
        omnizip::filters::XzDeltaFilter::new(distance as usize)
            .map(|filter| Box::into_raw(Box::new(XzDeltaHandle { filter })))
    });
    match result {
        Ok(Ok(ptr)) => ptr,
        Ok(Err(msg)) => {
            set_last_error(msg);
            std::ptr::null_mut()
        }
        Err(_) => {
            set_last_error("xz-delta new panicked".into());
            std::ptr::null_mut()
        }
    }
}

/// Process one chunk through a stateful XZ delta handle. Returns a
/// Rust-allocated buffer (free with `ozip_free`) or NULL on error.
///
/// # Safety
///
/// `handle` must come from `ozip_xz_delta_new`; `input` readable for
/// `input_len` bytes; `out_len` writable.
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_xz_delta_process(
    handle: *mut XzDeltaHandle,
    encode: i32,
    input: *const u8,
    input_len: usize,
    out_len: *mut usize,
) -> *mut u8 {
    #[allow(unsafe_code)]
    let result = std::panic::catch_unwind(|| {
        if handle.is_null() || out_len.is_null() {
            return Err("xz-delta null handle or out_len".to_string());
        }
        let data = if input_len == 0 {
            &[][..]
        } else {
            if input.is_null() {
                return Err("xz-delta input is null".to_string());
            }
            // SAFETY: caller guarantees readability for input_len.
            unsafe { std::slice::from_raw_parts(input, input_len) }
        };
        // SAFETY: handle is valid for the call per caller contract.
        let filter = unsafe { &mut (*handle).filter };
        Ok(if encode != 0 {
            filter.encode(data)
        } else {
            filter.decode(data)
        })
    });
    match result {
        Ok(Ok(out)) => {
            unsafe { *out_len = out.len() };
            ozip_take(out)
        }
        Ok(Err(msg)) => {
            set_last_error(msg);
            std::ptr::null_mut()
        }
        Err(_) => {
            set_last_error("xz-delta process panicked".into());
            std::ptr::null_mut()
        }
    }
}

/// Reset a stateful XZ delta handle's history and position.
///
/// # Safety
///
/// `handle` must come from `ozip_xz_delta_new`.
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_xz_delta_reset(handle: *mut XzDeltaHandle) {
    if handle.is_null() {
        return;
    }
    // SAFETY: valid handle per caller contract.
    unsafe { (*handle).filter.reset() };
}

/// Free a stateful XZ delta handle. NULL is a no-op.
///
/// # Safety
///
/// `handle` must come from `ozip_xz_delta_new` and not have been freed.
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_xz_delta_close(handle: *mut XzDeltaHandle) {
    if !handle.is_null() {
        // SAFETY: ownership transfers back exactly once.
        drop(unsafe { Box::from_raw(handle) });
    }
}

/// Decode a raw (or standalone property-byte-prefixed) LZMA2 stream
/// and report how many input bytes the stream consumed. This is the
/// Ruby tier's streaming/chunk-boundary surface (XZ blocks with no
/// declared compressed size use the consumed count to locate the
/// padding/check bytes that follow).
///
/// `dict_size` is the declared dictionary window for raw streams
/// (`standalone=0`); standalone streams derive it from the leading
/// property byte.
///
/// # Safety
///
/// `input` readable for `input_len` bytes; `consumed_out` and
/// `out_len` writable. Returns a Rust-allocated buffer or NULL on
/// error (see `ozip_last_error`); free with `ozip_free`.
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_lzma2_decode(
    standalone: i32,
    dict_size: u64,
    input: *const u8,
    input_len: usize,
    consumed_out: *mut usize,
    out_len: *mut usize,
) -> *mut u8 {
    #[allow(unsafe_code)]
    let result = std::panic::catch_unwind(|| {
        if consumed_out.is_null() || out_len.is_null() {
            return Err("lzma2 decode null output pointer".to_string());
        }
        let dict_size = u32::try_from(dict_size)
            .map_err(|_| format!("lzma2 dict_size {dict_size} exceeds u32"))?;
        let data = if input_len == 0 {
            &[][..]
        } else {
            if input.is_null() {
                return Err("lzma2 decode input is null".to_string());
            }
            // SAFETY: caller guarantees readability for input_len.
            unsafe { std::slice::from_raw_parts(input, input_len) }
        };
        let (out, consumed) = decode_lzma2_with_consumed(standalone != 0, dict_size, data)
            .map_err(|e| e.to_string())?;
        unsafe {
            *consumed_out = consumed;
            *out_len = out.len();
        }
        Ok(out)
    });
    match result {
        Ok(Ok(out)) => ozip_take(out),
        Ok(Err(msg)) => {
            set_last_error(msg);
            std::ptr::null_mut()
        }
        Err(_) => {
            set_last_error("lzma2 decode panicked".into());
            std::ptr::null_mut()
        }
    }
}

/// Continue a CRC-32 or CRC-64/XZ computation from a raw state.
///
/// `name` is `"crc32"` (IEEE) or `"crc64"`/`"crc64-xz"` (ECMA-182
/// reflected). `state` and `out_state` are 8-byte little-endian
/// buffers holding the raw pre-final-XOR state. Returns 0 on success,
/// -1 on error (see `ozip_last_error`).
///
/// # Safety
///
/// `name` NUL-terminated; `state`/`out_state` readable/writable for 8
/// bytes; `input` readable for `input_len` bytes.
#[allow(unsafe_code)]
#[no_mangle]
pub unsafe extern "C" fn ozip_checksum_update(
    name: *const c_char,
    state: *const u8,
    input: *const u8,
    input_len: usize,
    out_state: *mut u8,
) -> i32 {
    #[allow(unsafe_code)]
    let result = std::panic::catch_unwind(|| {
        if name.is_null() || state.is_null() || out_state.is_null() {
            return Err("checksum null pointer argument".to_string());
        }
        let name = unsafe { std::ffi::CStr::from_ptr(name) }
            .to_str()
            .map_err(|_| "checksum name is not valid UTF-8".to_string())?;
        let data = if input_len == 0 {
            &[][..]
        } else {
            if input.is_null() {
                return Err("checksum input is null".to_string());
            }
            // SAFETY: caller guarantees readability for input_len.
            unsafe { std::slice::from_raw_parts(input, input_len) }
        };
        // SAFETY: caller guarantees state is readable for 8 bytes.
        let state_bytes = unsafe { std::slice::from_raw_parts(state, 8) };
        let raw = u64::from_le_bytes(
            state_bytes
                .try_into()
                .map_err(|_| "bad state".to_string())?,
        );
        let next = match name {
            "crc32" => u64::from(omnizip::checksum::crc32_update_raw(raw as u32, data)),
            "crc64" | "crc64-xz" => omnizip::checksum::crc64::crc64_xz_update_raw(raw, data),
            other => {
                return Err(format!(
                    "unknown checksum '{other}' (available: crc32, crc64)"
                ))
            }
        };
        // SAFETY: caller guarantees out_state is writable for 8 bytes.
        unsafe { std::ptr::copy_nonoverlapping(next.to_le_bytes().as_ptr(), out_state, 8) };
        Ok(())
    });
    match result {
        Ok(Ok(())) => 0,
        Ok(Err(msg)) => {
            set_last_error(msg);
            -1
        }
        Err(_) => {
            set_last_error("checksum panicked".into());
            -1
        }
    }
}

#[cfg(test)]
#[allow(unsafe_code)]
mod tests {
    use super::*;
    use std::ffi::CString;

    #[test]
    fn version_is_nul_terminated_semver() {
        let p = ozip_version();
        assert!(!p.is_null());
        let s = unsafe { std::ffi::CStr::from_ptr(p) }
            .to_string_lossy()
            .into_owned();
        assert_eq!(s, env!("CARGO_PKG_VERSION"));
        assert!(
            s.split('.').count() >= 3,
            "semver, not a pointer-to-garbage"
        );
    }

    fn roundtrip(codec_name: &str, level: u8, data: &[u8]) {
        let name = CString::new(codec_name).unwrap();
        let mut out_len = 0_usize;
        let ptr = unsafe {
            ozip_compress(
                name.as_ptr(),
                data.as_ptr(),
                data.len(),
                level,
                &mut out_len,
            )
        };
        assert!(
            !ptr.is_null(),
            "{} compress failed: {}",
            codec_name,
            unsafe { std::ffi::CStr::from_ptr(ozip_last_error()).to_string_lossy() }
        );
        let mut dec_len = 0_usize;
        let dec = unsafe { ozip_decompress(name.as_ptr(), ptr, out_len, data.len(), &mut dec_len) };
        assert!(
            !dec.is_null(),
            "{} decompress failed: {}",
            codec_name,
            unsafe { std::ffi::CStr::from_ptr(ozip_last_error()).to_string_lossy() }
        );
        let restored = unsafe { std::slice::from_raw_parts(dec, dec_len) };
        assert_eq!(restored, data, "{codec_name} roundtrip");
        unsafe { ozip_free(ptr, out_len) };
        unsafe { ozip_free(dec, dec_len) };
    }

    fn sample(len: usize) -> Vec<u8> {
        (0..len)
            .map(|i| u8::try_from(i % 251).expect("<251"))
            .collect()
    }

    #[test]
    fn roundtrips_all_codecs() {
        roundtrip("zstd", 6, &sample(50_000));
        roundtrip("bzip2", 9, &sample(50_000));
        roundtrip("bzip3", 6, &sample(50_000));
        roundtrip("lz4", 1, &sample(50_000));
        roundtrip("lz4hc", 9, &sample(50_000));
        roundtrip("lzma", 6, &sample(50_000));
        roundtrip("xz", 6, &sample(1000)); // alias
        roundtrip("deflate", 6, &sample(50_000));
        roundtrip("deflate64", 6, &sample(50_000));
        roundtrip("lzma-alone", 6, &sample(50_000));
        roundtrip("zlib", 6, &sample(50_000));
        roundtrip("gzip", 6, &sample(50_000));
        // Param-carrying PPMd names (order + mem bytes in the name).
        roundtrip("ppmd7:o6:m16777216", 0, &sample(20_000));
        roundtrip("ppmd8:o6:m16777216", 0, &sample(20_000));
    }

    /// The Ruby tier decodes with UNKNOWN_LENGTH (usize::MAX): the ffi
    /// must read the size from the container's own header. Regression:
    /// the PPMd7 header (magic + order + arena size u32 + size u32)
    /// carries the size at bytes 10..14, not 6..10 (which holds the
    /// arena size since #932).
    #[test]
    fn ppmd_unknown_length_roundtrip() {
        for name in ["ppmd7:o6:m16777216", "ppmd8:o6:m16777216"] {
            let cname = CString::new(name).unwrap();
            let data = sample(4096);
            let mut out_len = 0_usize;
            let ptr = unsafe {
                ozip_compress(cname.as_ptr(), data.as_ptr(), data.len(), 0, &mut out_len)
            };
            assert!(!ptr.is_null(), "{name} compress failed");
            let mut dec_len = 0_usize;
            let dec =
                unsafe { ozip_decompress(cname.as_ptr(), ptr, out_len, usize::MAX, &mut dec_len) };
            assert!(
                !dec.is_null(),
                "{name} unknown-length decompress failed: {}",
                unsafe { std::ffi::CStr::from_ptr(ozip_last_error()).to_string_lossy() }
            );
            let restored = unsafe { std::slice::from_raw_parts(dec, dec_len) };
            assert_eq!(restored, data.as_slice(), "{name} roundtrip");
            unsafe { ozip_free(ptr, out_len) };
            unsafe { ozip_free(dec, dec_len) };
        }
    }

    #[test]
    fn lzip_decodes_unknown_length() {
        use std::ffi::CStr;
        // The good-1-v1 fixture from the lzip conformance set (the
        // same corpus omnizip-lzma's own lzip tests decode).
        let lzip_stream = std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../tests/fixtures/lzma/good-1-v1.lz"
        ))
        .unwrap();
        let expected = omnizip::lzma::lzip_decompress(&lzip_stream).unwrap();
        assert!(!expected.is_empty());
        let name = CString::new("lzip").unwrap();
        let mut dec_len = 0_usize;
        let dec = unsafe {
            ozip_decompress(
                name.as_ptr(),
                lzip_stream.as_ptr(),
                lzip_stream.len(),
                usize::MAX,
                &mut dec_len,
            )
        };
        assert!(!dec.is_null(), "lzip decode failed: {}", unsafe {
            CStr::from_ptr(ozip_last_error()).to_string_lossy()
        });
        let restored = unsafe { std::slice::from_raw_parts(dec, dec_len) };
        assert_eq!(restored, &expected[..]);
        unsafe { ozip_free(dec, dec_len) };
    }

    #[test]
    fn unknown_length_paths_cover_new_codecs() {
        use std::ffi::CStr;
        for (name, encoded) in [
            (
                "deflate",
                omnizip::libdeflate::compress_raw(&sample(20_000), 6).unwrap(),
            ),
            (
                "deflate64",
                omnizip::deflate64::Deflate64Codec
                    .compress(&sample(20_000), CompressionLevel::new(6))
                    .unwrap(),
            ),
            (
                "lzma-alone",
                omnizip::lzma::lzma_alone_compress_with_options(
                    &sample(20_000),
                    &omnizip::lzma::LzmaOptions::default(),
                )
                .unwrap(),
            ),
            (
                "zlib",
                omnizip::libdeflate::LibdeflateCodec
                    .compress(&sample(20_000), CompressionLevel::new(6))
                    .unwrap(),
            ),
            ("gzip", {
                let opts = omnizip::archive_core::formats::gzip::GzipOptions::default();
                omnizip::archive_core::formats::gzip::compress(&sample(20_000), &opts).unwrap()
            }),
        ] {
            let cname = CString::new(name).unwrap();
            let mut dec_len = 0_usize;
            let dec = unsafe {
                ozip_decompress(
                    cname.as_ptr(),
                    encoded.as_ptr(),
                    encoded.len(),
                    usize::MAX,
                    &mut dec_len,
                )
            };
            assert!(
                !dec.is_null(),
                "{name} unknown-length decode failed: {}",
                unsafe { CStr::from_ptr(ozip_last_error()).to_string_lossy() }
            );
            let restored = unsafe { std::slice::from_raw_parts(dec, dec_len) };
            assert_eq!(restored.len(), 20_000, "{name} length");
            unsafe { ozip_free(dec, dec_len) };
        }
    }

    #[test]
    fn empty_and_tiny_inputs() {
        roundtrip("zstd", 3, &[]);
        roundtrip("bzip2", 1, b"x");
    }

    fn zip_archive() -> Vec<u8> {
        use omnizip::archive_core::{NewEntry, WriteOptions};
        use omnizip::zip::{ZipMethod, ZipWriter};
        let mut w = ZipWriter::new();
        let opts = WriteOptions::default();
        let body: Vec<u8> = (0..30_000u32).map(|i| (i % 251) as u8).collect();
        let p = ZipWriter::prepare(ZipMethod::Deflate, &body).unwrap();
        w.add_file_prepared(&NewEntry::file("a.bin", &opts), &p, &opts)
            .unwrap();
        let p2 = ZipWriter::prepare(ZipMethod::Deflate, b"hello archive tier").unwrap();
        w.add_file_prepared(&NewEntry::file("b.txt", &opts), &p2, &opts)
            .unwrap();
        w.finish_bytes().unwrap()
    }

    #[test]
    fn archive_handle_round_trips() {
        use std::ffi::CStr;
        let bytes = zip_archive();
        let h = unsafe { ozip_arch_open(bytes.as_ptr(), bytes.len(), std::ptr::null()) };
        assert!(!h.is_null(), "arch open failed: {}", unsafe {
            CStr::from_ptr(ozip_last_error()).to_string_lossy()
        });
        assert_eq!(unsafe { ozip_arch_count(h) }, 2);
        let n = unsafe { ozip_arch_entry_name(h, 0) };
        assert_eq!(unsafe { CStr::from_ptr(n) }.to_bytes(), b"a.bin");
        assert_eq!(unsafe { ozip_arch_entry_size(h, 0) }, 30_000);
        let mut out_len = 0usize;
        let buf = unsafe { ozip_arch_read_entry(h, 0, &mut out_len) };
        assert!(!buf.is_null());
        assert_eq!(out_len, 30_000);
        let restored = unsafe { std::slice::from_raw_parts(buf, out_len) };
        assert_eq!(restored.len(), 30_000);
        unsafe { ozip_free(buf, out_len) };
        let mut l2 = 0usize;
        let b2 = unsafe { ozip_arch_read_entry(h, 1, &mut l2) };
        assert_eq!(
            unsafe { std::slice::from_raw_parts(b2, l2) },
            b"hello archive tier"
        );
        unsafe { ozip_free(b2, l2) };
        unsafe { ozip_arch_close(h) };
    }

    #[test]
    fn archive_entry_metadata_accessors() {
        let bytes = zip_archive();
        let h = unsafe { ozip_arch_open(bytes.as_ptr(), bytes.len(), std::ptr::null()) };
        assert!(!h.is_null());
        let body: Vec<u8> = (0..30_000u32).map(|i| (i % 251) as u8).collect();
        let csize = unsafe { ozip_arch_entry_compressed_size(h, 0) };
        assert!(csize > 0 && csize < 30_000, "compressed size {csize}");
        assert_eq!(
            unsafe { ozip_arch_entry_crc32(h, 0) },
            i64::from(omnizip::archive_core::crc32(&body))
        );
        assert_eq!(unsafe { ozip_arch_entry_method(h, 0) }, i32::from(8u16));
        assert_eq!(unsafe { ozip_arch_entry_kind(h, 0) }, 0);
        assert_eq!(unsafe { ozip_arch_entry_mtime(h, 0) }, -1);
        assert!(unsafe { ozip_arch_entry_dos_time(h, 0) } >= 0);
        assert!(unsafe { ozip_arch_entry_dos_date(h, 0) } >= 0);
        assert!(unsafe { ozip_arch_entry_attributes(h, 0) } >= 0);
        assert_eq!(unsafe { ozip_arch_entry_flags(h, 0) }, -1);
        assert!(unsafe { ozip_arch_entry_link_target(h, 0) }.is_null());
        // Out-of-range sentinels.
        assert_eq!(unsafe { ozip_arch_entry_compressed_size(h, 99) }, 0);
        assert_eq!(unsafe { ozip_arch_entry_crc32(h, 99) }, -1);
        assert_eq!(unsafe { ozip_arch_entry_kind(h, 99) }, -1);
        assert_eq!(unsafe { ozip_arch_entry_flags(h, 99) }, -1);
        unsafe { ozip_arch_close(h) };
    }

    #[test]
    fn sevenzip_entry_metadata_accessors() {
        use omnizip::archive_core::{NewEntry, WriteOptions};
        use omnizip::sevenzip::writer::{SevenZipMethod, SevenZipWriter};
        let opts = WriteOptions::deterministic().with_mtime(1_700_000_000);
        let data = b"sevenzip metadata tier payload ".repeat(40);
        let mut w = SevenZipWriter::new(SevenZipMethod::Lzma2);
        w.add_file(&NewEntry::file("payload.txt", &opts), &data, &opts)
            .unwrap();
        let bytes = w.finish_bytes(&opts).unwrap();

        let h = unsafe { ozip_arch_open(bytes.as_ptr(), bytes.len(), std::ptr::null()) };
        assert!(!h.is_null());
        assert_eq!(unsafe { ozip_arch_count(h) }, 1);
        assert_eq!(unsafe { ozip_arch_entry_size(h, 0) }, data.len() as u64);
        let csize = unsafe { ozip_arch_entry_compressed_size(h, 0) };
        assert!(csize > 0 && csize < data.len() as u64, "csize {csize}");
        // Single-stream folders record the folder CRC, not a substream
        // digest — same as the Ruby reader (crc nil).
        assert_eq!(unsafe { ozip_arch_entry_crc32(h, 0) }, -1);
        assert_eq!(unsafe { ozip_arch_entry_mtime(h, 0) }, 1_700_000_000);
        assert_eq!(unsafe { ozip_arch_entry_kind(h, 0) }, 0);
        assert_eq!(unsafe { ozip_arch_entry_method(h, 0) }, -1);
        // has_stream set; is_empty / is_anti clear.
        assert_eq!(unsafe { ozip_arch_entry_flags(h, 0) } & 7, 1);
        unsafe { ozip_arch_close(h) };

        // Solid archives share packed bytes: no per-entry compressed
        // size, but substream CRCs are present.
        let mut w = SevenZipWriter::new(SevenZipMethod::Lzma2).with_solid(true);
        w.add_file(&NewEntry::file("a.txt", &opts), b"alpha ", &opts)
            .unwrap();
        w.add_file(&NewEntry::file("b.txt", &opts), b"beta ", &opts)
            .unwrap();
        let bytes = w.finish_bytes(&opts).unwrap();
        let h = unsafe { ozip_arch_open(bytes.as_ptr(), bytes.len(), std::ptr::null()) };
        assert!(!h.is_null());
        assert_eq!(unsafe { ozip_arch_count(h) }, 2);
        assert_eq!(unsafe { ozip_arch_entry_compressed_size(h, 0) }, 0);
        assert_eq!(unsafe { ozip_arch_entry_compressed_size(h, 1) }, 0);
        assert_eq!(
            unsafe { ozip_arch_entry_crc32(h, 0) },
            i64::from(omnizip::archive_core::crc32(b"alpha "))
        );
        assert_eq!(
            unsafe { ozip_arch_entry_crc32(h, 1) },
            i64::from(omnizip::archive_core::crc32(b"beta "))
        );
        unsafe { ozip_arch_close(h) };

        // Directory / empty-file state flags: dir = kind 1, flags 0;
        // empty file = flags bit 1 (is_empty) only.
        let mut w = SevenZipWriter::new(SevenZipMethod::Copy);
        w.add_directory(&NewEntry::directory("dir/", &opts), &opts)
            .unwrap();
        w.add_file(&NewEntry::file("empty.txt", &opts), b"", &opts)
            .unwrap();
        let bytes = w.finish_bytes(&opts).unwrap();
        let h = unsafe { ozip_arch_open(bytes.as_ptr(), bytes.len(), std::ptr::null()) };
        assert!(!h.is_null());
        assert_eq!(unsafe { ozip_arch_count(h) }, 2);
        assert_eq!(unsafe { ozip_arch_entry_kind(h, 0) }, 1);
        assert_eq!(unsafe { ozip_arch_entry_flags(h, 0) } & 7, 0);
        assert_eq!(unsafe { ozip_arch_entry_kind(h, 1) }, 0);
        assert_eq!(unsafe { ozip_arch_entry_flags(h, 1) } & 7, 2);
        unsafe { ozip_arch_close(h) };
    }

    #[test]
    fn archive_handle_fuzz_no_panics() {
        let bytes = zip_archive();
        let mut rng = 0xC0DE_AAAAu64;
        let mut next = move || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        for case in 0..600 {
            let mut input = bytes.clone();
            let flips = 1 + (next() % 8) as usize;
            for _ in 0..flips {
                let pos = (next() as usize) % input.len();
                input[pos] ^= (next() % 255 + 1) as u8;
            }
            let r = std::panic::catch_unwind(|| {
                let h = unsafe { ozip_arch_open(input.as_ptr(), input.len(), std::ptr::null()) };
                if !h.is_null() {
                    unsafe {
                        let count = ozip_arch_count(h);
                        for i in 0..count.min(4) {
                            let mut l = 0usize;
                            let b = ozip_arch_read_entry(h, i, &mut l);
                            if !b.is_null() {
                                ozip_free(b, l);
                            }
                        }
                        ozip_arch_close(h);
                    }
                }
            });
            assert!(r.is_ok(), "case {case} panicked");
        }
    }

    #[test]
    fn xar_writer_store_only_round_trips() {
        use std::ffi::CStr;

        let body = b"<installer-script/>\n".repeat(50);
        let distribution = CString::new("Distribution").unwrap();
        let scripts = CString::new("Scripts").unwrap();
        let postinstall = CString::new("Scripts/postinstall").unwrap();
        let link = CString::new("Scripts/link").unwrap();

        let h = unsafe { ozip_xar_writer_new(1) };
        assert!(!h.is_null(), "writer new failed: {}", unsafe {
            CStr::from_ptr(ozip_last_error()).to_string_lossy()
        });
        assert_eq!(
            unsafe {
                ozip_xar_writer_add_file(h, distribution.as_ptr(), body.as_ptr(), body.len())
            },
            0,
            "{}",
            unsafe { CStr::from_ptr(ozip_last_error()).to_string_lossy() }
        );
        assert_eq!(
            unsafe { ozip_xar_writer_add_directory(h, scripts.as_ptr()) },
            0
        );
        assert_eq!(
            unsafe {
                ozip_xar_writer_add_file(h, postinstall.as_ptr(), b"#!/bin/sh\n".as_ptr(), 10)
            },
            0
        );
        assert_eq!(
            unsafe { ozip_xar_writer_add_symlink(h, link.as_ptr(), distribution.as_ptr()) },
            0
        );

        let mut out_len = 0_usize;
        let ptr = unsafe { ozip_xar_writer_finish(h, &mut out_len) };
        assert!(!ptr.is_null(), "writer finish failed: {}", unsafe {
            CStr::from_ptr(ozip_last_error()).to_string_lossy()
        });
        let bytes = unsafe { std::slice::from_raw_parts(ptr, out_len) };

        // Every data-bearing entry is stored, never compressed.
        let parsed = omnizip::xar::reader::XarReader::from_bytes(bytes).unwrap();
        let mut files = 0;
        for entry in &parsed.toc.entries {
            let Some(data) = entry.data.as_ref() else {
                continue;
            };
            files += 1;
            assert_eq!(
                data.encoding,
                omnizip::xar::ENCODING_NONE,
                "{} must be stored",
                entry.name
            );
            assert_eq!(data.length, data.size);
        }
        assert_eq!(files, 3, "Distribution + postinstall + symlink");

        // The read-side arch handle sees the same bytes.
        let arch = unsafe { ozip_arch_open(bytes.as_ptr(), bytes.len(), std::ptr::null()) };
        assert!(!arch.is_null(), "arch open failed: {}", unsafe {
            CStr::from_ptr(ozip_last_error()).to_string_lossy()
        });
        assert_eq!(unsafe { ozip_arch_count(arch) }, 4);
        let mut read_len = 0_usize;
        let buf = unsafe { ozip_arch_read_entry(arch, 0, &mut read_len) };
        assert!(!buf.is_null());
        assert_eq!(
            unsafe { std::slice::from_raw_parts(buf, read_len) },
            body.as_slice()
        );
        unsafe {
            ozip_free(buf, read_len);
            ozip_arch_close(arch);
            ozip_free(ptr, out_len);
        }
    }

    #[test]
    fn xar_writer_default_still_compresses() {
        let body = b"compress me\n".repeat(200);
        let name = CString::new("Payload").unwrap();
        let h = unsafe { ozip_xar_writer_new(0) };
        assert!(!h.is_null());
        assert_eq!(
            unsafe { ozip_xar_writer_add_file(h, name.as_ptr(), body.as_ptr(), body.len()) },
            0
        );
        let mut out_len = 0_usize;
        let ptr = unsafe { ozip_xar_writer_finish(h, &mut out_len) };
        assert!(!ptr.is_null());
        let bytes = unsafe { std::slice::from_raw_parts(ptr, out_len) };
        let parsed = omnizip::xar::reader::XarReader::from_bytes(bytes).unwrap();
        let file = parsed
            .toc
            .entries
            .iter()
            .find(|e| e.name == "Payload")
            .unwrap();
        let data = file.data.as_ref().unwrap();
        assert_eq!(data.encoding, omnizip::xar::ENCODING_GZIP);
        assert!(data.length < data.size, "default path compresses");
        unsafe { ozip_free(ptr, out_len) };
    }

    #[test]
    fn xar_writer_rejects_bad_inputs() {
        use std::ffi::CStr;
        let name = CString::new("x").unwrap();
        assert_eq!(
            unsafe {
                ozip_xar_writer_add_file(std::ptr::null_mut(), name.as_ptr(), b"x".as_ptr(), 1)
            },
            -1
        );
        assert!(unsafe { CStr::from_ptr(ozip_last_error()) }
            .to_string_lossy()
            .contains("null handle"));

        let h = unsafe { ozip_xar_writer_new(0) };
        assert!(!h.is_null());
        // Invalid UTF-8 in the entry name.
        let bad = [0xFFu8, 0xFE, 0];
        assert_eq!(
            unsafe { ozip_xar_writer_add_file(h, bad.as_ptr().cast(), b"x".as_ptr(), 1) },
            -1
        );
        assert!(unsafe { CStr::from_ptr(ozip_last_error()) }
            .to_string_lossy()
            .contains("UTF-8"));
        // Empty data with a NULL pointer is legal (zero-length file).
        assert_eq!(
            unsafe { ozip_xar_writer_add_file(h, name.as_ptr(), std::ptr::null(), 0) },
            0
        );
        unsafe { ozip_xar_writer_close(h) };
        // NULL close is a no-op.
        unsafe { ozip_xar_writer_close(std::ptr::null_mut()) };
    }

    #[test]
    fn unknown_codec_sets_last_error() {
        let name = CString::new("nope").unwrap();
        let mut out_len = 0_usize;
        let ptr = unsafe { ozip_compress(name.as_ptr(), b"".as_ptr(), 0, 1, &mut out_len) };
        assert!(ptr.is_null());
        let err = unsafe { std::ffi::CStr::from_ptr(ozip_last_error()) }
            .to_string_lossy()
            .into_owned();
        assert!(err.contains("unknown codec 'nope'"), "{err}");
        assert!(err.contains("zstd"), "{err}");
    }

    #[test]
    fn unknown_length_decodes_all_codecs() {
        for codec in ["zstd", "bzip2", "bzip3", "lzma"] {
            let name = CString::new(codec).unwrap();
            let data = sample(5000);
            let mut out_len = 0_usize;
            let ptr =
                unsafe { ozip_compress(name.as_ptr(), data.as_ptr(), data.len(), 6, &mut out_len) };
            assert!(!ptr.is_null());
            let mut dec_len = 0_usize;
            let dec =
                unsafe { ozip_decompress(name.as_ptr(), ptr, out_len, usize::MAX, &mut dec_len) };
            assert!(!dec.is_null(), "{codec}: {}", unsafe {
                std::ffi::CStr::from_ptr(ozip_last_error()).to_string_lossy()
            });
            assert_eq!(
                unsafe { std::slice::from_raw_parts(dec, dec_len) },
                data.as_slice(),
                "{codec} unknown-length decode"
            );
            unsafe { ozip_free(ptr, out_len) };
            unsafe { ozip_free(dec, dec_len) };
        }
    }

    #[test]
    fn new_lzma_family_codecs_roundtrip_and_unknown_length() {
        let data = sample(20_000);
        for name in [
            "lzma1:lc=3,lp=0,pb=2,dict=4194304",
            "lzma1:lc=2,lp=1,pb=1,dict=65536,optimal=1",
            "lzma2:lc=3,lp=0,pb=2,dict=8388608,standalone=1",
            "lzma2:lc=3,lp=0,pb=2,dict=65536,standalone=0",
            "lzma-alone:lc=3,lp=0,pb=2,dict=4194304,size=unknown",
            "lzma-alone:lc=3,lp=0,pb=2,dict=65536",
            "lzip",
        ] {
            roundtrip(name, 5, &data);
        }
        for name in [
            "lzma-alone:lc=3,lp=0,pb=2,dict=4194304,size=unknown",
            "lzma2:lc=3,lp=0,pb=2,dict=8388608,standalone=1",
            "lzma1:lc=3,lp=0,pb=2,dict=4194304,eopm=1",
            "lzip",
        ] {
            let cname = CString::new(name).unwrap();
            let mut out_len = 0_usize;
            let ptr = unsafe {
                ozip_compress(cname.as_ptr(), data.as_ptr(), data.len(), 5, &mut out_len)
            };
            assert!(!ptr.is_null(), "{name} compress: {}", unsafe {
                std::ffi::CStr::from_ptr(ozip_last_error()).to_string_lossy()
            });
            let mut dec_len = 0_usize;
            let dec =
                unsafe { ozip_decompress(cname.as_ptr(), ptr, out_len, usize::MAX, &mut dec_len) };
            assert!(!dec.is_null(), "{name} unknown decode: {}", unsafe {
                std::ffi::CStr::from_ptr(ozip_last_error()).to_string_lossy()
            });
            assert_eq!(
                unsafe { std::slice::from_raw_parts(dec, dec_len) },
                data.as_slice(),
                "{name}"
            );
            unsafe { ozip_free(ptr, out_len) };
            unsafe { ozip_free(dec, dec_len) };
        }
    }

    #[test]
    fn lzma2_standalone_property_byte_matches_ruby_formula() {
        let name = CString::new("lzma2:lc=3,lp=0,pb=2,dict=8388608,standalone=1").unwrap();
        let data = sample(100);
        let mut out_len = 0_usize;
        let ptr =
            unsafe { ozip_compress(name.as_ptr(), data.as_ptr(), data.len(), 5, &mut out_len) };
        assert!(!ptr.is_null());
        let encoded = unsafe { std::slice::from_raw_parts(ptr, out_len) };
        assert_eq!(encoded[0], 22, "8 MiB LZMA2 property byte");
        unsafe { ozip_free(ptr, out_len) };
    }

    #[test]
    fn filters_ruby_compat_and_checksums() {
        use std::ffi::CStr;
        let input = b"\xE8\x00\x00\x00\x00";
        let name = CString::new("bcj-x86").unwrap();
        let mut out_len = 0_usize;
        let ptr = unsafe {
            ozip_filter(
                name.as_ptr(),
                1,
                0,
                input.as_ptr(),
                input.len(),
                &mut out_len,
            )
        };
        assert!(!ptr.is_null(), "{}", unsafe {
            CStr::from_ptr(ozip_last_error()).to_string_lossy()
        });
        assert_eq!(
            unsafe { std::slice::from_raw_parts(ptr, out_len) },
            b"\xE8\x05\x00\x00\x00"
        );
        let mut back_len = 0_usize;
        let back = unsafe { ozip_filter(name.as_ptr(), 0, 0, ptr, out_len, &mut back_len) };
        assert!(!back.is_null());
        assert_eq!(unsafe { std::slice::from_raw_parts(back, back_len) }, input);
        unsafe { ozip_free(ptr, out_len) };
        unsafe { ozip_free(back, back_len) };

        // checksum raw state: CRC32("123456789") final = 0xCBF43926
        let cname = CString::new("crc32").unwrap();
        let mut state = [0u8; 8];
        state[..4].copy_from_slice(&u32::MAX.to_le_bytes());
        let mut out = [0u8; 8];
        let chunks: [&[u8]; 2] = [b"1234", b"56789"];
        for chunk in chunks {
            let rc = unsafe {
                ozip_checksum_update(
                    cname.as_ptr(),
                    state.as_ptr(),
                    chunk.as_ptr(),
                    chunk.len(),
                    out.as_mut_ptr(),
                )
            };
            assert_eq!(rc, 0);
            state = out;
        }
        let raw = u32::from_le_bytes(state[..4].try_into().unwrap());
        assert_eq!(!raw, 0xCBF4_3926);

        let c64 = CString::new("crc64").unwrap();
        let mut state64 = [0u8; 8];
        state64.copy_from_slice(&u64::MAX.to_le_bytes());
        let rc = unsafe {
            ozip_checksum_update(
                c64.as_ptr(),
                state64.as_ptr(),
                b"123456789".as_ptr(),
                9,
                out.as_mut_ptr(),
            )
        };
        assert_eq!(rc, 0);
        let raw64 = u64::from_le_bytes(out);
        assert_eq!(!raw64, 0x995D_C9BB_DF19_39FA);
    }

    #[test]
    fn lzma2_decode_reports_consumed_bytes() {
        let data = sample(5000);
        let opts = omnizip::lzma::LzmaOptions {
            dict_size: 1 << 16,
            ..Default::default()
        };
        let stream = omnizip::lzma::encode_lzma2_stream_with_options(&data, &opts).unwrap();
        let mut with_trailing = stream.clone();
        with_trailing.extend_from_slice(b"TRAILING-PADDING-CHECK");
        let mut consumed = 0_usize;
        let mut out_len = 0_usize;
        let ptr = unsafe {
            ozip_lzma2_decode(
                0,
                1 << 16,
                with_trailing.as_ptr(),
                with_trailing.len(),
                &mut consumed,
                &mut out_len,
            )
        };
        assert!(!ptr.is_null(), "{}", unsafe {
            std::ffi::CStr::from_ptr(ozip_last_error()).to_string_lossy()
        });
        assert_eq!(consumed, stream.len());
        assert_eq!(
            unsafe { std::slice::from_raw_parts(ptr, out_len) },
            data.as_slice()
        );
        unsafe { ozip_free(ptr, out_len) };
    }

    #[test]
    fn xz_delta_handle_is_stateful() {
        let data: Vec<u8> = (0..600u32).map(|i| (i * 3) as u8).collect();
        let enc = unsafe { ozip_xz_delta_new(4) };
        let dec = unsafe { ozip_xz_delta_new(4) };
        assert!(!enc.is_null() && !dec.is_null());
        let mut out_len = 0_usize;
        let e1 = unsafe { ozip_xz_delta_process(enc, 1, data.as_ptr(), 300, &mut out_len) };
        assert!(!e1.is_null());
        let e1v = unsafe { std::slice::from_raw_parts(e1, out_len) }.to_vec();
        unsafe { ozip_free(e1, out_len) };
        let e2 = unsafe { ozip_xz_delta_process(enc, 1, data[300..].as_ptr(), 300, &mut out_len) };
        assert!(!e2.is_null());
        let e2v = unsafe { std::slice::from_raw_parts(e2, out_len) }.to_vec();
        unsafe { ozip_free(e2, out_len) };

        let d1 = unsafe { ozip_xz_delta_process(dec, 0, e1v.as_ptr(), e1v.len(), &mut out_len) };
        assert!(!d1.is_null());
        let d1v = unsafe { std::slice::from_raw_parts(d1, out_len) }.to_vec();
        unsafe { ozip_free(d1, out_len) };
        let d2 = unsafe { ozip_xz_delta_process(dec, 0, e2v.as_ptr(), e2v.len(), &mut out_len) };
        assert!(!d2.is_null());
        let d2v = unsafe { std::slice::from_raw_parts(d2, out_len) }.to_vec();
        unsafe { ozip_free(d2, out_len) };
        let mut joined = d1v;
        joined.extend_from_slice(&d2v);
        assert_eq!(joined, data);
        unsafe {
            ozip_xz_delta_close(enc);
            ozip_xz_delta_close(dec);
        }
    }

    #[test]
    fn bcj2_decode_ffi_passes_through_no_branch_stream() {
        let main = b"plain x86 bytes without branches";
        let mut out_len = 0_usize;
        let out = unsafe {
            ozip_bcj2_decode(
                main.as_ptr(),
                main.len(),
                std::ptr::null(),
                0,
                std::ptr::null(),
                0,
                std::ptr::null(),
                0,
                0x1000,
                main.len(),
                &mut out_len,
            )
        };
        assert!(!out.is_null());
        assert_eq!(unsafe { std::slice::from_raw_parts(out, out_len) }, main);
        unsafe { ozip_free(out, out_len) };
    }

    #[test]
    fn wrong_expected_len_errors() {
        let name = CString::new("zstd").unwrap();
        let data = sample(1000);
        let mut out_len = 0_usize;
        let ptr =
            unsafe { ozip_compress(name.as_ptr(), data.as_ptr(), data.len(), 3, &mut out_len) };
        assert!(!ptr.is_null());
        let mut dec_len = 0_usize;
        let dec = unsafe { ozip_decompress(name.as_ptr(), ptr, out_len, 999, &mut dec_len) };
        assert!(dec.is_null());
        let err = unsafe { std::ffi::CStr::from_ptr(ozip_last_error()) }
            .to_string_lossy()
            .into_owned();
        assert!(
            err.to_lowercase().contains("length") || err.to_lowercase().contains("size"),
            "{err}"
        );
        unsafe { ozip_free(ptr, out_len) };
    }

    #[test]
    fn arch_extract_policy_knobs_are_enforced() {
        use std::ffi::CStr;
        let bytes = zip_archive();
        let h = unsafe { ozip_arch_open(bytes.as_ptr(), bytes.len(), std::ptr::null()) };
        assert!(!h.is_null());
        let dir = std::env::temp_dir().join(format!("ozip-ffi-policy-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let cdir = CString::new(dir.to_string_lossy().as_bytes()).unwrap();
        let mut cfg = OzipExtractPolicy {
            max_entries: 1,
            max_total_size: -1,
            max_entry_size: -1,
            max_ratio: -1,
            ratio_grace_bytes: 0,
            allow_flags: 0,
        };
        assert_eq!(unsafe { ozip_arch_set_extract_policy(h, &cfg) }, 0);
        assert_eq!(unsafe { ozip_arch_extract_to(h, cdir.as_ptr()) }, -1);
        let err = unsafe { CStr::from_ptr(ozip_last_error()) }
            .to_string_lossy()
            .into_owned();
        assert!(err.contains("entry limit"), "{err}");

        cfg.max_entries = -1;
        cfg.max_total_size = 1000;
        assert_eq!(unsafe { ozip_arch_set_extract_policy(h, &cfg) }, 0);
        assert_eq!(unsafe { ozip_arch_extract_to(h, cdir.as_ptr()) }, -1);
        let err = unsafe { CStr::from_ptr(ozip_last_error()) }
            .to_string_lossy()
            .into_owned();
        assert!(err.contains("budget"), "{err}");

        cfg.max_total_size = -1;
        assert_eq!(unsafe { ozip_arch_set_extract_policy(h, &cfg) }, 0);
        assert_eq!(unsafe { ozip_arch_extract_to(h, cdir.as_ptr()) }, 0);
        assert!(dir.join("a.bin").exists());
        let _ = std::fs::remove_dir_all(&dir);
        unsafe { ozip_arch_close(h) };
        assert_eq!(
            unsafe { ozip_arch_set_extract_policy(std::ptr::null_mut(), &cfg) },
            -1
        );
    }
}
