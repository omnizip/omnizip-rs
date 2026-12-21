//! Archive repair and salvage (port of `omnizip/microsoft/repairer.rb` for CAB).

use crate::microsoft::cab::writer::{CabWriter, WriterCompression, WriterFile};
use crate::microsoft::Cabinet;

/// Recovery statistics.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RepairStats {
    pub recovered: usize,
    pub failed: usize,
    pub partial: usize,
}

/// Outcome of a CAB repair.
#[derive(Debug)]
pub struct RepairReport {
    pub success: bool,
    pub stats: RepairStats,
    pub recovered_files: Vec<String>,
    pub repaired_bytes: Option<Vec<u8>>,
    pub error: Option<String>,
}

/// Outcome of a CAB salvage (extract recoverable files without rebuilding).
#[derive(Debug)]
pub struct SalvageReport {
    pub stats: RepairStats,
    pub files: Vec<(String, Vec<u8>)>,
}

/// Sanitize a path for salvage output (`\` -> `/`, `..` -> `_`, no leading `/`).
#[must_use]
pub fn sanitize_filename(name: &str) -> String {
    let normalized = name.replace('\\', "/").replace("..", "_");
    normalized.trim_start_matches('/').to_string()
}

/// Extract recoverable files from a (possibly corrupt) CAB.
#[must_use]
pub fn salvage_cab(data: &[u8]) -> SalvageReport {
    let mut stats = RepairStats::default();
    let cabinet = match Cabinet::parse(data.to_vec()) {
        Ok(cabinet) => cabinet,
        Err(_) => match Cabinet::parse_salvage(data.to_vec()) {
            Ok(cabinet) => cabinet,
            Err(_) => {
                stats.failed += 1;
                return SalvageReport {
                    stats,
                    files: Vec::new(),
                };
            }
        },
    };
    let results = cabinet.extract_all_salvage();
    let mut files = Vec::new();
    for (index, result) in results {
        let Some(file) = cabinet.files.get(index) else {
            continue;
        };
        match result {
            Ok(content) => {
                if content.len() == file.size as usize {
                    stats.recovered += 1;
                } else {
                    stats.partial += 1;
                }
                files.push((sanitize_filename(&file.name), content));
            }
            Err(_) => stats.failed += 1,
        }
    }
    SalvageReport { stats, files }
}

/// Repair a CAB by salvaging whole files and rebuilding an MSZIP cabinet.
///
/// Mirrors the Ruby `Repairer#repair`: complete files are recovered, the
/// archive is rebuilt, and failures are reported in the report. Partial
/// files are kept only when `skip_corrupted` is false.
#[must_use]
pub fn repair_cab(data: &[u8], skip_corrupted: bool) -> RepairReport {
    let mut stats = RepairStats::default();
    let cabinet = match Cabinet::parse(data.to_vec()) {
        Ok(cabinet) => cabinet,
        Err(_) => match Cabinet::parse_salvage(data.to_vec()) {
            Ok(cabinet) => cabinet,
            Err(error) => {
                return RepairReport {
                    success: false,
                    stats,
                    recovered_files: Vec::new(),
                    repaired_bytes: None,
                    error: Some(error.to_string()),
                };
            }
        },
    };
    let results = cabinet.extract_all_salvage();
    let mut recovered: Vec<WriterFile> = Vec::new();
    let mut names: Vec<String> = Vec::new();
    for (index, result) in results {
        let Some(file) = cabinet.files.get(index) else {
            continue;
        };
        match result {
            Ok(content) if content.len() == file.size as usize => {
                stats.recovered += 1;
                names.push(file.name.clone());
                recovered.push(WriterFile {
                    name: file.name.clone(),
                    data: content,
                    attributes: file.attributes,
                    date: file.date,
                    time: file.time,
                });
            }
            Ok(content) => {
                if skip_corrupted {
                    stats.failed += 1;
                } else {
                    stats.partial += 1;
                    names.push(file.name.clone());
                    recovered.push(WriterFile {
                        name: file.name.clone(),
                        data: content,
                        attributes: file.attributes,
                        date: file.date,
                        time: file.time,
                    });
                }
            }
            Err(_) => stats.failed += 1,
        }
    }
    let mut writer = CabWriter::new();
    writer.set_compression(WriterCompression::MsZip);
    for file in recovered {
        writer.add_file_with_metadata(file.name, file.data, file.attributes, file.date, file.time);
    }
    match writer.build() {
        Ok(bytes) => RepairReport {
            success: true,
            stats,
            recovered_files: names,
            repaired_bytes: Some(bytes),
            error: None,
        },
        Err(error) => RepairReport {
            success: false,
            stats,
            recovered_files: names,
            repaired_bytes: None,
            error: Some(error.to_string()),
        },
    }
}
