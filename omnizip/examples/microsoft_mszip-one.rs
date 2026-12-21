#![cfg(feature = "microsoft")]
//! Decode a single MSZIP payload given on stdin as hex; print the output hex.
fn main() {
    let hex = std::io::read_to_string(std::io::stdin()).expect("stdin");
    let hex = hex.trim();
    let mut payload = Vec::new();
    let bytes = hex.as_bytes();
    for pair in bytes.chunks(2) {
        let hi = (pair[0] as char).to_digit(16).expect("hex") as u8;
        let lo = pair
            .get(1)
            .map_or(0u8, |b| (*b as char).to_digit(16).expect("hex") as u8);
        payload.push((hi << 4) | lo);
    }
    let refs: Vec<&[u8]> = vec![&payload];
    match omnizip::microsoft::cab::mszip::decode_folder(&refs) {
        Ok(out) => println!(
            "OK n={} first={:02x?}",
            out.len(),
            out.get(..16).unwrap_or(&[])
        ),
        Err(e) => println!("ERR {e}"),
    }
}
