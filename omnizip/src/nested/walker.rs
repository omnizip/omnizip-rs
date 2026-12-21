//! Single-level archive extraction: the Rust port of the Ruby
//! omnizip::nested `Archive#extract` (non-recursive) flow.
//!
//! Mirrors the Ruby extractor registry: gzip/xz decompress and chain
//! into the inner format (raw fallback named after the source file);
//! container formats (zip/tar/cpio/ole/xar) list entries at the root;
//! rpm writes its raw payload under the `{base}.{format}.{ext}` rule;
//! cab extracts directly or, for self-extracting executables, via the
//! embedded-cabinet search. Nested archive entries stay as raw leaf
//! files, exactly like the Ruby single-level flow.

use crate::nested::detect_bytes;
use crate::nested::error::{Error, Result};

/// Maximum composite-chain depth (gz/xz wrapping), bounding hostile
/// inputs.
pub const MAX_DEPTH: usize = 16;

/// One extracted file: `path` relative to the extraction root
/// (`/`-separated) and its decoded content.
#[derive(Debug, Clone, PartialEq)]
pub struct ExtractedFile {
    pub path: String,
    pub content: Vec<u8>,
}

/// Extract `data` (whose file name is `source_name`) into `out`, once.
/// Nested archive entries stay as raw leaf files.
pub fn extract_once(
    data: &[u8],
    source_name: &str,
    depth: usize,
    out: &mut Vec<ExtractedFile>,
) -> Result<()> {
    if depth > MAX_DEPTH {
        return Err(Error::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("composite chain exceeds {MAX_DEPTH}"),
        )));
    }
    match detect_bytes(data) {
        Some("gzip") => {
            let mut decoder = flate2::read::GzDecoder::new(data);
            let mut inner = Vec::new();
            std::io::Read::read_to_end(&mut decoder, &mut inner)?;
            extract_inner(&inner, source_name, depth + 1, out)
        }
        Some("xz") => {
            let inner = crate::lzma::xz_container::xz_decompress(data).map_err(|e| {
                Error::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("xz: {e}"),
                ))
            })?;
            extract_inner(&inner, source_name, depth + 1, out)
        }
        Some("zip") => extract_entries(crate::zip::ZipReader::from_bytes(data)?, out),
        Some("tar") => extract_entries(crate::tar::TarReader::from_bytes(data)?, out),
        Some("cpio") => extract_entries(crate::cpio::CpioReader::from_bytes(data)?, out),
        Some("xar") => {
            let before = out.len();
            extract_entries(crate::xar::reader::XarReader::from_bytes(data)?, out)?;
            // Ruby XarExtractor renames every extracted "Payload" file
            // to "Payload.cpio.gz" after extraction.
            for file in &mut out[before..] {
                if file.path.rsplit('/').next() == Some("Payload") {
                    file.path.push_str(".cpio.gz");
                }
            }
            Ok(())
        }
        Some("ole") => extract_ole(data, out),
        Some("rpm") => extract_rpm(data, source_name, out),
        Some("cab") => extract_cab_data(data, out),
        // Ruby `SevenZipExtractor` handles both: a plain 7z parses at
        // offset zero, a self-extracting executable is located through
        // the embedded-signature scan, and older Microsoft cab-SFX
        // toolchains fall back to the cab search (NestedCabFallback).
        Some("seven_zip" | "exe") => extract_seven_zip_or_cab(data, out),
        _ => Err(Error::UnknownArchive {
            path: source_name.to_string(),
        }),
    }
}

/// Ruby `Extractor#extract_inner`: the decompressed data is extracted
/// again when its format has an extractor, or written raw under the
/// source's basename minus its last extension.
fn extract_inner(
    data: &[u8],
    source_name: &str,
    depth: usize,
    out: &mut Vec<ExtractedFile>,
) -> Result<()> {
    match detect_bytes(data) {
        Some("gzip") | Some("xz") | Some("zip") | Some("tar") | Some("cpio") | Some("xar")
        | Some("ole") | Some("rpm") | Some("cab") | Some("seven_zip") | Some("exe") => {
            extract_once(data, source_name, depth, out)
        }
        _ => {
            let base = source_name.rsplit_once('.').map_or(source_name, |(b, _)| b);
            out.push(ExtractedFile {
                path: base.to_string(),
                content: data.to_vec(),
            });
            Ok(())
        }
    }
}

/// Reject path traversal and absolute components; join with `/`.
fn join_path(name: &str) -> Option<String> {
    let name = name.replace('\\', "/");
    if name.starts_with('/') || name.split('/').any(|seg| seg == "..") || name.contains(':') {
        return None;
    }
    Some(name)
}

fn is_dir_entry(kind: &crate::archive_core::EntryKind) -> bool {
    kind == &crate::archive_core::EntryKind::Directory
}

fn extract_entries<R: crate::archive_core::ArchiveReader>(
    mut reader: R,
    out: &mut Vec<ExtractedFile>,
) -> Result<()> {
    let entries = crate::archive_core::ArchiveReader::entries(&mut reader)?;
    for (i, entry) in entries.iter().enumerate() {
        if is_dir_entry(&entry.kind) {
            continue;
        }
        let Some(full) = join_path(&entry.name) else {
            continue;
        };
        let content = crate::archive_core::ArchiveReader::read_entry(&mut reader, i)?;
        out.push(ExtractedFile {
            path: full,
            content,
        });
    }
    Ok(())
}

fn extract_ole(data: &[u8], out: &mut Vec<ExtractedFile>) -> Result<()> {
    // MSI databases extract their File-table files through the Media
    // cabinets (embedded `#name` streams); other OLE compound
    // documents keep the raw stream dump (Ruby OleExtractor).
    if let Ok(files) = extract_msi_files(data) {
        if !files.is_empty() {
            out.extend(files);
            return Ok(());
        }
    }
    let reader = crate::ole::reader::OleReader::from_bytes(data)?;
    let mut lookups: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut dumped = Vec::new();
    for (name, is_dir, _size) in reader.stream_paths() {
        if is_dir {
            continue;
        }
        let content = reader.read_stream(&name)?;
        let base = sanitize_ole_filename(&name);
        let count = lookups.entry(base.clone()).or_insert(0);
        *count += 1;
        let filename = if *count > 1 {
            format!("{base}{count}")
        } else {
            base
        };
        dumped.push(ExtractedFile {
            path: filename,
            content,
        });
    }
    // Ruby `rename_archives`: CAB payloads get a `.cab` suffix.
    for mut file in dumped {
        if is_cab(&file.content) {
            file.path.push_str(".cab");
        }
        out.push(file);
    }
    Ok(())
}

fn extract_msi_files(data: &[u8]) -> std::result::Result<Vec<ExtractedFile>, ()> {
    use crate::ole::msi::MsiReader;

    let msi = MsiReader::from_bytes(data).map_err(|_| ())?;
    let entries = msi.install_entries();
    let media = msi.media_rows();
    if media.is_empty() {
        return Ok(Vec::new());
    }
    let ole = crate::ole::reader::OleReader::from_bytes(data).map_err(|_| ())?;
    let streams = ole.stream_paths();
    let mut by_key: std::collections::HashMap<&str, &crate::ole::msi::MsiFileEntry> =
        std::collections::HashMap::new();
    for entry in &entries {
        by_key.insert(entry.file_key.as_str(), entry);
    }
    let mut out = Vec::new();
    for row in &media {
        if row.cabinet.is_empty() {
            continue;
        }
        let Some(cab_data) = embedded_cabinet(&ole, &streams, &row.cabinet) else {
            continue;
        };
        let Ok(cab) = crate::microsoft::Cabinet::parse(cab_data) else {
            continue;
        };
        let Ok(contents) = cab.extract_all() else {
            continue;
        };
        for (idx, content) in contents {
            let Some(cab_file) = cab.files.get(idx) else {
                continue;
            };
            let key = basename_of(&cab_file.name);
            let matched = by_key.get(key.as_str()).copied();
            let rel = matched
                .map(|e| e.path.as_str())
                .filter(|p| !p.is_empty())
                .unwrap_or(&key);
            let Some(path) = join_path(rel) else {
                continue;
            };
            out.push(ExtractedFile {
                path: path.clone(),
                content: content.clone(),
            });
            if let Some(entry) = matched {
                let key_name = basename_of(&entry.file_key);
                let target_name = basename_of(&path);
                if !key_name.is_empty() && !key_name.eq_ignore_ascii_case(&target_name) {
                    let alias = match path.rsplit_once('/') {
                        Some((dir, _)) => format!("{dir}/{key_name}"),
                        None => key_name,
                    };
                    if alias != path && !out.iter().any(|f| f.path == alias) {
                        out.push(ExtractedFile {
                            path: alias,
                            content,
                        });
                    }
                }
            }
        }
    }
    Ok(out)
}

fn embedded_cabinet(
    ole: &crate::ole::reader::OleReader,
    streams: &[(String, bool, u64)],
    cabinet: &str,
) -> Option<Vec<u8>> {
    let name = cabinet.strip_prefix('#')?;
    for (path, is_dir, _) in streams {
        if *is_dir {
            continue;
        }
        let encoded: Vec<u16> = path.encode_utf16().collect();
        if crate::ole::msi::decode_stream_name(&encoded) == name {
            if let Ok(data) = ole.read_stream(path) {
                if is_cab(&data) {
                    return Some(data);
                }
            }
        }
    }
    for probe in [name.to_string(), cabinet.to_string()] {
        if let Ok(data) = ole.read_stream(&probe) {
            if is_cab(&data) {
                return Some(data);
            }
        }
    }
    for prefix in [0x01u8, 0x05u8] {
        let mut units: Vec<u16> = vec![u16::from(prefix)];
        units.extend(
            name.chars()
                .map(|c| u16::try_from(c as u32).unwrap_or(u16::MAX)),
        );
        let probe = String::from_utf16_lossy(&units);
        if let Ok(data) = ole.read_stream(&probe) {
            if is_cab(&data) {
                return Some(data);
            }
        }
    }
    None
}

fn basename_of(name: &str) -> String {
    name.rsplit(['/', '\\']).next().unwrap_or(name).to_string()
}

fn is_cab(data: &[u8]) -> bool {
    data.len() >= 8 && &data[0..8] == b"MSCF\x00\x00\x00\x00"
}

fn sanitize_ole_filename(name: &str) -> String {
    let base = basename_of(name);
    base.trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Extract `data` and recursively expand nested archives (detected by
/// content): a nested archive's contents replace it under a directory
/// named after its path. Nested archives that fail to expand stay as
/// leaf files (Ruby `extract_and_replace` rescue rule).
///
/// # Errors
///
/// Returns the top-level extraction error.
pub fn extract_recursive(data: &[u8], source_name: &str) -> Result<Vec<ExtractedFile>> {
    let mut once = Vec::new();
    extract_once(data, source_name, 0, &mut once)?;
    Ok(expand_recursive(once, 0))
}

pub(crate) fn expand_recursive(files: Vec<ExtractedFile>, depth: usize) -> Vec<ExtractedFile> {
    let mut out = Vec::new();
    for file in files {
        if depth >= MAX_DEPTH || detect_bytes(&file.content).is_none() {
            out.push(file);
            continue;
        }
        let child_name = basename_of(&file.path);
        let result = (|| -> Result<Vec<ExtractedFile>> {
            let mut once = Vec::new();
            extract_once(&file.content, &child_name, 0, &mut once)?;
            Ok(expand_recursive(once, depth + 1))
        })();
        match result {
            Ok(children) => {
                for child in children {
                    out.push(ExtractedFile {
                        path: format!("{}/{}", file.path, child.path),
                        content: child.content,
                    });
                }
            }
            Err(_) => out.push(file),
        }
    }
    out
}

/// Ruby `RpmExtractor`: the raw payload under
/// `{basename}.{payloadformat}.{compression_ext}` (defaults cpio/gz;
/// "gzip" compresses to the "gz" extension).
fn extract_rpm(data: &[u8], source_name: &str, out: &mut Vec<ExtractedFile>) -> Result<()> {
    let reader = crate::rpm::reader::RpmReader::from_bytes(data)?;
    let base = source_name.rsplit_once('.').map_or(source_name, |(b, _)| b);
    let compressor = reader.payload_compressor();
    let ext = if compressor == "gzip" {
        "gz"
    } else {
        compressor.as_str()
    };
    out.push(ExtractedFile {
        path: format!("{base}.cpio.{ext}"),
        content: reader.raw_payload().to_vec(),
    });
    Ok(())
}

/// Ruby `CabExtractor`: search for an embedded cabinet first
/// (self-extracting archives), then parse directly.
fn extract_cab_data(data: &[u8], out: &mut Vec<ExtractedFile>) -> Result<()> {
    let mut cabinets = crate::microsoft::Cabinet::search(data);
    if cabinets.is_empty() {
        cabinets.push(crate::microsoft::Cabinet::parse(data.to_vec()).map_err(cab_error)?);
    }
    for cabinet in &cabinets {
        extract_cabinet(cabinet, out)?;
    }
    Ok(())
}

/// Ruby `SevenZipExtractor` (handles `seven_zip` and `exe`): extract
/// the 7z at the first embedded signature (offset zero for plain
/// archives), falling back to the cab search for cab-based SFX
/// executables. Signature-less data with neither payload surfaces as
/// an unknown archive.
fn extract_seven_zip_or_cab(data: &[u8], out: &mut Vec<ExtractedFile>) -> Result<()> {
    let mut seven_zip_error = None;
    if let Some(pos) = seven_zip_signature_offset(data) {
        match extract_entries(
            crate::sevenzip::reader::SevenZipReader::from_bytes(&data[pos..])?,
            out,
        ) {
            Ok(()) => return Ok(()),
            Err(e) => seven_zip_error = Some(e),
        }
    }
    let cabinets = crate::microsoft::Cabinet::search(data);
    if cabinets.is_empty() {
        return Err(seven_zip_error.unwrap_or(Error::UnknownArchive {
            path: "7z or embedded cab payload".to_string(),
        }));
    }
    for cabinet in &cabinets {
        extract_cabinet(cabinet, out)?;
    }
    Ok(())
}

/// Byte position of the first 7z signature header, if present.
fn seven_zip_signature_offset(data: &[u8]) -> Option<usize> {
    const SIGNATURE: [u8; 6] = [0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C];
    (0..data.len().saturating_sub(SIGNATURE.len()))
        .find(|&i| data[i..i + SIGNATURE.len()] == SIGNATURE)
}

fn extract_cabinet(
    cabinet: &crate::microsoft::Cabinet,
    out: &mut Vec<ExtractedFile>,
) -> Result<()> {
    for folder_idx in 0..cabinet.folders.len() {
        let stream = cabinet.folder_stream(folder_idx).map_err(cab_error)?;
        for file in cabinet
            .files
            .iter()
            // Resolved folder links: continuation files land in the
            // folder their member cabinet points at.
            .filter(|f| usize::from(f.folder) == folder_idx)
        {
            let Some(full) = join_path(&file.name) else {
                continue;
            };
            let start = usize::try_from(file.folder_offset).unwrap_or(usize::MAX);
            let size = usize::try_from(file.size).unwrap_or(0);
            // Continuation files carry their full declared size but only
            // their member-local slice of data lives in this cabinet.
            let Some(content) = stream
                .get(start..start.saturating_add(size))
                .map(<[u8]>::to_vec)
            else {
                continue;
            };
            out.push(ExtractedFile {
                path: full,
                content,
            });
        }
    }
    Ok(())
}

fn cab_error(e: impl std::fmt::Display) -> Error {
    Error::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!("cab: {e}"),
    ))
}
