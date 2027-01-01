//! Fuzz target: bzip3 decoder must never panic on arbitrary input.
#![no_main]
use omnizip::codecs::Codec;
fn decode(data: &[u8]) -> Result<Vec<u8>, omnizip::codecs::OmnizipError> {
    omnizip::bzip3::Bzip3Codec.decompress(data, u32::MAX)
}

#[cfg(fuzzing)]
libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    let _ = decode(data);
});

#[cfg(not(fuzzing))]
fn main() {
    eprintln!("This binary is a fuzz target. Build with --cfg fuzzing and cargo-fuzz.");
}
