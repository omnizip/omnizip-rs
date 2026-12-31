//! Fuzz target: CAB parser and compressor paths must never panic.
#![no_main]

const MAX_DECODED: usize = 1 << 20;

fn exercise(data: &[u8]) {
    if let Ok(cab) = omnizip::cab::Cabinet::parse(data.to_vec()) {
        for folder in 0..cab.folders.len() {
            let _ = cab.folder_blocks(folder);
            let output_length = cab
                .files
                .iter()
                .filter(|f| usize::from(f.folder) == folder)
                .map(|f| f.folder_offset as usize + f.size as usize)
                .max()
                .unwrap_or(0);
            if output_length <= MAX_DECODED {
                let _ = cab.folder_stream(folder);
                let _ = cab.extract_all();
            }
        }
        let _ = cab.extract_all_salvage();
    }
    let _ = omnizip::cab::Cabinet::parse_salvage(data.to_vec());
    let _ = omnizip::cab::Cabinet::search(data);
}

#[cfg(fuzzing)]
libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    exercise(data);
});

#[cfg(not(fuzzing))]
fn main() {
    eprintln!("This binary is a fuzz target. Build with --cfg fuzzing and cargo-fuzz.");
}
