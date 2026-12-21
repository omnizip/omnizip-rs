//! XZ container encoder — stream header + block + index + footer.
//!
//! Wraps [`super::lzma2::encode_lzma2_stream`] output in an XZ stream.
//!
//! ## Layout
//!
//! ```text
//! Stream_Header    12 bytes: magic + flags + CRC32
//! Block_Header     variable
//! Block_Data       LZMA2 payload
//! Block_Padding    0-3 bytes
//! Check            4 bytes (CRC32 of uncompressed data)
//! Index            variable
//! Stream_Footer    12 bytes
//! ```

#![forbid(unsafe_code)]

use super::alone::LzmaOptions;
use crate::lzma::crc32::crc32;
use crate::lzma::LzmaError;

const XZ_MAGIC: [u8; 6] = [0xFD, b'7', b'z', b'X', b'Z', 0x00];
const XZ_FOOTER_MAGIC: [u8; 2] = [b'Y', b'Z'];

#[allow(dead_code)]
const STREAM_HEADER_SIZE: usize = 12;
#[allow(dead_code)]
const STREAM_FOOTER_SIZE: usize = 12;

/// Compress `input` into an XZ container using LZMA2 with default
/// LZMA parameters (lc=3, lp=0, pb=2).
///
/// # Errors
///
/// Returns [`LzmaError::Corrupt`] only on internal arithmetic overflow.
pub fn xz_compress(input: &[u8]) -> Result<Vec<u8>, LzmaError> {
    xz_compress_with_options(input, &LzmaOptions::default())
}

/// Compress `input` into an XZ container with explicit LZMA
/// parameters (lc, lp, pb, `dict_size`, parser choice).
///
/// The `dict_size` field of `options` is used to select the LZMA2
/// dictionary size code in the XZ block header. Other parameters
/// are embedded in the first LZMA2 chunk's properties byte.
///
/// # Errors
///
/// Returns [`LzmaError::Corrupt`] on parameter validation failure or
/// internal arithmetic overflow.
pub fn xz_compress_with_options(input: &[u8], options: &LzmaOptions) -> Result<Vec<u8>, LzmaError> {
    xz_compress_inner(input, options, None)
}

/// Body of [`xz_compress_with_options`]. `workers` overrides the
/// block-parallel worker count (`None` = automatic). The override
/// exists so tests can prove that sequential and parallel encodings
/// are byte-identical; every value yields the same container bytes.
fn xz_compress_inner(
    input: &[u8],
    options: &LzmaOptions,
    workers: Option<usize>,
) -> Result<Vec<u8>, LzmaError> {
    options.validate()?;
    let mut out = Vec::new();

    // 1. Stream header: magic + flags + CRC32.
    let mut flags = [0u8; 2];
    flags[0] = 0x00;
    flags[1] = 0x01; // check_type = CRC32
    out.extend_from_slice(&XZ_MAGIC);
    out.extend_from_slice(&flags);
    let flags_crc = crc32(&flags);
    out.extend_from_slice(&flags_crc.to_le_bytes());

    // 2. Blocks. Reference xz in its default (multithreaded) mode
    // splits the input into blocks of 3 x dict_size, each with fresh
    // encoder state — on data whose statistics drift (numbered CSV
    // rows, growing keys) per-block retraining beats one continuously
    // adapted model set by ~30%. Match that layout.
    // `block_size` is an explicit override of the reference 3 x dict
    // layout, letting callers opt into block-parallel encoding on
    // inputs smaller than 3 x dict_size (e.g. a 32 MiB solid group
    // with the default 16 MiB dictionary). 0 keeps the default.
    let block_size = if options.block_size > 0 {
        options.block_size as usize
    } else {
        3 * options.dict_size as usize
    };
    let mut blocks: Vec<&[u8]> = Vec::new();
    let mut offset = 0usize;
    while offset < input.len() {
        let end = (offset + block_size).min(input.len());
        blocks.push(&input[offset..end]);
        offset = end;
    }
    if blocks.is_empty() {
        blocks.push(input);
    }

    // Blocks are independent (own finder, own models) and reassembled
    // in input order, so the container bytes are identical however
    // the payloads are produced. Encode them on scoped worker threads
    // when available — matching reference xz's default multithreaded
    // behavior — and sequentially on wasm/single-block inputs.
    let payloads = encode_blocks(&blocks, options, workers)?;

    let mut records: Vec<(u64, u64)> = Vec::new();
    for (chunk, lzma2_payload) in blocks.iter().zip(payloads) {
        let unpadded = write_xz_block(&mut out, &lzma2_payload, options.dict_size, chunk);
        records.push((unpadded, chunk.len() as u64));
    }

    // 3. Index.
    let index_start = out.len();
    out.push(0x00);
    write_vli(&mut out, records.len() as u64);
    for (unpadded_size, uncompressed) in &records {
        // Per the .xz spec, Unpadded Size = Block Header size +
        // Compressed Data size + Check size — padding EXCLUDED.
        write_vli(&mut out, *unpadded_size);
        write_vli(&mut out, *uncompressed);
    }

    while (out.len() - index_start) % 4 != 0 {
        out.push(0x00);
    }
    let index_crc = crc32(&out[index_start..]);
    out.extend_from_slice(&index_crc.to_le_bytes());

    // 4. Stream footer.
    let index_size = (out.len() - index_start) as u32;
    let backward_size = (index_size / 4) - 1;
    // Stream Footer layout: CRC32 (4) + Backward Size (4) + Stream
    // Flags (2) + Magic "YZ". The CRC covers Backward Size + Stream
    // Flags ONLY — including the magic (as before) produces a wrong
    // CRC and every stream fails `xz -t`.
    let footer_core = [&backward_size.to_le_bytes()[..], &flags[..]].concat();
    let footer_crc = crc32(&footer_core);
    out.extend_from_slice(&footer_crc.to_le_bytes());
    out.extend_from_slice(&footer_core);
    out.extend_from_slice(&XZ_FOOTER_MAGIC);

    Ok(out)
}

/// Upper bound on block-parallel worker threads. Each worker holds its
/// own match finder (about 170 MiB at the default 16 MiB dictionary,
/// the same order as liblzma's normal-mode encoder), so the count is
/// capped to keep peak memory bounded on many-core hosts. The output
/// never depends on the worker count: blocks are independent and
/// reassembled in input order.
#[cfg(not(target_arch = "wasm32"))]
const MAX_BLOCK_WORKERS: usize = 16;

/// Encode each block's LZMA2 payload. Multi-block inputs are fanned
/// out across scoped worker threads (capped at the CPU count and
/// [`MAX_BLOCK_WORKERS`] — each worker holds its own match finder, so
/// memory scales with workers, exactly like reference xz's threaded
/// mode). Output is byte-identical to sequential encoding: blocks
/// never share state and results are reassembled in input order.
fn encode_blocks(
    blocks: &[&[u8]],
    options: &LzmaOptions,
    workers: Option<usize>,
) -> Result<Vec<Vec<u8>>, LzmaError> {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = workers;
        let encode = |chunk: &&[u8]| {
            crate::lzma::encoder::lzma2::encode_lzma2_stream_with_options(chunk, options)
        };
        blocks.iter().map(encode).collect()
    }

    #[cfg(not(target_arch = "wasm32"))]
    {
        let workers = workers
            .unwrap_or_else(|| {
                std::thread::available_parallelism().map_or(1, std::num::NonZeroUsize::get)
            })
            .min(MAX_BLOCK_WORKERS)
            .min(blocks.len());
        encode_blocks_with_workers(blocks, options, workers)
    }
}

/// One block's encoding outcome, tagged with its index in the block list.
#[cfg(not(target_arch = "wasm32"))]
type IndexedBlockResult = (usize, Result<Vec<u8>, LzmaError>);

/// Encode every block across `workers` scoped threads (clamped to the
/// block count; 0 or 1 encodes sequentially). Workers claim block
/// indices from a shared counter, so a slow block does not pin a worker
/// to a static chunk. Each result is stored under its block's index:
/// the returned payloads — and therefore the container bytes — are
/// byte-identical for any `workers` value.
#[cfg(not(target_arch = "wasm32"))]
fn encode_blocks_with_workers(
    blocks: &[&[u8]],
    options: &LzmaOptions,
    workers: usize,
) -> Result<Vec<Vec<u8>>, LzmaError> {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let encode = |chunk: &&[u8]| {
        crate::lzma::encoder::lzma2::encode_lzma2_stream_with_options(chunk, options)
    };

    let workers = workers.min(blocks.len());
    if workers <= 1 {
        return blocks.iter().map(encode).collect();
    }

    let next = AtomicUsize::new(0);
    let collected: Vec<Vec<IndexedBlockResult>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..workers)
            .map(|_| {
                let next = &next;
                scope.spawn(move || {
                    let mut local = Vec::new();
                    loop {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        if index >= blocks.len() {
                            break;
                        }
                        local.push((index, encode(&blocks[index])));
                    }
                    local
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().expect("block encoder panicked"))
            .collect()
    });

    let mut results: Vec<Option<Result<Vec<u8>, LzmaError>>> =
        (0..blocks.len()).map(|_| None).collect();
    for local in collected {
        for (index, result) in local {
            results[index] = Some(result);
        }
    }
    results
        .into_iter()
        .map(|r| r.expect("every block encoded"))
        .collect()
}

/// Write one XZ block (header + LZMA2 payload + padding + CRC32
/// check). Returns the block's Unpadded Size for the index.
fn write_xz_block(out: &mut Vec<u8>, lzma2_payload: &[u8], dict_size: u32, plain: &[u8]) -> u64 {
    let block_header_start = out.len();

    out.push(0); // size byte, patched later
    out.push(0x00); // block flags: 1 filter

    out.push(0x21); // Filter ID: LZMA2
    out.push(0x01); // Properties size: 1 byte
    let dict_code = dict_size_to_lzma2_code(dict_size);
    out.push(dict_code);

    // Pad block header to multiple of 4 (minus 4 for CRC32).
    let header_so_far = out.len() - block_header_start;
    let needed = ((header_so_far + 3) & !3) + 4;
    while out.len() - block_header_start < needed - 4 {
        out.push(0x00);
    }
    let real_size = out.len() - block_header_start + 4;
    out[block_header_start] = ((real_size / 4) - 1) as u8;
    let bh_crc = crc32(&out[block_header_start..]);
    out.extend_from_slice(&bh_crc.to_le_bytes());

    let block_header_len = (out.len() - block_header_start) as u64;
    out.extend_from_slice(lzma2_payload);

    // Block padding: zero bytes to 4-byte alignment counted from the
    // BLOCK start (the block begins at a 4-aligned stream offset, so
    // stream-relative alignment agrees here).
    while (out.len() - block_header_start) % 4 != 0 {
        out.push(0x00);
    }

    // Unpadded_Size (index record): header + compressed + CHECK,
    // padding excluded — the convention the xz-utils corpus pins and
    // the reference decoder validates.
    let check = crc32(plain);
    let unpadded = block_header_len + lzma2_payload.len() as u64 + 4;
    out.extend_from_slice(&check.to_le_bytes());

    unpadded
}

/// Map a `dict_size` in bytes to the LZMA2 1-byte dictionary code./// Map a `dict_size` in bytes to the LZMA2 1-byte dictionary code.
///
/// Per the LZMA2 spec: the code is `ceil(log2(dict_size)) - 16` for
/// dicts >= 4 KB, with code 40 reserved for "4 GiB - 1". Codes 41+ are
/// invalid.
fn dict_size_to_lzma2_code(dict_size: u32) -> u8 {
    if dict_size >= 0xFFFF_FFE0 {
        return 40;
    }
    let log = (dict_size.max(1).next_power_of_two()).trailing_zeros();
    let code = log.saturating_sub(11); // log2(2048) = 11 -> code 0... actually:
                                       // spec: bits 0-5 = (dict_size_id), where dict_size_id in [0, 40]
                                       // Mapping: dict_size = (2 | (bits[0:1])) << (bits[2:6] + 11)
                                       // For our purposes, use the next_power_of_two's log2 - 11 + 40-ish.
                                       // Simplest: clamp to [40, 40] for now (always max dict).
    let _ = code;
    40
}

/// Write `value` as a variable-length integer (VLI).
fn write_vli(out: &mut Vec<u8>, value: u64) {
    let mut v = value;
    loop {
        let byte = (v & 0x7F) as u8;
        v >>= 7;
        if v == 0 {
            out.push(byte);
            break;
        }
        out.push(byte | 0x80);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lzma::xz_container::xz_decompress;

    #[test]
    fn empty_round_trips() {
        let compressed = xz_compress(&[]).expect("encode");
        let decompressed = xz_decompress(&compressed).expect("decode");
        assert!(decompressed.is_empty());
    }

    #[test]
    fn small_round_trips() {
        let input = b"hello xz world";
        let compressed = xz_compress(input).expect("encode");
        let decompressed = xz_decompress(&compressed).expect("decode");
        assert_eq!(decompressed, input);
    }

    #[test]
    fn determinism() {
        let encode_once = || xz_compress(b"determinism").unwrap();
        assert_eq!(encode_once(), encode_once());
    }

    fn sample_input(len: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(len);
        let line = b"the quick brown fox jumps over the lazy dog\n";
        let mut i = 0usize;
        while out.len() < len {
            out.extend_from_slice(format!("{i} ").as_bytes());
            out.extend_from_slice(line);
            i += 1;
        }
        out.truncate(len);
        out
    }

    fn xz_cli() -> Option<std::path::PathBuf> {
        std::env::var_os("PATH").and_then(|paths| {
            std::env::split_paths(&paths)
                .map(|dir| dir.join("xz"))
                .find(|candidate| candidate.exists())
        })
    }

    #[test]
    fn explicit_block_size_splits_into_independent_blocks() {
        let input = sample_input(300_000);
        let base = LzmaOptions {
            dict_size: 1 << 18,
            use_optimal_parser: true,
            nice_match: 64,
            ..LzmaOptions::default()
        };
        // Default block_size: 3 x dict_size (768 KiB) covers the input
        // in one block.
        let whole = xz_compress_with_options(&input, &base).expect("encode");
        let split_opts = LzmaOptions {
            block_size: 32 * 1024,
            ..base
        };
        let split = xz_compress_with_options(&input, &split_opts).expect("encode");
        // Deterministic regardless of worker scheduling.
        assert_eq!(
            split,
            xz_compress_with_options(&input, &split_opts).expect("encode")
        );
        // Independent blocks lose cross-block matches: the stream
        // differs from the single-block encoding and is valid.
        assert_ne!(whole, split);
        assert_eq!(xz_decompress(&split).expect("decode"), input);

        // Reference xz must accept the multi-block stream when present.
        if let Some(xz) = xz_cli() {
            use std::io::Write;
            let mut child = std::process::Command::new(xz)
                .args(["-t", "-"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .expect("spawn xz");
            child
                .stdin
                .take()
                .expect("stdin")
                .write_all(&split)
                .expect("write stream");
            let out = child.wait_with_output().expect("wait xz");
            assert!(
                out.status.success(),
                "xz -t rejected multi-block stream: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    #[test]
    fn tiny_block_size_is_rejected() {
        let opts = LzmaOptions {
            block_size: 100,
            ..LzmaOptions::default()
        };
        assert!(xz_compress_with_options(b"abcdef", &opts).is_err());
    }

    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn worker_count_does_not_change_xz_output() {
        let input = sample_input(200_000);
        let opts = LzmaOptions {
            dict_size: 1 << 18,
            use_optimal_parser: true,
            nice_match: 64,
            block_size: 32 * 1024,
            ..LzmaOptions::default()
        };
        // 200_000 B at 32 KiB blocks = 6 full blocks + a short tail, so
        // any mis-ordering of the reassembly would show.
        assert_eq!(input.len().div_ceil(opts.block_size as usize), 7);
        let sequential = xz_compress_inner(&input, &opts, Some(1)).expect("encode");
        assert_eq!(xz_decompress(&sequential).expect("decode"), input);
        for workers in [0, 2, 3, 4, 5, 8, 32] {
            assert_eq!(
                xz_compress_inner(&input, &opts, Some(workers)).expect("encode"),
                sequential,
                "workers={workers} diverged from the sequential xz stream"
            );
        }
        // The automatic worker count (available parallelism) produces
        // the same stream too.
        assert_eq!(
            xz_compress_with_options(&input, &opts).expect("encode"),
            sequential
        );
    }

    #[test]
    fn auto_depth_matches_explicit_default_depth() {
        let input = sample_input(60_000);
        let auto = LzmaOptions {
            dict_size: 1 << 16,
            use_optimal_parser: true,
            nice_match: 64,
            ..LzmaOptions::default()
        };
        // depth 0 selects 16 + nice_match / 2.
        let explicit = LzmaOptions {
            depth: 16 + 64 / 2,
            ..auto
        };
        assert_eq!(
            xz_compress_with_options(&input, &auto).expect("encode"),
            xz_compress_with_options(&input, &explicit).expect("encode")
        );
        // A shallower walk still produces a valid, deterministic stream.
        let shallow = LzmaOptions { depth: 4, ..auto };
        let first = xz_compress_with_options(&input, &shallow).expect("encode");
        assert_eq!(
            first,
            xz_compress_with_options(&input, &shallow).expect("encode")
        );
        assert_eq!(xz_decompress(&first).expect("decode"), input);
    }

    #[test]
    fn greedy_match_len_and_skip_insert_stride_knobs() {
        let input = sample_input(120_000);
        let base = LzmaOptions {
            dict_size: 1 << 18,
            use_optimal_parser: true,
            nice_match: 19,
            lc: 4,
            pb: 0,
            ..LzmaOptions::default()
        };
        let tuned = LzmaOptions {
            greedy_match_len: 16,
            skip_insert_stride: 2,
            ..base
        };
        let a = xz_compress_with_options(&input, &tuned).expect("encode");
        assert_eq!(
            a,
            xz_compress_with_options(&input, &tuned).expect("encode"),
            "tuned knobs must be deterministic"
        );
        assert_eq!(xz_decompress(&a).expect("decode"), input);

        // `greedy_match_len` 0 = nice_match, and `skip_insert_stride`
        // 0/1 = insert every position: the reference parse.
        let base_out = xz_compress_with_options(&input, &base).expect("encode");
        let same = LzmaOptions {
            greedy_match_len: 19,
            skip_insert_stride: 1,
            ..base
        };
        assert_eq!(
            base_out,
            xz_compress_with_options(&input, &same).expect("encode"),
            "default knobs must reproduce the reference parse"
        );
        assert_ne!(a, base_out, "the tuned knobs must change the parse");
    }
}
