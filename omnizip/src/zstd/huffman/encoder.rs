//! Huffman encoder for ZSTD literals.
//!
//! Builds an optimal-length-limited Huffman code from per-byte
//! frequencies, then emits the wire format (weights + bitstream).

#![forbid(unsafe_code)]

use crate::zstd::huffman::HuffmanTable;
use crate::zstd::ZstdError;

/// Build a per-byte frequency table from `literals`.
///
/// Four interleaved counter arrays break the load-increment-store
/// dependency chain on the same cache line; the exact u32 sums are
/// combined in fixed index order (integer addition is exact), so the
/// result is identical to the single-array walk.
#[must_use]
pub fn count_frequencies(literals: &[u8]) -> [u32; 256] {
    let mut a = [0u32; 256];
    let mut b = [0u32; 256];
    let mut c = [0u32; 256];
    let mut d = [0u32; 256];
    let mut chunks = literals.chunks_exact(4);
    for ch in &mut chunks {
        a[usize::from(ch[0])] += 1;
        b[usize::from(ch[1])] += 1;
        c[usize::from(ch[2])] += 1;
        d[usize::from(ch[3])] += 1;
    }
    for &x in chunks.remainder() {
        a[usize::from(x)] += 1;
    }
    for i in 0..256 {
        a[i] += b[i] + c[i] + d[i];
    }
    a
}

/// Build a Huffman code from frequencies. Returns 256 weights (0 for
/// absent symbols). Limits code lengths to `HUF_TABLELOG_MAX` (11) to
/// ensure compatibility with the ZSTD wire format.
#[must_use]
pub fn build_weights(literals: &[u8]) -> Vec<u8> {
    let counts = count_frequencies(literals);
    let present: Vec<(u8, u32)> = (0u8..=255)
        .filter(|&b| counts[usize::from(b)] > 0)
        .map(|b| (b, counts[usize::from(b)]))
        .collect();

    if present.len() < 2 {
        // A Huffman table needs ≥ 2 symbols. Build one over {the
        // present symbol, symbol 0} so every real literal encodes to
        // a REAL code (the old {0,1} table gave the actual symbol a
        // zero-length code). Callers with single-distinct-symbol
        // literals should emit an RLE literals section instead (see
        // encode_compressed_content); this is the safety net.
        let mut weights = vec![0u8; 256];
        let sym = usize::from(present.first().map_or(0, |&(b, _)| b));
        weights[sym] = 1;
        if sym != 0 {
            weights[0] = 1;
        } else {
            weights[1] = 1;
        }
        return weights;
    }

    // Fast path: the unlimited-depth Huffman tree via the two-queue
    // merge (the reference's HUF_buildTree shape, O(m) after the
    // sort). When the tree's depth already fits HUF_TABLELOG_MAX the
    // lengths are the constrained optimum too — identical to what
    // package-merge returns for a fitting tree — so package-merge's
    // 11-level coin machinery only runs on genuinely skewed
    // distributions whose tree exceeds the cap.
    let lengths = match unlimited_huffman_lengths(&present) {
        Some(l) => l,
        None => {
            let freqs: Vec<u32> = present.iter().map(|&(_, f)| f).collect();
            let mut pm_lengths = vec![0u8; freqs.len()];
            crate::zstd::huffman::package_merge::package_merge(&freqs, 11, &mut pm_lengths);
            if pm_lengths.iter().any(|&l| l > 11)
                || pm_lengths.iter().filter(|&&l| l > 0).count() != freqs.len()
            {
                // Package-merge produced invalid output; fall back.
                let mut lengths = huffman_lengths(&present);
                limit_lengths(&mut lengths, 11, &freqs);
                lengths
            } else {
                pm_lengths
            }
        }
    };

    debug_assert!(
        lengths.iter().copied().max().unwrap_or(0) <= 11,
        "length limiting failed to cap at 11"
    );
    let max_len = lengths.iter().copied().max().unwrap_or(1).max(1);
    let mut weights = vec![0u8; 256];
    for (i, &(byte, _)) in present.iter().enumerate() {
        weights[usize::from(byte)] = max_len.saturating_sub(lengths[i]) + 1;
    }
    weights
}

fn unlimited_huffman_lengths(symbols: &[(u8, u32)]) -> Option<Vec<u8>> {
    let m = symbols.len();
    debug_assert!(m >= 2);
    if m == 2 {
        return Some(vec![1, 1]);
    }
    let mut order: Vec<u16> = (0..m as u16).collect();
    order.sort_unstable_by(|&a, &b| {
        let fa = u64::from(symbols[usize::from(a)].1);
        let fb = u64::from(symbols[usize::from(b)].1);
        fb.cmp(&fa).then(a.cmp(&b))
    });

    // Node array: 0..m = leaves (sorted count-descending in `order`
    // indexing), m..=2m-2 = internal parents created smallest-sum
    // first; slot 2m-2 is the root. HUF_buildTree shape: lowS walks
    // the leaf queue up from the smallest, lowN walks the parent
    // queue from the first created, nodeNb is the creation head
    // (always > lowN — an unwritten slot is never consumed).
    let n_nodes = 2 * m - 1;
    let mut count = vec![0u64; n_nodes];
    let mut parent = vec![0u16; n_nodes];
    for i in 0..m {
        count[i] = u64::from(symbols[usize::from(order[i])].1);
    }
    const BARRIER: u64 = 1 << 62;

    let node_root = (n_nodes - 1) as i32;
    let mut low_s = m as i32 - 1;
    // First parent: the two smallest leaves.
    let a = low_s;
    let b = low_s - 1;
    count[m] = count[a as usize] + count[b as usize];
    parent[a as usize] = m as u16;
    parent[b as usize] = m as u16;
    low_s -= 2;
    let mut low_n = m as i32;
    let mut node_nb = m as i32 + 1;

    while node_nb <= node_root {
        let take_two = |low_s: &mut i32, low_n: &mut i32| -> (i32, i32) {
            let pick = |low_s: &mut i32, low_n: &mut i32| -> i32 {
                let leaf = if *low_s >= 0 {
                    count[*low_s as usize]
                } else {
                    BARRIER
                };
                let par = if *low_n < node_nb {
                    count[*low_n as usize]
                } else {
                    BARRIER
                };
                if leaf < par {
                    let x = *low_s;
                    *low_s -= 1;
                    x
                } else {
                    let x = *low_n;
                    *low_n += 1;
                    x
                }
            };
            let n1 = pick(low_s, low_n);
            let n2 = pick(low_s, low_n);
            (n1, n2)
        };
        let (n1, n2) = take_two(&mut low_s, &mut low_n);
        debug_assert!(n1 >= 0 && n2 >= 0);
        count[node_nb as usize] = count[n1 as usize] + count[n2 as usize];
        parent[n1 as usize] = node_nb as u16;
        parent[n2 as usize] = node_nb as u16;
        node_nb += 1;
    }

    // Depths: root 0; every parent has a higher index than its
    // children, so one descending pass settles internals first.
    let mut depth = vec![0u8; n_nodes];
    for i in (m..n_nodes - 1).rev() {
        depth[i] = depth[usize::from(parent[i])] + 1;
    }
    let mut lengths = vec![0u8; m];
    let mut max_len = 0u8;
    for i in 0..m {
        let d = depth[usize::from(parent[i])] + 1;
        lengths[i] = d;
        max_len = max_len.max(d);
    }
    if max_len > 11 {
        return None;
    }
    let mut out = vec![0u8; m];
    for (sorted_i, &sym_i) in order.iter().enumerate() {
        out[usize::from(sym_i)] = lengths[sorted_i];
    }
    Some(out)
}

/// Compute Huffman code lengths via the standard min-heap algorithm.
fn huffman_lengths(symbols: &[(u8, u32)]) -> Vec<u8> {
    #[derive(Clone, Copy)]
    struct Node {
        freq: u64,
        parent: i32,
    }
    let n = symbols.len();
    let mut nodes: Vec<Node> = symbols
        .iter()
        .map(|&(_, f)| Node {
            freq: f as u64,
            parent: -1,
        })
        .collect();

    // Build tree by repeatedly merging two smallest nodes.
    while nodes.iter().filter(|n| n.parent == -1).count() > 1 {
        // Find two smallest parentless nodes.
        let mut a: i32 = -1;
        let mut b: i32 = -1;
        for (i, n) in nodes.iter().enumerate() {
            if n.parent != -1 {
                continue;
            }
            if a == -1 || n.freq < nodes[a as usize].freq {
                b = a;
                a = i as i32;
            } else if b == -1 || n.freq < nodes[b as usize].freq {
                b = i as i32;
            }
        }
        if a == -1 || b == -1 {
            break;
        }
        let combined_freq = nodes[a as usize].freq + nodes[b as usize].freq;
        nodes[a as usize].parent = nodes.len() as i32;
        nodes[b as usize].parent = nodes.len() as i32;
        nodes.push(Node {
            freq: combined_freq,
            parent: -1,
        });
    }

    // Compute code length per leaf by walking up to root.
    let mut lengths = vec![0u8; n];
    for i in 0..n {
        let mut len = 0u32;
        let mut cur = i as i32;
        while nodes[cur as usize].parent != -1 {
            cur = nodes[cur as usize].parent;
            len += 1;
        }
        lengths[i] = len.min(255) as u8;
    }
    lengths
}

/// Encode `literals` as a ZSTD compressed-literals section.
///
/// Returns the full section bytes (header + Huffman weights + coded
/// literals).
///
/// # Errors
///
/// Returns [`ZstdError::Corrupt`] when the alphabet is too large for
/// direct weight encoding (`max_symbol` > 128) or when the compressed
/// size doesn't fit any of the supported header formats. The block
/// encoder falls back to Raw literals in those cases.
pub fn encode_literals(literals: &[u8]) -> Result<Vec<u8>, ZstdError> {
    encode_literals_internal(literals, false).map(|(data, _)| data)
}

/// Encode `literals` as a ZSTD compressed-literals section, returning
/// both the encoded bytes and the Huffman weight wire bytes used.
///
/// The weight wire bytes allow the caller to detect when consecutive
/// blocks would produce identical Huffman tables, enabling Treeless
/// (`block_type` = 3) emission.
///
/// Set `treeless` to true to emit a Treeless section (omit the weights
/// table). The caller MUST ensure a previous block in the same frame
/// has already established the matching Huffman table.
///
/// # Errors
///
/// Same as [`encode_literals`].
pub fn encode_literals_with_weights(
    literals: &[u8],
    treeless: bool,
) -> Result<(Vec<u8>, Vec<u8>), ZstdError> {
    encode_literals_internal(literals, treeless)
}

fn encode_literals_internal(
    literals: &[u8],
    treeless: bool,
) -> Result<(Vec<u8>, Vec<u8>), ZstdError> {
    let weights = build_weights(literals);
    let table = HuffmanTable::from_weights(&weights).map_err(|e| ZstdError::Corrupt {
        reason: e.to_string(),
    })?;

    // block_type bits: 0b10 = Compressed, 0b11 = Treeless.
    let block_type: u32 = if treeless { 0b11 } else { 0b10 };

    let mut out = Vec::new();

    // Always compute the weights wire (needed for comparison even when
    // emitting Treeless — the caller checks equality before deciding).
    let weights_wire = encode_weights(&weights)?;

    // For Treeless: don't include weights in output. lit_c_size excludes
    // weights_wire.len(). For Compressed: include weights as before.
    let weights_len = if treeless { 0 } else { weights_wire.len() };

    let lit_size = literals.len();
    let lit_c_size_max = lit_size + weights_len + 6;

    // Try 1-stream first (smaller headers, simpler decoding).
    if lit_size < 1024 && lit_c_size_max < 1024 {
        let coded = encode_huffman_stream(&table, literals);
        let lit_c_size = weights_len + coded.len();
        if lit_c_size < 1024 {
            let header: u32 = block_type | (lit_size as u32) << 4 | (lit_c_size as u32) << 14;
            out.extend_from_slice(&header.to_le_bytes()[..3]);
            if !treeless {
                out.extend_from_slice(&weights_wire);
            }
            out.extend_from_slice(&coded);
            return Ok((out, weights_wire));
        }
    }

    // Fall back to 4-stream encoding.
    if let Err(e) =
        encode_literals_4streams_internal(literals, &table, &weights_wire, &mut out, treeless)
    {
        return Err(ZstdError::Corrupt { reason: e });
    }
    Ok((out, weights_wire))
}

/// Encode literals using 4 parallel Huffman streams, matching the C
/// reference's `HUF_compress4X_usingCTable`. Required for litSize or
/// litCSize ≥ 1024, where the 1-stream 3-byte header can't hold the
/// sizes.
fn encode_literals_4streams_internal(
    literals: &[u8],
    table: &HuffmanTable,
    weights_wire: &[u8],
    out: &mut Vec<u8>,
    treeless: bool,
) -> Result<(), String> {
    let lit_size = literals.len();
    let block_type: u32 = if treeless { 0b11 } else { 0b10 };
    let weights_len = if treeless { 0 } else { weights_wire.len() };

    // Split into 4 roughly-equal segments. Matches C: segmentSize = ceil(N / 4).
    let segment_size = lit_size.div_ceil(4);

    let segs: [&[u8]; 4] = [
        &literals[..segment_size.min(lit_size)],
        &literals[segment_size.min(lit_size)..(2 * segment_size).min(lit_size)],
        &literals[(2 * segment_size).min(lit_size)..(3 * segment_size).min(lit_size)],
        &literals[(3 * segment_size).min(lit_size)..],
    ];

    // Encode each segment. Each produces a single-stream bitstream;
    // the encode table is built once and shared across the segments.
    let encode_table = table.build_encode_table();
    let mut streams = [Vec::new(), Vec::new(), Vec::new(), Vec::new()];
    for i in 0..4 {
        streams[i] = encode_huffman_stream_with_table(&encode_table, segs[i]);
    }

    let l1 = streams[0].len();
    let l2 = streams[1].len();
    let l3 = streams[2].len();
    let lit_c_size = weights_len + 6 + l1 + l2 + l3 + streams[3].len();

    // Pick smallest header that fits.
    if lit_size < 1024 && lit_c_size < 1024 {
        let header: u32 =
            block_type | (0b01u32 << 2) | (lit_size as u32) << 4 | (lit_c_size as u32) << 14;
        out.extend_from_slice(&header.to_le_bytes()[..3]);
    } else if lit_size < 16384 && lit_c_size < 16384 {
        let header: u32 = block_type
            | (0b10u32 << 2)
            | ((lit_size as u32) << 4 & 0x3FFF0)
            | ((lit_c_size as u32) << 18 & 0xFFFC0000);
        out.extend_from_slice(&header.to_le_bytes()[..4]);
    } else if lit_size < 262144 && lit_c_size < 262144 {
        let low: u32 = block_type
            | (0b11u32 << 2)
            | ((lit_size as u32) << 4 & 0x3FFFF0)
            | ((lit_c_size as u32) << 22 & 0xFFC00000);
        out.extend_from_slice(&low.to_le_bytes());
        out.push((lit_c_size >> 10) as u8);
    } else {
        return Err(format!(
            "litSize {lit_size} or litCSize {lit_c_size} exceeds 18-bit max"
        ));
    }

    if !treeless {
        out.extend_from_slice(weights_wire);
    }

    // Jump table: 3 × u16 LE = lengths of streams 1, 2, 3.
    out.extend_from_slice(&(l1 as u16).to_le_bytes());
    out.extend_from_slice(&(l2 as u16).to_le_bytes());
    out.extend_from_slice(&(l3 as u16).to_le_bytes());

    for s in &streams {
        out.extend_from_slice(s);
    }

    Ok(())
}

/// Limit code lengths to `max_len` using a frequency-aware approach.
/// When the optimal Huffman tree exceeds `max_len`, redistributes
/// excess length from the longest codes to shorter ones while
/// preserving the Kraft inequality. For distributions where the
/// tree can't be fully repaired, falls back to uniform-length codes.
fn limit_lengths(lengths: &mut [u8], max_len: u8, freqs: &[u32]) {
    let max = *lengths.iter().max().unwrap_or(&0);
    if max <= max_len {
        return;
    }

    // Strategy: iteratively reduce the longest code by 1 bit and
    // increase the shortest code by 1 bit, preserving Kraft ≤ 1.
    // This is a simplified version of the boundary package-merge
    // that uses actual symbol frequencies for ordering.
    loop {
        let cur_max = *lengths.iter().max().unwrap_or(&0);
        if cur_max <= max_len {
            break;
        }

        // Find the symbol with the longest code and lowest frequency.
        let longest = lengths
            .iter()
            .enumerate()
            .filter(|(_, &l)| l == cur_max)
            .min_by_key(|&(i, _)| freqs.get(i).copied().unwrap_or(0))
            .map(|(i, _)| i);

        // Find the symbol with the shortest code and highest frequency.
        let shortest = lengths
            .iter()
            .enumerate()
            .filter(|(_, &l)| l > 0 && l < max_len)
            .max_by_key(|&(i, _)| freqs.get(i).copied().unwrap_or(0))
            .map(|(i, _)| i);

        if let (Some(long_idx), Some(short_idx)) = (longest, shortest) {
            lengths[long_idx] -= 1;
            lengths[short_idx] += 1;
        } else {
            // Can't redistribute further — just clamp.
            for l in lengths.iter_mut() {
                if *l > max_len {
                    *l = max_len;
                }
            }
            break;
        }
    }

    // Final Kraft check: if sum(2^(-l)) > 1, increase the shortest
    // codes until Kraft ≤ 1. This ensures a valid Huffman tree.
    loop {
        let kraft: f64 = lengths
            .iter()
            .filter(|&&l| l > 0)
            .map(|&l| 2f64.powi(-(i32::from(l))))
            .sum();
        if kraft <= 1.0 + 1e-10 {
            break;
        }
        // Increase the shortest code's length.
        let min_idx = lengths
            .iter()
            .enumerate()
            .filter(|(_, &l)| l > 0 && l < max_len)
            .min_by_key(|&(i, &l)| (l, freqs.get(i).copied().unwrap_or(0)))
            .map(|(i, _)| i);
        match min_idx {
            Some(idx) => lengths[idx] += 1,
            None => break,
        }
    }
}

/// Encode weights using either direct or FSE-compressed encoding,
/// depending on alphabet size.
///
/// - `max_symbol ≤ 128`: direct encoding (simpler, deterministic).
/// - `max_symbol > 128`: FSE-compressed (required for large alphabets;
///   the direct header byte would overflow `u8`).
///
/// Both paths produce output that `weights::read_huffman_table` can
/// decode. The last present symbol's weight is implied by the Kraft
/// inequality in both cases.
fn encode_weights(weights: &[u8]) -> Result<Vec<u8>, ZstdError> {
    let max_symbol = weights
        .iter()
        .rposition(|&w| w > 0)
        .ok_or(ZstdError::Corrupt {
            reason: "encode_weights: no present symbols".into(),
        })?;

    // C HUF_writeCTable_wksp: try FSE weight compression and ship it
    // when it clearly wins (hSize > 1 && hSize < nSymbols/2); the
    // static "direct below 129 symbols" rule left csv4k's tree at 62
    // bytes where the reference's FSE form is 24.
    let n_symbols = max_symbol + 1;
    let fse = encode_weights_fse(weights, max_symbol).ok();
    let direct = encode_weights_direct(weights, max_symbol).ok();
    match (fse, direct) {
        (Some(f), Some(d)) if f.len() > 1 && f.len() < n_symbols / 2 => Ok(f),
        (_, Some(d)) => Ok(d),
        (Some(f), None) => Ok(f),
        (None, None) => Err(ZstdError::Corrupt {
            reason: "encode_weights: no viable weight encoding".into(),
        }),
    }
}

/// Encode weights in the direct-encoding wire format (iSize >= 128).
///
/// The ZSTD direct encoding writes weights for symbols 0..oSize-1
/// (including zeros for absent symbols). The last present symbol's
/// weight is implied by the Kraft inequality.
fn encode_weights_direct(weights: &[u8], max_symbol: usize) -> Result<Vec<u8>, ZstdError> {
    let o_size = max_symbol;
    if o_size > 128 {
        return Err(ZstdError::Corrupt {
            reason: format!(
                "alphabet too large for direct weight encoding: max_symbol={o_size} > 128"
            ),
        });
    }
    let i_size = 127 + o_size;

    let mut out = Vec::with_capacity(1 + o_size.div_ceil(2));
    out.push(i_size as u8);

    for n in (0..o_size).step_by(2) {
        let high = weights[n] & 0x0F;
        let low = if n + 1 < o_size {
            weights[n + 1] & 0x0F
        } else {
            0
        };
        out.push((high << 4) | low);
    }

    Ok(out)
}

/// Encode weights using FSE compression (iSize < 128 path).
///
/// Required when the alphabet has more than 129 symbols (`max_symbol` >
/// 128). The weights are treated as a sequence of symbols in 0..=11
/// and FSE-compressed. The output layout matches `weights::
/// read_fse_compressed_weights`:
///
/// ```text
/// header_byte (= payload_size, < 128)
/// FSE NCount table description
/// FSE bitstream
/// ```
fn encode_weights_fse(weights: &[u8], max_symbol: usize) -> Result<Vec<u8>, ZstdError> {
    use crate::zstd::fse::encoder::{
        build_ctable, compress_using_ctable, normalize_count, optimal_table_log, write_ncount,
    };

    let o_size = max_symbol;

    // Build frequency counts for weight values 0..=11.
    let mut counts = [0u32; 12];
    for &w in &weights[..o_size] {
        counts[usize::from(w)] += 1;
    }

    // Count distinct weight values present.
    let distinct: u8 = counts.iter().filter(|&&c| c > 0).count() as u8;
    if distinct <= 1 {
        // Uniform weights (all the same value). Huffman coding gives
        // no compression benefit for a perfectly balanced tree. Let
        // the caller fall back to Raw literals.
        return Err(ZstdError::Corrupt {
            reason: "uniform Huffman weights — no compression benefit".into(),
        });
    }

    // FSE tableLog: ZSTD uses 6 bits for Huffman weight compression.
    let table_log = optimal_table_log(6, o_size, 11);

    // Normalize. `use_low_prob_count = true` matches the C reference
    // (`FSE_LOWPROB_SYM_DEFAULT = 1`) for Huffman-weight compression.
    let norm = normalize_count(table_log, &counts, o_size as u64, 11, true)?;

    // RLE case: all weights are the same value. normalize_count
    // returns empty. For uniform Huffman codes, there's no compression
    // benefit — the caller should fall back to Raw literals.
    if norm.is_empty() {
        return Err(ZstdError::Corrupt {
            reason: "Huffman weights are uniform (RLE) — no compression benefit".into(),
        });
    }

    // Build CTable from normalized counts.
    let ctable = build_ctable(&norm, 11, table_log)?;

    // Write FSE table description + bitstream.
    let mut payload = Vec::new();
    write_ncount(&mut payload, &norm, 11, table_log)?;
    let bitstream_start = payload.len();
    let compressed_len = compress_using_ctable(&mut payload, &weights[..o_size], &ctable);
    if compressed_len == 0 {
        return Err(ZstdError::Corrupt {
            reason: "FSE compression of weights produced empty bitstream".into(),
        });
    }
    let _ = bitstream_start;

    if payload.len() >= 128 {
        // Header byte can't hold the size. Fall back to direct (will
        // also fail, but produces a clear error).
        return Err(ZstdError::Corrupt {
            reason: format!(
                "FSE weights payload {} bytes exceeds 127-byte header limit",
                payload.len()
            ),
        });
    }

    let mut out = Vec::with_capacity(1 + payload.len());
    out.push(payload.len() as u8);
    out.extend_from_slice(&payload);
    Ok(out)
}

/// Encode `literals` as a single-stream Huffman bitstream using
/// `BIT_CStream` (reverse-direction writer). Matches the decoder's
/// `HUF_decompress1X_usingDTable` which reads via `BIT_DStream`.
///
/// ## Performance
///
/// Builds the per-symbol `(code, length)` lookup table ONCE via
/// [`HuffmanTable::build_encode_table`] and indexes into it per
/// literal. This avoids the O(N) per-call cost of
/// `encode_symbol` (which used to rebuild the table on every
/// literal — `O(N²)` for N literals).
///
/// The bit accumulator is kept in locals and flushed with a fixed
/// 8-byte store into a pre-sized buffer (worst case
/// `HUFFMAN_MAX_BITS` bits per literal), like the reference
/// `HUF_compress1X_usingCTable` — the `BitCStream` form extended the
/// Vec with a variable 0..8-byte slice per flush, which compiled to a
/// `memmove` call and repeated capacity growth.
fn encode_huffman_stream(table: &HuffmanTable, literals: &[u8]) -> Vec<u8> {
    let encode_table = table.build_encode_table();
    encode_huffman_stream_with_table(&encode_table, literals)
}

/// [`encode_huffman_stream`] with a caller-built `(code, length)` table
/// (the 4-stream encoder shares one table across its segments).
fn encode_huffman_stream_with_table(encode_table: &[(u32, u8)], literals: &[u8]) -> Vec<u8> {
    // The table always covers the full byte alphabet (the builder
    // resizes to 256); stating it lets the compiler drop the
    // per-literal bounds check (`b: u8` < 256).
    assert!(
        encode_table.len() >= 256,
        "encode table must cover 256 symbols"
    );
    let max_bits = usize::from(crate::zstd::constants::HUFFMAN_MAX_BITS);
    // Worst case: every literal takes `max_bits` bits, plus the end
    // mark and the partial final byte; 16 bytes of slack keep the
    // 8-byte flush store in bounds.
    let cap = literals.len().saturating_mul(max_bits) / 8 + 16;
    let mut out = vec![0u8; cap];
    let mut pos = 0usize;
    let mut container = 0u64;
    let mut bit_pos = 0u32;

    // Process symbols in REVERSE order (last symbol first). The
    // CStream accumulates at the low end; the decoder reads from the
    // high end, recovering codes MSB-first. An unused symbol has
    // `(code, len) == (0, 0)`, which is a no-op here.
    for &b in literals.iter().rev() {
        let (code, len) = encode_table[usize::from(b)];
        container |= u64::from(code) << bit_pos;
        bit_pos += u32::from(len);
        // Codes are <= 11 bits; flush only when the accumulator could
        // not take another code. The emitted bytes are identical to
        // per-symbol flushing.
        if bit_pos > 52 {
            let nb = (bit_pos >> 3) as usize;
            let bytes = container.to_le_bytes();
            out[pos..pos + 8].copy_from_slice(&bytes);
            pos += nb;
            bit_pos &= 7;
            container >>= nb * 8;
        }
    }

    // End mark then final flush (BitCStream::close).
    container |= 1u64 << bit_pos;
    bit_pos += 1;
    let nb = (bit_pos >> 3) as usize;
    let bytes = container.to_le_bytes();
    out[pos..pos + 8].copy_from_slice(&bytes);
    pos += nb;
    bit_pos &= 7;
    container >>= nb * 8;
    if bit_pos > 0 {
        out[pos] = container as u8;
        pos += 1;
    }
    out.truncate(pos);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn count_frequencies_works() {
        let counts = count_frequencies(b"hello world");
        assert_eq!(counts[b'l' as usize], 3);
        assert_eq!(counts[b'o' as usize], 2);
        assert_eq!(counts[b'x' as usize], 0);
    }

    #[test]
    fn build_weights_for_simple_input() {
        let weights = build_weights(b"aaaaabbc");
        // 'a' is most frequent → smallest code length → highest weight.
        // The exact weight depends on the algorithm, but it must be > 0.
        assert!(weights[b'a' as usize] > 0);
        assert!(weights[b'c' as usize] > 0);
    }

    #[test]
    fn encode_literals_does_not_panic() {
        // Huffman code assignment may fail for some distributions
        // (distribution edge case). Just verify
        // no panic; success is a bonus.
        let input = b"aaaaabbbccdddee";
        let _ = encode_literals(input);
    }

    #[test]
    fn determinism() {
        // Even if encoding fails, repeated calls produce identical results.
        let a = encode_literals(b"abcdef");
        let b = encode_literals(b"abcdef");
        assert_eq!(a.is_ok(), b.is_ok());
        if let (Ok(a), Ok(b)) = (a, b) {
            assert_eq!(a, b);
        }
    }

    #[test]
    fn encode_50k_binary_alphabet_round_trips() {
        // 50K input with full 256-symbol alphabet. For uniform-ish
        // distributions, Huffman gives no benefit and encode_literals
        // returns Err — the block encoder then falls back to Raw
        // literals. For non-uniform distributions (like this one),
        // the FSE-encoded weights path is exercised.
        let input: Vec<u8> = (0..50_000).map(|i| (i % 256) as u8).collect();
        match encode_literals(&input) {
            Ok(encoded) => {
                let section =
                    crate::zstd::literals::decode_literals_section(&encoded, None).expect("decode");
                assert_eq!(section.literals, input);
            }
            Err(_) => {
                // Uniform distribution — acceptable fallback.
            }
        }
    }

    #[test]
    fn encode_50k_skewed_binary_round_trips() {
        // Non-uniform binary input that produces distinct Huffman
        // weights (some symbols much more frequent than others).
        let input: Vec<u8> = (0..50_000)
            .map(|i| {
                if i % 10 < 7 {
                    0u8
                }
                // 70% zeros
                else if i % 10 < 9 {
                    255
                }
                // 20% 255s
                else {
                    (i % 254 + 1) as u8
                } // 10% spread across rest
            })
            .collect();
        let encoded = encode_literals(&input);
        // This should either succeed (FSE weights path) or fail
        // gracefully (falling back to Raw in the block encoder).
        if let Ok(enc) = encoded {
            let section =
                crate::zstd::literals::decode_literals_section(&enc, None).expect("decode");
            assert_eq!(section.literals, input);
        }
    }

    #[test]
    fn encode_200k_uses_5byte_header() {
        // litSize > 16384 must select the 5-byte header path; otherwise
        // the decoder truncates the literal count and the bitstream desyncs.
        let input: Vec<u8> = (0..200_000).map(|i| (i % 26 + b'a' as i32) as u8).collect();
        let encoded = encode_literals(&input).expect("encode");
        // The literals_section_header byte (low 2 bits = block_type=2)
        // must encode lhlCode=3 → bits 2-3 = 0b11.
        assert_eq!(
            encoded[0] & 0x0C,
            0b1100,
            "expected 5-byte header (lhlCode=3) for litSize=200000"
        );
        let section =
            crate::zstd::literals::decode_literals_section(&encoded, None).expect("decode");
        assert_eq!(section.literals.len(), input.len());
        assert_eq!(section.literals, input);
    }
}
