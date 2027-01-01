//! RPM reader — port of the Ruby `formats/rpm.rb` Reader: lead +
//! signature header (8-aligned) + main header, then the compressed
//! CPIO payload decoded through the registered codecs. File paths
//! come from the basenames/dirindexes/dirnames triple.
#![forbid(unsafe_code)]

use crate::archive_core::security::SecurityPolicy;
use crate::archive_core::{ArchiveEntry, ArchiveError, ArchiveReader};
use crate::cpio::CpioReader;
use crate::rpm::{parse_header, parse_lead, tags, Lead, RpmHeader, HEADER_SIGNED_TYPE};
use std::path::Path;

/// Reads an RPM package held in memory.
pub struct RpmReader {
    data: Vec<u8>,
    pub lead: Lead,
    pub signature: Option<RpmHeader>,
    pub header: RpmHeader,
    payload_offset: usize,
    /// Lazily decompressed cpio: (entry list, per-index data).
    payload: Option<(Vec<ArchiveEntry>, Vec<Vec<u8>>)>,
    /// Bounded-read policy for payload decompression; `None` keeps the
    /// permissive legacy behavior of `from_bytes` / `open`.
    policy: Option<SecurityPolicy>,
}

impl RpmReader {
    /// Parse an RPM from raw bytes.
    ///
    /// # Errors
    ///
    /// [`ArchiveError::InvalidArchive`] on structure problems.
    pub fn from_bytes(data: &[u8]) -> Result<Self, ArchiveError> {
        let lead = parse_lead(data)?;
        let mut offset = crate::rpm::LEAD_SIZE;

        let mut signature = None;
        if lead.signature_type == HEADER_SIGNED_TYPE {
            let (sig, len) = parse_header(data, offset)?;
            let pad = (8 - (len % 8)) % 8;
            offset += len + pad;
            signature = Some(sig);
        }
        let (header, hlen) = parse_header(data, offset)?;
        offset += hlen;

        Ok(Self {
            data: data.to_vec(),
            lead,
            signature,
            header,
            payload_offset: offset,
            payload: None,
            policy: None,
        })
    }

    /// Parse an RPM from raw bytes and apply a bounded-read policy.
    ///
    /// The compressed CPIO payload is decompressed with the policy's
    /// stream-output limit (per-entry / total / ratio), so a tiny RPM
    /// carrying a compression bomb is rejected before its expansion is
    /// allocated.
    ///
    /// # Errors
    ///
    /// Parse errors, or [`ArchiveError::Security`] on a budget breach.
    pub fn from_bytes_with_policy(
        data: &[u8],
        policy: &SecurityPolicy,
    ) -> Result<Self, ArchiveError> {
        let mut reader = Self::from_bytes(data)?;
        reader.policy = Some(policy.clone());
        Ok(reader)
    }

    /// Apply (or replace) the bounded-read policy.
    pub fn set_policy(&mut self, policy: &SecurityPolicy) {
        self.policy = Some(policy.clone());
    }

    /// Open an RPM from disk.
    ///
    /// # Errors
    ///
    /// IO or structure errors.
    pub fn open(path: &Path) -> Result<Self, ArchiveError> {
        let data = std::fs::read(path).map_err(|e| ArchiveError::io("read", path, e))?;
        Self::from_bytes(&data)
    }

    /// Package metadata (`ozip`-facing summary of the Ruby `info`).
    #[must_use]
    pub fn package_info(&self) -> PackageInfo {
        let get_str = |t: u32| {
            self.header
                .get(t)
                .and_then(crate::rpm::TagValue::as_str)
                .unwrap_or("")
                .to_string()
        };
        PackageInfo {
            name: get_str(tags::NAME),
            version: get_str(tags::VERSION),
            release: get_str(tags::RELEASE),
            arch: get_str(tags::ARCH),
            summary: get_str(tags::SUMMARY),
            description: get_str(tags::DESCRIPTION),
            license: get_str(tags::LICENSE),
            vendor: get_str(tags::VENDOR),
            build_time: self
                .header
                .get(tags::BUILDTIME)
                .and_then(crate::rpm::TagValue::as_u32)
                .unwrap_or(0),
        }
    }

    /// The payload compressor name tag ("gzip", "bzip2", "xz",
    /// "zstd"). When the tag is absent (uncompressed payloads), the
    /// raw bytes are sniffed — falling back to raw CPIO.
    #[must_use]
    pub fn payload_compressor(&self) -> String {
        if let Some(name) = self
            .header
            .get(tags::PAYLOADCOMPRESSOR)
            .and_then(crate::rpm::TagValue::as_str)
        {
            return name.to_string();
        }
        let raw = self.raw_payload();
        match crate::archive_core::detect::detect_format(raw) {
            crate::archive_core::detect::FormatKind::Gzip => "gzip".into(),
            crate::archive_core::detect::FormatKind::Bzip2 => "bzip2".into(),
            crate::archive_core::detect::FormatKind::Xz => "xz".into(),
            crate::archive_core::detect::FormatKind::Zstd => "zstd".into(),
            _ => "none".into(),
        }
    }

    fn load_payload(&mut self) -> Result<(), ArchiveError> {
        if self.payload.is_some() {
            return Ok(());
        }
        let raw = self
            .data
            .get(self.payload_offset..)
            .ok_or_else(|| ArchiveError::InvalidArchive("RPM payload missing".into()))?;
        let limit = self
            .policy
            .as_ref()
            .and_then(|p| p.stream_output_limit(raw.len() as u64))
            .map(|l| usize::try_from(l).unwrap_or(usize::MAX));
        let compressor = self.payload_compressor();
        let decompressed = match compressor.as_str() {
            "gzip" => match limit {
                Some(cap) => crate::archive_core::formats::gzip::decompress_with_limit(raw, cap),
                None => crate::archive_core::formats::gzip::decompress(raw),
            }
            .map_err(|e| payload_codec_error("gzip", e))?,
            "bzip2" => match limit {
                Some(cap) => {
                    crate::archive_core::formats::bzip2_file::decompress_with_limit(raw, cap)
                }
                None => crate::archive_core::formats::bzip2_file::decompress(raw),
            }
            .map_err(|e| payload_codec_error("bzip2", e))?,
            "xz" | "lzma" => match limit {
                Some(cap) => crate::lzma::xz_decompress_with_limit(raw, cap)
                    .map_err(|e| payload_codec_error("xz", e))?,
                None => {
                    crate::lzma::xz_decompress(raw).map_err(|e| payload_codec_error("xz", e))?
                }
            },
            "zstd" => match limit {
                Some(cap) => crate::zstd::decompress_with_limit(raw, cap)
                    .map_err(|e| payload_codec_error("zstd", e))?,
                None => crate::zstd::decompress(raw, u32::MAX)
                    .map_err(|e| payload_codec_error("zstd", e))?,
            },
            "none" => {
                if let Some(cap) = limit {
                    if raw.len() > cap {
                        return Err(ArchiveError::Security(format!(
                            "RPM payload is {} bytes, over the {cap}-byte read limit",
                            raw.len()
                        )));
                    }
                }
                raw.to_vec()
            }
            other => {
                return Err(ArchiveError::UnsupportedFeature {
                    reason: format!("payload compressor '{other}' not supported"),
                });
            }
        };
        let mut cpio = CpioReader::from_bytes(&decompressed)?;
        let mut entries = cpio.entries()?;
        let mut bodies = Vec::with_capacity(entries.len());
        for i in 0..entries.len() {
            bodies.push(cpio.read_entry(i)?);
        }
        // cpio payload paths are conventionally "./usr/…"; the Ruby
        // handler contract (paths built from the header's DIRNAMES +
        // BASENAMES) is ABSOLUTE — "/usr/…". Normalize the cpio names
        // to that shape: strip the "./" prefix, ensure one leading
        // "/".
        for entry in &mut entries {
            let name = entry.name.strip_prefix("./").unwrap_or(&entry.name);
            entry.name = if name.starts_with('/') {
                name.to_string()
            } else {
                format!("/{name}")
            };
        }
        self.payload = Some((entries, bodies));
        Ok(())
    }

    /// Raw (still-compressed) payload bytes.
    #[must_use]
    pub fn raw_payload(&self) -> &[u8] {
        self.data.get(self.payload_offset..).unwrap_or(&[])
    }
}

/// Package metadata summary (the Ruby `Rpm.info` shape).
#[derive(Clone, Debug)]
pub struct PackageInfo {
    pub name: String,
    pub version: String,
    pub release: String,
    pub arch: String,
    pub summary: String,
    pub description: String,
    pub license: String,
    pub vendor: String,
    pub build_time: u32,
}

fn payload_codec_error(prefix: &str, err: impl std::fmt::Display) -> ArchiveError {
    let msg = err.to_string();
    if msg.contains("-byte limit") {
        ArchiveError::Security(format!("{prefix} payload: {msg}"))
    } else {
        ArchiveError::InvalidArchive(format!("{prefix} payload: {msg}"))
    }
}

impl ArchiveReader for RpmReader {
    fn entries(&mut self) -> Result<Vec<ArchiveEntry>, ArchiveError> {
        self.load_payload()?;
        let (entries, _) = self.payload.as_ref().expect("loaded");
        Ok(entries.clone())
    }

    fn read_entry(&mut self, index: usize) -> Result<Vec<u8>, ArchiveError> {
        self.load_payload()?;
        let (_, bodies) = self.payload.as_ref().expect("loaded");
        bodies
            .get(index)
            .cloned()
            .ok_or_else(|| ArchiveError::InvalidArchive(format!("no entry {index}")))
    }

    fn set_extraction_policy(&mut self, policy: &SecurityPolicy) -> Result<(), ArchiveError> {
        if self.policy.is_none() {
            self.policy = Some(policy.clone());
        }
        Ok(())
    }

    fn read_entry_bounded(
        &mut self,
        index: usize,
        policy: &SecurityPolicy,
        budget: &crate::archive_core::security::ExtractionBudget,
    ) -> Result<Vec<u8>, ArchiveError> {
        self.load_payload()?;
        let limit = budget.remaining_stream_limit(policy);
        let name = self
            .payload
            .as_ref()
            .and_then(|(entries, _)| entries.get(index))
            .map(|e| e.name.clone())
            .ok_or_else(|| ArchiveError::InvalidArchive(format!("no entry {index}")))?;
        let body = self
            .payload
            .as_ref()
            .and_then(|(_, bodies)| bodies.get(index))
            .ok_or_else(|| ArchiveError::InvalidArchive(format!("no entry {index}")))?;
        crate::archive_core::ensure_within_limit(&name, body.len() as u64, limit)?;
        Ok(body.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::archive_core::{ArchiveReader as _, ArchiveWriter as _, WriteOptions};

    #[test]
    fn rejects_non_rpm() {
        assert!(RpmReader::from_bytes(b"definitely not an rpm").is_err());
    }

    /// Real-world rpms carry "./usr/…" cpio names; the user-facing
    /// entry contract (the Ruby handler, built from the header's
    /// DIRNAMES/BASENAMES) is ABSOLUTE "/usr/…". Regression gate for
    /// the payload normalization.
    #[test]
    fn payload_names_strip_dot_slash_prefix() {
        use crate::rpm::writer::{PayloadCompression, RpmWriter};

        let opts = WriteOptions::deterministic().with_mtime(1_700_000_000);
        let mut w = RpmWriter::new("dotted", "1.0", "1");
        w.add_file(
            &crate::archive_core::NewEntry::file("./usr/lib/dotted.txt", &opts),
            b"dotted payload\n",
            &opts,
        )
        .unwrap();
        let bytes = w.finish_bytes(&opts).unwrap();

        let mut r = RpmReader::from_bytes(&bytes).unwrap();
        let names: Vec<String> = r.entries().unwrap().into_iter().map(|e| e.name).collect();
        assert!(
            names.contains(&"/usr/lib/dotted.txt".to_string()),
            "expected stripped name, got {names:?}"
        );
        assert!(
            !names.iter().any(|n| n.starts_with("./")),
            "no entry name may keep the ./ prefix: {names:?}"
        );
        let idx = names
            .iter()
            .position(|n| n == "/usr/lib/dotted.txt")
            .unwrap();
        assert_eq!(r.read_entry(idx).unwrap(), b"dotted payload\n");
    }
}
