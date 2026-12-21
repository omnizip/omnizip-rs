#![cfg(feature = "microsoft")]
//! LZX compressor differential gate against the Ruby reference outputs.

use omnizip::microsoft::cab::lzx::{compress, LzxDecoder};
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
            1336,
            "5ebebeb9c18c1a8b66be0f9f7030ccb6fafb3bd0126e9111292ea37e82e68d2d",
        ),
        (
            &binary,
            50_033,
            "c7dc8aa1a9bbb301ba21fcfdaeed799b45ede9146096f7c1a2ac5b36010ff2af",
        ),
        (
            &zeros,
            40_032,
            "4f67f5b18deebdfc65a97949c69faf28483373f8e46a67233c0d1be0f9290772",
        ),
        (
            repeat.as_bytes(),
            40_032,
            "ea048ba2d783e4a9119c3b672d8f3da33237fbed45f2aab223c20226704aff62",
        ),
    ];
    for (input, out_len, expected) in cases {
        let compressed = compress(input);
        assert_eq!(compressed.len(), out_len, "compressed length");
        assert_eq!(sha256_hex(&compressed), expected, "compressed sha256");
        let mut decoder = LzxDecoder::new(&compressed, 15, 0, input.len(), false).expect("decoder");
        let decoded = decoder.decode_folder().expect("decode");
        assert_eq!(decoded, input, "round-trip");
    }
    assert!(compress(&[]).is_empty());
}
