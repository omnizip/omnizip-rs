//! RAR5 reader/writer — VINT block headers per the RAR5 spec:
//! each block is `crc32(header-after-crc)` ‖ `vint header_size` ‖
//! `vint type` ‖ `vint flags` ‖ [`vint extra_size`] ‖ [`vint data_size`]
//! ‖ header-area content ‖ data area. File headers carry the name and
//! compression info; STORE data areas extract directly with CRC32
//! verification. The writer emits deterministic STORE archives.
#![forbid(unsafe_code)]

use crate::archive_core::security::{
    enforce_solid_folder_size, SecurityPolicy, DEFAULT_MAX_SOLID_FOLDER_SIZE,
};
use crate::archive_core::write_options::WriteOptions;
use crate::archive_core::{
    prepare_extraction, write_entry_secured, ArchiveEntry, ArchiveError, ArchiveReader,
    ArchiveWriter, EntryKind, NewEntry,
};
use crate::rar::{
    host_os, rar5_block, rar5_decode_comp_info, rar5_file_flags, rar5_header_flags, write_vint,
    MAGIC_RAR5,
};
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Clone)]
struct RawEntry {
    name: String,
    is_dir: bool,
    window_size: usize,
    unpacked_size: u64,
    crc32: Option<u32>,
    method: u64,
    encrypted: bool,
    mtime: Option<u64>,
    /// Target path for redirection (hardlink/symlink) entries.
    symlink_target: Option<String>,
    /// BLAKE2sp-256 from the EX_HASH extra record, when present.
    blake2sp: Option<[u8; 32]>,
    /// CRYPT extra record when the entry data is encrypted.
    crypt: Option<crate::rar::rar5_crypto::CryptInfo>,
    /// Entry assembled from multiple volume parts; per-part CRC32
    /// fields are not the whole-content CRC (the reference reader
    /// skips verification for these).
    split: bool,
    /// Byte range of the packed data in the file.
    data: (usize, usize),
}

/// Reads a RAR5 archive held in memory.
pub struct Rar5Reader {
    /// Contiguous packed data for every entry (split parts stitched).
    arena: Vec<u8>,
    entries: Vec<RawEntry>,
    /// The RR service header, when the archive carries a recovery
    /// record (task 55).
    recovery: Option<RecoveryRecord>,
    /// Solid streams must be decoded in archive order; this tracks how
    /// far the shared window has been advanced.
    main_solid: bool,
    solid: crate::rar::rar5_unpack::SolidState,
    consumed: usize,
    cached: Option<(usize, Vec<u8>)>,
    password: Option<Vec<u8>>,
    /// Solid dictionary-window cap used by `read_entry` (`extract_to`
    /// uses the policy's `max_solid_folder_size` instead).
    max_solid_folder_size: Option<u64>,
}

/// The RAR5 recovery record ("RR" service header), per the unrar
/// 7.2 source (arcread.cpp: the data area's first vint is the
/// recovery percent) and validated against the CI fixtures: the
/// `{RB}` magic + header CRC32 follow, then the RS recovery
/// sectors. The RS repair math needs the rar.archiver layout
/// (unrar only verifies presence) — see .
#[derive(Debug, Clone, Copy)]
pub struct RecoveryRecord {
    /// Recovery percent vint (how much redundancy `rar a -rrN`
    /// added) — validated: 3 for -rr3, 10 for -rr10.
    pub percent: Option<u64>,
    /// The `{RB}` recovery-header CRC32 (LE u32 after the magic).
    pub crc32: Option<u32>,
    /// Recovery-sector blob range in the archive bytes.
    pub data_start: usize,
    pub data_end: usize,
}

fn parse_rr_body(data: &[u8], start: usize, end: usize) -> RecoveryRecord {
    let mut percent = None;
    let mut crc = None;
    if let Some(magic) = data[start..end].windows(4).position(|w| w == b"{RB}") {
        let magic_at = start + magic;
        // The percent vint ends exactly at the magic; it is a
        // single byte for <= 127% (the practical range). The RR
        // service header's reported data area starts AT the magic,
        // so this reads one byte before it — within the block.
        if magic_at > 0 {
            let mut pos = magic_at - 1;
            if let Ok((v, _len)) = read_vint(data, &mut pos) {
                // read_vint advances `pos` past the vint; it must
                // end exactly at the magic for the byte to BE the
                // percent vint.
                if pos == magic_at {
                    percent = Some(v);
                }
            }
        }
        crc = data
            .get(magic_at + 4..magic_at + 8)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    }
    RecoveryRecord {
        percent,
        crc32: crc,
        data_start: start,
        data_end: end,
    }
}

impl Rar5Reader {
    /// The recovery record, when the archive carries one (`rar a
    /// -rr`). Presence + location only; repair lands separately.
    #[must_use]
    pub fn recovery_record(&self) -> Option<RecoveryRecord> {
        self.recovery
    }
}

fn verify_hashes(
    name: &str,
    crc: Option<u32>,
    blake2sp: Option<&[u8; 32]>,
    split: bool,
    hash_key: Option<&crate::rar::rar5_crypto::Rar5Keys>,
    data: &[u8],
) -> Result<(), ArchiveError> {
    if let Some(crc) = crc.filter(|_| !split) {
        let computed = crate::archive_core::crc32(data);
        // With flag 0x0002 the stored value is an HMAC-SHA256 MAC of
        // the CRC over the checksum key, not the raw CRC.
        let computed = match hash_key {
            Some(keys) => keys.crc_mac(computed),
            None => computed,
        };
        if computed != crc {
            return Err(ArchiveError::Checksum(format!(
                "rar5: entry '{name}': CRC mismatch: stored {crc:08X}, computed {computed:08X}"
            )));
        }
    }
    if let Some(want) = blake2sp {
        let got = crate::crypto::blake2sp::blake2sp_256(data);
        if &got != want {
            return Err(ArchiveError::Checksum(format!(
                "rar5: entry '{name}': BLAKE2sp mismatch: stored {}, computed {}",
                want.iter().map(|b| format!("{b:02x}")).collect::<String>(),
                got.iter().map(|b| format!("{b:02x}")).collect::<String>()
            )));
        }
    }
    Ok(())
}

impl Rar5Reader {
    /// Parse a RAR5 archive.
    ///
    /// # Errors
    ///
    /// [`ArchiveError`] on signature/header problems.
    pub fn from_bytes(data: &[u8]) -> Result<Self, ArchiveError> {
        if data.len() < 8 || data[0..8] != MAGIC_RAR5 {
            return Err(ArchiveError::InvalidArchive(
                "rar5: invalid signature".into(),
            ));
        }
        let mut entries: Vec<RawEntry> = Vec::new();
        let mut arena: Vec<u8> = Vec::new();
        let mut pos = 8usize;
        let mut seen_main = false;
        let mut main_solid = false;
        let mut continuation: Option<usize> = None;
        let mut recovery: Option<RecoveryRecord> = None;

        loop {
            let Some(block) = parse_block(data, &mut pos)? else {
                break;
            };
            match block.kind {
                rar5_block::MAIN => {
                    let mut c = block.content;
                    if let Ok((flags, _)) = read_vint(data, &mut c) {
                        main_solid = flags & 0x0004 != 0;
                    }
                    seen_main = true;
                }
                rar5_block::END => {
                    // A next volume's signature may sit after some
                    // padding bytes; scan for it like the reference.
                    if let Some(at) = find_signature(data, block.end) {
                        pos = at + MAGIC_RAR5.len();
                        continue;
                    }
                    break;
                }
                rar5_block::FILE => {
                    let mut entry = parse_file_header(data, &block)?;
                    if let Some(e) = &mut entry {
                        e.split = block.flags
                            & (rar5_header_flags::SPLIT_BEFORE | rar5_header_flags::SPLIT_AFTER)
                            != 0;
                        // Packed slices from different volumes are not
                        // contiguous (headers interleave), so every
                        // slice is copied into a per-reader arena and
                        // split parts append to their pending entry.
                        let slice = data.get(e.data.0..e.data.1).ok_or_else(|| {
                            ArchiveError::InvalidArchive("rar5: data out of bounds".into())
                        })?;
                        let split_before = block.flags & rar5_header_flags::SPLIT_BEFORE != 0;
                        let split_after = block.flags & rar5_header_flags::SPLIT_AFTER != 0;
                        match (split_before, continuation) {
                            (true, Some(idx)) => {
                                arena.extend_from_slice(slice);
                                // Keep the first slice's start; only the
                                // end advances as parts accumulate.
                                entries[idx].data.1 = arena.len();
                                // Continuation headers repeat the first
                                // header's full unpacked size and
                                // compression info; only the packed
                                // bytes accumulate.
                                continuation = if split_after { Some(idx) } else { None };
                            }
                            (true, None) => {
                                return Err(ArchiveError::InvalidArchive(
                                    "rar5: split continuation without an open entry".into(),
                                ));
                            }
                            _ => {
                                let start = arena.len();
                                arena.extend_from_slice(slice);
                                e.data = (start, arena.len());
                                continuation = if split_after && !e.is_dir {
                                    Some(entries.len())
                                } else {
                                    None
                                };
                                entries.push(e.clone());
                            }
                        }
                    }
                }
                rar5_block::SERVICE => {
                    // Service headers share the file-header layout
                    // (name in the header area); "RR" is the
                    // recovery record. Its DATA area holds the
                    // recovery sectors.
                    if let Ok(Some(entry)) = parse_file_header(data, &block) {
                        if entry.name == "RR" && recovery.is_none() {
                            recovery = Some(parse_rr_body(data, entry.data.0, entry.data.1));
                        }
                    }
                }
                _ => {}
            }
            pos = block.end;
        }
        if !seen_main {
            return Err(ArchiveError::InvalidArchive(
                "rar5: missing main archive header".into(),
            ));
        }
        Ok(Self {
            arena,
            entries,
            recovery,
            main_solid,
            solid: crate::rar::rar5_unpack::SolidState::default(),
            consumed: 0,
            cached: None,
            password: None,
            max_solid_folder_size: Some(DEFAULT_MAX_SOLID_FOLDER_SIZE),
        })
    }

    /// Open from disk.
    ///
    /// # Errors
    ///
    /// IO or archive errors.
    pub fn open(path: &Path) -> Result<Self, ArchiveError> {
        let data = std::fs::read(path).map_err(|e| ArchiveError::io("read", path, e))?;
        Self::from_bytes(&data)
    }

    /// Parse with a password, decrypting an encrypted-header archive
    /// (the type-4 archive encryption block) transparently: the block
    /// itself is plaintext, everything after it is AES-256-CBC with a
    /// zero IV.
    ///
    /// # Errors
    ///
    /// [`ArchiveError`] on structure or password problems.
    pub fn from_bytes_with_password(data: &[u8], password: &str) -> Result<Self, ArchiveError> {
        let spliced = decrypt_header_stream(data, password.as_bytes())?;
        let mut reader = Self::from_bytes(&spliced)?;
        reader.password = Some(password.as_bytes().to_vec());
        Ok(reader)
    }

    /// Provide the password for encrypted entries (and encrypted
    /// headers, which are then decrypted transparently).
    #[must_use]
    pub fn with_password(mut self, password: &str) -> Self {
        self.password = Some(password.as_bytes().to_vec());
        self
    }

    /// Override the solid dictionary-window cap used by `read_entry`
    /// (`None` disables the cap). `extract_to` uses the
    /// [`SecurityPolicy`]'s `max_solid_folder_size` instead.
    #[must_use]
    pub fn with_max_solid_folder_size(mut self, cap: Option<u64>) -> Self {
        self.max_solid_folder_size = cap;
        self
    }

    /// Open a multi-volume set: the parts are concatenated in order
    /// and parsed as one stream; each part's repeated signature and
    /// MAIN header are skipped on the fly. Split entries are stitched
    /// across parts by the SPLIT_BEFORE/SPLIT_AFTER flags.
    ///
    /// # Errors
    ///
    /// IO or archive errors from any part.
    pub fn open_volumes(paths: &[std::path::PathBuf]) -> Result<Self, ArchiveError> {
        if paths.is_empty() {
            return Err(ArchiveError::InvalidArchive(
                "rar5: no volumes given".into(),
            ));
        }
        let mut data = Vec::new();
        for path in paths {
            let part = std::fs::read(path).map_err(|e| ArchiveError::io("read", path, e))?;
            data.extend_from_slice(&part);
        }
        Self::from_bytes(&data)
    }

    /// Open a volume set starting at `first` by scanning sibling
    /// parts (`.partNN.rar` numbering, then `.rNN`/`.sNN`).
    ///
    /// # Errors
    ///
    /// IO or archive errors.
    pub fn open_volume_set(first: &Path) -> Result<Self, ArchiveError> {
        let mut parts = vec![first.to_path_buf()];
        let name = first
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if let Some(idx) = name.find(".part") {
            if let Some(dot) = name[idx + 5..].find('.') {
                let num_len = dot;
                let stem = &name[..idx + 5];
                let ext = &name[idx + 5 + dot..];
                let mut n = 2u64;
                loop {
                    let candidate = format!("{stem}{n:0num_len$}{ext}");
                    let path = first.with_file_name(candidate);
                    if path.exists() {
                        parts.push(path);
                        n += 1;
                    } else {
                        break;
                    }
                }
            }
        }
        Self::open_volumes(&parts)
    }
}

struct Block {
    kind: u64,
    flags: u64,
    /// Offset just past the header-size vint and type/flags/size
    /// fields (start of header-area content).
    content: usize,
    /// Header-area end == data-area start (or block end when no data).
    header_end: usize,
    /// End of the whole block (data included).
    end: usize,
    /// Size of the extra area (last `extra_size` bytes of the header
    /// area, 0 when the EXTRA_AREA flag is clear).
    extra_size: usize,
}

fn parse_block(data: &[u8], pos: &mut usize) -> Result<Option<Block>, ArchiveError> {
    let start = *pos;
    let rest = data.get(start..).ok_or(archive_end())?;
    if rest.len() < 4 {
        return Ok(None);
    }
    let crc = u32::from_le_bytes(rest[0..4].try_into().expect("4"));
    let mut p = start + 4;
    let (header_size, _) = read_vint(data, &mut p)?;
    if header_size == 0 || header_size > (1 << 30) {
        return Err(ArchiveError::InvalidArchive(
            "rar5: implausible header size".into(),
        ));
    }
    let (kind, _) = read_vint(data, &mut p)?;
    let (flags, _) = read_vint(data, &mut p)?;
    let mut extra_size = 0u64;
    if flags & rar5_header_flags::EXTRA_AREA != 0 {
        extra_size = read_vint(data, &mut p)?.0;
    }
    let mut data_size = 0u64;
    if flags & rar5_header_flags::DATA_AREA != 0 {
        data_size = read_vint(data, &mut p)?.0;
    }
    let content = p;
    // header_size counts type..content end (after the size vint).
    // Compute both ends with checked arithmetic: crafted vints can
    // reach u64::MAX and must not overflow usize.
    let header_end = start
        .checked_add(4)
        .and_then(|v| v.checked_add(vint_header_size(header_size)))
        .and_then(|v| usize::try_from(header_size).ok()?.checked_add(v))
        .ok_or_else(|| ArchiveError::InvalidArchive("rar5: block header size overflows".into()))?;
    let end = usize::try_from(data_size)
        .ok()
        .and_then(|d| header_end.checked_add(d))
        .ok_or_else(|| ArchiveError::InvalidArchive("rar5: block data size overflows".into()))?;
    let extra = usize::try_from(extra_size)
        .map_err(|_| ArchiveError::InvalidArchive("rar5: block extra size overflows".into()))?;
    if end > data.len() || extra > header_end.saturating_sub(content) {
        return Err(ArchiveError::InvalidArchive(
            "rar5: block out of bounds".into(),
        ));
    }
    // CRC32 covers the header bytes after the CRC field.
    let computed = crate::archive_core::crc32(&data[start + 4..header_end]);
    if computed != crc {
        return Err(ArchiveError::Checksum(format!(
            "rar5: header CRC mismatch at {start}: stored {crc:08X}, computed {computed:08X}"
        )));
    }
    Ok(Some(Block {
        kind,
        flags,
        content,
        header_end,
        end,
        extra_size: extra_size as usize,
    }))
}

/// The header_size vint's own length is not included in header_size;
/// recompute it from the value.
fn vint_header_size(value: u64) -> usize {
    crate::rar::vint_len(value)
}

/// If the archive starts with an encryption header (type 4), decrypt
/// the remainder of the stream and splice it behind the plaintext
/// prefix. Unencrypted archives return the input unchanged.
fn decrypt_header_stream(data: &[u8], password: &[u8]) -> Result<Vec<u8>, ArchiveError> {
    let mut pos = 8usize;
    while pos + 4 < data.len() {
        let Some(block) = parse_block(data, &mut pos)? else {
            break;
        };
        if block.kind == rar5_block::ENCRYPTION {
            // The encryption block's header body carries the record:
            // version, flags, kdf, salt, (check).
            let body = data.get(block.content..block.header_end).unwrap_or(&[]);
            let mut p = 0usize;
            let (_version, _) = read_vint(body, &mut p)?;
            let (flags, _) = read_vint(body, &mut p)?;
            let kdf = *body
                .get(p)
                .ok_or_else(|| ArchiveError::InvalidArchive("rar5: crypt truncated".into()))?;
            p += 1;
            let salt: [u8; 16] = body
                .get(p..p + 16)
                .and_then(|x| x.try_into().ok())
                .ok_or_else(|| ArchiveError::InvalidArchive("rar5: crypt salt truncated".into()))?;
            let check = if flags & 0x0001 != 0 {
                Some(
                    body.get(p + 16..p + 28)
                        .and_then(|x| x.try_into().ok())
                        .ok_or_else(|| {
                            ArchiveError::InvalidArchive("rar5: crypt check truncated".into())
                        })?,
                )
            } else {
                None
            };
            let info = crate::rar::rar5_crypto::CryptInfo {
                flags,
                kdf_count: kdf,
                salt,
                iv: [0u8; 16],
                check,
            };
            // 16 cleartext IV bytes follow the block, then ciphertext.
            let iv: [u8; 16] = data
                .get(block.end..block.end + 16)
                .and_then(|x| x.try_into().ok())
                .ok_or_else(|| ArchiveError::InvalidArchive("rar5: header iv truncated".into()))?;
            let decrypted = crate::rar::rar5_crypto::decrypt_headers(
                password,
                &info,
                &data[block.end + 16..],
                iv,
            )?;
            // The header stream self-resynchronizes: each header's
            // 16-byte IV slot immediately precedes it, so a single
            // continuous CBC pass yields every header; file data
            // areas are stored raw (encrypted only with their own
            // per-entry records) and must come from the physical
            // bytes, not the stream.
            let stream_start = block.end + 16;
            let compact = compact_stream(data, &decrypted, stream_start)?;
            let mut spliced = data[..block.end].to_vec();
            spliced.extend_from_slice(&compact);
            return Ok(spliced);
        }
        pos = block.end;
    }
    Ok(data.to_vec())
}

/// Compact the encrypted-header layout into the plain one: header
/// bytes come from the decrypted stream, entry data areas from the
/// physical buffer (they are separately encrypted). Each header
/// region occupies align16(head_size) bytes of stream, then the data
/// area, then the next header's 16-byte IV slot.
fn compact_stream(
    physical: &[u8],
    decrypted: &[u8],
    stream_start: usize,
) -> Result<Vec<u8>, ArchiveError> {
    let mut out = Vec::with_capacity(decrypted.len());
    let mut pos = 0usize;
    loop {
        let start = pos;
        let Some(block) = parse_block(decrypted, &mut pos)? else {
            break;
        };
        let head_len = block.header_end - start;
        out.extend_from_slice(&decrypted[start..block.header_end]);
        let data_len = block.end - block.header_end;
        let phys_data = stream_start + start + head_len.div_ceil(16) * 16;
        if let Some(data) = physical.get(phys_data..phys_data + data_len) {
            out.extend_from_slice(data);
        }
        pos = phys_data_pos_next(start, head_len, data_len);
        if block.kind == rar5_block::END {
            break;
        }
    }
    Ok(out)
}

/// Stream offset of the next header: past the aligned header, the
/// data area, and the next header's IV slot.
fn phys_data_pos_next(start: usize, head_len: usize, data_len: usize) -> usize {
    start + head_len.div_ceil(16) * 16 + data_len + 16
}

fn find_signature(data: &[u8], from: usize) -> Option<usize> {
    (from..data.len().saturating_sub(MAGIC_RAR5.len()))
        .find(|&i| data.get(i..i + MAGIC_RAR5.len()) == Some(&MAGIC_RAR5[..]))
}

fn archive_end() -> ArchiveError {
    ArchiveError::InvalidArchive("rar5: unexpected end of archive".into())
}

fn read_vint(data: &[u8], pos: &mut usize) -> Result<(u64, usize), ArchiveError> {
    let mut result: u64 = 0;
    let mut shift = 0u32;
    let start = *pos;
    loop {
        let byte = *data.get(*pos).ok_or_else(archive_end)?;
        *pos += 1;
        result |= u64::from(byte & 0x7F) << shift;
        if byte & 0x80 == 0 {
            break;
        }
        shift += 7;
        if shift > 63 {
            return Err(ArchiveError::InvalidArchive("rar5: vint too long".into()));
        }
    }
    Ok((result, *pos - start))
}

fn parse_file_header(data: &[u8], block: &Block) -> Result<Option<RawEntry>, ArchiveError> {
    let mut p = block.content;
    let (file_flags, _) = read_vint(data, &mut p)?;
    let (unpacked_size, _) = read_vint(data, &mut p)?;
    let (_attributes, _) = read_vint(data, &mut p)?;
    let mut mtime = None;
    if file_flags & rar5_file_flags::TIME_PRESENT != 0 {
        let raw = u32::from_le_bytes(
            data.get(p..p + 4)
                .ok_or_else(archive_end)?
                .try_into()
                .map_err(|_| archive_end())?,
        );
        p += 4;
        mtime = Some(u64::from(raw));
    }
    let mut crc = None;
    if file_flags & rar5_file_flags::CRC32_PRESENT != 0 {
        crc = Some(u32::from_le_bytes(
            data.get(p..p + 4)
                .ok_or_else(archive_end)?
                .try_into()
                .map_err(|_| archive_end())?,
        ));
        p += 4;
    }
    let (comp_info, _) = read_vint(data, &mut p)?;
    let (_host_os, _) = read_vint(data, &mut p)?;
    let (name_len, _) = read_vint(data, &mut p)?;
    let name_len = name_len as usize;
    let name_bytes = data.get(p..p + name_len).ok_or_else(archive_end)?;
    let name = String::from_utf8_lossy(name_bytes).into_owned();

    let (_, _, method, _) = rar5_decode_comp_info(comp_info);
    let is_dir = file_flags & rar5_file_flags::IS_DIR != 0;
    let extra = scan_extra(data, block, p + name_len);

    Ok(Some(RawEntry {
        name,
        is_dir,
        window_size: crate::rar::rar5_unpack::window_size_from_comp_info(comp_info),
        unpacked_size,
        crc32: crc,
        method,
        encrypted: extra.encrypted,
        mtime,
        symlink_target: extra.symlink_target,
        blake2sp: extra.blake2sp,
        crypt: extra.crypt,
        split: false,
        data: (block.header_end, block.end),
    }))
}

/// Extra-area record types.
mod extra_record {
    pub const CRYPT: u64 = 0x01;
    pub const HASH: u64 = 0x02;
    pub const REDIR: u64 = 0x05;
}

/// Parsed extra-area facts for one file header.
struct ExtraFacts {
    symlink_target: Option<String>,
    encrypted: bool,
    blake2sp: Option<[u8; 32]>,
    crypt: Option<crate::rar::rar5_crypto::CryptInfo>,
}

/// Walk the extra area (records are `size vint` covering `type vint +
/// data`) for the CRYPT, REDIR, and HASH records. `name_end` is where
/// the regular header fields end.
fn scan_extra(data: &[u8], block: &Block, name_end: usize) -> ExtraFacts {
    let mut out = ExtraFacts {
        symlink_target: None,
        encrypted: false,
        blake2sp: None,
        crypt: None,
    };
    if block.extra_size == 0 || name_end > block.header_end {
        return out;
    }
    let mut p = block.header_end - block.extra_size;
    let end = block.header_end;
    while p < end {
        let Ok((size, _)) = read_vint(data, &mut p) else {
            return out;
        };
        let rec_end = p + size as usize;
        if rec_end > end {
            return out;
        }
        let Ok((kind, _)) = read_vint(data, &mut p) else {
            return out;
        };
        match kind {
            extra_record::CRYPT => {
                out.encrypted = true;
                // Record body runs from the version vint to rec_end.
                if let Some(body) = data.get(p..rec_end) {
                    out.crypt = crate::rar::rar5_crypto::CryptInfo::parse(body).ok();
                }
            }
            extra_record::HASH => {
                // hash-type vint (0 = BLAKE2sp) followed by 32 bytes.
                if let Ok((hash_type, _)) = read_vint(data, &mut p) {
                    if hash_type == 0 {
                        if let Some(bytes) = data.get(p..p + 32) {
                            out.blake2sp = Some(bytes.try_into().expect("32"));
                        }
                    }
                }
            }
            extra_record::REDIR => {
                // type vint, flags vint, name-length vint, name bytes.
                let redir_type = read_vint(data, &mut p);
                let flags = read_vint(data, &mut p);
                if let (Ok(_), Ok(_)) = (redir_type, flags) {
                    if let Ok((n, _)) = read_vint(data, &mut p) {
                        let n = n as usize;
                        if let Some(b) = data.get(p..p + n) {
                            out.symlink_target = Some(String::from_utf8_lossy(b).into_owned());
                        }
                    }
                }
            }
            _ => {}
        }
        p = rec_end;
    }
    out
}

impl Rar5Reader {
    fn keys_for(&self, index: usize) -> Option<crate::rar::rar5_crypto::Rar5Keys> {
        let e = &self.entries[index];
        match (&e.crypt, &self.password) {
            (Some(info), Some(pw)) => {
                let keys = crate::rar::rar5_crypto::derive_keys(pw, info);
                if info.flags & 0x0002 != 0 {
                    Some(keys)
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// Packed bytes for an entry, decrypted when the entry carries a
    /// CRYPT record and a password is available. When `max_packed` is
    /// set, the stored payload is checked against it before copying.
    fn entry_packed(&self, index: usize, max_packed: Option<u64>) -> Result<Vec<u8>, ArchiveError> {
        let e = &self.entries[index];
        let raw = self
            .arena
            .get(e.data.0..e.data.1)
            .ok_or_else(|| ArchiveError::InvalidArchive("rar5: data out of bounds".into()))?;
        if let Some(limit) = max_packed {
            if raw.len() as u64 > limit {
                return Err(ArchiveError::Security(format!(
                    "rar5: entry '{}' packed data ({} bytes) exceeds the {limit}-byte compressed payload limit",
                    e.name,
                    raw.len()
                )));
            }
        }
        match (&e.crypt, &self.password) {
            (Some(info), Some(pw)) => {
                let plain = crate::rar::rar5_crypto::decrypt_entry(pw, info, raw)?;
                if let Some(limit) = max_packed {
                    if plain.len() as u64 > limit {
                        return Err(ArchiveError::Security(format!(
                            "rar5: entry '{}' decrypted data ({} bytes) exceeds the read limit",
                            e.name,
                            plain.len()
                        )));
                    }
                }
                Ok(plain)
            }
            (Some(_), None) => Err(ArchiveError::Security(format!(
                "rar5: entry '{}' is encrypted; password required",
                e.name
            ))),
            _ => Ok(raw.to_vec()),
        }
    }

    /// Decode LZ entries in archive order up to `index`, maintaining
    /// the shared solid window; returns entry `index`'s bytes.
    fn decode_solid_prefix(&mut self, index: usize) -> Result<Vec<u8>, ArchiveError> {
        self.decode_solid_prefix_with_cap(index, self.max_solid_folder_size, None)?;
        Ok(self
            .cached
            .as_ref()
            .filter(|(i, _)| *i == index)
            .map(|(_, d)| d.clone())
            .unwrap_or_default())
    }

    /// [`Self::decode_solid_prefix`] with an explicit dictionary-window
    /// cap and optional per-entry declared/decoded size cap, returning
    /// `()` so callers can take the cached entry instead of cloning it.
    /// The window is checked against `cap` BEFORE `unpack_lz` allocates
    /// it.
    fn decode_solid_prefix_with_cap(
        &mut self,
        index: usize,
        cap: Option<u64>,
        max_entry: Option<u64>,
    ) -> Result<(), ArchiveError> {
        if index < self.consumed {
            if let Some((i, ref data)) = self.cached {
                if i == index {
                    return Ok(());
                }
            }
            // Backwards random access: rebuild the stream from the top.
            self.solid = crate::rar::rar5_unpack::SolidState::default();
            self.consumed = 0;
            self.cached = None;
        }
        while self.consumed <= index {
            let i = self.consumed;
            let e = &self.entries[i];
            let output = if e.is_dir || e.method == 0 || e.symlink_target.is_some() {
                Vec::new()
            } else {
                enforce_solid_folder_size(
                    cap,
                    e.window_size as u64,
                    &format!("rar5: solid dictionary window for '{}'", e.name),
                )?;
                if let Some(limit) = max_entry {
                    if e.unpacked_size > limit {
                        return Err(ArchiveError::Security(format!(
                            "rar5: entry '{}' declares {} uncompressed bytes, over the {limit}-byte read limit",
                            e.name, e.unpacked_size
                        )));
                    }
                    if e.window_size as u64 > limit {
                        return Err(ArchiveError::Security(format!(
                            "rar5: entry '{}' window ({} bytes) exceeds the {limit}-byte read limit",
                            e.name, e.window_size
                        )));
                    }
                }
                let packed_cap = max_entry.map(crate::archive_core::compressed_payload_cap);
                let packed = self.entry_packed(i, packed_cap)?;
                // The bit reader legitimately looks ahead past the last
                // block into whatever follows; keep those real bytes.
                let tail = self
                    .arena
                    .get(e.data.1..(e.data.1 + 8).min(self.arena.len()))
                    .unwrap_or(&[])
                    .to_vec();
                crate::rar::rar5_unpack::set_lookahead_tail(tail);
                let mut state = std::mem::take(&mut self.solid);
                if !self.main_solid {
                    state = crate::rar::rar5_unpack::SolidState::default();
                }
                let res = crate::rar::rar5_unpack::unpack_lz(
                    &packed,
                    e.unpacked_size,
                    e.window_size,
                    &mut state,
                );
                // libarchive's reset_file_context: in solid archives the
                // window persists and the base offset advances by this
                // entry's contribution.
                state.solid_offset += state.last_advance;
                self.solid = state;
                let out = res?;
                if let Some(limit) = max_entry {
                    if out.len() as u64 > limit {
                        return Err(ArchiveError::Security(format!(
                            "rar5: entry '{}' decoded {} bytes, over the {limit}-byte read limit",
                            e.name,
                            out.len()
                        )));
                    }
                }
                let keys = self.keys_for(i);
                verify_hashes(
                    &e.name,
                    e.crc32,
                    e.blake2sp.as_ref(),
                    e.split,
                    keys.as_ref(),
                    &out,
                )?;
                out
            };
            self.consumed = i + 1;
            self.cached = Some((i, output));
        }
        Ok(())
    }

    /// Sequential decode used by `extract_to`: decode in archive order
    /// through `index` and take entry `index`'s bytes without cloning
    /// the cached entry.
    fn take_solid_entry_with_cap(
        &mut self,
        index: usize,
        cap: Option<u64>,
        max_entry: Option<u64>,
    ) -> Result<Vec<u8>, ArchiveError> {
        self.decode_solid_prefix_with_cap(index, cap, max_entry)?;
        Ok(self
            .cached
            .take()
            .filter(|(i, _)| *i == index)
            .map(|(_, d)| d)
            .unwrap_or_default())
    }
}

impl ArchiveReader for Rar5Reader {
    fn entries(&mut self) -> Result<Vec<ArchiveEntry>, ArchiveError> {
        Ok(self
            .entries
            .iter()
            .map(|e| ArchiveEntry {
                name: e.name.clone(),
                size: Some(e.unpacked_size),
                mtime: e.mtime,
                mode: Some(if e.is_dir { 0o755 } else { 0o644 }),
                kind: if e.is_dir {
                    EntryKind::Directory
                } else if let Some(target) = &e.symlink_target {
                    EntryKind::Symlink(target.clone())
                } else {
                    EntryKind::Regular
                },
                uid: None,
                gid: None,
                uname: String::new(),
                gname: String::new(),
                method: Some(e.method as u16),
                compressed_size: None,
                crc32: None,
                dos_time: None,
                dos_date: None,
                attributes: None,
                has_stream: None,
                is_empty: None,
                is_anti: None,
                nlink: None,
                dev_major: None,
                dev_minor: None,
                rdev_major: None,
                rdev_minor: None,
            })
            .collect())
    }

    fn read_entry(&mut self, index: usize) -> Result<Vec<u8>, ArchiveError> {
        self.read_entry_limited(index, None)
    }

    fn read_entry_bounded(
        &mut self,
        index: usize,
        policy: &crate::archive_core::security::SecurityPolicy,
        budget: &crate::archive_core::security::ExtractionBudget,
    ) -> Result<Vec<u8>, ArchiveError> {
        let limit = budget.remaining_stream_limit(policy);
        self.read_entry_limited(index, limit)
    }
}

impl Rar5Reader {
    fn read_entry_limited(
        &mut self,
        index: usize,
        max_entry: Option<u64>,
    ) -> Result<Vec<u8>, ArchiveError> {
        let entry = self
            .entries
            .get(index)
            .ok_or_else(|| ArchiveError::InvalidArchive(format!("rar5: no entry {index}")))?
            .clone();
        let e = &entry;
        if e.is_dir {
            return Ok(Vec::new());
        }
        if let Some(target) = &e.symlink_target {
            if let Some(limit) = max_entry {
                if target.len() as u64 > limit {
                    return Err(ArchiveError::Security(format!(
                        "rar5: entry '{}' symlink target exceeds the {limit}-byte read limit",
                        e.name
                    )));
                }
            }
            return Ok(target.as_bytes().to_vec());
        }
        if e.encrypted && (e.crypt.is_none() || self.password.is_none()) {
            return Err(ArchiveError::Security(format!(
                "rar5: entry '{}' is encrypted; password required",
                e.name
            )));
        }
        if let Some(limit) = max_entry {
            if e.unpacked_size > limit {
                return Err(ArchiveError::Security(format!(
                    "rar5: entry '{}' declares {} uncompressed bytes, over the {limit}-byte read limit",
                    e.name, e.unpacked_size
                )));
            }
        }
        if e.method == 0 {
            self.consumed = self.consumed.max(index + 1);
            let packed_cap = max_entry.map(crate::archive_core::compressed_payload_cap);
            let raw = self.entry_packed(index, packed_cap)?;
            let keys = self.keys_for(index);
            verify_hashes(
                &e.name,
                e.crc32,
                e.blake2sp.as_ref(),
                e.split,
                keys.as_ref(),
                &raw,
            )?;
            let size = usize::try_from(e.unpacked_size).unwrap_or(usize::MAX);
            let raw = &raw[..raw.len().min(size)];
            if let Some(limit) = max_entry {
                if raw.len() as u64 > limit {
                    return Err(ArchiveError::Security(format!(
                        "rar5: entry '{}' is {} bytes, over the {limit}-byte read limit",
                        e.name,
                        raw.len()
                    )));
                }
            }
            return Ok(raw.to_vec());
        }
        self.decode_solid_prefix_with_cap(index, self.max_solid_folder_size, max_entry)?;
        let out = self
            .cached
            .as_ref()
            .filter(|(i, _)| *i == index)
            .map(|(_, d)| d.clone())
            .unwrap_or_default();
        let keys = self.keys_for(index);
        verify_hashes(
            &e.name,
            e.crc32,
            e.blake2sp.as_ref(),
            e.split,
            keys.as_ref(),
            &out,
        )?;
        Ok(out)
    }

    /// Sequential bounded-memory extraction: entries decode in archive
    /// order through the shared solid window (capped by
    /// `policy.max_solid_folder_size`), each decoded entry is written
    /// to disk and dropped before the next one is decoded, and the
    /// cached-entry clone is skipped.
    ///
    /// # Errors
    ///
    /// As the default [`ArchiveReader::extract_to`], plus
    /// [`ArchiveError::Security`] when the solid dictionary window
    /// exceeds the policy cap.
    fn extract_to(
        &mut self,
        output_dir: &Path,
        policy: &SecurityPolicy,
    ) -> Result<(), ArchiveError> {
        let entries = self.entries()?;
        let (sanitized, budget) = prepare_extraction(&entries, policy)?;
        for (index, entry) in entries.iter().enumerate() {
            let Some(safe) = sanitized[index].as_deref() else {
                continue;
            };
            if matches!(
                entry.kind,
                EntryKind::Directory | EntryKind::Symlink(_) | EntryKind::HardLink(_)
            ) {
                write_entry_secured(output_dir, policy, &budget, safe, entry, None)?;
                continue;
            }
            let e = self
                .entries
                .get(index)
                .ok_or_else(|| ArchiveError::InvalidArchive(format!("rar5: no entry {index}")))?
                .clone();
            if e.is_dir {
                write_entry_secured(output_dir, policy, &budget, safe, entry, Some(&[]))?;
                continue;
            }
            if e.encrypted && (e.crypt.is_none() || self.password.is_none()) {
                return Err(ArchiveError::Security(format!(
                    "rar5: entry '{}' is encrypted; password required",
                    e.name
                )));
            }
            let max_entry = budget.remaining_stream_limit(policy);
            let data = if e.method == 0 {
                self.consumed = self.consumed.max(index + 1);
                let packed_cap = max_entry.map(crate::archive_core::compressed_payload_cap);
                let raw = self.entry_packed(index, packed_cap)?;
                let keys = self.keys_for(index);
                verify_hashes(
                    &e.name,
                    e.crc32,
                    e.blake2sp.as_ref(),
                    e.split,
                    keys.as_ref(),
                    &raw,
                )?;
                let end = raw.len().min(e.unpacked_size as usize);
                raw[..end].to_vec()
            } else {
                let out =
                    self.take_solid_entry_with_cap(index, policy.max_solid_folder_size, max_entry)?;
                let keys = self.keys_for(index);
                verify_hashes(
                    &e.name,
                    e.crc32,
                    e.blake2sp.as_ref(),
                    e.split,
                    keys.as_ref(),
                    &out,
                )?;
                out
            };
            write_entry_secured(output_dir, policy, &budget, safe, entry, Some(&data))?;
        }
        Ok(())
    }
}

/// Builds deterministic RAR5 STORE archives.
pub struct Rar5Writer {
    files: BTreeMap<String, (NewEntry, Vec<u8>)>,
    dirs: BTreeMap<String, NewEntry>,
    /// Entry insertion order: (name, is_dir).
    order: Vec<(String, bool)>,
    password: Option<String>,
    kdf_count: u8,
    crypt_salt: Option<[u8; 16]>,
    crypt_iv: Option<[u8; 16]>,
    include_mtime: bool,
    include_crc32: bool,
}

impl Rar5Writer {
    #[must_use]
    pub fn new() -> Self {
        Self {
            files: BTreeMap::new(),
            dirs: BTreeMap::new(),
            order: Vec::new(),
            password: None,
            kdf_count: 18,
            crypt_salt: None,
            crypt_iv: None,
            include_mtime: true,
            include_crc32: true,
        }
    }

    /// Encrypt file data areas with RAR5 AES-256-CBC using the
    /// password. Deterministic per-entry salt and IV values are
    /// derived from the password, entry name, and index unless
    /// [`Self::with_crypt_params`] fixes them explicitly.
    #[must_use]
    pub fn with_password(mut self, password: &str) -> Self {
        self.password = (!password.is_empty()).then(|| password.to_string());
        self
    }

    /// PBKDF2 iteration count as a power of two (`2^kdf_count`,
    /// default 18 = 262,144).
    #[must_use]
    pub const fn with_kdf_count(mut self, kdf_count: u8) -> Self {
        self.kdf_count = kdf_count;
        self
    }

    /// Fix the salt and IV (testing / deterministic fixtures).
    #[must_use]
    pub const fn with_crypt_params(mut self, salt: [u8; 16], iv: [u8; 16]) -> Self {
        self.crypt_salt = Some(salt);
        self.crypt_iv = Some(iv);
        self
    }

    /// Include the modification time in file headers (default true).
    #[must_use]
    pub const fn with_include_mtime(mut self, include: bool) -> Self {
        self.include_mtime = include;
        self
    }

    /// Include CRC32 in file headers (default true; disabled for
    /// encrypted entries like the Ruby reference).
    #[must_use]
    pub const fn with_include_crc32(mut self, include: bool) -> Self {
        self.include_crc32 = include;
        self
    }

    fn prepare_entries(
        &self,
        _options: &WriteOptions,
        start_index: usize,
    ) -> Result<Vec<PreparedEntry>, ArchiveError> {
        let mut out = Vec::new();
        let mut index = start_index;
        for (name, is_dir) in &self.order {
            if *is_dir {
                let Some(entry) = self.dirs.get(name) else {
                    continue;
                };
                let mode = 0o040_000 | (entry.mode & 0o7777);
                let body =
                    file_header_body(name, 0, true, entry.mtime, mode, self.include_mtime, None);
                out.push(PreparedEntry {
                    name: name.clone(),
                    body,
                    extra: Vec::new(),
                    data: Vec::new(),
                    unpacked_size: 0,
                    mode,
                    is_dir: true,
                    include_mtime: self.include_mtime,
                    include_crc32: false,
                    mtime: entry.mtime,
                    encrypted: false,
                });
                continue;
            }
            let Some((entry, data)) = self.files.get(name) else {
                continue;
            };
            let mode = 0o100_000 | (entry.mode & 0o7777);
            let crypt = self.password.as_ref().map(|password| {
                let (salt, iv) = self.crypt_params(password, name, index);
                let check =
                    crate::rar::rar5_crypto::make_check(password.as_bytes(), &salt, self.kdf_count);
                crate::rar::rar5_crypto::CryptInfo {
                    flags: 0x0001,
                    kdf_count: self.kdf_count,
                    salt,
                    iv,
                    check: Some(check),
                }
            });
            let (data_area, extra, crc) =
                if let (Some(password), Some(info)) = (self.password.as_ref(), crypt.as_ref()) {
                    (
                        crate::rar::rar5_crypto::encrypt_entry(password.as_bytes(), info, data),
                        crate::rar::rar5_crypto::encode_crypt_record(info),
                        None,
                    )
                } else {
                    let crc = (self.include_crc32 && !data.is_empty())
                        .then(|| crate::archive_core::crc32(data));
                    (data.clone(), Vec::new(), crc)
                };
            let body = file_header_body(
                name,
                data.len() as u64,
                false,
                entry.mtime,
                mode,
                self.include_mtime,
                crc,
            );
            out.push(PreparedEntry {
                name: name.clone(),
                body,
                extra,
                data: data_area,
                unpacked_size: data.len() as u64,
                mode,
                is_dir: false,
                include_mtime: self.include_mtime,
                include_crc32: crc.is_some(),
                mtime: entry.mtime,
                encrypted: crypt.is_some(),
            });
            index += 1;
        }
        Ok(out)
    }

    fn crypt_params(&self, password: &str, name: &str, index: usize) -> ([u8; 16], [u8; 16]) {
        if let (Some(salt), Some(iv)) = (self.crypt_salt, self.crypt_iv) {
            return (salt, iv);
        }
        let mut salt_seed = Vec::new();
        salt_seed.extend_from_slice(b"omnizip-rar5-salt\0");
        salt_seed.extend_from_slice(password.as_bytes());
        salt_seed.extend_from_slice(&(index as u64).to_le_bytes());
        salt_seed.extend_from_slice(name.as_bytes());
        let salt_digest = crate::crypto::sha256(&salt_seed);
        let mut iv_seed = Vec::new();
        iv_seed.extend_from_slice(b"omnizip-rar5-iv\0");
        iv_seed.extend_from_slice(password.as_bytes());
        iv_seed.extend_from_slice(&(index as u64).to_le_bytes());
        iv_seed.extend_from_slice(name.as_bytes());
        let iv_digest = crate::crypto::sha256(&iv_seed);
        (
            salt_digest[..16].try_into().expect("16"),
            iv_digest[..16].try_into().expect("16"),
        )
    }

    /// Serialize the archive.
    ///
    /// # Errors
    ///
    /// Never in practice.
    pub fn finish_bytes(&mut self, options: &WriteOptions) -> Result<Vec<u8>, ArchiveError> {
        let entries = self.prepare_entries(options, 0)?;
        let mut out = Vec::new();
        out.extend_from_slice(&MAGIC_RAR5);
        write_main_block(&mut out, 0, None);
        for entry in &entries {
            let flags = entry_block_flags(entry);
            write_block(
                &mut out,
                rar5_block::FILE,
                flags,
                entry.body.clone(),
                &entry.extra,
                &entry.data,
            );
        }
        write_end_block(&mut out, 0);
        Ok(out)
    }

    /// Serialize into a RAR5 volume set where every volume stays
    /// within `max_volume_size` bytes. Entries are kept atomic when
    /// they fit in a volume; larger entries split across volumes with
    /// SPLIT_BEFORE/SPLIT_AFTER flags. Volume headers carry the
    /// volume flag and 1-based volume number (`N - 1` on volume N).
    ///
    /// # Errors
    ///
    /// [`ArchiveError::InvalidArchive`] when `max_volume_size` is too
    /// small for any block.
    pub fn finish_volumes(
        &mut self,
        options: &WriteOptions,
        max_volume_size: usize,
    ) -> Result<Vec<Vec<u8>>, ArchiveError> {
        if max_volume_size == 0 {
            return Err(ArchiveError::InvalidArchive(
                "rar5: volume size must be nonzero".into(),
            ));
        }
        // Ruby reference reserves 1024 bytes of header overhead per
        // volume when distributing whole entries.
        const HEADER_OVERHEAD: usize = 1024;
        let entries = self.prepare_entries(options, 0)?;
        let mut pages: Vec<Vec<VolumeItem>> = Vec::new();
        let mut current: Vec<VolumeItem> = Vec::new();
        let mut used = HEADER_OVERHEAD;
        for (index, entry) in entries.iter().enumerate() {
            let header_len = serialized_block_len(&entry.body, &entry.extra, &entry.data);
            let entry_len = header_len + entry.data.len();
            if used + entry_len <= max_volume_size {
                current.push(VolumeItem {
                    entry: index,
                    range: None,
                });
                used += entry_len;
                continue;
            }
            if !current.is_empty() {
                pages.push(std::mem::take(&mut current));
                used = HEADER_OVERHEAD;
            }
            if entry_len + HEADER_OVERHEAD <= max_volume_size {
                current.push(VolumeItem {
                    entry: index,
                    range: None,
                });
                used += entry_len;
                continue;
            }
            // The payload alone exceeds a volume: split across pages.
            let capacity = split_capacity(entry, max_volume_size)?;
            let mut offset = 0usize;
            while offset < entry.data.len() {
                let take = capacity.min(entry.data.len() - offset);
                current.push(VolumeItem {
                    entry: index,
                    range: Some((offset, offset + take)),
                });
                pages.push(std::mem::take(&mut current));
                used = HEADER_OVERHEAD;
                offset += take;
            }
        }
        if !current.is_empty() {
            pages.push(current);
        }
        if pages.is_empty() {
            pages.push(Vec::new());
        }
        let total = pages.len();
        let mut volumes = Vec::with_capacity(total);
        for (vi, items) in pages.iter().enumerate() {
            let number = vi + 1;
            let is_last = number == total;
            let mut out = Vec::new();
            out.extend_from_slice(&MAGIC_RAR5);
            let main_flags = if number > 1 { 0x0001 | 0x0002 } else { 0x0001 };
            write_main_block(
                &mut out,
                main_flags,
                (number > 1).then(|| (number - 1) as u64),
            );
            for item in items {
                let entry = &entries[item.entry];
                let mut flags = entry_block_flags(entry);
                let mut body = entry.body.clone();
                let data: &[u8] = match item.range {
                    Some((start, end)) => {
                        if start > 0 {
                            flags |= rar5_header_flags::SPLIT_BEFORE;
                        }
                        if end < entry.data.len() {
                            flags |= rar5_header_flags::SPLIT_AFTER;
                        }
                        if !entry.encrypted && !entry.is_dir {
                            // Non-final fragments carry the packed-slice
                            // CRC; the final fragment carries the full
                            // unpacked-file CRC (RAR5 split convention).
                            let crc = entry.include_crc32.then(|| {
                                if end < entry.data.len() {
                                    crate::archive_core::crc32(&entry.data[start..end])
                                } else {
                                    crate::archive_core::crc32(&entry.data)
                                }
                            });
                            body = file_header_body(
                                &entry.name,
                                entry.unpacked_size,
                                false,
                                entry.mtime,
                                entry.mode,
                                entry.include_mtime,
                                crc,
                            );
                        }
                        &entry.data[start..end]
                    }
                    None => &entry.data,
                };
                write_block(&mut out, rar5_block::FILE, flags, body, &entry.extra, data);
            }
            write_end_block(&mut out, if is_last { 0 } else { 1 });
            volumes.push(out);
        }
        Ok(volumes)
    }

    /// Write a multi-volume archive to disk using Ruby-compatible
    /// naming (`part`, `volume`, or `numeric`) and return the paths.
    ///
    /// # Errors
    ///
    /// As [`Self::finish_volumes`], plus file-system errors.
    pub fn write_volumes(
        &mut self,
        base_path: &Path,
        options: &WriteOptions,
        max_volume_size: usize,
        naming: &str,
    ) -> Result<Vec<std::path::PathBuf>, ArchiveError> {
        let volumes = self.finish_volumes(options, max_volume_size)?;
        let count = volumes.len();
        let mut paths = Vec::with_capacity(count);
        for (i, data) in volumes.iter().enumerate() {
            let path = volume_path(base_path, i + 1, naming);
            std::fs::write(&path, data).map_err(|e| {
                ArchiveError::InvalidArchive(format!("rar5: write {}: {e}", path.display()))
            })?;
            paths.push(path);
        }
        Ok(paths)
    }
}

struct PreparedEntry {
    name: String,
    body: Vec<u8>,
    extra: Vec<u8>,
    data: Vec<u8>,
    unpacked_size: u64,
    mode: u32,
    is_dir: bool,
    include_mtime: bool,
    include_crc32: bool,
    mtime: u64,
    encrypted: bool,
}

struct VolumeItem {
    entry: usize,
    range: Option<(usize, usize)>,
}

fn entry_block_flags(entry: &PreparedEntry) -> u64 {
    let mut flags = 0;
    if !entry.extra.is_empty() {
        flags |= rar5_header_flags::EXTRA_AREA;
    }
    if !entry.data.is_empty() {
        flags |= rar5_header_flags::DATA_AREA;
    }
    flags
}

fn block_header_len(body: &[u8], extra: &[u8], data_len: usize, flags: u64) -> usize {
    let mut flags = flags;
    if !extra.is_empty() {
        flags |= rar5_header_flags::EXTRA_AREA;
    }
    if data_len > 0 {
        flags |= rar5_header_flags::DATA_AREA;
    }
    let mut sized = Vec::new();
    write_vint(&mut sized, rar5_block::FILE);
    write_vint(&mut sized, flags);
    if flags & rar5_header_flags::EXTRA_AREA != 0 {
        write_vint(&mut sized, extra.len() as u64);
    }
    if flags & rar5_header_flags::DATA_AREA != 0 {
        write_vint(&mut sized, data_len as u64);
    }
    let header_size = sized.len() + body.len() + extra.len();
    4 + crate::rar::vint_len(header_size as u64) + header_size
}

/// Largest payload slice a split file fragment can carry in a volume
/// of `max_volume_size` bytes, accounting for signature, main header
/// (worst-case volume number), end header, and split file header.
fn split_capacity(entry: &PreparedEntry, max_volume_size: usize) -> Result<usize, ArchiveError> {
    const FIXED_OVERHEAD: usize = 8 + 9 + 8;
    let flags =
        entry_block_flags(entry) | rar5_header_flags::SPLIT_BEFORE | rar5_header_flags::SPLIT_AFTER;
    let base_header = block_header_len(&entry.body, &entry.extra, 0, flags);
    let mut take = max_volume_size
        .checked_sub(FIXED_OVERHEAD + base_header)
        .filter(|c| *c > 0)
        .ok_or_else(|| {
            ArchiveError::InvalidArchive("rar5: volume size too small for file header".into())
        })?;
    loop {
        let header = block_header_len(&entry.body, &entry.extra, take, flags);
        let total = FIXED_OVERHEAD + header + take;
        if total <= max_volume_size {
            return Ok(take);
        }
        let excess = total - max_volume_size;
        take = take.saturating_sub(excess.max(1));
        if take == 0 {
            return Err(ArchiveError::InvalidArchive(
                "rar5: volume size too small for file header".into(),
            ));
        }
    }
}

fn serialized_block_len(body: &[u8], extra: &[u8], data: &[u8]) -> usize {
    let mut sink = Vec::new();
    let mut flags = 0;
    if !extra.is_empty() {
        flags |= rar5_header_flags::EXTRA_AREA;
    }
    if !data.is_empty() {
        flags |= rar5_header_flags::DATA_AREA;
    }
    write_block(
        &mut sink,
        rar5_block::FILE,
        flags,
        body.to_vec(),
        extra,
        data,
    );
    sink.len()
}

/// Volume path from the base archive path, matching the Ruby
/// VolumeWriter naming patterns.
#[must_use]
pub fn volume_path(base_path: &Path, volume_number: usize, naming: &str) -> std::path::PathBuf {
    let parent = base_path.parent();
    let file_name = base_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "archive.rar".into());
    let (stem, ext) = file_name
        .rfind('.')
        .map_or((file_name.as_str(), ""), |dot| file_name.split_at(dot));
    let name = match naming {
        "volume" => format!("{stem}.vol{volume_number}{ext}"),
        "numeric" => {
            if volume_number == 1 {
                file_name.clone()
            } else {
                format!("{stem}.r{:02}", volume_number - 2)
            }
        }
        _ => format!("{stem}.part{volume_number}{ext}"),
    };
    match parent {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join(name),
        _ => std::path::PathBuf::from(name),
    }
}

impl Default for Rar5Writer {
    fn default() -> Self {
        Self::new()
    }
}

#[allow(clippy::too_many_arguments)]
fn file_header_body(
    name: &str,
    unpacked_size: u64,
    is_dir: bool,
    mtime: u64,
    mode: u32,
    include_mtime: bool,
    crc32: Option<u32>,
) -> Vec<u8> {
    let mut b = Vec::new();
    let mut file_flags = 0u64;
    if include_mtime {
        file_flags |= rar5_file_flags::TIME_PRESENT;
    }
    if crc32.is_some() {
        file_flags |= rar5_file_flags::CRC32_PRESENT;
    }
    if is_dir {
        file_flags |= rar5_file_flags::IS_DIR;
    }
    write_vint(&mut b, file_flags);
    write_vint(&mut b, unpacked_size);
    // Unix attributes carry the full file mode (type + permissions).
    write_vint(&mut b, u64::from(mode));

    if include_mtime {
        // mtime: 4-byte Unix seconds (per spec, flag 0x0002).
        b.extend_from_slice(&(mtime as u32).to_le_bytes());
    }
    if let Some(crc) = crc32 {
        b.extend_from_slice(&crc.to_le_bytes());
    }
    write_vint(&mut b, crate::rar::rar5_comp_info(0, false)); // method 0 = store
    write_vint(&mut b, host_os::UNIX);
    let name_bytes = name.as_bytes();
    write_vint(&mut b, name_bytes.len() as u64);
    b.extend_from_slice(name_bytes);
    b
}

fn write_main_block(out: &mut Vec<u8>, archive_flags: u64, volume_number: Option<u64>) {
    let mut body = Vec::new();
    write_vint(&mut body, archive_flags);
    if archive_flags & 0x0002 != 0 {
        write_vint(&mut body, volume_number.unwrap_or(0));
    }
    write_block(out, rar5_block::MAIN, 0, body, &[], &[]);
}

fn write_end_block(out: &mut Vec<u8>, end_flags: u64) {
    let mut body = Vec::new();
    write_vint(&mut body, end_flags);
    write_block(out, rar5_block::END, 0, body, &[], &[]);
}

fn write_block(out: &mut Vec<u8>, kind: u64, flags: u64, body: Vec<u8>, extra: &[u8], data: &[u8]) {
    let mut flags = flags;
    if !extra.is_empty() {
        flags |= rar5_header_flags::EXTRA_AREA;
    }
    if !data.is_empty() {
        flags |= rar5_header_flags::DATA_AREA;
    }
    // Build the size-then-content stream, then compute header_size
    // over type..end (excluding the size vint itself).
    let mut sized = Vec::new();
    write_vint(&mut sized, kind);
    write_vint(&mut sized, flags);
    if flags & rar5_header_flags::EXTRA_AREA != 0 {
        write_vint(&mut sized, extra.len() as u64);
    }
    if flags & rar5_header_flags::DATA_AREA != 0 {
        write_vint(&mut sized, data.len() as u64);
    }
    let header_size = sized.len() + body.len() + extra.len();
    let mut full = Vec::new();
    write_vint(&mut full, header_size as u64);
    full.extend_from_slice(&sized);
    full.extend_from_slice(&body);
    full.extend_from_slice(extra);

    let crc = crate::archive_core::crc32(&full);
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&full);
    out.extend_from_slice(data);
}

impl ArchiveWriter for Rar5Writer {
    fn add_file(
        &mut self,
        entry: &NewEntry,
        data: &[u8],
        _options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        if !self.files.contains_key(&entry.name) {
            self.order.push((entry.name.clone(), false));
        }
        self.files
            .insert(entry.name.clone(), (entry.clone(), data.to_vec()));
        Ok(())
    }

    fn add_directory(
        &mut self,
        entry: &NewEntry,
        _options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        if !self.dirs.contains_key(&entry.name) {
            self.order.push((entry.name.clone(), true));
        }
        self.dirs.insert(entry.name.clone(), entry.clone());
        Ok(())
    }

    fn add_symlink(
        &mut self,
        _entry: &NewEntry,
        _options: &WriteOptions,
    ) -> Result<(), ArchiveError> {
        Err(ArchiveError::UnsupportedFeature {
            reason: "rar5: symlink writing not supported".into(),
        })
    }

    fn finish(&mut self) -> Result<(), ArchiveError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn build() -> Vec<u8> {
        let opts = WriteOptions::deterministic().with_mtime(1_700_000_000);
        let mut w = Rar5Writer::new();
        w.add_directory(&NewEntry::directory("docs", &opts), &opts)
            .unwrap();
        w.add_file(
            &NewEntry::file("docs/readme.txt", &opts),
            b"rar5 round trip\n".repeat(40).as_slice(),
            &opts,
        )
        .unwrap();
        w.finish_bytes(&opts).unwrap()
    }

    #[test]
    fn round_trip_store() {
        let bytes = build();
        let mut r = Rar5Reader::from_bytes(&bytes).unwrap();
        let entries = r.entries().unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert!(names.contains(&"docs"), "{names:?}");
        assert!(names.contains(&"docs/readme.txt"), "{names:?}");
        let idx = names.iter().position(|n| *n == "docs/readme.txt").unwrap();
        assert_eq!(r.read_entry(idx).unwrap(), b"rar5 round trip\n".repeat(40));
    }

    #[test]
    fn deterministic() {
        assert_eq!(build(), build());
    }

    fn oracle_dir() -> Option<std::path::PathBuf> {
        let dir = Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../omnizip/spec/fixtures/rar/oracle"
        ));
        dir.exists().then(|| dir.to_path_buf())
    }

    #[test]
    fn writer_matches_oracle_single() {
        let Some(dir) = oracle_dir() else { return };
        let opts = WriteOptions::deterministic().with_mtime(1_700_000_000);
        let mut w = Rar5Writer::new()
            .with_include_mtime(false)
            .with_include_crc32(false);
        w.add_file(
            &NewEntry::file("test.txt", &opts),
            b"Test content for unrar",
            &opts,
        )
        .unwrap();
        let bytes = w.finish_bytes(&opts).unwrap();
        let oracle = std::fs::read(dir.join("rar5_single.rar")).unwrap();
        assert_eq!(bytes, oracle);
    }

    #[test]
    fn writer_matches_oracle_multivolume() {
        let Some(dir) = oracle_dir() else { return };
        let opts = WriteOptions::deterministic().with_mtime(1_700_000_000);
        let mut w = Rar5Writer::new()
            .with_include_mtime(false)
            .with_include_crc32(false);
        for i in 0..2 {
            let name = format!("compat{i}.txt");
            let data = format!("Compatible content {i}\n")
                .repeat(3000)
                .into_bytes();
            w.add_file(&NewEntry::file(name.clone(), &opts), &data, &opts)
                .unwrap();
        }
        let vols = w.finish_volumes(&opts, 65_536).unwrap();
        assert_eq!(vols.len(), 2);
        let p1 = std::fs::read(dir.join("rar5_mv.part1.rar")).unwrap();
        let p2 = std::fs::read(dir.join("rar5_mv.part2.rar")).unwrap();
        assert_eq!(vols[0], p1);
        assert_eq!(vols[1], p2);
    }

    #[test]
    fn writer_matches_oracle_multi_files_and_large() {
        let Some(dir) = oracle_dir() else { return };
        let opts = WriteOptions::deterministic().with_mtime(1_700_000_000);

        let mut w = Rar5Writer::new()
            .with_include_mtime(false)
            .with_include_crc32(false);
        for i in 1..=2 {
            let name = format!("file{i}.txt");
            let data = format!("Content {i}\n").repeat(10).into_bytes();
            w.add_file(&NewEntry::file(name, &opts), &data, &opts)
                .unwrap();
        }
        let bytes = w.finish_bytes(&opts).unwrap();
        let multi = std::fs::read(dir.join("rar5_multi_files.rar")).unwrap();
        assert_eq!(bytes, multi, "rar5_multi_files oracle mismatch");

        let mut wl = Rar5Writer::new();
        wl.add_file(
            &NewEntry::file("large.txt", &opts),
            "X".repeat(10_000).as_bytes(),
            &opts,
        )
        .unwrap();
        let lbytes = wl.finish_bytes(&opts).unwrap();
        let large = std::fs::read(dir.join("rar5_large.rar")).unwrap();
        assert_eq!(lbytes, large, "rar5_large oracle mismatch");
    }

    #[test]
    fn encrypted_round_trip() {
        let opts = WriteOptions::deterministic().with_mtime(1_700_000_000);
        let data = b"secret rar5 payload\n".repeat(30);
        let mut w = Rar5Writer::new()
            .with_password("hunter2")
            .with_kdf_count(10)
            .with_crypt_params([7u8; 16], [9u8; 16]);
        w.add_file(&NewEntry::file("secret.txt", &opts), &data, &opts)
            .unwrap();
        let bytes = w.finish_bytes(&opts).unwrap();
        let mut r = Rar5Reader::from_bytes(&bytes).unwrap();
        assert!(r.entries().unwrap()[0].name == "secret.txt");
        let mut wrong = Rar5Reader::from_bytes(&bytes)
            .unwrap()
            .with_password("wrong");
        assert!(wrong.read_entry(0).is_err());
        let mut ok = Rar5Reader::from_bytes(&bytes)
            .unwrap()
            .with_password("hunter2");
        assert_eq!(ok.read_entry(0).unwrap(), data);
        // Deterministic across runs.
        let mut w2 = Rar5Writer::new()
            .with_password("hunter2")
            .with_kdf_count(10)
            .with_crypt_params([7u8; 16], [9u8; 16]);
        w2.add_file(&NewEntry::file("secret.txt", &opts), &data, &opts)
            .unwrap();
        assert_eq!(w2.finish_bytes(&opts).unwrap(), bytes);
    }

    #[test]
    fn volume_split_across_volumes_round_trips() {
        let opts = WriteOptions::deterministic().with_mtime(1_700_000_000);
        let data: Vec<u8> = (0..40_000).map(|i| (i % 251) as u8).collect();
        let mut w = Rar5Writer::new();
        w.add_file(&NewEntry::file("big.bin", &opts), &data, &opts)
            .unwrap();
        let vols = w.finish_volumes(&opts, 10_000).unwrap();
        assert!(vols.len() > 1);
        assert!(vols.iter().all(|v| v.len() <= 10_000));
        let mut joined = Vec::new();
        for v in &vols {
            joined.extend_from_slice(v);
        }
        let mut r = Rar5Reader::from_bytes(&joined).unwrap();
        let entries = r.entries().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(r.read_entry(0).unwrap(), data);
    }

    #[test]
    fn reads_libarchive_stored_fixture() {
        let fixture = Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../omnizip/spec/fixtures/rar/libarchive_reference/test_read_format_rar5_stored.rar"
        ));
        if !fixture.exists() {
            return;
        }
        let mut r = Rar5Reader::open(fixture).unwrap();
        let entries = r.entries().unwrap();
        let idx = entries
            .iter()
            .position(|e| e.name == "helloworld.txt")
            .expect("fixture entry");
        let data = r.read_entry(idx).unwrap();
        assert_eq!(data, b"hello libarchive test suite!\n");
    }
}

#[cfg(test)]
mod rr_tests {
    use super::Rar5Reader;

    fn fixture(name: &str) -> Vec<u8> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/rr")
            .join(name);
        std::fs::read(path).unwrap()
    }

    /// Task 55: the CI-generated fixtures (ubuntu rar 6.x, RAR5,
    /// -rr3/-rr10). RR presence + version + span parse from real
    /// archives; plain twins report none.
    #[test]
    fn recovery_record_presence_and_metadata() {
        for (with_rr, plain, expected_percent) in [
            ("small_rr3.rar", "small_plain.rar", 3),
            ("mixed_rr10.rar", "mixed_plain.rar", 10),
        ] {
            let reader = Rar5Reader::from_bytes(&fixture(with_rr)).unwrap();
            let rr = reader
                .recovery_record()
                .unwrap_or_else(|| panic!("{with_rr}: no RR service header found"));
            // Validated against the CI fixtures + the unrar 7.2
            // source: percent first, then the {RB} header.
            assert!(rr.data_end > rr.data_start, "{with_rr}: empty RR span");
            assert_eq!(rr.percent, Some(expected_percent), "{with_rr}: percent");
            assert!(rr.crc32.is_some(), "{with_rr}: no RR-header CRC32");

            let plain_reader = Rar5Reader::from_bytes(&fixture(plain)).unwrap();
            assert!(
                plain_reader.recovery_record().is_none(),
                "{plain}: unexpected RR"
            );
        }
    }

    /// The RR archives decode identically to their pristine twins:
    /// adding the record changes nothing for the reader.
    #[test]
    fn rr_archives_read_like_plain() {
        for (with_rr, plain) in [
            ("small_rr3.rar", "small_plain.rar"),
            ("mixed_rr10.rar", "mixed_plain.rar"),
        ] {
            use crate::archive_core::ArchiveReader as _;
            let mut a = Rar5Reader::from_bytes(&fixture(with_rr)).unwrap();
            let mut b = Rar5Reader::from_bytes(&fixture(plain)).unwrap();
            let ea = a.entries().unwrap();
            let eb = b.entries().unwrap();
            assert_eq!(ea.len(), eb.len(), "{with_rr} entry count");
            for (x, y) in ea.iter().zip(eb.iter()) {
                assert_eq!(x.name, y.name, "{with_rr}");
                assert_eq!(x.size, y.size, "{with_rr} {}", x.name);
            }
        }
    }
}
