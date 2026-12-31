//! Fuzz target: 7z parser must never panic on arbitrary input.
#![no_main]

mod support;

fn exercise(data: &[u8]) {
    let _ = omnizip::sevenzip::parse_start_header(data);
    if let Ok(reader) = omnizip::sevenzip::reader::SevenZipReader::from_bytes(data) {
        support::exercise_reader(reader);
    }
}

#[cfg(fuzzing)]
libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    exercise(data);
});

#[cfg(not(fuzzing))]
fn main() {
    eprintln!("This binary is a fuzz target. Build with --cfg fuzzing and cargo-fuzz.");
}
