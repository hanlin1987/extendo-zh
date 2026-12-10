//! Reed-Solomon erasure coding over GF(256) (poly 0x11d, generator 2) — the
//! same arithmetic the Android viewer implements in `ReedSolomon.kt`. The
//! systematic matrix is a Vandermonde whose top block is normalized to the
//! identity, so the first `data` shards are the payload itself and the
//! remaining `parity` shards repair any `parity` losses.
//!
//! Shards must be uniform length (pad the tail with zeros; the frame length
//! is carried in the packet header and used to strip the padding).

use std::sync::OnceLock;

fn tables() -> &'static (Vec<u8>, Vec<u8>) {
    static TABLES: OnceLock<(Vec<u8>, Vec<u8>)> = OnceLock::new();
    TABLES.get_or_init(|| {
        let mut exp = vec![0u8; 512];
        let mut log = vec![0u8; 256];
        let mut x = 1u16;
        for i in 0..255 {
            exp[i] = x as u8;
            log[x as usize] = i as u8;
            x <<= 1; // multiply by the generator 2
            if x & 0x100 != 0 {
                x ^= 0x11d;
            }
        }
        for i in 255..512 {
            exp[i] = exp[i - 255];
        }
        (exp, log)
    })
}

/// Multiplies two GF(256) elements.
fn gf_mul(a: u8, b: u8) -> u8 {
    if a == 0 || b == 0 {
        return 0;
    }
    let (exp, log) = tables();
    exp[log[a as usize] as usize + log[b as usize] as usize]
}

fn gf_inv(a: u8) -> u8 {
    let (exp, log) = tables();
    exp[255 - log[a as usize] as usize]
}

/// Gauss-Jordan inverse of a square GF(256) matrix.
fn invert(m: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let n = m.len();
    let mut a: Vec<Vec<u8>> = m
        .iter()
        .enumerate()
        .map(|(i, r)| {
            let mut row = r.clone();
            row.resize(n * 2, 0);
            row[n + i] = 1;
            row
        })
        .collect();
    for col in 0..n {
        let pivot = (col..n)
            .find(|&r| a[r][col] != 0)
            .expect("Vandermonde top block is invertible");
        a.swap(pivot, col);
        let inv = gf_inv(a[col][col]);
        for cell in a[col].iter_mut() {
            *cell = gf_mul(*cell, inv);
        }
        for r in 0..n {
            if r != col && a[r][col] != 0 {
                let factor = a[r][col];
                for c in col..a[r].len() {
                    a[r][c] ^= gf_mul(factor, a[col][c]);
                }
            }
        }
    }
    a.into_iter().map(|row| row[n..].to_vec()).collect()
}

/// One cached systematic RS coder: parity rows of the generator matrix for a
/// fixed (data, parity) shape. Building it costs one GF matrix inversion, so
/// coders are cached by shape (`video_udp::coder_for`).
pub struct RsCoder {
    data: usize,
    parity: usize,
    /// parity rows × data columns of the systematic generator matrix.
    rows: Vec<Vec<u8>>,
}

impl RsCoder {
    pub fn new(data: usize, parity: usize) -> RsCoder {
        // Full Vandermonde: row i = alpha_i^j with alpha_i = 2^i (distinct
        // since 2 is primitive and data + parity stays far below 255).
        let n = data + parity;
        let mut vm = vec![vec![0u8; data]; n];
        for (i, row) in vm.iter_mut().enumerate() {
            let mut a = 1u8; // 2^0
            for _ in 0..i {
                a = gf_mul(a, 2);
            }
            let mut p = 1u8;
            for cell in row.iter_mut() {
                *cell = p;
                p = gf_mul(p, a);
            }
        }
        // Normalize: M = VM * VM_top^-1 turns the top block into the identity
        // (systematic) and the bottom rows into the parity coefficients.
        let top_inv = invert(&vm[..data]);
        let mut rows = Vec::with_capacity(parity);
        for r in &vm[data..] {
            let mut out = vec![0u8; data];
            for (j, cell) in out.iter_mut().enumerate() {
                let mut acc = 0u8;
                for (k, coef) in r.iter().enumerate() {
                    acc ^= gf_mul(*coef, top_inv[k][j]);
                }
                *cell = acc;
            }
            rows.push(out);
        }
        RsCoder { data, parity, rows }
    }

    /// Appends `parity` parity shards for the uniform-length data shards.
    pub fn encode(&self, shards: &[Vec<u8>]) -> Vec<Vec<u8>> {
        let (exp, log) = tables();
        let len = shards[0].len();
        let mut out = Vec::with_capacity(self.parity);
        for row in &self.rows {
            let mut p = vec![0u8; len];
            for (shard, coef) in shards.iter().zip(row) {
                if *coef == 0 {
                    continue;
                }
                let base = log[*coef as usize] as usize;
                for (dst, src) in p.iter_mut().zip(shard) {
                    if *src != 0 {
                        *dst ^= exp[base + log[*src as usize] as usize];
                    }
                }
            }
            out.push(p);
        }
        out
    }

    /// Reconstructs missing data shards in place. `shards` holds every shard
    /// slot (data first, parity after); `None` marks a loss. Returns false
    /// when fewer than `data` shards survived.
    pub fn decode(&self, shards: &mut [Option<Vec<u8>>]) -> bool {
        let total = self.data + self.parity;
        let mut present: Vec<usize> = Vec::with_capacity(self.data);
        for (i, s) in shards.iter().enumerate().take(total) {
            if s.is_some() {
                present.push(i);
            }
        }
        if present.len() < self.data {
            return false;
        }
        present.truncate(self.data);
        let missing: Vec<usize> = (0..self.data)
            .filter(|i| shards[*i].is_none())
            .collect();
        if missing.is_empty() {
            return true;
        }
        // Row for a received shard p over the data vector:
        //   p < data  -> unit vector e_p
        //   p >= data -> parity row rows[p - data]
        // Split each equation into known and unknown (missing) parts:
        //   y_p = Σ_known coef*payload + Σ_missing coef*unknown
        // and solve the unknowns with Gauss-Jordan on [A | rhs], where A is
        // the received-rows × missing-columns coefficient matrix and rhs the
        // known contribution subtracted out (full shard width — each byte
        // position is an independent equation over GF(256)).
        let m = missing.len();
        let mut aug: Vec<Vec<u8>> = Vec::with_capacity(self.data);
        for &p in &present {
            let parity_row = if p >= self.data {
                Some(&self.rows[p - self.data])
            } else {
                None
            };
            // Coefficient of data shard c in this equation.
            let coef_of = |c: usize| -> u8 {
                match parity_row {
                    None => {
                        if p == c {
                            1
                        } else {
                            0
                        }
                    }
                    Some(r) => r[c],
                }
            };
            let mut row = vec![0u8; m];
            for (k, &mi) in missing.iter().enumerate() {
                row[k] = coef_of(mi);
            }
            // rhs = y_p - Σ_known coef*payload, kept at full shard width.
            let mut rhs = shards[p].as_ref().unwrap().clone();
            for c in 0..self.data {
                let coef = coef_of(c);
                if coef == 0 || shards[c].is_none() {
                    continue;
                }
                for (a, b) in rhs.iter_mut().zip(shards[c].as_ref().unwrap()) {
                    *a ^= gf_mul(coef, *b);
                }
            }
            row.extend(rhs);
            aug.push(row);
        }
        // Gauss-Jordan elimination over [A (m cols) | rhs (len cols)].
        for col in 0..m {
            let pivot = (col..aug.len())
                .find(|&r| aug[r][col] != 0)
                .unwrap_or(usize::MAX);
            if pivot == usize::MAX {
                return false;
            }
            aug.swap(pivot, col);
            let inv = gf_inv(aug[col][col]);
            for cell in aug[col].iter_mut() {
                *cell = gf_mul(*cell, inv);
            }
            for r in 0..aug.len() {
                if r != col && aug[r][col] != 0 {
                    let factor = aug[r][col];
                    for c in col..aug[r].len() {
                        aug[r][c] ^= gf_mul(factor, aug[col][c]);
                    }
                }
            }
        }
        for (k, &mi) in missing.iter().enumerate() {
            shards[mi] = Some(aug[k][m..].to_vec());
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shards_for(data: usize, shard_len: usize) -> Vec<Vec<u8>> {
        (0..data)
            .map(|i| {
                let mut s = vec![0u8; shard_len];
                for (k, b) in s.iter_mut().enumerate() {
                    *b = ((i * 7 + k * 13) % 251) as u8;
                }
                s
            })
            .collect()
    }

    fn roundtrip(data: usize, parity: usize, shard_len: usize) {
        let c = RsCoder::new(data, parity);
        let mut shards = shards_for(data, shard_len);
        for p in c.encode(&shards) {
            shards.push(p);
        }
        // Lossless
        let mut all: Vec<Option<Vec<u8>>> = shards.iter().cloned().map(Some).collect();
        assert!(c.decode(&mut all));
        for (i, s) in all.iter().take(data).enumerate() {
            assert_eq!(s.as_ref().unwrap(), &shards[i], "lossless {data}/{parity}");
        }
        // Any `parity` losses anywhere are repaired.
        let total = data + parity;
        let patterns: Vec<Vec<usize>> = if parity >= 2 {
            (0..total)
                .map(|a| vec![a, (a + data / 2 + 1) % total])
                .collect()
        } else {
            (0..total).map(|a| vec![a]).collect()
        };
        for holes in &patterns {
            let mut with_holes = shards.iter().cloned().map(Some).collect::<Vec<_>>();
            for &h in holes {
                with_holes[h] = None;
            }
            assert!(c.decode(&mut with_holes), "decode {data}/{parity} holes {holes:?}");
            for (i, s) in with_holes.iter().take(data).enumerate() {
                assert_eq!(s.as_ref().unwrap(), &shards[i], "recovered {data}/{parity} holes {holes:?}");
            }
        }
        // One loss too many is unrecoverable.
        if data >= 1 && total > parity + 1 {
            let mut broken = shards.iter().cloned().map(Some).collect::<Vec<_>>();
            for s in broken.iter_mut().take(parity + 1) {
                *s = None;
            }
            assert!(!c.decode(&mut broken), "must fail {data}/{parity}");
        }
    }

    #[test]
    fn rs_roundtrip() {
        roundtrip(1, 1, 1400);
        roundtrip(4, 1, 1400);
        roundtrip(35, 9, 1400);
        roundtrip(128, 20, 1400);
        roundtrip(3, 2, 61); // odd shard length
        roundtrip(7, 4, 17);
    }

    #[test]
    fn gf_arithmetic() {
        for a in [1u8, 7, 128, 255] {
            assert_eq!(gf_mul(a, 1), a);
            assert_eq!(gf_mul(a, 0), 0);
        }
        let (exp, _log) = tables();
        // The generator has order 255: raised to 255 it wraps back to 1.
        assert_eq!(exp[255], 1);
        // Associativity spot check.
        for (a, b, c) in [(3u8, 7u8, 11u8), (200, 100, 55)] {
            assert_eq!(gf_mul(a, gf_mul(b, c)), gf_mul(gf_mul(a, b), c));
        }
    }
}
