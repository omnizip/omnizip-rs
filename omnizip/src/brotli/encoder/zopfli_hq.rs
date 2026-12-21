//! Reference-faithful port of brotli 1.2.0's HQ zopfli backward
//! references (`BrotliCreateHqZopfliBackwardReferences`, quality 11):
//! the `ZopfliNode` shortest-path DP with an 8-deep StartPosQueue of
//! alternative command-start positions, rep-code relaxation from each
//! start's reconstructed distance cache, and a two-iteration cost
//! model (pass 0: sliding-window literal costs; pass 1: histogram
//! costs derived from pass 0's commands).
//!
//! Sources (brotli 1.2.0): `backward_references_hq.c`, `literal_cost.c`,
//! `hash_to_binary_tree_inc.h`, `quality.h`.

use crate::brotli::from_spec_encoder::Command;
use crate::brotli::static_codes::{K_COPY_EXTRA, K_INS_EXTRA};

fn log2_floor_non_zero(v: u64) -> u32 {
    63 - v.leading_zeros()
}

/// RFC 7932 §10.3 insert-length code.
fn get_insert_length_code(insertlen: usize) -> u16 {
    if insertlen < 6 {
        insertlen as u16
    } else if insertlen < 130 {
        let nbits = log2_floor_non_zero((insertlen - 2) as u64) - 1;
        (((nbits << 1) as usize) + ((insertlen - 2) >> nbits) + 2) as u16
    } else if insertlen < 2114 {
        log2_floor_non_zero((insertlen - 66) as u64) as u16 + 10
    } else if insertlen < 6210 {
        21
    } else if insertlen < 22594 {
        22
    } else {
        23
    }
}

/// RFC 7932 §10.3 copy-length code.
fn get_copy_length_code(copylen: usize) -> u16 {
    if copylen < 10 {
        (copylen - 2) as u16
    } else if copylen < 134 {
        let nbits = log2_floor_non_zero((copylen - 6) as u64) - 1;
        (((nbits << 1) as usize) + ((copylen - 6) >> nbits) + 4) as u16
    } else if copylen < 2118 {
        log2_floor_non_zero((copylen - 70) as u64) as u16 + 12
    } else {
        23
    }
}

/// RFC 7932 §10.3 command symbol from (insert, copy, use_last).
fn combine_length_codes(inscode: u16, copycode: u16, use_last_distance: bool) -> u16 {
    let bits64 = (copycode & 0x7) | ((inscode & 0x7) << 3);
    if use_last_distance && inscode < 8 && copycode < 16 {
        if copycode < 8 {
            bits64
        } else {
            bits64 | 64
        }
    } else {
        let sub_offset = 2 * ((copycode >> 3) as i32 + 3 * (inscode >> 3) as i32);
        let offset = (sub_offset << 5) + 0x40 + (0x520d40i32 >> sub_offset & 0xc0);
        (offset as u16 as i32 | bits64 as i32) as u16
    }
}

#[inline]
fn insert_extra(code: usize) -> u32 {
    K_INS_EXTRA[code]
}

#[inline]
fn copy_extra(code: usize) -> u32 {
    K_COPY_EXTRA[code]
}

const K_INFINITY: f32 = 1.7e38;
const NUM_CMD_SYMBOLS: usize = 704;
/// Upstream `BROTLI_DISTANCE_ALPHABET_SIZE(0, 0, BROTLI_MAX_DISTANCE_BITS)`
/// = 16 + (24 << 1): the symbol alphabet the reference's cost model sizes
/// its distance histogram/table with (`dist->alphabet_size_limit` under
/// the default distance params). `SetCost`'s missing-symbol penalty
/// counts zero entries over this length, so using the 544-entry maximum
/// instead would price unseen distance symbols differently.
const DIST_MODEL_ALPHABET: usize = 16 + (24 << 1);
const LONG_COPY_QUICK_STEP: usize = 16384;
/// MAX_ZOPFLI_LEN_QUALITY_10 / _11 (quality.h).
const MAX_ZOPFLI_LEN: [usize; 2] = [150, 325];
/// Reference `lgblock` for quality >= 9 (lgwin > 16): backward
/// references are computed per 256 KiB input block.
const HQ_INPUT_BLOCK: usize = 1 << 18;
/// Upstream `StoreLookaheadH10` / `MAX_TREE_COMP_LENGTH`.
const TREE_LOOKAHEAD: usize = 128;

/// Cap on a single relaxed match length, and the reason it is BOUNDED
/// by default (issues #388 and #408): the per-position work that
/// scales with this cap — candidate length computation and sweep
/// stepping on repetitive content — makes a large ceiling a
/// content-dependent hang (a 65,536 cap was once claimed "measured
/// safe" and hung windows-latest CI for 23+ minutes on tens-of-KB
/// repetitive text; an uncapped 16.7M default was the same class).
/// 1,951 is the longest copy-length code before the 24-bit extended
/// forms. Larger values pay ratio on specific corpora (bin1 q11
/// −8.7KB, rustsrc q11 −3.7KB) but that is a documented trade, not a
/// default. Opt in per corpus with BROTLI_MLEN_CAP.
fn match_len_cap() -> usize {
    // Hoisted: this is called per DP candidate, and a bare env::var
    // takes the global environ lock per call — 1,519 of 4,991 samples
    // on sqlite q11 were getenv (the same trap as brotli's decode
    // loop, zstd's opt parser, and zstd's fast parser before it).
    static CAP: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *CAP.get_or_init(|| {
        std::env::var("BROTLI_MLEN_CAP")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1_951)
    })
}
/// StartPosQueue depth (1.2.0: `q_[8]`; 1.1 had 5).
const SPQ_SIZE: usize = 8;
/// MaxZopfliCandidates: q10 = 1, q11 = 5.
const MAX_ZOPFLI_CANDIDATES: [usize; 2] = [1, 5];

const CACHE_INDEX: [usize; 16] = [0, 1, 2, 3, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 1, 1];
/// Back-pointer marker for static-dictionary transitions (task 18).
/// The decoder leaves the distance ring UNCHANGED on dictionary
/// references, so the cache rebuild must never push these distances —
/// a dictionary distance used as an in-window copy source desyncs
/// every downstream walk (the PR #465 root cause). Values 0..=16 are
/// upstream short codes (+1); 17 fits the 5-bit field.
const CODE_DICT_SHORT: u32 = 17;
const CACHE_OFFSET: [i32; 16] = [0, 0, 0, 0, -1, 1, -2, 2, -3, 3, -1, 1, -2, 2, -3, 3];

/// Upstream `kBrotliLog2Table` (fast_log.c). Its source literals carry a
/// `f` suffix, so each entry is an f32 value widened to double — the
/// reference `FastLog2` (v < 256) returns the f32-rounded log2.
pub(crate) const K_BROTLI_LOG2_TABLE: [f64; 256] = [
    0.0,
    0.0,
    1.0,
    1.5849624872207642,
    2.0,
    2.321928024291992,
    2.5849626064300537,
    2.8073549270629883,
    3.0,
    3.1699249744415283,
    3.321928024291992,
    3.4594316482543945,
    3.5849626064300537,
    3.700439691543579,
    3.8073549270629883,
    3.906890630722046,
    4.0,
    4.087462902069092,
    4.169925212860107,
    4.247927665710449,
    4.321928024291992,
    4.392317295074463,
    4.4594316482543945,
    4.523561954498291,
    4.584962368011475,
    4.643856048583984,
    4.700439929962158,
    4.754887580871582,
    4.807354927062988,
    4.857981204986572,
    4.906890392303467,
    4.954196453094482,
    5.0,
    5.044394016265869,
    5.087462902069092,
    5.1292829513549805,
    5.169925212860107,
    5.209453582763672,
    5.247927665710449,
    5.285402297973633,
    5.321928024291992,
    5.3575520515441895,
    5.392317295074463,
    5.426264762878418,
    5.4594316482543945,
    5.4918532371521,
    5.523561954498291,
    5.554588794708252,
    5.584962368011475,
    5.614709854125977,
    5.643856048583984,
    5.672425270080566,
    5.700439929962158,
    5.7279205322265625,
    5.754887580871582,
    5.781359672546387,
    5.807354927062988,
    5.832890033721924,
    5.857981204986572,
    5.882643222808838,
    5.906890392303467,
    5.930737495422363,
    5.954196453094482,
    5.977280139923096,
    6.0,
    6.02236795425415,
    6.044394016265869,
    6.066089153289795,
    6.087462902069092,
    6.108524322509766,
    6.1292829513549805,
    6.149746894836426,
    6.169925212860107,
    6.18982458114624,
    6.209453582763672,
    6.228818893432617,
    6.247927665710449,
    6.266786575317383,
    6.285402297973633,
    6.303780555725098,
    6.321928024291992,
    6.339849948883057,
    6.3575520515441895,
    6.375039577484131,
    6.392317295074463,
    6.409390926361084,
    6.426264762878418,
    6.442943572998047,
    6.4594316482543945,
    6.475733280181885,
    6.4918532371521,
    6.5077948570251465,
    6.523561954498291,
    6.539158821105957,
    6.554588794708252,
    6.569855690002441,
    6.584962368011475,
    6.599912643432617,
    6.614709854125977,
    6.629356384277344,
    6.643856048583984,
    6.658211708068848,
    6.672425270080566,
    6.686500549316406,
    6.700439929962158,
    6.714245319366455,
    6.7279205322265625,
    6.741466999053955,
    6.754887580871582,
    6.768184185028076,
    6.781359672546387,
    6.7944159507751465,
    6.807354927062988,
    6.820178985595703,
    6.832890033721924,
    6.845489978790283,
    6.857981204986572,
    6.870364665985107,
    6.882643222808838,
    6.89481782913208,
    6.906890392303467,
    6.918863296508789,
    6.930737495422363,
    6.942514419555664,
    6.954196453094482,
    6.965784072875977,
    6.977280139923096,
    6.98868465423584,
    7.0,
    7.011227130889893,
    7.02236795425415,
    7.033422946929932,
    7.044394016265869,
    7.0552825927734375,
    7.066089153289795,
    7.076815605163574,
    7.087462902069092,
    7.098031997680664,
    7.108524322509766,
    7.118941307067871,
    7.1292829513549805,
    7.139551162719727,
    7.149746894836426,
    7.1598711013793945,
    7.169925212860107,
    7.1799092292785645,
    7.18982458114624,
    7.199672222137451,
    7.209453582763672,
    7.219168663024902,
    7.228818893432617,
    7.238404750823975,
    7.247927665710449,
    7.257387638092041,
    7.266786575317383,
    7.276124477386475,
    7.285402297973633,
    7.294620513916016,
    7.303780555725098,
    7.312882900238037,
    7.321928024291992,
    7.330916881561279,
    7.339849948883057,
    7.348728179931641,
    7.3575520515441895,
    7.366322040557861,
    7.375039577484131,
    7.38370418548584,
    7.392317295074463,
    7.400879383087158,
    7.409390926361084,
    7.417852401733398,
    7.426264762878418,
    7.434628009796143,
    7.442943572998047,
    7.451210975646973,
    7.4594316482543945,
    7.4676055908203125,
    7.475733280181885,
    7.483815670013428,
    7.4918532371521,
    7.4998459815979,
    7.5077948570251465,
    7.515699863433838,
    7.523561954498291,
    7.531381607055664,
    7.539158821105957,
    7.546894550323486,
    7.554588794708252,
    7.56224250793457,
    7.569855690002441,
    7.577428817749023,
    7.584962368011475,
    7.592456817626953,
    7.599912643432617,
    7.607330322265625,
    7.614709854125977,
    7.62205171585083,
    7.629356384277344,
    7.636624813079834,
    7.643856048583984,
    7.6510515213012695,
    7.658211708068848,
    7.6653361320495605,
    7.672425270080566,
    7.679480075836182,
    7.686500549316406,
    7.693487167358398,
    7.700439929962158,
    7.707359313964844,
    7.714245319366455,
    7.721099376678467,
    7.7279205322265625,
    7.734709739685059,
    7.741466999053955,
    7.74819278717041,
    7.754887580871582,
    7.761551380157471,
    7.768184185028076,
    7.774786949157715,
    7.781359672546387,
    7.787902355194092,
    7.7944159507751465,
    7.800899982452393,
    7.807354927062988,
    7.813781261444092,
    7.820178985595703,
    7.8265485763549805,
    7.832890033721924,
    7.839203834533691,
    7.845489978790283,
    7.851748943328857,
    7.857981204986572,
    7.8641862869262695,
    7.870364665985107,
    7.876516819000244,
    7.882643222808838,
    7.8887434005737305,
    7.89481782913208,
    7.900866985321045,
    7.906890392303467,
    7.91288948059082,
    7.918863296508789,
    7.924812316894531,
    7.930737495422363,
    7.936637878417969,
    7.942514419555664,
    7.948367118835449,
    7.954196453094482,
    7.9600019454956055,
    7.965784072875977,
    7.971543788909912,
    7.977280139923096,
    7.9829936027526855,
    7.98868465423584,
    7.994353294372559,
];

#[inline]
fn fast_log2(v: usize) -> f64 {
    if v < 256 {
        K_BROTLI_LOG2_TABLE[v]
    } else {
        (v as f64).log2()
    }
}

/// One DP node per input position (upstream `ZopfliNode`). `length`
/// packs copy_len | (len_code modifier) << 25; `dcode_insert` packs
/// (short_code + 1) << 27 | insert_len. The final word is the
/// reference's `u` union (16-byte node, matching upstream): f32 cost
/// for positions not yet evaluated, then the shortcut index, then the
/// shortest-path `next` offset once tracing starts.
#[derive(Clone, Copy)]
struct Node {
    length: u32,
    distance: u32,
    dcode_insert: u32,
    u: u32,
}

impl Node {
    #[inline]
    fn copy_len(&self) -> usize {
        (self.length & 0x1FF_FFFF) as usize
    }
    #[inline]
    fn len_code(&self) -> usize {
        self.copy_len() + 9 - (self.length >> 25) as usize
    }
    #[inline]
    fn insert_len(&self) -> usize {
        (self.dcode_insert & 0x07FF_FFFF) as usize
    }
    /// 0 = normal code, else the short code + 1.
    #[inline]
    fn short_code(&self) -> u32 {
        self.dcode_insert >> 27
    }
    #[inline]
    fn dist_code(&self) -> usize {
        let s = self.short_code();
        if s == 0 {
            self.distance as usize + 15
        } else {
            (s - 1) as usize
        }
    }
    #[inline]
    fn cost(&self) -> f32 {
        f32::from_bits(self.u)
    }
    #[inline]
    fn set_cost(&mut self, cost: f32) {
        self.u = cost.to_bits();
    }
    #[inline]
    fn shortcut(&self) -> u32 {
        self.u
    }
    #[inline]
    fn set_shortcut(&mut self, shortcut: u32) {
        self.u = shortcut;
    }
    #[inline]
    fn next_off(&self) -> u32 {
        self.u
    }
    #[inline]
    fn set_next(&mut self, next: u32) {
        self.u = next;
    }
}

fn init_nodes(nodes: &mut [Node]) {
    let inf = K_INFINITY.to_bits();
    for node in nodes.iter_mut() {
        *node = Node {
            length: 1,
            distance: 0,
            dcode_insert: 0,
            u: inf,
        };
    }
}

/// One alternative command-start position (upstream `PosData`).
struct PosData {
    pos: usize,
    distance_cache: [i32; 4],
    costdiff: f32,
    cost: f32,
}

/// Upstream `StartPosQueue`: 8 most recent eligible starts, kept
/// sorted by costdiff (cost − literal-only cost).
struct StartPosQueue {
    q: Vec<PosData>,
    idx: usize,
}

impl StartPosQueue {
    fn new() -> Self {
        Self {
            q: (0..SPQ_SIZE)
                .map(|_| PosData {
                    pos: 0,
                    distance_cache: [0; 4],
                    costdiff: 0.0,
                    cost: K_INFINITY,
                })
                .collect(),
            idx: 0,
        }
    }

    fn size(&self) -> usize {
        self.idx.min(SPQ_SIZE)
    }

    fn push(&mut self, posdata: PosData) {
        let mut offset = !self.idx & 7;
        self.idx = self.idx.wrapping_add(1);
        let len = self.size();
        self.q[offset] = posdata;
        let mut i = 1;
        while i < len {
            if self.q[offset & 7].costdiff > self.q[(offset + 1) & 7].costdiff {
                self.q.swap(offset & 7, (offset + 1) & 7);
            }
            offset = offset.wrapping_add(1);
            i += 1;
        }
    }

    fn at(&self, k: usize) -> &PosData {
        &self.q[(k.wrapping_sub(self.idx)) & 7]
    }
}

/// Upstream `ZopfliCostModel`.
pub(crate) struct CostModel {
    pub(crate) cost_cmd: Vec<f32>,
    pub(crate) cost_dist: Vec<f32>,
    literal_costs: Vec<f32>,
    pub(crate) min_cost_cmd: f32,
}

/// Upstream `SetCost`: per-symbol Shannon cost with a fixed
/// missing-symbol penalty (+2 bits) for non-literal histograms.
pub(crate) fn set_cost(histogram: &[u32], literal_histogram: bool, cost: &mut [f32]) {
    let mut sum: u64 = 0;
    for &h in histogram.iter() {
        sum += u64::from(h);
    }
    let log2sum = fast_log2(sum as usize) as f32;
    let mut missing_symbol_sum = sum;
    if !literal_histogram {
        for &h in histogram.iter() {
            if h == 0 {
                missing_symbol_sum += 1;
            }
        }
    }
    let missing_symbol_cost = fast_log2(missing_symbol_sum as usize) as f32 + 2.0;
    for i in 0..histogram.len() {
        if histogram[i] == 0 {
            cost[i] = missing_symbol_cost;
            continue;
        }
        let mut c = log2sum - fast_log2(histogram[i] as usize) as f32;
        if c < 1.0 {
            c = 1.0;
        }
        cost[i] = c;
    }
}

impl CostModel {
    /// Pass-1 costs: sliding-window literal entropy (upstream
    /// `ZopfliCostModelSetFromLiteralCosts` +
    /// `BrotliEstimateBitCostsForLiterals`, non-UTF8 variant).
    pub(crate) fn from_literal_costs(data: &[u8]) -> Self {
        let n = data.len();
        let mut literal_costs = vec![0.0f32; n + 1];
        if is_mostly_utf8(data) {
            estimate_literal_bit_costs_utf8(data, &mut literal_costs[1..]);
        } else {
            estimate_literal_bit_costs(data, &mut literal_costs[1..]);
        }
        let mut carry = 0.0f32;
        literal_costs[0] = 0.0;
        for i in 0..n {
            carry += literal_costs[i + 1];
            literal_costs[i + 1] = literal_costs[i] + carry;
            carry -= literal_costs[i + 1] - literal_costs[i];
        }
        let mut cost_cmd = vec![0.0f32; NUM_CMD_SYMBOLS];
        for (i, c) in cost_cmd.iter_mut().enumerate() {
            *c = fast_log2(11 + i) as f32;
        }
        let mut cost_dist = vec![0.0f32; DIST_MODEL_ALPHABET];
        for (i, c) in cost_dist.iter_mut().enumerate() {
            *c = fast_log2(20 + i) as f32;
        }
        Self {
            cost_cmd,
            cost_dist,
            literal_costs,
            min_cost_cmd: fast_log2(11) as f32,
        }
    }

    /// Whole-chunk pass-2 costs (pre-block-DP behaviour) used by the
    /// in-house btopt parser, whose commands carry no DP distance-code
    /// hint (`dist_code == -1`): symbol histograms come from the
    /// emission's rep-conversion walk.
    pub(crate) fn from_commands_whole(
        data: &[u8],
        commands: &[Command],
        mlen_offset: usize,
    ) -> Self {
        let n = data.len();
        let mut hist_literal = [0u32; 256];
        let mut hist_cmd = [0u32; NUM_CMD_SYMBOLS];
        let mut hist_dist = [0u32; DIST_MODEL_ALPHABET];
        let mut pos = 0usize;
        for cmd in commands {
            let ins = cmd.insert_len as usize;
            let copy = cmd.copy_len as usize;
            for j in 0..ins {
                if pos + j < n {
                    hist_literal[usize::from(data[pos + j])] += 1;
                }
            }
            pos += ins;
            if pos > n {
                break;
            }
            if copy > 0 {
                let is_dict = (cmd.distance as usize)
                    > (mlen_offset + pos)
                        .min(crate::brotli::from_spec_encoder::MAX_BACKWARD_DISTANCE as usize);
                let advance = if is_dict {
                    let global_pos = mlen_offset + pos;
                    let max_dist = (global_pos as u32)
                        .min(crate::brotli::from_spec_encoder::MAX_BACKWARD_DISTANCE);
                    let mut tmp = Vec::with_capacity(copy + 8);
                    match crate::brotli::dictionary::dictionary_lookup(
                        &mut tmp,
                        cmd.copy_len,
                        cmd.distance as i32,
                        max_dist,
                    ) {
                        Some(()) => tmp.len(),
                        None => copy,
                    }
                } else {
                    copy
                };
                pos += advance;
            }
            if pos > n {
                break;
            }
        }
        let dist_cfg = crate::brotli::encoder::distance_config::DistanceConfig::new(0, 0);
        if let Some(stream) = crate::brotli::from_spec_encoder::build_symbol_stream(
            commands,
            data,
            mlen_offset,
            &dist_cfg,
        ) {
            for &cs in &stream.cmd_symbols {
                if cs < NUM_CMD_SYMBOLS {
                    hist_cmd[cs] += 1;
                }
            }
            for &ds in &stream.dist_symbols {
                let s = ds as usize;
                if s < DIST_MODEL_ALPHABET {
                    hist_dist[s] += 1;
                }
            }
        }
        let mut cost_literal = [0.0f32; 256];
        set_cost(&hist_literal, true, &mut cost_literal);
        let mut cost_cmd = vec![0.0f32; NUM_CMD_SYMBOLS];
        set_cost(&hist_cmd, false, &mut cost_cmd);
        let mut cost_dist = vec![0.0f32; DIST_MODEL_ALPHABET];
        set_cost(&hist_dist, false, &mut cost_dist);
        let mut min_cost_cmd = K_INFINITY;
        for &c in cost_cmd.iter() {
            min_cost_cmd = min_cost_cmd.min(c);
        }
        let mut literal_costs = vec![0.0f32; n + 1];
        let mut carry = 0.0f32;
        for i in 0..n {
            carry += cost_literal[usize::from(data[i])];
            literal_costs[i + 1] = literal_costs[i] + carry;
            carry -= literal_costs[i + 1] - literal_costs[i];
        }
        Self {
            cost_cmd,
            cost_dist,
            literal_costs,
            min_cost_cmd,
        }
    }

    /// Pass-2 costs: histograms over the previous pass's commands for
    /// ONE input block (upstream `ZopfliCostModelSetFromCommands`,
    /// called per lgblock). `block_data` is the block slice (literal
    /// prefix costs are indexed 0..block_len); `lit_start` is the
    /// chunk-local position where the first command's insert begins
    /// (`block_start - orig_last_insert_len`, carrying the previous
    /// block's trailing literals); command symbols come from the
    /// distance code each command's DP relaxation chose.
    pub(crate) fn from_commands(
        block_data: &[u8],
        full_input: &[u8],
        lit_start: usize,
        commands: &[Command],
        mlen_offset: usize,
    ) -> Self {
        let block_len = block_data.len();
        let mut hist_literal = [0u32; 256];
        let mut hist_cmd = [0u32; NUM_CMD_SYMBOLS];
        let mut hist_dist = [0u32; DIST_MODEL_ALPHABET];
        let mut cursor = lit_start;
        for cmd in commands {
            let ins = cmd.insert_len as usize;
            for j in 0..ins {
                if let Some(&b) = full_input.get(cursor + j) {
                    hist_literal[usize::from(b)] += 1;
                }
            }
            cursor += ins;
            // Upstream `InitCommand` + `ZopfliCostModelSetFromCommands`:
            // the stored command symbol reflects the DP's distance code
            // (use_last_distance when the code is 0) and the wire copy
            // length code (CommandCopyLenCode == our stored copy_len).
            let inscode = get_insert_length_code(ins);
            let copycode = get_copy_length_code(cmd.copy_len as usize);
            let use_last = cmd.dist_code == 0;
            let cmdcode = combine_length_codes(inscode, copycode, use_last);
            if usize::from(cmdcode) < NUM_CMD_SYMBOLS {
                hist_cmd[usize::from(cmdcode)] += 1;
            }
            if cmdcode >= 128 {
                let distcode = if (0..=15).contains(&cmd.dist_code) {
                    cmd.dist_code as usize
                } else {
                    long_dist_symbol(cmd.distance)
                };
                if distcode < DIST_MODEL_ALPHABET {
                    hist_dist[distcode] += 1;
                }
            }
            if cmd.copy_len > 0 {
                // Dictionary references advance by the PRODUCED length
                // (a transform can omit or affix bytes); our Command
                // stores the word length there.
                let global_pos = mlen_offset + cursor;
                let max_dist = (global_pos as u32)
                    .min(crate::brotli::from_spec_encoder::MAX_BACKWARD_DISTANCE);
                let is_dict = (cmd.distance as usize) > max_dist as usize;
                let advance = if is_dict {
                    let mut tmp = Vec::with_capacity(cmd.copy_len as usize + 8);
                    match crate::brotli::dictionary::dictionary_lookup(
                        &mut tmp,
                        cmd.copy_len,
                        cmd.distance as i32,
                        max_dist,
                    ) {
                        Some(()) => tmp.len(),
                        None => cmd.copy_len as usize,
                    }
                } else {
                    cmd.copy_len as usize
                };
                cursor += advance;
            }
        }
        let mut cost_literal = [0.0f32; 256];
        set_cost(&hist_literal, true, &mut cost_literal);
        let mut cost_cmd = vec![0.0f32; NUM_CMD_SYMBOLS];
        set_cost(&hist_cmd, false, &mut cost_cmd);
        let mut cost_dist = vec![0.0f32; DIST_MODEL_ALPHABET];
        set_cost(&hist_dist, false, &mut cost_dist);
        let mut min_cost_cmd = K_INFINITY;
        for &c in cost_cmd.iter() {
            min_cost_cmd = min_cost_cmd.min(c);
        }
        let mut literal_costs = vec![0.0f32; block_len + 1];
        let mut carry = 0.0f32;
        for i in 0..block_len {
            carry += cost_literal[usize::from(block_data[i])];
            literal_costs[i + 1] = literal_costs[i] + carry;
            carry -= literal_costs[i + 1] - literal_costs[i];
        }
        Self {
            cost_cmd,
            cost_dist,
            literal_costs,
            min_cost_cmd,
        }
    }

    #[inline]
    fn cmd_cost(&self, cmdcode: u16) -> f32 {
        self.cost_cmd[usize::from(cmdcode)]
    }
    #[inline]
    fn dist_cost(&self, distcode: usize) -> f32 {
        self.cost_dist[distcode]
    }
    #[inline]
    pub(crate) fn lit_costs(&self, from: usize, to: usize) -> f32 {
        self.literal_costs[to] - self.literal_costs[from]
    }

    /// Replace the flat literal prefix-sum with per-position costs
    /// (e.g. context-partitioned SetCost tables). Used by the btopt
    /// parser to steer literals by (p1, p2) context.
    pub(crate) fn with_positional_literals(mut self, lit_pos: &[f32]) -> Self {
        let mut literal_costs = vec![0.0f32; lit_pos.len() + 1];
        let mut carry = 0.0f32;
        for (i, &c) in lit_pos.iter().enumerate() {
            carry += c;
            literal_costs[i + 1] = literal_costs[i] + carry;
            carry -= literal_costs[i + 1] - literal_costs[i];
        }
        self.literal_costs = literal_costs;
        self
    }
}

/// Upstream `UTF8Position`.
fn utf8_position(last: usize, c: usize, clamp: usize) -> usize {
    if c < 128 {
        0
    } else if c >= 192 {
        1.min(clamp)
    } else if last < 0xE0 {
        0
    } else {
        2.min(clamp)
    }
}

fn decide_multibyte_level(data: &[u8]) -> usize {
    let mut counts = [0usize; 3];
    let mut last_c = 0usize;
    for &b in data {
        let c = usize::from(b);
        counts[utf8_position(last_c, c, 2)] += 1;
        last_c = c;
    }
    let mut max_utf8 = 1;
    if counts[2] < 500 {
        max_utf8 = 1;
    }
    if counts[1] + counts[2] < 25 {
        max_utf8 = 0;
    }
    max_utf8
}

/// Upstream `BrotliIsMostlyUTF8` (kMinUTF8Ratio = 0.75): counts bytes
/// consumed by valid UTF-8 sequences using `BrotliParseAsUTF8`'s strict
/// rules (NUL and non-minimal encodings are invalid, as are
/// out-of-range scalar values).
pub(crate) fn is_mostly_utf8(data: &[u8]) -> bool {
    let len = data.len();
    let mut size_utf8 = 0usize;
    let mut i = 0usize;
    while i < len {
        let rem = len - i;
        let b0 = data[i];
        if (b0 & 0x80) == 0 && b0 > 0 {
            size_utf8 += 1;
            i += 1;
            continue;
        }
        if rem > 1 && (b0 & 0xE0) == 0xC0 && (data[i + 1] & 0xC0) == 0x80 {
            let sym = ((u32::from(b0) & 0x1F) << 6) | (u32::from(data[i + 1]) & 0x3F);
            if sym > 0x7F {
                size_utf8 += 2;
                i += 2;
                continue;
            }
        }
        if rem > 2
            && (b0 & 0xF0) == 0xE0
            && (data[i + 1] & 0xC0) == 0x80
            && (data[i + 2] & 0xC0) == 0x80
        {
            let sym = ((u32::from(b0) & 0x0F) << 12)
                | ((u32::from(data[i + 1]) & 0x3F) << 6)
                | (u32::from(data[i + 2]) & 0x3F);
            if sym > 0x7FF {
                size_utf8 += 3;
                i += 3;
                continue;
            }
        }
        if rem > 3
            && (b0 & 0xF8) == 0xF0
            && (data[i + 1] & 0xC0) == 0x80
            && (data[i + 2] & 0xC0) == 0x80
            && (data[i + 3] & 0xC0) == 0x80
        {
            let sym = ((u32::from(b0) & 0x07) << 18)
                | ((u32::from(data[i + 1]) & 0x3F) << 12)
                | ((u32::from(data[i + 2]) & 0x3F) << 6)
                | (u32::from(data[i + 3]) & 0x3F);
            if sym > 0xFFFF && sym <= 0x10FFFF {
                size_utf8 += 4;
                i += 4;
                continue;
            }
        }
        i += 1;
    }
    (size_utf8 as f64) > 0.75 * (len as f64)
}

/// Upstream `EstimateBitCostsForLiteralsUTF8`: 495-byte sliding
/// window with 3 UTF-8 byte-position histograms and a 2000-byte
/// prologue surcharge.
fn estimate_literal_bit_costs_utf8(data: &[u8], cost: &mut [f32]) {
    let len = cost.len();
    let max_utf8 = decide_multibyte_level(data);
    let window_half = 495usize;
    let mut in_window = window_half.min(len);
    let mut in_window_utf8 = [0usize; 3];
    let mut histogram = vec![0u32; 3 * 256];
    {
        let mut last_c = 0usize;
        let mut utf8_pos = 0usize;
        for i in 0..in_window {
            let c = usize::from(data[i]);
            histogram[256 * utf8_pos + c] += 1;
            in_window_utf8[utf8_pos] += 1;
            utf8_pos = utf8_position(last_c, c, max_utf8);
            last_c = c;
        }
    }
    for i in 0..len {
        if i >= window_half {
            let c = if i < window_half + 1 {
                0
            } else {
                usize::from(data[i - window_half - 1])
            };
            let last_c = if i < window_half + 2 {
                0
            } else {
                usize::from(data[i - window_half - 2])
            };
            let p = utf8_position(last_c, c, max_utf8);
            histogram[256 * p + usize::from(data[i - window_half])] -= 1;
            in_window_utf8[p] -= 1;
        }
        if i + window_half < len {
            let c = usize::from(data[i + window_half - 1]);
            let last_c = usize::from(data[i + window_half - 2]);
            let p = utf8_position(last_c, c, max_utf8);
            histogram[256 * p + usize::from(data[i + window_half])] += 1;
            in_window_utf8[p] += 1;
        }
        let c = if i < 1 { 0 } else { usize::from(data[i - 1]) };
        let last_c = if i < 2 { 0 } else { usize::from(data[i - 2]) };
        let p = utf8_position(last_c, c, max_utf8);
        let mut histo = histogram[256 * p + usize::from(data[i])];
        if histo == 0 {
            histo = 1;
        }
        let mut lit_cost = fast_log2(in_window_utf8[p]) - fast_log2(histo as usize);
        lit_cost += 0.02905;
        if lit_cost < 1.0 {
            lit_cost *= 0.5;
            lit_cost += 0.5;
        }
        if i < 2000 {
            lit_cost += 0.35 + (0.35 / 2000.0) * i as f64;
        }
        cost[i] = lit_cost as f32;
        let _ = &mut in_window;
        if i >= window_half {
            in_window -= 1;
        }
        if i + window_half < len {
            in_window += 1;
        }
    }
}

/// Upstream non-UTF8 `BrotliEstimateBitCostsForLiterals`: 2000-byte
/// sliding window per-byte entropy.
fn estimate_literal_bit_costs(data: &[u8], cost: &mut [f32]) {
    let len = cost.len();
    let window_half = 2000usize;
    let mut histogram = [0u32; 256];
    let mut in_window = window_half.min(len);
    for i in 0..in_window {
        histogram[usize::from(data[i])] += 1;
    }
    for i in 0..len {
        if i >= window_half {
            histogram[usize::from(data[i - window_half])] -= 1;
            in_window -= 1;
        }
        if i + window_half < len {
            histogram[usize::from(data[i + window_half])] += 1;
            in_window += 1;
        }
        let mut histo = histogram[usize::from(data[i])];
        if histo == 0 {
            histo = 1;
        }
        let mut lit_cost = fast_log2(in_window) - fast_log2(histo as usize);
        lit_cost += 0.029;
        if lit_cost < 1.0 {
            lit_cost *= 0.5;
            lit_cost += 0.5;
        }
        cost[i] = lit_cost as f32;
    }
}

/// npostfix=0/ndirect=0 long-form distance symbol (upstream
/// PrefixEncodeCopyDistance low 10 bits).
pub(crate) fn long_dist_symbol(distance: u32) -> usize {
    if distance == 0 {
        return 0;
    }
    // Upstream `PrefixEncodeCopyDistance` for npostfix=0, ndirect=0
    // (the DP's cost model runs against the default distance params):
    // `distance_code = distance + 15`; long codes map to a symbol pair
    // `16 + 2*(nbits-1) + prefix` where prefix is the odd/even half of
    // the bucket. (An earlier loop-form always returned the even symbol;
    // with the DP now reference-faithful it is priced exactly.)
    let dist_code = distance + 15;
    if dist_code < 16 {
        return dist_code as usize;
    }
    let dist = 4u64 + u64::from(dist_code - 16);
    let bucket = (63 - dist.leading_zeros()) as usize - 1;
    let prefix = ((dist >> bucket) & 1) as usize;
    16 + 2 * (bucket - 1) + prefix
}

/// Collect per-position match lists once (upstream
/// `FindAllMatchesH10` semantics on the H10 binary tree, with the
/// quality-11 short-match scan at backward <= 63), applying the
/// long-copy skip: when the longest match exceeds MAX_ZOPFLI_LEN,
/// keep only it and zero the tail positions.
///
/// Mirrors the reference's per-input-block driver: q11 parses in
/// `lgblock` = 1 << 18 byte blocks, the H10 tree persists across blocks
/// with `StitchToPreviousBlock` (re-storing the last 127 positions of
/// the previous block that could not be rerooted at block tail), and
/// every match search is capped at the block remainder (`max_length`)
/// so a match cannot span a block boundary.
#[allow(clippy::type_complexity)]
pub(crate) fn collect_matches(
    data: &[u8],
    tree: &mut crate::codecs::BinaryTreeMatchFinder,
    quality: i32,
) -> (Vec<u32>, Vec<(u32, u32)>) {
    let n = data.len();
    let max_backward_limit = crate::brotli::from_spec_encoder::MAX_BACKWARD_DISTANCE as usize;
    let window_mask = (1usize << crate::brotli::from_spec_encoder::WINDOW_BITS) - 1;
    let mut num_matches = vec![0u32; n];
    let mut matches: Vec<(u32, u32)> = Vec::new();
    let mut cur: Vec<crate::codecs::Lz77Match> = Vec::new();
    let short_max_backward: usize = if quality != 11 { 16 } else { 64 };
    let max_zopfli_len = MAX_ZOPFLI_LEN[if quality >= 11 { 1 } else { 0 }];
    let mut block_start = 0usize;
    while block_start < n {
        let block_len = (n - block_start).min(HQ_INPUT_BLOCK);
        if block_start > 0 {
            // StitchToPreviousBlockH10: the previous block's last 127
            // positions could not be stored (max_length < 128 at its
            // tail), so store them now against the current block.
            if block_len >= 3 && block_start >= TREE_LOOKAHEAD {
                let i_start = block_start - (TREE_LOOKAHEAD - 1);
                let i_end = block_start.min(i_start + block_len);
                for i in i_start..i_end {
                    let max_backward = window_mask - 15usize.max(block_start - i);
                    tree.store_h10(i, max_backward);
                }
            }
        }
        // Upstream `store_end = position + num_bytes - StoreLookaheadH10() + 1`.
        let store_end = if block_len >= TREE_LOOKAHEAD {
            block_start + block_len - TREE_LOOKAHEAD + 1
        } else {
            block_start
        };
        let mut i = 0usize;
        while i + 3 < block_len {
            let pos = block_start + i;
            let prior = matches.len();
            let max_length = block_len - i;
            let max_backward = pos.min(max_backward_limit);
            let mut best_len = 1usize;
            let stop = pos.saturating_sub(short_max_backward);
            // Short-match scan: only while nothing longer than 2 found.
            // Upstream `for (i = cur_ix - 1; i > stop && best_len <= 2; --i)`.
            let mut prev_ix = pos;
            while prev_ix > stop + 1 && best_len <= 2 {
                prev_ix -= 1;
                let prev = prev_ix;
                let backward = pos - prev;
                if backward > max_backward {
                    break;
                }
                if data[pos] != data[prev] || data[pos + 1] != data[prev + 1] {
                    continue;
                }
                let len = tree.match_len_between(pos, prev, max_length as u32) as usize;
                if len > best_len {
                    best_len = len;
                    matches.push((backward as u32, len as u32));
                }
            }
            // Upstream `if (best_len < max_length) StoreAndFindMatches(...)`:
            // the tail positions whose short-scan match already spans the
            // rest of the block are not inserted into the tree.
            if best_len < max_length {
                cur.clear();
                tree.store_and_find_h10(
                    pos,
                    max_length,
                    max_backward,
                    &mut best_len,
                    Some(&mut cur),
                );
                for m in cur.iter() {
                    matches.push((m.distance, m.length));
                }
            }
            if crate::brotli::from_spec_encoder::env_flag!("BROTLI_HQ_DUMP") && pos < 128 {
                let cs = if num_matches[pos] > 0 {
                    &matches[matches.len() - num_matches[pos] as usize..]
                } else {
                    &[][..]
                };
                let d = crate::brotli::encoder::dict_hash::find_match(data, pos, pos as u32);
                eprintln!("HQDUMP pos={pos} cands={:?} dict={:?}", cs, d);
            }
            if best_len > max_zopfli_len {
                // Keep only the longest match, skip its tail positions.
                // Upstream `StoreRangeH10(pos + 1, min(pos + match_len,
                // store_end))`: sampled stores, not a dense insert.
                let last = *matches.last().unwrap_or(&(0, 0));
                matches.truncate(prior);
                matches.push(last);
                num_matches[pos] = 1;
                let match_len = last.1 as usize;
                let skip = match_len.saturating_sub(1).min(block_len - i - 1);
                let end = i + 1 + skip;
                let range_end = (pos + match_len).min(store_end);
                tree.store_range_h10(pos + 1, range_end, max_backward_limit);
                i = end;
            } else {
                num_matches[pos] = (matches.len() - prior) as u32;
                i += 1;
            }
        }
        block_start += block_len;
    }
    // matches is flat; per-position counts are num_matches — the
    // caller slices via prefix sums.
    if let Some(path) = crate::brotli::from_spec_encoder::env_str!("BROTLI_HQ_MATCH_DUMP") {
        let mut out = String::new();
        let mut off = 0usize;
        for (i, &cnt) in num_matches.iter().enumerate() {
            let last = if cnt > 0 {
                matches[off + cnt as usize - 1].1
            } else {
                0
            };
            out.push_str(&format!("{i} {cnt} {last}\n"));
            off += cnt as usize;
        }
        std::fs::write(path, out).ok();
    }
    (num_matches, matches)
}

/// Upstream `ComputeMinimumCopyLength`.
pub(crate) fn compute_minimum_copy_length<F>(
    start_cost: f32,
    cost_at: F,
    num_bytes: usize,
    pos: usize,
) -> usize
where
    F: Fn(usize) -> f32,
{
    let mut min_cost = start_cost;
    let mut len = 2usize;
    let mut next_len_bucket = 4usize;
    let mut next_len_offset = 10usize;
    while pos + len <= num_bytes && cost_at(pos + len) <= min_cost {
        len += 1;
        if len == next_len_offset {
            min_cost += 1.0;
            next_len_offset += next_len_bucket;
            next_len_bucket *= 2;
        }
    }
    len
}

/// Upstream `ComputeDistanceShortcut`: whether the command ENDING at
/// `pos` is a normal-distance command usable to rebuild caches.
/// Iterative — the C tail recursion overflows Rust stacks on command
/// chains thousands deep (all-zeros inputs).
fn compute_distance_shortcut(pos: usize, pos_base: usize, nodes: &[Node], gap: usize) -> u32 {
    if pos == 0 {
        return 0;
    }
    let node = &nodes[pos];
    let c_len = node.copy_len();
    let i_len = node.insert_len();
    let dist = node.distance as usize;
    // Upstream: `ZopfliNodeDistanceCode(&nodes[pos]) > 0` — only
    // implicit-rep0 (code 0) fails to update the distance cache.
    // Untouched nodes (dist 0 → code 15) DO anchor. Reference is O(1):
    // the predecessor's stored shortcut is returned directly. The
    // end position is block-global (`block_start + pos`, plus any
    // stream offset carried in `pos_base`).
    if dist + c_len <= pos_base + pos + gap
        && dist <= crate::brotli::from_spec_encoder::MAX_BACKWARD_DISTANCE as usize + gap
        && node.dist_code() > 0
    {
        pos as u32
    } else {
        nodes[pos - c_len - i_len].shortcut()
    }
}

/// Upstream `ComputeDistanceCache`: rebuild the 4-slot cache by
/// walking the shortcut chain back from `pos`.
fn compute_distance_cache(pos: usize, starting: &[i32; 4], nodes: &[Node]) -> [i32; 4] {
    let mut cache = [0i32; 4];
    let mut idx = 0usize;
    let mut p = nodes[pos].shortcut() as usize;
    while idx < 4 && p > 0 {
        let node = &nodes[p];
        if node.short_code() != CODE_DICT_SHORT {
            cache[idx] = node.distance as i32;
            idx += 1;
        }
        p = nodes[p - node.copy_len() - node.insert_len()].shortcut() as usize;
    }
    // Upstream `for (; idx < 4; ++idx) dist_cache[idx] = *starting_dist_cache++;`
    // takes the fallback values from the START of the starting cache
    // (index 0 first), not at the matching slot index.
    let mut sidx = 0usize;
    while idx < 4 {
        cache[idx] = starting[sidx];
        idx += 1;
        sidx += 1;
    }
    cache
}

/// Slice-based match length (upstream `FindMatchLengthWithLimit`):
/// u32 first word then 8-byte chunks, with the bound enforced by the
/// slices instead of per-byte checks. `a > b` and `a + limit <= data.len()`.
#[inline(always)]
fn match_len_fast(data: &[u8], a: usize, b: usize, limit: usize) -> usize {
    if limit == 0 {
        return 0;
    }
    let sa = &data[a..a + limit];
    let sb = &data[b..b + limit];
    let mut len = 0usize;
    if limit >= 4 {
        let wa = u32::from_le_bytes([sa[0], sa[1], sa[2], sa[3]]);
        let wb = u32::from_le_bytes([sb[0], sb[1], sb[2], sb[3]]);
        if wa != wb {
            return ((wa ^ wb).trailing_zeros() / 8) as usize;
        }
        len = 4;
    }
    for (xa, xb) in sa[len..].chunks_exact(8).zip(sb[len..].chunks_exact(8)) {
        let wa = u64::from_le_bytes(xa.try_into().unwrap());
        let wb = u64::from_le_bytes(xb.try_into().unwrap());
        if wa == wb {
            len += 8;
        } else {
            return len + ((wa ^ wb).trailing_zeros() as usize / 8);
        }
    }
    for (&xa, &xb) in sa[len..].iter().zip(sb[len..].iter()) {
        if xa != xb {
            break;
        }
        len += 1;
    }
    len
}

/// One DP step (upstream `UpdateNodes`): relax rep-code copies from
/// the queued alternative starts, then (first two starts only) the
/// H10 match list. Returns the longest relaxed copy length.
#[allow(clippy::too_many_arguments)]
fn update_nodes(
    base: usize,
    pos_base: usize,
    pos: usize,
    block_len: usize,
    data: &[u8],
    nodes: &mut [Node],
    queue: &mut StartPosQueue,
    model: &CostModel,
    num_matches: u32,
    matches: &[(u32, u32)],
    dict_flat: &[(u32, u32, u32)],
    dict_off: &[u32],
    starting_cache: &[i32; 4],
    max_candidates: usize,
    max_zopfli_len: usize,
    work: &mut [u64; 3],
) -> usize {
    let max_len = block_len - pos;
    let cur_ix = base + pos;
    let mut result = 0usize;

    // EvaluateNode.
    let node_cost = nodes[pos].cost();
    let sc = compute_distance_shortcut(pos, pos_base, nodes, 0);
    nodes[pos].set_shortcut(sc);
    if node_cost <= model.lit_costs(0, pos) {
        queue.push(PosData {
            pos,
            distance_cache: compute_distance_cache(pos, starting_cache, nodes),
            costdiff: node_cost - model.lit_costs(0, pos),
            cost: node_cost,
        });
    }

    let min_len = {
        let posdata = queue.at(0);
        let min_cost = posdata.cost + model.min_cost_cmd + model.lit_costs(posdata.pos, pos);
        compute_minimum_copy_length(min_cost, |p| nodes[p].cost(), block_len, pos)
    };

    for k in 0..max_candidates.min(queue.size()) {
        let posdata = queue.at(k);
        let start = posdata.pos;
        let inscode = get_insert_length_code(pos - start);
        let start_costdiff = posdata.costdiff;
        let base_cost =
            start_costdiff + insert_extra(usize::from(inscode)) as f32 + model.lit_costs(0, pos);

        // Rep-code relaxation from this start's cache.
        let mut best_len = min_len.saturating_sub(1);
        let mut j = 0usize;
        while j < 16 && best_len < max_len {
            let idx = CACHE_INDEX[j];
            let backward = (posdata.distance_cache[idx] + CACHE_OFFSET[j]) as usize;
            let mut len = 0usize;
            if cur_ix < backward || backward == 0 {
                j += 1;
                continue;
            }
            let prev = cur_ix - backward;
            if cur_ix + best_len < data.len() && data[cur_ix + best_len] != data[prev + best_len] {
                j += 1;
                continue;
            }
            let l = match_len_fast(data, cur_ix, prev, max_len);
            // Batched: one add per parse via `work`, not per loop step.
            work[0] += l as u64;
            len = l;
            if len > best_len {
                let dist_cost = base_cost + model.dist_cost(j);
                let l2_start = best_len;
                let mut l2 = best_len + 1;
                while l2 <= len {
                    let copycode = get_copy_length_code(l2);
                    let cmdcode = combine_length_codes(inscode, copycode, j == 0);
                    let cost = if cmdcode < 128 { base_cost } else { dist_cost }
                        + copy_extra(usize::from(copycode)) as f32
                        + model.cmd_cost(cmdcode);
                    if cost < nodes[pos + l2].cost() {
                        update_node(
                            nodes,
                            pos,
                            start,
                            l2,
                            l2,
                            backward as u32,
                            (j + 1) as u32,
                            cost,
                        );
                        result = result.max(l2);
                    }
                    best_len = l2;
                    l2 += 1;
                }
                work[1] += (best_len - l2_start) as u64;
            }
            j += 1;
        }

        if k >= 2 {
            continue;
        }

        // H10 match list relaxation (normal distance codes). The cost
        // includes the distance extra bits (upstream distnumextra) —
        // long-form distances pay their 10-24 extra bits, without
        // which the DP over-copies massively.
        let mut len = min_len;
        for &(dist, mlen) in matches.iter().take(num_matches as usize) {
            let raw_len = (mlen as usize).min(max_len);
            // Upstream `UpdateNodes`: a match longer than MAX_ZOPFLI_LEN
            // is tried at ONE length — its full length — while shorter
            // matches sweep up to their (capped) length. Bounded either
            // way: the sweep can never exceed max_zopfli_len unless the
            // explicit BROTLI_MLEN_CAP opt-in lowers it further.
            let max_match_len = if raw_len > max_zopfli_len {
                raw_len
            } else {
                raw_len.min(match_len_cap())
            };
            let sym = long_dist_symbol(dist);
            let dist_extra_bits = ((sym as u32 - 16) >> 1) + 1;
            let dist_cost = base_cost + dist_extra_bits as f32 + model.dist_cost(sym);
            if len < max_match_len && max_match_len > max_zopfli_len {
                len = max_match_len;
            }
            let len_start = len;
            while len <= max_match_len {
                let copycode = get_copy_length_code(len);
                let cmdcode = combine_length_codes(inscode, copycode, false);
                let cost =
                    dist_cost + copy_extra(usize::from(copycode)) as f32 + model.cmd_cost(cmdcode);
                if cost < nodes[pos + len].cost() {
                    update_node(nodes, pos, start, len, len, dist, 0, cost);
                    result = result.max(len);
                }
                len += 1;
            }
            work[2] += (len - len_start) as u64;
        }

        // Static-dictionary candidates: the whole transform family
        // per position (upstream feeds dict matches through the
        // same relaxation as LZ matches). Wire copy code carries
        // the WORD length (wl); the node advances by the PRODUCED
        // length (tl) — the upstream len/len_code split, with
        // `is_dict = len_code != copy_len` in the walk. The node
        // is marked CODE_DICT_SHORT so the distance-cache rebuild
        // never pushes the dictionary distance (rep relaxation
        // must not treat it as an in-window copy source — the
        // PR #465 root cause).
        let dstart = dict_off[base + pos] as usize;
        let dend = dict_off[base + pos + 1] as usize;
        for &(d, tl, wl) in &dict_flat[dstart..dend] {
            let tl_us = tl as usize;
            let wl_us = wl as usize;
            if tl_us > max_len {
                continue;
            }
            work[2] += 1;
            let sym = long_dist_symbol(d);
            let dist_extra = ((sym as u32 - 16) >> 1) + 1;
            let dict_cost = base_cost + dist_extra as f32 + model.dist_cost(sym);
            let copycode = get_copy_length_code(wl_us);
            let cmdcode = combine_length_codes(inscode, copycode, false);
            let cost =
                dict_cost + copy_extra(usize::from(copycode)) as f32 + model.cmd_cost(cmdcode);
            if cost < nodes[pos + tl_us].cost() {
                update_node(nodes, pos, start, tl_us, wl_us, d, CODE_DICT_SHORT, cost);
                result = result.max(tl_us);
            }
        }
    }
    result
}

#[inline]
fn update_node(
    nodes: &mut [Node],
    pos: usize,
    start_pos: usize,
    len: usize,
    len_code: usize,
    dist: u32,
    short_code: u32,
    cost: f32,
) {
    let next = &mut nodes[pos + len];
    next.length = ((len as u32) & 0x1FF_FFFF) | ((((len + 9 - len_code) as u32) & 0x7F) << 25);
    next.distance = dist;
    next.dcode_insert = (short_code << 27) | ((pos - start_pos) as u32 & 0x07FF_FFFF);
    next.set_cost(cost);
}

/// Trace the shortest path back into commands and apply upstream
/// `BrotliZopfliCreateCommands` for one input block: carry the previous
/// block's trailing literals (`last_insert_len`) into the first
/// command's insert, update the persistent distance cache for non-dict
/// commands with a non-zero distance code, and hold the block's
/// uncovered literal tail in `last_insert_len` (not emitted as a
/// command yet). `nodes` is indexed block-locally (0..=block_len).
fn create_commands_block(
    block_len: usize,
    base: usize,
    mlen_offset: usize,
    nodes: &mut [Node],
    dist_cache: &mut [i32; 4],
    last_insert_len: &mut usize,
) -> Vec<Command> {
    let mut index = block_len;
    while index > 0 && nodes[index].insert_len() == 0 && nodes[index].copy_len() == 1 {
        index -= 1;
    }
    nodes[index].set_next(u32::MAX);
    while index != 0 {
        let len = nodes[index].copy_len() + nodes[index].insert_len();
        index -= len;
        nodes[index].set_next(len as u32);
    }
    let mut commands = Vec::new();
    let mut pos = 0usize;
    let mut offset = nodes[0].next_off();
    let mut first = true;
    while offset != u32::MAX {
        let ni = pos + offset as usize;
        let copy_len = nodes[ni].copy_len();
        let insert_len = nodes[ni].insert_len();
        let len_code = nodes[ni].len_code();
        let distance = nodes[ni].distance;
        let sc = nodes[ni].short_code();
        pos += insert_len;
        let mut out_insert = insert_len;
        if first {
            out_insert += *last_insert_len;
            *last_insert_len = 0;
            first = false;
        }
        let dictionary_start = (mlen_offset + base + pos)
            .min(crate::brotli::from_spec_encoder::MAX_BACKWARD_DISTANCE as usize);
        let is_dict = (distance as usize) > dictionary_start;
        let dist_code_val: u32 = if (1..=16).contains(&sc) {
            sc - 1
        } else {
            distance + 15
        };
        // Dict when the wire copy code (word length) differs from the
        // advance (transformed length) — omit transforms shorten
        // (wl > tl), affix transforms lengthen (wl < tl).
        let is_transformed_dict = len_code != copy_len;
        let stored_copy = if is_transformed_dict {
            len_code as u32
        } else {
            copy_len as u32
        };
        let hint: i16 = if (1..=16).contains(&sc) {
            (sc - 1) as i16
        } else {
            16
        };
        commands.push(Command {
            insert_len: out_insert as u32,
            copy_len: stored_copy,
            distance,
            dist_code: hint,
        });
        if !is_dict && dist_code_val > 0 {
            dist_cache[3] = dist_cache[2];
            dist_cache[2] = dist_cache[1];
            dist_cache[1] = dist_cache[0];
            dist_cache[0] = distance as i32;
        }
        pos += copy_len;
        offset = nodes[ni].next_off();
    }
    if pos < block_len {
        *last_insert_len += block_len - pos;
    }
    if std::env::var("BROTLI_HQ_CMDDUMP").is_ok() {
        let mut pp = base;
        eprintln!("HQ commands base={base} len={block_len}:");
        for c in &commands {
            eprintln!(
                "HQ {pp} {} {} {} {}",
                c.insert_len, c.copy_len, c.distance, c.dist_code
            );
            pp += c.insert_len as usize + c.copy_len as usize;
        }
        eprintln!("HQ last_insert={last_insert_len}");
    }
    commands
}

/// Upstream `ExtendLastCommand`: when the previous block ended exactly
/// at a copy (no trailing literals), extend that copy into the next
/// block when its distance is a short code or the last distance. The
/// consumed bytes shrink the current block (advanced start, shorter
/// remaining length).
fn extend_last_command(
    input: &[u8],
    block_start: &mut usize,
    block_len: &mut usize,
    commands: &mut [Command],
    dist_cache: &[i32; 4],
) {
    let Some(last) = commands.last_mut() else {
        return;
    };
    if last.copy_len == 0 {
        return;
    }
    let last_copy_len = last.copy_len as usize;
    let last_processed_pos = block_start.saturating_sub(last_copy_len);
    let max_backward_distance = crate::brotli::from_spec_encoder::MAX_BACKWARD_DISTANCE as usize;
    let max_distance = last_processed_pos.min(max_backward_distance);
    if dist_cache[0] <= 0 {
        return;
    }
    let cmd_dist = dist_cache[0] as usize;
    let is_short = (0..=15).contains(&last.dist_code);
    let explicit_eq = last.dist_code == 16 && last.distance as usize == cmd_dist;
    if !(is_short || explicit_eq) {
        return;
    }
    if cmd_dist <= max_distance {
        let mut pos = *block_start;
        while *block_len != 0 && input[pos] == input[pos - cmd_dist] {
            last.copy_len += 1;
            *block_len -= 1;
            pos += 1;
        }
        *block_start = pos;
    }
}

/// Port of `BrotliCreateHqZopfliBackwardReferences` (quality 11):/// Port of `BrotliCreateHqZopfliBackwardReferences` (quality 11):
/// collect matches once (with long-copy skip), then two DP passes —
/// pass 0 with sliding-window literal costs, pass 1 with histogram
/// costs from pass 0's commands.
pub fn parse_hq(input: &[u8], quality: i32) -> Vec<Command> {
    let n = input.len();
    if n < 8 {
        return Vec::new();
    }
    let mut tree = crate::codecs::BinaryTreeMatchFinder::new(input);
    let (num_matches, matches) = collect_matches(input, &mut tree, quality);
    parse_hq_with(input, quality, 0, &num_matches, &matches, false)
}

/// Collection-sharing variant used by the q10/11 routing (the btopt
/// candidate consumes the same H10 list instead of re-walking the
/// tree). `num_matches`/`matches` come from [`collect_matches`].
/// Per-position static-dictionary candidates, mirroring upstream
/// `FindAllMatchesH10`'s dictionary stage: one candidate per PRODUCED
/// length (minlen = max(4, best_len+1) self-gates once real matches
/// beat word lengths), smallest word-id wins per length. The distance
/// base is the decoder's clamped output position at emission time.
fn collect_dict_candidates(
    input: &[u8],
    mlen_offset: usize,
    offsets: &[u32],
    num_matches: &[u32],
    matches: &[(u32, u32)],
) -> (Vec<(u32, u32, u32)>, Vec<u32>) {
    let n = input.len();
    let mut flat: Vec<(u32, u32, u32)> = Vec::new();
    let mut off = vec![0u32; n + 1];
    let mut buf = [u32::MAX; 38];
    for pos in 0..n {
        off[pos] = flat.len() as u32;
        let remaining = n - pos;
        if remaining < 4 {
            continue;
        }
        let best_len = if num_matches[pos] > 0 {
            matches[(offsets[pos] + num_matches[pos] - 1) as usize].1 as usize
        } else {
            0
        };
        let minlen = 4.max(best_len + 1);
        let maxlen = 37.min(remaining);
        if crate::brotli::encoder::static_dict::find_all_static_dictionary_matches(
            &input[pos..],
            minlen,
            maxlen,
            &mut buf,
        ) {
            let base = ((mlen_offset + pos) as u32)
                .min(crate::brotli::from_spec_encoder::MAX_BACKWARD_DISTANCE);
            for l in minlen..=maxlen {
                let m = buf[l];
                if m != u32::MAX {
                    let wl = (m & 31) as u32;
                    // (distance, produced length tl, word length wl)
                    flat.push((base + 1 + (m >> 5), l as u32, wl));
                }
            }
        }
    }
    off[n] = flat.len() as u32;
    (flat, off)
}

pub(crate) fn parse_hq_with(
    input: &[u8],
    quality: i32,
    mlen_offset: usize,
    num_matches: &[u32],
    matches: &[(u32, u32)],
    dict_enabled: bool,
) -> Vec<Command> {
    let n = input.len();
    if n < 8 {
        return Vec::new();
    }
    let tier = if quality >= 11 { 1 } else { 0 };
    let max_zopfli_len = MAX_ZOPFLI_LEN[tier];
    let max_candidates = MAX_ZOPFLI_CANDIDATES[tier];
    // Upstream runs the cost-model refinement loop TWICE unconditionally
    // (backward_references_hq.c: `for (i = 0; i < 2; i++)`) — pass 2
    // derives costs from pass 1's commands, whose rep-code feedback is
    // worth ~17 ratio points on repetitive binary input (FITS q10 was
    // stuck at 1.28x reference size without it). BROTLI_HQ_1PASS
    // restores the old q10 single pass.
    let num_passes = if std::env::var("BROTLI_HQ_1PASS").is_ok() {
        1
    } else {
        2
    };
    // Prefix-sum offsets into the flat match list.
    let mut offsets = vec![0u32; n + 1];
    for i in 0..n {
        offsets[i + 1] = offsets[i] + num_matches[i];
    }
    // Static-dictionary candidates for the DP (upstream FindAllMatchesH10
    // probes the dictionary at every position; minlen = max(4, best_len+1)).
    let (dict_flat, dict_off) = if quality >= 11
        && (dict_enabled || crate::brotli::from_spec_encoder::env_flag!("BROTLI_HQ_DICT"))
    {
        collect_dict_candidates(input, mlen_offset, &offsets, num_matches, matches)
    } else {
        (Vec::new(), vec![0u32; n + 1])
    };

    // Upstream `BrotliCreateHqZopfliBackwardReferences` is called once
    // per lgblock-sized input block: the DP nodes, cost models and
    // match caps are block-local, while `dist_cache` and
    // `last_insert_len` persist across blocks (and ExtendLastCommand
    // may pull the head of the next block into the previous command).
    let mut commands: Vec<Command> = Vec::new();
    let mut dist_cache: [i32; 4] = [4, 11, 15, 16];
    let mut last_insert_len: usize = 0;
    let max_block = n.min(HQ_INPUT_BLOCK) + 1;
    let mut nodes = vec![
        Node {
            length: 1,
            distance: 0,
            dcode_insert: 0,
            u: 0,
        };
        max_block
    ];
    static HQ_AT: std::sync::OnceLock<Option<usize>> = std::sync::OnceLock::new();
    let hq_at = *HQ_AT.get_or_init(|| {
        std::env::var("BROTLI_HQ_AT")
            .ok()
            .and_then(|v| v.parse().ok())
    });
    let mut block_start = 0usize;
    while block_start < n {
        let mut bstart = block_start;
        let mut block_len = (n - bstart).min(HQ_INPUT_BLOCK);
        if !commands.is_empty() && last_insert_len == 0 {
            extend_last_command(
                input,
                &mut bstart,
                &mut block_len,
                &mut commands,
                &dist_cache,
            );
        }
        if block_len == 0 {
            block_start = bstart;
            continue;
        }
        let orig_cache = dist_cache;
        let orig_last_insert_len = last_insert_len;
        let mut block_commands: Vec<Command> = Vec::new();
        let pos_base = mlen_offset + bstart;
        for pass in 0..num_passes {
            let model = if pass == 0 {
                CostModel::from_literal_costs(&input[bstart..bstart + block_len])
            } else {
                CostModel::from_commands(
                    &input[bstart..bstart + block_len],
                    input,
                    bstart - orig_last_insert_len,
                    &block_commands,
                    mlen_offset,
                )
            };
            dist_cache = orig_cache;
            last_insert_len = orig_last_insert_len;
            let starting_cache = dist_cache;
            init_nodes(&mut nodes[..block_len + 1]);
            nodes[0].length = 0;
            nodes[0].set_cost(0.0);
            let mut queue = StartPosQueue::new();
            let mut i = 0usize;
            let mut work = [0u64; 3];
            while i + 3 < block_len {
                let mi = bstart + i;
                let mstart = offsets[mi] as usize;
                let mend = mstart + num_matches[mi] as usize;
                if hq_at == Some(mi) {
                    eprintln!("HQAT pos={mi} matches={:?}", &matches[mstart..mend]);
                }
                let skip = update_nodes(
                    bstart,
                    pos_base,
                    i,
                    block_len,
                    input,
                    &mut nodes,
                    &mut queue,
                    &model,
                    num_matches[mi],
                    &matches[mstart..mend],
                    &dict_flat,
                    &dict_off,
                    &starting_cache,
                    max_candidates,
                    max_zopfli_len,
                    &mut work,
                );
                let mut skip = if skip < LONG_COPY_QUICK_STEP { 0 } else { skip };
                if num_matches[mi] == 1 {
                    let mlen = matches[mstart].1 as usize;
                    if mlen > max_zopfli_len {
                        skip = skip.max(mlen);
                    }
                }
                if skip > 1 {
                    skip -= 1;
                    while skip > 0 {
                        i += 1;
                        if i + 3 >= block_len {
                            break;
                        }
                        // EvaluateNode only (positions inside a long copy).
                        let node_cost = nodes[i].cost();
                        let sc = compute_distance_shortcut(i, pos_base, &nodes, 0);
                        nodes[i].set_shortcut(sc);
                        if node_cost <= model.lit_costs(0, i) {
                            queue.push(PosData {
                                pos: i,
                                distance_cache: compute_distance_cache(i, &starting_cache, &nodes),
                                costdiff: node_cost - model.lit_costs(0, i),
                                cost: node_cost,
                            });
                        }
                        skip -= 1;
                    }
                }
                i += 1;
            }
            // Flush batched DP work counts once per pass.
            for (site, &units) in work.iter().enumerate() {
                if units > 0 {
                    crate::brotli::encoder::work_meter::add(site, units);
                }
            }
            block_commands = create_commands_block(
                block_len,
                bstart,
                mlen_offset,
                &mut nodes[..block_len + 1],
                &mut dist_cache,
                &mut last_insert_len,
            );
        }
        commands.extend(block_commands);
        block_start = bstart + block_len;
    }
    // Upstream emits the carried trailing literals via InitInsertCommand
    // when the metablock is flushed.
    if last_insert_len > 0 {
        commands.push(Command {
            insert_len: last_insert_len as u32,
            copy_len: 0,
            distance: 0,
            dist_code: -1,
        });
    }
    let _ = max_block;
    commands
}

#[cfg(test)]
mod mlen_cap_tests {
    use super::match_len_cap;

    /// The default match-length cap MUST stay bounded. Two shipped
    /// regressions came from raising it on fixture evidence alone:
    /// #388 (1951 → 65,536 hung windows-latest CI for 23+ minutes on
    /// tens-of-KB repetitive structured text) and #408 (an uncapped
    /// 16.7M default, same class). Per-position candidate and sweep
    /// work scales with this cap on repetitive content — "measured
    /// safe on my corpus" does not generalize. Bumping this requires
    /// a worst-case analysis on the pathological content class, not a
    /// benchmark win.
    #[test]
    fn match_len_cap_default_is_bounded() {
        // Guard against an inherited env var from a dev shell.
        std::env::remove_var("BROTLI_MLEN_CAP");
        assert_eq!(match_len_cap(), 1_951);
    }

    /// The #388/#408 content class: repetitive structured text
    /// (LimniFS issue-195-style log lines). Whole-file q11 encode of
    /// this shape hung CI when the cap was raised; this test exists
    /// so that class of change hangs HERE first.
    #[test]
    fn repetitive_structured_text_q11_completes_and_round_trips() {
        let payload = log_line_fixture(256);
        for q in [5, 11] {
            let out = crate::brotli::from_spec_encoder::compress_with_quality(&payload, q);
            let back = crate::brotli::decoder::decode(&out).unwrap_or_else(|e| panic!("q{q}: {e}"));
            assert_eq!(back, payload, "q{q} round trip");
        }
    }

    /// Deterministic hang guard: the #388/#408 incidents were WORK
    /// regressions (per-position candidate/sweep work multiplied on
    /// repetitive content), invisible to round-trip tests and only
    /// fatal on slow machines. The work meter counts every iteration
    /// of the knob-scaled DP loops; these budgets — calibrated at
    /// ~4x the 2026-08-30 measurements (zeros at 2x; see below) —
    /// fail a plain unit assertion the moment a change inflates DP
    /// work on the pathological classes, on any machine.
    ///
    /// Calibrations (2026-08-30, cap 1951):
    ///   loglines 16KB = 2.5M, 64KB = 11.9M, 256KB = 47.7M units
    ///   zeros 256KB = 12.57B units — the known #312 pathology,
    ///   budgeted at 2x to lock the floor while it remains open;
    ///   shrinking it (boundary-stepped rep sweeps) would allow a
    ///   much tighter budget.
    #[test]
    fn dp_work_budgets_on_pathological_content() {
        // The 16 KB fixture rides the fragment band under the default
        // contest gate — force the contest tier this test measures.
        std::env::set_var("BROTLI_CONTEST_MIN", "0");
        for (kb, budget) in [
            (16usize, 12_000_000u64),
            (64, 50_000_000),
            (256, 200_000_000),
        ] {
            let payload = log_line_fixture(kb);
            crate::brotli::encoder::work_meter::reset();
            let out = crate::brotli::from_spec_encoder::compress_with_quality(&payload, 11);
            let units = crate::brotli::encoder::work_meter::units();
            assert!(
                units > 0 && units < budget,
                "loglines {kb}KB q11: {units} work units >= budget {budget}                  (DP work inflated on repetitive content — see #388/#408)"
            );
            assert!(!out.is_empty());
        }

        // 32KB keeps the debug-mode suite fast: the #312 pathology's
        // per-position cost is size-independent (~20K units/position
        // post-budget; ~48K before), so any inflation is visible at
        // any fixture size.
        let zeros = vec![0u8; 32 * 1024];
        crate::brotli::encoder::work_meter::reset();
        let out = crate::brotli::from_spec_encoder::compress_with_quality(&zeros, 11);
        let units = crate::brotli::encoder::work_meter::units();
        assert!(
            units < 1_400_000_000,
            "zeros 32KB q11: {units} work units >= budget (the #312 pathology grew past \
             the btopt probe-budget ceiling — see the calibration note above)"
        );
    }

    fn log_line_fixture(kb: usize) -> Vec<u8> {
        let mut payload = String::with_capacity(kb * 1024);
        let mut line = 0usize;
        while payload.len() < kb * 1024 {
            use std::fmt::Write as _;
            let _ = writeln!(
                payload,
                "2026-08-26 service=api line={line} status={} bytes={}",
                200 + (line % 3) * 100,
                (line * 997) % 50_000
            );
            line += 1;
        }
        payload.into_bytes()
    }
}
