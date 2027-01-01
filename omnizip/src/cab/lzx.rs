//! LZX decoder, ported 1:1 from the Ruby Omnizip::Formats
//! `Decompressors::LZX` (libmspack `lzxd.c` lineage).
//!
//! Wire format: 16-bit little-endian words, bits consumed MSB-first.
//! Frames are 32 KiB, padded to 16-bit word boundaries. Blocks are
//! verbatim (1), aligned-offset (2), or uncompressed (3). Intel E8 call
//! transformation applies when the stream header declares a filesize.
//!
//! End-of-frame alignment (omnizip-rs#34): drops only buffered bits up to
//! the word boundary — never refills; the last frame of a folder ends
//! the compressed stream.

use crate::format_support::error::{Error, Result};
use crate::format_support::huffman::DecodeTable;

const FRAME_SIZE: usize = 32_768;
const NUM_CHARS: usize = 256;
const MIN_MATCH: usize = 2;
const NUM_PRIMARY_LENGTHS: usize = 7;
const NUM_SECONDARY_LENGTHS: usize = 249;
const LENGTH_MAXSYMBOLS: usize = 250;
const PRETREE_MAXSYMBOLS: usize = 20;
const ALIGNED_MAXSYMBOLS: usize = 8;

const BLOCKTYPE_VERBATIM: u32 = 1;
const BLOCKTYPE_ALIGNED: u32 = 2;
const BLOCKTYPE_UNCOMPRESSED: u32 = 3;

/// Position slots per window bits (15..=21; DELTA reuses higher entries).
const POSITION_SLOTS: [usize; 11] = [30, 32, 34, 36, 38, 42, 50, 66, 98, 162, 290];

const EXTRA_BITS: [usize; 36] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13, 14, 14, 15, 15, 16, 16,
];

const POSITION_BASE: [usize; 291] = [
    0, 1, 2, 3, 4, 6, 8, 12, 16, 24, 32, 48, 64, 96, 128, 192, 256, 384, 512, 768, 1024, 1536,
    2048, 3072, 4096, 6144, 8192, 12288, 16384, 24576, 32768, 49152, 65536, 98304, 131072, 196608,
    262144, 393216, 524288, 655360, 786432, 917504, 1048576, 1179648, 1310720, 1441792, 1572864,
    1703936, 1835008, 1966080, 2097152, 2228224, 2359296, 2490368, 2621440, 2752512, 2883584,
    3014656, 3145728, 3276800, 3407872, 3538944, 3670016, 3801088, 3932160, 4063232, 4194304,
    4325376, 4456448, 4587520, 4718592, 4849664, 4980736, 5111808, 5242880, 5373952, 5505024,
    5636096, 5767168, 5898240, 6029312, 6160384, 6291456, 6422528, 6553600, 6684672, 6815744,
    6946816, 7077888, 7208960, 7340032, 7471104, 7602176, 7733248, 7864320, 7995392, 8126464,
    8257536, 8388608, 8519680, 8650752, 8781824, 8912896, 9043968, 9175040, 9306112, 9437184,
    9568256, 9699328, 9830400, 9961472, 10092544, 10223616, 10354688, 10485760, 10616832, 10747904,
    10878976, 11010048, 11141120, 11272192, 11403264, 11534336, 11665408, 11796480, 11927552,
    12058624, 12189696, 12320768, 12451840, 12582912, 12713984, 12845056, 12976128, 13107200,
    13238272, 13369344, 13500416, 13631488, 13762560, 13893632, 14024704, 14155776, 14286848,
    14417920, 14548992, 14680064, 14811136, 14942208, 15073280, 15204352, 15335424, 15466496,
    15597568, 15728640, 15859712, 15990784, 16121856, 16252928, 16384000, 16515072, 16646144,
    16777216, 16908288, 17039360, 17170432, 17301504, 17432576, 17563648, 17694720, 17825792,
    17956864, 18087936, 18219008, 18350080, 18481152, 18612224, 18743296, 18874368, 19005440,
    19136512, 19267584, 19398656, 19529728, 19660800, 19791872, 19922944, 20054016, 20185088,
    20316160, 20447232, 20578304, 20709376, 20840448, 20971520, 21102592, 21233664, 21364736,
    21495808, 21626880, 21757952, 21889024, 22020096, 22151168, 22282240, 22413312, 22544384,
    22675456, 22806528, 22937600, 23068672, 23199744, 23330816, 23461888, 23592960, 23724032,
    23855104, 23986176, 24117248, 24248320, 24379392, 24510464, 24641536, 24772608, 24903680,
    25034752, 25165824, 25296896, 25427968, 25559040, 25690112, 25821184, 25952256, 26083328,
    26214400, 26345472, 26476544, 26607616, 26738688, 26869760, 27000832, 27131904, 27262976,
    27394048, 27525120, 27656192, 27787264, 27918336, 28049408, 28180480, 28311552, 28442624,
    28573696, 28704768, 28835840, 28966912, 29097984, 29229056, 29360128, 29491200, 29622272,
    29753344, 29884416, 30015488, 30146560, 30277632, 30408704, 30539776, 30670848, 30801920,
    30932992, 31064064, 31195136, 31326208, 31457280, 31588352, 31719424, 31850496, 31981568,
    32112640, 32243712, 32374784, 32505856, 32636928, 32768000, 32899072, 33030144, 33161216,
    33292288, 33423360, 33554432,
];

/// MSB-first bit reader: 16-bit little-endian words, bits consumed from
/// the top of a 32-bit buffer — exactly the Ruby `Bitstream` `:msb` mode
/// (libmspack `READ_BITS`/`PEEK_BITS`/`INJECT_BITS`).
struct MsbBitReader<'a> {
    data: &'a [u8],
    cursor: usize,
    buffer: u32,
    bits_left: usize,
    input_end: bool,
    salvage: bool,
}

impl<'a> MsbBitReader<'a> {
    fn new(data: &'a [u8], salvage: bool) -> Self {
        Self {
            data,
            cursor: 0,
            buffer: 0,
            bits_left: 0,
            input_end: false,
            salvage,
        }
    }

    /// Ruby `read_byte`: first EOF pads (`input_end` set, returns None),
    /// second EOF raises unless salvage.
    fn next_byte(&mut self) -> Result<u8> {
        if self.cursor >= self.data.len() {
            if self.input_end && !self.salvage {
                return Err(Error::UnexpectedEof {
                    what: "LZX bitstream",
                });
            }
            self.input_end = true;
            return Ok(0);
        }
        let byte = self.data[self.cursor];
        self.cursor += 1;
        Ok(byte)
    }

    /// Ruby `read_msb_word`: 2 bytes little-endian.
    fn next_word(&mut self) -> Result<u16> {
        let byte0 = self.next_byte()?;
        let byte1 = self.next_byte()?;
        Ok(u16::from_le_bytes([byte0, byte1]))
    }

    /// Ruby `ensure_bits`.
    fn ensure(&mut self, num_bits: usize) -> Result<()> {
        while self.bits_left < num_bits {
            let word = self.next_word()? as u32;
            self.buffer |= word << (32 - 16 - self.bits_left);
            self.bits_left += 16;
        }
        Ok(())
    }

    /// Ruby `read_bits_msb`.
    fn read_bits(&mut self, num_bits: usize) -> Result<u32> {
        if num_bits == 0 {
            return Ok(0);
        }
        match self.ensure(num_bits) {
            Ok(()) => {}
            Err(e) => {
                return Err(e);
            }
        }
        let value = self.buffer >> (32 - num_bits);
        self.buffer = self.buffer.wrapping_shl(num_bits as u32);
        self.bits_left -= num_bits;
        Ok(value)
    }

    /// Ruby `read_raw_byte` (`read_byte || 0`): pads once at EOF, raises
    /// on the second EOF unless salvage.
    fn raw_byte(&mut self) -> Result<u8> {
        if self.cursor >= self.data.len() {
            if self.input_end && !self.salvage {
                return Err(Error::UnexpectedEof {
                    what: "LZX raw byte",
                });
            }
            self.input_end = true;
            return Ok(0);
        }
        let byte = self.data[self.cursor];
        self.cursor += 1;
        Ok(byte)
    }

    /// Ruby `flush_bit_buffer`.
    fn flush(&mut self) {
        self.buffer = 0;
        self.bits_left = 0;
    }

    /// LZX bit order: `read_bits(1)` in MSB mode.
    fn next_bit(&mut self) -> Result<bool> {
        Ok(self.read_bits(1)? != 0)
    }

    /// omnizip-rs#34: drop only buffered bits up to the 16-bit word
    /// boundary — never refill.
    fn align_to_word(&mut self) {
        let discard = self.bits_left % 16;
        if discard > 0 {
            self.buffer = self.buffer.wrapping_shl(discard as u32);
            self.bits_left -= discard;
        }
    }
}

/// Whether a canonical code-length set is complete (Kraft sum == 1).
/// The Ruby builds raise when the main/length/pretree tables are not
/// complete; the aligned tree may be incomplete.
fn is_complete(lengths: &[usize], num_symbols: usize) -> bool {
    // Kraft sum in 17-bit space: LZX code lengths can reach 16 (one past
    // deflate's 15-bit limit), which the Ruby two-level table supports
    // via its 32-bit buffer.
    let kraft_bits = 16usize;
    let mut total = 0usize;
    for &len in lengths.iter().take(num_symbols) {
        if len > 0 && len <= kraft_bits {
            total += 1usize << (kraft_bits - len);
        }
    }
    total == 1usize << kraft_bits
}

/// Which code-length array a read_lengths call targets.
#[derive(Clone, Copy, PartialEq)]
enum Tree {
    Main,
    Length,
}

/// LZX decoder for one folder stream.
pub struct LzxDecoder<'a> {
    br: MsbBitReader<'a>,
    #[allow(dead_code)]
    window_bits: u32,
    window_size: usize,
    reset_interval: usize,
    output_length: usize,
    #[allow(dead_code)]
    num_offsets: usize,
    maintree_maxsymbols: usize,
    window: Vec<u8>,
    window_posn: usize,
    frame_posn: usize,
    frame: usize,
    offset: usize,
    r0: u32,
    r1: u32,
    r2: u32,
    block_type: u32,
    block_length: usize,
    block_remaining: usize,
    header_read: bool,
    intel_filesize: u32,
    intel_started: bool,
    maintree_lengths: Vec<usize>,
    length_lengths: Vec<usize>,
    aligned_lengths: Vec<usize>,
    maintree: DecodeTable,
    length_tree: DecodeTable,
    aligned_tree: DecodeTable,
    length_empty: bool,
}

impl<'a> LzxDecoder<'a> {
    pub fn new(
        input: &'a [u8],
        window_bits: u32,
        reset_interval: usize,
        output_length: usize,
        salvage: bool,
    ) -> Result<Self> {
        if !(15..=21).contains(&window_bits) {
            return Err(Error::InvalidField {
                field: "LZX window_bits",
                value: window_bits,
            });
        }
        let window_size = 1usize << window_bits;
        let num_offsets = POSITION_SLOTS[(window_bits - 15) as usize] << 3;
        let maintree_maxsymbols = NUM_CHARS + num_offsets;

        Ok(Self {
            br: MsbBitReader::new(input, salvage),
            window_bits,
            window_size,
            reset_interval,
            output_length,
            num_offsets,
            maintree_maxsymbols,
            window: vec![0u8; window_size],
            window_posn: 0,
            frame_posn: 0,
            frame: 0,
            offset: 0,
            r0: 1,
            r1: 1,
            r2: 1,
            block_type: 0,
            block_length: 0,
            block_remaining: 0,
            header_read: false,
            intel_filesize: 0,
            intel_started: false,
            maintree_lengths: vec![0usize; maintree_maxsymbols],
            length_lengths: vec![0usize; LENGTH_MAXSYMBOLS],
            aligned_lengths: vec![0usize; ALIGNED_MAXSYMBOLS],
            maintree: DecodeTable::build(&vec![0usize; maintree_maxsymbols]),
            length_tree: DecodeTable::build(&[0usize; LENGTH_MAXSYMBOLS]),
            aligned_tree: DecodeTable::build(&[0usize; ALIGNED_MAXSYMBOLS]),
            length_empty: false,
        })
    }

    /// Decode the whole folder stream: `output_length` bytes total.
    pub fn decode_folder(&mut self) -> Result<Vec<u8>> {
        let mut output = Vec::with_capacity(self.output_length.min(64 * 1024));
        if self.output_length > 0 {
            // Intel filesize header, once per stream (Ruby: top of decompress).
            if !self.header_read {
                self.read_intel_header();
            }
            self.decompress(self.output_length, &mut output)?;
        }
        Ok(output)
    }

    /// Ruby `read_intel_header`: 1 bit flag + optional 32-bit filesize.
    fn read_intel_header(&mut self) {
        if self.br.read_bits(1).unwrap_or(0) == 1 {
            let high = self.br.read_bits(16).unwrap_or(0);
            let low = self.br.read_bits(16).unwrap_or(0);
            self.intel_filesize = (high << 16) | low;
        } else {
            self.intel_filesize = 0;
        }
        self.header_read = true;
    }

    /// Ruby `decompress(bytes)` for a folder-level decode: one call with
    /// the full output length, so no pending-frame carryover arises.
    fn decompress(&mut self, bytes: usize, output: &mut Vec<u8>) -> Result<()> {
        let mut total_written = 0usize;
        if bytes == 0 {
            return Ok(());
        }
        let end_frame = (self.offset + bytes) / FRAME_SIZE + 1;

        while self.frame < end_frame {
            // Reset interval: LRU registers reset at frame boundaries.
            if self.reset_interval > 0 && self.frame % self.reset_interval == 0 && self.frame > 0 {
                self.r0 = 1;
                self.r1 = 1;
                self.r2 = 1;
            }

            let frame_size = self.calculate_frame_size();

            self.decode_frame(frame_size)?;

            let transformed;
            let frame_data: &[u8] = if self.should_apply_e8_transform(frame_size) {
                transformed = self.apply_e8_transform(frame_size);
                &transformed
            } else {
                &self.window[self.frame_posn..self.frame_posn + frame_size]
            };

            let write_amount = (bytes - total_written).min(frame_size);
            output.extend_from_slice(&frame_data[..write_amount]);
            total_written += write_amount;
            self.offset += write_amount;

            self.frame += 1;
            self.frame_posn += frame_size;
            if self.frame_posn >= self.window_size {
                self.frame_posn = 0;
            }
            if self.window_posn >= self.window_size {
                self.window_posn = 0;
            }

            // omnizip-rs#34: end-of-frame alignment drops only buffered
            // bits to the 16-bit word boundary — never refills.
            self.br.align_to_word();

            // Salvage mode pads past EOF with zero bits; stop once the
            // input is exhausted instead of decoding a zero stream up to
            // the declared output length.
            if self.br.salvage && self.br.input_end {
                break;
            }
        }

        Ok(())
    }

    fn calculate_frame_size(&self) -> usize {
        let mut frame_size = FRAME_SIZE;
        if self.output_length > 0 && self.output_length - self.offset < frame_size {
            frame_size = self.output_length - self.offset;
        }
        frame_size
    }

    /// Ruby `decode_frame(frame_size)`.
    fn decode_frame(&mut self, frame_size: usize) -> Result<()> {
        let mut bytes_todo = self.frame_posn + frame_size - self.window_posn;

        while bytes_todo > 0 {
            if self.block_remaining == 0 {
                self.read_block_header()?;
            }

            let this_run = self.block_remaining.min(bytes_todo);
            bytes_todo -= this_run;
            self.block_remaining -= this_run;

            match self.block_type {
                BLOCKTYPE_VERBATIM | BLOCKTYPE_ALIGNED => {
                    // A match may overrun the planned run (this_run goes
                    // negative in Ruby); the negative remainder adjusts
                    // block_remaining.
                    let remaining = self.decode_huffman_block(this_run)?;
                    if remaining < 0 {
                        let overrun = (-remaining) as usize;
                        if overrun > self.block_remaining {
                            return Err(Error::InvalidField {
                                field: "LZX match overrun",
                                value: overrun as u32,
                            });
                        }
                        self.block_remaining -= overrun;
                    }
                }
                BLOCKTYPE_UNCOMPRESSED => {
                    self.decode_uncompressed_block(this_run)?;
                }
                _ => {
                    return Err(Error::InvalidField {
                        field: "LZX block type",
                        value: self.block_type,
                    })
                }
            }
        }
        Ok(())
    }

    fn read_block_header(&mut self) -> Result<()> {
        // Transitioning FROM an uncompressed block with odd length:
        // skip 1 raw padding byte for 16-bit alignment.
        if self.block_type == BLOCKTYPE_UNCOMPRESSED && self.block_length % 2 == 1 {
            self.br.raw_byte()?;
        }

        self.block_type = self.br.read_bits(3)?;
        let high = self.br.read_bits(16)?;
        let low = self.br.read_bits(8)?;
        self.block_length = ((high << 8) | low) as usize;
        self.block_remaining = self.block_length;

        match self.block_type {
            BLOCKTYPE_ALIGNED => self.read_aligned_block_header(),
            BLOCKTYPE_VERBATIM => self.read_verbatim_block_header(),
            BLOCKTYPE_UNCOMPRESSED => self.read_uncompressed_block_header(),
            _ => Err(Error::InvalidField {
                field: "LZX block type",
                value: self.block_type,
            }),
        }
    }

    fn read_aligned_block_header(&mut self) -> Result<()> {
        for len in self.aligned_lengths.iter_mut() {
            *len = self.br.read_bits(3)? as usize;
        }
        // The aligned tree may be incomplete (valid — unused codes are
        // never hit); DecodeTable tolerates that.
        self.aligned_tree = DecodeTable::build(&self.aligned_lengths);
        self.read_main_and_length_trees()
    }

    fn read_verbatim_block_header(&mut self) -> Result<()> {
        self.read_main_and_length_trees()
    }

    fn read_main_and_length_trees(&mut self) -> Result<()> {
        self.read_lengths(Tree::Main, 0, 256)?;
        self.read_lengths(Tree::Main, 256, self.maintree_maxsymbols)?;

        if !is_complete(&self.maintree_lengths, self.maintree_maxsymbols) {
            return Err(Error::InvalidField {
                field: "incomplete LZX main tree",
                value: self.maintree_maxsymbols as u32,
            });
        }
        self.maintree = DecodeTable::build(&self.maintree_lengths);

        // E8 literal present → the Intel transform may apply.
        if self.maintree_lengths[0xE8] != 0 {
            self.intel_started = true;
        }

        self.read_lengths(Tree::Length, 0, NUM_SECONDARY_LENGTHS)?;

        // The length tree may be empty (all-zero lengths): valid, matches
        // are then limited to the 7 primary length codes. An incomplete
        // (but non-empty) length tree is invalid.
        self.length_empty = self.length_lengths.iter().all(|&l| l == 0);
        if !self.length_empty && !is_complete(&self.length_lengths, LENGTH_MAXSYMBOLS) {
            return Err(Error::InvalidField {
                field: "incomplete LZX length tree",
                value: LENGTH_MAXSYMBOLS as u32,
            });
        }
        self.length_tree = DecodeTable::build(&self.length_lengths);
        Ok(())
    }

    /// Ruby `read_lengths`: each call reads its own pretree (20×4 bits),
    /// then decodes delta-coded lengths for symbols `first..last`.
    fn read_lengths(&mut self, tree: Tree, first: usize, last: usize) -> Result<()> {
        let mut pretree_lengths = vec![0usize; PRETREE_MAXSYMBOLS];
        for len in pretree_lengths.iter_mut() {
            *len = self.br.read_bits(4)? as usize;
        }
        if !is_complete(&pretree_lengths, PRETREE_MAXSYMBOLS) {
            return Err(Error::InvalidField {
                field: "incomplete LZX pretree",
                value: PRETREE_MAXSYMBOLS as u32,
            });
        }
        let pretree = DecodeTable::build(&pretree_lengths);

        let lens: &mut Vec<usize> = match tree {
            Tree::Main => &mut self.maintree_lengths,
            Tree::Length => &mut self.length_lengths,
        };
        let mut x = first;
        while x < last {
            if x >= lens.len() {
                return Err(Error::InvalidField {
                    field: "LZX length run past table",
                    value: x as u32,
                });
            }
            let z = pretree.decode(&mut || self.br.next_bit())? as usize;

            match z {
                17 => {
                    let run = self.br.read_bits(4)? as usize + 4;
                    for len in lens[x..].iter_mut().take(run) {
                        *len = 0;
                    }
                    x += run;
                }
                18 => {
                    let run = self.br.read_bits(5)? as usize + 20;
                    for len in lens[x..].iter_mut().take(run) {
                        *len = 0;
                    }
                    x += run;
                }
                19 => {
                    let run = self.br.read_bits(1)? as usize + 4;
                    let sym = pretree.decode(&mut || self.br.next_bit())? as usize;
                    let mut v = lens[x] as i64 - sym as i64;
                    if v < 0 {
                        v += 17;
                    }
                    for len in lens[x..].iter_mut().take(run) {
                        *len = v as usize;
                    }
                    x += run;
                }
                _ => {
                    let mut v = lens[x] as i64 - z as i64;
                    if v < 0 {
                        v += 17;
                    }
                    lens[x] = v as usize;
                    x += 1;
                }
            }
        }
        Ok(())
    }

    fn read_uncompressed_block_header(&mut self) -> Result<()> {
        self.intel_started = true;

        // Ruby: ensure_bits(16) if bits_left == 0, then flush — the raw
        // R0/R1/R2 reads start at the next unconsumed byte.
        if self.br.bits_left == 0 {
            self.br.ensure(16)?;
        }
        self.br.flush();

        let mut bytes = [0u8; 12];
        for b in bytes.iter_mut() {
            *b = self.br.raw_byte()?;
        }
        self.r0 = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        self.r1 = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        self.r2 = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]);
        Ok(())
    }

    /// Ruby `decode_huffman_block`: decodes until the planned run is
    /// exhausted; a match may overrun (returns the positive overrun for
    /// block_remaining adjustment, matching the Ruby negative remainder).
    fn decode_huffman_block(&mut self, run_length: usize) -> Result<i64> {
        let mut run_length: i64 = run_length as i64;
        while run_length > 0 {
            let main_element = self.maintree.decode(&mut || self.br.next_bit())? as usize;

            if main_element < NUM_CHARS {
                self.window[self.window_posn] = main_element as u8;
                self.window_posn += 1;
                run_length -= 1;
            } else {
                let match_length = self.decode_match(main_element)?;
                run_length -= match_length as i64;
            }
        }
        Ok(run_length)
    }

    /// Ruby `decode_match`: decodes length + offset, updates the LRU
    /// registers, copies the match, and returns the match length.
    fn decode_match(&mut self, main_element: usize) -> Result<usize> {
        let main_element = main_element - NUM_CHARS;

        let mut match_length = main_element & NUM_PRIMARY_LENGTHS;
        if match_length == NUM_PRIMARY_LENGTHS {
            if self.length_empty {
                return Err(Error::InvalidField {
                    field: "LZX length tree needed but empty",
                    value: 0,
                });
            }
            let length_footer = self.length_tree.decode(&mut || self.br.next_bit())? as usize;
            match_length += length_footer;
        }
        match_length += MIN_MATCH;

        let position_slot = main_element >> 3;

        match position_slot {
            0 => {}
            1 => {
                std::mem::swap(&mut self.r1, &mut self.r0);
            }
            2 => {
                std::mem::swap(&mut self.r2, &mut self.r0);
            }
            _ => {
                let extra = if position_slot >= 36 {
                    17
                } else {
                    EXTRA_BITS[position_slot]
                };
                let mut match_offset = POSITION_BASE[position_slot] - 2;

                if extra >= 3 && self.block_type == BLOCKTYPE_ALIGNED {
                    if extra > 3 {
                        let verbatim_bits = self.br.read_bits(extra - 3)? as usize;
                        match_offset += verbatim_bits << 3;
                    }
                    let aligned_bits =
                        self.aligned_tree.decode(&mut || self.br.next_bit())? as usize;
                    match_offset += aligned_bits;
                } else if extra > 0 {
                    let verbatim_bits = self.br.read_bits(extra)? as usize;
                    match_offset += verbatim_bits;
                }

                self.r2 = self.r1;
                self.r1 = self.r0;
                self.r0 = match_offset as u32;
            }
        }

        if self.window_posn + match_length > self.window_size {
            return Err(Error::InvalidField {
                field: "LZX match runs over window boundary",
                value: (self.window_posn + match_length) as u32,
            });
        }

        self.copy_match(self.r0 as usize, match_length)?;
        Ok(match_length)
    }

    /// Ruby `copy_match`: validates once (matches may not read before the
    /// stream start — no LZX DELTA reference data), then copies with the
    /// window wrapping at `window_size`.
    fn copy_match(&mut self, offset: usize, length: usize) -> Result<()> {
        if offset > self.window_posn && offset > self.offset {
            return Err(Error::InvalidField {
                field: "LZX match offset beyond stream",
                value: offset as u32,
            });
        }
        for _ in 0..length {
            let src = if offset > self.window_posn {
                self.window_size - (offset - self.window_posn)
            } else {
                self.window_posn - offset
            };
            self.window[self.window_posn] = self.window[src];
            self.window_posn += 1;
        }
        Ok(())
    }

    fn decode_uncompressed_block(&mut self, run_length: usize) -> Result<()> {
        for _ in 0..run_length {
            let byte = self.br.raw_byte()?;
            self.window[self.window_posn] = byte;
            self.window_posn += 1;
        }
        Ok(())
    }

    fn should_apply_e8_transform(&self, frame_size: usize) -> bool {
        self.intel_started && self.intel_filesize > 0 && self.frame < 32_768 && frame_size > 10
    }

    fn apply_e8_transform(&mut self, frame_size: usize) -> Vec<u8> {
        let mut e8_buf = self.window[self.frame_posn..self.frame_posn + frame_size].to_vec();
        let mut data_pos = 0usize;
        let data_end = frame_size.saturating_sub(10);
        let mut cur_pos = self.offset;

        while data_pos < data_end {
            if e8_buf[data_pos] != 0xE8 {
                data_pos += 1;
                cur_pos += 1;
                continue;
            }

            let abs_off = u32::from_le_bytes([
                e8_buf[data_pos + 1],
                e8_buf[data_pos + 2],
                e8_buf[data_pos + 3],
                e8_buf[data_pos + 4],
            ]) as i32 as i64;

            if abs_off >= -(cur_pos as i64) && abs_off < self.intel_filesize as i64 {
                let rel_off = if abs_off >= 0 {
                    abs_off - cur_pos as i64
                } else {
                    abs_off + self.intel_filesize as i64
                };
                let rel = rel_off as u32;
                e8_buf[data_pos + 1..data_pos + 5].copy_from_slice(&rel.to_le_bytes());
            }

            data_pos += 5;
            cur_pos += 5;
        }

        e8_buf
    }
}

/// Compress `input` into an LZX stream, byte-for-byte identical to the
/// Ruby `Compressors::LZX` reference.
///
/// The reference encoder emits uncompressed (verbatim raw) frames only:
/// a one-bit Intel header, then one uncompressed block per 32 KiB frame
/// carrying the R0/R1/R2 offset registers (all 1) and the raw bytes.
#[must_use]
pub fn compress(input: &[u8]) -> Vec<u8> {
    if input.is_empty() {
        return Vec::new();
    }
    let mut writer = MsbBitWriter::new();
    writer.write_bits(0, 1); // Intel header: no E8 transform
    for chunk in input.chunks(FRAME_SIZE) {
        let block_length = chunk.len();
        writer.write_bits(BLOCKTYPE_UNCOMPRESSED, 3);
        writer.write_bits(((block_length >> 8) & 0xFFFF) as u32, 16);
        writer.write_bits((block_length & 0xFF) as u32, 8);
        writer.byte_align();
        for register in [1u32, 1, 1] {
            for byte in register.to_le_bytes() {
                writer.raw_byte(byte);
            }
        }
        for &byte in chunk {
            writer.raw_byte(byte);
        }
    }
    writer.flush();
    writer.out
}

/// Encode one uncompressed LZX block for a continuous folder stream.
///
/// `first` writes the stream's single Intel header bit (so the first
/// block starts a valid stream); `last` suppresses the 16-bit odd-length
/// padding byte between blocks.
#[must_use]
pub fn compress_block(chunk: &[u8], first: bool, last: bool) -> Vec<u8> {
    let mut writer = MsbBitWriter::new();
    if first {
        writer.write_bits(0, 1);
    }
    let block_length = chunk.len();
    writer.write_bits(BLOCKTYPE_UNCOMPRESSED, 3);
    writer.write_bits(((block_length >> 8) & 0xFFFF) as u32, 16);
    writer.write_bits((block_length & 0xFF) as u32, 8);
    writer.byte_align();
    for register in [1u32, 1, 1] {
        for byte in register.to_le_bytes() {
            writer.raw_byte(byte);
        }
    }
    for &byte in chunk {
        writer.raw_byte(byte);
    }
    if !last && chunk.len() % 2 == 1 {
        writer.raw_byte(0);
    }
    writer.flush();
    writer.out
}

struct MsbBitWriter {
    out: Vec<u8>,
    buffer: u64,
    bits: u32,
}

impl MsbBitWriter {
    fn new() -> Self {
        Self {
            out: Vec::new(),
            buffer: 0,
            bits: 0,
        }
    }

    fn write_bits(&mut self, value: u32, num_bits: u32) {
        let mask = if num_bits >= 32 {
            u32::MAX
        } else {
            (1u32 << num_bits) - 1
        };
        self.buffer = (self.buffer << num_bits) | u64::from(value & mask);
        self.bits += num_bits;
        while self.bits >= 16 {
            self.bits -= 16;
            let word = ((self.buffer >> self.bits) & 0xFFFF) as u16;
            self.out.push((word & 0xFF) as u8);
            self.out.push((word >> 8) as u8);
        }
        self.buffer &= if self.bits == 0 {
            0
        } else {
            (1u64 << self.bits) - 1
        };
    }

    fn byte_align(&mut self) {
        if self.bits == 0 {
            return;
        }
        let padding = (16 - self.bits) % 16;
        if padding > 0 {
            self.write_bits(0, padding);
        }
    }

    fn flush(&mut self) {
        if self.bits == 0 {
            return;
        }
        let padding = (16 - self.bits) % 16;
        self.buffer <<= padding;
        self.bits += padding;
        if self.bits == 16 {
            let word = (self.buffer & 0xFFFF) as u16;
            self.out.push((word & 0xFF) as u8);
            self.out.push((word >> 8) as u8);
        }
        self.buffer = 0;
        self.bits = 0;
    }

    fn raw_byte(&mut self, byte: u8) {
        if self.bits > 0 {
            self.flush();
        }
        self.out.push(byte);
    }
}
