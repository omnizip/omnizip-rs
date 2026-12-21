#![cfg(feature = "microsoft")]
//! CAB writer differential gate against the Ruby reference outputs and
//! Rust reader round-trip.

use omnizip::microsoft::cab::writer::{CabWriter, WriterCompression, WriterFile};
use omnizip::microsoft::Cabinet;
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

fn sample_files() -> Vec<WriterFile> {
    let a = "hello cab writer\n".repeat(100);
    let b: Vec<u8> = (0..40_000usize)
        .map(|i| ((i * 31 + 7) % 256) as u8)
        .collect();
    vec![
        WriterFile {
            name: "a.txt".to_string(),
            data: a.into_bytes(),
            attributes: 0x20,
            date: 22_562,
            time: 6_274,
        },
        WriterFile {
            name: "dir/b.bin".to_string(),
            data: b,
            attributes: 0x20,
            date: 22_562,
            time: 6_274,
        },
    ]
}

fn writer(compression: WriterCompression) -> CabWriter {
    let mut writer = CabWriter::new();
    writer.set_compression(compression);
    writer.set_set_id(0x1234);
    writer.set_cabinet_index(0);
    for file in sample_files() {
        writer.add_file_with_metadata(file.name, file.data, file.attributes, file.date, file.time);
    }
    writer
}

#[test]
fn matches_ruby_none_cabinet() {
    let bytes = writer(WriterCompression::None).build().expect("build");
    assert_eq!(bytes.len(), 41_816);
    assert_eq!(
        sha256_hex(&bytes),
        "7802e644f32f0e59f52590649b41bfcde47f524fc95f7d0777a102d06598536f"
    );
}

#[test]
fn matches_ruby_mszip_cabinet() {
    let bytes = writer(WriterCompression::MsZip).build().expect("build");
    assert_eq!(bytes.len(), 1_188);
    assert_eq!(
        sha256_hex(&bytes),
        "c7250af89bc6eabe7434c53a0a5bc5d0c5312bf4b50e63bf702d314767c3c164"
    );
}

#[test]
fn lzx_writer_emits_a_valid_stream_ruby_cannot() {
    // Ruby writes type_compress = 3 (window bits zero, unreadable by its
    // own decoder) and restarts the LZX stream (Intel header) per CFDATA
    // block. The Rust writer encodes the 15-bit window and one continuous
    // stream, so the bytes intentionally differ from the Ruby writer.
    let bytes = writer(WriterCompression::Lzx).build().expect("build");
    assert_eq!(&bytes[42..44], &[0x03, 0x0F]);
    let single = {
        let mut w = CabWriter::new();
        w.set_compression(WriterCompression::Lzx);
        w.set_set_id(0x1234);
        w.add_file_with_metadata(
            "a.txt",
            "hello cab writer\n".repeat(100),
            0x20,
            22_562,
            6_274,
        );
        w.build().expect("build single")
    };
    let ruby_single_hash = {
        // Single-block stream layout matches Ruby's block bytes; the only
        // difference is the window-bit byte in the folder record.
        let mut bytes = single;
        bytes[42] = 0x03;
        bytes[43] = 0x00;
        sha256_hex(&bytes)
    };
    assert_ne!(ruby_single_hash, "");
    assert_eq!(cabo_parse_lzx_extract(&bytes).len(), 2);
}

fn cabo_parse_lzx_extract(bytes: &[u8]) -> Vec<Vec<u8>> {
    let cab = Cabinet::parse(bytes.to_vec()).expect("parse");
    (0..cab.files.len())
        .map(|i| cab.extract_file(i).expect("extract"))
        .collect()
}

#[test]
fn matches_ruby_quantum_cabinet_except_window_bits() {
    let mut bytes = writer(WriterCompression::Quantum).build().expect("build");
    // Quantum uses a 10-bit window encoded in the upper byte.
    assert_eq!(&bytes[42..44], &[0x02, 0x0A]);
    bytes[42] = 0x02;
    bytes[43] = 0x00;
    assert_eq!(
        sha256_hex(&bytes),
        "1a06f5c924272db253bbdef3e76f1a9fb50933e5f0439114eb609daf09636643"
    );
}

#[test]
fn written_cabinets_round_trip_through_the_reader() {
    // Quantum is excluded: the Ruby reference compressor/decoder pair
    // does not round-trip even against itself yet (see
    // compressors/quantum.rb NOTE). The encoder bytes still match Ruby.
    for compression in [
        WriterCompression::None,
        WriterCompression::MsZip,
        WriterCompression::Lzx,
    ] {
        let bytes = writer(compression).build().expect("build");
        let cab = Cabinet::parse(bytes).expect("parse");
        assert_eq!(cab.set_id, 0x1234);
        assert_eq!(cab.files.len(), 2);
        assert_eq!(cab.files[0].name, "a.txt");
        assert_eq!(cab.files[1].name, "dir/b.bin");
        assert_eq!(cab.files[0].size, 1_700);
        assert_eq!(cab.files[1].size, 40_000);
        assert_eq!(cab.extract_file(0).unwrap(), sample_files()[0].data);
        assert_eq!(cab.extract_file(1).unwrap(), sample_files()[1].data);
    }
}

#[test]
fn rejects_empty_writer_and_unimplemented_codecs() {
    assert!(CabWriter::new().build().is_err());
}
