//! Archive magic-byte detection, mirroring the Ruby extraction reference.

/// Signature: (offset, magic, format name).
pub const SIGNATURES: &[(&str, usize, &[u8])] = &[
    ("cab", 0, b"MSCF\x00\x00\x00\x00"),
    ("xz", 0, b"\xFD7zXZ\x00"),
    ("gzip", 0, b"\x1F\x8B"),
    ("tar", 257, b"ustar"),
    ("seven_zip", 0, b"7z\xBC\xAF\x27\x1C"),
    ("zip", 0, b"PK\x03\x04"),
    ("ole", 0, b"\xD0\xCF\x11\xE0\xA1\xB1\x1A\xE1"),
    ("xar", 0, b"xar!"),
    ("rpm", 0, b"\xED\xAB\xEE\xDB"),
    ("cpio", 0, b"070707"),
    ("cpio", 0, b"070701"),
    ("cpio", 0, b"070702"),
    ("ar", 0, b"!<arch>\n"),
    ("lha", 2, b"-lh0-"),
    ("lha", 2, b"-lh5-"),
    ("lha", 2, b"-lh6-"),
    ("lha", 2, b"-lh7-"),
    ("lha", 2, b"-lhd-"),
    ("lha", 2, b"-lz4-"),
    ("warc", 0, b"WARC/"),
    ("exe", 0, b"MZ"),
];

/// Detect the archive type of `data`, or `None` when it is not an archive
/// this crate handles.
pub fn detect_bytes(data: &[u8]) -> Option<&'static str> {
    SIGNATURES
        .iter()
        .find(|(_, offset, magic)| {
            data.len() >= offset + magic.len() && &data[*offset..offset + magic.len()] == *magic
        })
        .map(|(name, _, _)| *name)
}
