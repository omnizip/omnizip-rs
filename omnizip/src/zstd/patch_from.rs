//! Zstandard patch-from / prefix compression API.
//!
//! `patch-from` compresses a `target` against a known `base`: the base
//! bytes are presented to the match finder as a raw-content dictionary
//! prefix (RFC 8878 §5 "raw content dictionary"), so unchanged runs in
//! the target become cheap back-references into the base instead of
//! literals. The output is a standard Zstandard frame with
//! `Dictionary_ID_flag = 0` (no `Dictionary_ID`), `Frame_Content_Size`
//! equal to the target length, and a content checksum over the target.
//! Any conformant decoder primed with the same base decodes it:
//!
//! - [`decompress_patch_from`] in this crate,
//! - `zstd -d -D base patch.zst`,
//! - `zstd -d --patch-from=base patch.zst`.
//!
//! The frame is **not** decodable without the base: back-references
//! into the prefix resolve outside the frame's own output and fail
//! (offset out of range or checksum mismatch). Use [`compress_warm`](crate::zstd::compress_warm)
//! instead when the prior content must be carried inside a
//! standalone frame.
//!
//! ## Relationship to `compress_with_dict`
//!
//! [`compress_with_dict`](crate::zstd::compress_with_dict) wraps a
//! [`ZstdDictionary`](crate::zstd::ZstdDictionary) and writes its
//! numeric `Dictionary_ID` into the frame header; patch-from is the
//! dictionary-ID-free raw-prefix shape that `zstd --patch-from` uses,
//! identified on the wire by the external base bytes (or, in HTTP
//! dictionary transport, by the SHA-256 in the RFC 9842 DCZ header).
//!
//! ## Example
//!
//! ```
//! use omnizip::zstd::{compress_patch_from, decompress_patch_from, ZstdLevel};
//!
//! let base = b"the quick brown fox jumps over the lazy dog".repeat(64);
//! let mut target = base.clone();
//! target.extend_from_slice(b" - patched tail");
//! let patch = compress_patch_from(&base, &target, ZstdLevel::Default).unwrap();
//! let plain = decompress_patch_from(&patch, &base).unwrap();
//! assert_eq!(plain, target);
//! ```

#![forbid(unsafe_code)]

use crate::zstd::{ZstdDecoder, ZstdError, ZstdLevel};

/// Compress `target` as a patch against `base` at `level`.
///
/// Returns a complete Zstandard frame appropriate for any decoder
/// primed with `base` as a raw-content dictionary (see the
/// [module docs](self)).
///
/// # Errors
///
/// Returns [`ZstdError::Corrupt`] on internal encoder failures.
pub fn compress_patch_from(
    base: &[u8],
    target: &[u8],
    level: ZstdLevel,
) -> Result<Vec<u8>, ZstdError> {
    crate::zstd::encoder::encode_frame_patch_from(target, level.as_reference_level(), base)
}

/// Decompress a patch-from frame produced by [`compress_patch_from`]
/// (or by `zstd --patch-from=base` / `zstd -D base`) using `base` as
/// the dictionary prefix.
///
/// The returned bytes are the target plaintext (the base prefix is
/// stripped internally). The frame's declared content size and
/// content checksum (when present) are verified by the decoder.
///
/// # Errors
///
/// Returns [`ZstdError::Corrupt`] when the patch is malformed, was
/// compressed against a different base (checksum mismatch, or a
/// back-reference that no longer resolves), or when the base is too
/// short for its back-references.
pub fn decompress_patch_from(patch: &[u8], base: &[u8]) -> Result<Vec<u8>, ZstdError> {
    let mut decoder = ZstdDecoder::new();
    decoder.decode_stream_with_prefix(patch, base)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::zstd::constants::MAGIC_BYTES;
    use crate::zstd::frame::FrameHeader;

    fn base_corpus(len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        let mut x: u64 = 0x1033_5EED_1234_ABCD;
        for i in 0..len {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            // A mix of structured text and pseudo-random bytes so the
            // patch exercises both literal and match paths.
            if i % 64 == 63 {
                out.push(b'\n');
            } else if (x & 3) == 0 {
                out.extend_from_slice(format!("row{:06}:", i % 100_000).as_bytes());
            } else {
                out.push((x >> 24) as u8);
            }
        }
        out.truncate(len);
        out
    }

    #[test]
    fn round_trips_across_levels() {
        let base = base_corpus(40_000);
        let mut target = base.clone();
        for i in (1_000..target.len()).step_by(9_000) {
            target[i] ^= 0xA5;
        }
        target.extend_from_slice(b"appended tail block\n".repeat(20).as_slice());

        for level in [
            ZstdLevel::Fastest,
            ZstdLevel::Fast,
            ZstdLevel::Default,
            ZstdLevel::Better,
            ZstdLevel::Best,
        ] {
            let patch = compress_patch_from(&base, &target, level).expect("compress");
            let plain = decompress_patch_from(&patch, &base).expect("decompress");
            assert_eq!(plain, target, "level {level:?}");
            let full = crate::zstd::compress(&target, level).expect("full");
            assert!(
                patch.len() * 4 < full.len(),
                "level {level:?}: patch {} bytes vs full {} bytes — prefix not used",
                patch.len(),
                full.len()
            );
        }
    }

    #[test]
    fn header_is_raw_dictionary_with_target_fcs() {
        let base = base_corpus(20_000);
        let target = base[..10_000].to_vec();
        let patch = compress_patch_from(&base, &target, ZstdLevel::Default).expect("compress");
        assert_eq!(&patch[..4], &MAGIC_BYTES);
        let (header, _) = FrameHeader::parse(&patch[4..]).expect("header");
        assert!(
            header.dictionary_id.is_none(),
            "patch-from frames carry no Dictionary_ID (raw dictionary)"
        );
        assert_eq!(header.dictionary_id_flag, 0);
        assert_eq!(header.content_size, Some(target.len() as u64));
        assert!(header.has_checksum());
    }

    #[test]
    fn patch_is_much_smaller_than_a_full_frame() {
        let base = base_corpus(48_000);
        let mut target = base.clone();
        for i in (500..target.len()).step_by(12_000) {
            target[i] = target[i].wrapping_add(1);
        }
        target.extend_from_slice(b"small appended tail");
        let patch =
            compress_patch_from(&base, &target, ZstdLevel::Default).expect("patch compress");
        let full = crate::zstd::compress(&target, ZstdLevel::Default).expect("full compress");
        assert!(
            patch.len() * 4 < full.len(),
            "patch {} bytes vs full frame {} bytes",
            patch.len(),
            full.len()
        );
    }

    #[test]
    fn wrong_or_empty_base_fails() {
        let base = base_corpus(32_000);
        // Target is a non-repetitive mid-base slice, so the only good
        // parse is a back-reference into the prefix.
        let target = base[8_000..12_000].to_vec();
        let patch = compress_patch_from(&base, &target, ZstdLevel::Default).expect("compress");
        assert!(
            patch.len() * 2 < target.len(),
            "patch {} bytes vs target {} bytes — prefix was not used",
            patch.len(),
            target.len()
        );
        assert!(decompress_patch_from(&patch, &[]).is_err());
        let mut wrong = base.clone();
        wrong[8_000..12_000].reverse();
        assert!(decompress_patch_from(&patch, &wrong).is_err());
        // The patch must not decode standalone without a base.
        assert!(crate::zstd::decompress(&patch, u32::MAX).is_err());
    }

    #[test]
    fn empty_base_and_empty_target() {
        let target = b"no base, plain frame".to_vec();
        let patch = compress_patch_from(&[], &target, ZstdLevel::Default).expect("compress");
        assert_eq!(decompress_patch_from(&patch, &[]).expect("decode"), target);
        assert_eq!(
            crate::zstd::decompress(&patch, u32::MAX).expect("standalone"),
            target
        );

        let base = base_corpus(4_096);
        let empty = compress_patch_from(&base, &[], ZstdLevel::Default).expect("compress empty");
        assert_eq!(
            decompress_patch_from(&empty, &base).expect("decode"),
            Vec::<u8>::new()
        );
    }

    #[test]
    fn output_is_deterministic() {
        let base = base_corpus(24_000);
        let mut target = base.clone();
        target.extend_from_slice(b"tail");
        let a = compress_patch_from(&base, &target, ZstdLevel::Default).expect("a");
        let b = compress_patch_from(&base, &target, ZstdLevel::Default).expect("b");
        assert_eq!(a, b);
    }
}
