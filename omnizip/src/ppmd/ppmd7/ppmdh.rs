//! Ppmd7 (PPMdH) — the 7-Zip wire-compatible model and 7z range coder.
//!
//! Line-by-line port of 7-Zip's `C/Ppmd7.c`, `C/Ppmd7Enc.c` and
//! `C/Ppmd7Dec.c` (Igor Pavlov, public domain; based on PPMd var. H
//! (2001) by Dmitry Shkarin, public domain). The arena is a `Vec<u8>`
//! addressed by 32-bit byte offsets (the non-`PPMD_32BIT` reference
//! build of the C code works the same way: every internal reference is
//! a `UInt32` offset from `Base`).
//!
//! The produced bitstream is the `Ppmd7z` (7z) variant: the 7z range
//! coder, no end marker (the container carries the uncompressed size),
//! properties = `order` (1 byte) + `memSize` (u32 LE) in the 7z coder
//! properties layout.
//!
//! ## Memory map (offsets from the start of `mem`)
//!
//! ```text
//! [ align ]  alignment padding (AlignOffset = (4 - size) & 3)
//! [ Text  ]  raw text grown up; raw-successor offsets point here
//! [ UnitsStart ]  state vectors and contexts (12-byte units)
//! [ LoUnit ]  free area (state vectors grow up, contexts grow down)
//! [ HiUnit ]
//! [ Size  ]  end; the root order-0 context lives at the top unit
//! ```
//!
//! Successor links are `UInt32` offsets: 0 = NULL, `< Text` = raw-text
//! position (RAW-successor), `>= UnitsStart` = context record.

#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::cast_lossless,
    clippy::too_many_lines,
    clippy::similar_names,
    clippy::many_single_char_names
)]

/// Maximum symbol frequency (Ppmd7.c `MAX_FREQ`).
const MAX_FREQ: u32 = 124;
/// Bytes per allocation unit (a context is exactly one unit).
const UNIT_SIZE: u32 = 12;
/// Number of size classes (PPMD_N1 + N2 + N3 + N4 = 4 + 4 + 4 + 26).
const PPMD_NUM_INDEXES: usize = 38;
/// 7-Zip Ppmd7 minimum memory size.
pub const PPMD7_MIN_MEM_SIZE: u32 = 1 << 11;
/// 7-Zip Ppmd7 maximum memory size.
pub const PPMD7_MAX_MEM_SIZE: u32 = 0xFFFF_FFFF - 12 * 3;
/// 7-Zip Ppmd7 order limits.
pub const PPMD7_MIN_ORDER: u32 = 2;
/// 7-Zip Ppmd7 order upper bound (7z itself encodes 2..=32).
pub const PPMD7_MAX_ORDER: u32 = 64;

const K_TOP_VALUE: u32 = 1 << 24;
const PPMD_INT_BITS: u32 = 7;
const PPMD_PERIOD_BITS: u32 = 7;
const PPMD_BIN_SCALE: u32 = 1 << (PPMD_INT_BITS + PPMD_PERIOD_BITS);
const EMPTY_NODE: u16 = 0;

const PPMD7_K_EXP_ESCAPE: [u8; 16] = [25, 14, 9, 7, 5, 5, 4, 4, 4, 3, 3, 3, 2, 2, 2, 2];
const PPMD7_K_INIT_BIN_ESC: [u16; 8] = [
    0x3CDD, 0x1F3F, 0x59BF, 0x48F3, 0x64A1, 0x5ABC, 0x6632, 0x6051,
];

const PPMD7_SYM_END: i32 = -1;
const PPMD7_SYM_ERROR: i32 = -2;

#[derive(Clone, Copy, Default)]
struct See {
    summ: u16,
    shift: u8,
    count: u8,
}

impl See {
    fn update(&mut self) {
        if self.shift < PPMD_PERIOD_BITS as u8 {
            self.count = self.count.wrapping_sub(1);
            if self.count == 0 {
                self.summ = self.summ.wrapping_shl(1);
                self.count = (3u16 << self.shift) as u8;
                self.shift += 1;
            }
        }
    }
}

fn get_mean(summ: u32) -> u32 {
    (summ + (1 << (PPMD_PERIOD_BITS - 2))) >> PPMD_PERIOD_BITS
}

fn update_prob_1(prob: u32) -> u32 {
    prob - get_mean(prob)
}

fn hi_bits_flag_3(sym: u8) -> u32 {
    (((u32::from(sym) + 0xC0) >> (8 - 3)) & (1 << 3)) as u32
}

fn hi_bits_flag_4(sym: u8) -> u32 {
    (((u32::from(sym) + 0xC0) >> (8 - 4)) & (1 << 4)) as u32
}

/// 7z range encoder state (`CPpmd7z_RangeEnc`).
pub struct Ppmd7zRangeEnc {
    range: u32,
    cache: u8,
    low: u64,
    cache_size: u64,
    out: Vec<u8>,
}

impl Ppmd7zRangeEnc {
    #[must_use]
    pub fn new() -> Self {
        Self {
            range: 0xFFFF_FFFF,
            cache: 0,
            low: 0,
            cache_size: 1,
            out: Vec::new(),
        }
    }

    fn shift_low(&mut self) {
        if (self.low as u32) < 0xFF00_0000 || (self.low >> 32) != 0 {
            let mut temp = self.cache;
            loop {
                self.out.push(temp.wrapping_add((self.low >> 32) as u8));
                temp = 0xFF;
                self.cache_size -= 1;
                if self.cache_size == 0 {
                    break;
                }
            }
            self.cache = ((self.low as u32) >> 24) as u8;
        }
        self.cache_size += 1;
        self.low = ((self.low as u32) << 8) as u64;
    }

    fn norm1(&mut self) {
        if self.range < K_TOP_VALUE {
            self.range <<= 8;
            self.shift_low();
        }
    }

    fn norm(&mut self) {
        self.norm1();
        self.norm1();
    }

    /// `RC_Encode`: no normalization (the escape loop normalizes at its top).
    fn encode(&mut self, start: u32, size: u32) {
        self.low += u64::from(start) * u64::from(self.range);
        self.range = self.range.wrapping_mul(size);
    }

    /// `RC_EncodeFinal`: encode and normalize.
    fn encode_final(&mut self, start: u32, size: u32) {
        self.encode(start, size);
        self.norm();
    }

    /// Flush the range coder (5 `ShiftLow` calls).
    pub fn flush(&mut self) {
        for _ in 0..5 {
            self.shift_low();
        }
    }

    /// Take the encoded bytes.
    #[must_use]
    pub fn finish(self) -> Vec<u8> {
        self.out
    }
}

impl Default for Ppmd7zRangeEnc {
    fn default() -> Self {
        Self::new()
    }
}

/// 7z range decoder state over a byte source (`CPpmd7_RangeDec`).
pub struct Ppmd7zRangeDec<'a> {
    range: u32,
    code: u32,
    data: &'a [u8],
    pos: usize,
}

impl<'a> Ppmd7zRangeDec<'a> {
    #[must_use]
    pub fn new(data: &'a [u8]) -> Self {
        Self {
            range: 0xFFFF_FFFF,
            code: 0,
            data,
            pos: 0,
        }
    }

    fn read_byte(&mut self) -> u8 {
        let b = self.data.get(self.pos).copied().unwrap_or(0);
        self.pos += 1;
        b
    }

    /// `Ppmd7z_RangeDec_Init`: first byte must be 0, then 4 code bytes.
    pub fn init(&mut self) -> bool {
        self.code = 0;
        self.range = 0xFFFF_FFFF;
        if self.read_byte() != 0 {
            return false;
        }
        for _ in 0..4 {
            self.code = (self.code << 8) | u32::from(self.read_byte());
        }
        self.code < 0xFFFF_FFFF
    }

    fn norm1(&mut self) {
        if self.range < K_TOP_VALUE {
            self.code = (self.code << 8) | u32::from(self.read_byte());
            self.range <<= 8;
        }
    }

    fn norm(&mut self) {
        self.norm1();
        self.norm1();
    }

    /// `RC_GetThreshold(total)`: divides `range` by `total`, returns
    /// `code / range`.
    fn get_threshold(&mut self, total: u32) -> u32 {
        self.range /= total;
        self.code / self.range
    }

    /// `RC_Decode`: no normalization.
    fn decode(&mut self, start: u32, size: u32) {
        self.code = self.code.wrapping_sub(start.wrapping_mul(self.range));
        self.range = self.range.wrapping_mul(size);
    }

    /// `RC_DecodeFinal`: decode and normalize.
    fn decode_final(&mut self, start: u32, size: u32) {
        self.decode(start, size);
        self.norm();
    }

    /// Whether the stream ended cleanly (`Ppmd7z_RangeDec_IsFinishedOK`).
    #[must_use]
    pub fn is_finished_ok(&self) -> bool {
        self.code == 0
    }
}

/// The PPMdH model + allocator (`CPpmd7`).
pub struct Ppmd7 {
    min_context: u32,
    max_context: u32,
    found_state: u32,
    order_fall: u32,
    init_esc: u32,
    prev_success: u32,
    max_order: u32,
    hi_bits_flag: u32,
    run_length: i32,
    init_rl: i32,
    size: u32,
    glue_count: u32,
    align_offset: u32,
    lo_unit: u32,
    hi_unit: u32,
    text: u32,
    units_start: u32,
    mem: Vec<u8>,
    indx2units: [u8; PPMD_NUM_INDEXES],
    units2indx: [u8; 128],
    free_list: [u32; PPMD_NUM_INDEXES],
    ns2bs_indx: [u8; 256],
    ns2indx: [u8; 256],
    exp_escape: [u8; 16],
    dummy_see: See,
    see: [[See; 16]; 25],
    bin_summ: [[u16; 64]; 128],
}

impl Ppmd7 {
    /// Allocate a model with `mem_size` bytes of arena and initialise it
    /// for `order` (2..=64). Returns `None` if `mem_size` is outside
    /// [`PPMD7_MIN_MEM_SIZE`]`..=`[`PPMD7_MAX_MEM_SIZE`] or `order` is
    /// outside `2..=64`, or if the arena cannot be allocated.
    #[must_use]
    pub fn new(order: u32, mem_size: u32) -> Option<Self> {
        if !(PPMD7_MIN_ORDER..=PPMD7_MAX_ORDER).contains(&order)
            || mem_size < PPMD7_MIN_MEM_SIZE
            || mem_size > PPMD7_MAX_MEM_SIZE
        {
            return None;
        }
        let align_offset = (4u32.wrapping_sub(mem_size)) & 3;
        let total = (align_offset + mem_size) as usize;
        let mut mem: Vec<u8> = Vec::new();
        mem.try_reserve_exact(total).ok()?;
        mem.resize(total, 0);
        let mut p = Self {
            min_context: 0,
            max_context: 0,
            found_state: 0,
            order_fall: 0,
            init_esc: 0,
            prev_success: 0,
            max_order: order,
            hi_bits_flag: 0,
            run_length: 0,
            init_rl: 0,
            size: mem_size,
            glue_count: 0,
            align_offset,
            lo_unit: 0,
            hi_unit: 0,
            text: 0,
            units_start: 0,
            mem,
            indx2units: [0; PPMD_NUM_INDEXES],
            units2indx: [0; 128],
            free_list: [0; PPMD_NUM_INDEXES],
            ns2bs_indx: [0; 256],
            ns2indx: [0; 256],
            exp_escape: [0; 16],
            dummy_see: See::default(),
            see: [[See::default(); 16]; 25],
            bin_summ: [[0u16; 64]; 128],
        };
        p.construct();
        p.init(order);
        Some(p)
    }

    // ---- arena accessors ----

    #[inline]
    fn r8(&self, off: u32) -> u8 {
        self.mem[off as usize]
    }

    #[inline]
    fn w8(&mut self, off: u32, v: u8) {
        self.mem[off as usize] = v;
    }

    #[inline]
    fn r16(&self, off: u32) -> u16 {
        let o = off as usize;
        u16::from_le_bytes([self.mem[o], self.mem[o + 1]])
    }

    #[inline]
    fn w16(&mut self, off: u32, v: u16) {
        let o = off as usize;
        let b = v.to_le_bytes();
        self.mem[o] = b[0];
        self.mem[o + 1] = b[1];
    }

    #[inline]
    fn r32(&self, off: u32) -> u32 {
        let o = off as usize;
        u32::from_le_bytes([
            self.mem[o],
            self.mem[o + 1],
            self.mem[o + 2],
            self.mem[o + 3],
        ])
    }

    #[inline]
    fn w32(&mut self, off: u32, v: u32) {
        let o = off as usize;
        let b = v.to_le_bytes();
        self.mem[o..o + 4].copy_from_slice(&b);
    }

    // ---- state (6-byte) and context (12-byte) field accessors ----
    //
    // State:   Symbol @0 (u8), Freq @1 (u8), Successor_0 @2 (u16),
    //          Successor_1 @4 (u16) — the successor is the two u16 halves
    //          as a 32-bit little-endian value.
    // Context: NumStats @0 (u16), Union2 @2 (SummFreq u16 | Symbol+Freq),
    //          Union4 @4 (Stats u32 | two successor halves), Suffix @8 (u32).
    // One-state context: ONE_STATE(c) is the state at c + 2.

    #[inline]
    fn state_symbol(&self, s: u32) -> u8 {
        self.r8(s)
    }

    #[inline]
    fn state_freq(&self, s: u32) -> u8 {
        self.r8(s + 1)
    }

    #[inline]
    fn set_state_freq(&mut self, s: u32, v: u8) {
        self.w8(s + 1, v);
    }

    #[inline]
    fn state_successor(&self, s: u32) -> u32 {
        u32::from(self.r16(s + 2)) | (u32::from(self.r16(s + 4)) << 16)
    }

    #[inline]
    fn set_state_successor(&mut self, s: u32, v: u32) {
        self.w16(s + 2, v as u16);
        self.w16(s + 4, (v >> 16) as u16);
    }

    #[inline]
    fn read_state(&self, s: u32) -> [u8; 6] {
        let o = s as usize;
        let mut st = [0u8; 6];
        st.copy_from_slice(&self.mem[o..o + 6]);
        st
    }

    #[inline]
    fn write_state(&mut self, s: u32, st: [u8; 6]) {
        let o = s as usize;
        self.mem[o..o + 6].copy_from_slice(&st);
    }

    #[inline]
    fn ctx_num_stats(&self, c: u32) -> u16 {
        self.r16(c)
    }

    #[inline]
    fn set_ctx_num_stats(&mut self, c: u32, v: u16) {
        self.w16(c, v);
    }

    #[inline]
    fn ctx_summ_freq(&self, c: u32) -> u16 {
        self.r16(c + 2)
    }

    #[inline]
    fn set_ctx_summ_freq(&mut self, c: u32, v: u16) {
        self.w16(c + 2, v);
    }

    #[inline]
    fn ctx_one_symbol(&self, c: u32) -> u8 {
        self.r8(c + 2)
    }

    #[inline]
    fn ctx_one_freq(&self, c: u32) -> u8 {
        self.r8(c + 3)
    }

    #[inline]
    fn ctx_stats(&self, c: u32) -> u32 {
        self.r32(c + 4)
    }

    #[inline]
    fn set_ctx_stats(&mut self, c: u32, v: u32) {
        self.w32(c + 4, v);
    }

    #[inline]
    fn ctx_suffix(&self, c: u32) -> u32 {
        self.r32(c + 8)
    }

    #[inline]
    fn set_ctx_suffix(&mut self, c: u32, v: u32) {
        self.w32(c + 8, v);
    }

    // ---- size-class helpers (U2B / U2I / I2U) ----

    #[inline]
    fn u2b(nu: u32) -> u32 {
        nu * UNIT_SIZE
    }

    #[inline]
    fn u2i(&self, nu: u32) -> usize {
        self.units2indx[(nu - 1) as usize] as usize
    }

    #[inline]
    fn i2u(&self, indx: usize) -> u32 {
        u32::from(self.indx2units[indx])
    }

    fn swap_states(&mut self, s: u32) {
        // SWAP_STATES(s): swap the 6-byte states at s and s - 6.
        let a = self.read_state(s - 6);
        let b = self.read_state(s);
        self.write_state(s - 6, b);
        self.write_state(s, a);
    }

    fn copy12(&mut self, dest: u32, src: u32, units: u32) {
        let n = (units * UNIT_SIZE) as usize;
        let s = src as usize;
        self.mem.copy_within(s..s + n, dest as usize);
    }

    // ---- Ppmd7_Construct ----

    fn construct(&mut self) {
        let mut k = 0usize;
        for i in 0..PPMD_NUM_INDEXES {
            let mut step = if i >= 12 { 4 } else { (i >> 2) + 1 };
            loop {
                self.units2indx[k] = i as u8;
                k += 1;
                step -= 1;
                if step == 0 {
                    break;
                }
            }
            self.indx2units[i] = k as u8;
        }

        self.ns2bs_indx[0] = 0 << 1;
        self.ns2bs_indx[1] = 1 << 1;
        for i in 2..11 {
            self.ns2bs_indx[i] = 2 << 1;
        }
        for i in 11..256 {
            self.ns2bs_indx[i] = 3 << 1;
        }

        // NS2Indx: 0, 1, 2, then m repeated k times (k counting up from m - 2).
        for i in 0..3 {
            self.ns2indx[i] = i as u8;
        }
        let mut m = 3u32;
        let mut k = 1u32;
        for i in 3..256 {
            self.ns2indx[i] = m as u8;
            k -= 1;
            if k == 0 {
                m += 1;
                k = m - 2;
            }
        }

        self.exp_escape.copy_from_slice(&PPMD7_K_EXP_ESCAPE);
    }

    // ---- internal allocator ----

    fn insert_node(&mut self, node: u32, indx: usize) {
        let next = self.free_list[indx];
        self.w32(node, next);
        self.free_list[indx] = node;
    }

    fn remove_node(&mut self, indx: usize) -> u32 {
        let node = self.free_list[indx];
        self.free_list[indx] = self.r32(node);
        node
    }

    fn split_block(&mut self, ptr: u32, old_indx: usize, new_indx: usize) {
        let nu = self.i2u(old_indx) - self.i2u(new_indx);
        let ptr = ptr + Self::u2b(self.i2u(new_indx));
        let mut i = self.u2i(nu);
        if self.i2u(i) != nu {
            i -= 1;
            let k = self.i2u(i);
            self.insert_node(ptr + Self::u2b(k), (nu - k - 1) as usize);
        }
        self.insert_node(ptr, i);
    }

    /// `Ppmd7_GlueFreeBlocks`: coalesce adjacent free blocks and refill
    /// the free lists.
    fn glue_free_blocks(&mut self) {
        let mut n: u32 = 0;
        self.glue_count = 255;

        // Guard node at LoUnit.
        if self.lo_unit != self.hi_unit {
            self.w16(self.lo_unit, 1);
        }

        // Collect every free-list node into one list (Node: Stamp@0, NU@2,
        // Next@4).
        for i in 0..PPMD_NUM_INDEXES {
            let nu = u16::from(self.indx2units[i]);
            let mut next = self.free_list[i];
            self.free_list[i] = 0;
            while next != 0 {
                // `un->NextRef` in the C union reads the free-list link
                // that InsertNode wrote at offset 0 (the Node.Stamp
                // overlay), not Node.Next at offset 4.
                let tmp = next;
                next = self.r32(tmp);
                self.w16(tmp, EMPTY_NODE);
                self.w16(tmp + 2, nu);
                self.w32(tmp + 4, n);
                n = tmp;
            }
        }

        let mut head: u32 = n;
        // Glue adjacent free blocks.
        let mut prev_node: Option<u32> = None;
        while n != 0 {
            let node = n;
            let mut nu = u32::from(self.r16(node + 2));
            n = self.r32(node + 4);
            if nu == 0 {
                match prev_node {
                    Some(p) => self.w32(p + 4, n),
                    None => head = n,
                }
                continue;
            }
            prev_node = Some(node);
            loop {
                let node2 = node + nu * UNIT_SIZE;
                nu += u32::from(self.r16(node2 + 2));
                if self.r16(node2) != EMPTY_NODE || nu >= 0x10000 {
                    break;
                }
                self.w16(node + 2, nu as u16);
                self.w16(node2 + 2, 0);
            }
        }

        // Fill the free lists.
        let mut n = head;
        while n != 0 {
            let mut node = n;
            let mut nu = u32::from(self.r16(node + 2));
            n = self.r32(node + 4);
            if nu == 0 {
                continue;
            }
            while nu > 128 {
                self.insert_node(node, PPMD_NUM_INDEXES - 1);
                nu -= 128;
                node += 128 * UNIT_SIZE;
            }
            let mut i = self.u2i(nu);
            if self.i2u(i) != nu {
                i -= 1;
                let k = self.i2u(i);
                self.insert_node(node + k * UNIT_SIZE, (nu - k - 1) as usize);
            }
            self.insert_node(node, i);
        }
    }

    fn alloc_units_rare(&mut self, indx: usize) -> u32 {
        if self.glue_count == 0 {
            self.glue_free_blocks();
            if self.free_list[indx] != 0 {
                return self.remove_node(indx);
            }
        }
        let mut i = indx;
        loop {
            i += 1;
            if i == PPMD_NUM_INDEXES {
                let num_bytes = Self::u2b(self.i2u(indx));
                let us = self.units_start;
                self.glue_count = self.glue_count.wrapping_sub(1);
                return if us.wrapping_sub(self.text) > num_bytes {
                    self.units_start = us - num_bytes;
                    us - num_bytes
                } else {
                    0
                };
            }
            if self.free_list[i] != 0 {
                break;
            }
        }
        let block = self.remove_node(i);
        self.split_block(block, i, indx);
        block
    }

    fn alloc_units(&mut self, indx: usize) -> u32 {
        if self.free_list[indx] != 0 {
            return self.remove_node(indx);
        }
        let num_bytes = Self::u2b(self.i2u(indx));
        let lo = self.lo_unit;
        if self.hi_unit - lo >= num_bytes {
            self.lo_unit = lo + num_bytes;
            return lo;
        }
        self.alloc_units_rare(indx)
    }

    // ---- Ppmd7_RestartModel / Ppmd7_Init ----

    fn restart_model(&mut self) {
        self.free_list = [0; PPMD_NUM_INDEXES];

        self.text = self.align_offset;
        self.hi_unit = self.text + self.size;
        self.lo_unit = self.hi_unit - self.size / 8 / UNIT_SIZE * 7 * UNIT_SIZE;
        self.units_start = self.lo_unit;
        self.glue_count = 0;

        self.order_fall = self.max_order;
        self.run_length = -(if self.max_order < 12 {
            self.max_order
        } else {
            12
        } as i32)
            - 1;
        self.init_rl = self.run_length;
        self.prev_success = 0;

        // AllocContext + 128 units for the 256 order-0 states.
        self.hi_unit -= UNIT_SIZE;
        let mc = self.hi_unit;
        let s = self.lo_unit;
        self.lo_unit += Self::u2b(256 / 2);
        self.max_context = mc;
        self.min_context = mc;
        self.found_state = s;

        self.set_ctx_num_stats(mc, 256);
        self.set_ctx_summ_freq(mc, 256 + 1);
        self.set_ctx_stats(mc, s);
        self.set_ctx_suffix(mc, 0);

        for i in 0..256u32 {
            let st = s + i * 6;
            self.w8(st, i as u8);
            self.w8(st + 1, 1);
            self.set_state_successor(st, 0);
        }

        for i in 0..128usize {
            for k in 0..8usize {
                let val =
                    (PPMD_BIN_SCALE - u32::from(PPMD7_K_INIT_BIN_ESC[k]) / (i as u32 + 2)) as u16;
                for m in (0..64).step_by(8) {
                    self.bin_summ[i][k + m] = val;
                }
            }
        }

        for i in 0..25usize {
            let summ = ((5 * i + 10) << (PPMD_PERIOD_BITS - 4)) as u16;
            for k in 0..16usize {
                self.see[i][k] = See {
                    summ,
                    shift: (PPMD_PERIOD_BITS - 4) as u8,
                    count: 4,
                };
            }
        }

        self.dummy_see = See {
            summ: 0,
            shift: PPMD_PERIOD_BITS as u8,
            count: 64,
        };
    }

    fn init(&mut self, max_order: u32) {
        self.max_order = max_order;
        self.restart_model();
    }

    /// Restart the model on the existing arena for `max_order` (2..=64),
    /// resetting all adaptation state. The arena allocation is reused.
    pub fn reset(&mut self, max_order: u32) {
        self.init(max_order);
    }

    // ---- Ppmd7_CreateSuccessors ----

    fn create_successors(&mut self) -> u32 {
        let mut c = self.min_context;
        let mut up_branch = self.state_successor(self.found_state);
        let mut ps = [0u32; PPMD7_MAX_ORDER as usize];
        let mut num_ps: usize = 0;

        if self.order_fall != 0 {
            ps[num_ps] = self.found_state;
            num_ps += 1;
        }

        while self.ctx_suffix(c) != 0 {
            c = self.ctx_suffix(c);
            let s;
            if self.ctx_num_stats(c) != 1 {
                let sym = self.state_symbol(self.found_state);
                let mut stats = self.ctx_stats(c);
                while self.state_symbol(stats) != sym {
                    stats += 6;
                }
                s = stats;
            } else {
                s = c + 2;
            }
            let successor = self.state_successor(s);
            if successor != up_branch {
                c = successor;
                if num_ps == 0 {
                    return c;
                }
                break;
            }
            ps[num_ps] = s;
            num_ps += 1;
        }

        let new_sym = self.r8(up_branch);
        up_branch += 1;

        let new_freq: u8;
        if self.ctx_num_stats(c) == 1 {
            new_freq = self.ctx_one_freq(c);
        } else {
            let mut s = self.ctx_stats(c);
            while self.state_symbol(s) != new_sym {
                s += 6;
            }
            let cf = u32::from(self.state_freq(s)) - 1;
            let s0 = u32::from(self.ctx_summ_freq(c))
                .wrapping_sub(u32::from(self.ctx_num_stats(c)))
                .wrapping_sub(cf);
            new_freq = (1 + if 2 * cf <= s0 {
                if 5 * cf > s0 {
                    1
                } else {
                    0
                }
            } else {
                (2 * cf + s0 - 1) / (2 * s0) + 1
            }) as u8;
        }

        loop {
            let c1;
            if self.hi_unit != self.lo_unit {
                self.hi_unit -= UNIT_SIZE;
                c1 = self.hi_unit;
            } else if self.free_list[0] != 0 {
                c1 = self.remove_node(0);
            } else {
                c1 = self.alloc_units_rare(0);
                if c1 == 0 {
                    return 0;
                }
            }

            self.set_ctx_num_stats(c1, 1);
            let one = c1 + 2;
            self.w8(one, new_sym);
            self.w8(one + 1, new_freq);
            self.set_state_successor(one, up_branch);
            self.set_ctx_suffix(c1, c);
            num_ps -= 1;
            self.set_state_successor(ps[num_ps], c1);
            c = c1;
            if num_ps == 0 {
                break;
            }
        }
        c
    }

    // ---- Ppmd7_UpdateModel ----

    fn update_model(&mut self) {
        if u32::from(self.state_freq(self.found_state)) < MAX_FREQ / 4
            && self.ctx_suffix(self.min_context) != 0
        {
            // Update Freqs in Suffix Context.
            let c = self.ctx_suffix(self.min_context);
            if self.ctx_num_stats(c) == 1 {
                let s = c + 2;
                if self.state_freq(s) < 32 {
                    self.w8(s + 1, self.state_freq(s) + 1);
                }
            } else {
                let mut s = self.ctx_stats(c);
                let sym = self.state_symbol(self.found_state);
                if self.state_symbol(s) != sym {
                    loop {
                        s += 6;
                        if self.state_symbol(s) == sym {
                            break;
                        }
                    }
                    if self.state_freq(s) >= self.state_freq(s - 6) {
                        self.swap_states(s);
                        s -= 6;
                    }
                }
                if self.state_freq(s) < (MAX_FREQ - 9) as u8 {
                    let f = self.state_freq(s) + 2;
                    self.set_state_freq(s, f);
                    let sf = self.ctx_summ_freq(c) + 2;
                    self.set_ctx_summ_freq(c, sf);
                }
            }
        }

        if self.order_fall == 0 {
            // MAX ORDER context: FoundState's successor is a RAW-successor.
            let c = self.create_successors();
            if c == 0 {
                self.restart_model();
                return;
            }
            self.max_context = c;
            self.min_context = c;
            self.set_state_successor(self.found_state, c);
            return;
        }

        // NON-MAX ORDER context.
        let text = self.text;
        self.w8(text, self.state_symbol(self.found_state));
        self.text = text + 1;
        if self.text >= self.units_start {
            self.restart_model();
            return;
        }
        let mut max_successor = self.text;
        let mut min_successor = self.state_successor(self.found_state);

        if min_successor != 0 {
            if min_successor <= max_successor {
                let cs = self.create_successors();
                if cs == 0 {
                    self.restart_model();
                    return;
                }
                min_successor = cs;
            }
            self.order_fall -= 1;
            if self.order_fall == 0 {
                max_successor = min_successor;
                if self.max_context != self.min_context {
                    self.text -= 1;
                }
            }
        } else {
            // NULL-successor: only the root order-0 context has these.
            self.set_state_successor(self.found_state, max_successor);
            min_successor = self.min_context;
        }

        let mc = self.min_context;
        let mut c = self.max_context;
        self.max_context = min_successor;
        self.min_context = min_successor;
        if c == mc {
            return;
        }

        let ns = u32::from(self.ctx_num_stats(mc));
        let s0 = u32::from(self.ctx_summ_freq(mc))
            .wrapping_sub(ns)
            .wrapping_sub(u32::from(self.state_freq(self.found_state)) - 1);

        loop {
            let ns1 = u32::from(self.ctx_num_stats(c));
            let mut sum: u32;
            if ns1 != 1 {
                if (ns1 & 1) == 0 {
                    // Expand for one UNIT.
                    let old_nu = ns1 >> 1;
                    let i = self.u2i(old_nu);
                    if i != self.u2i(old_nu + 1) {
                        let ptr = self.alloc_units(i + 1);
                        if ptr == 0 {
                            self.restart_model();
                            return;
                        }
                        let old_ptr = self.ctx_stats(c);
                        self.copy12(ptr, old_ptr, old_nu);
                        self.insert_node(old_ptr, i);
                        self.set_ctx_stats(c, ptr);
                    }
                }
                sum = u32::from(self.ctx_summ_freq(c));
                sum += u32::from(2 * ns1 < ns) + 2 * u32::from((4 * ns1 <= ns) & (sum <= 8 * ns1));
            } else {
                // Instead of a one-symbol context create a two-symbol context.
                let s = self.alloc_units(0);
                if s == 0 {
                    self.restart_model();
                    return;
                }
                let mut freq = u32::from(self.ctx_one_freq(c));
                self.w8(s, self.ctx_one_symbol(c));
                self.w16(s + 2, self.r16(c + 4));
                self.w16(s + 4, self.r16(c + 6));
                self.set_ctx_stats(c, s);
                if freq < MAX_FREQ / 4 - 1 {
                    freq <<= 1;
                } else {
                    freq = MAX_FREQ - 4;
                }
                self.w8(s + 1, freq as u8);
                sum = freq + self.init_esc + u32::from(ns > 3);
            }

            let s = self.ctx_stats(c) + ns1 * 6;
            let mut cf = 2 * (sum + 6) * u32::from(self.state_freq(self.found_state));
            let sf = s0 + sum;
            self.w8(s, self.state_symbol(self.found_state));
            self.set_ctx_num_stats(c, (ns1 + 1) as u16);
            self.set_state_successor(s, max_successor);

            if cf < 6 * sf {
                cf = 1 + u32::from(cf > sf) + u32::from(cf >= 4 * sf);
                sum += 3;
            } else {
                cf = 4
                    + u32::from(cf >= 9 * sf)
                    + u32::from(cf >= 12 * sf)
                    + u32::from(cf >= 15 * sf);
                sum += cf;
            }

            self.set_ctx_summ_freq(c, sum as u16);
            self.w8(s + 1, cf as u8);
            c = self.ctx_suffix(c);
            if c == mc {
                break;
            }
        }
    }

    // ---- Ppmd7_Rescale ----

    fn rescale(&mut self) {
        let stats = self.ctx_stats(self.min_context);
        let mut s = self.found_state;

        // Sort the list by Freq: move the found state to the front.
        if s != stats {
            let tmp = self.read_state(s);
            loop {
                let prev = self.read_state(s - 6);
                self.write_state(s, prev);
                s -= 6;
                if s == stats {
                    break;
                }
            }
            self.write_state(s, tmp);
        }

        let mut sum_freq = u32::from(self.state_freq(s));
        let mut esc_freq = u32::from(self.ctx_summ_freq(self.min_context)) - sum_freq;
        let adder = u32::from(self.order_fall != 0);

        sum_freq = (sum_freq + 4 + adder) >> 1;
        let mut i = u32::from(self.ctx_num_stats(self.min_context)) - 1;
        self.w8(s + 1, sum_freq as u8);

        loop {
            s += 6;
            let mut freq = u32::from(self.state_freq(s));
            esc_freq -= freq;
            freq = (freq + adder) >> 1;
            sum_freq += freq;
            self.w8(s + 1, freq as u8);
            if freq > u32::from(self.state_freq(s - 6)) {
                let tmp = self.read_state(s);
                let mut s1 = s;
                loop {
                    let prev = self.read_state(s1 - 6);
                    self.write_state(s1, prev);
                    s1 -= 6;
                    if s1 == stats || freq <= u32::from(self.state_freq(s1 - 6)) {
                        break;
                    }
                }
                self.write_state(s1, tmp);
            }
            i -= 1;
            if i == 0 {
                break;
            }
        }

        if self.state_freq(s) == 0 {
            // Remove all items with Freq == 0.
            let mut i = 0u32;
            loop {
                i += 1;
                s -= 6;
                if self.state_freq(s) != 0 {
                    break;
                }
            }
            esc_freq += i;
            let mc = self.min_context;
            let num_stats = u32::from(self.ctx_num_stats(mc));
            let num_stats_new = num_stats - i;
            self.set_ctx_num_stats(mc, num_stats_new as u16);
            let n0 = (num_stats + 1) >> 1;

            if num_stats_new == 1 {
                // Create a single-symbol context.
                let mut freq = u32::from(self.state_freq(stats));
                loop {
                    esc_freq >>= 1;
                    freq = (freq + 1) >> 1;
                    if esc_freq <= 1 {
                        break;
                    }
                }
                let one = mc + 2;
                let st = self.read_state(stats);
                self.write_state(one, st);
                self.w8(one + 1, freq as u8);
                self.found_state = one;
                let idx = self.u2i(n0);
                self.insert_node(stats, idx);
                return;
            }

            let n1 = (num_stats_new + 1) >> 1;
            if n0 != n1 {
                let i0 = self.u2i(n0);
                let i1 = self.u2i(n1);
                if i0 != i1 {
                    if self.free_list[i1] != 0 {
                        let ptr = self.remove_node(i1);
                        self.set_ctx_stats(self.min_context, ptr);
                        self.copy12(ptr, stats, n1);
                        self.insert_node(stats, i0);
                    } else {
                        self.split_block(stats, i0, i1);
                    }
                }
            }
        }

        let mc = self.min_context;
        let summ = sum_freq + esc_freq - (esc_freq >> 1);
        self.set_ctx_summ_freq(mc, summ as u16);
        self.found_state = self.ctx_stats(mc);
    }

    // ---- Ppmd7_NextContext / Update1 / Update1_0 / Update2 ----

    fn next_context(&mut self) {
        let c = self.state_successor(self.found_state);
        if self.order_fall == 0 && c > self.text {
            self.max_context = c;
            self.min_context = c;
        } else {
            self.update_model();
        }
    }

    fn update1(&mut self) {
        let mut s = self.found_state;
        let freq = u32::from(self.state_freq(s)) + 4;
        let sf = self.ctx_summ_freq(self.min_context) + 4;
        self.set_ctx_summ_freq(self.min_context, sf);
        self.w8(s + 1, freq as u8);
        if freq > u32::from(self.state_freq(s - 6)) {
            self.swap_states(s);
            s -= 6;
            self.found_state = s;
            if freq > MAX_FREQ {
                self.rescale();
            }
        }
        self.next_context();
    }

    fn update1_0(&mut self) {
        let s = self.found_state;
        let mc = self.min_context;
        let mut freq = u32::from(self.state_freq(s));
        let summ_freq = u32::from(self.ctx_summ_freq(mc));
        self.prev_success = u32::from(2 * freq > summ_freq);
        self.run_length += self.prev_success as i32;
        self.set_ctx_summ_freq(mc, (summ_freq + 4) as u16);
        freq += 4;
        self.w8(s + 1, freq as u8);
        if freq > MAX_FREQ {
            self.rescale();
        }
        self.next_context();
    }

    fn update2(&mut self) {
        let s = self.found_state;
        let freq = u32::from(self.state_freq(s)) + 4;
        self.run_length = self.init_rl;
        let sf = self.ctx_summ_freq(self.min_context) + 4;
        self.set_ctx_summ_freq(self.min_context, sf);
        self.w8(s + 1, freq as u8);
        if freq > MAX_FREQ {
            self.rescale();
        }
        self.update_model();
    }

    /// `Ppmd7_GetBinSumm`: returns the `[i][j]` index into `bin_summ`
    /// (also latches `hi_bits_flag`).
    fn get_bin_summ(&mut self) -> (usize, usize) {
        let one = self.min_context + 2;
        let i = usize::from(self.state_freq(one)) - 1;
        let hi3 = hi_bits_flag_3(self.state_symbol(self.found_state));
        self.hi_bits_flag = hi3;
        let suffix = self.ctx_suffix(self.min_context);
        let ns = usize::from(self.ctx_num_stats(suffix));
        let j = (self.prev_success
            + (((self.run_length >> 26) as u32) & 0x20)
            + u32::from(self.ns2bs_indx[ns - 1])
            + hi_bits_flag_4(self.state_symbol(one))
            + hi3) as usize;
        (i, j)
    }

    // ---- Ppmd7z_EncodeSymbol ----

    /// Encode one symbol (`0..=255`, or `-1` for the end marker — 7z does
    /// not write an end marker).
    pub fn encode_symbol(&mut self, rc: &mut Ppmd7zRangeEnc, symbol: i32) {
        let mut char_mask = [0xFFu8; 256];

        if self.ctx_num_stats(self.min_context) != 1 {
            let mut s = self.ctx_stats(self.min_context);
            let summ_freq = u32::from(self.ctx_summ_freq(self.min_context));
            rc.range /= summ_freq;
            if i32::from(self.state_symbol(s)) == symbol {
                let f = u32::from(self.state_freq(s));
                rc.encode_final(0, f);
                self.found_state = s;
                self.update1_0();
                return;
            }
            self.prev_success = 0;
            let mut sum = u32::from(self.state_freq(s));
            let mut i = u32::from(self.ctx_num_stats(self.min_context)) - 1;
            loop {
                s += 6;
                if i32::from(self.state_symbol(s)) == symbol {
                    let f = u32::from(self.state_freq(s));
                    rc.encode_final(sum, f);
                    self.found_state = s;
                    self.update1();
                    return;
                }
                sum += u32::from(self.state_freq(s));
                i -= 1;
                if i == 0 {
                    break;
                }
            }

            rc.encode(sum, summ_freq - sum);

            self.hi_bits_flag = hi_bits_flag_3(self.state_symbol(self.found_state));
            char_mask[self.state_symbol(s) as usize] = 0;
            let mut s2 = self.ctx_stats(self.min_context);
            loop {
                let sym0 = self.state_symbol(s2) as usize;
                let sym1 = self.state_symbol(s2 + 6) as usize;
                s2 += 12;
                char_mask[sym0] = 0;
                char_mask[sym1] = 0;
                if s2 >= s {
                    break;
                }
            }
        } else {
            let s = self.min_context + 2;
            let (bi, bj) = self.get_bin_summ();
            let mut pr = u32::from(self.bin_summ[bi][bj]);
            let bound = (rc.range >> 14) * pr;
            pr = update_prob_1(pr);
            if i32::from(self.state_symbol(s)) == symbol {
                self.bin_summ[bi][bj] = (pr + (1 << PPMD_INT_BITS)) as u16;
                rc.range = bound;
                rc.norm1();
                let freq = u32::from(self.state_freq(s));
                let c = self.state_successor(s);
                self.found_state = s;
                self.prev_success = 1;
                self.run_length += 1;
                self.w8(s + 1, (freq + u32::from(freq < 128)) as u8);
                if self.order_fall == 0 && c > self.text {
                    self.max_context = c;
                    self.min_context = c;
                } else {
                    self.update_model();
                }
                return;
            }
            self.bin_summ[bi][bj] = pr as u16;
            self.init_esc = u32::from(self.exp_escape[(pr >> 10) as usize]);
            rc.low += u64::from(bound);
            rc.range -= bound;
            char_mask[self.state_symbol(s) as usize] = 0;
            self.prev_success = 0;
        }

        loop {
            rc.norm();

            let mut mc = self.min_context;
            let num_masked = u32::from(self.ctx_num_stats(mc));
            let i: u32;
            loop {
                self.order_fall += 1;
                if self.ctx_suffix(mc) == 0 {
                    return; // EndMarker
                }
                mc = self.ctx_suffix(mc);
                let n = u32::from(self.ctx_num_stats(mc));
                if n != num_masked {
                    i = n;
                    break;
                }
            }
            self.min_context = mc;

            // see / escFreq
            let (si, sj, esc_freq) = if i != 256 {
                let non_masked = i - num_masked;
                let si = usize::from(self.ns2indx[(non_masked - 1) as usize]);
                let suffix_ns = u32::from(self.ctx_num_stats(self.ctx_suffix(mc)));
                let sj = (u32::from(non_masked < suffix_ns.wrapping_sub(i))
                    + 2 * u32::from(u32::from(self.ctx_summ_freq(mc)) < 11 * i)
                    + 4 * u32::from(num_masked > non_masked)
                    + self.hi_bits_flag) as usize;
                let summ = u32::from(self.see[si][sj].summ);
                let r = summ >> self.see[si][sj].shift;
                self.see[si][sj].summ = (summ - r) as u16;
                (si, sj, r + u32::from(r == 0))
            } else {
                (usize::MAX, usize::MAX, 1)
            };

            let mut s = self.ctx_stats(mc);
            let mut sum: u32 = 0;
            let mut found = false;
            let mut remaining = i;
            while remaining > 0 {
                let cur = self.state_symbol(s) as usize;
                if cur as i32 == symbol {
                    // Found: encode the cumulative frequency.
                    let low = sum;
                    let freq = u32::from(self.state_freq(s));
                    if si != usize::MAX {
                        self.see[si][sj].update();
                    } else {
                        self.dummy_see.update();
                    }
                    self.found_state = s;
                    sum += esc_freq;
                    let num2 = remaining >> 1;
                    let odd = remaining & 1;
                    if odd != 0 {
                        sum += freq;
                    }
                    let mut sp = s + if odd != 0 { 6 } else { 0 };
                    let mut n = num2;
                    while n > 0 {
                        let sym0 = self.state_symbol(sp) as usize;
                        let sym1 = self.state_symbol(sp + 6) as usize;
                        sum += u32::from(self.state_freq(sp)) & u32::from(char_mask[sym0]);
                        sum += u32::from(self.state_freq(sp + 6)) & u32::from(char_mask[sym1]);
                        sp += 12;
                        n -= 1;
                    }
                    rc.range /= sum;
                    rc.encode_final(low, freq);
                    self.update2();
                    found = true;
                    break;
                }
                sum += u32::from(self.state_freq(s)) & u32::from(char_mask[cur]);
                s += 6;
                remaining -= 1;
            }
            if found {
                return;
            }

            let total = sum + esc_freq;
            if si != usize::MAX {
                let old = u32::from(self.see[si][sj].summ);
                self.see[si][sj].summ = (old + total) as u16;
            } else {
                let old = u32::from(self.dummy_see.summ);
                self.dummy_see.summ = (old + total) as u16;
            }
            rc.range /= total;
            rc.encode(sum, esc_freq);

            // Mask this context's symbols.
            let mut s2 = self.ctx_stats(self.min_context);
            let last = s - 6;
            char_mask[self.state_symbol(last) as usize] = 0;
            loop {
                let sym0 = self.state_symbol(s2) as usize;
                let sym1 = self.state_symbol(s2 + 6) as usize;
                s2 += 12;
                char_mask[sym0] = 0;
                char_mask[sym1] = 0;
                if s2 >= last {
                    break;
                }
            }
        }
    }

    /// Encode a whole buffer (no end marker, matching `Ppmd7z_EncodeSymbols`).
    pub fn encode(&mut self, rc: &mut Ppmd7zRangeEnc, input: &[u8]) {
        for &b in input {
            self.encode_symbol(rc, i32::from(b));
        }
    }

    // ---- Ppmd7z_DecodeSymbol ----

    /// Decode one symbol: `0..=255`, [`PPMD7_SYM_END`] (-1) or
    /// [`PPMD7_SYM_ERROR`] (-2).
    pub fn decode_symbol(&mut self, rc: &mut Ppmd7zRangeDec<'_>) -> i32 {
        let mut char_mask = [0xFFu8; 256];

        if self.ctx_num_stats(self.min_context) != 1 {
            let mut s = self.ctx_stats(self.min_context);
            let summ_freq = u32::from(self.ctx_summ_freq(self.min_context));
            let mut count = rc.get_threshold(summ_freq);
            let mut hi_cnt = count;
            count = count.wrapping_sub(u32::from(self.state_freq(s)));
            if (count as i32) < 0 {
                let f = u32::from(self.state_freq(s));
                rc.decode_final(0, f);
                self.found_state = s;
                let sym = i32::from(self.state_symbol(s));
                self.update1_0();
                return sym;
            }
            self.prev_success = 0;
            let mut i = u32::from(self.ctx_num_stats(self.min_context)) - 1;
            loop {
                s += 6;
                count = count.wrapping_sub(u32::from(self.state_freq(s)));
                if (count as i32) < 0 {
                    let f = u32::from(self.state_freq(s));
                    rc.decode_final(hi_cnt.wrapping_sub(count).wrapping_sub(f), f);
                    self.found_state = s;
                    let sym = i32::from(self.state_symbol(s));
                    self.update1();
                    return sym;
                }
                i -= 1;
                if i == 0 {
                    break;
                }
            }
            if hi_cnt >= summ_freq {
                return PPMD7_SYM_ERROR;
            }
            hi_cnt = hi_cnt.wrapping_sub(count);
            rc.decode(hi_cnt, summ_freq.wrapping_sub(hi_cnt));

            self.hi_bits_flag = hi_bits_flag_3(self.state_symbol(self.found_state));
            char_mask[self.state_symbol(s) as usize] = 0;
            let mut s2 = self.ctx_stats(self.min_context);
            loop {
                let sym0 = self.state_symbol(s2) as usize;
                let sym1 = self.state_symbol(s2 + 6) as usize;
                s2 += 12;
                char_mask[sym0] = 0;
                char_mask[sym1] = 0;
                if s2 >= s {
                    break;
                }
            }
        } else {
            let s = self.min_context + 2;
            let (bi, bj) = self.get_bin_summ();
            let mut pr = u32::from(self.bin_summ[bi][bj]);
            let size0 = (rc.range >> 14) * pr;
            pr = update_prob_1(pr);
            if rc.code < size0 {
                self.bin_summ[bi][bj] = (pr + (1 << PPMD_INT_BITS)) as u16;
                rc.range = size0;
                rc.norm1();
                let freq = u32::from(self.state_freq(s));
                let c = self.state_successor(s);
                let sym = self.state_symbol(s);
                self.found_state = s;
                self.prev_success = 1;
                self.run_length += 1;
                self.w8(s + 1, (freq + u32::from(freq < 128)) as u8);
                if self.order_fall == 0 && c > self.text {
                    self.max_context = c;
                    self.min_context = c;
                } else {
                    self.update_model();
                }
                return i32::from(sym);
            }
            self.bin_summ[bi][bj] = pr as u16;
            self.init_esc = u32::from(self.exp_escape[(pr >> 10) as usize]);
            rc.code -= size0;
            rc.range -= size0;
            char_mask[self.state_symbol(s) as usize] = 0;
            self.prev_success = 0;
        }

        loop {
            rc.norm();

            let mut mc = self.min_context;
            let num_masked = u32::from(self.ctx_num_stats(mc));
            loop {
                self.order_fall += 1;
                if self.ctx_suffix(mc) == 0 {
                    return PPMD7_SYM_END;
                }
                mc = self.ctx_suffix(mc);
                if u32::from(self.ctx_num_stats(mc)) != num_masked {
                    break;
                }
            }
            self.min_context = mc;

            // hiCnt: sum of frequencies of non-masked symbols.
            let mut s = self.ctx_stats(mc);
            let num = u32::from(self.ctx_num_stats(mc));
            let num2 = (num >> 1) as usize;
            let odd = num & 1;
            let mut hi_cnt: u32 = (u32::from(self.state_freq(s))
                & u32::from(char_mask[self.state_symbol(s) as usize]))
                & 0u32.wrapping_sub(odd);
            if odd != 0 {
                s += 6;
            }
            for _ in 0..num2 {
                let sym0 = self.state_symbol(s) as usize;
                let sym1 = self.state_symbol(s + 6) as usize;
                let f0 = u32::from(self.state_freq(s));
                let f1 = u32::from(self.state_freq(s + 6));
                s += 12;
                hi_cnt += f0 & u32::from(char_mask[sym0]);
                hi_cnt += f1 & u32::from(char_mask[sym1]);
            }

            // see / freqSum
            let (si, sj, esc_freq) = if num != 256 {
                let non_masked = num - num_masked;
                let si = usize::from(self.ns2indx[(non_masked - 1) as usize]);
                let suffix_ns = u32::from(self.ctx_num_stats(self.ctx_suffix(mc)));
                let sj = (u32::from(non_masked < suffix_ns.wrapping_sub(num))
                    + 2 * u32::from(u32::from(self.ctx_summ_freq(mc)) < 11 * num)
                    + 4 * u32::from(num_masked > non_masked)
                    + self.hi_bits_flag) as usize;
                let summ = u32::from(self.see[si][sj].summ);
                let r = summ >> self.see[si][sj].shift;
                self.see[si][sj].summ = (summ - r) as u16;
                (si, sj, r + u32::from(r == 0))
            } else {
                (usize::MAX, usize::MAX, 1)
            };
            let freq_sum = esc_freq + hi_cnt;

            let mut count = rc.get_threshold(freq_sum);
            if count < hi_cnt {
                let mut s = self.ctx_stats(self.min_context);
                let hi = count;
                loop {
                    count = count.wrapping_sub(
                        u32::from(self.state_freq(s))
                            & u32::from(char_mask[self.state_symbol(s) as usize]),
                    );
                    s += 6;
                    if (count as i32) < 0 {
                        break;
                    }
                }
                s -= 6;
                let f = u32::from(self.state_freq(s));
                rc.decode_final(hi.wrapping_sub(count).wrapping_sub(f), f);
                if si != usize::MAX {
                    self.see[si][sj].update();
                } else {
                    self.dummy_see.update();
                }
                self.found_state = s;
                let sym = self.state_symbol(s);
                self.update2();
                return i32::from(sym);
            }

            if count >= freq_sum {
                return PPMD7_SYM_ERROR;
            }

            rc.decode(hi_cnt, freq_sum - hi_cnt);

            if si != usize::MAX {
                let old = u32::from(self.see[si][sj].summ);
                self.see[si][sj].summ = (old + freq_sum) as u16;
            } else {
                let old = u32::from(self.dummy_see.summ);
                self.dummy_see.summ = (old + freq_sum) as u16;
            }

            // Mask this context's symbols.
            let mut s = self.ctx_stats(self.min_context);
            let s2 = s + u32::from(self.ctx_num_stats(self.min_context)) * 6;
            loop {
                char_mask[self.state_symbol(s) as usize] = 0;
                s += 6;
                if s == s2 {
                    break;
                }
            }
        }
    }

    /// Decode exactly `out_len` symbols (7z stores the size in the
    /// container, so there is no end marker in the stream).
    ///
    /// # Errors
    ///
    /// Returns an error string on a corrupt range-coder stream.
    pub fn decode(
        &mut self,
        rc: &mut Ppmd7zRangeDec<'_>,
        out_len: usize,
    ) -> Result<Vec<u8>, String> {
        // `out_len` may be an untrusted declared stream size: reserve
        // only a bounded starter capacity and grow with real output.
        let mut out = Vec::with_capacity(out_len.min(1 << 20));
        for _ in 0..out_len {
            let sym = self.decode_symbol(rc);
            if sym < 0 {
                return Err(format!("ppmd7: stream ended early (symbol {sym})"));
            }
            out.push(sym as u8);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip(data: &[u8], order: u32, mem: u32) {
        let mut p = Ppmd7::new(order, mem).expect("model");
        let mut rc = Ppmd7zRangeEnc::new();
        p.encode(&mut rc, data);
        rc.flush();
        let packed = rc.finish();

        let mut p2 = Ppmd7::new(order, mem).expect("model");
        let mut rd = Ppmd7zRangeDec::new(&packed);
        assert!(rd.init(), "range decoder init");
        let out = p2.decode(&mut rd, data.len()).expect("decode");
        assert_eq!(out, data, "round trip failed (order {order}, mem {mem})");
    }

    #[test]
    fn round_trips_orders_and_memories() {
        let text: Vec<u8> = b"the quick brown fox jumps over the lazy dog. ".repeat(200);
        let mut noise = Vec::new();
        let mut s = 0x1234_5678_9ABC_DEF0u64;
        for _ in 0..20_000 {
            s = s.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
            noise.push((s >> 33) as u8);
        }
        let cases: [(&str, Vec<u8>); 5] = [
            ("empty", Vec::new()),
            ("one", vec![b'x']),
            ("text", text),
            ("noise", noise),
            ("zeros", vec![0u8; 9_000]),
        ];
        for (name, data) in &cases {
            for (order, mem) in [(2u32, 1u32 << 16), (6, 1 << 20), (16, 1 << 21)] {
                let _ = name;
                round_trip(data, order, mem);
            }
        }
    }

    #[test]
    fn deterministic_output() {
        let data: Vec<u8> = b"deterministic ppmd7 stream ".repeat(500);
        let mut p = Ppmd7::new(6, 1 << 20).expect("model");
        let mut rc = Ppmd7zRangeEnc::new();
        p.encode(&mut rc, &data);
        rc.flush();
        let a = rc.finish();
        let mut p = Ppmd7::new(6, 1 << 20).expect("model");
        let mut rc = Ppmd7zRangeEnc::new();
        p.encode(&mut rc, &data);
        rc.flush();
        let b = rc.finish();
        assert_eq!(a, b);
    }

    #[test]
    fn rejects_invalid_parameters_and_headers() {
        assert!(Ppmd7::new(1, 1 << 16).is_none());
        assert!(Ppmd7::new(65, 1 << 16).is_none());
        assert!(Ppmd7::new(6, 1000).is_none());
        let mut rd = Ppmd7zRangeDec::new(&[1, 2, 3, 4, 5]);
        assert!(!rd.init(), "first byte must be 0");
    }

    #[test]
    fn compressed_smaller_than_input_on_text() {
        let data: Vec<u8> = b"the quick brown fox jumps over the lazy dog. ".repeat(500);
        let mut p = Ppmd7::new(6, 1 << 20).expect("model");
        let mut rc = Ppmd7zRangeEnc::new();
        p.encode(&mut rc, &data);
        rc.flush();
        let packed = rc.finish();
        assert!(
            packed.len() < data.len() / 4,
            "ppmd7 should compress text well: {} -> {}",
            data.len(),
            packed.len()
        );
    }
}
