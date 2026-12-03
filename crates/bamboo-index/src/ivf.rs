// SPDX-License-Identifier: Elastic-2.0
//! IVF (inverted file) clustering for the `VI/` vector index.
//!
//! Vectors are grouped around `nlist` cluster centres learned with
//! spherical k-means. A search compares the query with the centres only,
//! then scores the vectors listed in the `nprobe` nearest clusters exactly.
//! Centres use the first `probe_dims` components of each vector, so the
//! probe is cheap; the vectors in the lists keep every component, so the
//! final scores are the same as an exact scan's.
//!
//! Everything here is deterministic (fixed seed), so the same sample gives
//! the same centres.

use bamboo_core::error::{BambooError, Result};

/// Cluster centres, unit length, `probe_dims` components each.
#[derive(Clone, Debug, PartialEq)]
pub struct Centroids {
    pub probe_dims: usize,
    pub centres: Vec<Vec<f32>>,
}

/// A sensible number of clusters for `n` vectors: about `sqrt(n)`.
pub fn default_nlist(n: usize) -> usize {
    ((n as f64).sqrt().round() as usize).clamp(1, 65_536)
}

/// A sensible number of clusters to search: an eighth of them, at least 8.
pub fn default_nprobe(nlist: usize) -> usize {
    nlist.div_ceil(8).max(8).min(nlist.max(1))
}

/// The first `dims` components of `v`, scaled to unit length.
pub fn head(v: &[f32], dims: usize) -> Vec<f32> {
    let mut h: Vec<f32> = v.iter().take(dims).copied().collect();
    let n = h.iter().map(|x| x * x).sum::<f32>().sqrt();
    if n > 0.0 {
        for x in &mut h {
            *x /= n;
        }
    }
    h
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// SplitMix64: a small, fixed-seed generator for reproducible training.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }

    fn unit(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }
}

impl Centroids {
    /// Learn `nlist` centres from `samples` (full vectors) with spherical
    /// k-means: k-means++ seeding, then `iters` rounds of assign and update.
    pub fn train(
        samples: &[Vec<f32>],
        nlist: usize,
        probe_dims: usize,
        iters: usize,
    ) -> Result<Self> {
        if samples.is_empty() {
            return Err(BambooError::InvalidArgument(
                "cannot train a vector index without vectors".into(),
            ));
        }
        let dims = probe_dims.min(samples[0].len()).max(1);
        let pts: Vec<Vec<f32>> = samples.iter().map(|v| head(v, dims)).collect();
        let k = nlist.clamp(1, pts.len());
        let mut rng = Rng(0x5EED_1F00_D15C_0BA7);

        // k-means++: each next centre is drawn in proportion to its distance
        // (1 - cosine) from the nearest centre chosen so far.
        let mut centres = vec![pts[rng.below(pts.len())].clone()];
        let mut nearest: Vec<f32> = pts.iter().map(|p| 1.0 - dot(p, &centres[0])).collect();
        while centres.len() < k {
            let total: f64 = nearest.iter().map(|d| f64::from(d.max(0.0))).sum();
            let next = if total <= 0.0 {
                rng.below(pts.len())
            } else {
                let mut target = rng.unit() * total;
                let mut pick = pts.len() - 1;
                for (i, d) in nearest.iter().enumerate() {
                    target -= f64::from(d.max(0.0));
                    if target <= 0.0 {
                        pick = i;
                        break;
                    }
                }
                pick
            };
            let c = pts[next].clone();
            for (d, p) in nearest.iter_mut().zip(&pts) {
                *d = d.min(1.0 - dot(p, &c));
            }
            centres.push(c);
        }

        let mut assign = vec![0usize; pts.len()];
        for _ in 0..iters.max(1) {
            let mut changed = false;
            for (i, p) in pts.iter().enumerate() {
                let best = best_of(&centres, p);
                if best != assign[i] {
                    assign[i] = best;
                    changed = true;
                }
            }
            let mut sums = vec![vec![0f32; dims]; k];
            let mut counts = vec![0usize; k];
            for (p, &c) in pts.iter().zip(&assign) {
                counts[c] += 1;
                for (s, x) in sums[c].iter_mut().zip(p) {
                    *s += x;
                }
            }
            for (c, sum) in sums.into_iter().enumerate() {
                if counts[c] == 0 {
                    // Re-seed an empty cluster at a random point.
                    centres[c] = pts[rng.below(pts.len())].clone();
                    changed = true;
                } else {
                    centres[c] = head(&sum, dims);
                }
            }
            if !changed {
                break;
            }
        }
        Ok(Centroids {
            probe_dims: dims,
            centres,
        })
    }

    pub fn nlist(&self) -> usize {
        self.centres.len()
    }

    /// The cluster `v` belongs to.
    pub fn assign(&self, v: &[f32]) -> u32 {
        best_of(&self.centres, &head(v, self.probe_dims)) as u32
    }

    /// The `nprobe` clusters nearest to `q`, nearest first.
    pub fn probe(&self, q: &[f32], nprobe: usize) -> Vec<u32> {
        let h = head(q, self.probe_dims);
        let mut scored: Vec<(f32, u32)> = self
            .centres
            .iter()
            .enumerate()
            .map(|(i, c)| (dot(&h, c), i as u32))
            .collect();
        scored.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
        scored.truncate(nprobe.max(1));
        scored.into_iter().map(|(_, c)| c).collect()
    }
}

fn best_of(centres: &[Vec<f32>], p: &[f32]) -> usize {
    let mut best = 0;
    let mut best_score = f32::NEG_INFINITY;
    for (i, c) in centres.iter().enumerate() {
        let s = dot(p, c);
        if s > best_score {
            best_score = s;
            best = i;
        }
    }
    best
}

/// Encode one centre as little-endian `f32`s.
pub fn encode_centre(c: &[f32]) -> Vec<u8> {
    c.iter().flat_map(|x| x.to_le_bytes()).collect()
}

/// Decode a centre written by [`encode_centre`].
pub fn decode_centre(b: &[u8]) -> Result<Vec<f32>> {
    if !b.len().is_multiple_of(4) || b.is_empty() {
        return Err(BambooError::Storage(format!(
            "IVF centre has {} bytes, not a whole number of f32s",
            b.len()
        )));
    }
    Ok(b.chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `per` noisy points around each of `k` random directions.
    pub(crate) fn blobs(k: usize, per: usize, dims: usize, noise: f32) -> Vec<Vec<f32>> {
        let mut rng = Rng(7);
        let mut g = || (rng.unit() as f32) * 2.0 - 1.0;
        let dirs: Vec<Vec<f32>> = (0..k).map(|_| (0..dims).map(|_| g()).collect()).collect();
        let mut out = Vec::new();
        for _ in 0..per {
            for d in &dirs {
                out.push(d.iter().map(|x| x + noise * g()).collect());
            }
        }
        out
    }

    #[test]
    fn finds_well_separated_clusters() {
        let pts = blobs(6, 40, 16, 0.05);
        let c = Centroids::train(&pts, 6, 16, 20).unwrap();
        assert_eq!(c.nlist(), 6);
        // Points from the same blob land in the same cluster.
        for blob in 0..6 {
            let first = c.assign(&pts[blob]);
            for i in (blob..pts.len()).step_by(6) {
                assert_eq!(c.assign(&pts[i]), first, "point {i}");
            }
        }
        // A point's own cluster is probed first.
        assert_eq!(c.probe(&pts[3], 2)[0], c.assign(&pts[3]));
        assert_eq!(c.probe(&pts[3], 100).len(), 6);
    }

    #[test]
    fn short_probes_and_edge_cases() {
        let pts = blobs(4, 10, 32, 0.1);
        let c = Centroids::train(&pts, 4, 8, 10).unwrap();
        assert_eq!((c.probe_dims, c.centres[0].len()), (8, 8));
        // More clusters than points: one per point.
        let two = Centroids::train(&pts[..2], 50, 8, 3).unwrap();
        assert_eq!(two.nlist(), 2);
        // Identical points still train.
        let same = vec![vec![1.0, 0.0]; 5];
        assert_eq!(Centroids::train(&same, 3, 2, 3).unwrap().nlist(), 3);
        assert!(Centroids::train(&[], 3, 2, 3).is_err());
        assert_eq!(head(&[3.0, 4.0, 9.0], 2), vec![0.6, 0.8]);
        assert_eq!(head(&[0.0, 0.0], 2), vec![0.0, 0.0]);
    }

    #[test]
    fn sizes_and_encoding() {
        assert_eq!(default_nlist(0), 1);
        assert_eq!(default_nlist(10_000), 100);
        assert_eq!(default_nprobe(100), 13);
        assert_eq!(default_nprobe(20), 8);
        assert_eq!(default_nprobe(3), 3);
        let c = vec![0.5f32, -1.25, 3.0];
        assert_eq!(decode_centre(&encode_centre(&c)).unwrap(), c);
        assert!(decode_centre(&[1, 2, 3]).is_err());
        assert!(decode_centre(&[]).is_err());
    }
}
