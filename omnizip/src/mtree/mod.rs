//! BSD mtree manifests (`mtree(5)`): parse, verify and write.
//!
//! Supported syntax: `#mtree`/comment lines, `/set` and `/unset`
//! directives, relative and `./`-prefixed full paths, `..` directory
//! navigation markers, whitespace/octal escapes (`\040`, `\134`, …),
//! backslash line continuations, and keyword fields (`type`, `mode`,
//! `size`, `time`, `uid`, `gid`, `uname`, `gname`, `link`, digest
//! keywords, `optional`, `nochange`, …). Unknown keywords are preserved
//! through a parse/render round trip.
//!
//! [`MtreeSpec::verify`] checks entries against a filesystem root:
//! existence, type, mode (octal; symlink permissions are skipped because
//! they are platform-defined), size, symlink target, uid/gid, mtime
//! seconds, and `md5`/`sha1`/`sha256`/`sha384`/`sha512`/`cksum` digests.
//! Symbolic (non-octal) modes, `uname`/`gname` resolution and
//! `rmd160` digests are not checked (reported in the verify report's
//! `skipped` list where applicable).
//!
//! [`MtreeWriter`] implements [`ArchiveWriter`]: files become
//! `type=file` entries with `size`, `time`, `uid`, `gid`, `mode` and a
//! `sha256digest`; directories and symlinks map to `type=dir` and
//! `type=link`. Output is deterministic (`#mtree` header, canonical
//! keyword order, octal escapes).
#![forbid(unsafe_code)]

mod parse;
mod verify;
mod writer;

pub use parse::MtreeSpec;
pub use verify::{Mismatch, VerifyReport};
pub use writer::MtreeWriter;

use std::collections::BTreeMap;

/// One manifest entry with its effective keyword fields (after `/set`
/// defaults are merged).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MtreeEntry {
    /// Normalised relative path (`"."` for the root entry).
    pub path: String,
    /// Keyword/value pairs; unknown keywords are preserved.
    pub fields: BTreeMap<String, String>,
}

impl MtreeEntry {
    /// Create an entry for `path` with no fields yet.
    #[must_use]
    pub fn new(path: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            fields: BTreeMap::new(),
        }
    }

    /// Look up a keyword value.
    #[must_use]
    pub fn get(&self, key: &str) -> Option<&str> {
        self.fields.get(key).map(String::as_str)
    }

    /// Set a keyword, returning the previous value.
    pub fn set(&mut self, key: impl Into<String>, value: impl Into<String>) -> Option<String> {
        self.fields.insert(key.into(), value.into())
    }

    /// The `type` keyword (`file`, `dir`, `link`, …).
    #[must_use]
    pub fn entry_type(&self) -> Option<&str> {
        self.get("type")
    }

    /// Whether this entry is a directory.
    #[must_use]
    pub fn is_directory(&self) -> bool {
        self.entry_type() == Some("dir")
    }

    /// Whether `optional` is present (a missing path is not a mismatch).
    #[must_use]
    pub fn is_optional(&self) -> bool {
        self.fields.contains_key("optional")
    }

    /// Whether `nochange` is present (existence-only verification).
    #[must_use]
    pub fn is_nochange(&self) -> bool {
        self.fields.contains_key("nochange")
    }
}

/// Canonical keyword emission order; unknown keywords follow sorted.
pub(crate) const KEYWORD_ORDER: &[&str] = &[
    "type",
    "mode",
    "uid",
    "gid",
    "uname",
    "gname",
    "nlink",
    "size",
    "time",
    "device",
    "link",
    "contents",
    "flags",
    "inode",
    "cksum",
    "md5",
    "md5digest",
    "sha1",
    "sha1digest",
    "sha256",
    "sha256digest",
    "sha384",
    "sha384digest",
    "sha512",
    "sha512digest",
    "rmd160",
    "rmd160digest",
    "ripemd160digest",
    "optional",
    "nochange",
    "ignore",
];

/// Keywords whose values are subject to mtree escape decoding/encoding.
pub(crate) fn escapes_value(key: &str) -> bool {
    matches!(key, "link" | "contents")
}

/// Encode a string as an mtree token: keep a conservative printable
/// ASCII set, encode everything else as `\ooo` octal escapes.
pub(crate) fn escape_mtree(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for &byte in text.as_bytes() {
        let safe = byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'/' | b'.' | b'-' | b'_' | b'+' | b':' | b'@' | b',' | b'%'
            );
        if safe {
            out.push(char::from(byte));
        } else {
            out.push('\\');
            out.push(char::from(b'0' + ((byte >> 6) & 7)));
            out.push(char::from(b'0' + ((byte >> 3) & 7)));
            out.push(char::from(b'0' + (byte & 7)));
        }
    }
    out
}

/// Decode mtree backslash escapes (`\040`, `\n`, `\s`, `\\`, …) into
/// bytes. Unknown escapes keep the backslash literally.
pub(crate) fn unescape_mtree(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b != b'\\' {
            out.push(b);
            i += 1;
            continue;
        }
        if i + 1 >= bytes.len() {
            return Err("trailing backslash in escaped mtree field".into());
        }
        let next = bytes[i + 1];
        if (b'0'..=b'3').contains(&next)
            && i + 3 < bytes.len()
            && (b'0'..=b'7').contains(&bytes[i + 2])
            && (b'0'..=b'7').contains(&bytes[i + 3])
        {
            let value = ((next - b'0') << 6) | ((bytes[i + 2] - b'0') << 3) | (bytes[i + 3] - b'0');
            out.push(value);
            i += 4;
            continue;
        }
        if (b'4'..=b'7').contains(&next)
            && i + 3 < bytes.len()
            && (b'0'..=b'7').contains(&bytes[i + 2])
            && (b'0'..=b'7').contains(&bytes[i + 3])
        {
            return Err("octal escape out of byte range".into());
        }
        let decoded = match next {
            b'a' => Some(0x07),
            b'b' => Some(0x08),
            b'f' => Some(0x0c),
            b'n' => Some(b'\n'),
            b'r' => Some(b'\r'),
            b's' => Some(b' '),
            b't' => Some(b'\t'),
            b'v' => Some(0x0b),
            b'\\' => Some(b'\\'),
            _ => None,
        };
        if let Some(value) = decoded {
            out.push(value);
            i += 2;
        } else {
            out.push(b'\\');
            i += 1;
        }
    }
    Ok(out)
}

/// Render keyword fields in canonical order, escaping string values.
pub(crate) fn render_fields(fields: &BTreeMap<String, String>) -> String {
    let mut parts = Vec::with_capacity(fields.len());
    for key in KEYWORD_ORDER {
        if let Some(value) = fields.get(*key) {
            parts.push(render_field(key, value));
        }
    }
    for (key, value) in fields {
        if !KEYWORD_ORDER.contains(&key.as_str()) {
            parts.push(render_field(key, value));
        }
    }
    parts.join(" ")
}

fn render_field(key: &str, value: &str) -> String {
    if value.is_empty() {
        return key.to_string();
    }
    if escapes_value(key) {
        format!("{key}={}", escape_mtree(value))
    } else {
        format!("{key}={value}")
    }
}

/// Render one entry line (without the trailing newline).
pub(crate) fn render_entry_line(entry: &MtreeEntry) -> String {
    let path = if entry.path == "." || entry.path.is_empty() {
        ".".to_string()
    } else {
        let stripped = entry.path.strip_prefix("./").unwrap_or(&entry.path);
        format!("./{}", escape_mtree(stripped))
    };
    let fields = render_fields(&entry.fields);
    if fields.is_empty() {
        path
    } else {
        format!("{path} {fields}")
    }
}

/// Render a complete manifest (`#mtree` header + entry lines).
pub(crate) fn render_spec(entries: &[MtreeEntry]) -> String {
    let mut out = String::from("#mtree\n");
    for entry in entries {
        out.push_str(&render_entry_line(entry));
        out.push('\n');
    }
    out
}

/// Parse an octal mode value (`644`, `0644`, …).
pub(crate) fn parse_mode(value: &str) -> Option<u32> {
    if value.is_empty() || !value.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
        return None;
    }
    u32::from_str_radix(value, 8).ok()
}

/// Format seconds (and nanoseconds) as an mtree `time` value.
pub(crate) fn format_time(seconds: u64, nanos: u32) -> String {
    format!("{seconds}.{}", nanos.min(999_999_999))
}

/// Parse an mtree `time` value (`sec` or `sec.nsec`; the nsec part is an
/// integer count of nanoseconds, matching mtree's historical semantics).
pub(crate) fn parse_time(value: &str) -> Option<(i64, u32)> {
    let (sec_part, frac_part) = match value.split_once('.') {
        Some((s, f)) => (s, Some(f)),
        None => (value, None),
    };
    let seconds: i64 = sec_part.parse().ok()?;
    let nanos = match frac_part {
        Some(frac) => {
            if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let parsed: u64 = frac.parse().ok()?;
            u32::try_from(parsed.min(999_999_999)).ok()?
        }
        None => 0,
    };
    Some((seconds, nanos))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_round_trip() {
        for text in ["a b", "tab\there", "back\\slash", "hash#star*", "ümlaut"] {
            let escaped = escape_mtree(text);
            let bytes = unescape_mtree(escaped.as_bytes()).unwrap();
            assert_eq!(String::from_utf8(bytes).unwrap(), text);
        }
    }

    #[test]
    fn unescape_handles_octal_and_named_escapes() {
        assert_eq!(unescape_mtree(b"a\\040b").unwrap(), b"a b");
        assert_eq!(unescape_mtree(b"a\\nb").unwrap(), b"a\nb");
        assert_eq!(unescape_mtree(b"a\\sb").unwrap(), b"a b");
        assert_eq!(unescape_mtree(b"a\\134b").unwrap(), b"a\\b");
        assert!(unescape_mtree(b"trailing\\").is_err());
        assert!(unescape_mtree(b"\\400").is_err());
    }

    #[test]
    fn time_helpers() {
        assert_eq!(format_time(123, 0), "123.0");
        assert_eq!(parse_time("123.0"), Some((123, 0)));
        assert_eq!(parse_time("123.42"), Some((123, 42)));
        assert_eq!(parse_time("123"), Some((123, 0)));
        assert_eq!(parse_time("abc"), None);
    }
}
