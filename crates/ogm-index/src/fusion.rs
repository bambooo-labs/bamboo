// SPDX-License-Identifier: Elastic-2.0
//! Reciprocal Rank Fusion and the temporal/confidence final ranker.
//!
//! ```text
//! rrf(u)   = Σ_r 1 / (60 + rank_r(u))                  (ranks are 1-based)
//! final(f) = 0.65·rrf̂(f) + 0.20·exp(−λ·Δt_days) + 0.15·confidence(f),  λ = ln2 / 30
//! ```

use std::collections::HashMap;
use std::hash::Hash;

/// The standard RRF smoothing constant.
pub const RRF_K: f64 = 60.0;

/// Fuse ranked lists; returns `(item, score)` sorted by descending score,
/// ties broken by ascending item.
pub fn rrf<T: Eq + Hash + Ord + Clone>(lists: &[&[T]], k: f64) -> Vec<(T, f64)> {
    let mut scores: HashMap<T, f64> = HashMap::new();
    for list in lists {
        for (i, item) in list.iter().enumerate() {
            *scores.entry(item.clone()).or_insert(0.0) += 1.0 / (k + (i + 1) as f64);
        }
    }
    let mut v: Vec<(T, f64)> = scores.into_iter().collect();
    v.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    v
}

/// Final ranking weights.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RankWeights {
    pub w_rrf: f64,
    pub w_recency: f64,
    pub w_confidence: f64,
    pub half_life_days: f64,
}

impl Default for RankWeights {
    fn default() -> Self {
        RankWeights {
            w_rrf: 0.65,
            w_recency: 0.20,
            w_confidence: 0.15,
            half_life_days: 30.0,
        }
    }
}

/// `exp(-λ·Δt)` with `λ = ln 2 / half_life`; future timestamps score 1.
pub fn recency(age_days: f64, half_life_days: f64) -> f64 {
    if half_life_days <= 0.0 {
        return 0.0;
    }
    let lambda = std::f64::consts::LN_2 / half_life_days;
    (-lambda * age_days.max(0.0)).exp()
}

/// Weighted final score. `rrf_norm` is the RRF score divided by the maximum
/// RRF score of the candidate set (so it lies in `[0, 1]`).
pub fn final_score(rrf_norm: f64, age_days: f64, confidence: f64, w: &RankWeights) -> f64 {
    w.w_rrf * rrf_norm.clamp(0.0, 1.0)
        + w.w_recency * recency(age_days, w.half_life_days)
        + w.w_confidence * confidence.clamp(0.0, 1.0)
}

/// Divide every score by the maximum (no-op on an empty or all-zero set).
pub fn normalize<T>(v: &mut [(T, f64)]) {
    let max = v.iter().map(|x| x.1).fold(0.0, f64::max);
    if max > 0.0 {
        for x in v.iter_mut() {
            x.1 /= max;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rrf_rewards_agreement() {
        let a = ["x", "y", "z"];
        let b = ["y", "w"];
        let fused = rrf(&[&a, &b], RRF_K);
        assert_eq!(fused[0].0, "y");
        assert!((fused[0].1 - (1.0 / 62.0 + 1.0 / 61.0)).abs() < 1e-12);
        assert_eq!(fused[1].0, "x");
        assert_eq!(fused.len(), 4);
        assert!(rrf::<u8>(&[], RRF_K).is_empty());
    }

    #[test]
    fn recency_halves_every_half_life() {
        assert!((recency(0.0, 30.0) - 1.0).abs() < 1e-12);
        assert!((recency(30.0, 30.0) - 0.5).abs() < 1e-12);
        assert!((recency(60.0, 30.0) - 0.25).abs() < 1e-12);
        assert!((recency(-5.0, 30.0) - 1.0).abs() < 1e-12);
    }

    #[test]
    fn final_score_weights_sum_to_one() {
        let w = RankWeights::default();
        assert!((final_score(1.0, 0.0, 1.0, &w) - 1.0).abs() < 1e-12);
        assert!((final_score(0.0, 1e9, 0.0, &w)).abs() < 1e-9);
        let mut v = vec![("a", 2.0), ("b", 1.0)];
        normalize(&mut v);
        assert_eq!(v, vec![("a", 1.0), ("b", 0.5)]);
    }
}
