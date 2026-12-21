#![cfg(feature = "microsoft")]
fn main() {
    let data = std::fs::read(
        "/Users/mulgogi/src/omnizip/omnizip/spec/omnizip/microsoft/fixtures/cabextract/mixed.cab",
    )
    .expect("read");
    let cab = omnizip::microsoft::Cabinet::parse(data).expect("parse");
    let folder = &cab.folders[2];
    let wb = ((folder.type_compress >> 8) & 0x1F) as u32;
    let out_len = cab
        .files
        .iter()
        .filter(|f| usize::from(f.folder_index) == 2)
        .map(|f| f.folder_offset as usize + f.size as usize)
        .max()
        .unwrap_or(0);
    let payloads = cab.folder_blocks(2).expect("blocks");
    let concatenated = payloads.concat();
    let mut decoder =
        omnizip::microsoft::cab::quantum::QuantumDecoder::new(&concatenated, wb).expect("decoder");
    let out = decoder.decode_folder(out_len).expect("decode");
    eprintln!("decoded {} bytes", out.len());
}
