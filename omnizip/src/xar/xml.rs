//! Minimal XML event reader/writer used for the XAR table of contents.
//!
//! XAR TOCs are a small, fixed XML vocabulary, so the crate carries its
//! own zero-dependency scanner instead of pulling in an XML crate. This
//! keeps the crate's dependency closure at the declared Rust 1.75 MSRV.

use std::fmt;

/// XML syntax error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum XmlError {
    UnexpectedEof,
    UnexpectedClose(String),
    MismatchedTag { expected: String, found: String },
    InvalidUtf8,
    Malformed(&'static str),
}

impl fmt::Display for XmlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnexpectedEof => write!(f, "unexpected end of XML"),
            Self::UnexpectedClose(tag) => write!(f, "unexpected closing tag </{tag}>"),
            Self::MismatchedTag { expected, found } => {
                write!(
                    f,
                    "mismatched closing tag: expected </{expected}>, found </{found}>"
                )
            }
            Self::InvalidUtf8 => write!(f, "invalid UTF-8 in XML"),
            Self::Malformed(reason) => write!(f, "malformed XML: {reason}"),
        }
    }
}

impl std::error::Error for XmlError {}

/// One XML event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// `<name attr="value">`
    Start {
        name: String,
        attrs: Vec<(String, String)>,
    },
    /// `<name attr="value"/>`
    Empty {
        name: String,
        attrs: Vec<(String, String)>,
    },
    /// `</name>`
    End { name: String },
    /// Trimmed text content (entity-decoded).
    Text(String),
    /// End of input.
    Eof,
}

/// Streaming reader over an XML byte slice.
pub struct Reader<'a> {
    input: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    /// Construct a reader over `xml`.
    #[must_use]
    pub fn from_reader(xml: &'a [u8]) -> Self {
        Self { input: xml, pos: 0 }
    }

    /// Read the next event.
    ///
    /// # Errors
    ///
    /// Returns [`XmlError`] on malformed XML or invalid UTF-8.
    pub fn read_event(&mut self) -> Result<Event, XmlError> {
        loop {
            if self.pos >= self.input.len() {
                return Ok(Event::Eof);
            }
            if self.input[self.pos] != b'<' {
                let start = self.pos;
                while self.pos < self.input.len() && self.input[self.pos] != b'<' {
                    self.pos += 1;
                }
                let raw = std::str::from_utf8(&self.input[start..self.pos])
                    .map_err(|_| XmlError::InvalidUtf8)?;
                let text = unescape(raw)?.trim().to_string();
                if text.is_empty() {
                    continue;
                }
                return Ok(Event::Text(text));
            }

            // Comment.
            if self.input[self.pos..].starts_with(b"<!--") {
                let rest = &self.input[self.pos + 4..];
                let end = find(rest, b"-->").ok_or(XmlError::UnexpectedEof)?;
                self.pos += 4 + end + 3;
                continue;
            }
            // Processing instruction / XML declaration.
            if self.input[self.pos..].starts_with(b"<?") {
                let rest = &self.input[self.pos + 2..];
                let end = find(rest, b"?>").ok_or(XmlError::UnexpectedEof)?;
                self.pos += 2 + end + 2;
                continue;
            }
            // CDATA section.
            if self.input[self.pos..].starts_with(b"<![CDATA[") {
                let rest = &self.input[self.pos + 9..];
                let end = find(rest, b"]]>").ok_or(XmlError::UnexpectedEof)?;
                let raw = std::str::from_utf8(&rest[..end]).map_err(|_| XmlError::InvalidUtf8)?;
                self.pos += 9 + end + 3;
                let text = raw.trim().to_string();
                if text.is_empty() {
                    continue;
                }
                return Ok(Event::Text(text));
            }
            // DOCTYPE or other declaration.
            if self.input[self.pos..].starts_with(b"<!") {
                let rest = &self.input[self.pos + 2..];
                let end = find(rest, b">").ok_or(XmlError::UnexpectedEof)?;
                self.pos += 2 + end + 1;
                continue;
            }
            // Closing tag.
            if self.input[self.pos..].starts_with(b"</") {
                self.pos += 2;
                let name = self.read_name()?;
                self.skip_ws();
                if self.input.get(self.pos) != Some(&b'>') {
                    return Err(XmlError::Malformed("expected '>' in closing tag"));
                }
                self.pos += 1;
                return Ok(Event::End { name });
            }
            // Start / empty tag.
            self.pos += 1;
            let name = self.read_name()?;
            let mut attrs = Vec::new();
            loop {
                self.skip_ws();
                match self.input.get(self.pos) {
                    None => return Err(XmlError::UnexpectedEof),
                    Some(b'>') => {
                        self.pos += 1;
                        return Ok(Event::Start { name, attrs });
                    }
                    Some(b'/') => {
                        if self.input.get(self.pos + 1) != Some(&b'>') {
                            return Err(XmlError::Malformed("expected '/>'"));
                        }
                        self.pos += 2;
                        return Ok(Event::Empty { name, attrs });
                    }
                    Some(_) => {
                        let key = self.read_name()?;
                        self.skip_ws();
                        if self.input.get(self.pos) != Some(&b'=') {
                            return Err(XmlError::Malformed("expected '=' after attribute name"));
                        }
                        self.pos += 1;
                        self.skip_ws();
                        let quote = match self.input.get(self.pos) {
                            Some(q @ (b'"' | b'\'')) => *q,
                            _ => {
                                return Err(XmlError::Malformed("expected quoted attribute value"))
                            }
                        };
                        self.pos += 1;
                        let start = self.pos;
                        while self.pos < self.input.len() && self.input[self.pos] != quote {
                            self.pos += 1;
                        }
                        if self.pos >= self.input.len() {
                            return Err(XmlError::UnexpectedEof);
                        }
                        let raw = std::str::from_utf8(&self.input[start..self.pos])
                            .map_err(|_| XmlError::InvalidUtf8)?;
                        let value = unescape(raw)?;
                        self.pos += 1;
                        attrs.push((key, value));
                    }
                }
            }
        }
    }

    fn skip_ws(&mut self) {
        while matches!(self.input.get(self.pos), Some(b' ' | b'\t' | b'\r' | b'\n')) {
            self.pos += 1;
        }
    }

    fn read_name(&mut self) -> Result<String, XmlError> {
        let start = self.pos;
        while let Some(&b) = self.input.get(self.pos) {
            if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b':' | b'.') {
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.pos == start {
            return Err(XmlError::Malformed("expected element or attribute name"));
        }
        std::str::from_utf8(&self.input[start..self.pos])
            .map(str::to_owned)
            .map_err(|_| XmlError::InvalidUtf8)
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// Decode the five predefined entities and numeric character references.
fn unescape(s: &str) -> Result<String, XmlError> {
    if !s.contains('&') {
        return Ok(s.to_owned());
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        let tail = &rest[i + 1..];
        let Some(semi) = tail.find(';') else {
            return Err(XmlError::Malformed("unterminated entity"));
        };
        let ent = &tail[..semi];
        match ent {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            _ if ent.starts_with('#') => {
                let code =
                    if let Some(hex) = ent.strip_prefix("#x").or_else(|| ent.strip_prefix("#X")) {
                        u32::from_str_radix(hex, 16)
                    } else {
                        ent[1..].parse::<u32>()
                    }
                    .map_err(|_| XmlError::Malformed("bad character reference"))?;
                out.push(char::from_u32(code).ok_or(XmlError::Malformed("invalid code point"))?);
            }
            _ => return Err(XmlError::Malformed("unknown entity")),
        }
        rest = &tail[semi + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

fn escape(s: &str, out: &mut Vec<u8>) {
    for &b in s.as_bytes() {
        match b {
            b'&' => out.extend_from_slice(b"&amp;"),
            b'<' => out.extend_from_slice(b"&lt;"),
            b'>' => out.extend_from_slice(b"&gt;"),
            b'\'' => out.extend_from_slice(b"&apos;"),
            b'"' => out.extend_from_slice(b"&quot;"),
            _ => out.push(b),
        }
    }
}

/// Small XML writer matching the deterministic layout the old
/// quick-xml writer emitted for the TOC event sequence.
pub struct Writer {
    buf: Vec<u8>,
    indent_len: usize,
    should_line_break: bool,
}

impl Writer {
    /// Start an empty writer (raw text is emitted through [`Self::raw`]).
    #[must_use]
    pub fn new() -> Self {
        Self {
            buf: Vec::new(),
            indent_len: 0,
            should_line_break: false,
        }
    }

    fn line_break(&mut self) {
        if self.should_line_break {
            self.buf.push(b'\n');
            for _ in 0..self.indent_len {
                self.buf.push(b' ');
            }
        }
    }

    fn attrs(&mut self, attrs: &[(&str, &str)]) {
        for (key, value) in attrs {
            self.buf.push(b' ');
            self.buf.extend_from_slice(key.as_bytes());
            self.buf.extend_from_slice(b"=\"");
            escape(value, &mut self.buf);
            self.buf.push(b'"');
        }
    }

    /// Raw (unescaped) text; equivalent to a verbatim text event.
    pub fn raw(&mut self, text: &str) {
        self.buf.extend_from_slice(text.as_bytes());
        self.should_line_break = false;
    }

    /// `<tag attrs...>` (increases depth).
    pub fn start(&mut self, tag: &str, attrs: &[(&str, &str)]) {
        self.line_break();
        self.buf.push(b'<');
        self.buf.extend_from_slice(tag.as_bytes());
        self.attrs(attrs);
        self.buf.push(b'>');
        self.indent_len += 2;
        self.should_line_break = true;
    }

    /// `<tag attrs.../>`
    pub fn empty(&mut self, tag: &str, attrs: &[(&str, &str)]) {
        self.line_break();
        self.buf.push(b'<');
        self.buf.extend_from_slice(tag.as_bytes());
        self.attrs(attrs);
        self.buf.extend_from_slice(b"/>");
        self.should_line_break = true;
    }

    /// `</tag>` (decreases depth).
    pub fn end(&mut self, tag: &str) {
        self.indent_len = self.indent_len.saturating_sub(2);
        self.line_break();
        self.buf.extend_from_slice(b"</");
        self.buf.extend_from_slice(tag.as_bytes());
        self.buf.push(b'>');
        self.should_line_break = true;
    }

    /// Escaped text content (no indentation, like a text event).
    pub fn text(&mut self, text: &str) {
        escape(text, &mut self.buf);
        self.should_line_break = false;
    }

    /// `<tag>text</tag>` with XML-escaped text.
    pub fn field(&mut self, tag: &str, text: &str) {
        self.start(tag, &[]);
        self.text(text);
        self.end(tag);
    }

    /// Finish and return the XML bytes.
    #[must_use]
    pub fn finish(self) -> Vec<u8> {
        self.buf
    }
}

impl Default for Writer {
    fn default() -> Self {
        Self::new()
    }
}
