//! Visware LLC ZIP Extractor Encryption (ZEE) — APPNOTE 6.3.11 method
//! 91 and extra field 0x9101.
//!
//! APPNOTE defines the container layout (a 2-byte signature `"ZE"`, the
//! suite id, the real compression method and the real general-purpose
//! flags) but no public decryption algorithm: the payload of a method 91
//! entry is an externally specified authenticated encrypted container.
//! Omnizip therefore parses and validates the 0x9101 field so callers
//! get a precise [`ArchiveError::UnsupportedFeature`] instead of a
//! generic "method 91 not supported" or a bogus AES attempt.
#![forbid(unsafe_code)]

use crate::archive_core::ArchiveError;

/// Extra-field header id for the ZEE block.
pub const ZEE_EXTRA_TAG: u16 = 0x9101;
/// Compression method marking a ZEE encrypted regular file.
pub const METHOD_ZEE: u16 = 91;
/// Suite id for the ZEE-1 structure defined in APPNOTE 6.3.11.
pub const SUITE_ZEE1: u16 = 1;
/// Size of the 0x9101 body: signature (2) + suite (2) + method (2) +
/// flags (2).
pub const ZEE_EXTRA_BODY_SIZE: usize = 8;

/// The parsed 0x9101 ZEE extra field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ZeeInfo {
    /// `SuiteID`; 1 is the ZEE-1 structure from APPNOTE 6.3.11.
    pub suite_id: u16,
    /// The compression method applied before encryption.
    pub method: u16,
    /// The general-purpose flag bits 1 and 2 for the inner method.
    pub flags: u16,
}

/// Parse the body of a 0x9101 extra field (the 8 bytes after the
/// 4-byte id/size header).
///
/// # Errors
///
/// [`ArchiveError::InvalidArchive`] when the body is not exactly 8 bytes
/// or does not start with the `"ZE"` signature.
pub fn parse_extra(body: &[u8]) -> Result<ZeeInfo, ArchiveError> {
    if body.len() != ZEE_EXTRA_BODY_SIZE {
        return Err(ArchiveError::InvalidArchive(format!(
            "ZEE 0x9101 extra field must be 8 bytes, got {}",
            body.len()
        )));
    }
    if &body[0..2] != b"ZE" {
        return Err(ArchiveError::InvalidArchive(
            "ZEE 0x9101 extra field missing the ZE signature".into(),
        ));
    }
    Ok(ZeeInfo {
        suite_id: u16::from_le_bytes([body[2], body[3]]),
        method: u16::from_le_bytes([body[4], body[5]]),
        flags: u16::from_le_bytes([body[6], body[7]]),
    })
}

/// Serialize the 0x9101 extra header + body (fixtures and tests).
#[must_use]
pub fn extra_bytes(suite_id: u16, method: u16, flags: u16) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + ZEE_EXTRA_BODY_SIZE);
    out.extend_from_slice(&ZEE_EXTRA_TAG.to_le_bytes());
    out.extend_from_slice(&(ZEE_EXTRA_BODY_SIZE as u16).to_le_bytes());
    out.extend_from_slice(b"ZE");
    out.extend_from_slice(&suite_id.to_le_bytes());
    out.extend_from_slice(&method.to_le_bytes());
    out.extend_from_slice(&flags.to_le_bytes());
    out
}

/// The explicit boundary error for a method 91 entry.
#[must_use]
pub fn unsupported_reason(info: Option<&ZeeInfo>, extra_present: bool) -> String {
    let detail = match info {
        Some(info) if info.suite_id == SUITE_ZEE1 => format!(
            "ZEE-1 container (inner method {}, flags {:#06x}); ",
            info.method, info.flags
        ),
        Some(info) => format!(
            "ZEE suite {} container (inner method {}, flags {:#06x}); ",
            info.suite_id, info.method, info.flags
        ),
        None if extra_present => "0x9101 extra field present; ".to_string(),
        None => "no 0x9101 ZEE extra field present; ".to_string(),
    };
    format!(
        "ZIP method 91 is Visware LLC ZIP Extractor Encryption (ZEE) \
         encrypted container: {detail}APPNOTE 6.3.11 records only the \
         container layout, while decryption requires the external ZEE \
         specification and is not implemented"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extra_round_trip() {
        let bytes = extra_bytes(1, 8, 0x0006);
        assert_eq!(&bytes[0..2], &ZEE_EXTRA_TAG.to_le_bytes());
        assert_eq!(&bytes[2..4], &8u16.to_le_bytes());
        let info = parse_extra(&bytes[4..]).unwrap();
        assert_eq!(info.suite_id, 1);
        assert_eq!(info.method, 8);
        assert_eq!(info.flags, 6);
    }

    #[test]
    fn rejects_truncated_or_bad_signature() {
        assert!(parse_extra(b"ZE\x01\x00").is_err());
        assert!(parse_extra(b"XX\x01\x00\x08\x00\x00\x00").is_err());
    }

    #[test]
    fn reason_names_external_boundary() {
        let reason = unsupported_reason(
            Some(&ZeeInfo {
                suite_id: 1,
                method: 8,
                flags: 0,
            }),
            true,
        );
        assert!(reason.contains("method 91"));
        assert!(reason.contains("Visware"));
        assert!(reason.contains("external ZEE specification"));
    }
}
