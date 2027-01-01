//! bzip3 block codec (both directions).
//!
//! A block is either:
//! * **small** (`orig_size < 64`): `crc32: u32`, `bwt_index: u32 = 0xFFFFFFFF`,
//!   raw bytes; or
//! * **regular**: `crc32: u32`, `bwt_index: u32`, `model: u8`,
//!   optional `lzp_size` / `rle_size` fields (in that order), and the
//!   context-mixing coded payload.
//!
//! All integer fields are little-endian.

use crate::codecs::{CodecId, OmnizipError};

use super::bwt;
use super::cm::{self, CmModel};
use super::crc32::crc32;
use super::lzp;
use super::rle;
use super::{bz3_bound, MAX_BLOCK_SIZE, MIN_BLOCK_SIZE};

const MODEL_LZP: u8 = 0x02;
const MODEL_RLE: u8 = 0x04;
const SMALL_BLOCK_MARKER: u32 = 0xFFFF_FFFF;

fn decode_err(reason: impl Into<String>) -> OmnizipError {
    OmnizipError::decode_failed(CodecId::BZIP3, reason)
}

fn encode_err(reason: impl Into<String>) -> OmnizipError {
    OmnizipError::encode_failed(CodecId::BZIP3, reason)
}

#[inline]
fn read_u32(data: &[u8], off: usize) -> Option<u32> {
    let bytes = data.get(off..off + 4)?;
    Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

/// Encode one bzip3 block (raw block payload, without the 8-byte chunk
/// framing). `data.len()` must not exceed `block_size`.
pub fn encode_block(data: &[u8], block_size: usize) -> Result<Vec<u8>, OmnizipError> {
    if block_size < MIN_BLOCK_SIZE || block_size > MAX_BLOCK_SIZE {
        return Err(encode_err(format!(
            "block size {block_size} outside [{MIN_BLOCK_SIZE}, {MAX_BLOCK_SIZE}]"
        )));
    }
    if data.len() > block_size {
        return Err(encode_err(format!(
            "block input {} exceeds block size {block_size}",
            data.len()
        )));
    }
    let crc = crc32(data);

    if data.len() < 64 {
        let mut out = Vec::with_capacity(data.len() + 8);
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&SMALL_BLOCK_MARKER.to_le_bytes());
        out.extend_from_slice(data);
        return Ok(out);
    }

    let mut current: Vec<u8> = data.to_vec();
    let mut model = 0u8;
    let mut lzp_size = 0usize;
    let mut rle_size = 0usize;

    // Back-to-front pipeline: RLE, then LZP, then BWT + CM.
    let rle_out = rle::compress(&current);
    if rle_out.len() < current.len() {
        current = rle_out;
        model |= MODEL_RLE;
        rle_size = current.len();
    }

    if let Some(lzp_out) = lzp::compress(&current) {
        if !lzp_out.is_empty() && lzp_out.len() < current.len() {
            current = lzp_out;
            model |= MODEL_LZP;
            lzp_size = current.len();
        }
    }

    let (transformed, bwt_index) = bwt::encode(&current);
    let mut cm_model = CmModel::new();
    let payload = cm::encode(&transformed, &mut cm_model);

    let header_len =
        9 + if model & MODEL_LZP != 0 { 4 } else { 0 } + if model & MODEL_RLE != 0 { 4 } else { 0 };
    let total = header_len + payload.len();
    if total > bz3_bound(block_size) {
        return Err(encode_err(format!(
            "encoded block {total} exceeds bound {} for block size {block_size}",
            bz3_bound(block_size)
        )));
    }

    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&bwt_index.to_le_bytes());
    out.push(model);
    if model & MODEL_LZP != 0 {
        let sz = u32::try_from(lzp_size).map_err(|_| encode_err("lzp size overflow"))?;
        out.extend_from_slice(&sz.to_le_bytes());
    }
    if model & MODEL_RLE != 0 {
        let sz = u32::try_from(rle_size).map_err(|_| encode_err("rle size overflow"))?;
        out.extend_from_slice(&sz.to_le_bytes());
    }
    out.extend_from_slice(&payload);
    Ok(out)
}

/// Decode one bzip3 block payload.
///
/// `block` is exactly the `compressed_size` bytes of the chunk (without
/// the 8-byte chunk header). Output must be exactly `orig_size` bytes;
/// `block_size` is the maximum block size declared by the stream
/// header.
pub fn decode_block(
    block: &[u8],
    orig_size: usize,
    block_size: usize,
) -> Result<Vec<u8>, OmnizipError> {
    if block_size < MIN_BLOCK_SIZE || block_size > MAX_BLOCK_SIZE {
        return Err(decode_err(format!(
            "block size {block_size} outside [{MIN_BLOCK_SIZE}, {MAX_BLOCK_SIZE}]"
        )));
    }
    if orig_size > block_size {
        return Err(decode_err("original size exceeds declared block size"));
    }
    let compressed_size = block.len();
    if compressed_size < 8 {
        return Err(decode_err("block shorter than 8-byte header"));
    }
    if compressed_size > bz3_bound(block_size) {
        return Err(decode_err("compressed size exceeds block bound"));
    }

    let crc_stored = read_u32(block, 0).ok_or_else(|| decode_err("missing crc"))?;
    let bwt_raw = read_u32(block, 4).ok_or_else(|| decode_err("missing bwt index"))?;

    if bwt_raw == SMALL_BLOCK_MARKER {
        let payload = &block[8..];
        // Reference accepts unencoded blocks up to 64 bytes and requires
        // the payload length to match the chunk's orig_size.
        if payload.len() > 64 || payload.len() != orig_size {
            return Err(decode_err("malformed small block"));
        }
        if crc32(payload) != crc_stored {
            return Err(decode_err("crc32 mismatch in small block"));
        }
        return Ok(payload.to_vec());
    }

    if compressed_size < 9 {
        return Err(decode_err("regular block shorter than 9-byte header"));
    }
    if bwt_raw >= 0x8000_0000 {
        return Err(decode_err("negative bwt index"));
    }
    let model = block[8];
    let has_lzp = model & MODEL_LZP != 0;
    let has_rle = model & MODEL_RLE != 0;
    let header_len = 9 + if has_lzp { 4 } else { 0 } + if has_rle { 4 } else { 0 };
    if compressed_size < header_len {
        return Err(decode_err("block shorter than declared header fields"));
    }

    let mut off = 9usize;
    let lzp_size = if has_lzp {
        let v = read_u32(block, off).ok_or_else(|| decode_err("missing lzp size"))?;
        off += 4;
        Some(v as usize)
    } else {
        None
    };
    let rle_size = if has_rle {
        let v = read_u32(block, off).ok_or_else(|| decode_err("missing rle size"))?;
        off += 4;
        Some(v as usize)
    } else {
        None
    };
    debug_assert_eq!(off, header_len);

    // Every intermediate filter size must stay within a small margin of
    // the block's original size: the reference encoder only adopts a
    // filter when it shrinks the data, and the spec's bound for produced
    // blocks is bz3_bound(orig_size). This rejects attacker-inflated
    // intermediate sizes that would otherwise force large allocations
    // and decoding work from a tiny input.
    let intermediate_limit = bz3_bound(orig_size);
    if let Some(v) = lzp_size {
        if v < 4 || v > intermediate_limit {
            return Err(decode_err("lzp size out of range"));
        }
    }
    if let Some(v) = rle_size {
        if v > intermediate_limit {
            return Err(decode_err("rle size out of range"));
        }
    }
    for value in [lzp_size, rle_size].into_iter().flatten() {
        if value > bz3_bound(block_size) {
            return Err(decode_err("filter size exceeds block bound"));
        }
    }

    let size_before_bwt = match (lzp_size, rle_size) {
        (Some(v), _) => v,
        (None, Some(v)) => v,
        (None, None) => orig_size,
    };

    // Validate the BWT primary index before doing any heavy work.
    let bwt_index = bwt_raw;
    let bwt_valid = match size_before_bwt {
        0 => bwt_index == 0,
        1 => bwt_index == 1,
        n => bwt_index >= 1 && (bwt_index as usize) <= n,
    };
    if !bwt_valid {
        return Err(decode_err("bwt index out of range"));
    }

    // Entropy decode.
    let payload = &block[off..];
    let mut cm_model = CmModel::new();
    let transformed = cm::decode(payload, size_before_bwt, &mut cm_model);

    // Inverse BWT.
    let mut data = bwt::decode(&transformed, bwt_index).map_err(decode_err)?;
    if data.len() != size_before_bwt {
        return Err(decode_err("bwt output length mismatch"));
    }

    // Undo LZP.
    if has_lzp {
        let expected = rle_size.unwrap_or(orig_size);
        let restored = lzp::decompress(&data, expected).map_err(decode_err)?;
        if restored.len() != expected {
            return Err(decode_err("lzp output length mismatch"));
        }
        data = restored;
    }

    // Undo RLE.
    if has_rle {
        let restored = rle::decompress(&data, orig_size).map_err(decode_err)?;
        data = restored;
    }

    if data.len() != orig_size {
        return Err(decode_err(format!(
            "decoded block length {} != declared {orig_size}",
            data.len()
        )));
    }
    if crc32(&data) != crc_stored {
        return Err(decode_err("crc32 mismatch"));
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::encode_block;
    use crate::bzip3::crc32::crc32 as bz3_crc32;

    #[test]
    fn encode_block_validates_sizes() {
        assert!(encode_block(b"x", 100).is_err());
        let small = encode_block(b"hello", super::MIN_BLOCK_SIZE).expect("small block");
        assert_eq!(small.len(), 8 + 5);
        assert_eq!(&small[4..8], &[0xFF, 0xFF, 0xFF, 0xFF]);
    }

    #[test]
    fn small_block_has_crc_marker_and_payload() {
        let block = encode_block(b"hello bzip3", super::MIN_BLOCK_SIZE).expect("small");
        assert_eq!(block.len(), 8 + 11);
        assert_eq!(&block[8..], b"hello bzip3");
        let crc = u32::from_le_bytes([block[0], block[1], block[2], block[3]]);
        assert_eq!(crc, bz3_crc32(b"hello bzip3"));
    }
}
