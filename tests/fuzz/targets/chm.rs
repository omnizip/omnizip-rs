//! Fuzz target: CHM parser and LZX extraction must never panic.
#![no_main]

const MAX_DECODED: u64 = 1 << 20;

fn exercise(data: &[u8]) {
    let Ok(chm) = omnizip::chm::Chm::from_bytes(data) else {
        return;
    };
    let _ = chm.find("index.html");
    let total: u64 = chm.files.iter().take(8).map(|f| f.length).sum();
    if total <= MAX_DECODED {
        let _ = chm.extract_all();
    }
    for (index, file) in chm.files.iter().take(8).enumerate() {
        if file.length <= MAX_DECODED {
            let _ = chm.extract_file(index);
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
