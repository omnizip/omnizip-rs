//! CAB (cabinet) parsing, extraction, modification and repair.

pub mod lzx;
pub mod modifier;
pub mod mszip;
pub mod parser;
pub mod quantum;
pub mod repairer;
pub mod structures;
pub mod writer;

pub use modifier::{Modification, Modifier, ModifyReport};
pub use parser::Cabinet;
pub use repairer::{repair_cab, salvage_cab, RepairReport, RepairStats, SalvageReport};
pub use structures::{
    attribs, flags, CompressionMethod, File, Folder, CFFILE_SIZE, CFFOLDER_SIZE, CFHEADER_SIZE,
    SIGNATURE,
};
