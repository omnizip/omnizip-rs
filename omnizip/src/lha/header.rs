//! LHA/LZH header parsing for header levels 0–3 and extended headers.
#![forbid(unsafe_code)]

use crate::archive_core::{ArchiveError, EntryKind};

/// Parsed LHA entry header.
#[derive(Clone, Debug)]
pub(crate) struct LhaHeader {
    pub name: String,
    pub method: String,
    pub comp_size: u64,
    pub orig_size: u64,
    pub mtime: Option<u64>,
    pub mode: Option<u32>,
    pub uid: Option<u32>,
    pub gid: Option<u32>,
    pub uname: String,
    pub gname: String,
    pub crc: Option<u16>,
    pub kind: EntryKind,
    pub data_start: usize,
    pub level: u8,
}

/// State accumulated from a base header and its extended headers.
#[derive(Default)]
struct HeaderState {
    filename: Option<String>,
    dirname: Option<String>,
    mode: Option<u32>,
    uid: Option<u32>,
    gid: Option<u32>,
    uname: String,
    gname: String,
    mtime: Option<u64>,
    header_crc: Option<u16>,
    header_crc_offset: Option<usize>,
    comp_size_override: Option<u64>,
    orig_size_override: Option<u64>,
    dos_attr: u8,
}

/// CRC-16/ARC (polynomial 0xA001, reflected, zero init) used by LHA for
/// file data and header checksums.
pub(crate) fn crc16(data: &[u8]) -> u16 {
    let mut crc = 0u16;
    for &byte in data {
        crc ^= u16::from(byte);
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xA001;
            } else {
                crc >>= 1;
            }
        }
    }
    crc
}

fn crc16_update(mut crc: u16, data: &[u8]) -> u16 {
    for &byte in data {
        crc ^= u16::from(byte);
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xA001;
            } else {
                crc >>= 1;
            }
        }
    }
    crc
}

/// Convert a 32-bit MS-DOS timestamp (used by header levels 0/1) to Unix
/// seconds.
fn dos_time_to_unix(raw: u32) -> Option<u64> {
    let second = u64::from(raw & 0x1f) * 2;
    let minute = u64::from((raw >> 5) & 0x3f);
    let hour = u64::from((raw >> 11) & 0x1f);
    let day = u32::from((raw >> 16) & 0x1f);
    let month = u32::from((raw >> 21) & 0x0f);
    let year = i64::from((raw >> 25) & 0x7f) + 1980;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour >= 24
        || minute >= 60
        || second >= 60
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    if days < 0 {
        return None;
    }
    let days = u64::try_from(days).ok()?;
    days.checked_mul(86_400)?
        .checked_add(hour * 3600 + minute * 60 + second)
}

/// Convert a Windows FILETIME (100 ns ticks since 1601-01-01) to Unix
/// seconds.
fn filetime_to_unix(raw: u64) -> Option<u64> {
    const EPOCH_DIFF: u64 = 116_444_736_000_000_000;
    raw.checked_sub(EPOCH_DIFF).map(|ticks| ticks / 10_000_000)
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = i64::from(month);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + i64::from(day) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn u16_at(data: &[u8], off: usize) -> Result<u16, ArchiveError> {
    data.get(off..off + 2)
        .map(|s| u16::from_le_bytes([s[0], s[1]]))
        .ok_or_else(|| ArchiveError::InvalidArchive("truncated LHA header".into()))
}

fn u32_at(data: &[u8], off: usize) -> Result<u32, ArchiveError> {
    data.get(off..off + 4)
        .map(|s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
        .ok_or_else(|| ArchiveError::InvalidArchive("truncated LHA header".into()))
}

fn u64_at(data: &[u8], off: usize) -> Result<u64, ArchiveError> {
    data.get(off..off + 8)
        .map(|s| {
            u64::from_le_bytes([
                s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7],
            ])
        })
        .ok_or_else(|| ArchiveError::InvalidArchive("truncated LHA header".into()))
}

/// Convert raw LHA name bytes to a `/`-separated UTF-8 string. Level 0
/// archives use `\` as an MS-DOS separator; levels 1–3 use byte 0xFF.
fn convert_name(bytes: &[u8], level: u8) -> String {
    let mapped: Vec<u8> = bytes
        .iter()
        .map(|&b| {
            if (level == 0 && b == b'\\') || (level != 0 && b == 0xFF) {
                b'/'
            } else {
                b
            }
        })
        .collect();
    String::from_utf8_lossy(&mapped).into_owned()
}

fn decode_utf16le(bytes: &[u8]) -> Result<String, ArchiveError> {
    if bytes.len() % 2 != 0 {
        return Err(ArchiveError::InvalidArchive(
            "odd-length UTF-16LE LHA name".into(),
        ));
    }
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
        .collect();
    Ok(String::from_utf16_lossy(&units))
}

/// Check the 5-byte `-xxx-` method field.
fn validate_method(data: &[u8], off: usize) -> Result<String, ArchiveError> {
    let bytes = data
        .get(off..off + 5)
        .ok_or_else(|| ArchiveError::InvalidArchive("truncated LHA method".into()))?;
    if bytes[0] != b'-' || bytes[4] != b'-' {
        return Err(ArchiveError::InvalidArchive("bad LHA method id".into()));
    }
    if !bytes[1..4]
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
    {
        return Err(ArchiveError::InvalidArchive("bad LHA method id".into()));
    }
    std::str::from_utf8(bytes)
        .map(str::to_string)
        .map_err(|_| ArchiveError::InvalidArchive("bad LHA method id".into()))
}

fn apply_extended(
    ext_type: u8,
    payload: &[u8],
    payload_abs_start: usize,
    state: &mut HeaderState,
) -> Result<(), ArchiveError> {
    match ext_type {
        0x00 => {
            if payload.len() >= 2 {
                state.header_crc = Some(u16::from_le_bytes([payload[0], payload[1]]));
                state.header_crc_offset = Some(payload_abs_start);
            }
        }
        0x01 => {
            if payload.is_empty() {
                state.filename = Some(String::new());
            } else {
                if payload[0] == 0 {
                    return Err(ArchiveError::InvalidArchive(
                        "LHA filename extended header starts with NUL".into(),
                    ));
                }
                state.filename = Some(convert_name(payload, 1));
            }
        }
        0x02 => {
            if payload.is_empty() || payload[0] == 0 {
                return Err(ArchiveError::InvalidArchive(
                    "invalid LHA directory extended header".into(),
                ));
            }
            let dirname = convert_name(payload, 1);
            if !dirname.ends_with('/') {
                return Err(ArchiveError::InvalidArchive(
                    "LHA directory name does not end with a separator".into(),
                ));
            }
            state.dirname = Some(dirname);
        }
        0x40 => {
            if payload.len() == 2 {
                state.dos_attr = (u16::from_le_bytes([payload[0], payload[1]]) & 0xff) as u8;
            }
        }
        0x41 => {
            if payload.len() == 24 {
                let mtime = u64_at(payload, 8)?;
                if let Some(seconds) = filetime_to_unix(mtime) {
                    state.mtime = Some(seconds);
                }
            }
        }
        0x42 => {
            if payload.len() == 16 {
                let comp = u64_at(payload, 0)?;
                let orig = u64_at(payload, 8)?;
                if comp > i64::MAX as u64 || orig > i64::MAX as u64 {
                    return Err(ArchiveError::InvalidArchive(
                        "LHA extended file size out of range".into(),
                    ));
                }
                state.comp_size_override = Some(comp);
                state.orig_size_override = Some(orig);
            }
        }
        0x44 => {
            if payload.is_empty() {
                state.filename = Some(String::new());
            } else if payload.len() % 2 != 0 || payload[0] == 0 {
                return Err(ArchiveError::InvalidArchive(
                    "invalid UTF-16LE LHA filename header".into(),
                ));
            } else {
                let name = decode_utf16le(payload)?;
                if name.is_empty() {
                    return Err(ArchiveError::InvalidArchive(
                        "empty UTF-16LE LHA filename".into(),
                    ));
                }
                state.filename = Some(name);
            }
        }
        0x45 => {
            if payload.is_empty() || payload.len() % 2 != 0 || payload[0] == 0 {
                return Err(ArchiveError::InvalidArchive(
                    "invalid UTF-16LE LHA directory header".into(),
                ));
            }
            let mut dirname = decode_utf16le(payload)?;
            dirname = dirname.replace('\u{FFFF}', "/");
            if !dirname.ends_with('/') {
                return Err(ArchiveError::InvalidArchive(
                    "LHA UTF-16 directory name does not end with a separator".into(),
                ));
            }
            state.dirname = Some(dirname);
        }
        0x50 => {
            if payload.len() == 2 {
                state.mode = Some(u32::from(u16::from_le_bytes([payload[0], payload[1]])));
            }
        }
        0x51 => {
            if payload.len() == 4 {
                state.gid = Some(u32::from(u16::from_le_bytes([payload[0], payload[1]])));
                state.uid = Some(u32::from(u16::from_le_bytes([payload[2], payload[3]])));
            }
        }
        0x52 => {
            if !payload.is_empty() {
                state.gname = String::from_utf8_lossy(payload)
                    .trim_end_matches('\0')
                    .to_string();
            }
        }
        0x53 => {
            if !payload.is_empty() {
                state.uname = String::from_utf8_lossy(payload)
                    .trim_end_matches('\0')
                    .to_string();
            }
        }
        0x54 => {
            if payload.len() == 4 {
                state.mtime = Some(u64::from(u32::from_le_bytes([
                    payload[0], payload[1], payload[2], payload[3],
                ])));
            }
        }
        0x7f => {
            if payload.len() == 16 {
                state.dos_attr = (u16::from_le_bytes([payload[0], payload[1]]) & 0xff) as u8;
                state.mode = Some(u32::from(u16::from_le_bytes([payload[2], payload[3]])));
                state.gid = Some(u32::from(u16::from_le_bytes([payload[4], payload[5]])));
                state.uid = Some(u32::from(u16::from_le_bytes([payload[6], payload[7]])));
            }
        }
        0xff => {
            if payload.len() == 20 {
                state.mode = Some(u32::from_le_bytes([
                    payload[0], payload[1], payload[2], payload[3],
                ]));
                state.gid = Some(u32::from_le_bytes([
                    payload[4], payload[5], payload[6], payload[7],
                ]));
                state.uid = Some(u32::from_le_bytes([
                    payload[8], payload[9], payload[10], payload[11],
                ]));
            }
        }
        _ => {}
    }
    Ok(())
}

/// Parse the next header starting at `cursor`. Returns `Ok(None)` at a
/// zero end marker or at clean EOF.
pub(crate) fn parse_next(
    data: &[u8],
    cursor: usize,
) -> Result<Option<(LhaHeader, usize)>, ArchiveError> {
    if cursor >= data.len() {
        return Ok(None);
    }
    if data[cursor] == 0 {
        return Ok(None);
    }
    if data.len() - cursor < 21 {
        return Err(ArchiveError::InvalidArchive("truncated LHA header".into()));
    }
    let level = data[cursor + 20];
    let header = match level {
        0 => parse_level0(data, cursor)?,
        1 => parse_level1(data, cursor)?,
        2 => parse_level2(data, cursor)?,
        3 => parse_level3(data, cursor)?,
        other => {
            return Err(ArchiveError::InvalidArchive(format!(
                "unsupported LHA header level {other}"
            )));
        }
    };
    let next = header
        .data_start
        .checked_add(usize::try_from(header.comp_size).map_err(|_| {
            ArchiveError::InvalidArchive("LHA compressed size overflow".into())
        })?)
        .ok_or_else(|| ArchiveError::InvalidArchive("LHA member offset overflow".into()))?;
    if next > data.len() {
        return Err(ArchiveError::InvalidArchive(
            "truncated LHA member data".into(),
        ));
    }
    Ok(Some((header, next)))
}

fn validate_checksum(data: &[u8], cursor: usize, header_len: usize) -> Result<(), ArchiveError> {
    let stored = data[cursor + 1];
    let mut sum = 0u8;
    for &byte in &data[cursor + 2..cursor + header_len] {
        sum = sum.wrapping_add(byte);
    }
    if sum != stored {
        return Err(ArchiveError::InvalidArchive(
            "LHA header checksum mismatch".into(),
        ));
    }
    Ok(())
}

/// Finish assembling an entry from the base fields and accumulated
/// extended-header state.
#[allow(clippy::too_many_arguments)]
fn finish_header(
    mut state: HeaderState,
    base_name: String,
    method: String,
    comp_field: u64,
    orig_field: u64,
    dos_mtime: Option<u64>,
    level: u8,
    data_start: usize,
    crc: Option<u16>,
    default_mtime: Option<u64>,
) -> Result<LhaHeader, ArchiveError> {
    let comp_size = state.comp_size_override.unwrap_or(comp_field);
    let orig_size = state.orig_size_override.unwrap_or(orig_field);
    let filename = state.filename.take().unwrap_or(base_name);
    let dirname = state.dirname.take();
    let full_name = match &dirname {
        Some(dir) => format!("{dir}{filename}"),
        None => filename,
    };
    let mode_bits = state.mode;
    let method_is_dir = method == "-lhd-";
    let mut is_dir = method_is_dir;
    let mut is_symlink = false;
    if let Some(mode) = mode_bits {
        match mode & 0o170_000 {
            0o040_000 => is_dir = true,
            0o120_000 => is_symlink = true,
            _ => {}
        }
    }
    // A stored entry with an empty filename but a directory prefix is an
    // empty-directory marker (libarchive's rule).
    if !is_dir
        && filename_is_empty(&full_name, dirname.as_deref())
        && method == "-lh0-"
        && dirname.as_deref().is_some_and(|d| !d.is_empty())
    {
        is_dir = true;
    }
    if is_dir {
        if full_name.is_empty() {
            return Err(ArchiveError::InvalidArchive(
                "LHA directory entry has no name".into(),
            ));
        }
    } else if is_symlink {
        let Some((path, target)) = full_name.split_once('|') else {
            return Err(ArchiveError::InvalidArchive(
                "LHA symlink entry is missing the '|' target".into(),
            ));
        };
        if path.is_empty() {
            return Err(ArchiveError::InvalidArchive(
                "LHA symlink entry has an empty path".into(),
            ));
        }
        return Ok(LhaHeader {
            name: path.to_string(),
            method,
            comp_size,
            orig_size,
            mtime: state.mtime.or(dos_mtime).or(default_mtime),
            mode: Some(mode_bits.unwrap_or(0o777) & 0o7777),
            uid: state.uid,
            gid: state.gid,
            uname: state.uname,
            gname: state.gname,
            crc,
            kind: EntryKind::Symlink(target.to_string()),
            data_start,
            level,
        });
    } else if full_name.trim_end_matches('/').is_empty() {
        return Err(ArchiveError::InvalidArchive(
            "LHA entry has no filename".into(),
        ));
    }

    let perms = match mode_bits {
        Some(mode) => mode & 0o7777,
        None => {
            let mut defaults = if is_dir { 0o777 } else { 0o666 };
            if state.dos_attr & 1 != 0 {
                defaults &= !0o222;
            }
            defaults
        }
    };
    let kind = if is_dir {
        EntryKind::Directory
    } else {
        EntryKind::Regular
    };
    Ok(LhaHeader {
        name: full_name,
        method,
        comp_size,
        orig_size,
        mtime: state.mtime.or(dos_mtime).or(default_mtime),
        mode: Some(perms),
        uid: state.uid,
        gid: state.gid,
        uname: state.uname,
        gname: state.gname,
        crc,
        kind,
        data_start,
        level,
    })
}

fn filename_is_empty(full_name: &str, dirname: Option<&str>) -> bool {
    match dirname {
        Some(dir) => full_name == dir,
        None => full_name.is_empty(),
    }
}

fn parse_level0(data: &[u8], cursor: usize) -> Result<LhaHeader, ArchiveError> {
    let p0 = usize::from(data[cursor]);
    let total = p0
        .checked_add(2)
        .ok_or_else(|| ArchiveError::InvalidArchive("LHA header size overflow".into()))?;
    if total < 22 {
        return Err(ArchiveError::InvalidArchive("invalid LHA level-0 header".into()));
    }
    if cursor + total > data.len() {
        return Err(ArchiveError::InvalidArchive("truncated LHA header".into()));
    }
    validate_checksum(data, cursor, total)?;
    let method = validate_method(data, cursor + 2)?;
    let comp_field = u64::from(u32_at(data, cursor + 7)?);
    let orig_field = u64::from(u32_at(data, cursor + 11)?);
    let dos_raw = u32_at(data, cursor + 15)?;
    let dos_mtime = dos_time_to_unix(dos_raw);
    let attr = data[cursor + 19];
    let namelen = usize::from(data[cursor + 21]);
    let name_start = cursor + 22;
    let name_end = name_start
        .checked_add(namelen)
        .ok_or_else(|| ArchiveError::InvalidArchive("LHA name overflow".into()))?;
    if name_end > cursor + total {
        return Err(ArchiveError::InvalidArchive(
            "LHA filename exceeds header".into(),
        ));
    }
    let base_name = convert_name(&data[name_start..name_end], 0);
    let total_i = isize::try_from(total).unwrap_or(isize::MAX);
    let extdsize = total_i - 24 - isize::try_from(namelen).unwrap_or(isize::MAX);
    let mut state = HeaderState {
        dos_attr: attr,
        ..HeaderState::default()
    };
    let mut crc = None;
    if extdsize < 0 {
        if extdsize != -2 {
            return Err(ArchiveError::InvalidArchive("invalid LHA level-0 header".into()));
        }
    } else {
        crc = Some(u16_at(data, name_end)?);
        if extdsize > 0 {
            let ext_start = name_end + 2;
            let ext_len = usize::try_from(extdsize)
                .map_err(|_| ArchiveError::InvalidArchive("LHA extended header size".into()))?;
            let ext_end = ext_start + ext_len;
            if ext_end > cursor + total {
                return Err(ArchiveError::InvalidArchive(
                    "LHA extended header exceeds header".into(),
                ));
            }
            let ext = &data[ext_start..ext_end];
            if ext.len() >= 12 && ext[0] == b'U' {
                let unix_mtime = u32_at(ext, 2)?;
                let mode = u16_at(ext, 6)?;
                let uid = u16_at(ext, 8)?;
                let gid = u16_at(ext, 10)?;
                state.mtime = Some(u64::from(unix_mtime));
                state.mode = Some(u32::from(mode));
                state.uid = Some(u32::from(uid));
                state.gid = Some(u32::from(gid));
            }
        }
    }
    let data_start = cursor + total;
    finish_header(
        state,
        base_name,
        method,
        comp_field,
        orig_field,
        dos_mtime,
        0,
        data_start,
        crc,
        None,
    )
}

fn parse_level1(data: &[u8], cursor: usize) -> Result<LhaHeader, ArchiveError> {
    if data.len() - cursor < 22 {
        return Err(ArchiveError::InvalidArchive("truncated LHA header".into()));
    }
    let fixed_len = usize::from(data[cursor]);
    if fixed_len < 25 {
        return Err(ArchiveError::InvalidArchive("invalid LHA level-1 header".into()));
    }
    let fixed_end = cursor
        .checked_add(fixed_len)
        .ok_or_else(|| ArchiveError::InvalidArchive("LHA header size overflow".into()))?;
    // The stored size excludes the two-byte size/checksum prefix and
    // includes the first two bytes of the extended-header area, so the
    // checksum covers `fixed_len` bytes starting at offset 2.
    if fixed_end.checked_add(2).is_none_or(|end| end > data.len()) {
        return Err(ArchiveError::InvalidArchive("truncated LHA header".into()));
    }
    validate_checksum(
        data,
        cursor,
        fixed_len
            .checked_add(2)
            .ok_or_else(|| ArchiveError::InvalidArchive("LHA header size overflow".into()))?,
    )?;
    let method = validate_method(data, cursor + 2)?;
    let comp_field = u64::from(u32_at(data, cursor + 7)?);
    let orig_field = u64::from(u32_at(data, cursor + 11)?);
    let dos_mtime = dos_time_to_unix(u32_at(data, cursor + 15)?);
    let attr = data[cursor + 19];
    let namelen = usize::from(data[cursor + 21]);
    if 25 + namelen > fixed_len {
        return Err(ArchiveError::InvalidArchive(
            "LHA level-1 filename exceeds header".into(),
        ));
    }
    let name_start = cursor + 22;
    let name_end = name_start + namelen;
    let base_name = convert_name(&data[name_start..name_end], 1);
    let crc = Some(u16_at(data, name_end)?);
    let mut state = HeaderState {
        dos_attr: attr,
        ..HeaderState::default()
    };

    let mut pos = fixed_end;
    loop {
        if pos + 2 > data.len() {
            return Err(ArchiveError::InvalidArchive(
                "truncated LHA extended header".into(),
            ));
        }
        let size = usize::from(u16_at(data, pos)?);
        if size == 0 {
            pos += 2;
            break;
        }
        if size < 3 {
            return Err(ArchiveError::InvalidArchive(
                "invalid LHA extended header size".into(),
            ));
        }
        let end = pos
            .checked_add(size)
            .ok_or_else(|| ArchiveError::InvalidArchive("LHA extended header overflow".into()))?;
        if end > data.len() {
            return Err(ArchiveError::InvalidArchive(
                "truncated LHA extended header".into(),
            ));
        }
        let ext_type = data[pos + 2];
        apply_extended(ext_type, &data[pos + 3..end], pos + 3, &mut state)?;
        pos = end;
    }
    let ext_total = pos - fixed_end;
    let adjusted = comp_field
        .checked_add(2)
        .ok_or_else(|| ArchiveError::InvalidArchive("LHA size overflow".into()))?;
    if ext_total as u64 > adjusted {
        return Err(ArchiveError::InvalidArchive(
            "LHA extended headers exceed compressed size".into(),
        ));
    }
    let comp_size = adjusted - ext_total as u64;
    finish_header(
        state,
        base_name,
        method,
        comp_size,
        orig_field,
        dos_mtime,
        1,
        pos,
        crc,
        None,
    )
}

fn parse_level2(data: &[u8], cursor: usize) -> Result<LhaHeader, ArchiveError> {
    if data.len() - cursor < 24 {
        return Err(ArchiveError::InvalidArchive("truncated LHA header".into()));
    }
    let header_size = usize::from(u16_at(data, cursor)?);
    if header_size < 24 {
        return Err(ArchiveError::InvalidArchive("invalid LHA level-2 header".into()));
    }
    let header_end = cursor
        .checked_add(header_size)
        .ok_or_else(|| ArchiveError::InvalidArchive("LHA header size overflow".into()))?;
    if header_end > data.len() {
        return Err(ArchiveError::InvalidArchive("truncated LHA header".into()));
    }
    let method = validate_method(data, cursor + 2)?;
    let comp_field = u64::from(u32_at(data, cursor + 7)?);
    let orig_field = u64::from(u32_at(data, cursor + 11)?);
    let mtime = Some(u64::from(u32_at(data, cursor + 15)?));
    let attr = data[cursor + 19];
    let crc = Some(u16_at(data, cursor + 21)?);
    let mut state = HeaderState {
        dos_attr: attr,
        ..HeaderState::default()
    };
    let ext_start = cursor + 24;
    let (ext_total, pos) = parse_ext_block(data, ext_start, header_end, 2, &mut state)?;
    let padding = header_size - 24 - ext_total;
    if padding > 1 {
        return Err(ArchiveError::InvalidArchive(
            "invalid LHA level-2 header padding".into(),
        ));
    }
    let data_start = cursor + header_size;
    if pos + padding != data_start {
        return Err(ArchiveError::InvalidArchive(
            "invalid LHA level-2 header layout".into(),
        ));
    }
    validate_header_crc(data, cursor, header_size, &state)?;
    finish_header(
        state,
        String::new(),
        method,
        comp_field,
        orig_field,
        None,
        2,
        data_start,
        crc,
        mtime,
    )
}

fn parse_level3(data: &[u8], cursor: usize) -> Result<LhaHeader, ArchiveError> {
    if data.len() - cursor < 32 {
        return Err(ArchiveError::InvalidArchive("truncated LHA header".into()));
    }
    if u16_at(data, cursor)? != 4 {
        return Err(ArchiveError::InvalidArchive(
            "invalid LHA level-3 size field length".into(),
        ));
    }
    let header_size = usize::try_from(u32_at(data, cursor + 24)?)
        .map_err(|_| ArchiveError::InvalidArchive("LHA header size overflow".into()))?;
    if header_size < 32 {
        return Err(ArchiveError::InvalidArchive("invalid LHA level-3 header".into()));
    }
    let header_end = cursor
        .checked_add(header_size)
        .ok_or_else(|| ArchiveError::InvalidArchive("LHA header size overflow".into()))?;
    if header_end > data.len() {
        return Err(ArchiveError::InvalidArchive("truncated LHA header".into()));
    }
    if header_size > 65536 {
        return Err(ArchiveError::InvalidArchive(
            "LHA level-3 header exceeds size limit".into(),
        ));
    }
    let method = validate_method(data, cursor + 2)?;
    let comp_field = u64::from(u32_at(data, cursor + 7)?);
    let orig_field = u64::from(u32_at(data, cursor + 11)?);
    let mtime = Some(u64::from(u32_at(data, cursor + 15)?));
    let attr = data[cursor + 19];
    let crc = Some(u16_at(data, cursor + 21)?);
    let mut state = HeaderState {
        dos_attr: attr,
        ..HeaderState::default()
    };
    let ext_start = cursor + 28;
    let (ext_total, _) = parse_ext_block(data, ext_start, header_end, 4, &mut state)?;
    let padding = header_size - 28 - ext_total;
    if padding != 0 {
        return Err(ArchiveError::InvalidArchive(
            "invalid LHA level-3 header padding".into(),
        ));
    }
    validate_header_crc(data, cursor, header_size, &state)?;
    let data_start = cursor + header_size;
    finish_header(
        state,
        String::new(),
        method,
        comp_field,
        orig_field,
        None,
        3,
        data_start,
        crc,
        mtime,
    )
}

/// Parse an extended-header chain inside `[start, limit)`. Returns
/// `(total_bytes_consumed, end_position)`.
fn parse_ext_block(
    data: &[u8],
    start: usize,
    limit: usize,
    width: usize,
    state: &mut HeaderState,
) -> Result<(usize, usize), ArchiveError> {
    let mut pos = start;
    loop {
        if pos + width > limit {
            return Err(ArchiveError::InvalidArchive(
                "truncated LHA extended header".into(),
            ));
        }
        let size = if width == 2 {
            usize::from(u16_at(data, pos)?)
        } else {
            usize::try_from(u32_at(data, pos)?)
                .map_err(|_| ArchiveError::InvalidArchive("LHA extended header overflow".into()))?
        };
        if size == 0 {
            pos += width;
            break;
        }
        if size <= width {
            return Err(ArchiveError::InvalidArchive(
                "invalid LHA extended header size".into(),
            ));
        }
        let end = pos
            .checked_add(size)
            .ok_or_else(|| ArchiveError::InvalidArchive("LHA extended header overflow".into()))?;
        if end > limit {
            return Err(ArchiveError::InvalidArchive(
                "LHA extended header exceeds header".into(),
            ));
        }
        let ext_type = data[pos + width];
        apply_extended(
            ext_type,
            &data[pos + width + 1..end],
            pos + width + 1,
            state,
        )?;
        pos = end;
    }
    Ok((pos - start, pos))
}

fn validate_header_crc(
    data: &[u8],
    cursor: usize,
    header_size: usize,
    state: &HeaderState,
) -> Result<(), ArchiveError> {
    let Some(stored) = state.header_crc else {
        return Err(ArchiveError::InvalidArchive(
            "LHA header is missing its header CRC".into(),
        ));
    };
    let Some(off) = state.header_crc_offset else {
        return Err(ArchiveError::InvalidArchive(
            "LHA header is missing its header CRC".into(),
        ));
    };
    let rel = off
        .checked_sub(cursor)
        .filter(|rel| *rel + 2 <= header_size)
        .ok_or_else(|| ArchiveError::InvalidArchive("LHA header CRC offset out of range".into()))?;
    let mut crc = 0u16;
    let header = &data[cursor..cursor + header_size];
    crc = crc16_update(crc, &header[..rel]);
    crc = crc16_update(crc, &[0, 0]);
    crc = crc16_update(crc, &header[rel + 2..]);
    if crc != stored {
        return Err(ArchiveError::InvalidArchive(
            "LHA header CRC mismatch".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc16_known_vector() {
        assert_eq!(crc16(b"123456789"), 0xBB3D);
        assert_eq!(crc16(b""), 0);
    }

    #[test]
    fn dos_time_round_trips_known_date() {
        // 2023-11-14 22:13:20 (DOS date/time fields).
        let year_offset = 2023 - 1980;
        let raw = (year_offset << 25) | (11 << 21) | (14 << 16) | (22 << 11) | (13 << 5) | (20 / 2);
        assert_eq!(dos_time_to_unix(raw), Some(1_700_000_000));
    }
}
