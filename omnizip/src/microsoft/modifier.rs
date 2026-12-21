//! Archive modification (add/update/remove/rename files), ported from
//! `omnizip/microsoft/modifier.rb` for CAB archives.

use crate::microsoft::cab::writer::{CabWriter, WriterCompression, WriterFile};
use crate::microsoft::Cabinet;

/// One pending modification.
#[derive(Debug, Clone)]
pub enum Modification {
    Add { name: String, data: Vec<u8> },
    Update { name: String, data: Vec<u8> },
    Remove { name: String },
    Rename { old_name: String, new_name: String },
}

/// Result of saving modifications.
#[derive(Debug)]
pub struct ModifyReport {
    pub success: bool,
    pub output: Vec<u8>,
    pub added: usize,
    pub updated: usize,
    pub removed: usize,
    pub renamed: usize,
    pub error: Option<String>,
}

impl ModifyReport {
    /// Human-readable summary mirroring the Ruby report.
    #[must_use]
    pub fn summary(&self) -> String {
        if self.success {
            format!(
                "Modified {} items: +{} ~{} -{} ->{}",
                self.added + self.updated + self.removed + self.renamed,
                self.added,
                self.updated,
                self.removed,
                self.renamed
            )
        } else {
            format!(
                "Modification failed: {}",
                self.error.as_deref().unwrap_or("unknown error")
            )
        }
    }
}

/// Queues modifications against a CAB archive and rebuilds it.
pub struct Modifier {
    source: Vec<u8>,
    modifications: Vec<Modification>,
}

impl Modifier {
    /// Create a modifier over the given CAB bytes.
    #[must_use]
    pub fn new(source: Vec<u8>) -> Self {
        Self {
            source,
            modifications: Vec::new(),
        }
    }

    /// Queue adding or replacing a file.
    pub fn add_file(&mut self, name: impl Into<String>, data: impl Into<Vec<u8>>) -> &mut Self {
        self.modifications.push(Modification::Add {
            name: name.into(),
            data: data.into(),
        });
        self
    }

    /// Queue updating an existing file.
    pub fn update_file(&mut self, name: impl Into<String>, data: impl Into<Vec<u8>>) -> &mut Self {
        self.modifications.push(Modification::Update {
            name: name.into(),
            data: data.into(),
        });
        self
    }

    /// Queue removing a file.
    pub fn remove_file(&mut self, name: impl Into<String>) -> &mut Self {
        self.modifications
            .push(Modification::Remove { name: name.into() });
        self
    }

    /// Queue renaming a file.
    pub fn rename_file(
        &mut self,
        old_name: impl Into<String>,
        new_name: impl Into<String>,
    ) -> &mut Self {
        self.modifications.push(Modification::Rename {
            old_name: old_name.into(),
            new_name: new_name.into(),
        });
        self
    }

    /// Preview queued modifications.
    #[must_use]
    pub fn preview(&self) -> Vec<String> {
        self.modifications
            .iter()
            .map(|m| match m {
                Modification::Add { name, data } => format!("ADD {name} ({} bytes)", data.len()),
                Modification::Update { name, data } => {
                    format!("UPDATE {name} ({} bytes)", data.len())
                }
                Modification::Remove { name } => format!("REMOVE {name}"),
                Modification::Rename { old_name, new_name } => {
                    format!("RENAME {old_name} -> {new_name}")
                }
            })
            .collect()
    }

    /// Apply the modifications and rebuild the CAB (MSZIP compressed).
    ///
    /// Errors are reported in [`ModifyReport::error`] with
    /// `success == false`, mirroring the Ruby `save`.
    #[must_use]
    pub fn save(&self) -> ModifyReport {
        let mut report = ModifyReport {
            success: false,
            output: Vec::new(),
            added: 0,
            updated: 0,
            removed: 0,
            renamed: 0,
            error: None,
        };
        let cabinet = match Cabinet::parse(self.source.clone()) {
            Ok(cabinet) => cabinet,
            Err(error) => {
                report.error = Some(error.to_string());
                return report;
            }
        };
        let extracted = match cabinet.extract_all() {
            Ok(files) => files,
            Err(error) => {
                report.error = Some(error.to_string());
                return report;
            }
        };
        let mut contents: Vec<Vec<u8>> = vec![Vec::new(); cabinet.files.len()];
        for (index, data) in extracted {
            if let Some(slot) = contents.get_mut(index) {
                *slot = data;
            }
        }
        let mut files: Vec<WriterFile> = cabinet
            .files
            .iter()
            .zip(contents)
            .map(|(file, data)| WriterFile {
                name: file.name.clone(),
                data,
                attributes: file.attributes,
                date: file.date,
                time: file.time,
            })
            .collect();

        for modification in &self.modifications {
            match modification {
                Modification::Add { name, data } => {
                    if let Some(existing) = files.iter_mut().find(|f| f.name == *name) {
                        existing.data = data.clone();
                    } else {
                        files.push(WriterFile {
                            name: name.clone(),
                            data: data.clone(),
                            attributes: 0x20,
                            date: 0,
                            time: 0,
                        });
                    }
                    report.added += 1;
                }
                Modification::Update { name, data } => {
                    if let Some(existing) = files.iter_mut().find(|f| f.name == *name) {
                        existing.data = data.clone();
                    }
                    report.updated += 1;
                }
                Modification::Remove { name } => {
                    files.retain(|f| f.name != *name);
                    report.removed += 1;
                }
                Modification::Rename { old_name, new_name } => {
                    if let Some(index) = files.iter().position(|f| f.name == *old_name) {
                        let mut file = files.remove(index);
                        file.name = new_name.clone();
                        files.push(file);
                    }
                    report.renamed += 1;
                }
            }
        }

        let mut writer = CabWriter::new();
        writer.set_compression(WriterCompression::MsZip);
        for file in files {
            writer.add_file_with_metadata(
                file.name,
                file.data,
                file.attributes,
                file.date,
                file.time,
            );
        }
        match writer.build() {
            Ok(output) => {
                report.output = output;
                report.success = true;
                report
            }
            Err(error) => {
                report.error = Some(error.to_string());
                report
            }
        }
    }
}
