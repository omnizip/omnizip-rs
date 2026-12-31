//! HLP writers: QuickHelp and WinHelp 3.x/4.x, ported from the Ruby
//! `lib/omnizip/formats/hlp/quickhelp/{compressor,structure_builder,topic_compressor,
//! file_writer}.rb` and `lib/omnizip/formats/hlp/winhelp/{compressor,btree_builder,
//! zeck_lz77}.rb` references.
//!
//! The writers accept topics as byte buffers (`add_topic` / `add_file`)
//! rather than filesystem paths, matching the crate's other writers.

use super::{zeck_lz77_compress, WinHelpVersion};
use crate::format_support::error::{Error, Result};

// ---------------------------------------------------------------------------
// QuickHelp
// ---------------------------------------------------------------------------

const QUICKHELP_HEADER_SIZE: usize = 70;
const QUICKHELP_DISPLAY_WIDTH: u8 = 80;
const QUICKHELP_DATABASE_NAME_SIZE: usize = 14;
const QUICKHELP_DEFAULT_CONTROL_CHARACTER: u8 = b':';
const QUICKHELP_ATTR_CASE_SENSITIVE: u16 = 0x0001;

#[derive(Debug, Clone)]
struct QuickHelpTopicSpec {
    context: String,
    data: Vec<u8>,
    compress: bool,
}

/// Builder for a QuickHelp (`.HLP`) database.
///
/// Mirrors `Omnizip::Formats::HLP::QuickHelp::Compressor`: topics are written in
/// insertion order, contexts map to topic indices in the same order, and
/// no keyword dictionary or Huffman tree is emitted (so compressed topics
/// only use literal/escape keyword encoding).
#[derive(Debug, Clone)]
pub struct QuickHelpWriter {
    topics: Vec<QuickHelpTopicSpec>,
    version: u16,
    database_name: String,
    control_character: u8,
    case_sensitive: bool,
}

impl Default for QuickHelpWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl QuickHelpWriter {
    /// Create a QuickHelp writer with the Ruby defaults (version 2,
    /// `:` control character, case-insensitive contexts, no database name).
    #[must_use]
    pub fn new() -> Self {
        Self {
            topics: Vec::new(),
            version: 2,
            database_name: String::new(),
            control_character: QUICKHELP_DEFAULT_CONTROL_CHARACTER,
            case_sensitive: false,
        }
    }

    /// Set the format version (only version 2 is supported).
    pub fn set_version(&mut self, version: u16) -> &mut Self {
        self.version = version;
        self
    }

    /// Set the database name (at most 13 characters, padded with NULs).
    pub fn set_database_name(&mut self, name: impl Into<String>) -> &mut Self {
        self.database_name = name.into();
        self
    }

    /// Set the control character used for topic commands (default `:`).
    pub fn set_control_character(&mut self, control_character: u8) -> &mut Self {
        self.control_character = control_character;
        self
    }

    /// Select case-sensitive context lookup.
    pub fn set_case_sensitive(&mut self, case_sensitive: bool) -> &mut Self {
        self.case_sensitive = case_sensitive;
        self
    }

    /// Add a keyword-compressed topic. `context` is the topic's context
    /// string (the Ruby `hlp_path`).
    pub fn add_topic(&mut self, context: impl Into<String>, data: impl Into<Vec<u8>>) -> &mut Self {
        self.add_topic_with_compression(context, data, true)
    }

    /// Add a topic with an explicit compression flag.
    ///
    /// With `compress == false` the Ruby reference stores the formatted
    /// topic data without the 2-byte length header (and without keyword
    /// escaping); this writer mirrors those bytes exactly.
    pub fn add_topic_with_compression(
        &mut self,
        context: impl Into<String>,
        data: impl Into<Vec<u8>>,
        compress: bool,
    ) -> &mut Self {
        self.topics.push(QuickHelpTopicSpec {
            context: context.into(),
            data: data.into(),
            compress,
        });
        self
    }

    /// Build the QuickHelp database bytes.
    ///
    /// # Errors
    ///
    /// Returns an error when no topics were added, the version is not 2,
    /// the database name is longer than 13 characters, or a topic line
    /// cannot be represented by the format's one-byte line length.
    pub fn build(&self) -> Result<Vec<u8>> {
        if self.topics.is_empty() {
            return Err(Error::Parse("No files added to archive".to_string()));
        }
        if self.version != 2 {
            return Err(Error::InvalidField {
                field: "QuickHelp version",
                value: u32::from(self.version),
            });
        }
        if self.database_name.chars().count() > 13 {
            return Err(Error::InvalidField {
                field: "QuickHelp database name length",
                value: self.database_name.len() as u32,
            });
        }

        let mut compressed_topics: Vec<Vec<u8>> = Vec::with_capacity(self.topics.len());
        for topic in &self.topics {
            compressed_topics.push(if topic.compress {
                compress_quickhelp_topic(&topic.data)?
            } else {
                build_quickhelp_topic_data(&topic.data)?
            });
        }

        let topic_count = u16::try_from(self.topics.len()).map_err(|_| Error::InvalidField {
            field: "QuickHelp topic count",
            value: self.topics.len() as u32,
        })?;
        let context_count = topic_count;

        let mut current = QUICKHELP_HEADER_SIZE + (self.topics.len() + 1) * 4;
        let topic_index_offset = QUICKHELP_HEADER_SIZE;
        let context_strings_offset = current;
        for topic in &self.topics {
            current += topic.context.len() + 1;
        }
        let context_map_offset = current;
        current += self.topics.len() * 2;
        let topic_text_offset = current;

        let mut topic_offsets: Vec<u32> = Vec::with_capacity(self.topics.len() + 1);
        for compressed in &compressed_topics {
            topic_offsets.push(to_u32(
                current - topic_text_offset,
                "QuickHelp topic offset",
            )?);
            current += compressed.len();
        }
        topic_offsets.push(to_u32(
            current - topic_text_offset,
            "QuickHelp topic offset",
        )?);
        let database_size = to_u32(current, "QuickHelp database size")?;

        let mut out = Vec::with_capacity(current);
        out.extend_from_slice(b"LN");
        out.extend_from_slice(&self.version.to_le_bytes());
        let attributes = if self.case_sensitive {
            QUICKHELP_ATTR_CASE_SENSITIVE
        } else {
            0
        };
        out.extend_from_slice(&attributes.to_le_bytes());
        out.push(self.control_character);
        out.push(0); // padding1
        out.extend_from_slice(&topic_count.to_le_bytes());
        out.extend_from_slice(&context_count.to_le_bytes());
        out.push(QUICKHELP_DISPLAY_WIDTH);
        out.push(0); // padding2
        out.extend_from_slice(&0u16.to_le_bytes()); // predefined context count
        let mut database_name = [0u8; QUICKHELP_DATABASE_NAME_SIZE];
        let name_bytes = self.database_name.as_bytes();
        let copy_len = name_bytes.len().min(QUICKHELP_DATABASE_NAME_SIZE);
        database_name[..copy_len].copy_from_slice(&name_bytes[..copy_len]);
        out.extend_from_slice(&database_name);
        out.extend_from_slice(&0u32.to_le_bytes()); // reserved1
        out.extend_from_slice(
            &to_u32(topic_index_offset, "QuickHelp header offset")?.to_le_bytes(),
        );
        out.extend_from_slice(
            &to_u32(context_strings_offset, "QuickHelp header offset")?.to_le_bytes(),
        );
        out.extend_from_slice(
            &to_u32(context_map_offset, "QuickHelp header offset")?.to_le_bytes(),
        );
        out.extend_from_slice(&0u32.to_le_bytes()); // keywords offset
        out.extend_from_slice(&0u32.to_le_bytes()); // huffman tree offset
        out.extend_from_slice(&to_u32(topic_text_offset, "QuickHelp header offset")?.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // reserved2
        out.extend_from_slice(&0u32.to_le_bytes()); // reserved3
        out.extend_from_slice(&database_size.to_le_bytes());

        for offset in &topic_offsets {
            out.extend_from_slice(&offset.to_le_bytes());
        }
        for topic in &self.topics {
            out.extend_from_slice(topic.context.as_bytes());
            out.push(0);
        }
        for index in 0..self.topics.len() {
            let map_index = u16::try_from(index).map_err(|_| Error::InvalidField {
                field: "QuickHelp context map index",
                value: index as u32,
            })?;
            out.extend_from_slice(&map_index.to_le_bytes());
        }
        for compressed in &compressed_topics {
            out.extend_from_slice(compressed);
        }
        Ok(out)
    }
}

fn to_u32(value: usize, field: &'static str) -> Result<u32> {
    u32::try_from(value).map_err(|_| Error::InvalidField {
        field,
        value: u32::MAX,
    })
}

fn split_quickhelp_lines(text: &[u8]) -> Vec<&[u8]> {
    let mut lines: Vec<&[u8]> = text.split(|&byte| byte == b'\n').collect();
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    lines
}

/// `QuickHelp::TopicBuilder.build_topic_data`: each line is
/// `[length][text][CR][attr_len=1][0xFF]` where `length = text.len() + 2`.
fn build_quickhelp_topic_data(text: &[u8]) -> Result<Vec<u8>> {
    let mut result = Vec::new();
    for line in split_quickhelp_lines(text) {
        let text_length = line.len() + 2;
        let text_length = u8::try_from(text_length).map_err(|_| Error::InvalidField {
            field: "QuickHelp topic line length",
            value: text_length as u32,
        })?;
        result.push(text_length);
        result.extend_from_slice(line);
        result.push(0x0D);
        result.push(1);
        result.push(0xFF);
    }
    Ok(result)
}

/// `QuickHelp::TopicCompressor.encode_keyword_compression`: escape every
/// control byte in `0x10..=0x1A` with a `0x1A` prefix.
fn encode_quickhelp_keyword_compression(data: &[u8]) -> Vec<u8> {
    let mut result = Vec::with_capacity(data.len());
    for &byte in data {
        if (0x10..=0x1A).contains(&byte) {
            result.push(0x1A);
        }
        result.push(byte);
    }
    result
}

fn compress_quickhelp_topic(text: &[u8]) -> Result<Vec<u8>> {
    let topic_data = build_quickhelp_topic_data(text)?;
    let encoded = encode_quickhelp_keyword_compression(&topic_data);
    let length = u16::try_from(topic_data.len()).map_err(|_| Error::InvalidField {
        field: "QuickHelp topic length",
        value: topic_data.len() as u32,
    })?;
    let mut out = Vec::with_capacity(2 + encoded.len());
    out.extend_from_slice(&length.to_le_bytes());
    out.extend_from_slice(&encoded);
    Ok(out)
}

// ---------------------------------------------------------------------------
// WinHelp
// ---------------------------------------------------------------------------

const WINHELP_BLOCK_SIZE: usize = 4096;
const WINHELP_BTREE_PAGE_SIZE: usize = 0x0400;
const WINHELP_BTREE_MAGIC: u16 = 0x293B;
const WINHELP_BTREE_FLAGS: u16 = 0x0002 | 0x0400;

/// Optional metadata for the `|SYSTEM` internal file built by
/// [`WinHelpWriter::add_system_file`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SystemFileOptions {
    /// Record type 1: help file title.
    pub title: Option<String>,
    /// Record type 2: copyright text.
    pub copyright: Option<String>,
    /// Record type 3: contents file path.
    pub contents: Option<String>,
}

impl SystemFileOptions {
    /// Create empty options.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the title record.
    pub fn title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    /// Set the copyright record.
    pub fn copyright(mut self, copyright: impl Into<String>) -> Self {
        self.copyright = Some(copyright.into());
        self
    }

    /// Set the contents record.
    pub fn contents(mut self, contents: impl Into<String>) -> Self {
        self.contents = Some(contents.into());
        self
    }
}

/// Builder for a WinHelp 3.x or 4.x (`.HLP`) file.
///
/// Mirrors `Omnizip::Formats::HLP::WinHelp::Compressor`. Internal files are kept
/// in insertion order (re-adding a name replaces its data in place, as a
/// Ruby Hash does); WinHelp 3.x writes the simple variable-length
/// directory and WinHelp 4.x writes the B+ tree directory.
#[derive(Debug, Clone)]
pub struct WinHelpWriter {
    files: Vec<(String, Vec<u8>)>,
    version: WinHelpVersion,
}

impl Default for WinHelpWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl WinHelpWriter {
    /// Create a WinHelp 3.x writer.
    #[must_use]
    pub fn new() -> Self {
        Self {
            files: Vec::new(),
            version: WinHelpVersion::V3,
        }
    }

    /// Select the WinHelp version to emit.
    pub fn set_version(&mut self, version: WinHelpVersion) -> &mut Self {
        self.version = version;
        self
    }

    /// Add (or replace) an internal file such as `|SYSTEM` or `|TOPIC`.
    pub fn add_internal_file(
        &mut self,
        name: impl Into<String>,
        data: impl Into<Vec<u8>>,
    ) -> &mut Self {
        let name = name.into();
        let data = data.into();
        if let Some(slot) = self
            .files
            .iter_mut()
            .find(|(existing, _)| *existing == name)
        {
            slot.1 = data;
        } else {
            self.files.push((name, data));
        }
        self
    }

    /// Build and add a `|SYSTEM` file from the given records.
    pub fn add_system_file(&mut self, options: SystemFileOptions) -> &mut Self {
        let data = build_system_file(&options);
        self.add_internal_file("|SYSTEM", data)
    }

    /// Build and add a `|TOPIC` file from the given topic texts, Zeck
    /// LZ77-compressed like the Ruby reference.
    pub fn add_topic_file<I, T>(&mut self, topics: I) -> &mut Self
    where
        I: IntoIterator<Item = T>,
        T: AsRef<[u8]>,
    {
        self.add_topic_file_with_compression(topics, true)
    }

    /// Build and add a `|TOPIC` file with an explicit compression flag.
    pub fn add_topic_file_with_compression<I, T>(&mut self, topics: I, compress: bool) -> &mut Self
    where
        I: IntoIterator<Item = T>,
        T: AsRef<[u8]>,
    {
        let data = build_topic_file(topics, compress);
        self.add_internal_file("|TOPIC", data)
    }

    /// Build the WinHelp file bytes.
    ///
    /// # Errors
    ///
    /// Returns an error when no internal files were added.
    pub fn build(&self) -> Result<Vec<u8>> {
        if self.files.is_empty() {
            return Err(Error::Parse("No internal files added".to_string()));
        }
        let structure = build_winhelp_structure(&self.files, self.version);
        Ok(write_winhelp_file(&structure, self.version))
    }
}

struct WinHelpFileEntry<'a> {
    name: &'a str,
    data: &'a [u8],
    size: usize,
    starting_block: usize,
}

struct WinHelpStructure<'a> {
    files: Vec<WinHelpFileEntry<'a>>,
    directory_offset: usize,
    file_size: usize,
}

fn build_system_file(options: &SystemFileOptions) -> Vec<u8> {
    let mut data = Vec::new();
    if let Some(title) = &options.title {
        push_system_record(&mut data, 1, title.as_bytes());
    }
    if let Some(copyright) = &options.copyright {
        push_system_record(&mut data, 2, copyright.as_bytes());
    }
    if let Some(contents) = &options.contents {
        push_system_record(&mut data, 3, contents.as_bytes());
    }
    data
}

fn push_system_record(data: &mut Vec<u8>, record_type: u16, text: &[u8]) {
    data.extend_from_slice(&record_type.to_le_bytes());
    let length = (text.len() + 1) as u16;
    data.extend_from_slice(&length.to_le_bytes());
    data.extend_from_slice(text);
    data.push(0);
}

fn build_topic_file<I, T>(topics: I, compress: bool) -> Vec<u8>
where
    I: IntoIterator<Item = T>,
    T: AsRef<[u8]>,
{
    let mut data = Vec::new();
    for topic in topics {
        let topic = topic.as_ref();
        let compressed: Vec<u8> = if compress {
            zeck_lz77_compress(topic)
        } else {
            topic.to_vec()
        };
        let length = (compressed.len() & 0xFFFF) as u16;
        data.extend_from_slice(&length.to_le_bytes());
        data.extend_from_slice(&compressed);
    }
    data
}

fn calculate_simple_directory_size(files: &[WinHelpFileEntry<'_>]) -> usize {
    let mut size = 0usize;
    for file in files {
        size += 4 + 2 + file.name.len() + 1;
        if size % 2 == 1 {
            size += 1;
        }
    }
    size + 4
}

fn build_winhelp_structure<'a>(
    internal: &'a [(String, Vec<u8>)],
    version: WinHelpVersion,
) -> WinHelpStructure<'a> {
    let mut files = Vec::with_capacity(internal.len());
    let mut block_number = 1usize; // block 0 is the header block
    for (name, data) in internal {
        let size = data.len();
        let blocks_needed = size.div_ceil(WINHELP_BLOCK_SIZE);
        files.push(WinHelpFileEntry {
            name: name.as_str(),
            data: data.as_slice(),
            size,
            starting_block: block_number,
        });
        block_number += blocks_needed;
    }
    let header_size = match version {
        WinHelpVersion::V3 => 28,
        WinHelpVersion::V4 => 32,
    };
    let directory_offset = header_size;
    let directory_size = calculate_simple_directory_size(&files);
    let file_size = header_size + directory_size + block_number * WINHELP_BLOCK_SIZE;
    WinHelpStructure {
        files,
        directory_offset,
        file_size,
    }
}

fn write_winhelp_file(structure: &WinHelpStructure<'_>, version: WinHelpVersion) -> Vec<u8> {
    let mut out = Vec::new();
    match version {
        WinHelpVersion::V3 => write_winhelp3_header(&mut out, structure),
        WinHelpVersion::V4 => write_winhelp4_header(&mut out, structure),
    }
    match version {
        WinHelpVersion::V3 => write_winhelp3_directory(&mut out, structure),
        WinHelpVersion::V4 => write_winhelp4_directory(&mut out, structure),
    }

    let padding_needed = WINHELP_BLOCK_SIZE - (out.len() % WINHELP_BLOCK_SIZE);
    if padding_needed < WINHELP_BLOCK_SIZE {
        out.resize(out.len() + padding_needed, 0);
    }

    for file in &structure.files {
        let target_offset = file.starting_block * WINHELP_BLOCK_SIZE;
        if target_offset > out.len() {
            out.resize(target_offset, 0);
        }
        out.extend_from_slice(file.data);
        let remainder = file.size % WINHELP_BLOCK_SIZE;
        if remainder > 0 {
            out.resize(out.len() + (WINHELP_BLOCK_SIZE - remainder), 0);
        }
    }
    out
}

fn write_winhelp3_header(out: &mut Vec<u8>, structure: &WinHelpStructure<'_>) {
    out.extend_from_slice(&0x35F3u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&(structure.directory_offset as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // free list offset
    out.extend_from_slice(&(structure.file_size as u32).to_le_bytes());
    out.extend_from_slice(&[0u8; 12]);
}

fn write_winhelp4_header(out: &mut Vec<u8>, structure: &WinHelpStructure<'_>) {
    out.extend_from_slice(&0x0003_3F5Fu32.to_le_bytes());
    out.extend_from_slice(&(structure.directory_offset as u32).to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes()); // free list offset
    out.extend_from_slice(&(structure.file_size as u32).to_le_bytes());
    out.extend_from_slice(&[0u8; 16]);
}

fn write_winhelp3_directory(out: &mut Vec<u8>, structure: &WinHelpStructure<'_>) {
    let mut written = 0usize;
    for file in &structure.files {
        out.extend_from_slice(&(file.size as u32).to_le_bytes());
        out.extend_from_slice(&(file.starting_block as u16).to_le_bytes());
        out.extend_from_slice(file.name.as_bytes());
        out.push(0);
        written += 4 + 2 + file.name.len() + 1;
        if written % 2 == 1 {
            out.push(0);
            written += 1;
        }
    }
    out.extend_from_slice(&0u32.to_le_bytes());
}

fn write_winhelp4_directory(out: &mut Vec<u8>, structure: &WinHelpStructure<'_>) {
    // FILEHEADER (9 bytes): reserved_space, used_space, file_flags.
    out.extend_from_slice(&0i32.to_le_bytes());
    out.extend_from_slice(&0i32.to_le_bytes());
    out.push(4);

    let entries: Vec<(String, u32)> = structure
        .files
        .iter()
        .map(|file| {
            (
                file.name.to_string(),
                (file.starting_block * WINHELP_BLOCK_SIZE) as u32,
            )
        })
        .collect();
    let (header, pages) = build_btree(entries);
    out.extend_from_slice(&header);
    for page in pages {
        out.extend_from_slice(&page);
    }
}

struct LeafPage {
    page_num: usize,
    data: Vec<u8>,
}

fn build_btree(mut entries: Vec<(String, u32)>) -> (Vec<u8>, Vec<Vec<u8>>) {
    if entries.is_empty() {
        let leaf = finish_leaf_page(&[], 0, true);
        let header = build_btree_header(1, 0, 1, 0);
        return (header, vec![leaf.data]);
    }
    entries.sort_by(|left, right| left.0.cmp(&right.0));
    let leaf_pages = build_leaf_pages(&entries);
    let (index_pages, root_page, n_levels) = if leaf_pages.len() > 1 {
        let index_pages = build_index_pages(&leaf_pages);
        let root_page = index_pages.first().map_or(0, |page| page.page_num);
        (index_pages, root_page, 2)
    } else {
        let root_page = leaf_pages.first().map_or(0, |page| page.page_num);
        (Vec::new(), root_page, 1)
    };
    let total_pages = leaf_pages.len() + index_pages.len();
    let header = build_btree_header(total_pages, root_page, n_levels, entries.len());
    let mut pages = index_pages;
    pages.extend(leaf_pages);
    pages.sort_by_key(|page| page.page_num);
    (header, pages.into_iter().map(|page| page.data).collect())
}

fn build_btree_header(
    total_pages: usize,
    root_page: usize,
    n_levels: usize,
    total_entries: usize,
) -> Vec<u8> {
    let mut header = Vec::with_capacity(38);
    header.extend_from_slice(&WINHELP_BTREE_MAGIC.to_le_bytes());
    header.extend_from_slice(&WINHELP_BTREE_FLAGS.to_le_bytes());
    header.extend_from_slice(&(WINHELP_BTREE_PAGE_SIZE as u16).to_le_bytes());
    let mut structure = [0u8; 16];
    structure[..3].copy_from_slice(b"FFz");
    header.extend_from_slice(&structure);
    header.extend_from_slice(&0i16.to_le_bytes()); // must be zero
    header.extend_from_slice(&0i16.to_le_bytes()); // page splits
    header.extend_from_slice(&(root_page as i16).to_le_bytes());
    header.extend_from_slice(&0x7FFFu16.to_le_bytes()); // Ruby BinData int16 saturates 0xFFFF to 0x7FFF
    header.extend_from_slice(&(total_pages as i16).to_le_bytes());
    header.extend_from_slice(&(n_levels as i16).to_le_bytes());
    header.extend_from_slice(&(total_entries as i32).to_le_bytes());
    header
}

fn build_leaf_pages(entries: &[(String, u32)]) -> Vec<LeafPage> {
    let mut pages: Vec<LeafPage> = Vec::new();
    let mut current: Vec<u8> = Vec::new();
    let mut page_num = 0usize;
    for (filename, offset) in entries {
        let entry_size = filename.len() + 1 + 4;
        if current.len() + entry_size + 8 > WINHELP_BTREE_PAGE_SIZE {
            let is_first = pages.is_empty();
            pages.push(finish_leaf_page(&current, page_num, is_first));
            page_num += 1;
            current.clear();
        }
        current.extend_from_slice(filename.as_bytes());
        current.push(0);
        current.extend_from_slice(&offset.to_le_bytes());
    }
    if !current.is_empty() {
        let is_first = pages.is_empty();
        pages.push(finish_leaf_page(&current, page_num, is_first));
    }
    pages
}

fn finish_leaf_page(data: &[u8], page_num: usize, is_first: bool) -> LeafPage {
    let n_entries = count_leaf_entries(data);
    let mut page = Vec::with_capacity(8 + data.len());
    page.extend_from_slice(&0u16.to_le_bytes()); // unused
    page.extend_from_slice(&n_entries.to_le_bytes());
    let previous: u16 = if is_first {
        0xFFFF
    } else {
        (page_num - 1) as u16
    };
    page.extend_from_slice(&previous.to_le_bytes());
    page.extend_from_slice(&0xFFFFu16.to_le_bytes()); // next page
    page.extend_from_slice(data);
    LeafPage {
        page_num,
        data: page,
    }
}

fn count_leaf_entries(data: &[u8]) -> u16 {
    let mut count = 0u16;
    let mut pos = 0usize;
    while pos < data.len() {
        let Some(relative) = data[pos..].iter().position(|&byte| byte == 0) else {
            break;
        };
        pos += relative + 1 + 4;
        count += 1;
    }
    count
}

fn build_index_pages(leaf_pages: &[LeafPage]) -> Vec<LeafPage> {
    let mut data = Vec::new();
    for page in leaf_pages {
        let first_filename = extract_first_filename(&page.data);
        data.extend_from_slice(first_filename);
        data.push(0);
        data.extend_from_slice(&(page.page_num as u16).to_le_bytes());
    }
    let mut page_data = Vec::new();
    page_data.extend_from_slice(&0u16.to_le_bytes()); // unused
    page_data.extend_from_slice(&(leaf_pages.len() as u16).to_le_bytes());
    page_data.extend_from_slice(&0xFFFFu16.to_le_bytes()); // previous page
    page_data.extend_from_slice(&data);
    vec![LeafPage {
        page_num: leaf_pages.len(),
        data: page_data,
    }]
}

fn extract_first_filename(page: &[u8]) -> &[u8] {
    let data = page.get(8..).unwrap_or(&[]);
    match data.iter().position(|&byte| byte == 0) {
        Some(position) => &data[..position],
        None => &[],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quickhelp_topic_data_matches_ruby_split_semantics() {
        assert_eq!(split_quickhelp_lines(b""), Vec::<&[u8]>::new());
        assert_eq!(split_quickhelp_lines(b"a\n"), vec![&b"a"[..]]);
        assert_eq!(
            split_quickhelp_lines(b"a\n\nb\n"),
            vec![&b"a"[..], &b""[..], &b"b"[..]]
        );
        assert_eq!(
            build_quickhelp_topic_data(b"ab").expect("topic"),
            vec![4, b'a', b'b', 0x0D, 1, 0xFF]
        );
    }

    #[test]
    fn zeck_compress_round_trips_against_decompress() {
        let data = b"Hello, Zeck LZ77 World! ".repeat(4);
        let compressed = zeck_lz77_compress(&data);
        let decoded = super::super::zeck_lz77_decompress(&compressed, data.len()).expect("decode");
        assert_eq!(decoded, data);
    }
}
