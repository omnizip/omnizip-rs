//! CRC-32C variant used by bzip3 blocks.
//!
//! bzip3 stores `crc32sum(1, data, len)` — the Castagnoli (CRC-32C)
//! polynomial in reflected form (`0x82F63B78`), initialised to `1` and
//! with no final XOR. Reproduced here from the polynomial definition;
//! the table is generated at compile time.

/// Reflected CRC-32C polynomial.
const POLY: u32 = 0x82F6_3B78;

const fn make_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut c = i as u32;
        let mut bit = 0;
        while bit < 8 {
            c = if c & 1 != 0 { (c >> 1) ^ POLY } else { c >> 1 };
            bit += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
}

static TABLE: [u32; 256] = make_table();

/// bzip3 block checksum over `data`.
#[must_use]
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 1;
    for &byte in data {
        let idx = ((crc as u8) ^ byte) as usize;
        crc = TABLE[idx] ^ (crc >> 8);
    }
    crc
}

#[cfg(test)]
mod tests {
    use super::{crc32, TABLE};

    #[test]
    fn table_matches_castagnoli_polynomial() {
        // First entries of the reflected CRC-32C table.
        assert_eq!(TABLE[0], 0);
        assert_eq!(TABLE[1], 0xF26B_8303);
        assert_eq!(TABLE[2], 0xE13B_70F7);
    }

    #[test]
    fn init_one_no_xorout() {
        // Empty input leaves the initial value untouched.
        assert_eq!(crc32(b""), 1);
        // Cross-checked against the reference bzip3 crc32sum(1, ...).
        assert_eq!(crc32(b"hello bzip3"), 0x2728_D0CB);
    }
}
