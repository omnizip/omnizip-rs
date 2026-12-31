//! OAB (Outlook Offline Address Book) format, ported from
//! `lib/omnizip/formats/oab/{decompressor,compressor}.rb`.
//!
//! Full files (version 3.1) and incremental patches (version 3.2) are a
//! sequence of 16-byte-header blocks; compressed blocks carry raw LZX
//! streams. Blocks are emitted uncompressed when LZX compression is not
//! available or does not shrink the data.

use crate::cab::lzx::LzxDecoder;
use crate::format_support::crc32::crc32;
use crate::format_support::error::{Error, Result};

/// Major version expected in OAB headers.
pub const VERSION_HI: u32 = 3;
/// Minor version for full files.
pub const VERSION_LO_FULL: u32 = 1;
/// Minor version for incremental patch files.
pub const VERSION_LO_PATCH: u32 = 2;

const FULL_HEADER_SIZE: usize = 16;
const BLOCK_HEADER_SIZE: usize = 16;
const PATCH_HEADER_SIZE: usize = 28;
const PATCH_BLOCK_HEADER_SIZE: usize = 20;

fn u32le(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        data[offset],
        data[offset + 1],
        data[offset + 2],
        data[offset + 3],
    ])
}

fn window_bits_for(block_size: usize) -> u32 {
    let mut bits = 17u32;
    while bits < 25 && (1usize << bits) < block_size {
        bits += 1;
    }
    bits
}

fn invalid(field: &'static str, value: u32) -> Error {
    Error::InvalidField { field, value }
}

/// Decompress a full (version 3.1) OAB file.
///
/// # Errors
///
/// Returns structure/CRC errors for malformed input and propagates LZX
/// decoder errors for compressed blocks.
pub fn decompress_full(data: &[u8]) -> Result<Vec<u8>> {
    let header = data
        .get(..FULL_HEADER_SIZE)
        .ok_or(Error::UnexpectedEof { what: "OAB header" })?;
    let version_hi = u32le(header, 0);
    let version_lo = u32le(header, 4);
    let block_max = u32le(header, 8) as usize;
    let target_size = u32le(header, 12) as usize;
    if version_hi != VERSION_HI || version_lo != VERSION_LO_FULL {
        return Err(invalid("OAB full header version", version_lo));
    }
    if block_max == 0 {
        return Err(invalid("OAB block_max", 0));
    }

    let mut cursor = FULL_HEADER_SIZE;
    let mut remaining = target_size;
    let mut out = Vec::with_capacity(target_size.min(64 * 1024 * 1024));
    while remaining > 0 {
        let block = data
            .get(cursor..cursor + BLOCK_HEADER_SIZE)
            .ok_or(Error::UnexpectedEof {
                what: "OAB block header",
            })?;
        cursor += BLOCK_HEADER_SIZE;
        let flags = u32le(block, 0);
        let compressed_size = u32le(block, 4) as usize;
        let uncompressed_size = u32le(block, 8) as usize;
        let expected_crc = u32le(block, 12);
        if uncompressed_size > block_max || uncompressed_size > remaining || flags > 1 {
            return Err(invalid("OAB block header", flags));
        }
        let payload = data
            .get(cursor..cursor.saturating_add(compressed_size))
            .ok_or(Error::UnexpectedEof {
                what: "OAB block data",
            })?;
        cursor += compressed_size;
        if flags == 0 {
            if compressed_size != uncompressed_size {
                return Err(invalid(
                    "OAB uncompressed block size",
                    compressed_size as u32,
                ));
            }
            if crc32(payload) != expected_crc {
                return Err(invalid("OAB block CRC", crc32(payload)));
            }
            out.extend_from_slice(payload);
            remaining -= uncompressed_size;
        } else {
            let bits = window_bits_for(uncompressed_size);
            let mut decoder = LzxDecoder::new(payload, bits, 0, uncompressed_size, false)?;
            let decoded = decoder.decode_folder()?;
            if crc32(&decoded) != expected_crc {
                return Err(invalid("OAB block CRC", crc32(&decoded)));
            }
            out.extend_from_slice(&decoded);
            remaining = remaining.saturating_sub(uncompressed_size);
        }
    }
    Ok(out)
}

/// Decompress an incremental OAB patch (version 3.2) against `base`.
///
/// # Errors
///
/// Returns structure/CRC errors for malformed input and propagates LZX
/// decoder errors for compressed blocks.
pub fn decompress_incremental(patch: &[u8], base: &[u8]) -> Result<Vec<u8>> {
    let header = patch.get(..PATCH_HEADER_SIZE).ok_or(Error::UnexpectedEof {
        what: "OAB patch header",
    })?;
    let version_hi = u32le(header, 0);
    let version_lo = u32le(header, 4);
    let raw_block_max = u32le(header, 8) as usize;
    let target_size = u32le(header, 16) as usize;
    if version_hi != VERSION_HI || version_lo != VERSION_LO_PATCH {
        return Err(invalid("OAB patch header version", version_lo));
    }
    let block_max = raw_block_max.max(16);

    let mut cursor = PATCH_HEADER_SIZE;
    let mut base_cursor = 0usize;
    let mut remaining = target_size;
    let mut out = Vec::with_capacity(target_size.min(64 * 1024 * 1024));
    while remaining > 0 {
        let block =
            patch
                .get(cursor..cursor + PATCH_BLOCK_HEADER_SIZE)
                .ok_or(Error::UnexpectedEof {
                    what: "OAB patch block header",
                })?;
        cursor += PATCH_BLOCK_HEADER_SIZE;
        let flags = u32le(block, 0);
        let patch_size = u32le(block, 4) as usize;
        let block_target = u32le(block, 8) as usize;
        let source_size = u32le(block, 12) as usize;
        let expected_crc = u32le(block, 16);
        if block_target > block_max
            || block_target > remaining
            || source_size > block_max
            || flags > 1
        {
            return Err(invalid("OAB patch block header", flags));
        }
        let payload =
            patch
                .get(cursor..cursor.saturating_add(patch_size))
                .ok_or(Error::UnexpectedEof {
                    what: "OAB patch block data",
                })?;
        cursor += patch_size;
        if flags == 0 {
            if crc32(payload) != expected_crc {
                return Err(invalid("OAB patch block CRC", crc32(payload)));
            }
            out.extend_from_slice(payload);
        } else {
            let reference = base
                .get(base_cursor..base_cursor.saturating_add(source_size))
                .ok_or(Error::UnexpectedEof {
                    what: "OAB patch base data",
                })?;
            base_cursor += reference.len();
            let window_size = ((source_size + 32_767) & !32_767) + block_target;
            let bits = window_bits_for(window_size);
            let mut decoder = LzxDecoder::new(payload, bits, 0, block_target, false)?;
            let decoded = decoder.decode_folder()?;
            if crc32(&decoded) != expected_crc {
                return Err(invalid("OAB patch block CRC", crc32(&decoded)));
            }
            out.extend_from_slice(&decoded);
        }
        remaining -= block_target;
    }
    Ok(out)
}

/// Compress `data` into a full (version 3.1) OAB file.
///
/// Blocks are emitted uncompressed: valid for every decoder and
/// byte-deterministic.
///
/// # Errors
///
/// Returns an error when `block_size` is zero or the input exceeds
/// 4 GiB.
pub fn compress_full(data: &[u8], block_size: usize) -> Result<Vec<u8>> {
    if block_size == 0 {
        return Err(invalid("OAB block_size", 0));
    }
    let Ok(total) = u32::try_from(data.len()) else {
        return Err(invalid("OAB target_size", 0));
    };
    let mut out = Vec::new();
    out.extend_from_slice(&VERSION_HI.to_le_bytes());
    out.extend_from_slice(&VERSION_LO_FULL.to_le_bytes());
    out.extend_from_slice(&(block_size as u32).to_le_bytes());
    out.extend_from_slice(&total.to_le_bytes());
    for chunk in data.chunks(block_size) {
        out.extend_from_slice(&0u32.to_le_bytes()); // flags: uncompressed
        out.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
        out.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
        out.extend_from_slice(&crc32(chunk).to_le_bytes());
        out.extend_from_slice(chunk);
    }
    Ok(out)
}

/// Compress `target` into a simplified incremental OAB patch (version
/// 3.2) against `base`. Blocks are emitted uncompressed.
///
/// # Errors
///
/// Returns an error when the block size is zero or the inputs exceed
/// 4 GiB.
pub fn compress_incremental(target: &[u8], base: &[u8], block_size: usize) -> Result<Vec<u8>> {
    let effective_block = block_size.max(16);
    let (Ok(source_total), Ok(target_total)) =
        (u32::try_from(base.len()), u32::try_from(target.len()))
    else {
        return Err(invalid("OAB target_size", 0));
    };
    let mut out = Vec::new();
    out.extend_from_slice(&VERSION_HI.to_le_bytes());
    out.extend_from_slice(&VERSION_LO_PATCH.to_le_bytes());
    out.extend_from_slice(&(effective_block as u32).to_le_bytes());
    out.extend_from_slice(&source_total.to_le_bytes());
    out.extend_from_slice(&target_total.to_le_bytes());
    out.extend_from_slice(&crc32(base).to_le_bytes());
    out.extend_from_slice(&crc32(target).to_le_bytes());
    for chunk in target.chunks(effective_block) {
        out.extend_from_slice(&0u32.to_le_bytes()); // flags: uncompressed
        out.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
        out.extend_from_slice(&(chunk.len() as u32).to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // source_size
        out.extend_from_slice(&crc32(chunk).to_le_bytes());
        out.extend_from_slice(chunk);
    }
    Ok(out)
}
