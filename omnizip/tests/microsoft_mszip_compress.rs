#![cfg(feature = "microsoft")]
//! MSZIP compressor differential gate against the Ruby reference outputs.

use omnizip::microsoft::cab::mszip::compress;
use sha2::{Digest, Sha256};

fn sha256_hex(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[test]
fn matches_ruby_reference_bytes() {
    let small = "the quick brown fox jumps over the lazy dog\n".repeat(30);
    let binary: Vec<u8> = (0..=50_000usize)
        .map(|i| ((i * 31 + 7) % 256) as u8)
        .collect();
    let zeros = vec![0u8; 40_000];
    let repeat = "ABCD".repeat(10_000);
    let cases: [(&[u8], usize, &str); 4] = [
        (
            small.as_bytes(),
            65,
            "dda856754911ae36b38354b4eccbfe23c43a79b0f76bd4041a048ce977ded8d1",
        ),
        (
            &binary,
            1144,
            "1dbf1e17f1d3ab58bcb1f158bfeda4c843dde3e690bea925315413ad20223551",
        ),
        (
            &zeros,
            489,
            "c737118af3eefa20592c77c402a9466b7d47ca97541d2f0443eaa3feb7519309",
        ),
        (
            repeat.as_bytes(),
            508,
            "e236950569bb9629381d5407afb90bf4f63f3ba862ef57f5803d2977b28cee83",
        ),
    ];
    for (input, out_len, expected) in cases {
        let compressed = compress(input);
        assert_eq!(compressed.len(), out_len, "compressed length");
        assert_eq!(sha256_hex(&compressed), expected, "compressed sha256");
    }
}

#[test]
fn empty_input_still_writes_a_frame() {
    let compressed = compress(&[]);
    assert_eq!(&compressed[..2], b"CK");
    assert_eq!(compressed.len(), 4);
}
