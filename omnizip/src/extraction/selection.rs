//! File selection over an extracted tree (Ruby `Nested::Selection`):
//! explicit relative paths or a glob filter, matched against the
//! archive-relative paths produced by the walker.

use crate::extraction::error::{Error, Result};
use crate::extraction::walker::{extract_recursive, ExtractedFile};

/// Select files by exact relative path, in the order requested.
///
/// # Errors
///
/// [`Error::FileNotFound`] when any requested path is absent.
pub fn select_files(files: &[ExtractedFile], names: &[String]) -> Result<Vec<ExtractedFile>> {
    names
        .iter()
        .map(|name| {
            files
                .iter()
                .find(|f| f.path == *name)
                .cloned()
                .ok_or_else(|| Error::FileNotFound { name: name.clone() })
        })
        .collect()
}

/// Select files whose archive-relative path matches a glob pattern.
/// `*` matches across `/` (Ruby `File.fnmatch?` default flags).
///
/// # Errors
///
/// [`Error::FilterNotFound`] when nothing matches.
pub fn select_filter(files: &[ExtractedFile], pattern: &str) -> Result<Vec<ExtractedFile>> {
    let matched: Vec<ExtractedFile> = files
        .iter()
        .filter(|f| fnmatch(pattern, &f.path))
        .cloned()
        .collect();
    if matched.is_empty() {
        Err(Error::FilterNotFound {
            pattern: pattern.to_string(),
        })
    } else {
        Ok(matched)
    }
}

/// Recursively extract and then apply the same selection rules as the
/// Ruby `Archive#files` / `Archive#extract`: an explicit file list wins
/// over a filter, and both force recursion.
///
/// # Errors
///
/// Propagates extraction and selection errors.
pub fn extract_selected(
    data: &[u8],
    source_name: &str,
    names: Option<&[String]>,
    filter: Option<&str>,
) -> Result<Vec<ExtractedFile>> {
    let all = extract_recursive(data, source_name)?;
    if let Some(names) = names {
        if !names.is_empty() {
            return select_files(&all, names);
        }
    }
    if let Some(pattern) = filter {
        return select_filter(&all, pattern);
    }
    Ok(all)
}

/// Glob matching with Ruby `File.fnmatch?` default semantics: `*`
/// matches any sequence (including `/`), `?` any single character,
/// `[...]` a character class (`!` / `^` negates), and `\` escapes.
#[must_use]
pub fn fnmatch(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    match_here(&p, &t)
}

fn match_here(p: &[char], t: &[char]) -> bool {
    if p.is_empty() {
        return t.is_empty();
    }
    match p[0] {
        '*' => {
            let mut rest = &p[1..];
            while rest.first() == Some(&'*') {
                rest = &rest[1..];
            }
            (0..=t.len()).any(|i| match_here(rest, &t[i..]))
        }
        '?' => !t.is_empty() && match_here(&p[1..], &t[1..]),
        '[' => {
            if t.is_empty() {
                return false;
            }
            let mut i = 1usize;
            let mut negate = false;
            if i < p.len() && (p[i] == '!' || p[i] == '^') {
                negate = true;
                i += 1;
            }
            let mut matched = false;
            let mut first = true;
            let mut closed = false;
            while i < p.len() {
                if p[i] == ']' && !first {
                    closed = true;
                    i += 1;
                    break;
                }
                first = false;
                if i + 2 < p.len() && p[i + 1] == '-' && p[i + 2] != ']' {
                    if t[0] >= p[i] && t[0] <= p[i + 2] {
                        matched = true;
                    }
                    i += 3;
                } else {
                    if p[i] == t[0] {
                        matched = true;
                    }
                    i += 1;
                }
            }
            if !closed {
                return t[0] == '[' && match_here(&p[1..], &t[1..]);
            }
            matched != negate && match_here(&p[i..], &t[1..])
        }
        '\\' => {
            if p.len() == 1 {
                !t.is_empty() && t[0] == '\\' && match_here(&[], &t[1..])
            } else {
                !t.is_empty() && t[0] == p[1] && match_here(&p[2..], &t[1..])
            }
        }
        c => !t.is_empty() && t[0] == c && match_here(&p[1..], &t[1..]),
    }
}
