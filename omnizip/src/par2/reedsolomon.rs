//! Reed-Solomon over GF(2^16), byte-compatible with par2cmdline:
//! log/exp tables with primitive polynomial x^16 + x^12 + x^5 + 1
//! (0x1100B); input bases are `antilog(logbase)` for successive
//! `logbase` coprime to 65535; recovery row `e` has coefficient
//! `base_i^e` for input block `i`; symbols are 16-bit little-endian
//! words; repair solves the par2 coefficient matrix over GF(2^16).
#![forbid(unsafe_code)]

use crate::archive_core::ArchiveError;

/// Primitive polynomial x^16+x^12+x^5+1.
const POLY: u32 = 0x1100B;
const FIELD_LIMIT: u32 = 65535;

struct Tables {
    exp: Vec<u16>,
    log: [u16; 65536],
}

fn tables() -> &'static Tables {
    use std::sync::OnceLock;
    static T: OnceLock<Tables> = OnceLock::new();
    T.get_or_init(|| {
        let mut exp = vec![0u16; 65536 * 2];
        let mut x: u32 = 1;
        for slot in exp.iter_mut().take(65535) {
            *slot = x as u16;
            x <<= 1;
            if x & 0x10000 != 0 {
                x ^= POLY;
            }
        }
        for i in 65535..exp.len() {
            exp[i] = exp[i - 65535];
        }
        let mut log = [0u16; 65536];
        for (i, value) in exp.iter().enumerate().take(65535) {
            log[*value as usize] = i as u16;
        }
        Tables { exp, log }
    })
}

fn gcd(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a
}

/// GF(2^16) multiply.
#[must_use]
pub fn gf_mul(a: u16, b: u16) -> u16 {
    if a == 0 || b == 0 {
        return 0;
    }
    let t = tables();
    t.exp[(t.log[a as usize] as usize + t.log[b as usize] as usize) % 65535]
}

/// GF(2^16) divide.
#[must_use]
pub fn gf_div(a: u16, b: u16) -> u16 {
    assert!(b != 0, "GF(2^16) division by zero");
    if a == 0 {
        return 0;
    }
    let t = tables();
    t.exp[(t.log[a as usize] as usize + 65535 - t.log[b as usize] as usize) % 65535]
}

/// GF(2^16) inverse.
#[must_use]
pub fn gf_inv(a: u16) -> u16 {
    gf_div(1, a)
}

/// par2cmdline input-block bases (`ReedSolomon<Galois16>::SetInput`):
/// for each block, advance `logbase` to the next integer coprime to
/// 65535 and take `antilog(logbase)`.
#[must_use]
pub fn bases(count: usize) -> Vec<u16> {
    let t = tables();
    let mut out = Vec::with_capacity(count);
    let mut logbase: u32 = 0;
    for _ in 0..count {
        while gcd(FIELD_LIMIT, logbase) != 1 {
            logbase += 1;
        }
        if logbase >= FIELD_LIMIT {
            break;
        }
        out.push(t.exp[logbase as usize]);
        logbase += 1;
    }
    out
}

/// `base^exponent` in GF(2^16) (par2cmdline `Galois::pow`).
#[must_use]
pub fn coefficient(base: u16, exponent: u32) -> u16 {
    if exponent == 0 {
        return 1;
    }
    if base == 0 {
        return 0;
    }
    let t = tables();
    let sum = u64::from(t.log[base as usize]) * u64::from(exponent);
    t.exp[(sum % u64::from(FIELD_LIMIT)) as usize]
}

/// Encoding row for recovery exponent `e`: par2cmdline coefficients
/// `[base_0^e, base_1^e, …, base_(n-1)^e]`.
#[must_use]
pub fn vandermonde_row(e: u32, n: usize) -> Vec<u16> {
    bases(n)
        .into_iter()
        .map(|base| coefficient(base, e))
        .collect()
}

/// Encode one recovery block: GF(2^16) linear combination over
/// little-endian 16-bit words.
#[must_use]
pub fn encode_block(coeffs: &[u16], blocks: &[Vec<u8>], block_size: usize) -> Vec<u8> {
    let mut out = vec![0u8; block_size];
    for (coeff, block) in coeffs.iter().zip(blocks) {
        add_scaled(&mut out, block, *coeff);
    }
    out
}

/// `acc ^= block * coeff` over little-endian 16-bit GF(2^16) words.
pub fn add_scaled(acc: &mut [u8], block: &[u8], coeff: u16) {
    if coeff == 0 {
        return;
    }
    let t = tables();
    let l = t.log[coeff as usize] as usize;
    let mut i = 0usize;
    while i + 2 <= acc.len() && i + 2 <= block.len() {
        let w = u16::from_le_bytes([block[i], block[i + 1]]);
        if w != 0 {
            let prod: u16 = t.exp[(usize::from(t.log[w as usize]) + l) % 65535];
            let cur = u16::from_le_bytes([acc[i], acc[i + 1]]);
            let res: u16 = cur ^ prod;
            acc[i] = res.to_le_bytes()[0];
            acc[i + 1] = res.to_le_bytes()[1];
        }
        i += 2;
    }
}

/// Solve a GF(2^16) linear system by Gauss-Jordan. `matrix` holds m
/// rows of n+1 entries (augmented RHS in the last column) with
/// m >= n; redundant consistent rows are eliminated away.
///
/// # Errors
///
/// [`ArchiveError::InvalidArchive`] when the system is singular.
pub fn solve(matrix: &mut [Vec<u16>], n: usize) -> Result<Vec<u16>, ArchiveError> {
    let mut pivot_of_col = vec![usize::MAX; n];
    let mut rank = 0usize;
    for col in 0..n {
        let Some(pivot) = (rank..matrix.len()).find(|&r| matrix[r][col] != 0) else {
            continue;
        };
        matrix.swap(rank, pivot);
        let inv = gf_inv(matrix[rank][col]);
        for v in &mut matrix[rank] {
            *v = gf_mul(*v, inv);
        }
        for row in 0..matrix.len() {
            if row != rank && matrix[row][col] != 0 {
                let factor = matrix[row][col];
                let pivot_row = matrix[rank].clone();
                for (c, v) in pivot_row.iter().enumerate() {
                    matrix[row][c] ^= gf_mul(factor, *v);
                }
            }
        }
        pivot_of_col[col] = rank;
        rank += 1;
    }
    for row in matrix.iter() {
        if row[..n].iter().all(|v| *v == 0) && row[n] != 0 {
            return Err(ArchiveError::InvalidArchive(
                "par2: singular recovery system (too many missing blocks)".into(),
            ));
        }
    }
    Ok((0..n)
        .map(|c| {
            let r = pivot_of_col[c];
            if r == usize::MAX {
                0
            } else {
                matrix[r][n]
            }
        })
        .collect())
}

/// Invert a square GF(2^16) matrix; returns `None` when singular.
fn invert(matrix: &[Vec<u16>]) -> Option<Vec<Vec<u16>>> {
    let n = matrix.len();
    if n == 0 {
        return Some(Vec::new());
    }
    let mut aug: Vec<Vec<u16>> = (0..n)
        .map(|r| {
            let mut row = vec![0u16; 2 * n];
            row[..n].copy_from_slice(&matrix[r]);
            row[n + r] = 1;
            row
        })
        .collect();
    for col in 0..n {
        let pivot = (col..n).find(|&r| aug[r][col] != 0)?;
        aug.swap(col, pivot);
        let inv = gf_inv(aug[col][col]);
        for v in &mut aug[col] {
            *v = gf_mul(*v, inv);
        }
        for row in 0..n {
            if row != col && aug[row][col] != 0 {
                let factor = aug[row][col];
                let pivot_row = aug[col].clone();
                for (c, v) in pivot_row.iter().enumerate() {
                    aug[row][c] ^= gf_mul(factor, *v);
                }
            }
        }
    }
    Some(aug.into_iter().map(|row| row[n..].to_vec()).collect())
}

/// Select `need` linearly independent recovery rows over the missing
/// block columns, returning their indices into `recovery_rows` plus
/// the k×k coefficient matrix for those rows and the missing columns.
fn select_rows(
    bases: &[u16],
    missing_idx: &[usize],
    recovery_rows: &[(u32, &[u8])],
    need: usize,
) -> Result<(Vec<usize>, Vec<Vec<u16>>), ArchiveError> {
    let mut chosen: Vec<usize> = Vec::new();
    let mut chosen_matrix: Vec<Vec<u16>> = Vec::new();
    // RREF rows with their pivot column.
    let mut basis: Vec<(usize, Vec<u16>)> = Vec::new();
    for (ri, (e, _)) in recovery_rows.iter().enumerate() {
        let mut row: Vec<u16> = missing_idx
            .iter()
            .map(|&col| coefficient(bases[col], *e))
            .collect();
        for (pc, brow) in &basis {
            if row[*pc] != 0 {
                let factor = row[*pc];
                for c in 0..need {
                    row[c] ^= gf_mul(factor, brow[c]);
                }
            }
        }
        let Some(pc) = row.iter().position(|&v| v != 0) else {
            continue;
        };
        let inv = gf_inv(row[pc]);
        for v in &mut row {
            *v = gf_mul(*v, inv);
        }
        for (bpc, brow) in &mut basis {
            if brow[pc] != 0 {
                let factor = brow[pc];
                for c in 0..need {
                    brow[c] ^= gf_mul(factor, row[c]);
                }
            }
            let _ = bpc;
        }
        basis.push((pc, row.clone()));
        chosen.push(ri);
        chosen_matrix.push(
            missing_idx
                .iter()
                .map(|&col| coefficient(bases[col], *e))
                .collect(),
        );
        if chosen.len() == need {
            break;
        }
    }
    if chosen.len() < need {
        return Err(ArchiveError::InvalidArchive(
            "par2: not enough independent recovery blocks".into(),
        ));
    }
    Ok((chosen, chosen_matrix))
}

/// Reconstruct missing blocks from available (global index, block)
/// pairs and recovery slices (exponent, block) using par2cmdline's
/// GF(2^16) coefficients. `missing` is the expected number of missing
/// blocks (must equal the number absent from `available`).
///
/// Returns the missing blocks in ascending global-index order.
///
/// # Errors
///
/// [`ArchiveError`] when too few independent recovery blocks exist or
/// the block geometry is invalid.
pub fn reconstruct(
    total_blocks: usize,
    available: &[(usize, &[u8])],
    recovery_rows: &[(u32, &[u8])],
    block_size: usize,
    missing: usize,
) -> Result<Vec<Vec<u8>>, ArchiveError> {
    if block_size == 0 || block_size % 2 != 0 {
        return Err(ArchiveError::InvalidArchive(
            "par2: block size must be nonzero and even".into(),
        ));
    }
    let mut have = vec![false; total_blocks];
    for &(idx, _) in available {
        if idx >= total_blocks {
            return Err(ArchiveError::InvalidArchive(
                "par2: available block index out of range".into(),
            ));
        }
        have[idx] = true;
    }
    let missing_idx: Vec<usize> = (0..total_blocks).filter(|i| !have[*i]).collect();
    if missing_idx.len() != missing {
        return Err(ArchiveError::InvalidArchive(format!(
            "par2: {} blocks missing, expected {missing}",
            missing_idx.len()
        )));
    }
    if missing == 0 {
        return Ok(Vec::new());
    }
    if recovery_rows.len() < missing {
        return Err(ArchiveError::InvalidArchive(
            "par2: not enough recovery blocks to reconstruct".into(),
        ));
    }
    // A recovery block carries at least `block_size` bytes of parity:
    // reject a declared block size larger than the parity payload
    // before allocating `missing` zeroed blocks of that size.
    if let Some((_, data)) = recovery_rows.first() {
        if data.len() < block_size {
            return Err(ArchiveError::InvalidArchive(format!(
                "par2: block size {block_size} exceeds the {} byte recovery block",
                data.len()
            )));
        }
    }
    let all_bases = bases(total_blocks);
    if all_bases.len() < total_blocks {
        return Err(ArchiveError::InvalidArchive(
            "par2: too many input blocks".into(),
        ));
    }
    let (chosen, matrix) = select_rows(&all_bases, &missing_idx, recovery_rows, missing)?;
    let inverse = invert(&matrix)
        .ok_or_else(|| ArchiveError::InvalidArchive("par2: singular recovery matrix".into()))?;

    // rhs_j = recovery_j XOR sum_present coeff * present_block
    let mut rhs: Vec<Vec<u8>> = Vec::with_capacity(missing);
    for &ri in &chosen {
        let (e, rec_data) = recovery_rows[ri];
        let mut r = vec![0u8; block_size];
        let n = rec_data.len().min(block_size);
        r[..n].copy_from_slice(&rec_data[..n]);
        for &(idx, data) in available {
            let coeff = coefficient(all_bases[idx], e);
            add_scaled(&mut r, data, coeff);
        }
        rhs.push(r);
    }

    let mut out = vec![vec![0u8; block_size]; missing];
    for m in 0..missing {
        for (j, r) in rhs.iter().enumerate() {
            add_scaled(&mut out[m], r, inverse[m][j]);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_basics() {
        assert_eq!(gf_mul(1, 5), 5);
        assert_eq!(gf_mul(0, 5), 0);
        let a = 0x1234u16;
        assert_eq!(gf_mul(a, gf_inv(a)), 1);
        assert_eq!(gf_div(a, 1), a);
    }

    #[test]
    fn par2cmdline_base_sequence() {
        // logbase values coprime to 65535: 1, 2, 4, 7, 8, ...:
        // antilog(1)=2, antilog(2)=4, antilog(4)=16.
        let b = bases(6);
        assert_eq!(b[..5], [2, 4, 16, 128, 256]);
        assert_eq!(coefficient(2, 0), 1);
        assert_eq!(coefficient(2, 1), 2);
        assert_eq!(coefficient(2, 2), 4);
    }

    #[test]
    fn encode_recover_round_trip() {
        let blocks: Vec<Vec<u8>> = (0..5).map(|i| vec![i + 1; 32]).collect();
        let row0 = vandermonde_row(0, 5);
        let row1 = vandermonde_row(1, 5);
        let rec0 = encode_block(&row0, &blocks, 32);
        let rec1 = encode_block(&row1, &blocks, 32);

        // Lose blocks 1 and 3; reconstruct from 0,2,4 + rec0,rec1.
        let available = vec![
            (0usize, blocks[0].as_slice()),
            (2, blocks[2].as_slice()),
            (4, blocks[4].as_slice()),
        ];
        let recovery = vec![(0u32, rec0.as_slice()), (1, rec1.as_slice())];
        let restored = reconstruct(5, &available, &recovery, 32, 2).unwrap();
        assert_eq!(restored[0], blocks[1]);
        assert_eq!(restored[1], blocks[3]);
    }

    #[test]
    fn too_many_missing_fails() {
        let blocks: Vec<Vec<u8>> = (0..4).map(|i| vec![i; 16]).collect();
        let rec = encode_block(&vandermonde_row(0, 4), &blocks, 16);
        let available = vec![(0usize, blocks[0].as_slice())];
        let recovery = vec![(0u32, rec.as_slice())];
        assert!(reconstruct(4, &available, &recovery, 16, 3).is_err());
    }
}
