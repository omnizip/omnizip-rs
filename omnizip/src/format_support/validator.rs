//! Archive format validation and integrity checking.

use crate::format_support::detect::{detect_format, FormatKind};
use crate::{cab::Cabinet, chm::Chm, hlp::Hlp, installshield, kwaj, lit::Lit, oab, szdd};

/// Validation depth.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ValidationLevel {
    /// Magic bytes only.
    Quick,
    /// Structure plus checksums.
    #[default]
    Standard,
    /// Structure, checksums, full decompression and path checks.
    Thorough,
}

/// Result of validating an archive.
#[derive(Debug, Clone, Default)]
pub struct ValidationReport {
    pub valid: bool,
    pub format: Option<FormatKind>,
    pub level: ValidationLevel,
    pub errors: Vec<String>,
    pub warnings: Vec<String>,
}

impl ValidationReport {
    /// One-line summary mirroring the Ruby report.
    #[must_use]
    pub fn summary(&self) -> String {
        let status = if self.valid { "VALID" } else { "INVALID" };
        format!(
            "{status} - {:?} archive ({} validation)\nErrors: {}, Warnings: {}",
            self.format.map_or_else(
                || "unknown".to_string(),
                |f| format!("{f:?}").to_lowercase()
            ),
            format!("{:?}", self.level).to_lowercase(),
            self.errors.len(),
            self.warnings.len()
        )
    }
}

fn format_name(format: FormatKind) -> &'static str {
    match format {
        FormatKind::Cab => "cab",
        FormatKind::Chm => "chm",
        FormatKind::Hlp => "hlp",
        FormatKind::Kwaj => "kwaj",
        FormatKind::Szdd => "szdd",
        FormatKind::Lit => "lit",
        FormatKind::Oab => "oab",
        FormatKind::InstallShield => "install_shield",
        _ => "unknown",
    }
}

fn supported_format(kind: FormatKind) -> Option<FormatKind> {
    match kind {
        FormatKind::Cab
        | FormatKind::Chm
        | FormatKind::Hlp
        | FormatKind::Kwaj
        | FormatKind::Szdd
        | FormatKind::Lit
        | FormatKind::Oab
        | FormatKind::InstallShield => Some(kind),
        _ => None,
    }
}

/// Validates archive bytes at the requested level.
pub struct Validator {
    data: Vec<u8>,
    level: ValidationLevel,
}

impl Validator {
    /// Create a standard-level validator.
    #[must_use]
    pub fn new(data: Vec<u8>) -> Self {
        Self {
            data,
            level: ValidationLevel::Standard,
        }
    }

    /// Create a validator at a specific level.
    #[must_use]
    pub fn with_level(data: Vec<u8>, level: ValidationLevel) -> Self {
        Self { data, level }
    }

    /// Run validation and produce a report.
    #[must_use]
    pub fn validate(&self) -> ValidationReport {
        let mut report = ValidationReport {
            level: self.level,
            ..ValidationReport::default()
        };
        let format = supported_format(detect_format(&self.data));
        report.format = format;
        if format.is_none() {
            report
                .errors
                .push("Unable to detect archive format".to_string());
            report.valid = false;
            return report;
        }
        if let Some(found) = format {
            report
                .warnings
                .push(format!("Format detected as: {}", format_name(found)));
        }
        if self.level == ValidationLevel::Quick {
            report.valid = report.errors.is_empty();
            return report;
        }
        self.validate_structure(&mut report);
        if self.level == ValidationLevel::Thorough && report.errors.is_empty() {
            self.validate_decompression(&mut report);
        }
        report.valid = report.errors.is_empty();
        report
    }

    fn validate_structure(&self, report: &mut ValidationReport) {
        let Some(format) = report.format else {
            return;
        };
        let result: Result<(), String> = match format {
            FormatKind::Cab => match Cabinet::parse(self.data.clone()) {
                Ok(cabinet) => {
                    if cabinet.folders.is_empty() {
                        report.errors.push("CAB has no folders".to_string());
                    }
                    if cabinet.files.is_empty() {
                        report.warnings.push("CAB has no files".to_string());
                    }
                    let folder_count = cabinet.folders.len();
                    for file in &cabinet.files {
                        if usize::from(file.folder_index) >= folder_count {
                            report.errors.push(format!(
                                "File {} references invalid folder index",
                                file.name
                            ));
                        }
                    }
                    match cabinet.verify_checksums() {
                        Ok(()) => {
                            report.warnings.push("All checksums valid".to_string());
                            Ok(())
                        }
                        Err(error) => Err(format!("Checksum error: {error}")),
                    }
                }
                Err(error) => Err(error.to_string()),
            },
            FormatKind::Chm => match Chm::parse(self.data.clone()) {
                Ok(chm) => {
                    if chm.files.is_empty() {
                        report.warnings.push("CHM has no files".to_string());
                    }
                    Ok(())
                }
                Err(error) => Err(error.to_string()),
            },
            FormatKind::Lit => Lit::parse(self.data.clone())
                .map(|_| ())
                .map_err(|e| e.to_string()),
            FormatKind::Hlp => Hlp::parse(self.data.clone())
                .map(|_| ())
                .map_err(|e| e.to_string()),
            FormatKind::Kwaj => kwaj::parse(&self.data)
                .map(|_| ())
                .map_err(|e| e.to_string()),
            FormatKind::Szdd => szdd::parse(&self.data)
                .map(|_| ())
                .map_err(|e| e.to_string()),
            FormatKind::Oab => Ok(()),
            FormatKind::InstallShield => installshield::parse_header_data(&self.data, None)
                .map(|_| ())
                .map_err(|e| e.to_string()),
            _ => Ok(()),
        };
        if let Err(error) = result {
            report
                .errors
                .push(format!("Structure validation failed: {error}"));
        }
    }

    fn validate_decompression(&self, report: &mut ValidationReport) {
        let Some(format) = report.format else {
            return;
        };
        let mut names: Vec<String> = Vec::new();
        match format {
            FormatKind::Cab => {
                if let Ok(cabinet) = Cabinet::parse(self.data.clone()) {
                    for (index, file) in cabinet.files.iter().enumerate() {
                        names.push(file.name.clone());
                        match cabinet.extract_file(index) {
                            Ok(data) => {
                                if data.len() != file.size as usize {
                                    report
                                        .warnings
                                        .push(format!("File size mismatch: {}", file.name));
                                }
                            }
                            Err(error) => report
                                .errors
                                .push(format!("Failed to decompress {}: {error}", file.name)),
                        }
                    }
                    if report.errors.is_empty() {
                        report.warnings.push(format!(
                            "All {} files decompressed successfully",
                            names.len()
                        ));
                    }
                }
            }
            FormatKind::Chm => {
                if let Ok(chm) = Chm::parse(self.data.clone()) {
                    names = chm.files.iter().map(|f| f.filename.clone()).collect();
                    if let Err(error) = chm.extract_all() {
                        report
                            .errors
                            .push(format!("Failed to decompress CHM: {error}"));
                    }
                }
            }
            FormatKind::Lit => {
                if let Ok(lit) = Lit::parse(self.data.clone()) {
                    names = lit
                        .list_files(false)
                        .into_iter()
                        .map(|f| f.internal_name)
                        .collect();
                    for name in &names {
                        if let Err(error) = lit.extract_file(name) {
                            if !matches!(error, crate::format_support::Error::Unsupported { .. }) {
                                report
                                    .errors
                                    .push(format!("Failed to decompress {name}: {error}"));
                            }
                        }
                    }
                }
            }
            FormatKind::Hlp => {
                if let Ok(crate::hlp::Hlp::WinHelp(winhelp)) = Hlp::parse(self.data.clone()) {
                    names = winhelp
                        .internal_files
                        .iter()
                        .map(|f| f.filename.clone())
                        .collect();
                    for name in &names {
                        if winhelp.extract_file(name).is_none() {
                            report.errors.push(format!("Failed to decompress {name}"));
                        }
                    }
                }
            }
            FormatKind::Kwaj => match kwaj::decompress(&self.data) {
                Ok((header, _)) => {
                    if let Some(name) = header.filename {
                        names.push(name);
                    }
                }
                Err(error) => report
                    .errors
                    .push(format!("Failed to decompress KWAJ: {error}")),
            },
            FormatKind::Szdd => {
                if let Err(error) = szdd::decompress(&self.data) {
                    report
                        .errors
                        .push(format!("Failed to decompress SZDD: {error}"));
                }
            }
            FormatKind::Oab => {
                if let Err(error) = oab::decompress_full(&self.data) {
                    report
                        .errors
                        .push(format!("Failed to decompress OAB: {error}"));
                }
            }
            FormatKind::InstallShield => {}
            _ => {}
        }
        for name in names {
            if name.contains("..") || name.starts_with('/') {
                report
                    .warnings
                    .push(format!("Suspicious path detected: {name}"));
            }
            if name.len() > 255 {
                report.warnings.push(format!(
                    "Unusually long filename: {}...",
                    &name[..50.min(name.len())]
                ));
            }
        }
    }
}
