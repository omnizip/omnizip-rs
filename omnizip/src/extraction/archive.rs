//! Filesystem-facing walker: the Rust port of `Nested::Archive`
//! (`extract`, `files`, selection, and target-directory policy).

use crate::extraction::detect_bytes;
use crate::extraction::error::{Error, Result};
use crate::extraction::selection::{select_files, select_filter};
use crate::extraction::walker::{expand_recursive, extract_once, extract_recursive, ExtractedFile};
use std::path::{Path, PathBuf};

/// An archive (or plain file / directory) on disk.
#[derive(Debug, Clone)]
pub struct Archive {
    path: PathBuf,
}

impl Archive {
    /// Create a handle for `path` (no filesystem access yet).
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// The underlying path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Extract to a temporary location and return the files, after
    /// applying the same selection rules as the Ruby `Archive#files`:
    /// an explicit file list or filter forces recursion; otherwise
    /// `recursive_packages` controls nested-archive expansion.
    ///
    /// # Errors
    ///
    /// Propagates extraction and selection errors.
    pub fn files(
        &self,
        recursive_packages: bool,
        files: &[String],
        filter: Option<&str>,
    ) -> Result<Vec<ExtractedFile>> {
        let all = self.collect_all()?;
        if !files.is_empty() {
            return select_files(&all, files);
        }
        if let Some(pattern) = filter {
            return select_filter(&all, pattern);
        }
        if recursive_packages {
            return Ok(all);
        }
        self.extract_once_files()
    }

    /// Whole-archive extraction into `target` (or a default directory
    /// named after the source without its extension). The target must
    /// be an empty existing directory, or absent for the default
    /// target. Returns the target path.
    ///
    /// # Errors
    ///
    /// [`Error::TargetExists`], [`Error::TargetNotEmpty`], or
    /// extraction/IO errors.
    pub fn extract(&self, target: Option<&Path>, recursive_packages: bool) -> Result<PathBuf> {
        let basename = source_basename(&self.path);
        let default_stem = basename
            .rsplit_once('.')
            .map_or(basename.as_str(), |(stem, _)| stem)
            .to_string();
        let resolved = match target {
            Some(t) => {
                ensure_target_empty(t)?;
                t.to_path_buf()
            }
            None => {
                let t = std::env::current_dir()?.join(&default_stem);
                ensure_target_absent(&t, &default_stem)?;
                std::fs::create_dir(&t)?;
                t
            }
        };
        let files = if recursive_packages {
            self.collect_all()?
        } else {
            self.extract_once_files()?
        };
        write_tree(&resolved, &files)?;
        Ok(resolved)
    }

    /// Selection extraction: recursively extract, match `files` (or
    /// `filter`), and copy each match's basename into `target` (or the
    /// current directory). The target is created when missing; only
    /// the destination names are checked for collisions.
    ///
    /// # Errors
    ///
    /// Selection errors and [`Error::TargetExists`] on a collision.
    pub fn extract_files(
        &self,
        target: Option<&Path>,
        files: &[String],
        filter: Option<&str>,
    ) -> Result<Vec<PathBuf>> {
        let all = self.collect_all()?;
        let matched = if !files.is_empty() {
            select_files(&all, files)?
        } else if let Some(pattern) = filter {
            select_filter(&all, pattern)?
        } else {
            all
        };
        let target_dir = match target {
            Some(t) => t.to_path_buf(),
            None => std::env::current_dir()?,
        };
        std::fs::create_dir_all(&target_dir)?;
        let mut out = Vec::with_capacity(matched.len());
        for file in matched {
            let name = file
                .path
                .rsplit('/')
                .next()
                .unwrap_or(file.path.as_str())
                .to_string();
            let dest = target_dir.join(&name);
            ensure_target_absent(&dest, &name)?;
            std::fs::write(&dest, &file.content)?;
            out.push(dest);
        }
        Ok(out)
    }

    fn read_source(&self) -> Result<Vec<u8>> {
        std::fs::read(&self.path).map_err(Error::Io)
    }

    fn extract_once_files(&self) -> Result<Vec<ExtractedFile>> {
        if self.path.is_dir() {
            return Ok(collect_dir_files(&self.path));
        }
        let data = self.read_source()?;
        let name = source_basename(&self.path);
        if detect_bytes(&data).is_none() {
            return Ok(vec![ExtractedFile {
                path: name,
                content: data,
            }]);
        }
        let mut out = Vec::new();
        extract_once(&data, &name, 0, &mut out)?;
        Ok(out)
    }

    fn collect_all(&self) -> Result<Vec<ExtractedFile>> {
        if self.path.is_dir() {
            let files = collect_dir_files(&self.path);
            let policy = crate::archive_core::security::SecurityPolicy::default();
            let budget = crate::archive_core::security::ExtractionBudget::new();
            let input_bytes = files
                .iter()
                .fold(0u64, |acc, f| acc.saturating_add(f.content.len() as u64));
            budget.set_input_bytes(input_bytes);
            return expand_recursive(files, 0, &policy, &budget);
        }
        let data = self.read_source()?;
        let name = source_basename(&self.path);
        if detect_bytes(&data).is_none() {
            return Ok(vec![ExtractedFile {
                path: name,
                content: data,
            }]);
        }
        extract_recursive(&data, &name)
    }
}

fn source_basename(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("archive")
        .to_string()
}

fn collect_dir_files(root: &Path) -> Vec<ExtractedFile> {
    let mut out = Vec::new();
    let mut stack = vec![(root.to_path_buf(), String::new())];
    while let Some((dir, prefix)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut children: Vec<_> = entries.flatten().collect();
        children.sort_by_key(|e| e.file_name());
        for entry in children {
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            let rel = if prefix.is_empty() {
                name
            } else {
                format!("{prefix}/{name}")
            };
            if path.is_dir() {
                stack.push((path, rel));
            } else if path.is_file() {
                if let Ok(content) = std::fs::read(&path) {
                    out.push(ExtractedFile { path: rel, content });
                }
            }
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

fn target_kind(path: &Path) -> Option<&'static str> {
    let meta = std::fs::symlink_metadata(path).ok()?;
    let ft = meta.file_type();
    Some(if ft.is_symlink() {
        "symlink"
    } else if ft.is_dir() {
        "directory"
    } else {
        "file"
    })
}

fn ensure_target_absent(path: &Path, name: &str) -> Result<()> {
    if let Some(kind) = target_kind(path) {
        return Err(Error::TargetExists {
            kind,
            name: name.to_string(),
        });
    }
    Ok(())
}

fn ensure_target_empty(path: &Path) -> Result<()> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("target")
        .to_string();
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.is_dir() {
        return Err(Error::TargetNotEmpty { name });
    }
    let mut entries = std::fs::read_dir(path)?;
    if entries.next().is_some() {
        return Err(Error::TargetNotEmpty { name });
    }
    Ok(())
}

fn write_tree(target: &Path, files: &[ExtractedFile]) -> Result<()> {
    for file in files {
        let mut dest = target.to_path_buf();
        for component in file.path.split('/') {
            if component.is_empty() || component == "." {
                continue;
            }
            if component == ".." || component.contains(':') {
                continue;
            }
            dest.push(component);
        }
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&dest, &file.content)?;
    }
    Ok(())
}
