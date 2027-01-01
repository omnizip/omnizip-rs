//! MSI read layer — string pool (`\x01!` / `\x05!` streams), the
//! `_Tables` / `_Columns` catalogs, typed row decoding, the
//! Directory/Component path resolver, and extraction of compressed
//! MSIs through their embedded (`_Streams` / OLE streams) or external
//! cabinets (port of the Ruby `msi/{string_pool,table_parser,
//! directory_resolver,cab_extractor,reader}.rb`).
#![forbid(unsafe_code)]

use crate::archive_core::{ArchiveEntry, ArchiveError, ArchiveReader};
use crate::ole::reader::OleReader;
use std::collections::HashMap;
use std::path::Path;

/// MSI table column.
#[derive(Clone, Debug)]
pub struct Column {
    pub name: String,
    pub number: u32,
    /// "i2" | "i4" | "string".
    pub kind: String,
    pub width: usize,
    pub primary_key: bool,
}

/// One parsed table.
#[derive(Clone, Debug, Default)]
pub struct Table {
    pub name: String,
    pub columns: Vec<Column>,
    /// Row-major cell values (strings as `String`, ints as `i64`).
    pub rows: Vec<Vec<MsiValue>>,
}

/// A decoded cell.
#[derive(Clone, Debug, PartialEq)]
pub enum MsiValue {
    Str(String),
    Int(i64),
    Null,
}

/// One Media-table row.
#[derive(Clone, Debug, Default)]
pub struct MediaRow {
    /// `DiskId` (media key; cabinets are grouped by it in the Ruby).
    pub disk_id: String,
    /// Highest File-table `Sequence` this medium carries.
    pub last_sequence: u64,
    /// `#name` for an embedded cabinet, a file name for an external one.
    pub cabinet: String,
}

/// A File-table entry resolved to its install path through the
/// Directory/Component tables.
#[derive(Clone, Debug, Default)]
pub struct MsiFileEntry {
    /// `File.File` — the primary key, also the name the file carries
    /// inside the cabinet.
    pub file_key: String,
    /// `File.Component_`.
    pub component: String,
    /// `File.FileSize`.
    pub size: u64,
    /// `File.Sequence` (maps to the Media row whose LastSequence covers it).
    pub sequence: u64,
    /// Directory-resolved path, long file name (e.g. `Fonts/Marlett.ttf`).
    pub path: String,
}

/// Reads an MSI database over an [`OleReader`].
pub struct MsiReader {
    ole: OleReader,
    strings: Vec<String>,
    pub tables: Vec<Table>,
}

impl MsiReader {
    /// Open an MSI (or any OLE file; non-MSI files yield no tables).
    ///
    /// # Errors
    ///
    /// As [`OleReader::from_bytes`].
    pub fn from_bytes(data: &[u8]) -> Result<Self, ArchiveError> {
        let ole = OleReader::from_bytes(data)?;
        Self::with_ole(ole)
    }

    /// Wrap an already-opened OLE file.
    ///
    /// # Errors
    ///
    /// Pool/table structure errors.
    pub fn with_ole(ole: OleReader) -> Result<Self, ArchiveError> {
        let mut reader = Self {
            ole,
            strings: Vec::new(),
            tables: Vec::new(),
        };
        reader.load_strings()?;
        reader.load_tables()?;
        Ok(reader)
    }

    /// Open from disk.
    ///
    /// # Errors
    ///
    /// IO or structure errors.
    pub fn open(path: &std::path::Path) -> Result<Self, ArchiveError> {
        let ole = OleReader::open(path)?;
        Self::with_ole(ole)
    }

    /// Expose the underlying OLE stream paths (diagnostics/tests).
    #[must_use]
    pub fn ole_stream_paths(&self) -> Vec<(String, bool, u64)> {
        self.ole.stream_paths()
    }

    fn read_named(&self, base: &str) -> Option<Vec<u8>> {
        // Decode every stream name (the MSI MIME-style base64-ish
        // encoding) and match plain names against them — the Ruby's
        // stream-name map, inverted.
        for (path, is_dir, _) in self.ole.stream_paths() {
            if is_dir {
                continue;
            }
            let encoded: Vec<u16> = path.encode_utf16().collect();
            if decode_stream_name(&encoded) == base {
                if let Ok(data) = self.ole.read_stream(&path) {
                    return Some(data);
                }
            }
        }
        // Prefix-byte fallbacks (some writers).
        for prefix in [0x01u8, 0x05] {
            let name = stream_name(prefix, base);
            if let Ok(data) = self.ole.read_stream(&name) {
                return Some(data);
            }
        }
        None
    }

    fn load_strings(&mut self) -> Result<(), ArchiveError> {
        // Several same-named pool/data streams can coexist (storage
        // sub-views); pick the pair whose lengths sum to the data
        // size — the self-consistent one is the database's.
        let pools = self.all_named("_StringPool");
        let data_streams = self.all_named("_StringData");
        let u16le = |b: &[u8], o: usize| u16::from_le_bytes([b[o], b[o + 1]]);
        let parse = |pool: &[u8], data: &[u8]| -> Option<Vec<String>> {
            if pool.len() < 4 {
                return None;
            }
            let mut strings = Vec::new();
            let mut data_offset = 0usize;
            let mut i = 4usize; // skip codepage + fill
            while i + 4 <= pool.len() {
                let length = u16le(pool, i) as usize;
                let _ref_count = u16le(pool, i + 2);
                if length > 0 && data_offset + length <= data.len() {
                    strings.push(
                        String::from_utf8_lossy(&data[data_offset..data_offset + length])
                            .into_owned(),
                    );
                    data_offset += length;
                } else {
                    strings.push(String::new());
                }
                i += 4;
            }
            Some(strings)
        };

        for pool in &pools {
            for data in &data_streams {
                if let Some(strings) = parse(pool, data) {
                    let total: usize = strings.iter().map(String::len).sum();
                    if total == data.len() && !strings.is_empty() {
                        self.strings = strings;
                        return Ok(());
                    }
                }
            }
        }
        // Fallback: the first pair, unverified.
        if let (Some(pool), Some(data)) = (pools.first(), data_streams.first()) {
            if let Some(strings) = parse(pool, data) {
                self.strings = strings;
            }
        }
        Ok(())
    }

    /// Every stream whose decoded name equals `base`.
    fn all_named(&self, base: &str) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        for (path, is_dir, _) in self.ole.stream_paths() {
            if is_dir {
                continue;
            }
            let units: Vec<u16> = path.encode_utf16().collect();
            if decode_stream_name(&units) == base {
                if let Ok(data) = self.ole.read_stream(&path) {
                    out.push(data);
                }
            }
        }
        out
    }

    fn string_at(&self, idx: usize) -> String {
        // MSI string references are 1-based (0 = null).
        if idx == 0 {
            return String::new();
        }
        self.strings.get(idx - 1).cloned().unwrap_or_default()
    }

    fn load_tables(&mut self) -> Result<(), ArchiveError> {
        let Some(tables_data) = self.read_named("_Tables") else {
            return Ok(());
        };
        let mut names = Vec::new();
        let mut off = 2usize;
        while off + 2 <= tables_data.len() {
            let idx = u16::from_le_bytes([tables_data[off], tables_data[off + 1]]) as usize;
            let name = self.string_at(idx);
            if !name.is_empty() {
                names.push(name);
            }
            off += 2;
        }

        // Column catalog.
        let mut columns: Vec<(String, Vec<Column>)> = Vec::new();
        if let Some(cols) = self.read_named("_Columns") {
            let rows = cols.len() / 8;
            let half = rows * 2;
            let u16col =
                |slice: &[u8], i: usize| u16::from_le_bytes([slice[i * 2], slice[i * 2 + 1]]);
            for i in 0..rows {
                let table = self.string_at(u16col(&cols[..half], i) as usize);
                if table.is_empty() {
                    continue;
                }
                let raw_number = u16col(&cols[half..half * 2], i);
                let name = self.string_at(u16col(&cols[half * 2..half * 3], i) as usize);
                if name.is_empty() {
                    continue;
                }
                let type_raw = u16col(&cols[half * 3..], i);
                let (kind, width) = column_type(type_raw);
                columns.push((
                    table.clone(),
                    vec![Column {
                        name,
                        number: u32::from(raw_number & 0x7FFF),
                        kind: kind.to_string(),
                        width,
                        primary_key: raw_number & 0x8000 != 0,
                    }],
                ));
            }
        }
        // Merge per-table.
        let mut by_table: Vec<(String, Vec<Column>)> = Vec::new();
        for (table, col) in columns {
            if let Some((_, cols)) = by_table.iter_mut().find(|(t, _)| *t == table) {
                cols.push(col[0].clone());
            } else {
                by_table.push((table, vec![col[0].clone()]));
            }
        }
        for (_, cols) in &mut by_table {
            cols.sort_by_key(|c| c.number);
        }

        // Parse each table's rows.
        for name in names {
            let Some(cols) = by_table
                .iter()
                .find(|(t, _)| *t == name)
                .map(|(_, c)| c.clone())
            else {
                continue;
            };
            let rows = self
                .read_named(&name)
                .map(|data| parse_rows(&data, &cols, |i| self.string_at(i)))
                .unwrap_or_default();
            self.tables.push(Table {
                name: name.clone(),
                columns: cols,
                rows,
            });
        }
        Ok(())
    }

    /// The File table, if present: (file key, component, size,
    /// file name).
    #[must_use]
    pub fn file_rows(&self) -> Vec<(String, String, u64, String)> {
        let Some(t) = self.tables.iter().find(|t| t.name == "File") else {
            return Vec::new();
        };
        let col = |want: &str| {
            t.columns
                .iter()
                .position(|c| c.name.eq_ignore_ascii_case(want))
        };
        let (i_key, i_comp, i_size, i_name) = (
            col("File"),
            col("Component_"),
            col("FileSize"),
            col("FileName"),
        );
        t.rows
            .iter()
            .map(|row| {
                let get = |i: Option<usize>| {
                    i.and_then(|i| row.get(i))
                        .cloned()
                        .unwrap_or(MsiValue::Null)
                };
                let key = to_string(&get(i_key));
                let component = to_string(&get(i_comp));
                let size = match get(i_size) {
                    MsiValue::Int(i) => u64::try_from(i).unwrap_or(0),
                    _ => 0,
                };
                let file_name = match get(i_name) {
                    MsiValue::Str(s) => s.split('|').next_back().unwrap_or(&s).to_string(),
                    _ => String::new(),
                };
                (key, component, size, file_name)
            })
            .collect()
    }

    fn table(&self, name: &str) -> Option<&Table> {
        self.tables.iter().find(|t| t.name == name)
    }

    /// The Media table rows (empty when the MSI carries no cabinets).
    #[must_use]
    pub fn media_rows(&self) -> Vec<MediaRow> {
        let Some(t) = self.table("Media") else {
            return Vec::new();
        };
        let col = |want: &str| {
            t.columns
                .iter()
                .position(|c| c.name.eq_ignore_ascii_case(want))
        };
        let (i_disk, i_last, i_cab) = (col("DiskId"), col("LastSequence"), col("Cabinet"));
        t.rows
            .iter()
            .map(|row| MediaRow {
                disk_id: cell_string(row, i_disk),
                last_sequence: cell_int(row, i_last).max(0).unsigned_abs(),
                cabinet: cell_string(row, i_cab),
            })
            .collect()
    }

    /// Component -> Directory_ mapping from the Component table.
    #[must_use]
    pub fn component_dirs(&self) -> HashMap<String, String> {
        let mut out = HashMap::new();
        let Some(t) = self.table("Component") else {
            return out;
        };
        let col = |want: &str| {
            t.columns
                .iter()
                .position(|c| c.name.eq_ignore_ascii_case(want))
        };
        let (i_comp, i_dir) = (col("Component"), col("Directory_"));
        for row in &t.rows {
            let comp = cell_string(row, i_comp);
            let dir = cell_string(row, i_dir);
            if !comp.is_empty() && !dir.is_empty() {
                out.insert(comp, dir);
            }
        }
        out
    }

    /// Directory key -> install path through the self-referential
    /// Directory table (the Ruby `directory_resolver.rb`).
    #[must_use]
    pub fn directory_paths(&self) -> HashMap<String, String> {
        let mut dirs: HashMap<String, (Option<String>, String)> = HashMap::new();
        if let Some(t) = self.table("Directory") {
            let col = |want: &str| {
                t.columns
                    .iter()
                    .position(|c| c.name.eq_ignore_ascii_case(want))
            };
            let (i_key, i_parent, i_default) =
                (col("Directory"), col("Directory_Parent"), col("DefaultDir"));
            for row in &t.rows {
                let key = cell_string(row, i_key);
                if key.is_empty() {
                    continue;
                }
                let parent = cell_string(row, i_parent);
                dirs.insert(
                    key,
                    (
                        if parent.is_empty() {
                            None
                        } else {
                            Some(parent)
                        },
                        cell_string(row, i_default),
                    ),
                );
            }
        }

        let mut paths = HashMap::new();
        for key in dirs.keys() {
            let mut visited = Vec::new();
            paths.insert(key.clone(), resolve_dir_path(&dirs, key, &mut visited));
        }
        paths
    }

    /// The File table resolved to install paths.
    #[must_use]
    pub fn install_entries(&self) -> Vec<MsiFileEntry> {
        let Some(t) = self.table("File") else {
            return Vec::new();
        };
        let col = |want: &str| {
            t.columns
                .iter()
                .position(|c| c.name.eq_ignore_ascii_case(want))
        };
        let (i_key, i_comp, i_size, i_seq, i_name) = (
            col("File"),
            col("Component_"),
            col("FileSize"),
            col("Sequence"),
            col("FileName"),
        );
        let component_dirs = self.component_dirs();
        let dir_paths = self.directory_paths();
        t.rows
            .iter()
            .map(|row| {
                let component = cell_string(row, i_comp);
                let dir_key = component_dirs.get(&component).cloned().unwrap_or_default();
                let dir = dir_paths.get(&dir_key).cloned().unwrap_or_default();
                let display = long_name(&cell_string(row, i_name));
                let path = if dir.is_empty() {
                    display
                } else {
                    format!("{dir}/{display}")
                };
                MsiFileEntry {
                    file_key: cell_string(row, i_key),
                    component,
                    size: cell_int(row, i_size).max(0).unsigned_abs(),
                    sequence: cell_int(row, i_seq).max(0).unsigned_abs(),
                    path,
                }
            })
            .collect()
    }

    /// Extract every file carried by the Media cabinets into
    /// `output_dir`, at the Directory-resolved install paths. Cabinets
    /// come from the OLE `_Streams` (embedded, `#name`) or from files
    /// beside the MSI (external, bare name). Files the File table does
    /// not know keep their cabinet basename. Returns the written paths.
    ///
    /// # Errors
    ///
    /// [`ArchiveError`] when a cabinet is unreadable.
    pub fn extract(
        &self,
        msi_path: &Path,
        output_dir: &Path,
    ) -> Result<Vec<std::path::PathBuf>, ArchiveError> {
        self.extract_with_key_aliases(msi_path, output_dir, false)
    }

    /// Like [`Self::extract`], and when `key_aliases` is true also
    /// creates a hard link (or copy) beside each installed file under
    /// its File-table key basename — the cabinet's name for it, which
    /// raw-cabinet consumers (Fontist formulas) expect (Ruby omnizip#162).
    ///
    /// # Errors
    ///
    /// [`ArchiveError`] when a cabinet is unreadable or a link/copy
    /// cannot be created.
    pub fn extract_with_key_aliases(
        &self,
        msi_path: &Path,
        output_dir: &Path,
        key_aliases: bool,
    ) -> Result<Vec<std::path::PathBuf>, ArchiveError> {
        let entries = self.install_entries();
        let by_key: HashMap<&str, &MsiFileEntry> =
            entries.iter().map(|e| (e.file_key.as_str(), e)).collect();
        std::fs::create_dir_all(output_dir)
            .map_err(|e| ArchiveError::InvalidArchive(format!("msi: create dir: {e}")))?;

        let mut written = Vec::new();
        for media in self.media_rows() {
            if media.cabinet.is_empty() {
                continue;
            }
            let Some(data) = self.cabinet_data(&media.cabinet, msi_path) else {
                continue;
            };
            let cab = crate::cab::Cabinet::parse(data)
                .map_err(|e| ArchiveError::InvalidArchive(format!("msi: cabinet: {e}")))?;
            // One decode per folder (extract_all): the per-file API
            // re-decodes the whole folder on every call and made
            // multi-file folders quadratic.
            let contents = cab
                .extract_all()
                .map_err(|e| ArchiveError::InvalidArchive(format!("msi: cab stream: {e}")))?;
            for (idx, content) in contents {
                let key = basename(&cab.files[idx].name);
                let matched = by_key.get(key.as_str()).copied();
                let rel = matched.map(|e| e.path.clone());
                let Some(target) = safe_join(output_dir, rel.as_deref().unwrap_or(&key)) else {
                    continue;
                };
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent).map_err(|e| {
                        ArchiveError::InvalidArchive(format!("msi: create dir: {e}"))
                    })?;
                }
                std::fs::write(&target, &content).map_err(|e| {
                    ArchiveError::InvalidArchive(format!("msi: write {}: {e}", target.display()))
                })?;
                if key_aliases {
                    if let Some(entry) = matched {
                        link_file_key_alias(entry, &target)?;
                    }
                }
                written.push(target);
            }
        }
        Ok(written)
    }

    /// Cabinet bytes for a Media row: embedded (`#name` — decoded
    /// stream name, prefix-byte encodings, or plain name, CAB-signature
    /// checked) or external (`cabinet` file beside the MSI).
    fn cabinet_data(&self, cabinet: &str, msi_path: &Path) -> Option<Vec<u8>> {
        if let Some(name) = cabinet.strip_prefix('#') {
            let mut candidates = Vec::new();
            if let Some(data) = self.read_named(name) {
                candidates.push(data);
            }
            for probe in [name, cabinet] {
                if let Ok(data) = self.ole.read_stream(probe) {
                    candidates.push(data);
                }
            }
            candidates.into_iter().find(|d| is_cab(d))
        } else {
            let path = msi_path.parent()?.join(cabinet);
            std::fs::read(path).ok().filter(|d| is_cab(d))
        }
    }
}

/// Link `target` under the File-table key basename in the same
/// directory (Ruby `link_file_key_alias`); a copy when hard links are
/// unsupported.
fn link_file_key_alias(entry: &MsiFileEntry, target: &Path) -> Result<(), ArchiveError> {
    let key_name = basename(&entry.file_key);
    let target_name = target.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if key_name.is_empty() || key_name.eq_ignore_ascii_case(target_name) {
        return Ok(());
    }
    let Some(parent) = target.parent() else {
        return Ok(());
    };
    let key_path = parent.join(&key_name);
    if key_path.exists() {
        return Ok(());
    }
    if std::fs::hard_link(target, &key_path).is_err() {
        std::fs::copy(target, &key_path).map_err(|e| {
            ArchiveError::InvalidArchive(format!("msi: key alias {}: {e}", key_path.display()))
        })?;
    }
    Ok(())
}

/// The long name of an MSI `FileName` (`short|long` or plain).
fn long_name(raw: &str) -> String {
    raw.split('|').next_back().unwrap_or(raw).to_string()
}

/// File name inside a cabinet: last path component under either
/// separator (the Ruby matches by `File.basename`).
fn basename(name: &str) -> String {
    name.rsplit(['/', '\\']).next().unwrap_or(name).to_string()
}

/// Join an install path under `base`, refusing traversal and absolute
/// components so an MSI cannot write outside the output directory.
fn safe_join(base: &Path, rel: &str) -> Option<std::path::PathBuf> {
    let mut out = base.to_path_buf();
    let mut any = false;
    for comp in rel.split(['/', '\\']) {
        if comp.is_empty() || comp == "." {
            continue;
        }
        if comp == ".." || comp.contains(':') {
            return None;
        }
        out.push(comp);
        any = true;
    }
    any.then_some(out)
}

fn is_cab(data: &[u8]) -> bool {
    data.len() >= 4 && &data[0..4] == b"MSCF"
}

/// `Directory.DefaultDir`: `Source|Target` or a single name.
fn parse_default_dir(raw: &str) -> (String, String) {
    match raw.split_once('|') {
        Some((source, target)) => (
            source.to_string(),
            if target.is_empty() {
                source.to_string()
            } else {
                target.to_string()
            },
        ),
        None => (raw.to_string(), raw.to_string()),
    }
}

/// The Ruby `normalize_root_name`.
fn normalize_root_name(name: &str) -> String {
    match name {
        "TARGETDIR" | "SOURCEDIR" => "SourceDir".to_string(),
        "ProgramFilesFolder" => "Program Files".to_string(),
        "ProgramFiles64Folder" => "Program Files (x86)".to_string(),
        "WindowsFolder" => "Windows".to_string(),
        "SystemFolder" | "System64Folder" => "System".to_string(),
        other => other.to_string(),
    }
}

/// Walk the parent chain for one directory key (cycle-safe).
fn resolve_dir_path(
    dirs: &HashMap<String, (Option<String>, String)>,
    key: &str,
    visited: &mut Vec<String>,
) -> String {
    if visited.iter().any(|k| k == key) {
        return String::new();
    }
    let Some((parent, default_dir)) = dirs.get(key) else {
        return String::new();
    };
    visited.push(key.to_string());
    let (source, target) = parse_default_dir(default_dir);
    let name = if target.is_empty() { source } else { target };
    match parent.as_deref() {
        None | Some("") => normalize_root_name(&name),
        Some(p) if p == key => normalize_root_name(&name),
        Some(p) => {
            let parent_path = resolve_dir_path(dirs, p, visited);
            if parent_path.is_empty() {
                normalize_root_name(&name)
            } else {
                format!("{parent_path}/{name}")
            }
        }
    }
}

fn cell_string(row: &[MsiValue], idx: Option<usize>) -> String {
    match idx
        .and_then(|i| row.get(i))
        .cloned()
        .unwrap_or(MsiValue::Null)
    {
        MsiValue::Str(s) => s,
        MsiValue::Int(i) => i.to_string(),
        MsiValue::Null => String::new(),
    }
}

fn cell_int(row: &[MsiValue], idx: Option<usize>) -> i64 {
    match idx
        .and_then(|i| row.get(i))
        .cloned()
        .unwrap_or(MsiValue::Null)
    {
        MsiValue::Int(i) => i,
        MsiValue::Str(s) => s.parse().unwrap_or(0),
        MsiValue::Null => 0,
    }
}

fn to_string(v: &MsiValue) -> String {
    match v {
        MsiValue::Str(s) => s.clone(),
        MsiValue::Int(i) => i.to_string(),
        MsiValue::Null => String::new(),
    }
}

/// Decode an MSI-encoded stream name (port of the Ruby
/// `Constants.decode_stream_name`): unit 0x4840 is a prefix marker;
/// 0x4800..0x4840 encodes one MIME char; 0x3800..0x4800 two.
/// Decode an MSI-encoded stream name; public for diagnostics.
#[must_use]
pub fn decode_stream_name(units: &[u16]) -> String {
    fn mime_char(v: u16) -> char {
        match v {
            0..=9 => char::from(b'0' + v as u8),
            10..=35 => char::from(b'A' + (v - 10) as u8),
            36..=61 => char::from(b'a' + (v - 36) as u8),
            62 => '.',
            _ => '_',
        }
    }
    let mut out = String::new();
    for (i, &ch) in units.iter().enumerate() {
        if (0x3800..0x4800).contains(&ch) {
            let c = ch - 0x3800;
            out.push(mime_char(c & 0x3F));
            out.push(mime_char((c >> 6) & 0x3F));
        } else if (0x4800..0x4840).contains(&ch) {
            out.push(mime_char(ch - 0x4800));
        } else if i == 0 && (ch == 0x4840 || ch == 0x0005) {
            // Prefix marker.
        } else {
            out.push(char::from_u32(u32::from(ch)).unwrap_or('\u{FFFD}'));
        }
    }
    out
}

fn stream_name(prefix: u8, base: &str) -> String {
    // OLE names are UTF-16; the MSI prefix byte precedes the ASCII
    // name, forming a 2-char-ish name like "\x01!".
    let mut units: Vec<u16> = vec![u16::from(prefix)];
    units.extend(
        base.chars()
            .map(|c| u16::try_from(c as u32).unwrap_or(u16::MAX)),
    );
    String::from_utf16_lossy(&units)
}

fn column_type(raw: u16) -> (&'static str, usize) {
    let low = raw & 0xFF;
    let high = (raw >> 8) & 0xFF;
    let type_id = high & 0x7F;
    match type_id {
        1 if low == 2 => ("i2", 2),
        1 => ("i4", 4),
        2 => ("i4", 4),
        _ => ("string", 2),
    }
}

/// Decode one table stream. MSI stores table data **column-major**:
/// every value of column 1 for all rows, then column 2, and so on
/// (the Ruby `table_parser.rb` reads it the same way). Integers mask
/// the nullable high bit (0x7FFF / 0x7FFF_FFFF); strings are 1-based
/// pool references (0 = null).
fn parse_rows(
    data: &[u8],
    columns: &[Column],
    string_at: impl Fn(usize) -> String,
) -> Vec<Vec<MsiValue>> {
    let total: usize = columns.iter().map(|c| c.width).sum();
    if total == 0 {
        return Vec::new();
    }
    let num_rows = data.len() / total;
    let mut rows = vec![Vec::with_capacity(columns.len()); num_rows];
    let mut off = 0usize;
    for col in columns {
        for row in &mut rows {
            let cell = match col.kind.as_str() {
                "i2" => {
                    let v = u16::from_le_bytes([data[off], data[off + 1]]);
                    MsiValue::Int(i64::from(v & 0x7FFF))
                }
                "i4" => {
                    let b: [u8; 4] = data[off..off + 4].try_into().unwrap_or([0; 4]);
                    MsiValue::Int(i64::from(u32::from_le_bytes(b) & 0x7FFF_FFFF))
                }
                _ => {
                    let idx = u16::from_le_bytes([data[off], data[off + 1]]) as usize;
                    if idx == 0 {
                        MsiValue::Null
                    } else {
                        MsiValue::Str(string_at(idx))
                    }
                }
            };
            row.push(cell);
            off += col.width;
        }
    }
    rows
}

impl ArchiveReader for MsiReader {
    fn entries(&mut self) -> Result<Vec<ArchiveEntry>, ArchiveError> {
        self.ole.entries()
    }

    fn read_entry(&mut self, index: usize) -> Result<Vec<u8>, ArchiveError> {
        self.ole.read_entry(index)
    }

    fn read_entry_bounded(
        &mut self,
        index: usize,
        policy: &crate::archive_core::security::SecurityPolicy,
        budget: &crate::archive_core::security::ExtractionBudget,
    ) -> Result<Vec<u8>, ArchiveError> {
        <OleReader as ArchiveReader>::read_entry_bounded(&mut self.ole, index, policy, budget)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn column_types() {
        assert_eq!(column_type(0x0102), ("i2", 2));
        assert_eq!(column_type(0x0104), ("i4", 4));
        assert_eq!(column_type(0x25FF), ("string", 2));
    }
}
