//! Fuzz target: recursive extraction walker must never panic.
#![no_main]

use omnizip::extraction::{extract_once, extract_recursive};

/// Keep fuzz inputs small: the walker expands nested archives in memory
/// and this target runs without a caller-supplied budget on the
/// archive_core surface (budget-aware extraction is exercised by the
/// policy tests).
const MAX_INPUT: usize = 4096;

fn exercise(data: &[u8]) {
    if data.len() > MAX_INPUT {
        return;
    }
    let _ = omnizip::extraction::detect_bytes(data);
    let mut out = Vec::new();
    let _ = extract_once(data, "fuzz.bin", 0, &mut out);
    let _ = extract_recursive(data, "fuzz.bin");
}

#[cfg(fuzzing)]
libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    exercise(data);
});

#[cfg(not(fuzzing))]
fn main() {
    eprintln!("This binary is a fuzz target. Build with --cfg fuzzing and cargo-fuzz.");
}
