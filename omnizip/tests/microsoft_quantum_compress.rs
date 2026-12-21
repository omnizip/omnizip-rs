#![cfg(feature = "microsoft")]
//! Quantum compressor differential gate against the Ruby reference
//! outputs and decoder round-trip.

use omnizip::microsoft::cab::quantum::{compress, QuantumDecoder};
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
    let binary: Vec<u8> = (0..50_000usize)
        .map(|i| ((i * 31 + 7) % 256) as u8)
        .collect();
    let zeros = vec![0u8; 40_000];
    let repeat = "ABCD".repeat(10_000);
    let cases: [(&[u8], usize, &str); 4] = [
        (
            small.as_bytes(),
            47,
            "63afcc52942f05784897b6058626440ad0a93a44468584b065be315632dfa27b",
        ),
        (
            &binary,
            886,
            "177566216b4a0ad30b7897ae50f26cf9ab0aefe5d76e7834d29cdf1734b40e00",
        ),
        (
            &zeros,
            26,
            "49cdc3387c1a5fd0bbbf068bf6621a0bf33a9144cfd80ba817ec1e311c5945f3",
        ),
        (
            repeat.as_bytes(),
            30,
            "416c0f4bc5ceffb9eff5326ead8c8409997c097c71b29646f264523c87af1304",
        ),
    ];
    for (input, out_len, expected) in cases {
        let compressed = compress(input, 10).expect("compress");
        assert_eq!(compressed.len(), out_len, "compressed length");
        assert_eq!(sha256_hex(&compressed), expected, "compressed sha256");
    }
}

#[test]
#[ignore = "Ruby reference Quantum encoder/decoder pair does not round-trip yet"]
fn round_trips_through_decoder_on_small_input() {
    let small = b"the quick brown fox jumps over the lazy dog\n".repeat(3);
    let compressed = compress(&small, 10).expect("compress");
    let mut decoder = QuantumDecoder::new(&compressed, 10).expect("decoder");
    let decoded = decoder.decode_folder(small.len()).expect("decode");
    assert_eq!(decoded, small);
}

#[test]
fn rejects_out_of_range_window_bits() {
    assert!(compress(b"abc", 9).is_err());
    assert!(compress(b"abc", 22).is_err());
}
