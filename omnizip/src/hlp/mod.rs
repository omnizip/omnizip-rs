//! HLP (WinHelp 3.x/4.x and QuickHelp) readers, ported from
//! `lib/omnizip/formats/hlp/{parser,winhelp/parser,quickhelp/parser}.rb`.
//!
//! WinHelp files carry an internal-file directory (variable-length
//! records in 3.x, a B+ tree in 4.x) whose files are extracted as raw
//! byte ranges. QuickHelp databases carry a topic offset table, context
//! strings/map, keywords, and an optional Huffman tree.

pub mod writer;

use crate::format_support::error::{Error, Result};

/// HLP container variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HlpFormat {
    /// QuickHelp (`LN` signature).
    QuickHelp,
    /// WinHelp 3.x (`0x35F3` magic).
    WinHelp3,
    /// WinHelp 4.x (`0x5F3F` / `0x3F5F` low word).
    WinHelp4,
}

/// Detect the HLP variant from the first bytes, mirroring the Ruby
/// dispatcher (`Parser#detect_format`).
#[must_use]
pub fn detect_format(data: &[u8]) -> Option<HlpFormat> {
    if data.len() >= 2 && &data[0..2] == b"LN" {
        return Some(HlpFormat::QuickHelp);
    }
    if data.len() >= 2 {
        let magic_word = u16::from_le_bytes([data[0], data[1]]);
        if magic_word == 0x35F3 {
            return Some(HlpFormat::WinHelp3);
        }
    }
    if data.len() >= 4 {
        let magic_dword = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
        let low = magic_dword & 0xFFFF;
        if low == 0x5F3F || low == 0x3F5F {
            return Some(HlpFormat::WinHelp4);
        }
    }
    None
}

fn u16le(data: &[u8], offset: usize) -> Result<u16> {
    data.get(offset..offset + 2)
        .map(|b| u16::from_le_bytes([b[0], b[1]]))
        .ok_or(Error::UnexpectedEof { what: "HLP field" })
}

fn u32le(data: &[u8], offset: usize) -> Result<u32> {
    data.get(offset..offset + 4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .ok_or(Error::UnexpectedEof { what: "HLP field" })
}

// ---------------------------------------------------------------------------
// QuickHelp
// ---------------------------------------------------------------------------

/// One QuickHelp topic entry (offset/size into the topic-text section).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickHelpTopic {
    /// Zero-based topic index.
    pub index: usize,
    /// Byte offset of the topic text.
    pub offset: u32,
    /// Topic size derived from the next topic offset.
    pub size: u32,
}

/// Parsed QuickHelp database.
#[derive(Debug, Clone)]
pub struct QuickHelp {
    /// File version (always 2 for supported files).
    pub version: u16,
    /// Attribute flag bits.
    pub attributes: u16,
    /// Control character (usually `:`).
    pub control_character: u8,
    /// Number of topics.
    pub topic_count: u16,
    /// Number of context strings.
    pub context_count: u16,
    /// Display width.
    pub display_width: u8,
    /// Predefined context count.
    pub predefined_ctx_count: u16,
    /// Database name from the header (trailing NULs trimmed).
    pub database_name: String,
    /// Topic index offset.
    pub topic_index_offset: u32,
    /// Context strings offset.
    pub context_strings_offset: u32,
    /// Context map offset.
    pub context_map_offset: u32,
    /// Keywords offset.
    pub keywords_offset: u32,
    /// Huffman tree offset.
    pub huffman_tree_offset: u32,
    /// Topic text offset.
    pub topic_text_offset: u32,
    /// Database size from the header.
    pub database_size: u32,
    /// Topics in index order.
    pub topics: Vec<QuickHelpTopic>,
    /// Context strings.
    pub contexts: Vec<String>,
    /// Context-to-topic index map.
    pub context_map: Vec<u16>,
    /// Keywords.
    pub keywords: Vec<String>,
    /// Raw Huffman tree nodes (u16 values).
    pub huffman_tree: Vec<u16>,
    data: Vec<u8>,
}

impl QuickHelp {
    /// Parse a QuickHelp database.
    ///
    /// # Errors
    ///
    /// Returns signature/field/EOF errors for malformed input.
    pub fn parse(data: Vec<u8>) -> Result<Self> {
        if data.len() < 70 {
            return Err(Error::UnexpectedEof {
                what: "QuickHelp header",
            });
        }
        if &data[0..2] != b"LN" {
            return Err(Error::InvalidSignature {
                expected: "LN".to_string(),
                got: format!("{:02X?}", &data[0..2]),
            });
        }
        let version = u16le(&data, 2)?;
        if version != 2 {
            return Err(Error::InvalidField {
                field: "QuickHelp version",
                value: u32::from(version),
            });
        }
        let attributes = u16le(&data, 4)?;
        let control_character = data[6];
        let topic_count = u16le(&data, 8)?;
        let context_count = u16le(&data, 10)?;
        let display_width = data[12];
        let predefined_ctx_count = u16le(&data, 14)?;
        let database_name = String::from_utf8_lossy(&data[16..30])
            .trim_end_matches('\0')
            .to_string();
        let topic_index_offset = u32le(&data, 34)?;
        let context_strings_offset = u32le(&data, 38)?;
        let context_map_offset = u32le(&data, 42)?;
        let keywords_offset = u32le(&data, 46)?;
        let huffman_tree_offset = u32le(&data, 50)?;
        let topic_text_offset = u32le(&data, 54)?;
        let database_size = u32le(&data, 66)?;

        let count = usize::from(topic_count) + 1;
        let idx_off = topic_index_offset as usize;
        let idx_len = count.checked_mul(4).ok_or(Error::InvalidField {
            field: "QuickHelp topic count",
            value: u32::from(topic_count),
        })?;
        let idx_data = data
            .get(
                idx_off..idx_off.checked_add(idx_len).ok_or(Error::InvalidField {
                    field: "QuickHelp topic index",
                    value: 0,
                })?,
            )
            .ok_or(Error::UnexpectedEof {
                what: "QuickHelp topic index",
            })?;
        let offsets: Vec<u32> = (0..count)
            .map(|i| {
                u32::from_le_bytes([
                    idx_data[i * 4],
                    idx_data[i * 4 + 1],
                    idx_data[i * 4 + 2],
                    idx_data[i * 4 + 3],
                ])
            })
            .collect();

        let mut contexts = Vec::new();
        let mut context_map = Vec::new();
        if context_count != 0 {
            let cs = context_strings_offset as usize;
            let cm = context_map_offset as usize;
            let strings_size = cm.saturating_sub(cs);
            let strings_data =
                data.get(cs..cs.saturating_add(strings_size))
                    .ok_or(Error::UnexpectedEof {
                        what: "QuickHelp context strings",
                    })?;
            let mut parts: Vec<&[u8]> = strings_data.split(|&b| b == 0).collect();
            while parts.last().is_some_and(|p| p.is_empty()) {
                parts.pop();
            }
            contexts = parts
                .into_iter()
                .map(|p| String::from_utf8_lossy(p).into_owned())
                .collect();

            let map_len = usize::from(context_count) * 2;
            let map_data = data.get(cm..cm + map_len).ok_or(Error::UnexpectedEof {
                what: "QuickHelp context map",
            })?;
            context_map = (0..usize::from(context_count))
                .map(|i| u16::from_le_bytes([map_data[i * 2], map_data[i * 2 + 1]]))
                .collect();
        }

        let mut keywords = Vec::new();
        if keywords_offset > 0 {
            let next_offset = if huffman_tree_offset > 0 {
                huffman_tree_offset
            } else {
                topic_text_offset
            };
            let section_size = next_offset.saturating_sub(keywords_offset) as usize;
            if section_size > 0 {
                let start = keywords_offset as usize;
                if let Some(section) = data.get(start..start + section_size) {
                    let mut pos = 0usize;
                    while pos < section.len() {
                        let length = usize::from(section[pos]);
                        if length == 0 {
                            break;
                        }
                        pos += 1;
                        if pos + length > section.len() {
                            break;
                        }
                        keywords.push(
                            String::from_utf8_lossy(&section[pos..pos + length]).into_owned(),
                        );
                        pos += length;
                    }
                }
            }
        }

        let mut huffman_tree = Vec::new();
        if huffman_tree_offset > 0 {
            let mut pos = huffman_tree_offset as usize;
            while let Some(bytes) = data.get(pos..pos + 2) {
                let value = u16::from_le_bytes([bytes[0], bytes[1]]);
                if value == 0 {
                    break;
                }
                huffman_tree.push(value);
                pos += 2;
            }
            if !huffman_tree.is_empty() && huffman_tree.len() % 2 == 0 {
                return Err(Error::InvalidField {
                    field: "QuickHelp Huffman tree node count",
                    value: huffman_tree.len() as u32,
                });
            }
        }

        let topics = (0..usize::from(topic_count))
            .map(|i| QuickHelpTopic {
                index: i,
                offset: offsets[i],
                size: offsets[i + 1].saturating_sub(offsets[i]),
            })
            .collect();

        Ok(Self {
            version,
            attributes,
            control_character,
            topic_count,
            context_count,
            display_width,
            predefined_ctx_count,
            database_name,
            topic_index_offset,
            context_strings_offset,
            context_map_offset,
            keywords_offset,
            huffman_tree_offset,
            topic_text_offset,
            database_size,
            topics,
            contexts,
            context_map,
            keywords,
            huffman_tree,
            data,
        })
    }

    /// Parse from a borrowed slice (copies the data).
    ///
    /// # Errors
    ///
    /// Same as [`QuickHelp::parse`].
    pub fn from_bytes(data: &[u8]) -> Result<Self> {
        Self::parse(data.to_vec())
    }

    /// Raw topic-text payload for `topic` (topic offsets are relative to
    /// the topic-text section, as in the Ruby decompressor).
    #[must_use]
    pub fn topic_data(&self, topic: &QuickHelpTopic) -> &[u8] {
        let start = (self.topic_text_offset as usize).saturating_add(topic.offset as usize);
        let end = start.saturating_add(topic.size as usize);
        self.data.get(start..end).unwrap_or(&[])
    }

    /// Find a topic index by context string (case-insensitive unless the
    /// file's attributes say case-sensitive).
    #[must_use]
    pub fn topic_index_for_context(&self, context: &str) -> Option<usize> {
        let case_sensitive = self.attributes & 0x01 != 0;
        let pos = self.contexts.iter().position(|c| {
            if case_sensitive {
                c == context
            } else {
                c.eq_ignore_ascii_case(context)
            }
        })?;
        self.context_map.get(pos).map(|v| usize::from(*v))
    }

    /// Decompress the raw topic payload at `topic_index` (Huffman, then
    /// keyword/control-byte expansion), mirroring Ruby
    /// `QuickHelp::Decompressor#decompress_topic`.
    ///
    /// # Errors
    ///
    /// Out-of-range topic, malformed Huffman tree, or truncated data.
    pub fn decompress_topic(&self, topic_index: usize) -> Result<Vec<u8>> {
        let topic = self.topics.get(topic_index).ok_or(Error::OutOfRange {
            kind: "QuickHelp topic",
            index: topic_index,
            count: self.topics.len(),
        })?;
        let raw = self.topic_data(topic);
        if raw.len() < 2 {
            return Err(Error::UnexpectedEof {
                what: "QuickHelp topic length",
            });
        }
        let decompressed_length = usize::from(u16::from_le_bytes([raw[0], raw[1]]));
        let encoded = &raw[2..];
        let compact = if self.huffman_tree.is_empty() {
            encoded.to_vec()
        } else {
            quickhelp_huffman_decode(encoded, &self.huffman_tree)?
        };
        quickhelp_keyword_decode(&compact, decompressed_length, &self.keywords)
    }

    /// Decompress and parse a topic into plain text (commands filtered,
    /// lines joined with `\n`), mirroring Ruby `extract_topic_text`.
    ///
    /// # Errors
    ///
    /// Propagates [`QuickHelp::decompress_topic`] errors plus malformed
    /// line-record errors.
    pub fn extract_topic_text(&self, topic_index: usize) -> Result<String> {
        let data = self.decompress_topic(topic_index)?;
        quickhelp_parse_topic_text(&data, self.control_character)
    }
}

fn quickhelp_huffman_decode(data: &[u8], values: &[u16]) -> Result<Vec<u8>> {
    if values.is_empty() {
        return Ok(data.to_vec());
    }
    let n = values.len();
    if n % 2 == 0 {
        return Err(Error::InvalidField {
            field: "QuickHelp Huffman node count",
            value: n as u32,
        });
    }
    #[derive(Clone, Copy)]
    enum Node {
        Empty,
        Leaf(u8),
        Internal { left: usize, right: usize },
    }
    let mut nodes = vec![Node::Empty; n];
    let mut symbol_used = [false; 256];
    for (i, &value) in values.iter().enumerate() {
        if value & 0x8000 != 0 {
            let symbol = (value & 0xFF) as u8;
            if symbol_used[usize::from(symbol)] {
                return Err(Error::InvalidField {
                    field: "QuickHelp Huffman duplicate symbol",
                    value: u32::from(symbol),
                });
            }
            symbol_used[usize::from(symbol)] = true;
            nodes[i] = Node::Leaf(symbol);
        } else {
            let child0 = (value / 2) as usize;
            let child1 = i + 1;
            if child0 >= n || child1 >= n {
                return Err(Error::InvalidField {
                    field: "QuickHelp Huffman child index",
                    value: u32::from(value),
                });
            }
            if matches!(nodes[child0], Node::Internal { .. }) {
                return Err(Error::InvalidField {
                    field: "QuickHelp Huffman cycle",
                    value: u32::from(value),
                });
            }
            nodes[i] = Node::Internal {
                left: child0,
                right: child1,
            };
        }
    }
    if let Node::Leaf(symbol) = nodes[0] {
        return Ok(vec![symbol]);
    }
    let mut out = Vec::new();
    let mut byte_idx = 0usize;
    let mut bit_idx = 0u8;
    'outer: loop {
        let mut cur = 0usize;
        loop {
            match nodes[cur] {
                Node::Leaf(symbol) => {
                    out.push(symbol);
                    break;
                }
                Node::Internal { left, right } => {
                    if byte_idx >= data.len() {
                        break 'outer;
                    }
                    let bit = (data[byte_idx] >> (7 - bit_idx)) & 1;
                    bit_idx += 1;
                    if bit_idx == 8 {
                        bit_idx = 0;
                        byte_idx += 1;
                    }
                    cur = if bit == 1 { right } else { left };
                    if cur >= n {
                        return Err(Error::InvalidField {
                            field: "QuickHelp Huffman node index",
                            value: cur as u32,
                        });
                    }
                }
                Node::Empty => {
                    return Err(Error::InvalidField {
                        field: "QuickHelp Huffman node",
                        value: cur as u32,
                    });
                }
            }
        }
    }
    Ok(out)
}

fn quickhelp_keyword_decode(
    data: &[u8],
    output_length: usize,
    keywords: &[String],
) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(output_length);
    let mut pos = 0usize;
    while out.len() < output_length && pos < data.len() {
        let byte = data[pos];
        pos += 1;
        if !(0x10..=0x1A).contains(&byte) {
            out.push(byte);
        } else if byte == 0x1A {
            let escaped = *data.get(pos).ok_or(Error::UnexpectedEof {
                what: "QuickHelp escape byte",
            })?;
            pos += 1;
            out.push(escaped);
        } else if byte == 0x19 {
            let repeat_byte = *data.get(pos).ok_or(Error::UnexpectedEof {
                what: "QuickHelp byte run",
            })?;
            let repeat_count = usize::from(*data.get(pos + 1).ok_or(Error::UnexpectedEof {
                what: "QuickHelp byte run",
            })?);
            pos += 2;
            out.extend(std::iter::repeat(repeat_byte).take(repeat_count));
        } else if byte == 0x18 {
            let space_count = usize::from(*data.get(pos).ok_or(Error::UnexpectedEof {
                what: "QuickHelp space run",
            })?);
            pos += 1;
            out.extend(std::iter::repeat(b' ').take(space_count));
        } else {
            let low = *data.get(pos).ok_or(Error::UnexpectedEof {
                what: "QuickHelp dictionary index",
            })?;
            pos += 1;
            let append_space = byte & 0x04 != 0;
            let index = ((usize::from(byte & 0x03)) << 8) | usize::from(low);
            let keyword = keywords.get(index).ok_or(Error::InvalidField {
                field: "QuickHelp keyword index",
                value: index as u32,
            })?;
            out.extend_from_slice(keyword.as_bytes());
            if append_space {
                out.push(b' ');
            }
        }
    }
    out.truncate(output_length);
    Ok(out)
}

fn quickhelp_parse_topic_text(data: &[u8], control_char: u8) -> Result<String> {
    let mut lines: Vec<String> = Vec::new();
    let mut pos = 0usize;
    while pos < data.len() {
        let text_length = usize::from(data[pos]);
        pos += 1;
        if text_length < 2 {
            return Err(Error::InvalidField {
                field: "QuickHelp line length",
                value: text_length as u32,
            });
        }
        let text_bytes = text_length - 2;
        let text_slice = data
            .get(pos..pos + text_bytes)
            .ok_or(Error::UnexpectedEof {
                what: "QuickHelp topic text",
            })?;
        pos += text_bytes;
        let _newline = *data.get(pos).ok_or(Error::UnexpectedEof {
            what: "QuickHelp topic newline",
        })?;
        pos += 1;
        let attr_length = usize::from(*data.get(pos).ok_or(Error::UnexpectedEof {
            what: "QuickHelp attribute length",
        })?);
        pos += 1;
        let attr_bytes = attr_length.saturating_sub(1);
        let _ = data
            .get(pos..pos + attr_bytes)
            .ok_or(Error::UnexpectedEof {
                what: "QuickHelp line attributes",
            })?;
        pos += attr_bytes;
        if pos < data.len() && data[pos] == 0xFF {
            pos += 1;
        }
        let text = String::from_utf8_lossy(text_slice).into_owned();
        let bytes = text.as_bytes();
        if bytes.len() >= 2 && bytes[0] == control_char {
            match bytes[1] {
                b'n' | b'l' | b'z' | b'g' | b'i' | b'x' | b'u' | b'c' | b'>' | b'<' | b'r'
                | b'y' | b'p' | b'e' | b'm' => continue,
                _ => {}
            }
        }
        lines.push(text);
    }
    Ok(lines.join("\n"))
}

/// Decompress Zeck LZ77 data (WinHelp topic compression), ported from
/// `hlp/winhelp/zeck_lz77.rb`.
///
/// # Errors
///
/// `InvalidField` for references outside the 4 KiB window.
pub fn zeck_lz77_decompress(input: &[u8], output_size: usize) -> Result<Vec<u8>> {
    use std::collections::VecDeque;
    const WINDOW_SIZE: usize = 4096;
    // `output_size` may be a caller-supplied declared length: bound the
    // initial reserve by both the caller's claim and the maximum this
    // input could possibly expand to (a 3-byte match token yields at
    // most 271 bytes, so < 128x), and never pre-reserve more than
    // 1 MiB. The Vec grows with real output.
    let hint = output_size
        .min(input.len().saturating_mul(128).saturating_add(64))
        .min(1 << 20);
    let mut out = Vec::with_capacity(hint);
    let mut window: VecDeque<u8> = VecDeque::new();
    let mut input_pos = 0usize;
    while out.len() < output_size && input_pos < input.len() {
        let flags = input[input_pos];
        input_pos += 1;
        for bit in 0..8u8 {
            if out.len() >= output_size {
                break;
            }
            if flags & (1 << bit) == 0 {
                let Some(&byte) = input.get(input_pos) else {
                    return Ok(out);
                };
                input_pos += 1;
                out.push(byte);
                if window.len() >= WINDOW_SIZE {
                    window.pop_front();
                }
                window.push_back(byte);
            } else {
                if input_pos + 1 >= input.len() {
                    break;
                }
                let byte1 = input[input_pos];
                let byte2 = input[input_pos + 1];
                input_pos += 2;
                let offset = (usize::from(byte1 & 0xF0) << 4) | usize::from(byte2);
                let mut length = usize::from(byte1 & 0x0F) + 3;
                if length == 18 && input_pos < input.len() {
                    let extra = input[input_pos];
                    input_pos += 1;
                    length = usize::from(extra) + 19;
                }
                let start_pos = window.len() as isize - offset as isize;
                if start_pos < 0 {
                    return Err(Error::InvalidField {
                        field: "Zeck LZ77 offset",
                        value: offset as u32,
                    });
                }
                for window_pos in (start_pos as usize..).take(length) {
                    let byte = if window_pos < window.len() {
                        window[window_pos]
                    } else {
                        let idx = out.len().checked_sub(offset).ok_or(Error::InvalidField {
                            field: "Zeck LZ77 distance",
                            value: offset as u32,
                        })?;
                        out[idx]
                    };
                    out.push(byte);
                    if window.len() >= WINDOW_SIZE {
                        window.pop_front();
                    }
                    window.push_back(byte);
                }
            }
        }
    }
    Ok(out)
}

/// Compress data with the WinHelp Zeck LZ77 variant, matching the Ruby
/// `HLP::WinHelp::ZeckLZ77#compress` reference byte for byte.
///
/// The encoder keeps a 4 KiB sliding window, scans offsets from the most
/// recent byte outward and takes the nearest longest match of 3..=271
/// bytes. Matches of up to 18 bytes take two bytes; longer matches take
/// three (the extra length byte is `length - 19`).
#[must_use]
pub fn zeck_lz77_compress(input: &[u8]) -> Vec<u8> {
    use std::collections::VecDeque;
    const MIN_MATCH: usize = 3;
    const MAX_SHORT_MATCH: usize = 18;

    let mut output = Vec::new();
    let mut window: VecDeque<u8> = VecDeque::new();
    let mut pos = 0usize;

    while pos < input.len() {
        let mut flag = 0u8;
        let mut tokens: Vec<Vec<u8>> = Vec::new();
        for bit in 0..8u8 {
            if pos >= input.len() {
                break;
            }
            if let Some((offset, length)) = zeck_find_match(input, pos, &window) {
                flag |= 1u8 << bit;
                let encoded_length = length - MIN_MATCH;
                let high = ((offset >> 4) & 0xF0) as u8;
                let low = (offset & 0xFF) as u8;
                if length <= MAX_SHORT_MATCH {
                    tokens.push(vec![high | (encoded_length as u8 & 0x0F), low]);
                } else {
                    tokens.push(vec![high | 0x0F, low, (length - 19) as u8]);
                }
                for _ in 0..length {
                    zeck_add_to_window(&mut window, input[pos]);
                    pos += 1;
                }
            } else {
                let byte = input[pos];
                tokens.push(vec![byte]);
                zeck_add_to_window(&mut window, byte);
                pos += 1;
            }
        }
        output.push(flag);
        for token in tokens {
            output.extend_from_slice(&token);
        }
    }
    output
}

fn zeck_add_to_window(window: &mut std::collections::VecDeque<u8>, byte: u8) {
    const WINDOW_SIZE: usize = 4096;
    window.push_back(byte);
    if window.len() > WINDOW_SIZE {
        window.pop_front();
    }
}

fn zeck_find_match(
    input: &[u8],
    pos: usize,
    window: &std::collections::VecDeque<u8>,
) -> Option<(usize, usize)> {
    const WINDOW_SIZE: usize = 4096;
    const MIN_MATCH: usize = 3;
    const MAX_LONG_MATCH: usize = 271;
    if window.is_empty() {
        return None;
    }
    let window_size = window.len();
    let max_offset = window_size.min(WINDOW_SIZE);
    let mut best: Option<(usize, usize)> = None;
    let mut best_length = 0usize;
    for offset in 1..=max_offset {
        let window_pos = window_size - offset;
        let mut match_length = 0usize;
        while match_length < MAX_LONG_MATCH
            && pos + match_length < input.len()
            && window_pos + match_length < window_size
            && window[window_pos + match_length] == input[pos + match_length]
        {
            match_length += 1;
        }
        if match_length >= MIN_MATCH && match_length > best_length {
            best_length = match_length;
            best = Some((offset, match_length));
            if best_length == MAX_LONG_MATCH {
                break;
            }
        }
    }
    best
}

// ---------------------------------------------------------------------------
// WinHelp
// ---------------------------------------------------------------------------

/// WinHelp version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WinHelpVersion {
    V3,
    V4,
}

/// One WinHelp internal file directory entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WinHelpFile {
    /// Internal filename (e.g. `|SYSTEM`).
    pub filename: String,
    /// Declared size in bytes.
    pub file_size: u32,
    /// Starting block (WinHelp 3.x directory entries).
    pub starting_block: Option<u16>,
    /// Absolute file offset (WinHelp 4.x B+ tree entries).
    pub file_offset: Option<u32>,
}

/// Parsed WinHelp file.
#[derive(Debug, Clone)]
pub struct WinHelp {
    /// Version detected from the magic number.
    pub version: WinHelpVersion,
    /// Raw magic value.
    pub magic: u32,
    /// Directory offset (with the 4.x +2 adjustment applied).
    pub directory_offset: u32,
    /// Free-list offset.
    pub free_list_offset: u32,
    /// File size from the header.
    pub file_size: u32,
    /// Internal file entries.
    pub internal_files: Vec<WinHelpFile>,
    data: Vec<u8>,
}

impl WinHelp {
    /// Parse a WinHelp file.
    ///
    /// # Errors
    ///
    /// Returns signature/field/EOF errors for malformed input.
    pub fn parse(data: Vec<u8>) -> Result<Self> {
        if data.len() < 4 {
            return Err(Error::UnexpectedEof {
                what: "WinHelp header",
            });
        }
        let magic_word = u16le(&data, 0)?;
        let magic_dword = u32le(&data, 0)?;
        if magic_word == 0x35F3 {
            if data.len() < 28 {
                return Err(Error::UnexpectedEof {
                    what: "WinHelp 3.x header",
                });
            }
            let directory_offset = u32le(&data, 4)?;
            let free_list_offset = u32le(&data, 8)?;
            let file_size = u32le(&data, 12)?;
            let internal_files = parse_directory_v3(&data, directory_offset);
            return Ok(Self {
                version: WinHelpVersion::V3,
                magic: u32::from(magic_word),
                directory_offset,
                free_list_offset,
                file_size,
                internal_files,
                data,
            });
        }
        let low = magic_dword & 0xFFFF;
        if low != 0x5F3F && low != 0x3F5F {
            return Err(Error::InvalidSignature {
                expected: "WinHelp magic".to_string(),
                got: format!("{magic_dword:#x}"),
            });
        }
        if data.len() < 32 {
            return Err(Error::UnexpectedEof {
                what: "WinHelp 4.x header",
            });
        }
        let raw_directory_offset = u32le(&data, 4)?;
        let free_list_offset = u32le(&data, 8)?;
        let file_size = u32le(&data, 12)?;
        let version_bytes = (magic_dword >> 16) & 0xFFFF;
        let directory_offset = if version_bytes > 255 {
            raw_directory_offset
                .checked_add(2)
                .ok_or(Error::InvalidField {
                    field: "WinHelp directory_offset",
                    value: raw_directory_offset,
                })?
        } else {
            raw_directory_offset
        };
        let internal_files = parse_directory_v4(&data, directory_offset)?;
        Ok(Self {
            version: WinHelpVersion::V4,
            magic: magic_dword,
            directory_offset,
            free_list_offset,
            file_size,
            internal_files,
            data,
        })
    }

    /// Parse from a borrowed slice (copies the data).
    ///
    /// # Errors
    ///
    /// Same as [`WinHelp::parse`].
    pub fn from_bytes(data: &[u8]) -> Result<Self> {
        Self::parse(data.to_vec())
    }

    /// Find an internal directory entry by exact name.
    #[must_use]
    pub fn find_file(&self, filename: &str) -> Option<&WinHelpFile> {
        self.internal_files.iter().find(|f| f.filename == filename)
    }

    /// Internal filenames in directory order.
    #[must_use]
    pub fn internal_filenames(&self) -> Vec<&str> {
        self.internal_files
            .iter()
            .map(|f| f.filename.as_str())
            .collect()
    }

    /// Raw bytes of an internal file, mirroring Ruby's
    /// `extract_internal_file` (returns `None` when the name is absent;
    /// reads are clamped at EOF like `IO#read`).
    #[must_use]
    pub fn extract_file(&self, filename: &str) -> Option<Vec<u8>> {
        let file = self.find_file(filename)?;
        let offset = match file.file_offset {
            Some(offset) => offset as usize,
            None => (file.starting_block.unwrap_or(0) as usize).saturating_mul(4096),
        };
        let start = offset.min(self.data.len());
        let available = &self.data[start..];
        let take = available.len().min(file.file_size as usize);
        Some(available[..take].to_vec())
    }

    /// Extract every internal file in directory order.
    #[must_use]
    pub fn extract_all(&self) -> Vec<(String, Vec<u8>)> {
        self.internal_files
            .iter()
            .filter_map(|f| {
                self.extract_file(&f.filename)
                    .map(|data| (f.filename.clone(), data))
            })
            .collect()
    }
}

fn parse_directory_v3(data: &[u8], directory_offset: u32) -> Vec<WinHelpFile> {
    let mut files = Vec::new();
    if directory_offset == 0 {
        return files;
    }
    let mut pos = directory_offset as usize;
    while let Some(size_bytes) = data.get(pos..pos + 4) {
        let file_size =
            u32::from_le_bytes([size_bytes[0], size_bytes[1], size_bytes[2], size_bytes[3]]);
        if file_size == 0 {
            break;
        }
        let Some(block_bytes) = data.get(pos + 4..pos + 6) else {
            break;
        };
        let starting_block = u16::from_le_bytes([block_bytes[0], block_bytes[1]]);
        pos += 6;
        let mut filename = Vec::new();
        let mut found_nul = false;
        while pos < data.len() {
            let byte = data[pos];
            pos += 1;
            if byte == 0 {
                found_nul = true;
                break;
            }
            filename.push(byte);
        }
        if pos % 2 == 1 {
            pos += 1;
        }
        if !filename.is_empty() {
            files.push(WinHelpFile {
                filename: String::from_utf8_lossy(&filename).into_owned(),
                file_size,
                starting_block: Some(starting_block),
                file_offset: None,
            });
        }
        if !found_nul {
            break;
        }
    }
    files
}

fn read_cstring_at(data: &[u8], pos: &mut usize) -> Option<String> {
    if *pos >= data.len() {
        return None;
    }
    let mut buf = Vec::new();
    while *pos < data.len() {
        let byte = data[*pos];
        *pos += 1;
        if byte == 0 {
            break;
        }
        buf.push(byte);
    }
    Some(String::from_utf8_lossy(&buf).into_owned())
}

fn read_u16_at(data: &[u8], pos: &mut usize) -> Option<u16> {
    let bytes = data.get(*pos..*pos + 2)?;
    *pos += 2;
    Some(u16::from_le_bytes([bytes[0], bytes[1]]))
}

fn read_used_space(data: &[u8], file_offset: usize) -> u32 {
    let Some(header) = data.get(file_offset..file_offset + 9) else {
        return 0;
    };
    let used_space = i32::from_le_bytes([header[4], header[5], header[6], header[7]]);
    if used_space < 0 {
        0
    } else {
        used_space as u32
    }
}

fn parse_directory_v4(data: &[u8], directory_offset: u32) -> Result<Vec<WinHelpFile>> {
    let mut files = Vec::new();
    if directory_offset == 0 {
        return Ok(files);
    }
    let start = directory_offset as usize;
    let Some(btree_start) = start.checked_add(9) else {
        return Err(Error::InvalidField {
            field: "WinHelp directory_offset",
            value: directory_offset,
        });
    };
    if data.get(start..btree_start).is_none() {
        return Err(Error::UnexpectedEof {
            what: "WinHelp FILEHEADER",
        });
    }
    let btree_header = data
        .get(btree_start..btree_start + 38)
        .ok_or(Error::UnexpectedEof {
            what: "WinHelp BTREEHEADER",
        })?;
    let btree_magic = u16le(btree_header, 0)?;
    if btree_magic != 0x293B {
        return Err(Error::InvalidField {
            field: "WinHelp B+ tree magic",
            value: u32::from(btree_magic),
        });
    }
    let page_size = i64::from(u16le(btree_header, 4)?);
    let root_page = i64::from(i16::from_le_bytes([btree_header[26], btree_header[27]]));
    let n_levels = i64::from(i16::from_le_bytes([btree_header[32], btree_header[33]]));
    let total_entries = i32::from_le_bytes([
        btree_header[34],
        btree_header[35],
        btree_header[36],
        btree_header[37],
    ]);
    if total_entries <= 0 {
        return Ok(files);
    }
    let first_page_offset = btree_start + 38;
    let mut current_page = root_page;
    if n_levels > 1 {
        for _ in 0..(n_levels - 1) {
            let page_offset = first_page_offset as i64 + current_page * page_size;
            if page_offset < 0 || page_offset as usize >= data.len() {
                break;
            }
            let mut pos = page_offset as usize + 6;
            let Some(_filename) = read_cstring_at(data, &mut pos) else {
                break;
            };
            let Some(page) = read_u16_at(data, &mut pos) else {
                break;
            };
            current_page = i64::from(page);
        }
    }
    loop {
        let page_offset = first_page_offset as i64 + current_page * page_size;
        if page_offset < 0 || page_offset as usize >= data.len() {
            break;
        }
        let mut pos = page_offset as usize;
        let Some(header) = data.get(pos..pos + 8) else {
            break;
        };
        let n_entries = i16::from_le_bytes([header[2], header[3]]);
        let next_page = i16::from_le_bytes([header[6], header[7]]);
        pos += 8;
        if n_entries > 0 {
            for _ in 0..n_entries {
                let Some(filename) = read_cstring_at(data, &mut pos) else {
                    break;
                };
                let Some(offset_bytes) = data.get(pos..pos + 4) else {
                    break;
                };
                let file_offset = u32::from_le_bytes([
                    offset_bytes[0],
                    offset_bytes[1],
                    offset_bytes[2],
                    offset_bytes[3],
                ]);
                pos += 4;
                if filename.is_empty() {
                    continue;
                }
                let file_size = read_used_space(data, file_offset as usize);
                files.push(WinHelpFile {
                    filename,
                    file_size,
                    starting_block: None,
                    file_offset: Some(file_offset),
                });
            }
        }
        if next_page == -1 {
            break;
        }
        current_page = i64::from(next_page);
    }
    Ok(files)
}

// ---------------------------------------------------------------------------
// Dispatcher
// ---------------------------------------------------------------------------

/// Parsed HLP file of either variant.
#[derive(Debug, Clone)]
pub enum Hlp {
    QuickHelp(QuickHelp),
    WinHelp(WinHelp),
}

impl Hlp {
    /// Parse an HLP file, dispatching on the magic bytes.
    ///
    /// # Errors
    ///
    /// Returns an error for unknown signatures or malformed input.
    pub fn parse(data: Vec<u8>) -> Result<Self> {
        match detect_format(&data) {
            Some(HlpFormat::QuickHelp) => Ok(Self::QuickHelp(QuickHelp::parse(data)?)),
            Some(HlpFormat::WinHelp3 | HlpFormat::WinHelp4) => {
                Ok(Self::WinHelp(WinHelp::parse(data)?))
            }
            None => Err(Error::InvalidSignature {
                expected: "LN | WinHelp magic".to_string(),
                got: format!("{:02X?}", data.get(..4).unwrap_or(&data)),
            }),
        }
    }

    /// Parse from a borrowed slice (copies the data).
    ///
    /// # Errors
    ///
    /// Same as [`Hlp::parse`].
    pub fn from_bytes(data: &[u8]) -> Result<Self> {
        Self::parse(data.to_vec())
    }
}
