//! PAR2 parity archives — standard PAR 2.0 packet format compatible
//! with par2cmdline: packet framing (`PAR2\0PKT` + length + MD5 of
//! set id‖type‖body + set id + type), main / file-description /
//! input-slice-checksum / recovery-slice / creator packets, slice
//! verification (MD5 + CRC-32), recovery-slice creation and repair
//! through Reed-Solomon over GF(2^16) (par2cmdline coefficients:
//! base = antilog of a log coprime to 65535, coefficient =
//! base^exponent, 16-bit little-endian symbols).
#![forbid(unsafe_code)]

pub mod crc64;
pub mod packet;
pub mod reedsolomon;
pub mod verify;

use crate::archive_core::ArchiveError;

/// 8-byte packet magic.
pub const PACKET_MAGIC: &[u8; 8] = b"PAR2\0PKT";
/// Packet header size.
pub const PACKET_HEADER_SIZE: usize = 64;

/// ASCII packet types (stored reversed on the wire).
pub mod packet_type {
    pub const MAIN: &[u8; 16] = b"PAR 2.0\0Main\0\0\0\0";
    pub const FILE_DESCRIPTION: &[u8; 16] = b"PAR 2.0\0FileDesc";
    pub const IFSC: &[u8; 16] = b"PAR 2.0\0IFSC\0\0\0\0";
    pub const RECOVERY: &[u8; 16] = b"PAR 2.0\0RecvSlic";
    pub const CREATOR: &[u8; 16] = b"PAR 2.0\0Creator\0";
}

/// A file tracked by a recovery set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackedFile {
    pub file_id: [u8; 16],
    pub name: String,
    pub length: u64,
    /// MD5 of the whole file (`hashfull` in the File Description packet).
    pub hash_full: [u8; 16],
    /// MD5 of the first 16 KiB (`hash16k`, equal to hash_full when the
    /// file is at most 16 KiB).
    pub hash16k: [u8; 16],
    /// Per-slice (crc32, md5) checks in IFSC order.
    pub slices: Vec<(u32, [u8; 16])>,
}

/// A parsed recovery set.
#[derive(Clone, Debug, Default)]
pub struct RecoverySet {
    pub set_id: [u8; 16],
    /// Slice (block) size in bytes.
    pub block_size: u64,
    /// Files in Main-packet order (the order recovery data was built
    /// over); includes any non-recoverable files listed after the
    /// recoverable count.
    pub files: Vec<TrackedFile>,
    /// Number of leading `files` entries in the Main packet's
    /// recoverable set.
    pub recoverable_count: usize,
    /// Recovery exponents present in this volume set, with their data.
    pub recovery: Vec<(u32, Vec<u8>)>,
}

/// Slice a byte buffer into fixed-size blocks (last block zero
/// padded).
#[must_use]
pub fn slice_blocks(data: &[u8], block_size: usize) -> Vec<Vec<u8>> {
    if data.is_empty() || block_size == 0 {
        return Vec::new();
    }
    data.chunks(block_size)
        .map(|c| {
            let mut b = c.to_vec();
            b.resize(block_size, 0);
            b
        })
        .collect()
}

/// The 16-byte file id (par2cmdline `DescriptionPacket::ComputeFileId`):
/// MD5 of (hash16k ‖ length-le-u64 ‖ name), where hash16k is the MD5
/// of the first 16 KiB of the file and name is the stored filename
/// (without a NUL terminator or padding).
#[must_use]
pub fn file_id(hash16k: &[u8; 16], length: u64, name: &str) -> [u8; 16] {
    let mut material = Vec::with_capacity(16 + 8 + name.len());
    material.extend_from_slice(hash16k);
    material.extend_from_slice(&length.to_le_bytes());
    material.extend_from_slice(name.as_bytes());
    crate::crypto::md5(&material)
}

/// Errors for the public API funnel through [`ArchiveError`].
pub(crate) fn invalid(reason: impl Into<String>) -> ArchiveError {
    ArchiveError::InvalidArchive(reason.into())
}
