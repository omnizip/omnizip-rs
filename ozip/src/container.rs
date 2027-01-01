//! Container commands: `ozip c/x/t/l` over
//! the shipped format crates — tar (+ gzip/bzip2/xz/zstd wrappers),
//! zip, cpio — with format inference by extension or magic, the
//! shared extraction security boundary, and deterministic creation
//! on by default (task 17).
#![forbid(unsafe_code)]

use omnizip::archive_core::detect::{detect_format, FormatKind};
use omnizip::archive_core::security::SecurityPolicy;
use omnizip::archive_core::write_options::WriteOptions;
use omnizip::archive_core::{ArchiveEntry, ArchiveReader, ArchiveWriter, EntryKind};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Single-file codec specification (the `ozip -d` / `-N` codec mode
/// AND the single-file archive view below share this table — SSOT).
pub(crate) struct CodecSpec {
    pub(crate) name: &'static str,
    pub(crate) suffix: &'static str,
    /// (input, level) -> compressed bytes
    pub(crate) compress: fn(&[u8], u8) -> Result<Vec<u8>, String>,
    /// compressed -> plaintext
    pub(crate) decompress: fn(&[u8]) -> Result<Vec<u8>, String>,
    pub(crate) default_level: u8,
    pub(crate) max_level: u8,
}

pub(crate) fn specs() -> Vec<CodecSpec> {
    vec![
        CodecSpec {
            name: "xz",
            suffix: ".xz",
            compress: |data, lvl| {
                omnizip::lzma::xz_compress_with_options(
                    data,
                    &omnizip::lzma::LzmaOptions {
                        max_chain_length: lvl_factor(lvl),
                        nice_match: u32::from(lvl.min(9)) * 30,
                        ..omnizip::lzma::LzmaOptions::default()
                    },
                )
                .map_err(|e| e.to_string())
            },
            decompress: |data| omnizip::lzma::xz_decompress(data).map_err(|e| e.to_string()),
            default_level: 6,
            max_level: 9,
        },
        CodecSpec {
            name: "zstd",
            suffix: ".zst",
            compress: |data, lvl| {
                omnizip::zstd::compress(data, zstd_level(lvl)).map_err(|e| e.to_string())
            },
            decompress: |data| omnizip::zstd::decompress(data, u32::MAX).map_err(|e| e.to_string()),
            default_level: 6,
            max_level: 22,
        },
        CodecSpec {
            name: "gzip",
            suffix: ".gz",
            compress: |data, _| {
                omnizip::archive_core::formats::gzip::compress(
                    data,
                    &omnizip::archive_core::formats::gzip::GzipOptions::default(),
                )
                .map_err(|e| e.to_string())
            },
            decompress: |data| {
                omnizip::archive_core::formats::gzip::decompress(data).map_err(|e| e.to_string())
            },
            default_level: 6,
            max_level: 9,
        },
        CodecSpec {
            name: "bzip2",
            suffix: ".bz2",
            compress: |data, lvl| {
                omnizip::archive_core::formats::bzip2_file::compress(data, lvl.max(1))
                    .map_err(|e| e.to_string())
            },
            decompress: |data| {
                omnizip::archive_core::formats::bzip2_file::decompress(data)
                    .map_err(|e| e.to_string())
            },
            default_level: 9,
            max_level: 9,
        },
        CodecSpec {
            name: "bzip3",
            suffix: ".bz3",
            compress: |data, lvl| {
                let level = omnizip::codecs::CompressionLevel::new(lvl.clamp(1, 9));
                let block_size =
                    omnizip::bzip3::block_size_for_level(level).map_err(|e| e.to_string())?;
                omnizip::bzip3::compress_with_block_size(data, block_size)
                    .map_err(|e| e.to_string())
            },
            decompress: |data| omnizip::bzip3::decompress_auto(data).map_err(|e| e.to_string()),
            default_level: 6,
            max_level: 9,
        },
        CodecSpec {
            name: "lzip",
            suffix: ".lz",
            compress: |data, _| {
                omnizip::archive_core::formats::lzip::compress(
                    data,
                    &omnizip::archive_core::formats::lzip::LzipOptions::default(),
                )
                .map_err(|e| e.to_string())
            },
            decompress: |data| {
                omnizip::archive_core::formats::lzip::decompress(data).map_err(|e| e.to_string())
            },
            default_level: 6,
            max_level: 9,
        },
        CodecSpec {
            name: "lzma",
            suffix: ".lzma",
            compress: |data, _| {
                omnizip::archive_core::formats::lzma_alone::compress(data)
                    .map_err(|e| e.to_string())
            },
            decompress: |data| {
                omnizip::archive_core::formats::lzma_alone::decompress(data)
                    .map_err(|e| e.to_string())
            },
            default_level: 6,
            max_level: 9,
        },
        CodecSpec {
            name: "lzfse",
            suffix: ".lzfse",
            compress: |data, _| omnizip::lzfse::compress(data).map_err(|e| e.to_string()),
            decompress: |data| omnizip::lzfse::decompress(data).map_err(|e| e.to_string()),
            default_level: 6,
            max_level: 9,
        },
    ]
}

pub(crate) fn zstd_level(lvl: u8) -> omnizip::zstd::ZstdLevel {
    match lvl {
        0..=2 => omnizip::zstd::ZstdLevel::Fastest,
        3..=5 => omnizip::zstd::ZstdLevel::Fast,
        6..=11 => omnizip::zstd::ZstdLevel::Default,
        12..=21 => omnizip::zstd::ZstdLevel::Better,
        _ => omnizip::zstd::ZstdLevel::Best,
    }
}

fn lvl_factor(lvl: u8) -> u32 {
    match lvl {
        1 => 4,
        2 => 8,
        3 => 24,
        4 => 24,
        5 => 32,
        _ => 48,
    }
}

/// Strip a codec suffix for the single-file archive view's entry
/// name (`notes.txt.gz` -> `notes.txt`, `archive.txz` ->
/// `archive.tar`); unknown suffixes get `.out`.
pub(crate) fn strip_codec_suffix(name: &str) -> String {
    let lower = name.to_lowercase();
    if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
        return stem(name, ".tar.gz", ".tgz");
    }
    if lower.ends_with(".tar.bz2") || lower.ends_with(".tbz2") {
        return stem(name, ".tar.bz2", ".tbz2");
    }
    if lower.ends_with(".tar.xz") || lower.ends_with(".txz") {
        return stem(name, ".tar.xz", ".txz");
    }
    if lower.ends_with(".tar.zst") {
        return stem(name, ".tar.zst", ".tar.zst");
    }
    for suffix in [
        ".gz", ".bz2", ".bz3", ".xz", ".zst", ".lz", ".lzma", ".lzfse",
    ] {
        if lower.len() > suffix.len() && lower.ends_with(suffix) {
            return name[..name.len() - suffix.len()].to_string();
        }
    }
    format!("{name}.out")
}

fn stem(name: &str, a: &str, b: &str) -> String {
    if name.len() >= a.len() && name.to_lowercase().ends_with(a) {
        format!("{}tar", &name[..name.len() - a.len()])
    } else {
        format!("{}tar", &name[..name.len() - b.len()])
    }
}

/// A registered archive format: how to identify it and its read/write
/// capability. Adding a format is one row — command code never grows
/// a format branch.
struct FormatSpec {
    name: &'static str,
    extensions: &'static [&'static str],
    write: bool,
}

const FORMATS: &[FormatSpec] = &[
    FormatSpec {
        name: "tar",
        extensions: &["tar"],
        write: true,
    },
    FormatSpec {
        name: "tar.gz",
        extensions: &["tar.gz", "tgz"],
        write: true,
    },
    FormatSpec {
        name: "tar.bz2",
        extensions: &["tar.bz2", "tbz2"],
        write: true,
    },
    FormatSpec {
        name: "tar.xz",
        extensions: &["tar.xz", "txz"],
        write: true,
    },
    FormatSpec {
        name: "tar.zst",
        extensions: &["tar.zst"],
        write: true,
    },
    FormatSpec {
        name: "zip",
        extensions: &["zip"],
        write: true,
    },
    FormatSpec {
        name: "cpio",
        extensions: &["cpio"],
        write: true,
    },
    FormatSpec {
        name: "ar",
        extensions: &["ar"],
        write: true,
    },
    FormatSpec {
        name: "deb",
        extensions: &["deb"],
        write: false,
    },
    FormatSpec {
        name: "lha",
        extensions: &["lha", "lzh"],
        write: true,
    },
    FormatSpec {
        name: "warc",
        extensions: &["warc"],
        write: true,
    },
    FormatSpec {
        name: "7z",
        extensions: &["7z"],
        write: true,
    },
    FormatSpec {
        name: "rpm",
        extensions: &["rpm"],
        write: true,
    },
    FormatSpec {
        name: "rar5",
        extensions: &["rar"],
        write: true,
    },
    FormatSpec {
        name: "rar4",
        extensions: &[],
        write: false,
    },
    FormatSpec {
        name: "iso",
        extensions: &["iso"],
        write: true,
    },
    FormatSpec {
        name: "xar",
        extensions: &["xar", "pkg"],
        write: false,
    },
];

/// Print the registered-format table (`ozip --formats`).
pub fn print_formats() {
    println!("{:<10} {:<28} MODE", "FORMAT", "EXTENSIONS");
    for f in FORMATS {
        println!(
            "{:<10} {:<28} {}",
            f.name,
            f.extensions.join(", "),
            if f.write { "rw" } else { "read" }
        );
    }
}

/// The container the user asked to create, by extension or `-f`.
enum OutputFormat {
    Tar,
    Gzip,
    Bzip2,
    Xz,
    Zstd,
    Lzip,
    LzmaAlone,
    Lzfse,
    TarGzip,
    TarBzip2,
    TarXz,
    TarZstd,
    Zip,
    Cpio,
    Ar,
    Lha,
    Warc,
    SevenZip,
    Rpm,
    Iso,
    Rar5,
}

fn infer_output(archive: &Path, explicit: Option<&str>) -> Result<OutputFormat, String> {
    if let Some(name) = explicit {
        return match name {
            "tar" => Ok(OutputFormat::Tar),
            "gzip" | "gz" => Ok(OutputFormat::Gzip),
            "bzip2" | "bz2" => Ok(OutputFormat::Bzip2),
            "xz" => Ok(OutputFormat::Xz),
            "zstd" | "zst" => Ok(OutputFormat::Zstd),
            "lzip" | "lz" => Ok(OutputFormat::Lzip),
            "lzma" | "lzma-alone" => Ok(OutputFormat::LzmaAlone),
            "lzfse" => Ok(OutputFormat::Lzfse),
            "tar.gz" | "tgz" => Ok(OutputFormat::TarGzip),
            "tar.bz2" | "tbz2" => Ok(OutputFormat::TarBzip2),
            "tar.xz" | "txz" => Ok(OutputFormat::TarXz),
            "tar.zst" => Ok(OutputFormat::TarZstd),
            "zip" => Ok(OutputFormat::Zip),
            "cpio" => Ok(OutputFormat::Cpio),
            "ar" => Ok(OutputFormat::Ar),
            "deb" => {
                Err("creating .deb packages is not supported; create an ar archive instead".into())
            }
            "lha" | "lzh" => Ok(OutputFormat::Lha),
            "warc" => Ok(OutputFormat::Warc),
            "7z" => Ok(OutputFormat::SevenZip),
            "rpm" => Ok(OutputFormat::Rpm),
            "iso" => Ok(OutputFormat::Iso),
            "rar" | "rar5" => Ok(OutputFormat::Rar5),
            other => Err(format!(
                "unknown format '{other}' (registered: {})",
                FORMATS
                    .iter()
                    .map(|f| f.name)
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        };
    }
    let name = archive
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    for candidate in [
        "tar.gz", "tar.bz2", "tar.xz", "tar.zst", "tgz", "tbz2", "txz", "tar", "zip", "cpio", "ar",
        "lha", "lzh", "warc", "7z", "rpm", "iso", "rar", "gzip", "gz", "bzip2", "bz2", "xz",
        "zstd", "zst", "lzip", "lz", "lzma", "lzfse",
    ] {
        if name.ends_with(candidate) {
            return match candidate {
                "tar.gz" | "tgz" => Ok(OutputFormat::TarGzip),
                "tar.bz2" | "tbz2" => Ok(OutputFormat::TarBzip2),
                "tar.xz" | "txz" => Ok(OutputFormat::TarXz),
                "tar.zst" => Ok(OutputFormat::TarZstd),
                "tar" => Ok(OutputFormat::Tar),
                "gzip" | "gz" => Ok(OutputFormat::Gzip),
                "bzip2" | "bz2" => Ok(OutputFormat::Bzip2),
                "xz" => Ok(OutputFormat::Xz),
                "zstd" | "zst" => Ok(OutputFormat::Zstd),
                "lzip" | "lz" => Ok(OutputFormat::Lzip),
                "lzma" => Ok(OutputFormat::LzmaAlone),
                "lzfse" => Ok(OutputFormat::Lzfse),
                "zip" => Ok(OutputFormat::Zip),
                "cpio" => Ok(OutputFormat::Cpio),
                "ar" => Ok(OutputFormat::Ar),
                "lha" | "lzh" => Ok(OutputFormat::Lha),
                "warc" => Ok(OutputFormat::Warc),
                "7z" => Ok(OutputFormat::SevenZip),
                "rpm" => Ok(OutputFormat::Rpm),
                "iso" => Ok(OutputFormat::Iso),
                "rar" => Ok(OutputFormat::Rar5),
                _ => unreachable!(),
            };
        }
    }
    Err(format!(
        "cannot infer format from '{}'; use -f <format>",
        archive.display()
    ))
}

/// One walked input: metadata + (for files) content, in lexicographic
/// path order (the task-17 rule: never readdir order).
struct Staged {
    entry: omnizip::archive_core::NewEntry,
    data: Vec<u8>,
}

/// Walk `inputs` (files, dirs, symlinks) deterministically.
fn stage(inputs: &[PathBuf], options: &WriteOptions) -> Result<Vec<Staged>, String> {
    let mut out = Vec::new();
    for input in inputs {
        let meta =
            std::fs::symlink_metadata(input).map_err(|e| format!("{}: {e}", input.display()))?;
        let base = input
            .file_name()
            .ok_or_else(|| format!("{}: cannot archive the filesystem root", input.display()))?
            .to_string_lossy()
            .into_owned();
        if meta.is_dir() {
            walk_dir(input, &base, options, &mut out)?;
        } else if meta.file_type().is_symlink() {
            let target = std::fs::read_link(input)
                .map_err(|e| format!("{}: {e}", input.display()))?
                .to_string_lossy()
                .into_owned();
            out.push(Staged {
                entry: omnizip::archive_core::NewEntry::symlink(base, target, options),
                data: Vec::new(),
            });
        } else {
            let data = std::fs::read(input).map_err(|e| format!("{}: {e}", input.display()))?;
            out.push(Staged {
                entry: omnizip::archive_core::NewEntry::file(base, options),
                data,
            });
        }
    }
    Ok(out)
}

fn walk_dir(
    dir: &Path,
    prefix: &str,
    options: &WriteOptions,
    out: &mut Vec<Staged>,
) -> Result<(), String> {
    out.push(Staged {
        entry: omnizip::archive_core::NewEntry::directory(prefix, options),
        data: Vec::new(),
    });
    // BTreeMap = lexicographic child order, independent of readdir.
    let mut children: BTreeMap<String, PathBuf> = BTreeMap::new();
    for child in std::fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))? {
        let child = child.map_err(|e| format!("{}: {e}", dir.display()))?;
        children.insert(
            child.file_name().to_string_lossy().into_owned(),
            child.path(),
        );
    }
    for (name, path) in children {
        let rel = format!("{prefix}/{name}");
        let meta =
            std::fs::symlink_metadata(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        if meta.is_dir() {
            walk_dir(&path, &rel, options, out)?;
        } else if meta.file_type().is_symlink() {
            let target = std::fs::read_link(&path)
                .map_err(|e| format!("{}: {e}", path.display()))?
                .to_string_lossy()
                .into_owned();
            out.push(Staged {
                entry: omnizip::archive_core::NewEntry::symlink(rel, target, options),
                data: Vec::new(),
            });
        } else {
            let data = std::fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            out.push(Staged {
                entry: omnizip::archive_core::NewEntry::file(rel, options),
                data,
            });
        }
    }
    Ok(())
}

/// `ozip c ARCHIVE INPUTS...` — create a deterministic archive.
/// `-p` (encryption) and `--volume` (multi-volume split) apply to 7z
/// and RAR5.
pub fn create(
    archive: &Path,
    inputs: &[PathBuf],
    format: Option<&str>,
    level: Option<u8>,
    password: Option<&str>,
    volume: Option<usize>,
) -> Result<(), String> {
    create_with_threads(archive, inputs, format, level, password, volume, 1)
}

/// `threads > 1` + zip output routes through
/// [`omnizip::zip::parallel_create`] (byte-identical to serial at any
/// thread count — the task-58 guarantee).
#[allow(clippy::too_many_arguments)]
pub(crate) fn create_with_threads(
    archive: &Path,
    inputs: &[PathBuf],
    format: Option<&str>,
    level: Option<u8>,
    password: Option<&str>,
    volume: Option<usize>,
    threads: usize,
) -> Result<(), String> {
    if inputs.is_empty() {
        return Err("create needs at least one input file or directory".into());
    }
    let output = infer_output(archive, format)?;
    if (password.is_some() || volume.is_some())
        && !matches!(output, OutputFormat::SevenZip | OutputFormat::Rar5)
    {
        return Err("-p/--volume are only supported for 7z and RAR5 output".into());
    }
    let level = level.unwrap_or(6);
    let options = WriteOptions::deterministic();

    // Single-file formats compress the FILE itself (Ruby
    // compress_command semantics): one regular-file input only.
    let single = match output {
        OutputFormat::Gzip => Some("gzip"),
        OutputFormat::Bzip2 => Some("bzip2"),
        OutputFormat::Xz => Some("xz"),
        OutputFormat::Zstd => Some("zstd"),
        OutputFormat::Lzip => Some("lzip"),
        OutputFormat::LzmaAlone => Some("lzma"),
        OutputFormat::Lzfse => Some("lzfse"),
        _ => None,
    };
    if let Some(codec_name) = single {
        if inputs.len() != 1 || !inputs[0].is_file() {
            return Err(format!(
                "format '{codec_name}' compresses a single file; \
                 give one file input or use the tar.* container format"
            ));
        }
        let spec = specs()
            .into_iter()
            .find(|s| s.name == codec_name)
            .ok_or_else(|| format!("codec '{codec_name}' missing from the spec table"))?;
        let data =
            std::fs::read(&inputs[0]).map_err(|e| format!("{}: {e}", inputs[0].display()))?;
        let clamped = level.min(spec.max_level);
        let compressed = (spec.compress)(&data, clamped)?;
        std::fs::write(archive, &compressed).map_err(|e| format!("{}: {e}", archive.display()))?;
        return Ok(());
    }

    let staged = stage(inputs, &options)?;

    // Parallel zip path: identical bytes, concurrent compression.
    if threads > 1 && matches!(output, OutputFormat::Zip) && password.is_none() {
        let files: Vec<(omnizip::archive_core::NewEntry, Vec<u8>)> =
            staged.into_iter().map(|s| (s.entry, s.data)).collect();
        let method = if level == 0 {
            omnizip::zip::ZipMethod::Store
        } else {
            omnizip::zip::ZipMethod::Deflate
        };
        let bytes =
            omnizip::zip::parallel_create(&files, method, threads).map_err(|e| e.to_string())?;
        std::fs::write(archive, &bytes).map_err(|e| format!("{}: {e}", archive.display()))?;
        return Ok(());
    }

    let bytes = match output {
        OutputFormat::Gzip
        | OutputFormat::Bzip2
        | OutputFormat::Xz
        | OutputFormat::Zstd
        | OutputFormat::Lzip
        | OutputFormat::LzmaAlone
        | OutputFormat::Lzfse => {
            unreachable!("single-file formats return in the branch above")
        }
        OutputFormat::Tar => {
            let mut w = omnizip::tar::TarWriter::new();
            write_all(&mut w, &staged, &options)?;
            w.finish_bytes().map_err(|e| e.to_string())?
        }
        OutputFormat::TarGzip => tar_then(
            &staged,
            &options,
            &|tar| {
                omnizip::archive_core::formats::gzip::compress(
                    tar,
                    &omnizip::archive_core::formats::gzip::GzipOptions::default(),
                )
                .map_err(|e| e.to_string())
            },
            "gzip",
        )?,
        OutputFormat::TarBzip2 => tar_then(
            &staged,
            &options,
            &|tar| {
                omnizip::archive_core::formats::bzip2_file::compress(tar, level.max(1))
                    .map_err(|e| e.to_string())
            },
            "bzip2",
        )?,
        OutputFormat::TarXz => tar_then(
            &staged,
            &options,
            &|tar| omnizip::lzma::xz_compress(tar).map_err(|e| e.to_string()),
            "xz",
        )?,
        OutputFormat::TarZstd => tar_then(
            &staged,
            &options,
            &|tar| omnizip::zstd::compress(tar, zstd_level(level)).map_err(|e| e.to_string()),
            "zstd",
        )?,
        OutputFormat::Zip => {
            let mut w = omnizip::zip::ZipWriter::new().with_method(if level == 0 {
                omnizip::zip::ZipMethod::Store
            } else {
                omnizip::zip::ZipMethod::Deflate
            });
            write_all(&mut w, &staged, &options)?;
            w.finish_bytes().map_err(|e| e.to_string())?
        }
        OutputFormat::Cpio => {
            let mut w =
                omnizip::cpio::CpioWriter::new().with_format(omnizip::cpio::CpioFormat::Newc);
            write_all(&mut w, &staged, &options)?;
            w.finish_bytes().map_err(|e| e.to_string())?
        }
        OutputFormat::Ar => {
            let mut w = omnizip::ar::ArWriter::new();
            write_all(&mut w, &staged, &options)?;
            w.finish_bytes().map_err(|e| e.to_string())?
        }
        OutputFormat::Lha => {
            let mut w = omnizip::lha::LhaWriter::new();
            write_all(&mut w, &staged, &options)?;
            w.finish_bytes().map_err(|e| e.to_string())?
        }
        OutputFormat::Warc => {
            let mut w = omnizip::warc::WarcWriter::new();
            write_all(&mut w, &staged, &options)?;
            w.finish_bytes().map_err(|e| e.to_string())?
        }
        OutputFormat::SevenZip => {
            // Solid by default; level 0 stores, everything else LZMA2.
            let method = if level == 0 {
                omnizip::sevenzip::writer::SevenZipMethod::Copy
            } else {
                omnizip::sevenzip::writer::SevenZipMethod::Lzma2
            };
            let mut w = omnizip::sevenzip::writer::SevenZipWriter::new(method).with_solid(true);
            if let Some(pw) = password {
                w = w.with_password(pw);
            }
            write_all(&mut w, &staged, &options)?;
            if let Some(volume_size) = volume {
                let parts = w
                    .finish_volumes(&options, volume_size)
                    .map_err(|e| e.to_string())?;
                for (i, part) in parts.iter().enumerate() {
                    let name = format!("{}.{:03}", archive.display(), i + 1);
                    std::fs::write(&name, part).map_err(|e| format!("{name}: {e}"))?;
                }
                return Ok(());
            }
            w.finish_bytes(&options).map_err(|e| e.to_string())?
        }
        OutputFormat::Rpm => {
            let mut w = omnizip::rpm::writer::RpmWriter::new("archive", "1.0.0", "1");
            write_all(&mut w, &staged, &options)?;
            w.finish_bytes(&options).map_err(|e| e.to_string())?
        }
        OutputFormat::Iso => {
            let mut w = omnizip::iso::writer::IsoWriter::new("OZIPVOL");
            write_all(&mut w, &staged, &options)?;
            w.finish_bytes(&options).map_err(|e| e.to_string())?
        }
        OutputFormat::Rar5 => {
            let mut w = omnizip::rar::rar5::Rar5Writer::new();
            if let Some(pw) = password {
                w = w.with_password(pw);
            }
            for s in &staged {
                match s.entry.kind {
                    EntryKind::Symlink(_) => {
                        return Err("rar5: symlink writing not supported".into())
                    }
                    EntryKind::Directory => w
                        .add_directory(&s.entry, &options)
                        .map_err(|e| e.to_string())?,
                    _ => w
                        .add_file(&s.entry, &s.data, &options)
                        .map_err(|e| e.to_string())?,
                }
            }
            if let Some(volume_size) = volume {
                let parts = w
                    .finish_volumes(&options, volume_size)
                    .map_err(|e| e.to_string())?;
                for (i, part) in parts.iter().enumerate() {
                    let name = omnizip::rar::rar5::volume_path(archive, i + 1, "part");
                    std::fs::write(&name, part).map_err(|e| format!("{}: {e}", name.display()))?;
                }
                return Ok(());
            }
            w.finish_bytes(&options).map_err(|e| e.to_string())?
        }
    };

    std::fs::write(archive, &bytes).map_err(|e| format!("{}: {e}", archive.display()))
}

fn write_all<W: omnizip::archive_core::ArchiveWriter>(
    writer: &mut W,
    staged: &[Staged],
    options: &WriteOptions,
) -> Result<(), String> {
    for s in staged {
        match s.entry.kind {
            EntryKind::Directory => writer
                .add_directory(&s.entry, options)
                .map_err(|e| e.to_string())?,
            EntryKind::Symlink(_) => writer
                .add_symlink(&s.entry, options)
                .map_err(|e| e.to_string())?,
            _ => writer
                .add_file(&s.entry, &s.data, options)
                .map_err(|e| e.to_string())?,
        }
    }
    Ok(())
}

type TarCodec<'a> = dyn Fn(&[u8]) -> Result<Vec<u8>, String> + 'a;

fn tar_then(
    staged: &[Staged],
    options: &WriteOptions,
    codec: &TarCodec<'_>,
    name: &str,
) -> Result<Vec<u8>, String> {
    let mut w = omnizip::tar::TarWriter::new();
    write_all(&mut w, staged, options)?;
    let tar = w.finish_bytes().map_err(|e| e.to_string())?;
    codec(&tar).map_err(|e| format!("{name}: {e}"))
}

/// An opened archive, ready to list or extract.
enum Opened {
    /// A single-file codec payload viewed as a one-entry archive
    /// (task 53: the Ruby format-handler semantics).
    SingleFile {
        name: String,
        data: Vec<u8>,
    },
    Tar(Box<omnizip::tar::TarReader>),
    Zip(Box<omnizip::zip::ZipReader>),
    Cpio(Box<omnizip::cpio::CpioReader>),
    Ar(Box<omnizip::ar::ArReader>),
    Lha(Box<omnizip::lha::LhaReader>),
    Warc(Box<omnizip::warc::WarcReader>),
    SevenZip(Box<omnizip::sevenzip::reader::SevenZipReader>),
    Rpm(Box<omnizip::rpm::reader::RpmReader>),
    Iso(Box<omnizip::iso::reader::IsoReader>),
    Rar5(Box<omnizip::rar::rar5::Rar5Reader>),
    Rar4(Box<omnizip::rar::rar3::Rar4Reader>),
}

impl Opened {
    fn entries(&mut self) -> Result<Vec<ArchiveEntry>, String> {
        match self {
            Self::SingleFile { name, data } => {
                Ok(vec![ArchiveEntry::file(name.clone(), data.len() as u64)])
            }
            Self::Tar(r) => r.entries().map_err(|e| e.to_string()),
            Self::Zip(r) => r.entries().map_err(|e| e.to_string()),
            Self::Cpio(r) => r.entries().map_err(|e| e.to_string()),
            Self::Ar(r) => r.entries().map_err(|e| e.to_string()),
            Self::Lha(r) => r.entries().map_err(|e| e.to_string()),
            Self::Warc(r) => r.entries().map_err(|e| e.to_string()),
            Self::SevenZip(r) => r.entries().map_err(|e| e.to_string()),
            Self::Rpm(r) => r.entries().map_err(|e| e.to_string()),
            Self::Iso(r) => r.entries().map_err(|e| e.to_string()),
            Self::Rar5(r) => r.entries().map_err(|e| e.to_string()),
            Self::Rar4(r) => r.entries().map_err(|e| e.to_string()),
        }
    }

    /// Read one entry's bytes (the ArchiveReader seam, plus the
    /// single-file view).
    fn read_entry(&mut self, index: usize) -> Result<Vec<u8>, String> {
        match self {
            Self::SingleFile { data, .. } => {
                if index == 0 {
                    Ok(data.clone())
                } else {
                    Err(format!("entry index {index} out of range"))
                }
            }
            Self::Tar(r) => r.read_entry(index).map_err(|e| e.to_string()),
            Self::Zip(r) => r.read_entry(index).map_err(|e| e.to_string()),
            Self::Cpio(r) => r.read_entry(index).map_err(|e| e.to_string()),
            Self::Ar(r) => r.read_entry(index).map_err(|e| e.to_string()),
            Self::Lha(r) => r.read_entry(index).map_err(|e| e.to_string()),
            Self::Warc(r) => r.read_entry(index).map_err(|e| e.to_string()),
            Self::SevenZip(r) => r.read_entry(index).map_err(|e| e.to_string()),
            Self::Rpm(r) => r.read_entry(index).map_err(|e| e.to_string()),
            Self::Iso(r) => r.read_entry(index).map_err(|e| e.to_string()),
            Self::Rar5(r) => r.read_entry(index).map_err(|e| e.to_string()),
            Self::Rar4(r) => r.read_entry(index).map_err(|e| e.to_string()),
        }
    }

    /// Read one entry under the shared extraction budget (declared and
    /// decoded sizes checked before materialising the payload).
    fn read_entry_bounded(
        &mut self,
        index: usize,
        policy: &SecurityPolicy,
        budget: &omnizip::archive_core::security::ExtractionBudget,
    ) -> Result<Vec<u8>, String> {
        let res: Result<Vec<u8>, omnizip::archive_core::ArchiveError> = match self {
            Self::SingleFile { data, .. } => {
                if index == 0 {
                    let limit = budget.remaining_stream_limit(policy);
                    omnizip::archive_core::ensure_within_limit(
                        "single-file entry",
                        data.len() as u64,
                        limit,
                    )
                    .map(|()| data.clone())
                } else {
                    Err(omnizip::archive_core::ArchiveError::InvalidArchive(
                        format!("entry index {index} out of range"),
                    ))
                }
            }
            Self::Tar(r) => r.read_entry_bounded(index, policy, budget),
            Self::Zip(r) => r.read_entry_bounded(index, policy, budget),
            Self::Cpio(r) => r.read_entry_bounded(index, policy, budget),
            Self::Ar(r) => r.read_entry_bounded(index, policy, budget),
            Self::Lha(r) => r.read_entry_bounded(index, policy, budget),
            Self::Warc(r) => r.read_entry_bounded(index, policy, budget),
            Self::SevenZip(r) => r.read_entry_bounded(index, policy, budget),
            Self::Rpm(r) => r.read_entry_bounded(index, policy, budget),
            Self::Iso(r) => r.read_entry_bounded(index, policy, budget),
            Self::Rar5(r) => r.read_entry_bounded(index, policy, budget),
            Self::Rar4(r) => r.read_entry_bounded(index, policy, budget),
        };
        res.map_err(|e| e.to_string())
    }

    /// Extract only entries whose name matches the glob (plus any
    /// directory entries — harmless to create).
    fn extract_to_filtered(&mut self, dir: &Path, pattern: &str) -> Result<(), String> {
        let policy = SecurityPolicy::default();
        let budget = omnizip::archive_core::security::ExtractionBudget::new();
        let entries = self.entries()?;
        budget
            .charge_entries(&policy, entries.len() as u64)
            .map_err(|e| e.to_string())?;
        for (i, entry) in entries.iter().enumerate() {
            if !entry.is_directory() && !name_matches(pattern, &entry.name) {
                continue;
            }
            if entry.is_directory() {
                let target = dir.join(Path::new(&entry.name).file_name().unwrap_or_default());
                std::fs::create_dir_all(&target)
                    .map_err(|e| format!("{}: {e}", target.display()))?;
                continue;
            }
            if let Some(declared) = entry.size {
                policy
                    .check_decompression_budget(declared, entry)
                    .map_err(|e| e.to_string())?;
            }
            let data = self.read_entry_bounded(i, &policy, &budget)?;
            policy
                .check_decompression_budget(data.len() as u64, entry)
                .map_err(|e| e.to_string())?;
            budget
                .charge_bytes(&policy, &entry.name, data.len() as u64)
                .map_err(|e| e.to_string())?;
            let target = dir.join(
                Path::new(&entry.name)
                    .file_name()
                    .ok_or_else(|| format!("entry name has no file component: {}", entry.name))?,
            );
            std::fs::write(&target, &data).map_err(|e| format!("{}: {e}", target.display()))?;
        }
        Ok(())
    }

    fn extract_to(&mut self, dir: &Path) -> Result<(), String> {
        let policy = SecurityPolicy::default();
        match self {
            Self::SingleFile { name, data } => {
                let target = dir.join(Path::new(name).file_name().ok_or_else(|| {
                    format!("single-file entry name has no file component: {name}")
                })?);
                std::fs::write(&target, data).map_err(|e| format!("{}: {e}", target.display()))?;
                Ok(())
            }
            Self::Tar(r) => r.extract_to(dir, &policy).map_err(|e| e.to_string()),
            Self::Zip(r) => r.extract_to(dir, &policy).map_err(|e| e.to_string()),
            Self::Cpio(r) => r.extract_to(dir, &policy).map_err(|e| e.to_string()),
            Self::Ar(r) => r.extract_to(dir, &policy).map_err(|e| e.to_string()),
            Self::Lha(r) => r.extract_to(dir, &policy).map_err(|e| e.to_string()),
            Self::Warc(r) => r.extract_to(dir, &policy).map_err(|e| e.to_string()),
            Self::SevenZip(r) => r.extract_to(dir, &policy).map_err(|e| e.to_string()),
            Self::Rpm(r) => r.extract_to(dir, &policy).map_err(|e| e.to_string()),
            Self::Iso(r) => r.extract_to(dir, &policy).map_err(|e| e.to_string()),
            Self::Rar5(r) => r.extract_to(dir, &policy).map_err(|e| e.to_string()),
            Self::Rar4(r) => r.extract_to(dir, &policy).map_err(|e| e.to_string()),
        }
    }
}

fn open_archive(archive: &Path, password: Option<&str>) -> Result<Opened, String> {
    let name = archive
        .file_name()
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    if name.len() > 4 && name.ends_with(".001") {
        // Multi-volume split: concatenate .001/.002/... parts in order.
        let base = name[..name.len() - 3].to_string();
        let dir = archive.parent().unwrap_or_else(|| Path::new("."));
        let mut data = std::fs::read(archive).map_err(|e| format!("{}: {e}", archive.display()))?;
        for part in 2.. {
            let path = dir.join(format!("{base}{part:03}"));
            let Ok(bytes) = std::fs::read(&path) else {
                break;
            };
            data.extend_from_slice(&bytes);
        }
        return open_bytes_named(&data, password, Some(&name));
    }
    // RAR volume sets (.partNN.rar numbering, or name.rar + name.rNN
    // siblings): concatenate the parts and open the concatenation —
    // RAR4 and RAR5 volume data are both plain byte splits.
    let rar_set = (name.contains(".part") && name.ends_with(".rar"))
        || (name.ends_with(".rar") && {
            let stem = &name[..name.len() - 4];
            archive.with_file_name(format!("{stem}.r00")).exists()
        });
    if rar_set {
        let parts = omnizip::rar::scan_volume_set(archive);
        let mut data =
            std::fs::read(&parts[0]).map_err(|e| format!("{}: {e}", parts[0].display()))?;
        for part in &parts[1..] {
            data.extend_from_slice(
                &std::fs::read(part).map_err(|e| format!("{}: {e}", part.display()))?,
            );
        }
        return open_bytes_named(&data, password, Some(&name));
    }
    let data = std::fs::read(archive).map_err(|e| format!("{}: {e}", archive.display()))?;
    open_bytes_named(&data, password, Some(&name))
}

/// A single-file codec payload: if the decompressed bytes are a tar,
/// recurse into the container path (the historical `ozip x file.tgz`
/// behavior); otherwise expose the payload itself as a one-entry
/// archive (task 53: Ruby's format-handler view).
fn payload_or_single(
    data: &[u8],
    hint: Option<&str>,
    codec: &str,
    decompress: fn(&[u8]) -> Result<Vec<u8>, String>,
) -> Result<Opened, String> {
    payload_or_single_named(data, hint, codec, |d| Ok((decompress(d)?, None)))
}

fn payload_or_single_named(
    data: &[u8],
    hint: Option<&str>,
    codec: &str,
    decompress: impl Fn(&[u8]) -> Result<(Vec<u8>, Option<String>), String>,
) -> Result<Opened, String> {
    let (inner, embedded) = decompress(data)?;
    if detect_format(&inner) == FormatKind::Tar {
        return open_bytes_named(&inner, None, hint);
    }
    let name = embedded.or_else(|| {
        hint.map(|h| strip_codec_suffix(h))
            .or_else(|| Some(format!("payload.{codec}")))
    });
    Ok(Opened::SingleFile {
        name: name.unwrap_or_else(|| format!("payload.{codec}")),
        data: inner,
    })
}

/// `hint`: the archive's file name, used to derive the entry name for
/// single-file payload views (`notes.txt.gz` -> `notes.txt`).
/// LZFSE streams start with a block magic (`bvx-`/`bvx1`/`bvx2`/`bvxn`)
/// or the end-of-stream marker (`bvx$`).
fn is_lzfse_stream(data: &[u8]) -> bool {
    data.len() >= 4 && matches!(&data[..4], b"bvx-" | b"bvx1" | b"bvx2" | b"bvxn" | b"bvx$")
}

/// Stream-output cap for single-file codec payloads under the default
/// extraction policy (per-entry, total and ratio limits combined).
fn single_file_limit(len: usize) -> usize {
    SecurityPolicy::default()
        .stream_output_limit(len as u64)
        .map_or(usize::MAX, |l| usize::try_from(l).unwrap_or(usize::MAX))
}

fn open_bytes_named(
    data: &[u8],
    password: Option<&str>,
    hint: Option<&str>,
) -> Result<Opened, String> {
    match detect_format(data) {
        FormatKind::Tar => omnizip::tar::TarReader::from_bytes(data)
            .map(|r| Opened::Tar(Box::new(r)))
            .map_err(|e| e.to_string()),
        FormatKind::Zip => omnizip::zip::ZipReader::from_bytes(data)
            .map(|r| Opened::Zip(Box::new(r)))
            .map_err(|e| e.to_string()),
        FormatKind::Cpio => omnizip::cpio::CpioReader::from_bytes(data)
            .map(|r| Opened::Cpio(Box::new(r)))
            .map_err(|e| e.to_string()),
        FormatKind::Ar | FormatKind::Deb => omnizip::ar::ArReader::from_bytes(data)
            .map(|r| Opened::Ar(Box::new(r)))
            .map_err(|e| e.to_string()),
        FormatKind::Lha => omnizip::lha::LhaReader::from_bytes(data)
            .map(|r| Opened::Lha(Box::new(r)))
            .map_err(|e| e.to_string()),
        FormatKind::Warc => omnizip::warc::WarcReader::from_bytes(data)
            .map(|r| Opened::Warc(Box::new(r)))
            .map_err(|e| e.to_string()),
        FormatKind::Mtree => Err(
            "mtree is a manifest (use the omnizip::mtree API to parse/verify it), not an archive"
                .into(),
        ),
        FormatKind::SevenZip => {
            omnizip::sevenzip::reader::SevenZipReader::from_bytes_with_password(data, password)
                .map(|r| Opened::SevenZip(Box::new(r)))
                .map_err(|e| e.to_string())
        }
        FormatKind::Rar5 => match password {
            Some(pw) => omnizip::rar::rar5::Rar5Reader::from_bytes_with_password(data, pw),
            None => omnizip::rar::rar5::Rar5Reader::from_bytes(data),
        }
        .map(|r| Opened::Rar5(Box::new(r)))
        .map_err(|e| e.to_string()),
        FormatKind::Rar4 => match password {
            Some(pw) => omnizip::rar::rar3::Rar4Reader::from_bytes_with_password(data, pw),
            None => omnizip::rar::rar3::Rar4Reader::from_bytes(data),
        }
        .map(|r| Opened::Rar4(Box::new(r)))
        .map_err(|e| e.to_string()),
        _ if data.starts_with(&[0xED, 0xAB, 0xEE, 0xDB]) => {
            omnizip::rpm::reader::RpmReader::from_bytes_with_policy(
                data,
                &SecurityPolicy::default(),
            )
            .map(|r| Opened::Rpm(Box::new(r)))
            .map_err(|e| e.to_string())
        }
        _ if data.len() >= 16 * 2048 + 6
            && data.get(16 * 2048 + 1..16 * 2048 + 6) == Some(b"CD001") =>
        {
            omnizip::iso::reader::IsoReader::from_bytes(data)
                .map(|r| Opened::Iso(Box::new(r)))
                .map_err(|e| e.to_string())
        }
        // Compressed tar: unwrap the codec layer and parse the tar
        // inside — `ozip x` accepts what `ozip c` produces plus
        // anything the system tools emit.
        FormatKind::Gzip => payload_or_single_named(data, hint, "gzip", |d| {
            // FNAME (RFC 1952 §2.3.1.2) is the original file name —
            // authoritative for the entry view when present, like
            // `gzip -N`. Falls back to the filename hint.
            let (meta, inner) =
                omnizip::archive_core::formats::gzip::decompress_with_metadata_and_limit(
                    d,
                    single_file_limit(d.len()),
                )
                .map_err(|e| format!("gzip: {e}"))?;
            Ok((inner, meta.original_name))
        }),
        FormatKind::Bzip2 => payload_or_single(data, hint, "bzip2", |d| {
            omnizip::archive_core::formats::bzip2_file::decompress_with_limit(
                d,
                single_file_limit(d.len()),
            )
            .map_err(|e| format!("bzip2: {e}"))
        }),
        FormatKind::Xz => payload_or_single(data, hint, "xz", |d| {
            omnizip::lzma::xz_decompress_with_limit(d, single_file_limit(d.len()))
                .map_err(|e| format!("xz: {e}"))
        }),
        FormatKind::Zstd => payload_or_single(data, hint, "zstd", |d| {
            omnizip::zstd::decompress_with_limit(d, single_file_limit(d.len()))
                .map_err(|e| format!("zstd: {e}"))
        }),
        FormatKind::Lzip => payload_or_single(data, hint, "lzip", |d| {
            omnizip::archive_core::formats::lzip::decompress(d).map_err(|e| format!("lzip: {e}"))
        }),
        FormatKind::LzmaAlone => payload_or_single(data, hint, "lzma", |d| {
            omnizip::archive_core::formats::lzma_alone::decompress_with_limit(
                d,
                single_file_limit(d.len()),
            )
            .map_err(|e| format!("lzma: {e}"))
        }),
        _ if data.starts_with(&[0xED, 0xAB, 0xEE, 0xDB]) => {
            omnizip::rpm::reader::RpmReader::from_bytes_with_policy(
                data,
                &SecurityPolicy::default(),
            )
            .map(|r| Opened::Rpm(Box::new(r)))
            .map_err(|e| e.to_string())
        }
        _ if data.len() >= 16 * 2048 + 6
            && data.get(16 * 2048 + 1..16 * 2048 + 6) == Some(b"CD001") =>
        {
            omnizip::iso::reader::IsoReader::from_bytes(data)
                .map(|r| Opened::Iso(Box::new(r)))
                .map_err(|e| e.to_string())
        }
        _ if is_lzfse_stream(data) => payload_or_single(data, hint, "lzfse", |d| {
            omnizip::lzfse::decompress_with_limit(d, single_file_limit(d.len()))
                .map_err(|e| format!("lzfse: {e}"))
        }),
        FormatKind::Lz4 | FormatKind::Unknown => Err(format!(
            "not a container archive (detected {:?}); use 'ozip -d' for single-file codecs",
            detect_format(data)
        )),
        _ => Err("unsupported archive format".into()),
    }
}

/// `ozip verify ARCHIVE` — structural + checksum verification:
/// open the archive, parse every entry, and read every byte (zip
/// re-checks each entry's CRC32 on read; the single-file
/// decompressors verify their own trailers; container decoders
/// verify their block/stream digests). Prints one line per entry
/// and a summary; exits non-zero on any failure.
pub(crate) fn verify(archive: &Path, password: Option<&str>) -> Result<(), String> {
    let mut opened = open_archive(archive, password)?;
    let entries = opened.entries()?;
    let mut failed = 0_usize;
    let mut checked = 0_usize;
    for (index, entry) in entries.iter().enumerate() {
        if matches!(entry.kind, EntryKind::Directory) {
            println!("ok     dir  {}", entry.name);
            continue;
        }
        checked += 1;
        match opened.read_entry(index) {
            Ok(bytes) => {
                if let Some(size) = entry.size {
                    if bytes.len() as u64 != size {
                        failed += 1;
                        println!(
                            "FAIL   {}   size stored {} read {}",
                            entry.name,
                            size,
                            bytes.len()
                        );
                        continue;
                    }
                }
                println!("ok     {}   {} bytes", entry.name, bytes.len());
            }
            Err(e) => {
                failed += 1;
                println!("FAIL   {}   {}", entry.name, e);
            }
        }
    }
    if failed > 0 {
        Err(format!("{failed} of {checked} entries failed verification"))
    } else {
        println!("all {checked} entries verified");
        Ok(())
    }
}

/// Minimal JSON string escaping (quotes, backslash, control bytes
/// as \u00XX). Stable output: no maps iterated, archive order.
fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// `ozip metadata ARCHIVE` — the entry table as JSON (Ruby
/// metadata_command parity at our ArchiveEntry fidelity).
pub(crate) fn metadata(archive: &Path, password: Option<&str>) -> Result<(), String> {
    let mut opened = open_archive(archive, password)?;
    let entries = opened.entries()?;
    println!("{{");
    println!(
        "  \"archive\": \"{}\",",
        json_escape(&archive.to_string_lossy())
    );
    println!("  \"entry_count\": {},", entries.len());
    println!("  \"entries\": [");
    for (i, entry) in entries.iter().enumerate() {
        let kind = match &entry.kind {
            EntryKind::Directory => "directory",
            EntryKind::Regular => "file",
            EntryKind::Symlink(_) | EntryKind::HardLink(_) => "link",
            EntryKind::Other(_) => "other",
        };
        let comma = if i + 1 == entries.len() { "" } else { "," };
        println!("    {{");
        println!("      \"name\": \"{}\",", json_escape(&entry.name));
        println!("      \"kind\": \"{kind}\",");
        println!(
            "      \"size\": {},",
            entry.size.map_or("null".to_string(), |s| s.to_string())
        );
        println!(
            "      \"mtime\": {},",
            entry.mtime.map_or("null".to_string(), |t| t.to_string())
        );
        println!(
            "      \"mode\": {},",
            entry
                .mode
                .map_or("null".to_string(), |m| format!("0o{:o}", m))
        );
        println!(
            "      \"method\": {}",
            entry.method.map_or("null".to_string(), |m| m.to_string())
        );
        println!("    }}{comma}");
    }
    println!("  ]");
    println!("}}");
    Ok(())
}

/// `ozip repair ARCHIVE` — the Ruby `ArchiveRepairCommand` parity:
/// RAR-only routing (like Ruby), structural verification, per-entry
/// CRC-checked decode, and a recovery-record audit.
///
/// True in-archive RS repair is impossible to implement faithfully:
/// neither unrar (recvol*/rs* cover only the separate `.rev` volumes)
/// nor the Ruby gem (its `recover_with_reed_solomon` is a documented
/// placeholder) carries the format, whose RS parameters exist only in
/// the proprietary rar binary. So the honest contract is exactly
/// Ruby's: verify, audit the recovery record, and FAIL LOUDLY on
/// corruption with the actionable par2 guidance.
pub(crate) fn archive_repair(archive: &Path, password: Option<&str>) -> Result<(), String> {
    let data = std::fs::read(archive).map_err(|e| format!("{}: {e}", archive.display()))?;
    let kind = detect_format(&data);
    let label = match kind {
        FormatKind::Rar5 => "rar5",
        FormatKind::Rar4 => "rar4",
        other => {
            return Err(format!(
                "repair not supported for {} archives",
                format_kind_name(other)
            ));
        }
    };

    let mut opened = open_bytes_named(&data, password, None)?;
    let entries = opened.entries().map_err(|e| format!("{label}: {e}"))?;

    // Recovery-record audit (RAR5 carries the integrated RR).
    let rr = match &opened {
        Opened::Rar5(r) => r.recovery_record(),
        _ => None,
    };
    match &rr {
        Some(rr) => {
            let crc = rr.crc32.map_or("absent".into(), |c| format!("{c:08X}"));
            println!(
                "recovery record: present ({}% protection, header CRC {})",
                rr.percent.map_or(0, |p| p),
                crc
            );
        }
        None => println!("recovery record: absent"),
    }

    // Per-entry CRC-checked decode: every readable entry passes, any
    // decode error is the corruption report.
    let mut bad = Vec::new();
    for (i, entry) in entries.iter().enumerate() {
        match opened.read_entry(i) {
            Ok(_) => println!("entry {} '{}': OK", i, entry.name),
            Err(e) => bad.push(format!("entry {} '{}': {e}", i, entry.name)),
        }
    }
    if bad.is_empty() {
        println!("{}: intact — no repair needed", archive.display());
        return Ok(());
    }
    for b in &bad {
        println!("{b}");
    }
    println!("in-archive RS repair requires the rar-proprietary record layout;");
    println!("restore from backup or protect archives with `ozip parity create` instead.");
    Err(format!(
        "{}: {} unrecoverable entr{} ({} record scanned)",
        archive.display(),
        bad.len(),
        if bad.len() == 1 { "y" } else { "ies" },
        label
    ))
}

/// `ozip convert SRC DST` — the Ruby `ExtractRepackStrategy`: extract
/// the source under a private temp dir, repack through the same
/// deterministic create path. Metadata (mtimes, modes, symlinks,
/// empty dirs) travels through the filesystem; lossy cells are the
/// ones the fs cannot represent (hardlinks materialize, `Other`
/// kinds skip) — the dedicated zip⇄7z entry-at-a-time strategies
/// from the Ruby converter land separately (task 61 follow-up).
pub(crate) fn convert(
    src: &Path,
    dst: &Path,
    format: Option<&str>,
    level: Option<u8>,
    password: Option<&str>,
) -> Result<(), String> {
    // Staging name = source stem: deterministic (no pid/tmp randomness
    // leaking into the archive), and the top-level dir reads sanely.
    let stem = src.file_stem().map_or_else(
        || "converted".to_string(),
        |s| s.to_string_lossy().into_owned(),
    );
    let staging = std::env::temp_dir().join(format!("{stem}.converted"));
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging).map_err(|e| format!("{}: {e}", staging.display()))?;
    let result = (|| {
        let mut opened = open_archive(src, password)?;
        opened.extract_to(&staging)?;
        create(
            dst,
            std::slice::from_ref(&staging),
            format,
            level,
            password,
            None,
        )
    })();
    let _ = std::fs::remove_dir_all(&staging);
    result
}

/// `ozip parity create|verify|repair` — CLI over the omnizip-par2
/// crate (task 55, second slice; the Ruby parity_* commands).
pub(crate) fn parity(args: &[String]) -> Result<(), String> {
    let sub = args
        .first()
        .map(String::as_str)
        .ok_or_else(|| "ozip parity: expected create|verify|repair".to_string())?;
    let mut files: Vec<&String> = Vec::new();
    let mut skip_value = false;
    for arg in &args[1..] {
        if skip_value {
            skip_value = false;
            continue;
        }
        if matches!(arg.as_str(), "-n" | "-o") {
            skip_value = true;
            continue;
        }
        if arg.starts_with('-') {
            continue;
        }
        files.push(arg);
    }
    let files = files.as_slice();
    match sub {
        "create" => {
            let inputs: Vec<&str> = files.iter().map(|s| s.as_str()).collect();
            if inputs.is_empty() {
                return Err("ozip parity create: an input file is required".into());
            }
            let count: u32 = flag_value(args, "-n")
                .map(|v| v.parse().map_err(|_| format!("bad -n '{v}'")))
                .transpose()?
                .unwrap_or(4);
            let out = flag_value(args, "-o")
                .map_or_else(|| format!("{}.par2", inputs[0]), str::to_string);
            let mut payloads = Vec::with_capacity(inputs.len());
            for input in &inputs {
                let data = std::fs::read(input).map_err(|e| format!("{input}: {e}"))?;
                let name = Path::new(input)
                    .file_name()
                    .map_or_else(|| input.to_string(), |n| n.to_string_lossy().into_owned());
                payloads.push((name, data));
            }
            let options = omnizip::par2::verify::CreateOptions {
                recovery_count: count,
                ..omnizip::par2::verify::CreateOptions::default()
            };
            if args.iter().any(|a| a == "--split") {
                let base = out.strip_suffix(".par2").unwrap_or(&out);
                let paths =
                    omnizip::par2::verify::create_files(Path::new(base), &payloads, &options)
                        .map_err(|e| e.to_string())?;
                for p in &paths {
                    println!("{}", p.display());
                }
            } else {
                let volume = omnizip::par2::verify::create(&payloads, &options)
                    .map_err(|e| e.to_string())?;
                std::fs::write(&out, &volume).map_err(|e| format!("{out}: {e}"))?;
                println!("{out}: {} recovery slices", count);
            }
            Ok(())
        }
        "verify" => {
            let [input, par2] = two_paths(files, "verify")?;
            let (input, par2) = (input.as_str(), par2.as_str());
            let set = load_par2(par2)?;
            let data = std::fs::read(input).map_err(|e| format!("{input}: {e}"))?;
            let name = Path::new(input)
                .file_name()
                .map_or_else(|| input.to_string(), |n| n.to_string_lossy().into_owned());
            let tracked = set
                .files
                .iter()
                .find(|f| f.name == name)
                .ok_or_else(|| format!("'{name}' is not covered by {}", par2))?;
            match omnizip::par2::verify::verify_file(tracked, Some(&data), set.block_size as usize)
            {
                omnizip::par2::verify::FileStatus::Ok => {
                    println!("{input}: OK");
                    Ok(())
                }
                omnizip::par2::verify::FileStatus::Missing => Err(format!("{input}: file missing")),
                omnizip::par2::verify::FileStatus::Damaged(slices) => Err(format!(
                    "{input}: {} damaged slice(s): {:?}",
                    slices.len(),
                    slices
                )),
            }
        }
        "repair" => {
            let [input, par2] = two_paths(files, "repair")?;
            let (input, par2) = (input.as_str(), par2.as_str());
            let set = load_par2(par2)?;
            let data = std::fs::read(input).map_err(|e| format!("{input}: {e}"))?;
            let name = Path::new(input)
                .file_name()
                .map_or_else(|| input.to_string(), |n| n.to_string_lossy().into_owned());
            let (idx, tracked) = set
                .files
                .iter()
                .enumerate()
                .find(|(_, f)| f.name == name)
                .ok_or_else(|| format!("'{name}' is not covered by {}", par2))?;
            let search_dir = Path::new(par2)
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            let others: Vec<(usize, Vec<u8>)> = set
                .files
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != idx)
                .filter_map(|(i, f)| {
                    let sibling = std::fs::read(search_dir.join(&f.name)).ok()?;
                    Some((i, sibling))
                })
                .collect();
            let repaired = omnizip::par2::verify::repair_file(&set, tracked, &data, &others)
                .map_err(|e| format!("repair: {e}"))?;
            let out = flag_value(args, "-o").map_or_else(|| input.to_string(), str::to_string);
            std::fs::write(&out, &repaired).map_err(|e| format!("{out}: {e}"))?;
            println!("{out}: repaired {} bytes", repaired.len());
            Ok(())
        }
        other => Err(format!(
            "ozip parity: unknown subcommand '{other}' (create|verify|repair)"
        )),
    }
}

fn flag_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    let mut it = args.iter();
    while let Some(a) = it.next() {
        if a == flag {
            return it.next().map(String::as_str);
        }
    }
    None
}

fn two_paths(files: &[&String], sub: &str) -> Result<[String; 2], String> {
    let a = files.first().map(|s| s.as_str());
    let b = files.get(1).map(|s| s.as_str());
    match (a, b) {
        (Some(a), Some(b)) => Ok([a.to_string(), b.to_string()]),
        _ => Err(format!(
            "ozip parity {sub}: FILE and PAR2 paths are required"
        )),
    }
}

fn load_par2(path: &str) -> Result<omnizip::par2::RecoverySet, String> {
    omnizip::par2::verify::load_path(Path::new(path)).map_err(|e| e.to_string())
}

/// `ozip convert` argument handling. Unambiguous arity rule:
/// exactly two paths = single conversion (SRC DST); three or more =
/// batch (SOURCE... DIR), where the last path is the output
/// directory created on demand. A mistyped batch can never silently
/// degrade into single mode and overwrite a source.
pub(crate) fn convert_command(
    paths: &[PathBuf],
    format: Option<&str>,
    level: Option<u8>,
    password: Option<&str>,
) -> Result<(), String> {
    if paths.len() >= 3 {
        if format.is_none() {
            return Err("ozip convert batch mode needs -f <format>".into());
        }
        let (sources, dir) = paths.split_at(paths.len() - 1);
        batch_convert(sources, &dir[0], format.expect("checked"), level, password)
    } else if paths.len() == 2 {
        convert(&paths[0], &paths[1], format, level, password)
    } else {
        Err("ozip convert: SRC DST (single) or SOURCE... DIR (batch, with -f)".into())
    }
}

/// Ruby `batch_convert`: convert many sources into `out_dir`, each
/// named `<source-stem>.<ext>` — `ext` is the canonical extension
/// of the requested format. Deterministic per-source output (the
/// single-source invariants carry over).
pub(crate) fn batch_convert(
    sources: &[PathBuf],
    out_dir: &Path,
    format: &str,
    level: Option<u8>,
    password: Option<&str>,
) -> Result<(), String> {
    if sources.is_empty() {
        return Err("batch convert needs at least one source".into());
    }
    std::fs::create_dir_all(out_dir).map_err(|e| format!("{}: {e}", out_dir.display()))?;
    for src in sources {
        let stem = src.file_stem().map_or_else(
            || "source".to_string(),
            |s| s.to_string_lossy().into_owned(),
        );
        let ext = canonical_ext(format);
        let dst = out_dir.join(format!("{stem}.{ext}"));
        convert(src, &dst, Some(format), level, password)?;
        println!("{} -> {}", src.display(), dst.display());
    }
    Ok(())
}

/// The canonical output extension per format name.
/// Display name for a detected format kind (repair guidance).
fn format_kind_name(kind: FormatKind) -> &'static str {
    match kind {
        FormatKind::Tar => "tar",
        FormatKind::Zip => "zip",
        FormatKind::Cpio => "cpio",
        FormatKind::Ar => "ar",
        FormatKind::Deb => "deb",
        FormatKind::Lha => "lha",
        FormatKind::Warc => "warc",
        FormatKind::Mtree => "mtree",
        FormatKind::SevenZip => "7z",
        FormatKind::Rar5 => "rar5",
        FormatKind::Rar4 => "rar4",
        FormatKind::Gzip => "gzip",
        FormatKind::Bzip2 => "bzip2",
        FormatKind::Xz => "xz",
        FormatKind::Zstd => "zstd",
        FormatKind::Lz4 => "lz4",
        FormatKind::Lzip => "lzip",
        FormatKind::LzmaAlone => "lzma",
        FormatKind::Unknown => "unknown",
        _ => "unknown",
    }
}

fn canonical_ext(format: &str) -> &'static str {
    match format {
        "tar.gz" | "gzip" | "gz" => "tar.gz",
        "tar.bz2" | "bzip2" | "bz2" => "tar.bz2",
        "tar.xz" | "xz" => "tar.xz",
        "tar.zst" | "zstd" | "zst" => "tar.zst",
        "lzip" | "lz" => "lz",
        "lzma" | "lzma-alone" => "lzma",
        "zip" => "zip",
        "cpio" => "cpio",
        "ar" => "ar",
        "lha" | "lzh" => "lha",
        "warc" => "warc",
        "7z" => "7z",
        "rpm" => "rpm",
        "iso" => "iso",
        "rar" | "rar5" => "rar",
        _ => "converted",
    }
}

/// `ozip x ARCHIVE [-C DIR]` — extract under DIR (default `.`).
pub fn extract(
    archive: &Path,
    out_dir: Option<&Path>,
    password: Option<&str>,
) -> Result<(), String> {
    extract_filtered(archive, out_dir, password, None)
}

/// `ozip x` with an optional `--include GLOB` filter — the Ruby
/// SelectiveExtractor's glob class: a pattern matches an entry when it
/// matches the full name OR any path-suffix of it (`*.txt` matches
/// `docs/readme.txt`). fnmatch semantics: `*`, `?`, `[...]`, no `**`.
pub fn extract_filtered(
    archive: &Path,
    out_dir: Option<&Path>,
    password: Option<&str>,
    include: Option<&str>,
) -> Result<(), String> {
    let mut opened = open_archive(archive, password)?;
    let dir = out_dir.unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    match include {
        None => opened.extract_to(dir),
        Some(pattern) => opened.extract_to_filtered(dir, pattern),
    }
}

/// fnmatch-style glob (no `**`): `*` and `?` do not cross `/` unless
/// the pattern itself contains `/`-spanning wildcards.
fn glob_match(pattern: &[u8], name: &[u8]) -> bool {
    fn inner(p: &[u8], n: &[u8]) -> bool {
        match (p.first(), n.first()) {
            (None, None) => true,
            (None, Some(_)) => false,
            (Some(b'*'), _) => {
                let rest = &p[1..];
                for i in 0..=n.len() {
                    if inner(rest, &n[i..]) {
                        return true;
                    }
                }
                false
            }
            (Some(b'?'), Some(_)) => inner(&p[1..], &n[1..]),
            (Some(b'['), Some(&c)) => {
                let Some(close) = p.iter().position(|&b| b == b']') else {
                    return false;
                };
                let set = &p[1..close];
                let negate = set.first() == Some(&b'!') || set.first() == Some(&b'^');
                let set = if negate { &set[1..] } else { set };
                let hit = set
                    .windows(3)
                    .any(|w| w[0] <= c && c <= w[2] && w[1] == b'-')
                    || set.contains(&c);
                if hit != negate {
                    inner(&p[close + 1..], &n[1..])
                } else {
                    false
                }
            }
            (Some(&pc), Some(&nc)) => pc == nc && inner(&p[1..], &n[1..]),
            (Some(_), None) => false,
        }
    }
    inner(pattern, name)
}

/// Pattern vs entry: full name or any `/`-suffix (`a/*.txt` also
/// matches nested `a/b/x.txt` only via its own suffixes).
fn name_matches(pattern: &str, name: &str) -> bool {
    let (p, n) = (pattern.as_bytes(), name.as_bytes());
    let mut suffix = n;
    loop {
        if glob_match(p, suffix) {
            return true;
        }
        match suffix.iter().position(|&b| b == b'/') {
            Some(i) => suffix = &suffix[i + 1..],
            None => return false,
        }
    }
}

/// `ozip t` / `ozip l` — short and long listings.
pub fn list(archive: &Path, long: bool, password: Option<&str>) -> Result<(), String> {
    let mut opened = open_archive(archive, password)?;
    let entries = opened.entries()?;
    for entry in &entries {
        if long {
            println!(
                "{} {:>10}  {}  {}",
                mode_string(entry),
                entry.size.unwrap_or(0),
                mtime_string(entry),
                entry.name
            );
        } else {
            println!("{}", entry.name);
        }
    }
    Ok(())
}

fn mode_string(entry: &ArchiveEntry) -> String {
    let kind = match entry.kind {
        EntryKind::Directory => 'd',
        EntryKind::Symlink(_) => 'l',
        EntryKind::HardLink(_) => 'h',
        _ => '-',
    };
    let bits = entry
        .mode
        .unwrap_or(if entry.is_directory() { 0o755 } else { 0o644 });
    let mut s = String::new();
    s.push(kind);
    for shift in [6, 3, 0] {
        for (bit, ch) in [(0o4, 'r'), (0o2, 'w'), (0o1, 'x')] {
            s.push(if bits >> shift & bit != 0 { ch } else { '-' });
        }
    }
    s
}

/// Days→(y,m,d) and the inverse, UTC-proleptic (shared shape with the
/// zip writer's DOS-time helper).
fn mtime_string(entry: &ArchiveEntry) -> String {
    let Some(secs) = entry.mtime else {
        return "-------------------".into();
    };
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}",
        rem / 3600,
        (rem % 3600) / 60
    )
}
