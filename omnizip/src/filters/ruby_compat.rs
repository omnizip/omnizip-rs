//! Ruby-reference-compatible filter semantics for the FFI tier.
//!
//! The xz-style filters in this crate follow liblzma's branch-conversion
//! rules (used by the XZ container decoder). The Ruby reference gem's
//! `Omnizip::Filters::*` classes use their own, slightly different
//! transforms (valid-relative-address gating on x86, PC-relative bases,
//! per-slot IA-64 targets, etc.). The Ruby tier switches to Rust, so
//! these functions reproduce the Ruby reference's exact byte output and
//! accept the same stream `position` argument.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_lossless,
    clippy::too_many_lines
)]

fn read_u32_le(data: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]])
}

fn read_i32_le(data: &[u8], off: usize) -> i64 {
    let v = read_u32_le(data, off);
    if v >= 0x8000_0000 {
        i64::from(v) - 0x1_0000_0000
    } else {
        i64::from(v)
    }
}

fn write_u32_le(data: &mut [u8], off: usize, value: i64) {
    let v = (value as u64 & 0xFFFF_FFFF) as u32;
    data[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

fn read_u32_be(data: &[u8], off: usize) -> u32 {
    u32::from_be_bytes([data[off], data[off + 1], data[off + 2], data[off + 3]])
}

fn write_u32_be(data: &mut [u8], off: usize, value: u32) {
    data[off..off + 4].copy_from_slice(&value.to_be_bytes());
}

fn valid_relative_address(value: i64) -> bool {
    let unsigned = (value as u64 & 0xFFFF_FFFF) as u32;
    let high_byte = (unsigned >> 24) & 0xFF;
    high_byte == 0x00 || high_byte == 0xFF
}

fn sign_extend_26(v: i64) -> i64 {
    if v & (1 << 25) != 0 {
        v - (1 << 26)
    } else {
        v
    }
}

fn sign_extend_21(v: i64) -> i64 {
    if v & (1 << 20) != 0 {
        v - (1 << 21)
    } else {
        v
    }
}

fn bcj_x86_like(
    data: &[u8],
    position: i64,
    encode: bool,
    opcodes: &[u8],
    insn_size: usize,
) -> Vec<u8> {
    if data.len() < insn_size {
        return data.to_vec();
    }
    let mut result = data.to_vec();
    let mut i = 0usize;
    let limit = data.len() - insn_size;
    while i <= limit {
        let opcode = result[i];
        if opcodes.contains(&opcode) {
            let addr = read_i32_le(&result, i + 1);
            if encode {
                if valid_relative_address(addr) {
                    let absolute = addr + position + i as i64 + insn_size as i64;
                    write_u32_le(&mut result, i + 1, absolute);
                }
            } else {
                let relative = addr - (position + i as i64 + insn_size as i64);
                if valid_relative_address(relative) {
                    write_u32_le(&mut result, i + 1, relative);
                }
            }
            i += insn_size;
        } else {
            i += 1;
        }
    }
    result
}

/// `Omnizip::Filters::BcjX86` port (with `position`).
#[must_use]
pub fn ruby_bcj_x86(data: &[u8], position: i64, encode: bool) -> Vec<u8> {
    bcj_x86_like(data, position, encode, &[0xE8, 0xE9], 5)
}

/// `Omnizip::Filters::BCJ` generic architecture dispatcher port.
///
/// # Errors
///
/// Returns `Err` for an unknown architecture name.
pub fn ruby_bcj_generic(
    arch: &str,
    data: &[u8],
    position: i64,
    encode: bool,
) -> Result<Vec<u8>, String> {
    let (opcodes, insn_size): (&[u8], usize) = match arch {
        "x86" => (&[0xE8, 0xE9], 5),
        "arm" => (&[0x0A, 0x0B], 4),
        "armthumb" => (&[0xE8, 0xF0, 0xF1], 4),
        "arm64" => (&[0x00], 4),
        "powerpc" => (&[0x48, 0x18], 4),
        "ia64" => (&[0x04, 0x05, 0x06, 0x07, 0x08], 4),
        "sparc" => (&[0x04, 0x06, 0x07], 4),
        _ => return Err(format!("unsupported BCJ architecture: {arch}")),
    };
    Ok(bcj_x86_like(data, position, encode, opcodes, insn_size))
}

/// `Omnizip::Filters::BcjArm` port (with `position`).
#[must_use]
pub fn ruby_bcj_arm(data: &[u8], position: i64, encode: bool) -> Vec<u8> {
    const OPCODE_BL: u8 = 0xEB;
    const OFFSET_MASK: u32 = 0x00FF_FFFF;
    if data.len() < 4 {
        return data.to_vec();
    }
    let mut result = data.to_vec();
    let size = data.len() & !3usize;
    let pc = position + 4;
    let mut i = 0usize;
    while i < size {
        if result[i + 3] == OPCODE_BL {
            let instruction = read_u32_le(&result, i);
            let word_offset = (pc + i as i64) >> 2;
            let new_low = if encode {
                (i64::from(instruction) + word_offset) as u32 & OFFSET_MASK
            } else {
                (i64::from(instruction) - word_offset) as u32 & OFFSET_MASK
            };
            write_u32_le(&mut result, i, i64::from(new_low | 0xEB00_0000));
        }
        i += 4;
    }
    result
}

/// `Omnizip::Filters::BcjArm64` port (with `position`).
#[must_use]
pub fn ruby_bcj_arm64(data: &[u8], position: i64, encode: bool) -> Vec<u8> {
    const OPCODE_B_BL: u32 = 0x9400_0000;
    const MASK_B_BL: u32 = 0xFC00_0000;
    const OPCODE_ADRP: u32 = 0x9000_0000;
    const MASK_ADRP: u32 = 0x9F00_0000;
    if data.len() < 4 {
        return data.to_vec();
    }
    let mut result = data.to_vec();
    let size = data.len() & !3usize;
    let mut pc = position - 4;
    let mut i = 0usize;
    while i < size {
        let instruction = read_u32_le(&result, i);
        pc += 4;
        if instruction & MASK_B_BL == OPCODE_B_BL {
            if encode {
                let offset = sign_extend_26(i64::from(instruction & 0x03FF_FFFF));
                let absolute = (offset << 2) + pc;
                let new = OPCODE_B_BL | ((absolute >> 2) as u32 & 0x03FF_FFFF);
                write_u32_le(&mut result, i, i64::from(new));
            } else {
                let absolute = i64::from(instruction & 0x03FF_FFFF) << 2;
                let offset = (absolute - pc) >> 2;
                let new = OPCODE_B_BL | (offset as u32 & 0x03FF_FFFF);
                write_u32_le(&mut result, i, i64::from(new));
            }
            i += 4;
            continue;
        }
        if instruction & MASK_ADRP == OPCODE_ADRP {
            let immlo = (instruction >> 29) & 0x3;
            let immhi = (instruction >> 5) & 0x7FFFF;
            if encode {
                let offset = sign_extend_21(i64::from((immhi << 2) | immlo));
                let absolute = (offset << 12) + (pc & !0xFFF);
                let page = absolute >> 12;
                let new_immlo = (page & 0x3) as u32;
                let new_immhi = ((page >> 2) & 0x7FFFF) as u32;
                let new = (instruction & 0x9F00_001F) | (new_immlo << 29) | (new_immhi << 5);
                write_u32_le(&mut result, i, i64::from(new));
            } else {
                let absolute = i64::from((immhi << 2) | immlo) << 12;
                let offset = (absolute - (pc & !0xFFF)) >> 12;
                let new_immlo = (offset & 0x3) as u32;
                let new_immhi = ((offset >> 2) & 0x7FFFF) as u32;
                let new = (instruction & 0x9F00_001F) | (new_immlo << 29) | (new_immhi << 5);
                write_u32_le(&mut result, i, i64::from(new));
            }
        }
        i += 4;
    }
    result
}

/// `Omnizip::Filters::BcjPpc` port (with `position`).
#[must_use]
pub fn ruby_bcj_ppc(data: &[u8], position: i64, encode: bool) -> Vec<u8> {
    const OPCODE_BASE: u32 = 0x4800_0000;
    const OPCODE_MASK: u32 = 0xFC00_0003;
    const OPCODE_PATTERN: u32 = 0x4800_0001;
    const OFFSET_MASK: u32 = 0x03FF_FFFC;
    if data.len() < 4 {
        return data.to_vec();
    }
    let mut result = data.to_vec();
    let size = data.len() & !3usize;
    let mut pc = position - 4;
    let mut i = 0usize;
    while i < size {
        let instruction = read_u32_be(&result, i);
        pc += 4;
        if instruction & OPCODE_MASK == OPCODE_PATTERN {
            let new = if encode {
                let offset = sign_extend_26(i64::from(instruction & OFFSET_MASK));
                let absolute = offset + pc;
                OPCODE_BASE | (absolute as u32 & OFFSET_MASK) | 1
            } else {
                let absolute = i64::from(instruction & OFFSET_MASK);
                let offset = absolute - pc;
                OPCODE_BASE | (offset as u32 & OFFSET_MASK) | 1
            };
            write_u32_be(&mut result, i, new);
        }
        i += 4;
    }
    result
}

/// `Omnizip::Filters::BcjSparc` port (with `position`).
#[must_use]
pub fn ruby_bcj_sparc(data: &[u8], position: i64, encode: bool) -> Vec<u8> {
    const FLAG: i64 = 1 << 22;
    const OFFSET_MASK: i64 = (FLAG << 3) - 1;
    if data.len() < 4 {
        return data.to_vec();
    }
    let mut result = data.to_vec();
    let size = data.len() & !3usize;
    let mut pc = position - 4;
    let mut i = 0usize;
    while i < size {
        let instruction = read_u32_be(&result, i);
        pc += 4;
        let mut test_val = i64::from(instruction) + (5i64 << 29);
        test_val ^= 7i64 << 29;
        test_val += FLAG;
        if test_val & (-(FLAG << 1)) == 0 {
            let new = if encode {
                let absolute = ((i64::from(instruction) << 2) & OFFSET_MASK) + pc;
                (((absolute & OFFSET_MASK) >> 2) as u32) | (1 << 30)
            } else {
                let absolute = (i64::from(instruction) << 2) & OFFSET_MASK;
                let offset = absolute - pc;
                (((offset & OFFSET_MASK) >> 2) as u32) | (1 << 30)
            };
            write_u32_be(&mut result, i, new);
        }
        i += 4;
    }
    result
}

/// `Omnizip::Filters::BcjIa64` port (with `position`).
#[must_use]
pub fn ruby_bcj_ia64(data: &[u8], position: i64, encode: bool) -> Vec<u8> {
    const BUNDLE_SIZE: usize = 16;
    const TEMPLATE_MASKS: u32 = 0x334B_0000;
    if data.len() < BUNDLE_SIZE {
        return data.to_vec();
    }
    let mut result = data.to_vec();
    let size = data.len() & !(BUNDLE_SIZE - 1);
    let mut i = 0usize;
    let mut pc = (position >> 4) << 1;
    while i < size {
        let template = result[i] & 0x1E;
        let mask = (TEMPLATE_MASKS >> template) & 3;
        pc += 2;
        let bundle_start = i;
        i += BUNDLE_SIZE;
        if mask == 0 {
            continue;
        }
        let mut slot_offset = 0usize;
        let mut m = mask;
        for _ in 0..3 {
            if m == 0 {
                break;
            }
            if m & 1 != 0 {
                process_ia64_slot(&mut result, bundle_start + 1 + slot_offset, pc, encode);
            }
            m >>= 1;
            slot_offset += 5;
        }
    }
    result
}

fn process_ia64_slot(data: &mut [u8], offset: usize, pc: i64, encode: bool) {
    let bytes = &data[offset..offset + 5];
    let instruction = u64::from(bytes[0])
        | (u64::from(bytes[1]) << 8)
        | (u64::from(bytes[2]) << 16)
        | (u64::from(bytes[3]) << 24)
        | (u64::from(bytes[4]) << 32);
    let opcode = (instruction >> 37) & 0xF;
    if opcode != 5 {
        return;
    }
    let target = ((instruction >> 13) & 0x1FF_FFFF) as i64;
    let new_target = if encode {
        (target + pc) & 0x1FF_FFFF
    } else {
        (target - pc) & 0x1FF_FFFF
    } as u64;
    let new_instruction = (instruction & !(0x1FF_FFFFu64 << 13)) | (new_target << 13);
    for (j, byte) in new_instruction.to_le_bytes().iter().take(5).enumerate() {
        data[offset + j] = *byte;
    }
}

/// Apply one chunk of the Ruby `XzDeltaFilter` algorithm to a caller-owned
/// 256-byte history buffer and position byte. Returns the transformed bytes.
///
/// # Errors
///
/// Returns an error when `distance` is outside 1..=256.
pub fn xz_delta_apply_state(
    distance: usize,
    encode: bool,
    history: &mut [u8; 256],
    pos: &mut u8,
    data: &[u8],
) -> Result<Vec<u8>, String> {
    if !(1..=256).contains(&distance) {
        return Err(format!(
            "distance must be between 1 and 256, got {distance}"
        ));
    }
    let mut result = data.to_vec();
    for (i, &byte) in data.iter().enumerate() {
        let p = usize::from(*pos);
        let tmp = history[(distance + p) & 0xFF];
        if encode {
            history[p] = byte;
            result[i] = byte.wrapping_sub(tmp);
        } else {
            let restored = byte.wrapping_add(tmp);
            result[i] = restored;
            history[p] = restored;
        }
        *pos = pos.wrapping_sub(1);
    }
    Ok(result)
}

/// XZ Utils delta filter with persistent 256-byte circular history.
///
/// Matches Ruby `Omnizip::Filters::XzDeltaFilter`: the state carries
/// across `encode`/`decode` calls (unlike the stateless 7-Zip-style
/// [`DeltaFilter`](omnizip::filters::DeltaFilter)).
pub struct XzDeltaFilter {
    distance: usize,
    pos: u8,
    history: [u8; 256],
}

impl XzDeltaFilter {
    /// Construct with distance 1..=256.
    ///
    /// # Errors
    ///
    /// Returns an error when `distance` is out of range.
    pub fn new(distance: usize) -> Result<Self, String> {
        if !(1..=256).contains(&distance) {
            return Err(format!(
                "distance must be between 1 and 256, got {distance}"
            ));
        }
        Ok(Self {
            distance,
            pos: 0,
            history: [0u8; 256],
        })
    }

    /// Reset history and position.
    pub fn reset(&mut self) {
        self.pos = 0;
        self.history = [0u8; 256];
    }

    /// Current distance.
    #[must_use]
    pub fn distance(&self) -> usize {
        self.distance
    }

    /// Encode `data`, updating persistent state.
    pub fn encode(&mut self, data: &[u8]) -> Vec<u8> {
        self.apply(data, true)
    }

    /// Decode `data`, updating persistent state.
    pub fn decode(&mut self, data: &[u8]) -> Vec<u8> {
        self.apply(data, false)
    }

    fn apply(&mut self, data: &[u8], encode: bool) -> Vec<u8> {
        let mut result = data.to_vec();
        for (i, &byte) in data.iter().enumerate() {
            let pos = usize::from(self.pos);
            let tmp = self.history[(self.distance + pos) & 0xFF];
            if encode {
                self.history[pos] = byte;
                result[i] = byte.wrapping_sub(tmp);
            } else {
                let restored = byte.wrapping_add(tmp);
                result[i] = restored;
                self.history[pos] = restored;
            }
            self.pos = self.pos.wrapping_sub(1);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn x86_matches_ruby_valid_gate_and_position() {
        assert_eq!(
            ruby_bcj_x86(b"\xE8\x00\x00\x00\x00", 0, true),
            b"\xE8\x05\x00\x00\x00"
        );
        // Invalid high byte is left untouched (Ruby valid_relative_address?).
        assert_eq!(
            ruby_bcj_x86(b"\xE8\x01\x02\x03\x04", 0, true),
            b"\xE8\x01\x02\x03\x04"
        );
        let enc = ruby_bcj_x86(b"\xE8\x00\x00\x00\x00", 100, true);
        assert_eq!(ruby_bcj_x86(&enc, 100, false), b"\xE8\x00\x00\x00\x00");
    }

    #[test]
    fn arm_roundtrip_with_position() {
        let mut data = vec![0u8; 64];
        data[3] = 0xEB;
        data[0] = 0x10;
        let enc = ruby_bcj_arm(&data, 128, true);
        assert_eq!(ruby_bcj_arm(&enc, 128, false), data);
    }

    #[test]
    fn arm64_roundtrip_with_position() {
        let mut data = vec![0u8; 64];
        let instr = 0x9400_0000u32 | 0x0010_0000;
        data[0..4].copy_from_slice(&instr.to_le_bytes());
        let enc = ruby_bcj_arm64(&data, 4096, true);
        assert_eq!(ruby_bcj_arm64(&enc, 4096, false), data);
    }

    #[test]
    fn ppc_sparc_ia64_roundtrip() {
        let mut ppc = vec![0u8; 64];
        ppc[4..8].copy_from_slice(&0x4800_0001u32.to_be_bytes());
        ppc[8..12].copy_from_slice(&0x4BFF_FFFD_u32.to_be_bytes());
        let enc = ruby_bcj_ppc(&ppc, 1024, true);
        assert_eq!(ruby_bcj_ppc(&enc, 1024, false), ppc);

        let mut sparc = vec![0u8; 64];
        sparc[0..4].copy_from_slice(&0x4000_0000u32.to_be_bytes());
        sparc[8..12].copy_from_slice(&0x4000_0100u32.to_be_bytes());
        let enc = ruby_bcj_sparc(&sparc, 512, true);
        assert_eq!(ruby_bcj_sparc(&enc, 512, false), sparc);

        let mut ia64 = vec![0u8; 64];
        ia64[0] = 0x10;
        ia64[16] = 0x10;
        let enc = ruby_bcj_ia64(&ia64, 256, true);
        assert_eq!(ruby_bcj_ia64(&enc, 256, false), ia64);
    }

    #[test]
    fn xz_delta_is_stateful_across_calls() {
        let data: Vec<u8> = (0..600u32).map(|i| (i * 3) as u8).collect();
        let mut enc = XzDeltaFilter::new(4).unwrap();
        let e1 = enc.encode(&data[..300]);
        let e2 = enc.encode(&data[300..]);
        let mut dec = XzDeltaFilter::new(4).unwrap();
        let d1 = dec.decode(&e1);
        let d2 = dec.decode(&e2);
        let mut joined = d1;
        joined.extend_from_slice(&d2);
        assert_eq!(joined, data);
    }

    #[test]
    fn generic_bcj_supports_all_architectures() {
        for arch in [
            "x86", "arm", "armthumb", "arm64", "powerpc", "ia64", "sparc",
        ] {
            let data: Vec<u8> = (0..256u32).map(|i| (i * 7) as u8).collect();
            let enc = ruby_bcj_generic(arch, &data, 64, true).unwrap();
            let dec = ruby_bcj_generic(arch, &enc, 64, false).unwrap();
            assert_eq!(dec, data, "{arch}");
        }
    }
}
