//! XAR table of contents — event parsing (events → entries, with
//! nesting resolved through the open-element stack) and the
//! constrained writer (fixed element order → byte-deterministic
//! XML). Port of the Ruby `toc.rb` shape.
#![forbid(unsafe_code)]

use super::xml::{self, Event, Reader, Writer};
use crate::xar::ENCODING_NONE;

/// One TOC file entry.
#[derive(Clone, Debug, Default)]
pub struct TocEntry {
    pub id: u64,
    /// Full path (nested `<file>` names joined with `/`).
    pub name: String,
    /// "file" | "directory" | "symlink" | "hardlink" | "device" | "fifo".
    pub kind: String,
    pub mode: Option<u32>,
    pub uid: Option<u64>,
    pub gid: Option<u64>,
    pub size: Option<u64>,
    pub mtime: Option<f64>,
    /// Heap placement.
    pub data: Option<TocData>,
    /// (link type, target).
    pub link: Option<(String, String)>,
}

/// Heap data descriptor.
#[derive(Clone, Debug, Default)]
pub struct TocData {
    pub offset: u64,
    pub length: u64,
    pub size: u64,
    pub encoding: String,
    pub archived_checksum: Option<String>,
    pub extracted_checksum: Option<String>,
}

/// The whole TOC.
#[derive(Clone, Debug, Default)]
pub struct Toc {
    pub creation_time: f64,
    /// (style, offset, size) of the TOC checksum stored after the
    /// compressed TOC.
    pub checksum: (String, u64, u64),
    pub entries: Vec<TocEntry>,
}

#[derive(Default)]
struct Frame {
    element: String,
    /// Enclosing file-entry name (for path building).
    file_name: Option<String>,
    /// `<link type=…>` captured on the start event.
    link_type: Option<String>,
    /// A `<file>` under construction in this frame.
    entry: Option<TocEntry>,
    /// Where this directory should insert (before its first child,
    /// which closes earlier in depth-first XML order).
    insert_at: Option<usize>,
}

/// Parse TOC XML (already decompressed) into entries with full paths.
///
/// # Errors
///
/// XML structure errors via [`xml::XmlError`].
pub fn parse_toc(xml: &[u8]) -> Result<Toc, xml::XmlError> {
    let mut reader = Reader::from_reader(xml);

    let mut toc = Toc::default();
    let mut stack: Vec<Frame> = Vec::new();
    let mut in_file = false;

    loop {
        let event = reader.read_event()?;
        match event {
            Event::Start { name, attrs } => match name.as_str() {
                "toc" => {}
                "file" => {
                    let frame = Frame {
                        element: name,
                        entry: Some(TocEntry {
                            id: attr_u64(&attrs, "id").unwrap_or(0),
                            ..TocEntry::default()
                        }),
                        ..Frame::default()
                    };
                    stack.push(frame);
                    in_file = true;
                }
                "checksum" if !in_file => {
                    toc.checksum.0 = attr(&attrs, "style").unwrap_or_else(|| "sha1".into());
                    stack.push(Frame {
                        element: name,
                        ..Frame::default()
                    });
                }
                "link" => stack.push(Frame {
                    element: name,
                    link_type: attr(&attrs, "type"),
                    ..Frame::default()
                }),
                _ => stack.push(Frame {
                    element: name,
                    ..Frame::default()
                }),
            },
            Event::Empty { name, attrs } => {
                if name == "encoding" {
                    let style = attr(&attrs, "style").unwrap_or_else(|| ENCODING_NONE.into());
                    if let Some(entry) = stack.iter_mut().rev().find_map(|x| x.entry.as_mut()) {
                        let data = entry.data.get_or_insert_with(TocData::default);
                        data.encoding = style;
                    }
                }
            }
            Event::Text(text) => {
                let element = match stack.last() {
                    Some(f) => f.element.clone(),
                    None => continue,
                };
                let in_data = stack.iter().any(|f| f.element == "data");
                let in_file = stack.iter().any(|f| f.entry.is_some());
                match element.as_str() {
                    "creation-time" => toc.creation_time = text.parse().unwrap_or(0.0),
                    "name" if in_file => {
                        assign(&mut stack, |entry| entry.name.clone_from(&text));
                        if let Some(f) = stack.iter_mut().rev().find(|x| x.entry.is_some()) {
                            f.file_name = Some(text.clone());
                        }
                    }
                    "type" => assign(&mut stack, |entry| entry.kind = text.clone()),
                    "mode" => assign(&mut stack, |entry| {
                        entry.mode = parse_mode(&text);
                    }),
                    "uid" => assign(&mut stack, |entry| entry.uid = text.parse().ok()),
                    "gid" => assign(&mut stack, |entry| entry.gid = text.parse().ok()),
                    "mtime" => assign(&mut stack, |entry| entry.mtime = text.parse().ok()),
                    "size" if in_data => {
                        assign_data(&mut stack, |d| d.size = text.parse().unwrap_or(0))
                    }
                    "size" if in_file => assign(&mut stack, |entry| entry.size = text.parse().ok()),
                    "offset" if in_data => {
                        assign_data(&mut stack, |d| d.offset = text.parse().unwrap_or(0))
                    }
                    "length" if in_data => {
                        assign_data(&mut stack, |d| d.length = text.parse().unwrap_or(0))
                    }
                    "offset" => toc.checksum.1 = text.parse().unwrap_or(0),
                    "size" => toc.checksum.2 = text.parse().unwrap_or(0),
                    "archived-checksum" => {
                        assign_data(&mut stack, |d| d.archived_checksum = Some(text.clone()))
                    }
                    "extracted-checksum" => {
                        assign_data(&mut stack, |d| d.extracted_checksum = Some(text.clone()))
                    }
                    "link" => {
                        let link_type = stack
                            .iter()
                            .rev()
                            .find(|f| f.element == "link")
                            .and_then(|f| f.link_type.clone())
                            .unwrap_or_else(|| "symbolic".into());
                        assign(&mut stack, |entry| {
                            entry.link = Some((link_type.clone(), text.clone()));
                        });
                    }
                    _ => {}
                }
            }
            Event::End { .. } => {
                if let Some(frame) = stack.pop() {
                    if frame.element == "file" {
                        if let Some(mut entry) = frame.entry {
                            // Full path = enclosing file names + own.
                            let prefix: Vec<&str> = stack
                                .iter()
                                .filter_map(|f| f.file_name.as_deref())
                                .collect();
                            let mut full = prefix.join("/");
                            if !full.is_empty() {
                                full.push('/');
                            }
                            full.push_str(&entry.name);
                            entry.name = full;
                            let at = frame.insert_at.unwrap_or(toc.entries.len());
                            toc.entries.insert(at, entry);
                            // Tell the nearest enclosing file frame
                            // where it must insert (before this entry).
                            if let Some(parent) = stack.iter_mut().rev().find(|f| f.entry.is_some())
                            {
                                parent.insert_at.get_or_insert(at);
                            }
                        }
                    }
                }
            }
            Event::Eof => break,
        }
    }
    Ok(toc)
}

/// Apply to the nearest enclosing frame's file entry (inner element
/// frames like `<name>` do not hold the entry themselves).
fn assign<F: FnOnce(&mut TocEntry)>(stack: &mut [Frame], f: F) {
    if let Some(entry) = stack.iter_mut().rev().find_map(|x| x.entry.as_mut()) {
        f(entry);
    }
}

fn assign_data<F: FnOnce(&mut TocData)>(stack: &mut [Frame], f: F) {
    if let Some(entry) = stack.iter_mut().rev().find_map(|x| x.entry.as_mut()) {
        let data = entry.data.get_or_insert_with(TocData::default);
        f(data);
    }
}

fn parse_mode(text: &str) -> Option<u32> {
    // Modes are written as decimal-looking octal ("0755" / "493").
    if let Ok(v) = u32::from_str_radix(text.trim(), 8) {
        return Some(v);
    }
    text.parse().ok()
}

fn attr(attrs: &[(String, String)], key: &str) -> Option<String> {
    attrs.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
}

fn attr_u64(attrs: &[(String, String)], key: &str) -> Option<u64> {
    attr(attrs, key).and_then(|v| v.parse().ok())
}

/// Serialize the TOC deterministically: XML decl, `<xar><toc>`,
/// creation-time, checksum, then files in insertion order with a
/// fixed child-element order. `creation_time` and per-entry mtimes
/// come from the caller's fixed options.
///
/// # Errors
///
/// Never fails in practice; the result type mirrors the reader API.
pub fn write_toc(toc: &Toc) -> Result<Vec<u8>, xml::XmlError> {
    let mut w = Writer::new();
    w.raw("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    w.raw("<xar>");
    w.raw("<toc>");
    w.field("creation-time", &format!("{}", toc.creation_time));
    w.start("checksum", &[("style", toc.checksum.0.as_str())]);
    w.field("offset", &toc.checksum.1.to_string());
    w.field("size", &toc.checksum.2.to_string());
    w.end("checksum");

    // Nested emission: entries with full paths become a tree so
    // parent directories wrap their children (real XAR shape).
    let tree = build_tree(&toc.entries);
    for entry in &tree {
        write_entry(&mut w, entry);
    }
    w.end("toc");
    w.end("xar");
    let mut buf = w.finish();
    buf.push(b'\n');
    Ok(buf)
}

/// Tree node: an entry plus nested children (full-path → tree).
struct TreeNode<'a> {
    entry: &'a TocEntry,
    children: Vec<TreeNode<'a>>,
}

fn build_tree<'a>(entries: &'a [TocEntry]) -> Vec<TreeNode<'a>> {
    // Sort by path so parents precede children (BTreeMap effect).
    let mut sorted: Vec<&'a TocEntry> = entries.iter().collect();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));

    let mut roots: Vec<TreeNode<'a>> = Vec::new();
    // Stack of (depth-path, node index chain) — walk parents by prefix.
    fn insert<'a>(roots: &mut Vec<TreeNode<'a>>, entry: &'a TocEntry) {
        let parent_path = match entry.name.rfind('/') {
            Some(i) => &entry.name[..i],
            None => "",
        };
        for root in roots.iter_mut() {
            if root.entry.name == parent_path && !parent_path.is_empty() {
                insert(&mut root.children, entry);
                return;
            }
            if !parent_path.is_empty()
                && root.entry.kind == "directory"
                && parent_path.starts_with(&root.entry.name)
                && parent_path.len() > root.entry.name.len()
                && parent_path[root.entry.name.len()..].starts_with('/')
            {
                insert(&mut root.children, entry);
                return;
            }
        }
        roots.push(TreeNode {
            entry,
            children: Vec::new(),
        });
    }
    for e in sorted {
        insert(&mut roots, e);
    }
    roots
}

fn write_entry(w: &mut Writer, entry: &TreeNode<'_>) {
    let e = entry.entry;
    let id = e.id.to_string();
    w.start("file", &[("id", id.as_str())]);
    w.field("name", file_display_name(&e.name));
    w.field("type", &e.kind);
    if let Some(mode) = e.mode {
        w.field("mode", &format!("{mode:o}"));
    }
    if let Some(uid) = e.uid {
        w.field("uid", &uid.to_string());
    }
    if let Some(gid) = e.gid {
        w.field("gid", &gid.to_string());
    }
    if let Some(mtime) = e.mtime {
        w.field("mtime", &mtime.to_string());
    }
    if let Some(link) = &e.link {
        w.start("link", &[("type", link.0.as_str())]);
        w.text(&link.1);
        w.end("link");
    }
    if let Some(data) = &e.data {
        w.start("data", &[]);
        w.field("offset", &data.offset.to_string());
        w.field("length", &data.length.to_string());
        w.field("size", &data.size.to_string());
        let style = if data.encoding.is_empty() {
            ENCODING_NONE
        } else {
            data.encoding.as_str()
        };
        w.empty("encoding", &[("style", style)]);
        if let Some(c) = &data.extracted_checksum {
            w.start("extracted-checksum", &[("style", "sha1")]);
            w.text(c);
            w.end("extracted-checksum");
        }
        if let Some(c) = &data.archived_checksum {
            w.start("archived-checksum", &[("style", "sha1")]);
            w.text(c);
            w.end("archived-checksum");
        }
        w.end("data");
    }
    for child in &entry.children {
        write_entry(w, child);
    }
    w.end("file");
}

/// The `<name>` element holds the basename; nesting carries the path.
fn file_display_name(full: &str) -> &str {
    full.rsplit('/').next().unwrap_or(full)
}
