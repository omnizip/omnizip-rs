//! Fuzz target: LIT parser and LZX section extraction must never panic.
#![no_main]

const MAX_DECODED: u64 = 1 << 20;

fn exercise(data: &[u8]) {
    let Ok(lit) = omnizip::lit::Lit::from_bytes(data) else {
        return;
    };
    let _ = lit.list_files(true);
    let _ = lit.list_files(false);
    // Section 0 is a verbatim slice of the input, so decoding it is
    // bounded by the fuzz input size.
    let _ = lit.section_data(0);
    for file in lit.list_files(true).into_iter().take(8) {
        if file.size <= MAX_DECODED {
            let _ = lit.extract_file(&file.internal_name);
        }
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
