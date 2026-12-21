//! PAR2 packet framing — write + parse the 64-byte header and typed
//! bodies (main, file description, IFSC, recovery slice), matching
//! the PAR 2.0 specification and par2cmdline byte layouts.
#![forbid(unsafe_code)]

use crate::archive_core::ArchiveError;
use crate::par2::{
    invalid, packet_type, RecoverySet, TrackedFile, PACKET_HEADER_SIZE, PACKET_MAGIC,
};
use std::collections::{HashMap, HashSet};

/// Serialize one packet: magic, length, MD5 over (set id ‖ type ‖
/// body), set id, type, body, 4-byte-aligned zero padding.
#[must_use]
pub fn write_packet(set_id: &[u8; 16], type_: &[u8; 16], body: &[u8]) -> Vec<u8> {
    // The length field and the MD5 both cover the 4-byte-aligned
    // padded body (the spec's alignment rule).
    let padded_len = (PACKET_HEADER_SIZE + body.len()).next_multiple_of(4);
    let padded_body_len = padded_len - PACKET_HEADER_SIZE;
    let mut padded_body = body.to_vec();
    padded_body.resize(padded_body_len, 0);

    let mut hashed = Vec::with_capacity(32 + padded_body_len);
    hashed.extend_from_slice(set_id);
    hashed.extend_from_slice(type_);
    hashed.extend_from_slice(&padded_body);
    let md5 = crate::crypto::md5(&hashed);

    let mut out = Vec::with_capacity(padded_len);
    out.extend_from_slice(PACKET_MAGIC);
    out.extend_from_slice(&(padded_len as u64).to_le_bytes());
    out.extend_from_slice(&md5);
    out.extend_from_slice(set_id);
    out.extend_from_slice(type_);
    out.extend_from_slice(&padded_body);
    out
}

/// One parsed packet.
pub struct Packet<'a> {
    pub set_id: [u8; 16],
    pub type_: [u8; 16],
    pub body: &'a [u8],
}

/// Parse all packets in a PAR2 volume.
///
/// # Errors
///
/// [`ArchiveError`] on bad magic/length/checksum.
pub fn parse_packets(data: &[u8]) -> Result<Vec<Packet<'_>>, ArchiveError> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos + PACKET_HEADER_SIZE <= data.len() {
        if &data[pos..pos + 8] != PACKET_MAGIC {
            return Err(invalid("par2: bad packet magic"));
        }
        let len = u64::from_le_bytes(
            data[pos + 8..pos + 16]
                .try_into()
                .map_err(|_| invalid("par2: bad length"))?,
        ) as usize;
        if len < PACKET_HEADER_SIZE || len % 4 != 0 || pos + len > data.len() {
            return Err(invalid("par2: packet length out of bounds"));
        }
        let md5: [u8; 16] = data[pos + 16..pos + 32]
            .try_into()
            .map_err(|_| invalid("par2: bad md5"))?;
        let set_id: [u8; 16] = data[pos + 32..pos + 48]
            .try_into()
            .map_err(|_| invalid("par2: bad set id"))?;
        let type_: [u8; 16] = data[pos + 48..pos + 64]
            .try_into()
            .map_err(|_| invalid("par2: bad type"))?;
        let body = &data[pos + PACKET_HEADER_SIZE..pos + len];

        let mut hashed = Vec::with_capacity(32 + body.len());
        hashed.extend_from_slice(&set_id);
        hashed.extend_from_slice(&type_);
        hashed.extend_from_slice(body);
        if crate::crypto::md5(&hashed) != md5 {
            return Err(ArchiveError::Checksum("par2: packet md5 mismatch".into()));
        }

        out.push(Packet {
            set_id,
            type_,
            body,
        });
        pos += len;
    }
    if pos != data.len() {
        return Err(invalid("par2: trailing bytes after last packet"));
    }
    Ok(out)
}

/// Parse and assemble a recovery set from any number of volume byte
/// buffers (index file plus `.vol*.par2` files).
///
/// # Errors
///
/// [`ArchiveError`] on malformed packets or inconsistent set ids.
pub fn assemble_volumes(volumes: &[&[u8]]) -> Result<RecoverySet, ArchiveError> {
    let mut packets = Vec::new();
    for volume in volumes {
        packets.extend(parse_packets(volume)?);
    }
    assemble(&packets)
}

/// Assemble a [`RecoverySet`] from parsed packets.
///
/// Duplicate critical packets (par2cmdline repeats them in every
/// volume) and duplicate recovery exponents are coalesced. Files are
/// returned in Main-packet order.
///
/// # Errors
///
/// [`ArchiveError`] on structure problems.
pub fn assemble(packets: &[Packet<'_>]) -> Result<RecoverySet, ArchiveError> {
    let mut set_id = [0u8; 16];
    let mut have_set_id = false;
    let mut main_seen = false;
    let mut block_size = 0u64;
    let mut recoverable_count = 0usize;
    let mut main_ids: Vec<[u8; 16]> = Vec::new();
    let mut descs: HashMap<[u8; 16], TrackedFile> = HashMap::new();
    let mut slice_checks: HashMap<[u8; 16], Vec<(u32, [u8; 16])>> = HashMap::new();
    let mut recovery: Vec<(u32, Vec<u8>)> = Vec::new();
    let mut seen_exponents: HashSet<u32> = HashSet::new();

    for p in packets {
        if !have_set_id {
            set_id = p.set_id;
            have_set_id = true;
        } else if set_id != p.set_id {
            return Err(invalid("par2: mixed recovery set ids"));
        }
        match p.type_ {
            t if &t == packet_type::MAIN => {
                if p.body.len() < 12 {
                    return Err(invalid("par2: short main packet"));
                }
                block_size = u64::from_le_bytes(p.body[0..8].try_into().expect("8"));
                if block_size == 0 || block_size % 4 != 0 {
                    return Err(invalid(
                        "par2: main packet slice size is not a multiple of 4",
                    ));
                }
                let at8 = u32::from_le_bytes(p.body[8..12].try_into().expect("4")) as usize;
                let (ids, count) = if p.body.len() >= 12 && p.body.len() - 12 == at8 * 16 {
                    // par2cmdline / spec form: slice size, u32 count, ids.
                    let ids: Vec<[u8; 16]> = p.body[12..]
                        .chunks_exact(16)
                        .map(|c| c.try_into().expect("16"))
                        .collect();
                    (ids, at8)
                } else if (p.body.len() - 8) % 16 == 0 {
                    // Legacy (pre-count) form emitted by old Omnizip:
                    // slice size, ids. Accept on read.
                    let ids: Vec<[u8; 16]> = p.body[8..]
                        .chunks_exact(16)
                        .map(|c| c.try_into().expect("16"))
                        .collect();
                    let n = ids.len();
                    (ids, n)
                } else {
                    return Err(invalid("par2: malformed main packet"));
                };
                if count > ids.len() {
                    return Err(invalid("par2: main packet file count exceeds id list"));
                }
                main_ids = ids;
                recoverable_count = count;
                main_seen = true;
            }
            t if &t == packet_type::FILE_DESCRIPTION => {
                if p.body.len() < 56 {
                    return Err(invalid("par2: short file description"));
                }
                let file_id: [u8; 16] = p.body[0..16].try_into().expect("16");
                let hash_full: [u8; 16] = p.body[16..32].try_into().expect("16");
                let hash16k: [u8; 16] = p.body[32..48].try_into().expect("16");
                let length = u64::from_le_bytes(p.body[48..56].try_into().expect("8"));
                let name_end = p.body[56..]
                    .iter()
                    .position(|&b| b == 0)
                    .unwrap_or(p.body.len() - 56);
                let name = String::from_utf8_lossy(&p.body[56..56 + name_end]).into_owned();
                descs.entry(file_id).or_insert(TrackedFile {
                    file_id,
                    name,
                    length,
                    hash_full,
                    hash16k,
                    slices: Vec::new(),
                });
            }
            t if &t == packet_type::IFSC => {
                if p.body.len() < 16 {
                    return Err(invalid("par2: short ifsc packet"));
                }
                let file_id: [u8; 16] = p.body[0..16].try_into().expect("16");
                let mut slices = Vec::new();
                for entry in p.body[16..].chunks_exact(20) {
                    let md5: [u8; 16] = entry[0..16].try_into().expect("16");
                    let crc32 = u32::from_le_bytes(entry[16..20].try_into().expect("4"));
                    slices.push((crc32, md5));
                }
                slice_checks.entry(file_id).or_insert(slices);
            }
            t if &t == packet_type::RECOVERY => {
                if p.body.len() < 4 {
                    return Err(invalid("par2: short recovery packet"));
                }
                let exponent = u32::from_le_bytes(p.body[0..4].try_into().expect("4"));
                if seen_exponents.insert(exponent) {
                    recovery.push((exponent, p.body[4..].to_vec()));
                }
            }
            _ => {}
        }
    }
    if !main_seen {
        return Err(invalid("par2: no main packet"));
    }

    // Files are ordered by the Main packet's file id list; the first
    // `recoverable_count` are the ones recovery blocks cover.
    let mut files = Vec::with_capacity(main_ids.len());
    for id in &main_ids {
        let Some(mut file) = descs.remove(id) else {
            return Err(invalid(
                "par2: main packet references a missing file description",
            ));
        };
        if let Some(slices) = slice_checks.remove(id) {
            file.slices = slices;
        }
        files.push(file);
    }
    recovery.sort_by_key(|(exponent, _)| *exponent);

    Ok(RecoverySet {
        set_id,
        block_size,
        files,
        recoverable_count,
        recovery,
    })
}

/// Serialize the standard Main packet body: slice size (u64 LE),
/// recoverable file count (u32 LE), and the file ids.
#[must_use]
pub fn main_body(block_size: u64, file_ids: &[[u8; 16]]) -> Vec<u8> {
    let mut b = Vec::with_capacity(12 + file_ids.len() * 16);
    b.extend_from_slice(&block_size.to_le_bytes());
    b.extend_from_slice(&(file_ids.len() as u32).to_le_bytes());
    for id in file_ids {
        b.extend_from_slice(id);
    }
    b
}

/// Serialize a file-description packet body: file id, full-file MD5,
/// first-16KiB MD5, length (u64 LE), name padded with zeros to a
/// multiple of 4 bytes.
#[must_use]
pub fn file_description_body(
    file_id: &[u8; 16],
    hash_full: &[u8; 16],
    hash16k: &[u8; 16],
    length: u64,
    name: &str,
) -> Vec<u8> {
    let name_bytes = name.as_bytes();
    let padded_name = (name_bytes.len() + 3) & !3;
    let mut b = Vec::with_capacity(56 + padded_name);
    b.extend_from_slice(file_id);
    b.extend_from_slice(hash_full);
    b.extend_from_slice(hash16k);
    b.extend_from_slice(&length.to_le_bytes());
    b.extend_from_slice(name_bytes);
    b.resize(56 + padded_name, 0);
    b
}

/// Serialize an IFSC packet body: file id followed by per-slice
/// entries of MD5 hash (16 bytes) + CRC-32 (4 bytes LE).
#[must_use]
pub fn ifsc_body(file_id: &[u8; 16], slices: &[(u32, [u8; 16])]) -> Vec<u8> {
    let mut b = Vec::with_capacity(16 + slices.len() * 20);
    b.extend_from_slice(file_id);
    for (crc, md5) in slices {
        b.extend_from_slice(md5);
        b.extend_from_slice(&crc.to_le_bytes());
    }
    b
}

/// Serialize a recovery packet body.
#[must_use]
pub fn recovery_body(exponent: u32, data: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(4 + data.len());
    b.extend_from_slice(&exponent.to_le_bytes());
    b.extend_from_slice(data);
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packet_round_trip_and_validation() {
        let set_id = [7u8; 16];
        let body = b"hello world";
        let bytes = write_packet(&set_id, packet_type::MAIN, body);
        let packets = parse_packets(&bytes).unwrap();
        assert_eq!(packets.len(), 1);
        assert_eq!(packets[0].set_id, set_id);
        assert_eq!(packets[0].type_, *packet_type::MAIN);
        let mut corrupted = bytes.clone();
        *corrupted.last_mut().unwrap() ^= 1;
        assert!(parse_packets(&corrupted).is_err());
    }

    #[test]
    fn file_description_name_padding() {
        let id = [1u8; 16];
        let h = [2u8; 16];
        let body = file_description_body(&id, &h, &h, 5, "abc");
        assert_eq!(body.len(), 60);
        assert_eq!(&body[56..60], b"abc\0");
        let body = file_description_body(&id, &h, &h, 5, "abcd");
        assert_eq!(body.len(), 60);
        assert_eq!(&body[56..60], b"abcd");
    }
}
