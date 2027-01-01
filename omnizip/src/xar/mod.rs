//! XAR archive container — : the 28-byte
//! header (`xar!` magic, both-endian tolerant size/version, BE u64
//! TOC lengths, checksum algorithm), the zlib-compressed XML table of
//! contents parsed and generated through the in-crate XML reader/writer,
//! and the heap with per-file compression + SHA-1
//! extracted/archived checksums. Symlinks, directories, and nested
//! trees round-trip; creation is deterministic (fixed element order,
//! fixed creation-time from `WriteOptions`).
#![forbid(unsafe_code)]

pub mod reader;
pub mod toc;
pub mod writer;
pub mod xml;

/// `xar!`
pub const MAGIC: [u8; 4] = [0x78, 0x61, 0x72, 0x21];
/// Fixed header size (magic 4 + size 2 + version 2 + toc sizes 16 + alg 4).
pub const HEADER_SIZE: usize = 28;

/// Checksum algorithms (header field).
pub mod cksum {
    pub const NONE: u32 = 0;
    pub const SHA1: u32 = 1;
    pub const MD5: u32 = 2;
}

/// Encoding styles used in `<encoding style=…/>`.
pub const ENCODING_NONE: &str = "application/octet-stream";
pub const ENCODING_GZIP: &str = "application/x-gzip";
pub const ENCODING_BZIP2: &str = "application/x-bzip2";
pub const ENCODING_LZMA: &str = "application/x-lzma";
pub const ENCODING_XZ: &str = "application/x-xz";

/// The parsed XAR header.
#[derive(Clone, Copy, Debug)]
pub struct XarHeader {
    pub toc_compressed_size: u64,
    pub toc_uncompressed_size: u64,
    pub checksum_algorithm: u32,
}

/// Parse the header; `data` must be ≥ [`HEADER_SIZE`].
pub fn parse_header(data: &[u8]) -> Result<XarHeader, crate::archive_core::ArchiveError> {
    use crate::archive_core::ArchiveError;
    let h = data
        .get(..HEADER_SIZE)
        .ok_or_else(|| ArchiveError::InvalidArchive("xar: header too short".into()))?;
    if h[0..4] != MAGIC {
        return Err(ArchiveError::InvalidArchive("xar: invalid magic".into()));
    }
    Ok(XarHeader {
        toc_compressed_size: u64::from_be_bytes(h[8..16].try_into().expect("8")),
        toc_uncompressed_size: u64::from_be_bytes(h[16..24].try_into().expect("8")),
        checksum_algorithm: u32::from_be_bytes(h[24..28].try_into().expect("4")),
    })
}

/// zlib (RFC 1950) compress: 2-byte header + raw deflate + adler32.
pub fn zlib_compress(data: &[u8]) -> Result<Vec<u8>, crate::archive_core::ArchiveError> {
    use crate::archive_core::ArchiveError;
    let raw = crate::libdeflate::deflate_dynamic::deflate_dynamic_huffman(data)
        .map_err(|e| ArchiveError::InvalidArchive(format!("deflate: {e}")))?
        .unwrap_or_else(|| {
            crate::libdeflate::deflate::deflate_stored(data).unwrap_or_else(|_| data.to_vec())
        });
    let mut out = Vec::with_capacity(raw.len() + 6);
    out.push(0x78);
    out.push(0x9C); // default compression, no dict, FCHECK bits valid
    out.extend_from_slice(&raw);
    out.extend_from_slice(&adler32(data).to_be_bytes());
    Ok(out)
}

/// zlib decompress: verify the adler32 trailer, inflate the body.
pub fn zlib_decompress(data: &[u8]) -> Result<Vec<u8>, crate::archive_core::ArchiveError> {
    use crate::archive_core::ArchiveError;
    if data.len() < 6 || data[0] & 0x0F != 8 {
        // Not zlib-wrapped: accept raw deflate as a fallback (some
        // writers emit it).
        return inflate_all(data);
    }
    let body = &data[2..data.len() - 4];
    let stored = u32::from_be_bytes(
        data[data.len() - 4..]
            .try_into()
            .map_err(|_| ArchiveError::InvalidArchive("xar: bad zlib trailer".into()))?,
    );
    let out = inflate_all(body)?;
    if adler32(&out) != stored {
        return Err(ArchiveError::Checksum("xar: zlib adler32 mismatch".into()));
    }
    Ok(out)
}

/// Like [`zlib_decompress`] but refuses to produce more than
/// `max_output` bytes (bounded reads: XAR TOC and compressed entries).
///
/// # Errors
///
/// [`ArchiveError::InvalidArchive`] on malformed input, or
/// [`ArchiveError::Security`] when the output would exceed `max_output`.
pub fn zlib_decompress_limited(
    data: &[u8],
    max_output: usize,
) -> Result<Vec<u8>, crate::archive_core::ArchiveError> {
    use crate::archive_core::ArchiveError;
    if data.len() < 6 || data[0] & 0x0F != 8 {
        return inflate_all_limited(data, max_output);
    }
    let body = &data[2..data.len() - 4];
    let stored = u32::from_be_bytes(
        data[data.len() - 4..]
            .try_into()
            .map_err(|_| ArchiveError::InvalidArchive("xar: bad zlib trailer".into()))?,
    );
    let out = inflate_all_limited(body, max_output)?;
    if adler32(&out) != stored {
        return Err(ArchiveError::Checksum("xar: zlib adler32 mismatch".into()));
    }
    Ok(out)
}

fn inflate_all(data: &[u8]) -> Result<Vec<u8>, crate::archive_core::ArchiveError> {
    use crate::archive_core::ArchiveError;
    // The hint only sizes the first allocation; inflate's expansion
    // cap (1032× the input) is unreachable by valid streams, so one
    // call suffices (no growing-hint ladder — it was also a 32-bit
    // compile error: `1usize << 32` overflows on arm).
    let hint = (data.len() * 6).max(64);
    crate::libdeflate::inflate::inflate(data, hint)
        .map_err(|e| ArchiveError::InvalidArchive(format!("inflate: {e}")))
}

fn inflate_all_limited(
    data: &[u8],
    max_output: usize,
) -> Result<Vec<u8>, crate::archive_core::ArchiveError> {
    use crate::archive_core::ArchiveError;
    let hint = (data.len() * 6).max(64);
    crate::libdeflate::inflate::inflate_with_limit(data, hint, max_output).map_err(|e| {
        let msg = e.to_string();
        if msg.contains("-byte limit") {
            ArchiveError::Security(format!("xar inflate: {msg}"))
        } else {
            ArchiveError::InvalidArchive(format!("inflate: {e}"))
        }
    })
}

/// RFC 1950 adler32.
#[must_use]
pub fn adler32(data: &[u8]) -> u32 {
    const MOD: u32 = 65_521;
    let (mut a, mut b) = (1u32, 0u32);
    for chunk in data.chunks(5552) {
        for &byte in chunk {
            a += u32::from(byte);
            b += a;
        }
        a %= MOD;
        b %= MOD;
    }
    (b << 16) | a
}
