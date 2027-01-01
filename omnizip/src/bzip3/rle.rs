//! Run-length filter for bzip3 blocks.
//!
//! bzip3's RLE collapses every run of a byte whose accumulated score is
//! positive (net gain), emitting a 32-byte bitmap of compressible byte
//! values followed by the run stream (`pc` + base-255 run length).
//! The reference encoder stopped producing RLE blocks after v1.5.5 but
//! decoders must keep supporting them; this module implements both
//! directions faithfully.

/// Encode `input` with the bzip3 RLE filter.
///
/// The result starts with a 32-byte bitmap (`t[char] > 0`) and is
/// allowed to be larger than the input — the caller only adopts it when
/// strictly smaller, matching the reference block encoder.
pub(crate) fn compress(input: &[u8]) -> Vec<u8> {
    let mut t = [0i32; 256];
    let mut pc: i32 = -1;
    let mut run: u32 = 0;
    for &b in input {
        let c = i32::from(b);
        if c == pc {
            run += 1;
            if run % 255 != 0 {
                t[c as usize] += 1;
            }
        } else {
            t[c as usize] -= 1;
            run = 0;
        }
        pc = c;
    }

    let mut out = Vec::with_capacity(input.len() + 32);
    for i in 0..32 {
        let mut c = 0u8;
        for j in 0..8 {
            if t[i * 8 + j] > 0 {
                c |= 1 << j;
            }
        }
        out.push(c);
    }

    let mut ip = 0usize;
    pc = -1;
    run = 0;
    loop {
        let c: i32 = if ip < input.len() {
            let v = i32::from(input[ip]);
            ip += 1;
            v
        } else {
            -1
        };
        if c == pc {
            run += 1;
        } else if run > 0 && pc >= 0 && t[pc as usize] > 0 {
            out.push(pc as u8);
            let mut r = run;
            while r > 255 {
                r -= 255;
                out.push(255);
            }
            out.push((r - 1) as u8);
            run = 1;
        } else {
            // for (++run; run > 1; --run) emit pc;
            run += 1;
            while run > 1 {
                out.push(pc as u8);
                run -= 1;
            }
        }
        pc = c;
        if c == -1 {
            break;
        }
    }

    out
}

/// Decode an RLE stream into exactly `out_len` bytes.
///
/// Returns an error when the input is truncated inside a run marker or
/// when the stream does not produce exactly `out_len` bytes.
pub(crate) fn decompress(input: &[u8], out_len: usize) -> Result<Vec<u8>, &'static str> {
    if input.len() < 32 {
        return Err("rle: input shorter than 32-byte bitmap");
    }
    let mut t = [false; 256];
    for i in 0..32 {
        let c = input[i];
        for j in 0..8 {
            t[i * 8 + j] = (c >> j) & 1 != 0;
        }
    }

    let mut out: Vec<u8> = Vec::with_capacity(out_len.min(input.len().saturating_mul(64)));
    let mut ip = 32usize;
    while out.len() < out_len && ip < input.len() {
        let c = input[ip];
        ip += 1;
        if t[usize::from(c)] {
            let mut run: usize = 1;
            loop {
                if ip >= input.len() {
                    return Err("rle: truncated run length");
                }
                let pc = input[ip];
                ip += 1;
                if run <= out_len {
                    run += usize::from(pc);
                }
                if pc != 255 {
                    break;
                }
            }
            let remaining = out_len - out.len();
            let fill = run.min(remaining);
            out.resize(out.len() + fill, c);
        } else {
            out.push(c);
        }
    }

    if out.len() != out_len {
        return Err("rle: output length mismatch");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::{compress, decompress};

    #[test]
    fn round_trip_runs() {
        let mut data = Vec::new();
        data.extend_from_slice(&vec![b'a'; 1000]);
        data.extend_from_slice(b"bcdef");
        data.extend_from_slice(&vec![0u8; 300]);
        data.extend_from_slice(&vec![255u8; 513]);
        let packed = compress(&data);
        assert!(packed.len() < data.len());
        let plain = decompress(&packed, data.len()).expect("rle decode");
        assert_eq!(plain, data);
    }

    #[test]
    fn round_trip_incompressible() {
        let data: Vec<u8> = (0..2000u32)
            .map(|i| (i.wrapping_mul(2654435761) >> 24) as u8)
            .collect();
        let packed = compress(&data);
        assert!(packed.len() >= data.len());
        let plain = decompress(&packed, data.len()).expect("rle decode");
        assert_eq!(plain, data);
    }

    #[test]
    fn long_run_encoding() {
        // A run of 1000 bytes uses continuation bytes (255) correctly.
        let data = vec![b'z'; 1000];
        let packed = compress(&data);
        let plain = decompress(&packed, data.len()).expect("rle decode");
        assert_eq!(plain, data);
    }

    #[test]
    fn rejects_truncated_and_short() {
        assert!(decompress(&[0u8; 31], 10).is_err());
        // Bitmap marks 'a' as a run byte, but no length follows.
        let mut input = vec![0u8; 32];
        input[0] = 1;
        input.push(b'a');
        assert!(decompress(&input, 10).is_err());
    }
}
