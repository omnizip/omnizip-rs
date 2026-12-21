#![cfg(feature = "microsoft")]
//! Adobe FontPack gate: decode every folder of cab8.cab and compare all
//! 218 files byte-for-byte against the 7-Zip reference extraction.
fn main() {
    let cab_path = "/tmp/adobe-streams/cab8.cab";
    let ref_dir = "/tmp/cabref";
    let data = std::fs::read(cab_path).expect("read cab");
    let cab = omnizip::microsoft::Cabinet::parse(data).expect("parse");
    eprintln!("folders={} files={}", cab.folders.len(), cab.files.len());

    let mut matched = 0usize;
    let mut missing = Vec::new();
    let mut diffs = Vec::new();
    let mut errors = Vec::new();

    for (idx, folder) in cab.folders.iter().enumerate() {
        if folder.method != omnizip::microsoft::cab::structures::CompressionMethod::Lzx {
            errors.push(format!(
                "folder {idx}: non-LZX method {:#x}",
                folder.type_compress
            ));
            continue;
        }
        let window_bits = ((folder.type_compress >> 8) & 0x1F) as u32;
        let output_length = cab
            .files
            .iter()
            .filter(|f| usize::from(f.folder_index) == idx)
            .map(|f| f.folder_offset as usize + f.size as usize)
            .max()
            .unwrap_or(0);

        let payloads = cab.folder_blocks(idx).expect("blocks");
        let concatenated = payloads.concat();
        let mut decoder = omnizip::microsoft::cab::lzx::LzxDecoder::new(
            &concatenated,
            window_bits,
            0,
            output_length,
            false,
        )
        .expect("decoder");
        let stream = decoder.decode_folder().expect("folder decode");

        for (file_idx, file) in cab.files.iter().enumerate() {
            if usize::from(file.folder_index) != idx {
                continue;
            }
            let start = file.folder_offset as usize;
            let end = start + file.size as usize;
            let content = stream
                .get(start..end)
                .unwrap_or_else(|| panic!("file {file_idx} out of range"));

            // Reference file: match by basename (7z flattens paths).
            let ref_path = std::path::Path::new(ref_dir).join(&file.name);
            let ref_path = if ref_path.exists() {
                ref_path
            } else {
                // 7z may have truncated names; find by size
                match std::fs::read_dir(ref_dir).map(|entries| {
                    entries
                        .flatten()
                        .find(|e| {
                            e.metadata().map(|m| m.len()).unwrap_or(0) == content.len() as u64
                        })
                        .map(|e| e.path())
                }) {
                    Ok(Some(p)) => p,
                    _ => {
                        missing.push(file.name.clone());
                        continue;
                    }
                }
            };
            match std::fs::read(&ref_path) {
                Ok(r) if r == *content => matched += 1,
                Ok(r) => diffs.push(format!(
                    "{}: len rust={} ref={}",
                    file.name,
                    content.len(),
                    r.len()
                )),
                Err(e) => diffs.push(format!("{}: ref read {e}", file.name)),
            }
        }
    }

    println!(
        "matched={matched} missing={} diffs={}",
        missing.len(),
        diffs.len()
    );
    for m in missing.iter().take(5) {
        println!("  MISSING {m}");
    }
    for d in diffs.iter().take(5) {
        println!("  DIFF {d}");
    }
    for e in errors.iter().take(5) {
        println!("  ERR {e}");
    }
    if !missing.is_empty() || !diffs.is_empty() || !errors.is_empty() {
        std::process::exit(1);
    }
}
