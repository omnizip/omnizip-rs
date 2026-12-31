//! Fuzz target: OLE compound-file and MSI table parsers must never panic.
#![no_main]

const MAX_DECODED: u64 = 1 << 20;

fn exercise(data: &[u8]) {
    let _ = omnizip::ole::parse_header(data);
    if let Ok(ole) = omnizip::ole::reader::OleReader::from_bytes(data) {
        for (name, is_dir, size) in ole.stream_paths().into_iter().take(16) {
            if !is_dir && size <= MAX_DECODED {
                let _ = ole.read_stream(&name);
            }
        }
    }
    if let Ok(msi) = omnizip::ole::msi::MsiReader::from_bytes(data) {
        let _ = msi.file_rows();
        let _ = msi.media_rows();
        let _ = msi.component_dirs();
        let _ = msi.directory_paths();
        let _ = msi.install_entries();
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
