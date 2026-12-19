//! Reference port of brotli 1.2.0's block splitter and histogram
//! clustering (`block_splitter_inc.h`, `cluster_inc.h`,
//! `bit_cost_inc.h`, `block_splitter.c`): the FindBlocks DP over
//! sampled entropy codes, the batched HistogramPair priority-queue
//! clustering, and PopulationCost/BitsEntropy.
//!
//! This is the emission machinery behind the reference's literal
//! context trees (143 on FITS q11) and cmd/dist block splits.

const CODE_LENGTH_CODES: usize = 18;
const REPEAT_ZERO_CODE_LENGTH: usize = 17;
const HISTOGRAMS_PER_BATCH: usize = 64;
const CLUSTERS_PER_BATCH: usize = 16;
const MAX_NUMBER_OF_BLOCK_TYPES: usize = 256;

pub const MAX_LITERAL_HISTOGRAMS: usize = 100;
pub const MAX_COMMAND_HISTOGRAMS: usize = 50;
pub const LITERAL_BLOCK_SWITCH_COST: f64 = 28.1;
pub const COMMAND_BLOCK_SWITCH_COST: f64 = 13.5;
pub const DISTANCE_BLOCK_SWITCH_COST: f64 = 14.6;
pub const LITERAL_STRIDE_LENGTH: usize = 70;
pub const COMMAND_STRIDE_LENGTH: usize = 40;
pub const DISTANCE_STRIDE_LENGTH: usize = 40;
pub const SYMBOLS_PER_LITERAL_HISTOGRAM: usize = 544;
pub const SYMBOLS_PER_COMMAND_HISTOGRAM: usize = 530;
pub const SYMBOLS_PER_DISTANCE_HISTOGRAM: usize = 544;
pub const MIN_LENGTH_FOR_BLOCK_SPLITTING: usize = 128;

/// Cost-precision float for every splitter/clustering decision. The
/// reference computes these in f32 with FastLog2 (a 256-entry table +
/// log2f); our f64-exact port paid 6x per pair-evaluation on
/// centroid-scale histograms — bin counts past 65,536 fell off the
/// 512KB table into a libm call, and the table itself (512KB) thrashed
/// cache. f32 + the deterministic polynomial below restores the
/// reference's per-op shape; merge decisions shift slightly (one-time
/// output change per release).
type CostF = f32;

/// Degree-10 Chebyshev interpolation of log2 on the mantissa range
/// [1,2): max abs error 1.4e-9 (an f32 ulp at log2(256)=8 is 9.5e-7,
/// so the f32 cast is stable). Pure IEEE arithmetic — bit-identical on
/// every platform, unlike a libm call.
const LOG2_POLY: [f64; 11] = [
    1.36670953018613725e-09,
    1.44269470892719687e+00,
    -7.21333994820877233e-01,
    4.80679905013112918e-01,
    -3.58827872898978995e-01,
    2.79186738503886367e-01,
    -2.09680780562168212e-01,
    1.36703380979143641e-01,
    -6.78804384859705012e-02,
    2.17202779572819582e-02,
    -3.26192670399161463e-03,
];

#[inline]
fn poly_log2(x: f64) -> f64 {
    let bits = x.to_bits();
    let e = f64::from(((bits >> 52) & 0x7FF) as i32 - 1023);
    let m = f64::from_bits((bits & 0x000F_FFFF_FFFF_FFFF) | 0x3FF0_0000_0000_0000);
    let t = m - 1.0;
    let mut r = 0.0f64;
    for &c in LOG2_POLY.iter().rev() {
        r = r * t + c;
    }
    e + r
}

#[inline]
fn fast_log2(v: u64) -> CostF {
    if v == 0 {
        return -2.0;
    }
    if v < 256 {
        let t = SMALL_LOG2.get_or_init(small_log2_table);
        return t[v as usize];
    }
    poly_log2(v as f64) as CostF
}

/// Exact log2 values for the dense small-count range (the unmerged
/// per-block histograms live here); 1KB, L1-resident like the
/// reference's g_lg2.
static SMALL_LOG2: std::sync::OnceLock<[f32; 256]> = std::sync::OnceLock::new();

fn small_log2_table() -> [f32; 256] {
    let mut t = [0f32; 256];
    for (i, x) in t.iter_mut().enumerate() {
        *x = poly_log2(f64::from(u32::try_from(i).unwrap())) as CostF;
    }
    t
}

/// Upstream `BitCost`.
#[inline]
fn bit_cost(count: u64) -> CostF {
    if count == 0 {
        -2.0
    } else {
        fast_log2(count)
    }
}

/// Upstream `BrotliBitsEntropy` over a histogram slice.
pub fn bits_entropy(population: &[u32]) -> CostF {
    let mut sum: u64 = 0;
    let mut retval = 0.0f32;
    for &p in population {
        let p = u64::from(p);
        sum += p;
        retval -= p as CostF * fast_log2(p);
    }
    if sum > 0 {
        retval += sum as CostF * fast_log2(sum);
    }
    if retval < sum as CostF {
        retval = sum as CostF;
    }
    retval
}

/// Upstream `BrotliPopulationCost`: estimated bits to encode a
/// histogram's tree + payload, including the code-length-code model.
pub fn population_cost(data: &[u32]) -> CostF {
    const ONE: CostF = 12.0;
    const TWO: CostF = 20.0;
    const THREE: CostF = 28.0;
    const FOUR: CostF = 37.0;
    let data_size = data.len();
    let total: u64 = data.iter().map(|&x| u64::from(x)).sum();
    if total == 0 {
        return ONE;
    }
    let mut count = 0usize;
    let mut s = [0usize; 5];
    for i in 0..data_size {
        if data[i] > 0 {
            s[count] = i;
            count += 1;
            if count > 4 {
                break;
            }
        }
    }
    match count {
        1 => ONE,
        2 => TWO + total as CostF,
        3 => {
            let h0 = u64::from(data[s[0]]);
            let h1 = u64::from(data[s[1]]);
            let h2 = u64::from(data[s[2]]);
            let hmax = h0.max(h1).max(h2);
            THREE + (2.0 * (h0 + h1 + h2) as CostF) - hmax as CostF
        }
        4 => {
            let mut histo = [
                u64::from(data[s[0]]),
                u64::from(data[s[1]]),
                u64::from(data[s[2]]),
                u64::from(data[s[3]]),
            ];
            histo.sort_unstable_by(|a, b| b.cmp(a));
            let h23 = histo[2] + histo[3];
            let hmax = h23.max(histo[0]);
            FOUR + 3.0 * h23 as CostF + 2.0 * (histo[0] + histo[1]) as CostF - hmax as CostF
        }
        _ => {
            let mut max_depth = 1usize;
            let mut depth_histo = [0u32; CODE_LENGTH_CODES];
            let mut bits = 0.0f32;
            let log2total = fast_log2(total);
            let mut i = 0usize;
            while i < data_size {
                if data[i] > 0 {
                    let log2p = log2total - fast_log2(u64::from(data[i]));
                    let mut depth = (log2p + 0.5) as usize;
                    bits += u64::from(data[i]) as CostF * log2p;
                    if depth > 15 {
                        depth = 15;
                    }
                    if depth > max_depth {
                        max_depth = depth;
                    }
                    depth_histo[depth] += 1;
                    i += 1;
                } else {
                    let mut reps = 1usize;
                    let mut k = i + 1;
                    while k < data_size && data[k] == 0 {
                        reps += 1;
                        k += 1;
                    }
                    i += reps;
                    if i == data_size {
                        break;
                    }
                    if reps < 3 {
                        depth_histo[0] += reps as u32;
                    } else {
                        reps -= 2;
                        while reps > 0 {
                            depth_histo[REPEAT_ZERO_CODE_LENGTH] += 1;
                            bits += 3.0;
                            reps >>= 3;
                        }
                    }
                }
            }
            bits += (18 + 2 * max_depth) as CostF;
            bits += bits_entropy(&depth_histo);
            bits
        }
    }
}

/// `population_cost` of the SUM of two histograms, without
/// materializing the sum. The pair evaluation in the clustering
/// queue and both remap loops pay one walk instead of fill + add +
/// cost (three). Arithmetic is sequence-identical to `add_hist`
/// followed by `population_cost`: the u32 adds are exact and the
/// f64 accumulation stays in index order, so results are
/// bit-identical.
fn population_cost_pair(a: &Hist, b: &Hist) -> CostF {
    const ONE: CostF = 12.0;
    const TWO: CostF = 20.0;
    const THREE: CostF = 28.0;
    const FOUR: CostF = 37.0;
    debug_assert_eq!(a.data.len(), b.data.len());
    let data_size = a.data.len();
    let total = a.total + b.total;
    if total == 0 {
        return ONE;
    }
    // Single walk: the nonzero count, the first-4 values (for the
    // sparse closed forms) and the main-path accumulation all ride
    // one pass over a zipped iterator — no per-slot bounds checks
    // (the index form paid two per symbol on the two input slices).
    // Histograms that end with count <= 4 discard the accumulated
    // bits and take the closed form — identical values.
    let mut count = 0usize;
    let mut sv = [0u32; 5];
    let mut max_depth = 1usize;
    let mut depth_histo = [0u32; CODE_LENGTH_CODES];
    let mut bits = 0.0f32;
    let log2total = fast_log2(total);
    let mut iter = a.data.iter().zip(b.data.iter()).peekable();
    while let Some((&x, &y)) = iter.next() {
        let c = x + y;
        if c > 0 {
            if count < 5 {
                sv[count] = c;
            }
            count += 1;
            let log2p = log2total - fast_log2(u64::from(c));
            let mut depth = (log2p + 0.5) as usize;
            bits += u64::from(c) as CostF * log2p;
            if depth > 15 {
                depth = 15;
            }
            if depth > max_depth {
                max_depth = depth;
            }
            depth_histo[depth] += 1;
        } else {
            let mut reps = 1usize;
            while iter.next_if(|(&x2, &y2)| x2 + y2 == 0).is_some() {
                reps += 1;
            }
            if iter.peek().is_none() {
                break;
            }
            if reps < 3 {
                depth_histo[0] += reps as u32;
            } else {
                reps -= 2;
                while reps > 0 {
                    depth_histo[REPEAT_ZERO_CODE_LENGTH] += 1;
                    bits += 3.0;
                    reps >>= 3;
                }
            }
        }
    }
    match count {
        1 => ONE,
        2 => TWO + total as CostF,
        3 => {
            let h0 = u64::from(sv[0]);
            let h1 = u64::from(sv[1]);
            let h2 = u64::from(sv[2]);
            let hmax = h0.max(h1).max(h2);
            THREE + (2.0 * (h0 + h1 + h2) as CostF) - hmax as CostF
        }
        4 => {
            let mut histo = [
                u64::from(sv[0]),
                u64::from(sv[1]),
                u64::from(sv[2]),
                u64::from(sv[3]),
            ];
            histo.sort_unstable_by(|a, b| b.cmp(a));
            let h23 = histo[2] + histo[3];
            let hmax = h23.max(histo[0]);
            FOUR + 3.0 * h23 as CostF + 2.0 * (histo[0] + histo[1]) as CostF - hmax as CostF
        }
        _ => {
            bits += (18 + 2 * max_depth) as CostF;
            bits += bits_entropy(&depth_histo);
            bits
        }
    }
}

/// Variable-size histogram (alphabet 256 for literals, 704 commands,
/// ≤544+NPOSTFIX distances).
#[derive(Clone)]
pub struct Hist {
    pub data: Vec<u32>,
    pub total: u64,
    pub bit_cost: CostF,
}

impl Hist {
    pub fn new(data_size: usize) -> Self {
        Self {
            data: vec![0; data_size],
            total: 0,
            bit_cost: 0.0,
        }
    }

    pub fn clear(&mut self) {
        self.data.iter_mut().for_each(|x| *x = 0);
        self.total = 0;
    }

    #[inline]
    pub fn add(&mut self, symbol: usize) {
        self.data[symbol] += 1;
        self.total += 1;
    }

    pub fn add_slice(&mut self, symbols: &[u16]) {
        for &s in symbols {
            self.add(usize::from(s));
        }
    }

    pub fn add_hist(&mut self, other: &Hist) {
        for (a, &b) in self.data.iter_mut().zip(other.data.iter()) {
            *a += b;
        }
        self.total += other.total;
    }

    pub fn recompute_cost(&mut self) {
        self.bit_cost = population_cost(&self.data);
    }
}

/// Upstream `HistogramPair`.
#[derive(Clone, Copy)]
struct HistogramPair {
    idx1: u32,
    idx2: u32,
    cost_diff: CostF,
    cost_combo: CostF,
}

#[inline]
fn pair_is_less(p1: &HistogramPair, p2: &HistogramPair) -> bool {
    if p1.cost_diff != p2.cost_diff {
        return p1.cost_diff > p2.cost_diff;
    }
    (p1.idx2 - p1.idx1) > (p2.idx2 - p2.idx1)
}

/// Upstream `ClusterCostDiff`: entropy reduction of the context map
/// when combining two clusters.
#[inline]
fn cluster_cost_diff(size_a: u64, size_b: u64) -> CostF {
    let size_c = size_a + size_b;
    size_a as CostF * fast_log2(size_a) + size_b as CostF * fast_log2(size_b)
        - size_c as CostF * fast_log2(size_c)
}

/// Upstream `BrotliCompareAndPushToQueue`.
fn compare_and_push_to_queue(
    out: &[Hist],
    cluster_size: &[u32],
    mut idx1: usize,
    mut idx2: usize,
    max_num_pairs: usize,
    pairs: &mut Vec<HistogramPair>,
) {
    if idx1 == idx2 {
        return;
    }
    if idx2 < idx1 {
        std::mem::swap(&mut idx1, &mut idx2);
    }
    let mut p = HistogramPair {
        idx1: idx1 as u32,
        idx2: idx2 as u32,
        cost_diff: 0.5
            * cluster_cost_diff(u64::from(cluster_size[idx1]), u64::from(cluster_size[idx2])),
        cost_combo: 0.0,
    };
    p.cost_diff -= out[idx1].bit_cost;
    p.cost_diff -= out[idx2].bit_cost;
    let is_good_pair;
    if out[idx1].total == 0 {
        p.cost_combo = out[idx2].bit_cost;
        is_good_pair = true;
    } else if out[idx2].total == 0 {
        p.cost_combo = out[idx1].bit_cost;
        is_good_pair = true;
    } else {
        let threshold = if pairs.is_empty() {
            1e38
        } else {
            pairs[0].cost_diff.max(0.0)
        };
        let cost_combo = population_cost_pair(&out[idx1], &out[idx2]);
        if cost_combo < threshold - p.cost_diff {
            p.cost_combo = cost_combo;
            is_good_pair = true;
        } else {
            is_good_pair = false;
        }
    }
    if is_good_pair {
        p.cost_diff += p.cost_combo;
        if !pairs.is_empty() && pair_is_less(&pairs[0], &p) {
            if pairs.len() < max_num_pairs {
                pairs.push(pairs[0]);
            }
            pairs[0] = p;
        } else if pairs.len() < max_num_pairs {
            pairs.push(p);
        }
    }
}

/// Upstream `BrotliHistogramCombine`. Returns the remaining number of
/// clusters; `out`, `cluster_size`, `symbols`, `clusters` are updated.
#[allow(clippy::too_many_arguments)]
fn histogram_combine(
    out: &mut [Hist],
    cluster_size: &mut [u32],
    symbols: &mut [u32],
    clusters: &mut Vec<u32>,
    pairs: &mut Vec<HistogramPair>,
    mut num_clusters: usize,
    symbols_size: usize,
    max_clusters: usize,
    max_num_pairs: usize,
) -> usize {
    let mut cost_diff_threshold = 0.0f32;
    let mut min_cluster_size = 1usize;
    pairs.clear();

    for idx1 in 0..num_clusters {
        for idx2 in (idx1 + 1)..num_clusters {
            compare_and_push_to_queue(
                out,
                cluster_size,
                clusters[idx1] as usize,
                clusters[idx2] as usize,
                max_num_pairs,
                pairs,
            );
        }
    }

    while num_clusters > min_cluster_size {
        if pairs[0].cost_diff >= cost_diff_threshold {
            cost_diff_threshold = 1e38;
            min_cluster_size = max_clusters;
            continue;
        }
        let best_idx1 = pairs[0].idx1 as usize;
        let best_idx2 = pairs[0].idx2 as usize;
        // idx1 < idx2 by queue construction; split_at_mut avoids the
        // clone() the borrow checker otherwise demands here.
        let (before, after) = out.split_at_mut(best_idx2);
        before[best_idx1].add_hist(&after[0]);
        out[best_idx1].bit_cost = pairs[0].cost_combo;
        cluster_size[best_idx1] += cluster_size[best_idx2];
        for s in symbols.iter_mut().take(symbols_size) {
            if *s == best_idx2 as u32 {
                *s = best_idx1 as u32;
            }
        }
        clusters.retain(|&c| c != best_idx2 as u32);
        num_clusters -= 1;
        {
            let mut copy_to = 0usize;
            let mut i = 0usize;
            while i < pairs.len() {
                let p = pairs[i];
                if p.idx1 as usize == best_idx1
                    || p.idx2 as usize == best_idx1
                    || p.idx1 as usize == best_idx2
                    || p.idx2 as usize == best_idx2
                {
                    i += 1;
                    continue;
                }
                if pair_is_less(&pairs[0], &p) {
                    let front = pairs[0];
                    pairs[0] = p;
                    pairs[copy_to] = front;
                } else {
                    pairs[copy_to] = p;
                }
                copy_to += 1;
                i += 1;
            }
            pairs.truncate(copy_to);
        }
        for i in 0..num_clusters {
            compare_and_push_to_queue(
                out,
                cluster_size,
                best_idx1,
                clusters[i] as usize,
                max_num_pairs,
                pairs,
            );
        }
    }
    num_clusters
}

/// Upstream `BrotliHistogramBitCostDistance`.
fn bit_cost_distance(histogram: &Hist, candidate: &Hist) -> CostF {
    if histogram.total == 0 {
        return 0.0;
    }
    population_cost_pair(histogram, candidate) - candidate.bit_cost
}

/// Upstream `BrotliClusterHistograms`: cluster `input` histograms into
/// at most `max_histograms`; returns (clustered histograms, symbol →
/// cluster map).
pub fn cluster_histograms(input: &[Hist], max_histograms: usize) -> (Vec<Hist>, Vec<u32>) {
    let in_size = input.len();
    let data_size = input.first().map_or(256, |h| h.data.len());
    let mut out: Vec<Hist> = input.to_vec();
    let mut histogram_symbols: Vec<u32> = Vec::with_capacity(in_size);
    let mut cluster_size = vec![1u32; in_size];
    let mut clusters: Vec<u32> = Vec::with_capacity(in_size);
    let max_input_histograms = 64usize;
    let pairs_capacity = max_input_histograms * max_input_histograms / 2;
    let mut pairs: Vec<HistogramPair> = Vec::with_capacity(pairs_capacity + 1);

    for h in out.iter_mut() {
        h.recompute_cost();
    }
    for i in 0..in_size {
        histogram_symbols.push(i as u32);
    }

    let mut num_clusters = 0usize;
    let mut i = 0usize;
    while i < in_size {
        let num_to_combine = (in_size - i).min(max_input_histograms);
        for j in 0..num_to_combine {
            clusters.push((i + j) as u32);
        }
        let n = histogram_combine(
            &mut out,
            &mut cluster_size,
            &mut histogram_symbols[i..],
            &mut clusters,
            &mut pairs,
            num_to_combine,
            num_to_combine,
            max_histograms,
            pairs_capacity,
        );
        num_clusters += n;
        i += num_to_combine;
    }

    if std::env::var("BROTLI_HIER_CLUST").as_deref() != Ok("0") {
        num_clusters = hier_reduce(
            &mut out,
            &mut cluster_size,
            &mut histogram_symbols,
            &mut clusters,
            &mut pairs,
            num_clusters,
            in_size,
        );
    }
    let max_num_pairs = (64 * num_clusters).min((num_clusters / 2) * num_clusters);
    num_clusters = histogram_combine(
        &mut out,
        &mut cluster_size,
        &mut histogram_symbols,
        &mut clusters,
        &mut pairs,
        num_clusters,
        in_size,
        max_histograms,
        max_num_pairs,
    );

    // Remap: best out-histogram per input histogram, then recompute.
    for i in 0..in_size {
        let mut best_out = if i == 0 {
            histogram_symbols[0]
        } else {
            histogram_symbols[i - 1]
        } as usize;
        let mut best_bits = bit_cost_distance(&input[i], &out[best_out]);
        for &c in clusters.iter().take(num_clusters) {
            let cur = bit_cost_distance(&input[i], &out[c as usize]);
            if cur < best_bits {
                best_bits = cur;
                best_out = c as usize;
            }
        }
        histogram_symbols[i] = best_out as u32;
    }
    for &c in clusters.iter().take(num_clusters) {
        out[c as usize].clear();
    }
    for i in 0..in_size {
        let dst = histogram_symbols[i] as usize;
        out[dst].add_hist(&input[i]);
    }

    // Reindex: compact first-seen order.
    let invalid = u32::MAX;
    let mut new_index = vec![invalid; in_size];
    let mut next_index = 0u32;
    for &s in &histogram_symbols {
        if new_index[s as usize] == invalid {
            new_index[s as usize] = next_index;
            next_index += 1;
        }
    }
    let mut compact: Vec<Hist> = Vec::with_capacity(next_index as usize);
    let mut seen = vec![false; in_size];
    for &s in &histogram_symbols {
        let s = s as usize;
        if !seen[s] {
            seen[s] = true;
            compact.push(out[s].clone());
        }
    }
    for s in histogram_symbols.iter_mut() {
        *s = new_index[*s as usize];
    }
    (compact, histogram_symbols)
}

#[inline]
fn my_rand(seed: &mut u32) -> u32 {
    *seed = seed.wrapping_mul(16807);
    *seed
}

/// Upstream `BlockSplit`.
#[derive(Clone)]
pub struct BlockSplit {
    pub num_types: usize,
    pub num_blocks: usize,
    pub types: Vec<u8>,
    pub lengths: Vec<u32>,
}

impl BlockSplit {
    fn trivial(length: usize) -> Self {
        Self {
            num_types: 1,
            num_blocks: 1,
            types: vec![0],
            lengths: vec![length as u32],
        }
    }
}

/// Upstream `InitialEntropyCodes`.
fn initial_entropy_codes(data: &[u16], num_histograms: usize, stride: usize, hists: &mut [Hist]) {
    let length = data.len();
    let mut seed = 7u32;
    let block_length = length / num_histograms;
    for h in hists.iter_mut() {
        h.clear();
    }
    for i in 0..num_histograms {
        let mut pos = length * i / num_histograms;
        if i != 0 {
            pos += (my_rand(&mut seed) as usize) % block_length;
        }
        if pos + stride >= length {
            pos = length - stride - 1;
        }
        hists[i].add_slice(&data[pos..pos + stride]);
    }
}

/// Upstream `RandomSample`.
fn random_sample(seed: &mut u32, data: &[u16], mut stride: usize, sample: &mut Hist) {
    let length = data.len();
    let mut pos = 0usize;
    if stride >= length {
        stride = length;
    } else {
        pos = (my_rand(seed) as usize) % (length - stride + 1);
    }
    sample.add_slice(&data[pos..pos + stride]);
}

/// Upstream `RefineEntropyCodes`.
fn refine_entropy_codes(data: &[u16], stride: usize, num_histograms: usize, hists: &mut [Hist]) {
    let length = data.len();
    let iters = 2 * length / stride + 100;
    let mut seed = 7u32;
    let tmp = &mut Hist::new(hists[0].data.len());
    let iters = ((iters + num_histograms - 1) / num_histograms) * num_histograms;
    for iter in 0..iters {
        tmp.clear();
        random_sample(&mut seed, data, stride, tmp);
        hists[iter % num_histograms].add_hist(tmp);
    }
}

/// Upstream `FindBlocks`: DP over the symbol stream assigning block
/// ids; returns the number of blocks.
#[allow(clippy::too_many_arguments)]
fn find_blocks(
    data: &[u16],
    block_switch_bitcost: f64,
    num_histograms: usize,
    histograms: &[Hist],
    insert_cost: &mut [CostF],
    cost: &mut [CostF],
    switch_signal: &mut [u8],
    block_id: &mut [u8],
) -> usize {
    let length = data.len();
    let alphabet_size = histograms[0].data.len();
    let bitmap_len = (num_histograms + 7) >> 3;
    let mut num_blocks = 1usize;

    if num_histograms <= 1 {
        block_id.iter_mut().for_each(|b| *b = 0);
        return 1;
    }

    insert_cost.iter_mut().for_each(|c| *c = 0.0);
    for (i, h) in histograms.iter().enumerate() {
        insert_cost[i] = fast_log2(h.total);
    }
    let mut i = alphabet_size;
    while i != 0 {
        i -= 1;
        for j in 0..num_histograms {
            insert_cost[i * num_histograms + j] =
                insert_cost[j] - bit_cost(u64::from(histograms[j].data[i]));
        }
    }

    cost.iter_mut().for_each(|c| *c = 0.0);
    switch_signal.iter_mut().for_each(|s| *s = 0);
    for byte_ix in 0..length {
        let ix = byte_ix * bitmap_len;
        let symbol = usize::from(data[byte_ix]);
        let insert_cost_ix = symbol * num_histograms;
        let mut min_cost = 1e30f32;
        let mut block_switch_cost: CostF = block_switch_bitcost as CostF;
        for k in 0..num_histograms {
            cost[k] += insert_cost[insert_cost_ix + k];
            if cost[k] < min_cost {
                min_cost = cost[k];
                block_id[byte_ix] = k as u8;
            }
        }
        if byte_ix < 2000 {
            block_switch_cost *= 0.77f32 + (0.07f32 / 2000.0) * byte_ix as CostF;
        }
        for k in 0..num_histograms {
            cost[k] -= min_cost;
            if cost[k] >= block_switch_cost {
                let mask = 1u8 << (k & 7);
                cost[k] = block_switch_cost;
                switch_signal[ix + (k >> 3)] |= mask;
            }
        }
    }

    let mut byte_ix = length - 1;
    let mut ix = byte_ix * bitmap_len;
    let mut cur_id = block_id[byte_ix];
    while byte_ix > 0 {
        let mask = 1u8 << (cur_id & 7);
        byte_ix -= 1;
        ix -= bitmap_len;
        if switch_signal[ix + usize::from(cur_id >> 3)] & mask != 0 && cur_id != block_id[byte_ix] {
            cur_id = block_id[byte_ix];
            num_blocks += 1;
        }
        block_id[byte_ix] = cur_id;
    }
    num_blocks
}

fn remap_block_ids(block_ids: &mut [u8], num_histograms: usize) -> usize {
    let invalid = 256u16;
    let mut new_id = vec![invalid; num_histograms];
    let mut next_id = 0u16;
    for &b in block_ids.iter() {
        if new_id[usize::from(b)] == invalid {
            new_id[usize::from(b)] = next_id;
            next_id += 1;
        }
    }
    for b in block_ids.iter_mut() {
        *b = new_id[usize::from(*b)] as u8;
    }
    next_id as usize
}

fn build_block_histograms(data: &[u16], block_ids: &[u8], hists: &mut [Hist]) {
    for h in hists.iter_mut() {
        h.clear();
    }
    for (d, &b) in data.iter().zip(block_ids.iter()) {
        hists[usize::from(b)].add(usize::from(*d));
    }
}

/// Upstream `ClusterBlocks`: batched pre-clustering + final clustering,
/// then per-block best-histogram assignment.

/// Hierarchical centroid reduction: the flat final combine is O(k^2)
/// pair evaluations and every evaluation walks two full histograms —
/// on centroid-scale inputs that is bandwidth-bound (fits q11: 15,262
/// survivors of the 64-wide batch loop = 116M evaluations, ~19s).
/// Re-window the survivors in 64-wide batches force-merged to at most
/// `HIER_WINDOW_TARGET` each, repeating until at most
/// `HIER_CENTROID_TARGET` remain; the flat combine then runs on the
/// reduced set. Merge trees change (sizes move <0.1% on the corpus);
/// the final remap — every input row against every final cluster — is
/// untouched. `BROTLI_HIER_CLUST=0` restores the flat single-level
/// combine.
const HIER_CENTROID_TARGET: usize = 2048;
const HIER_WINDOW_TARGET: usize = 16;

#[allow(clippy::too_many_arguments)]
fn hier_reduce(
    out: &mut [Hist],
    cluster_size: &mut [u32],
    symbols: &mut [u32],
    clusters: &mut Vec<u32>,
    pairs: &mut Vec<HistogramPair>,
    mut num_clusters: usize,
    symbols_size: usize,
) -> usize {
    while num_clusters > HIER_CENTROID_TARGET {
        let mut survivors: Vec<u32> = Vec::with_capacity(num_clusters);
        let mut start = 0usize;
        while start < num_clusters {
            let ntc = (num_clusters - start).min(HISTOGRAMS_PER_BATCH);
            let mut window: Vec<u32> = clusters[start..start + ntc].to_vec();
            let n = histogram_combine(
                out,
                cluster_size,
                symbols,
                &mut window,
                pairs,
                ntc,
                ntc,
                HIER_WINDOW_TARGET,
                HISTOGRAMS_PER_BATCH * HISTOGRAMS_PER_BATCH / 2,
            );
            survivors.extend_from_slice(&window[..n]);
            start += ntc;
        }
        num_clusters = survivors.len();
        *clusters = survivors;
    }
    num_clusters
}

fn cluster_blocks(
    data: &[u16],
    data_size: usize,
    num_blocks: usize,
    block_ids: &[u8],
    split: &mut BlockSplit,
) {
    let mut histogram_symbols = vec![0u32; num_blocks];
    let expected_num_clusters =
        CLUSTERS_PER_BATCH * (num_blocks + HISTOGRAMS_PER_BATCH - 1) / HISTOGRAMS_PER_BATCH;
    let mut all_histograms: Vec<Hist> = Vec::with_capacity(expected_num_clusters);
    let mut cluster_size: Vec<u32> = Vec::with_capacity(expected_num_clusters);
    let mut num_clusters = 0usize;

    // Block lengths from repeating ids.
    let mut block_lengths = vec![0u32; num_blocks];
    {
        let mut block_idx = 0usize;
        for i in 0..data.len() {
            block_lengths[block_idx] += 1;
            if i + 1 == data.len() || block_ids[i] != block_ids[i + 1] {
                block_idx += 1;
            }
        }
    }

    let batch = num_blocks.min(HISTOGRAMS_PER_BATCH);
    let mut histograms: Vec<Hist> = (0..batch).map(|_| Hist::new(data_size)).collect();
    let mut max_num_pairs = HISTOGRAMS_PER_BATCH * HISTOGRAMS_PER_BATCH / 2;
    let mut pairs: Vec<HistogramPair> = Vec::with_capacity(max_num_pairs + 1);
    let mut tmp = Hist::new(data_size);
    let mut pos = 0usize;

    let mut i = 0usize;
    while i < num_blocks {
        let num_to_combine = (num_blocks - i).min(HISTOGRAMS_PER_BATCH);
        let mut sizes = vec![1u32; num_to_combine];
        let mut symbols: Vec<u32> = vec![0u32; num_to_combine];
        let mut new_clusters: Vec<u32> = vec![0u32; num_to_combine];
        for j in 0..num_to_combine {
            histograms[j].clear();
            let end = pos + block_lengths[i + j] as usize;
            for &sym in &data[pos..end] {
                histograms[j].add(usize::from(sym));
            }
            pos = end;
            histograms[j].recompute_cost();
            new_clusters[j] = j as u32;
            symbols[j] = j as u32;
        }
        let num_new_clusters = histogram_combine(
            &mut histograms,
            &mut sizes,
            &mut symbols,
            &mut new_clusters,
            &mut pairs,
            num_to_combine,
            num_to_combine,
            HISTOGRAMS_PER_BATCH,
            max_num_pairs,
        );
        let mut remap = vec![0u32; num_to_combine];
        for j in 0..num_new_clusters {
            let c = new_clusters[j] as usize;
            all_histograms.push(histograms[c].clone());
            cluster_size.push(sizes[c]);
            remap[c] = j as u32;
        }
        for j in 0..num_to_combine {
            histogram_symbols[i + j] = num_clusters as u32 + remap[symbols[j] as usize];
        }
        num_clusters += num_new_clusters;
        i += HISTOGRAMS_PER_BATCH;
    }

    let mut clusters: Vec<u32> = (0..num_clusters as u32).collect();
    if std::env::var("BROTLI_HIER_CLUST").as_deref() != Ok("0") {
        num_clusters = hier_reduce(
            &mut all_histograms,
            &mut cluster_size,
            &mut histogram_symbols,
            &mut clusters,
            &mut pairs,
            num_clusters,
            num_blocks,
        );
    }
    max_num_pairs = (64 * num_clusters).min((num_clusters / 2) * num_clusters);
    pairs.clear();
    let num_final_clusters = histogram_combine(
        &mut all_histograms,
        &mut cluster_size,
        &mut histogram_symbols,
        &mut clusters,
        &mut pairs,
        num_clusters,
        num_blocks,
        MAX_NUMBER_OF_BLOCK_TYPES,
        max_num_pairs,
    );

    // Assign each block to its best final histogram. Block symbols
    // index the FULL histogram set (ids are absolute; the hier
    // reduction leaves gaps), so the dense index table is sized by
    // all_histograms.len(), not the survivor count.
    let invalid_index = u32::MAX;
    let mut new_index = vec![invalid_index; all_histograms.len()];
    pos = 0;
    let mut next_index = 0u32;
    for blk in 0..num_blocks {
        tmp.clear();
        let end = pos + block_lengths[blk] as usize;
        for &sym in &data[pos..end] {
            tmp.add(usize::from(sym));
        }
        pos = end;
        let mut best_out = if blk == 0 {
            histogram_symbols[0]
        } else {
            histogram_symbols[blk - 1]
        } as usize;
        let mut best_bits = bit_cost_distance(&tmp, &all_histograms[best_out]);
        for &c in clusters.iter().take(num_final_clusters) {
            let cur = bit_cost_distance(&tmp, &all_histograms[c as usize]);
            if cur < best_bits {
                best_bits = cur;
                best_out = c as usize;
            }
        }
        histogram_symbols[blk] = best_out as u32;
        if new_index[best_out] == invalid_index {
            new_index[best_out] = next_index;
            next_index += 1;
        }
    }

    // Rewrite as a block split.
    split.types.clear();
    split.lengths.clear();
    let mut cur_length = 0u32;
    let mut max_type = 0u8;
    for i in 0..num_blocks {
        cur_length += block_lengths[i];
        if i + 1 == num_blocks || histogram_symbols[i] != histogram_symbols[i + 1] {
            let id = new_index[histogram_symbols[i] as usize] as u8;
            split.types.push(id);
            split.lengths.push(cur_length);
            max_type = max_type.max(id);
            cur_length = 0;
        }
    }
    split.num_blocks = split.types.len();
    split.num_types = usize::from(max_type) + 1;
}

/// Upstream `SplitByteVector` (literal flavor: u16-carried symbols).
pub fn split_byte_vector(
    data: &[u16],
    data_size: usize,
    symbols_per_histogram: usize,
    max_histograms: usize,
    sampling_stride_length: usize,
    block_switch_cost: f64,
    iters: usize,
) -> BlockSplit {
    // Memo: the q11 contest emits the SAME symbol streams 2-5x
    // (a/b literal assignments, tree-cap re-measure, hq_d candidate)
    // and every repeat re-ran this pure O(n * iters * histograms)
    // split on an identical stream. Keyed by the full input (data +
    // all params); a hit returns the identical deterministic result.
    // Key comparison is a memcmp that costs ~1% of the split it
    // avoids. Several entries (one per split kind: literal, command,
    // distance) because a single emission cycles through all three
    // and a one-entry memo misses every time on the next emission.
    use std::cell::RefCell;
    thread_local! {
        static MEMO: RefCell<Vec<SplitMemoEntry>> = const { RefCell::new(Vec::new()) };
    }
    let hit = MEMO.with(|m| {
        m.borrow()
            .iter()
            .find(|e| {
                e.data_size == data_size
                    && e.symbols_per_histogram == symbols_per_histogram
                    && e.max_histograms == max_histograms
                    && e.sampling_stride_length == sampling_stride_length
                    && e.block_switch_cost == block_switch_cost
                    && e.iters == iters
                    && e.data.as_slice() == data
            })
            .map(|e| e.split.clone())
    });
    if let Some(split) = hit {
        return split;
    }
    let split = split_byte_vector_uncached(
        data,
        data_size,
        symbols_per_histogram,
        max_histograms,
        sampling_stride_length,
        block_switch_cost,
        iters,
    );
    MEMO.with(|m| {
        let mut m = m.borrow_mut();
        if m.len() >= 8 {
            m.remove(0);
        }
        m.push(SplitMemoEntry {
            data: data.to_vec(),
            data_size,
            symbols_per_histogram,
            max_histograms,
            sampling_stride_length,
            block_switch_cost,
            iters,
            split: split.clone(),
        });
    });
    split
}

struct SplitMemoEntry {
    data: Vec<u16>,
    data_size: usize,
    symbols_per_histogram: usize,
    max_histograms: usize,
    sampling_stride_length: usize,
    block_switch_cost: f64,
    iters: usize,
    split: BlockSplit,
}

fn split_byte_vector_uncached(
    data: &[u16],
    data_size: usize,
    symbols_per_histogram: usize,
    max_histograms: usize,
    sampling_stride_length: usize,
    block_switch_cost: f64,
    iters: usize,
) -> BlockSplit {
    let length = data.len();
    if length == 0 {
        return BlockSplit {
            num_types: 1,
            num_blocks: 0,
            types: Vec::new(),
            lengths: Vec::new(),
        };
    }
    if length < MIN_LENGTH_FOR_BLOCK_SPLITTING {
        return BlockSplit::trivial(length);
    }
    let mut num_histograms = length / symbols_per_histogram + 1;
    if num_histograms > max_histograms {
        num_histograms = max_histograms;
    }

    let mut histograms: Vec<Hist> = (0..num_histograms + 1)
        .map(|_| Hist::new(data_size))
        .collect();
    let (hists, _tmp) = histograms.split_at_mut(num_histograms);
    initial_entropy_codes(data, num_histograms, sampling_stride_length, hists);
    refine_entropy_codes(data, sampling_stride_length, num_histograms, hists);

    let mut block_ids = vec![0u8; length];
    let mut num_blocks = 0usize;
    let alphabet_size = data_size;
    let max_histograms_buf = num_histograms;
    let mut insert_cost = vec![0.0f32; alphabet_size * max_histograms_buf];
    let mut cost = vec![0.0f32; num_histograms];
    let bitmaplen = (num_histograms + 7) >> 3;
    let mut switch_signal = vec![0u8; length * bitmaplen];
    for _ in 0..iters {
        num_blocks = find_blocks(
            data,
            block_switch_cost,
            num_histograms,
            hists,
            &mut insert_cost,
            &mut cost,
            &mut switch_signal,
            &mut block_ids,
        );
        num_histograms = remap_block_ids(&mut block_ids, num_histograms);
        build_block_histograms(data, &block_ids, &mut hists[..num_histograms]);
    }

    let mut split = BlockSplit {
        num_types: 1,
        num_blocks: 0,
        types: Vec::new(),
        lengths: Vec::new(),
    };
    cluster_blocks(data, data_size, num_blocks, &block_ids, &mut split);
    split
}

/// Upstream `BrotliOptimizeHuffmanCountsForRle` (entropy_encode.c):
/// smooths histogram counts into flat runs so the code-length array
/// RLE-encodes shorter (the reference calls it from
/// `BrotliOptimizeHistograms` after block splitting + clustering, right
/// before the trees are built). The smoothed counts are only used to
/// shape the Huffman code; they no longer match the symbol stream.
pub fn optimize_huffman_counts_for_rle(counts: &mut [u32], good_for_rle: &mut [u8]) {
    const STREAK_LIMIT: u64 = 1240;
    let mut length = counts.len();
    let mut nonzero_count = 0usize;
    for &c in counts.iter() {
        if c != 0 {
            nonzero_count += 1;
        }
    }
    if nonzero_count < 16 {
        return;
    }
    while length != 0 && counts[length - 1] == 0 {
        length -= 1;
    }
    if length == 0 {
        return;
    }
    {
        let mut nonzeros = 0usize;
        let mut smallest_nonzero = 1u32 << 30;
        for &c in counts[..length].iter() {
            if c != 0 {
                nonzeros += 1;
                if smallest_nonzero > c {
                    smallest_nonzero = c;
                }
            }
        }
        if nonzeros < 5 {
            /* Small histogram will model it well. */
            return;
        }
        if smallest_nonzero < 4 {
            let zeros = length - nonzeros;
            if zeros < 6 {
                for i in 1..length - 1 {
                    if counts[i - 1] != 0 && counts[i] == 0 && counts[i + 1] != 0 {
                        counts[i] = 1;
                    }
                }
            }
        }
        if nonzeros < 28 {
            return;
        }
    }
    good_for_rle[..length].iter_mut().for_each(|g| *g = 0);
    {
        let mut symbol = counts[0];
        let mut step = 0usize;
        for i in 0..=length {
            if i == length || counts[i] != symbol {
                if (symbol == 0 && step >= 5) || (symbol != 0 && step >= 7) {
                    for k in 0..step {
                        good_for_rle[i - k - 1] = 1;
                    }
                }
                step = 1;
                if i != length {
                    symbol = counts[i];
                }
            } else {
                step += 1;
            }
        }
    }
    let mut stride = 0u64;
    let mut limit: u64 =
        256 * (u64::from(counts[0]) + u64::from(counts[1]) + u64::from(counts[2])) / 3 + 420;
    let mut sum = 0u64;
    for i in 0..=length {
        if i == length
            || good_for_rle[i] != 0
            || (i != 0 && good_for_rle[i - 1] != 0)
            || (256 * u64::from(counts[i]))
                .wrapping_sub(limit)
                .wrapping_add(STREAK_LIMIT)
                >= 2 * STREAK_LIMIT
        {
            if stride >= 4 || (stride >= 3 && sum == 0) {
                let mut count = (sum + stride / 2) / stride;
                if count == 0 {
                    count = 1;
                }
                if sum == 0 {
                    /* Don't make an all zeros stride to be upgraded to ones. */
                    count = 0;
                }
                for k in 0..stride {
                    counts[i - k as usize - 1] = count as u32;
                }
            }
            stride = 0;
            sum = 0;
            if i + 2 < length {
                limit = 256
                    * (u64::from(counts[i]) + u64::from(counts[i + 1]) + u64::from(counts[i + 2]))
                    / 3
                    + 420;
            } else if i < length {
                limit = 256 * u64::from(counts[i]);
            } else {
                limit = 0;
            }
        }
        stride += 1;
        if i != length {
            sum += u64::from(counts[i]);
            if stride >= 4 {
                limit = (256 * sum + stride / 2) / stride;
            }
            if stride == 4 {
                limit += 120;
            }
        }
    }
}
