//! LZH static-Huffman decoder for methods `-lh5-`, `-lh6-` and `-lh7-`
//! (plus stored `-lh0-`/`-lz4-`).
//!
//! Wire format per the LHA "new static Huffman" (lzhuf) specification:
//! a 16-bit block symbol count, a pre-code Huffman table for literal
//! code lengths, the 510-symbol literal/length table, the position
//! table, then `block_count` literal or match symbols. The bitstream is
//! MSB-first; the history window starts filled with spaces (0x20).
#![forbid(unsafe_code)]

use crate::archive_core::ArchiveError;

const MIN_MATCH: usize = 3;
const MAX_MATCH: usize = 256;
const LITERAL_TABLE_SIZE: usize = 256 + MAX_MATCH - MIN_MATCH + 1; // 510
const PRECODE_TABLE_SIZE: usize = 19;

/// Decompress one LHA compressed stream. `method` is the 5-byte method id
/// (e.g. `-lh5-`).
pub(crate) fn decompress(
    method: &str,
    input: &[u8],
    orig_size: u64,
) -> Result<Vec<u8>, ArchiveError> {
    match method {
        "-lh0-" | "-lz4-" => {
            if input.len() as u64 != orig_size {
                return Err(ArchiveError::InvalidArchive(format!(
                    "{method} stored size does not match declared original size"
                )));
            }
            Ok(input.to_vec())
        }
        "-lh5-" => decompress_lzh(input, orig_size, 13, 4, method),
        "-lh6-" => decompress_lzh(input, orig_size, 15, 5, method),
        "-lh7-" => decompress_lzh(input, orig_size, 16, 5, method),
        other => Err(ArchiveError::UnsupportedFeature {
            reason: format!("LHA compression method {other} is not supported"),
        }),
    }
}

/// MSB-first bit reader over a bounded compressed stream.
struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    fn read_bit(&mut self) -> Result<u32, ArchiveError> {
        let total_bits = self.data.len().saturating_mul(8);
        if self.bit_pos >= total_bits {
            return Err(ArchiveError::InvalidArchive(
                "truncated LHA compressed stream".into(),
            ));
        }
        let byte = self.data[self.bit_pos >> 3];
        let bit = u32::from((byte >> (7 - (self.bit_pos & 7))) & 1);
        self.bit_pos += 1;
        Ok(bit)
    }

    fn read_bits(&mut self, count: u32) -> Result<u32, ArchiveError> {
        let count_usize = count as usize;
        if count_usize > 32 {
            return Err(ArchiveError::InvalidArchive(
                "invalid LHA bit count".into(),
            ));
        }
        if self.bit_pos.saturating_add(count_usize) > self.data.len().saturating_mul(8) {
            return Err(ArchiveError::InvalidArchive(
                "truncated LHA compressed stream".into(),
            ));
        }
        let mut value = 0u32;
        for _ in 0..count_usize {
            value = (value << 1) | self.read_bit()?;
        }
        Ok(value)
    }
}

/// Canonical MSB-first Huffman decode table (code lengths 1–16).
struct Huffman {
    fake: Option<u16>,
    max_bits: u32,
    counts: [u32; 17],
    first_code: [u32; 17],
    first_index: [usize; 17],
    symbols: Vec<u16>,
}

impl Huffman {
    fn build(lengths: &[u8], len_size: usize) -> Result<Self, ArchiveError> {
        if lengths.len() != len_size {
            return Err(ArchiveError::InvalidArchive(
                "invalid LHA Huffman table length".into(),
            ));
        }
        let mut counts = [0u32; 17];
        for &len in lengths {
            if len > 16 {
                return Err(ArchiveError::InvalidArchive(
                    "LHA Huffman code length exceeds 16".into(),
                ));
            }
            if len > 0 {
                counts[len as usize] += 1;
            }
        }
        let mut kraft = 0u64;
        let mut max_bits = 0u32;
        for len in 1..=16u32 {
            let count = counts[len as usize];
            if count > 0 {
                kraft += u64::from(count) << (16 - len);
                max_bits = len;
            }
        }
        if max_bits == 0 || kraft != 0x1_0000 {
            return Err(ArchiveError::InvalidArchive(
                "invalid LHA Huffman code lengths".into(),
            ));
        }
        let mut first_code = [0u32; 17];
        let mut first_index = [0usize; 17];
        let mut symbols = Vec::with_capacity(len_size);
        let mut code = 0u32;
        let mut index = 0usize;
        for len in 1..=16usize {
            first_code[len] = code;
            first_index[len] = index;
            let count = counts[len];
            if count > 0 {
                for (symbol, &sym_len) in lengths.iter().enumerate() {
                    if usize::from(sym_len) == len {
                        symbols.push(symbol as u16);
                    }
                }
                index += count as usize;
            }
            code = (code + count) << 1;
        }
        Ok(Self {
            fake: None,
            max_bits,
            counts,
            first_code,
            first_index,
            symbols,
        })
    }

    fn fake(symbol: u16, len_size: usize) -> Result<Self, ArchiveError> {
        if usize::from(symbol) >= len_size {
            return Err(ArchiveError::InvalidArchive(
                "LHA single-symbol table symbol out of range".into(),
            ));
        }
        Ok(Self {
            fake: Some(symbol),
            max_bits: 0,
            counts: [0; 17],
            first_code: [0; 17],
            first_index: [0; 17],
            symbols: Vec::new(),
        })
    }

    fn decode(&self, reader: &mut BitReader<'_>) -> Result<u16, ArchiveError> {
        if let Some(symbol) = self.fake {
            return Ok(symbol);
        }
        let mut code = 0u32;
        for len in 1..=self.max_bits as usize {
            code = (code << 1) | reader.read_bit()?;
            let count = self.counts[len];
            if count > 0 {
                let first = self.first_code[len];
                if code >= first && code - first < count {
                    return Ok(self.symbols[self.first_index[len] + (code - first) as usize]);
                }
            }
        }
        Err(ArchiveError::InvalidArchive(
            "invalid LHA Huffman code".into(),
        ))
    }
}

/// Read one code-length value (3-bit direct or unary `111..10` form).
fn read_pt_bitlen(reader: &mut BitReader<'_>) -> Result<u8, ArchiveError> {
    let first = reader.read_bits(3)? as u8;
    if first != 7 {
        return Ok(first);
    }
    let mut value = 7u8;
    loop {
        if value > 16 {
            return Err(ArchiveError::InvalidArchive(
                "invalid LHA code-length code".into(),
            ));
        }
        let bit = reader.read_bit()?;
        if bit == 0 {
            break;
        }
        value += 1;
    }
    if value > 16 {
        return Err(ArchiveError::InvalidArchive(
            "invalid LHA code-length code".into(),
        ));
    }
    Ok(value)
}

/// Read a Huffman table transmitted as code lengths over the
/// code-length alphabet (`len_size` symbols, `len_bits`-bit count field).
fn read_code_length_table(
    reader: &mut BitReader<'_>,
    len_size: usize,
    len_bits: u32,
    literal_precode: bool,
) -> Result<Huffman, ArchiveError> {
    let count = reader.read_bits(len_bits)? as usize;
    if count == 0 {
        let symbol = reader.read_bits(len_bits)? as u16;
        return Huffman::fake(symbol, len_size);
    }
    if count > len_size {
        return Err(ArchiveError::InvalidArchive(
            "LHA code-length count exceeds table size".into(),
        ));
    }
    let mut lengths = vec![0u8; len_size];
    if literal_precode && count >= 3 {
        for slot in lengths.iter_mut().take(3) {
            *slot = read_pt_bitlen(reader)?;
        }
        let zeros = reader.read_bits(2)? as usize;
        if zeros > count - 3 {
            return Err(ArchiveError::InvalidArchive(
                "LHA zero-run exceeds code-length table".into(),
            ));
        }
        for slot in lengths.iter_mut().take(count).skip(3 + zeros) {
            *slot = read_pt_bitlen(reader)?;
        }
    } else {
        for slot in lengths.iter_mut().take(count) {
            *slot = read_pt_bitlen(reader)?;
        }
    }
    Huffman::build(&lengths, len_size)
}

/// Read the literal/length table (510 symbols) using the pre-code tree.
fn read_literal_table(
    reader: &mut BitReader<'_>,
    precode: &Huffman,
) -> Result<Huffman, ArchiveError> {
    let count = reader.read_bits(9)? as usize;
    if count == 0 {
        let symbol = reader.read_bits(9)? as u16;
        return Huffman::fake(symbol, LITERAL_TABLE_SIZE);
    }
    if count > LITERAL_TABLE_SIZE {
        return Err(ArchiveError::InvalidArchive(
            "LHA literal code-length count exceeds table size".into(),
        ));
    }
    let mut lengths = vec![0u8; LITERAL_TABLE_SIZE];
    let mut index = 0usize;
    while index < count {
        let symbol = precode.decode(reader)? as usize;
        match symbol {
            0 => {
                lengths[index] = 0;
                index += 1;
            }
            1 | 2 => {
                let (bits, base) = if symbol == 1 { (4, 3) } else { (9, 20) };
                let run = reader.read_bits(bits)? as usize + base;
                if index + run > count {
                    return Err(ArchiveError::InvalidArchive(
                        "LHA zero-run exceeds literal table".into(),
                    ));
                }
                index += run;
            }
            other => {
                let len = other - 2;
                if len > 16 {
                    return Err(ArchiveError::InvalidArchive(
                        "LHA literal code length exceeds 16".into(),
                    ));
                }
                lengths[index] = len as u8;
                index += 1;
            }
        }
    }
    Huffman::build(&lengths, LITERAL_TABLE_SIZE)
}

fn decompress_lzh(
    input: &[u8],
    orig_size: u64,
    w_bits: u32,
    pos_len_bits: u32,
    method: &str,
) -> Result<Vec<u8>, ArchiveError> {
    let target = usize::try_from(orig_size)
        .map_err(|_| ArchiveError::InvalidArchive("LHA original size overflow".into()))?;
    if target == 0 {
        return Ok(Vec::new());
    }
    let window_size = 1usize << w_bits;
    let mask = window_size - 1;
    let pos_table_size = (w_bits as usize) + 1;
    let mut window = vec![0x20u8; window_size];
    let mut w_pos = 0usize;
    let mut out: Vec<u8> = Vec::new();
    let mut reader = BitReader::new(input);

    while out.len() < target {
        let block_symbols = reader.read_bits(16)?;
        if block_symbols == 0 {
            return Err(ArchiveError::InvalidArchive(format!(
                "LHA {method}: zero block symbol count"
            )));
        }
        let precode = read_code_length_table(&mut reader, PRECODE_TABLE_SIZE, 5, true)?;
        let literal_table = read_literal_table(&mut reader, &precode)?;
        let position_table =
            read_code_length_table(&mut reader, pos_table_size, pos_len_bits, false)?;

        for _ in 0..block_symbols {
            if out.len() >= target {
                break;
            }
            let symbol = literal_table.decode(&mut reader)? as usize;
            if symbol < 256 {
                let byte = symbol as u8;
                window[w_pos] = byte;
                w_pos = (w_pos + 1) & mask;
                out.push(byte);
            } else {
                let length = symbol - 256 + MIN_MATCH;
                let pos_symbol = position_table.decode(&mut reader)? as usize;
                let copy_pos = if pos_symbol > 1 {
                    let extra_bits = pos_symbol - 1;
                    let extra = reader.read_bits(extra_bits as u32)? as usize;
                    (1usize << extra_bits) + extra
                } else {
                    pos_symbol
                };
                if out
                    .len()
                    .checked_add(length)
                    .is_none_or(|end| end > target)
                {
                    return Err(ArchiveError::InvalidArchive(format!(
                        "LHA {method}: decoded output exceeds declared size"
                    )));
                }
                let mut src = w_pos.wrapping_sub(copy_pos).wrapping_sub(1) & mask;
                for _ in 0..length {
                    let byte = window[src];
                    window[w_pos] = byte;
                    out.push(byte);
                    w_pos = (w_pos + 1) & mask;
                    src = (src + 1) & mask;
                }
            }
        }
    }
    Ok(out)
}
