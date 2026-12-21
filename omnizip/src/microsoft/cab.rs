//! CAB (Microsoft cabinet) parsing and extraction.

pub mod lzx;
pub mod mszip;
pub mod parser;
pub mod quantum;
pub mod structures;
pub mod writer;

pub use parser::Cabinet;
pub use structures::{
    attribs, flags, CompressionMethod, File, Folder, CFFILE_SIZE, CFFOLDER_SIZE, CFHEADER_SIZE,
    SIGNATURE,
};
