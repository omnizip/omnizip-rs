//! Shared helpers for the archive-parser fuzz targets.
//!
//! Every target calls public omnizip APIs on arbitrary bytes; errors
//! are expected, panics are the finding. Reads are capped so a random
//! header declaring a multi-gigabyte entry cannot OOM the fuzzer.

use omnizip::archive_core::ArchiveReader;

/// Maximum decompressed entry size the targets actually materialize.
pub const MAX_DECODED: u64 = 1 << 20;
/// Maximum entries walked per input.
pub const MAX_ENTRIES: usize = 16;

/// Parse entries and read small ones through the shared `ArchiveReader`
/// trait. Never panics on malformed input (that is the invariant under
/// test).
pub fn exercise_reader<R: ArchiveReader>(mut reader: R) {
    let Ok(entries) = reader.entries() else {
        return;
    };
    for (index, entry) in entries.iter().take(MAX_ENTRIES).enumerate() {
        let _ = &entry.name;
        let _ = entry.size;
        let _ = &entry.kind;
        if entry.size.is_some_and(|size| size <= MAX_DECODED) {
            let _ = reader.read_entry(index);
        }
    }
}
