//! mtree parser — builds [`MtreeSpec`] from `mtree(5)` text.
#![forbid(unsafe_code)]

use super::{render_spec, unescape_mtree, MtreeEntry};
use crate::archive_core::ArchiveError;
use std::collections::BTreeMap;
use std::path::Path;

/// Maximum length of one logical (continuation-joined) line.
const MAX_LINE_LEN: usize = 1 << 20;
/// Maximum entries accepted from one manifest.
const MAX_ENTRIES: usize = 1_000_000;

/// A parsed BSD mtree manifest.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MtreeSpec {
    pub(crate) entries: Vec<MtreeEntry>,
}

impl MtreeSpec {
    /// An empty manifest.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Parse a manifest from UTF-8 mtree text.
    ///
    /// # Errors
    ///
    /// [`ArchiveError::InvalidArchive`] for invalid UTF-8, unrecognized
    /// `/` commands, malformed field tokens, invalid escapes, absolute
    /// or `..`-traversing entry paths, unterminated line continuations,
    /// oversized lines, or an empty manifest.
    pub fn from_bytes(data: &[u8]) -> Result<Self, ArchiveError> {
        if data.is_empty() {
            return Err(ArchiveError::InvalidArchive(
                "empty mtree specification".into(),
            ));
        }
        if data.contains(&0) {
            return Err(ArchiveError::InvalidArchive(
                "NUL byte in mtree specification".into(),
            ));
        }
        // Validate UTF-8 up front; escapes are decoded to bytes and
        // validated individually.
        if std::str::from_utf8(data).is_err() {
            return Err(ArchiveError::InvalidArchive(
                "mtree specification is not valid UTF-8".into(),
            ));
        }

        let lines = logical_lines(data)?;
        let mut defaults: BTreeMap<String, String> = BTreeMap::new();
        let mut entries: Vec<MtreeEntry> = Vec::new();
        // Directory stack used by relative entries (mtree's cwd rules).
        let mut current_dir: Vec<String> = Vec::new();

        for line in lines {
            let line = trim_leading_ws(&line);
            if line.is_empty() || line[0] == b'#' {
                continue;
            }
            if line[0] == b'/' {
                let tokens = split_ws(line);
                let Some(command) = tokens.first() else {
                    continue;
                };
                match *command {
                    b"/set" => {
                        for token in &tokens[1..] {
                            let (key, value) = parse_field_token(token)?;
                            defaults.insert(key, value);
                        }
                    }
                    b"/unset" => {
                        for token in &tokens[1..] {
                            if token.contains(&b'=') {
                                return Err(ArchiveError::InvalidArchive(
                                    "/unset arguments must not contain '='".into(),
                                ));
                            }
                            let name = std::str::from_utf8(token)
                                .map_err(|_| {
                                    ArchiveError::InvalidArchive(
                                        "invalid keyword name in /unset".into(),
                                    )
                                })?
                                .to_string();
                            if name == "all" {
                                defaults.clear();
                            } else {
                                defaults.remove(&name);
                            }
                        }
                    }
                    _ => {
                        return Err(ArchiveError::InvalidArchive(
                            "unrecognized mtree special command".into(),
                        ));
                    }
                }
                continue;
            }

            let tokens = split_ws(line);
            if tokens.is_empty() {
                continue;
            }
            if entries.len() >= MAX_ENTRIES {
                return Err(ArchiveError::InvalidArchive(
                    "mtree entry count exceeds limit".into(),
                ));
            }
            let raw_path = tokens[0];
            // `..` navigates to the parent directory; options are ignored.
            if raw_path == b".." {
                current_dir.pop();
                continue;
            }
            let decoded_path = decode_field(token_bytes_to_str(raw_path)?, false)?;
            if decoded_path.contains('\0') {
                return Err(ArchiveError::InvalidArchive(
                    "NUL in mtree entry path".into(),
                ));
            }
            let mut line_fields = BTreeMap::new();
            for token in &tokens[1..] {
                let (key, value) = parse_field_token(token)?;
                line_fields.insert(key, value);
            }

            let resolved = resolve_path(&decoded_path, &current_dir)?;
            let mut fields = defaults.clone();
            fields.extend(line_fields);
            let is_dir = fields.get("type").map(String::as_str) == Some("dir");
            fields
                .entry("type".to_string())
                .or_insert_with(|| "file".to_string());

            if resolved.relative && is_dir && resolved.path != "." {
                current_dir = resolved.path.split('/').map(str::to_string).collect();
            }
            entries.push(MtreeEntry {
                path: resolved.path,
                fields,
            });
        }

        if entries.is_empty() {
            return Err(ArchiveError::InvalidArchive(
                "empty mtree specification".into(),
            ));
        }
        Ok(Self { entries })
    }

    /// Open and parse an mtree manifest from disk.
    ///
    /// # Errors
    ///
    /// IO or parse errors.
    pub fn open(path: &Path) -> Result<Self, ArchiveError> {
        let data = std::fs::read(path).map_err(|e| ArchiveError::io("read", path, e))?;
        Self::from_bytes(&data)
    }

    /// Entries in manifest order.
    #[must_use]
    pub fn entries(&self) -> &[MtreeEntry] {
        &self.entries
    }

    /// Consume the manifest and return its entries.
    #[must_use]
    pub fn into_entries(self) -> Vec<MtreeEntry> {
        self.entries
    }

    /// Append an entry.
    pub fn push(&mut self, entry: MtreeEntry) {
        self.entries.push(entry);
    }

    /// Render the manifest in canonical BSD mtree form (`#mtree` header,
    /// `./`-prefixed full paths, canonical keyword order).
    #[must_use]
    pub fn to_mtree_string(&self) -> String {
        render_spec(&self.entries)
    }
}

struct ResolvedPath {
    path: String,
    relative: bool,
}

/// Resolve a decoded path against the current directory stack.
fn resolve_path(raw: &str, current_dir: &[String]) -> Result<ResolvedPath, ArchiveError> {
    if raw == "." {
        return Ok(ResolvedPath {
            path: ".".to_string(),
            relative: false,
        });
    }
    if raw == ".." {
        return Err(ArchiveError::InvalidArchive(
            "mtree entry path escapes root".into(),
        ));
    }
    if raw.contains('/') {
        if raw.starts_with('/') {
            return Err(ArchiveError::InvalidArchive(
                "absolute path in mtree entry".into(),
            ));
        }
        let mut parts: Vec<&str> = Vec::new();
        for component in raw.split('/') {
            match component {
                "" | "." => {}
                ".." => {
                    return Err(ArchiveError::InvalidArchive(
                        "path traversal component in mtree entry".into(),
                    ));
                }
                other => parts.push(other),
            }
        }
        let path = if parts.is_empty() {
            ".".to_string()
        } else {
            parts.join("/")
        };
        return Ok(ResolvedPath {
            path,
            relative: false,
        });
    }
    let mut path = current_dir.join("/");
    if !path.is_empty() {
        path.push('/');
    }
    path.push_str(raw);
    Ok(ResolvedPath {
        path,
        relative: true,
    })
}

fn trim_leading_ws(line: &[u8]) -> &[u8] {
    let mut i = 0;
    while i < line.len() && (line[i] == b' ' || line[i] == b'\t') {
        i += 1;
    }
    &line[i..]
}

fn split_ws(line: &[u8]) -> Vec<&[u8]> {
    line.split(|&b| b == b' ' || b == b'\t')
        .filter(|token| !token.is_empty())
        .collect()
}

fn token_bytes_to_str(token: &[u8]) -> Result<&str, ArchiveError> {
    std::str::from_utf8(token)
        .map_err(|_| ArchiveError::InvalidArchive("mtree token is not valid UTF-8".into()))
}

/// Decode a path or value token (octal/backslash escapes) to a String.
fn decode_field(token: &str, allow_non_utf8: bool) -> Result<String, ArchiveError> {
    let bytes = unescape_mtree(token.as_bytes())
        .map_err(|e| ArchiveError::InvalidArchive(format!("invalid mtree escape: {e}")))?;
    match String::from_utf8(bytes) {
        Ok(text) => Ok(text),
        Err(e) => {
            if allow_non_utf8 {
                Ok(String::from_utf8_lossy(e.as_bytes()).into_owned())
            } else {
                Err(ArchiveError::InvalidArchive(
                    "escaped mtree field is not valid UTF-8".into(),
                ))
            }
        }
    }
}

/// Parse one `key=value` (or bare boolean `key`) field token.
fn parse_field_token(token: &[u8]) -> Result<(String, String), ArchiveError> {
    let (key_bytes, value_bytes) = match token.iter().position(|&b| b == b'=') {
        Some(eq) => (&token[..eq], Some(&token[eq + 1..])),
        None => (token, None),
    };
    if key_bytes.is_empty() {
        return Err(ArchiveError::InvalidArchive(
            "mtree field has an empty keyword".into(),
        ));
    }
    let key = std::str::from_utf8(key_bytes)
        .map_err(|_| ArchiveError::InvalidArchive("mtree keyword is not valid UTF-8".into()))?
        .to_string();
    let value = match value_bytes {
        None => String::new(),
        Some(raw) => {
            let value = std::str::from_utf8(raw).map_err(|_| {
                ArchiveError::InvalidArchive("mtree field value is not valid UTF-8".into())
            })?;
            if super::escapes_value(&key) {
                decode_field(value, false)?
            } else {
                value.to_string()
            }
        }
    };
    // Keep field values free of raw control characters (except tab).
    if value.bytes().any(|b| (b < 0x20 && b != b'\t') || b == 0x7f) {
        return Err(ArchiveError::InvalidArchive(
            "control character in mtree field value".into(),
        ));
    }
    Ok((key, value))
}

/// Join physical lines into logical lines, honouring a trailing backslash
/// continuation on entry/set lines.
fn logical_lines(data: &[u8]) -> Result<Vec<Vec<u8>>, ArchiveError> {
    let mut out: Vec<Vec<u8>> = Vec::new();
    let mut current: Vec<u8> = Vec::new();
    let mut continuing = false;
    let mut start = 0usize;
    while start < data.len() {
        let mut end = start;
        while end < data.len() && data[end] != b'\n' {
            end += 1;
        }
        let mut line = &data[start..end];
        if line.ends_with(b"\r") {
            line = &line[..line.len() - 1];
        }
        start = if end < data.len() { end + 1 } else { data.len() };

        if !continuing {
            let trimmed = trim_leading_ws(line);
            // Comment lines are emitted verbatim (a trailing backslash in
            // a comment does not continue the line).
            if trimmed.is_empty() || trimmed[0] == b'#' {
                if current.len() + line.len() > MAX_LINE_LEN {
                    return Err(ArchiveError::InvalidArchive(
                        "mtree line exceeds length limit".into(),
                    ));
                }
                out.push(line.to_vec());
                continue;
            }
        }

        let cont = line.ends_with(b"\\");
        let piece = if cont {
            &line[..line.len() - 1]
        } else {
            line
        };
        if current.len() + piece.len() > MAX_LINE_LEN {
            return Err(ArchiveError::InvalidArchive(
                "mtree line exceeds length limit".into(),
            ));
        }
        if !current.is_empty()
            && !current
                .last()
                .is_some_and(|b| *b == b' ' || *b == b'\t')
            && !piece.first().is_some_and(|b| *b == b' ' || *b == b'\t')
        {
            current.push(b' ');
        }
        current.extend_from_slice(piece);
        if cont {
            continuing = true;
        } else {
            out.push(std::mem::take(&mut current));
            continuing = false;
        }
    }
    if continuing {
        return Err(ArchiveError::InvalidArchive(
            "unterminated mtree line continuation".into(),
        ));
    }
    if !current.is_empty() {
        out.push(current);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_set_unset_and_relative_paths() {
        let spec = MtreeSpec::from_bytes(
            b"#mtree\n\
              /set type=file uid=0 gid=0 mode=0644\n\
              . type=dir mode=0755\n\
              a.txt size=5\n\
              d type=dir mode=0755\n\
              b.txt size=3\n\
              ..\n\
              /unset mode\n\
              c.txt type=file mode=0600\n",
        )
        .unwrap();
        let names: Vec<&str> = spec.entries().iter().map(|e| e.path.as_str()).collect();
        assert_eq!(names, vec![".", "a.txt", "d", "d/b.txt", "c.txt"]);
        assert_eq!(spec.entries()[1].get("mode"), Some("0644"));
        assert_eq!(spec.entries()[1].get("uid"), Some("0"));
        assert_eq!(spec.entries()[2].get("type"), Some("dir"));
        assert_eq!(spec.entries()[3].get("type"), Some("file"));
        assert_eq!(spec.entries()[4].get("mode"), Some("0600"));
    }

    #[test]
    fn parses_full_paths_escapes_and_continuations() {
        let spec = MtreeSpec::from_bytes(
            b"#mtree\n\
              ./file\\040name type=file mode=0644 size=6 \\\n\
              time=100.0\n\
              ./link type=link link=tar\\040get\n\
              ./hash type=file sha256digest=abc\n",
        )
        .unwrap();
        assert_eq!(spec.entries()[0].path, "file name");
        assert_eq!(spec.entries()[0].get("size"), Some("6"));
        assert_eq!(spec.entries()[0].get("time"), Some("100.0"));
        assert_eq!(spec.entries()[1].get("link"), Some("tar get"));
        assert_eq!(spec.entries()[2].get("sha256digest"), Some("abc"));
    }

    #[test]
    fn round_trips_render_and_parse() {
        let input = b"#mtree\n\
                      ./a type=file mode=0644 size=3 time=7.0\n\
                      ./d type=dir mode=0755\n";
        let spec = MtreeSpec::from_bytes(input).unwrap();
        let rendered = spec.to_mtree_string();
        assert!(rendered.starts_with("#mtree\n"));
        let reparsed = MtreeSpec::from_bytes(rendered.as_bytes()).unwrap();
        assert_eq!(spec, reparsed);
    }

    #[test]
    fn rejects_malformed_specs() {
        assert!(MtreeSpec::from_bytes(b"").is_err());
        assert!(MtreeSpec::from_bytes(b"# only a comment\n").is_err());
        assert!(MtreeSpec::from_bytes(b"./a type=file\n/unknown x=1\n").is_err());
        assert!(MtreeSpec::from_bytes(b"../escape type=file\n").is_err());
        assert!(MtreeSpec::from_bytes(b"./a type=file \\").is_err());
        assert!(MtreeSpec::from_bytes(b"/unset mode=1\n").is_err());
        assert!(MtreeSpec::from_bytes(b"./a type=file\n\0").is_err());
    }
}
