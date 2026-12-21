//! Rust port of omnizip::microsoft — Microsoft CAB (none/MSZIP/LZX/Quantum/LZSS),
//! CHM, HLP, LIT, KWAJ, SZDD, OAB, InstallShield.
//!
//! The Ruby omnizip::microsoft gem is the algorithmic reference; every module here
//! is a translation of the corresponding Ruby file, gated by the
//! differential harness (Ruby ↔ Rust byte-identical output).

pub mod cab;
pub mod chm;
pub mod crc32;
pub mod detect;
pub mod error;
pub mod hlp;
pub mod huffman;
pub mod installshield;
pub mod kwaj;
pub mod lit;
pub mod lzss;
mod md5;
pub mod modifier;
pub mod oab;
pub mod repairer;
pub mod streaming;
pub mod szdd;
pub mod validator;

pub use cab::{Cabinet, File, Folder};
pub use detect::{detect_bytes, detect_path, Format};
pub use error::{Error, Result};
pub use installshield::InstallShieldCabinet;
pub use kwaj::KwajHeader;
pub use szdd::SzddHeader;
