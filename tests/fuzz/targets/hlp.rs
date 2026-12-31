//! Fuzz target: HLP (QuickHelp + WinHelp) parsers must never panic.
#![no_main]

const MAX_DECODED: u32 = 1 << 20;

fn exercise(data: &[u8]) {
    let _ = omnizip::hlp::detect_format(data);
    if let Ok(quick) = omnizip::hlp::QuickHelp::from_bytes(data) {
        for index in 0..quick.topics.len().min(8) {
            let _ = quick.decompress_topic(index);
            let _ = quick.extract_topic_text(index);
        }
    }
    if let Ok(win) = omnizip::hlp::WinHelp::from_bytes(data) {
        for file in win.internal_files.iter().take(8) {
            if file.file_size <= MAX_DECODED {
                let _ = win.extract_file(&file.filename);
            }
        }
        let _ = win.extract_all();
    }
    let _ = omnizip::hlp::Hlp::from_bytes(data);
}

#[cfg(fuzzing)]
libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    exercise(data);
});

#[cfg(not(fuzzing))]
fn main() {
    eprintln!("This binary is a fuzz target. Build with --cfg fuzzing and cargo-fuzz.");
}
