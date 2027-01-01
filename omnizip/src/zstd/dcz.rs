//! RFC 9842 "Dictionary-Compressed Zstandard" (`dcz`) framing.
//!
//! RFC 9842 §5 defines the `dcz` HTTP content encoding as a 40-byte
//! fixed header followed by a Zstandard stream compressed with an
//! external dictionary:
//!
//! ```text
//! Magic_Number (8 bytes)  0x5e 0x2a 0x4d 0x18 0x20 0x00 0x00 0x00
//! SHA_256_Hash (32 bytes) SHA-256 of the external dictionary
//! Zstandard stream        frames compressed with the dictionary as a
//!                         raw content dictionary (RFC 8878 §5)
//! ```
//!
//! The 8-byte magic is a Zstandard skippable frame header: little-endian
//! magic `0x184D2A5E` (the `n = 14` skippable-frame magic) followed by
//! the 32-byte little-endian frame size `0x00000020`. Zstandard
//! decoders that do not know `dcz` therefore skip the header and reach
//! the payload frame directly.
//!
//! The dictionary is a **raw** dictionary (RFC 9842 §2.1.4): it has no
//! `Dictionary_ID`, so its identity is carried by the SHA-256 in the
//! header. [`decode`] verifies that hash against the supplied
//! dictionary, validates that the payload frames are raw-dictionary
//! frames within the RFC's 128 MiB window ceiling, and then decodes
//! with the dictionary as prefix history.
//!
//! ## Example
//!
//! ```
//! use omnizip::zstd::dcz;
//! use omnizip::zstd::ZstdLevel;
//!
//! let dictionary = b"common dictionary content for delta compression ".repeat(16);
//! let plaintext = b"common dictionary content for delta compression!".repeat(16);
//! let wire = dcz::encode(&dictionary, &plaintext, ZstdLevel::Default).unwrap();
//! assert_eq!(&wire[..8], &dcz::MAGIC_BYTES);
//! assert_eq!(dcz::decode(&wire, &dictionary).unwrap(), plaintext);
//! ```

#![forbid(unsafe_code)]

use std::fmt;

use crate::crypto::sha256;
use crate::zstd::constants::{MAGIC_NUMBER, SKIPPABLE_MAGIC_BASE, SKIPPABLE_MAGIC_MASK};
use crate::zstd::frame::{BlockHeader, FrameHeader};
use crate::zstd::{ZstdDecoder, ZstdError, ZstdLevel};

/// The 8-byte RFC 9842 `dcz` magic: Zstandard skippable-frame magic
/// `0x184D2A5E` (LE) plus 32-byte frame size (LE).
pub const MAGIC_BYTES: [u8; 8] = [0x5e, 0x2a, 0x4d, 0x18, 0x20, 0x00, 0x00, 0x00];

/// Fixed `dcz` header length: 8-byte magic + 32-byte SHA-256.
pub const HEADER_LEN: usize = 40;

/// SHA-256 digest length.
pub const HASH_LEN: usize = 32;

/// RFC 9842 §5 window ceiling: a `dcz` stream whose encoded window
/// exceeds 128 MiB may be rejected as a decoding error.
pub const MAX_WINDOW_SIZE: u64 = 128 * 1024 * 1024;

/// Errors from `dcz` header parsing, encoding and decoding.
#[derive(Debug)]
pub enum DczError {
    /// Input is shorter than the 40-byte fixed header.
    TruncatedHeader,
    /// Input does not start with the RFC 9842 `dcz` magic.
    BadMagic,
    /// The header's SHA-256 does not match the supplied dictionary.
    DictionaryMismatch,
    /// A payload frame declares a `Dictionary_ID`. RFC 9842 dictionaries
    /// are raw (content-only) dictionaries and carry no ID.
    NonRawDictionary {
        /// The unexpected dictionary ID.
        dictionary_id: u32,
    },
    /// A payload frame's window exceeds the RFC 9842 limit.
    WindowTooLarge {
        /// Window size encoded in the frame header.
        window_size: u64,
        /// Limit enforced (128 MiB).
        max: u64,
    },
    /// Writer input exceeds the RFC 9842 window ceiling.
    SizeLimitExceeded {
        /// Size of the dictionary or plaintext.
        size: u64,
        /// Limit enforced (128 MiB).
        max: u64,
    },
    /// The Zstandard payload or its framing is invalid.
    Zstd(ZstdError),
}

impl fmt::Display for DczError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TruncatedHeader => write!(
                f,
                "dcz input is shorter than the {HEADER_LEN}-byte header"
            ),
            Self::BadMagic => write!(f, "not an RFC 9842 dcz stream (bad magic)"),
            Self::DictionaryMismatch => write!(
                f,
                "dcz dictionary SHA-256 does not match the supplied dictionary"
            ),
            Self::NonRawDictionary { dictionary_id } => write!(
                f,
                "dcz payload frame declares Dictionary_ID {dictionary_id:#010X}; RFC 9842 requires a raw dictionary"
            ),
            Self::WindowTooLarge { window_size, max } => write!(
                f,
                "dcz payload window size {window_size} exceeds the RFC 9842 limit of {max}"
            ),
            Self::SizeLimitExceeded { size, max } => write!(
                f,
                "dcz input of {size} bytes exceeds the RFC 9842 window ceiling of {max} bytes"
            ),
            Self::Zstd(err) => write!(f, "dcz zstd payload error: {err}"),
        }
    }
}

impl std::error::Error for DczError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Zstd(err) => Some(err),
            _ => None,
        }
    }
}

impl From<ZstdError> for DczError {
    fn from(err: ZstdError) -> Self {
        Self::Zstd(err)
    }
}

/// The 40-byte RFC 9842 `dcz` fixed header: magic + SHA-256 of the
/// external dictionary.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct DczHeader {
    hash: [u8; HASH_LEN],
}

impl DczHeader {
    /// Build a header for `dictionary` by hashing it with SHA-256.
    #[must_use]
    pub fn for_dictionary(dictionary: &[u8]) -> Self {
        Self {
            hash: sha256(dictionary),
        }
    }

    /// The embedded SHA-256 digest of the dictionary.
    #[must_use]
    pub const fn dictionary_hash(&self) -> &[u8; HASH_LEN] {
        &self.hash
    }

    /// Whether `dictionary` hashes to this header's digest.
    #[must_use]
    pub fn matches_dictionary(&self, dictionary: &[u8]) -> bool {
        sha256(dictionary) == self.hash
    }

    /// Serialize the header to its 40 wire bytes.
    #[must_use]
    pub fn to_bytes(&self) -> [u8; HEADER_LEN] {
        let mut out = [0u8; HEADER_LEN];
        out[..8].copy_from_slice(&MAGIC_BYTES);
        out[8..].copy_from_slice(&self.hash);
        out
    }

    /// Parse a `dcz` header from the first 40 bytes of `encoded`.
    ///
    /// # Errors
    ///
    /// Returns [`DczError::TruncatedHeader`] when fewer than 40 bytes
    /// are available and [`DczError::BadMagic`] when the 8-byte magic
    /// does not match RFC 9842.
    pub fn parse(encoded: &[u8]) -> Result<Self, DczError> {
        if encoded.len() < HEADER_LEN {
            return Err(DczError::TruncatedHeader);
        }
        if encoded[..8] != MAGIC_BYTES {
            return Err(DczError::BadMagic);
        }
        let mut hash = [0u8; HASH_LEN];
        hash.copy_from_slice(&encoded[8..HEADER_LEN]);
        Ok(Self { hash })
    }
}

/// Compress `plaintext` into an RFC 9842 `dcz` stream using `dictionary`
/// as the raw content dictionary.
///
/// The output is the 40-byte header (SHA-256 of `dictionary`) followed
/// by a standard Zstandard frame with no `Dictionary_ID`, whose
/// back-references may reach into `dictionary`.
///
/// The writer enforces the RFC 9842 128 MiB ceiling on both the
/// dictionary and the plaintext (the in-house frame header encodes the
/// plaintext length as the window size).
///
/// # Errors
///
/// Returns [`DczError::SizeLimitExceeded`] when the dictionary or
/// plaintext exceeds [`MAX_WINDOW_SIZE`], and [`DczError::Zstd`] on
/// encoder failure.
pub fn encode(dictionary: &[u8], plaintext: &[u8], level: ZstdLevel) -> Result<Vec<u8>, DczError> {
    for size in [dictionary.len(), plaintext.len()] {
        if size as u64 > MAX_WINDOW_SIZE {
            return Err(DczError::SizeLimitExceeded {
                size: size as u64,
                max: MAX_WINDOW_SIZE,
            });
        }
    }
    let header = DczHeader::for_dictionary(dictionary);
    let frame = crate::zstd::encoder::encode_frame_patch_from(
        plaintext,
        level.as_reference_level(),
        dictionary,
    )?;
    let mut out = Vec::with_capacity(HEADER_LEN + frame.len());
    out.extend_from_slice(&header.to_bytes());
    out.extend_from_slice(&frame);
    Ok(out)
}

/// Decode an RFC 9842 `dcz` stream using `dictionary`.
///
/// Verifies the header magic, that the embedded SHA-256 matches
/// `dictionary`, that the payload is a valid Zstandard stream made of
/// raw-dictionary frames (no `Dictionary_ID`) within the 128 MiB window
/// ceiling, and then decodes the frames with `dictionary` as prefix
/// history. Frame content sizes and checksums are verified by the
/// Zstandard decoder.
///
/// # Errors
///
/// Returns [`DczError::TruncatedHeader`] / [`DczError::BadMagic`] /
/// [`DczError::DictionaryMismatch`] for header problems,
/// [`DczError::NonRawDictionary`] / [`DczError::WindowTooLarge`] for
/// payloads outside RFC 9842's raw-dictionary framing, and
/// [`DczError::Zstd`] for a malformed payload.
pub fn decode(encoded: &[u8], dictionary: &[u8]) -> Result<Vec<u8>, DczError> {
    let header = DczHeader::parse(encoded)?;
    if !header.matches_dictionary(dictionary) {
        return Err(DczError::DictionaryMismatch);
    }
    let payload = &encoded[HEADER_LEN..];
    validate_payload(payload)?;
    let mut decoder = ZstdDecoder::new();
    let plain = decoder.decode_stream_with_prefix(payload, dictionary)?;
    Ok(plain)
}

/// Walk every frame in the `dcz` Zstandard payload without decoding
/// block bodies, enforcing the RFC 9842 raw-dictionary and window
/// constraints on each frame.
fn validate_payload(payload: &[u8]) -> Result<(), DczError> {
    let mut rest = payload;
    let mut saw_frame = false;
    while !rest.is_empty() {
        if rest.len() < 4 {
            return Err(DczError::Zstd(ZstdError::Corrupt {
                reason: format!(
                    "trailing {} bytes in dcz zstd payload are not a complete magic",
                    rest.len()
                ),
            }));
        }
        let magic = u32::from_le_bytes([rest[0], rest[1], rest[2], rest[3]]);
        if (magic & SKIPPABLE_MAGIC_MASK) == SKIPPABLE_MAGIC_BASE {
            if rest.len() < 8 {
                return Err(DczError::Zstd(ZstdError::Corrupt {
                    reason: "truncated skippable frame in dcz zstd payload".into(),
                }));
            }
            let size = u32::from_le_bytes([rest[4], rest[5], rest[6], rest[7]]) as usize;
            let end = 8usize.checked_add(size).ok_or_else(|| {
                DczError::Zstd(ZstdError::Corrupt {
                    reason: "skippable frame size overflows usize".into(),
                })
            })?;
            if rest.len() < end {
                return Err(DczError::Zstd(ZstdError::Corrupt {
                    reason: "truncated skippable frame body in dcz zstd payload".into(),
                }));
            }
            rest = &rest[end..];
            continue;
        }
        if magic != MAGIC_NUMBER {
            return Err(DczError::Zstd(ZstdError::Corrupt {
                reason: format!("invalid ZSTD magic {magic:#010X} in dcz payload"),
            }));
        }
        saw_frame = true;
        let (header, mut body) = FrameHeader::parse(&rest[4..])?;
        if let Some(dictionary_id) = header.dictionary_id {
            return Err(DczError::NonRawDictionary { dictionary_id });
        }
        let window_size = if header.single_segment {
            header.content_size.unwrap_or(0)
        } else {
            header.window_size.unwrap_or(0)
        };
        if window_size > MAX_WINDOW_SIZE {
            return Err(DczError::WindowTooLarge {
                window_size,
                max: MAX_WINDOW_SIZE,
            });
        }
        loop {
            let (block, after_header) = BlockHeader::parse(body)?;
            if block.is_reserved() {
                return Err(DczError::Zstd(ZstdError::Corrupt {
                    reason: "reserved block type in dcz zstd frame".into(),
                }));
            }
            let body_len = if block.is_rle() {
                1usize
            } else {
                block.block_size as usize
            };
            let mut advance = body_len;
            if block.last_block && header.has_checksum() {
                advance = advance.checked_add(4).ok_or_else(|| {
                    DczError::Zstd(ZstdError::Corrupt {
                        reason: "block body length overflow in dcz zstd frame".into(),
                    })
                })?;
            }
            if after_header.len() < advance {
                return Err(DczError::Zstd(ZstdError::Corrupt {
                    reason: "truncated block body in dcz zstd frame".into(),
                }));
            }
            body = &after_header[advance..];
            if block.last_block {
                break;
            }
        }
        rest = body;
    }
    if !saw_frame {
        return Err(DczError::Zstd(ZstdError::Corrupt {
            reason: "dcz payload contains no Zstandard frame".into(),
        }));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dictionary() -> Vec<u8> {
        b"shared dictionary content: the quick brown fox jumps over the lazy dog\n".repeat(64)
    }

    fn payload_for(d: &[u8], n: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(n);
        while out.len() < n {
            out.extend_from_slice(d);
        }
        out.truncate(n);
        out
    }

    #[test]
    fn header_layout_and_sha256() {
        // FIPS 180-4 SHA-256("abc").
        let header = DczHeader::for_dictionary(b"abc");
        let expected: [u8; 32] = [
            0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d, 0xae,
            0x22, 0x23, 0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10, 0xff, 0x61,
            0xf2, 0x00, 0x15, 0xad,
        ];
        assert_eq!(header.dictionary_hash(), &expected);
        let bytes = header.to_bytes();
        assert_eq!(bytes.len(), HEADER_LEN);
        assert_eq!(&bytes[..8], &MAGIC_BYTES);
        assert_eq!(&bytes[8..], &expected);
        // The magic is a zstd skippable frame header: 0x184D2A5E, len 32.
        assert_eq!(&MAGIC_BYTES[..4], &0x184D_2A5Eu32.to_le_bytes());
        assert_eq!(&MAGIC_BYTES[4..8], &32u32.to_le_bytes());
        assert_eq!(DczHeader::parse(&bytes).unwrap(), header);
        assert!(header.matches_dictionary(b"abc"));
        assert!(!header.matches_dictionary(b"other"));
    }

    #[test]
    fn header_parse_errors() {
        assert!(matches!(
            DczHeader::parse(&[0u8; 39]),
            Err(DczError::TruncatedHeader)
        ));
        let mut bad = DczHeader::for_dictionary(b"abc").to_bytes().to_vec();
        bad[0] ^= 0xFF;
        assert!(matches!(DczHeader::parse(&bad), Err(DczError::BadMagic)));
    }

    #[test]
    fn round_trip_and_dictionary_mismatch() {
        let d = dictionary();
        let plain = payload_for(&d, d.len() + 1_000);
        let wire = encode(&d, &plain, ZstdLevel::Default).expect("encode");
        assert_eq!(&wire[..8], &MAGIC_BYTES);
        assert_eq!(decode(&wire, &d).expect("decode"), plain);
        assert!(matches!(
            decode(&wire, b"other dictionary"),
            Err(DczError::DictionaryMismatch)
        ));
    }

    #[test]
    fn rejects_non_raw_dictionary_frames() {
        // Magic + descriptor: FCS_flag=0, single_segment=0, checksum=0,
        // Dictionary_ID_flag=1 (1-byte ID). Window descriptor 0x00
        // (1 KiB), ID 7, empty last raw block.
        let frame = [
            0x28, 0xB5, 0x2F, 0xFD, // zstd magic
            0x01, 0x00, 0x07, // descriptor, window, dict id
            0x01, 0x00, 0x00, // last raw block, size 0
        ];
        let d = dictionary();
        let header = DczHeader::for_dictionary(&d).to_bytes();
        let mut wire = header.to_vec();
        wire.extend_from_slice(&frame);
        assert!(matches!(
            decode(&wire, &d),
            Err(DczError::NonRawDictionary { dictionary_id: 7 })
        ));
    }

    #[test]
    fn rejects_window_over_rfc_limit() {
        // Magic + descriptor 0x00 (FCS_flag=0, single_segment=0, no
        // checksum, no dict id); window descriptor exponent 18 →
        // window_log 28 (256 MiB), mantissa 0; empty last raw block.
        let frame = [
            0x28,
            0xB5,
            0x2F,
            0xFD, // zstd magic
            0x00,
            18u8 << 3,
            0x01,
            0x00,
            0x00,
        ];
        let d = dictionary();
        let header = DczHeader::for_dictionary(&d).to_bytes();
        let mut wire = header.to_vec();
        wire.extend_from_slice(&frame);
        assert!(matches!(
            decode(&wire, &d),
            Err(DczError::WindowTooLarge {
                window_size: 268_435_456,
                ..
            })
        ));
    }

    #[test]
    fn rejects_empty_payload_and_accepts_extra_skippable() {
        let d = dictionary();
        let plain = payload_for(&d, d.len());
        let wire = encode(&d, &plain, ZstdLevel::Fastest).expect("encode");
        let header = &wire[..HEADER_LEN];
        // Empty payload after a valid header.
        let empty = header.to_vec();
        assert!(matches!(decode(&empty, &d), Err(DczError::Zstd(_))));

        // A skippable frame between the header and the payload is legal.
        let mut with_skip = header.to_vec();
        with_skip.extend_from_slice(&0x184D_2A5Fu32.to_le_bytes());
        with_skip.extend_from_slice(&3u32.to_le_bytes());
        with_skip.extend_from_slice(&[0xAA, 0xBB, 0xCC]);
        with_skip.extend_from_slice(&wire[HEADER_LEN..]);
        assert_eq!(decode(&with_skip, &d).expect("decode"), plain);
    }
}
