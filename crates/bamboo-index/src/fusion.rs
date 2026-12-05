// SPDX-License-Identifier: Elastic-2.0
//! Weighted Reciprocal Rank Fusion and the final ranker.
//!
//! ```text
//! rrf(u)   = Σ_r w_r / (k + rank_r(u))       (ranks are 1-based; k = 60, w_keyword = 1, w_vector = 3)
//! final(f) = 0.65·rrf̂(f) + w_recency·exp(−λ·Δt_days) + w_confidence·confidence(f),  λ = ln2 / half-life
//! ```
//!
//! Relevance comes from the fusion alone: `w_recency` and `w_confidence`
//! default to 0, and the caller breaks ties by confidence, then by the newer
//! fact. Both stay available as explicit options. The weights were chosen on
//! LongMemEval's tuning questions with engine runs (`bench/longmemeval/fusion_grid.py` replays the fusion offline); see
//! `docs/REFERENCE.md` (Recall ranking) for the numbers and how to re-tune.

use std::collections::HashMap;
use std::hash::Hash;

/// The standard RRF smoothing constant.
pub const RRF_K: f64 = 60.0;

/// Default `k` for recall's weighted fusion. Smaller values (down to 1)
/// scored about the same on LongMemEval, but let the vector list's first
/// result outrank an exact keyword match (an error code, a ticket number)
/// that the vector list ranks low; 60 keeps such matches on top.
pub const DEFAULT_RRF_K: f64 = RRF_K;
/// Default weight of the keyword (BM25) list.
pub const DEFAULT_W_KEYWORD: f64 = 1.0;
/// Default weight of the vector list (chosen on the LongMemEval tuning
/// questions with EmbeddingGemma; see `bench/longmemeval`).
pub const DEFAULT_W_VECTOR: f64 = 3.0;

/// Fuse ranked lists with equal weights; returns `(item, score)` sorted by
/// descending score, ties broken by ascending item.
pub fn rrf<T: Eq + Hash + Ord + Clone>(lists: &[&[T]], k: f64) -> Vec<(T, f64)> {
    let weighted: Vec<(&[T], f64)> = lists.iter().map(|l| (*l, 1.0)).collect();
    weighted_rrf(&weighted, k)
}

/// Fuse ranked lists, each with its own weight: an item at 1-based rank `r`
/// of a list with weight `w` gains `w / (k + r)`. Returns `(item, score)`
/// sorted by descending score, ties broken by ascending item. A list with
/// weight 0 contributes nothing.
pub fn weighted_rrf<T: Eq + Hash + Ord + Clone>(lists: &[(&[T], f64)], k: f64) -> Vec<(T, f64)> {
    let mut scores: HashMap<T, f64> = HashMap::new();
    for (list, w) in lists {
        if *w <= 0.0 {
            continue;
        }
        for (i, item) in list.iter().enumerate() {
            *scores.entry(item.clone()).or_insert(0.0) += w / (k + (i + 1) as f64);
        }
    }
    let mut v: Vec<(T, f64)> = scores.into_iter().collect();
    v.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    v
}

/// [`weighted_rrf`] over score-sorted lists, where items with equal scores
/// share a rank (competition ranking, "1224"): the next item's rank counts
/// the tied ones. Ties are otherwise ordered arbitrarily, so equally good
/// matches would gain different amounts.
pub fn weighted_rrf_scored<T: Eq + Hash + Ord + Clone>(
    lists: &[(&[(T, f64)], f64)],
    k: f64,
) -> Vec<(T, f64)> {
    let mut scores: HashMap<T, f64> = HashMap::new();
    for (list, w) in lists {
        if *w <= 0.0 {
            continue;
        }
        let mut rank = 0usize;
        for (i, (item, s)) in list.iter().enumerate() {
            if i == 0 || list[i - 1].1 != *s {
                rank = i + 1;
            }
            *scores.entry(item.clone()).or_insert(0.0) += w / (k + rank as f64);
        }
    }
    let mut v: Vec<(T, f64)> = scores.into_iter().collect();
    v.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    v
}

/// Fusion and final ranking weights.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RankWeights {
    /// Weight of the normalised fused relevance.
    pub w_rrf: f64,
    pub w_recency: f64,
    pub w_confidence: f64,
    pub half_life_days: f64,
    /// Weight of the keyword (BM25) list in the fusion.
    pub w_keyword: f64,
    /// Weight of the vector list in the fusion.
    pub w_vector: f64,
    /// The fusion's `k`.
    pub rrf_k: f64,
}

impl Default for RankWeights {
    fn default() -> Self {
        RankWeights {
            w_rrf: 0.65,
            w_recency: 0.0,
            w_confidence: 0.0,
            half_life_days: 30.0,
            w_keyword: DEFAULT_W_KEYWORD,
            w_vector: DEFAULT_W_VECTOR,
            rrf_k: DEFAULT_RRF_K,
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

/// Weighted final score. `rrf_norm` is the fused score divided by the
/// maximum fused score of the candidate set (so it lies in `[0, 1]`).
pub fn final_score(rrf_norm: f64, age_days: f64, confidence: f64, w: &RankWeights) -> f64 {
    let mut s = w.w_rrf * rrf_norm.clamp(0.0, 1.0);
    // Skipped at weight 0, so they cannot shift a score by rounding.
    if w.w_recency > 0.0 {
        s += w.w_recency * recency(age_days, w.half_life_days);
    }
    if w.w_confidence > 0.0 {
        s += w.w_confidence * confidence.clamp(0.0, 1.0);
    }
    s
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
    fn weighted_rrf_favours_the_heavier_list() {
        let kw = ["a", "b"];
        let vec = ["b", "a"];
        // Equal weights: a tie, broken by item.
        let even = weighted_rrf(&[(&kw[..], 1.0), (&vec[..], 1.0)], 1.0);
        assert_eq!(even[0].1, even[1].1);
        assert_eq!(even[0].0, "a");
        // The vector list counts double: its first result wins.
        let fused = weighted_rrf(&[(&kw[..], 1.0), (&vec[..], 2.0)], 1.0);
        assert_eq!(fused[0].0, "b");
        assert!((fused[0].1 - (1.0 / 3.0 + 2.0 / 2.0)).abs() < 1e-12);
        // A list with weight 0 is ignored, even its items alone.
        let only = weighted_rrf(&[(&["c"][..], 0.0), (&kw[..], 1.0)], 1.0);
        assert_eq!(only.len(), 2);
        assert!(only.iter().all(|x| x.0 != "c"));
    }

    #[test]
    fn tied_scores_share_a_rank() {
        let kw = [("a", 2.0), ("b", 2.0), ("c", 1.0)];
        let fused = weighted_rrf_scored(&[(&kw[..], 1.0)], 1.0);
        let s: HashMap<&str, f64> = fused.into_iter().collect();
        assert_eq!(s["a"], 0.5);
        assert_eq!(s["b"], 0.5);
        assert!((s["c"] - 0.25).abs() < 1e-12);
        // Without ties it is weighted_rrf.
        let vec = [("b", 0.9), ("a", 0.8)];
        let a = weighted_rrf_scored(&[(&kw[..2], 1.0), (&vec[..], 2.0)], 60.0);
        let ids = ["b", "a"];
        let b = weighted_rrf(&[(&["a", "b"][..], 1.0), (&ids[..], 2.0)], 60.0);
        assert_eq!(a[0].0, b[0].0);
        assert!(weighted_rrf_scored(&[(&kw[..], 0.0)], 1.0).is_empty());
    }

    #[test]
    fn recency_halves_every_half_life() {
        assert!((recency(0.0, 30.0) - 1.0).abs() < 1e-12);
        assert!((recency(30.0, 30.0) - 0.5).abs() < 1e-12);
        assert!((recency(60.0, 30.0) - 0.25).abs() < 1e-12);
        assert!((recency(-5.0, 30.0) - 1.0).abs() < 1e-12);
        assert_eq!(recency(1.0, 0.0), 0.0);
    }

    #[test]
    fn final_score_is_relevance_alone_by_default() {
        let w = RankWeights::default();
        assert!((final_score(1.0, 0.0, 1.0, &w) - 0.65).abs() < 1e-12);
        assert_eq!(
            final_score(0.5, 0.0, 1.0, &w),
            final_score(0.5, 1e6, 0.1, &w)
        );
        let explicit = RankWeights {
            w_recency: 0.20,
            w_confidence: 0.15,
            ..w
        };
        assert!((final_score(1.0, 0.0, 1.0, &explicit) - 1.0).abs() < 1e-12);
        assert!((final_score(0.0, 1e9, 0.0, &explicit)).abs() < 1e-9);
        let mut v = vec![("a", 2.0), ("b", 1.0)];
        normalize(&mut v);
        assert_eq!(v, vec![("a", 1.0), ("b", 0.5)]);
    }
}
