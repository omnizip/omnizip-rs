//! Fuzz target: RPM parser must never panic on arbitrary input.
#![no_main]

mod support;

fn exercise(data: &[u8]) {
    let _ = omnizip::rpm::parse_lead(data);
    let _ = omnizip::rpm::parse_header(data, 0);
    let _ = omnizip::rpm::parse_header(data, 96);
    if let Ok(reader) = omnizip::rpm::reader::RpmReader::from_bytes(data) {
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
