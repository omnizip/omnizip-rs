//! Codec identifiers and the Codec trait.
//!
//! Codec ids are u16 to accommodate the full omnizip-rs portfolio (>256
//! entries once every filter variant and newer algorithm is registered).
//! `LimniFS`'s wire-format u8 codec byte maps to a [`CodecId`] at the
//! integration boundary.

use crate::codecs::capabilities::Capabilities;
use crate::codecs::error::OmnizipError;
use crate::codecs::level::CompressionLevel;
use crate::codecs::options::Options;
use crate::codecs::profile::{Profile, ProfileKind};

/// Strongly-typed codec identifier. The inner u16 is opaque; construct
/// via the `CODEC_*` constants on this struct.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct CodecId(u16);

impl CodecId {
    /// Construct a `CodecId` from a raw u16. Intended for codec crates
    /// registering their id; callers should use the named constants below.
    #[must_use]
    pub const fn new(raw: u16) -> Self {
        Self(raw)
    }

    /// Raw u16 value, for serialisation at integration boundaries.
    #[must_use]
    pub const fn as_u16(self) -> u16 {
        self.0
    }

    // --- Assigned codec ids (allocate in task README order) ---

    /// 0x0000: store (no compression).
    pub const STORE: CodecId = Self::new(0x0000);
    /// 0x0001: LZ4 fast.
    pub const LZ4: CodecId = Self::new(0x0001);
    /// 0x0002: Zstandard.
    pub const ZSTD: CodecId = Self::new(0x0002);
    /// 0x0003: LZMA / LZMA2 / XZ.
    pub const LZMA: CodecId = Self::new(0x0003);
    /// 0x0004: Brotli.
    pub const BROTLI: CodecId = Self::new(0x0004);
    /// 0x0005: DEFLATE (RFC 1951).
    pub const DEFLATE: CodecId = Self::new(0x0005);
    /// 0x0006: DEFLATE64 (extended 64 KiB DEFLATE).
    pub const DEFLATE64: CodecId = Self::new(0x0006);
    /// 0x0007: bzip2.
    pub const BZIP2: CodecId = Self::new(0x0007);
    /// 0x0008: `PPMd7`.
    pub const PPMD7: CodecId = Self::new(0x0008);
    /// 0x0009: `PPMd8`.
    pub const PPMD8: CodecId = Self::new(0x0009);
    /// 0x000A: Snappy.
    pub const SNAPPY: CodecId = Self::new(0x000A);
    /// 0x000B: libdeflate (DEFLATE-compatible, faster).
    pub const LIBDEFLATE: CodecId = Self::new(0x000B);
    /// 0x000C: LZ4 HC (high-compression variant).
    pub const LZ4_HC: CodecId = Self::new(0x000C);
    /// 0x000D: Reserved (was previously used by GLZA and ZPAQ — collision fixed).
    pub const RESERVED_0D: CodecId = Self::new(0x000D);
    /// 0x000E: Reserved.
    pub const RESERVED_0E: CodecId = Self::new(0x000E);
    /// 0x000F: Reserved.
    pub const RESERVED_0F: CodecId = Self::new(0x000F);
    /// 0x0010: FSST (Fast Static Symbol Table).
    pub const FSST: CodecId = Self::new(0x0010);
    /// 0x0011: Rice++ (`DwarFS` ricepp).
    pub const RICEPP: CodecId = Self::new(0x0011);
    /// 0x0012: FLAC audio.
    pub const FLAC: CodecId = Self::new(0x0012);
    /// 0x0013: BLOSC2 container.
    pub const BLOSC: CodecId = Self::new(0x0013);
    /// 0x0014: GLZA (grammar-based LZ).
    pub const GLZA: CodecId = Self::new(0x0014);
    /// 0x0015: ZPAQ (context-mixing archival).
    pub const ZPAQ: CodecId = Self::new(0x0015);
    /// 0x0016: bzip3 (BWT + context-mixing arithmetic coder).
    pub const BZIP3: CodecId = Self::new(0x0016);

    /// 0x0017: LZFSE (Apple LZ77 + FSE; also ZIP method 99 IPA).
    pub const LZFSE: CodecId = Self::new(0x0017);
}

impl std::fmt::Display for CodecId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "0x{:04X}", self.0)
    }
}

/// The behaviour every compression codec implements.
///
/// Codec implementations MUST be deterministic (see crate-level docs).
/// They MUST be `Send + Sync` so the registry can be shared across rayon
/// worker threads.
pub trait Codec: Send + Sync {
    /// The codec id used for dispatch.
    fn id(&self) -> CodecId;

    /// Human-readable name for diagnostics.
    fn name(&self) -> &'static str;

    /// The wire format this codec reads and writes. Defaults to
    /// [`Self::id`] — the canonical implementation of a format.
    /// An alternative implementation of the same format returns the
    /// canonical id instead (e.g. the libdeflate codec returns
    /// [`CodecId::DEFLATE`]), making it selectable through
    /// [`CodecRegistry::codec_for_format`](omnizip::codecs::CodecRegistry::codec_for_format).
    ///
    /// Contract: codecs sharing a wire format produce mutually
    /// decodable output (the decoder side is shared); their encoder
    /// outputs may differ — determinism is per implementation, not
    /// per format.
    fn wire_format(&self) -> CodecId {
        self.id()
    }

    /// Implementation name for tier selection. Defaults to
    /// `"reference"`. Used with
    /// [`ImplPreference::Named`](omnizip::codecs::ImplPreference::Named).
    fn impl_name(&self) -> &'static str {
        "reference"
    }

    /// Compress `plaintext` at `level`.
    ///
    /// # Errors
    ///
    /// Returns [`OmnizipError::LevelOutOfRange`] if `level` is outside this
    /// codec's supported range, [`OmnizipError::Unsupported`] if the codec
    /// is decode-only, or [`OmnizipError::EncodeFailed`] on encoder
    /// failure.
    fn compress(&self, plaintext: &[u8], level: CompressionLevel) -> Result<Vec<u8>, OmnizipError>;

    /// Decompress `compressed`, verifying the output length matches
    /// `expected_len` exactly.
    ///
    /// # Errors
    ///
    /// Returns [`OmnizipError::DecodeFailed`] on decoder failure or
    /// [`OmnizipError::LengthMismatch`] if the output length differs from
    /// `expected_len`.
    fn decompress(&self, compressed: &[u8], expected_len: u32) -> Result<Vec<u8>, OmnizipError>;

    /// Default level for [`ProfileKind::Fast`].
    /// Codecs SHOULD override; default is `1`.
    fn default_fast_level(&self) -> u8 {
        1
    }

    /// Default level for [`ProfileKind::Balanced`].
    /// Codecs SHOULD override; default is `6`.
    fn default_balanced_level(&self) -> u8 {
        6
    }

    /// Default level for [`ProfileKind::MaxRatio`].
    /// Codecs SHOULD override; default is `9`.
    fn default_max_ratio_level(&self) -> u8 {
        9
    }

    /// Translate a [`ProfileKind`] to a raw level using this codec's
    /// default mappings.
    fn profile_kind_to_level(&self, kind: ProfileKind) -> u8 {
        match kind {
            ProfileKind::Fast => self.default_fast_level(),
            ProfileKind::Balanced => self.default_balanced_level(),
            ProfileKind::MaxRatio => self.default_max_ratio_level(),
        }
    }

    /// Translate a [`Profile`] to a raw level using this codec's
    /// default mappings. Used by [`compress_with_profile`](Self::compress_with_profile).
    fn profile_to_level(&self, profile: Profile) -> CompressionLevel {
        let level = profile.to_level(|kind| self.profile_kind_to_level(kind));
        CompressionLevel::new(level)
    }

    /// Compress using a semantic [`Profile`] instead of a raw level.
    /// Recommended for callers that don't have codec-specific
    /// knowledge.
    ///
    /// # Errors
    ///
    /// Same as [`compress`](Self::compress).
    fn compress_with_profile(
        &self,
        plaintext: &[u8],
        profile: Profile,
    ) -> Result<Vec<u8>, OmnizipError> {
        let level = self.profile_to_level(profile);
        self.compress(plaintext, level)
    }

    /// Static capability metadata describing what this codec supports.
    /// Default returns conservative values; codecs SHOULD override
    /// with accurate numbers.
    fn capabilities(&self) -> Capabilities {
        Capabilities::default()
    }

    /// Compress using structured [`Options`]. Default delegates to
    /// `compress` after extracting the level. Codecs MAY override
    /// to honor per-codec fields (window_log, dictionary, etc.).
    ///
    /// # Errors
    ///
    /// Same as [`compress`](Self::compress).
    fn compress_with_options(
        &self,
        plaintext: &[u8],
        options: &Options,
    ) -> Result<Vec<u8>, OmnizipError> {
        let level = if let Some(l) = options.level {
            l
        } else if let Some(p) = options.profile {
            self.profile_to_level(p)
        } else {
            self.profile_to_level(Profile::Balanced)
        };
        self.compress(plaintext, level)
    }
}
