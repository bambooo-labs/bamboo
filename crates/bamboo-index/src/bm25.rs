// SPDX-License-Identifier: Elastic-2.0
//! Okapi BM25 scoring and `FT/`, `FT$/`, `FTS/` maintenance deltas.
//!
//! ```text
//! BM25(Q, d) = Σ_t ln(1 + (N − n_t + 0.5)/(n_t + 0.5)) · f·(k1+1) / (f + k1·(1 − b + b·|d|/avgdl))
//! ```

use bamboo_core::model::{FtPosting, FtsStats};
use bamboo_core::ObjectId;
use std::collections::{BTreeMap, BTreeSet, HashMap};

/// BM25 free parameters.
///
/// The default `k1 = 0.6`, `b = 0.75` was chosen by grid search on the
/// LongMemEval tuning questions (`bm25-grid` in `bamboo-bench`; see
/// `docs/REFERENCE.md`, Algorithms). A low `k1` saturates repeated terms
/// quickly, which suits long conversational documents.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Bm25Params {
    pub k1: f64,
    pub b: f64,
}

impl Default for Bm25Params {
    fn default() -> Self {
        Bm25Params { k1: 0.6, b: 0.75 }
    }
}

/// Inverse document frequency (always non-negative).
pub fn idf(doc_count: u64, doc_freq: u64) -> f64 {
    let n = doc_count as f64;
    let nt = doc_freq.min(doc_count) as f64;
    (1.0 + (n - nt + 0.5) / (nt + 0.5)).ln()
}

/// Contribution of one term occurring `tf` times in a field of `field_len` tokens.
pub fn term_score(tf: u32, field_len: u32, avgdl: f64, idf: f64, p: Bm25Params) -> f64 {
    if tf == 0 {
        return 0.0;
    }
    let f = f64::from(tf);
    let norm = if avgdl > 0.0 {
        f64::from(field_len) / avgdl
    } else {
        1.0
    };
    idf * f * (p.k1 + 1.0) / (f + p.k1 * (1.0 - p.b + p.b * norm))
}

/// Term frequencies of one analyzed document.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct DocTerms {
    pub terms: BTreeMap<String, u32>,
    pub len: u32,
}

impl DocTerms {
    /// Analyze text; `None` when it yields no indexable tokens.
    pub fn analyze(text: &str) -> Option<DocTerms> {
        Self::analyze_version(text, crate::tokenizer::TOKEN_VERSION)
    }

    /// Analyze text as an index built at `version` did.
    pub fn analyze_version(text: &str, version: u32) -> Option<DocTerms> {
        let toks = crate::tokenizer::tokenize_version(text, version);
        if toks.is_empty() {
            return None;
        }
        let mut terms = BTreeMap::new();
        for t in &toks {
            *terms.entry(t.clone()).or_insert(0u32) += 1;
        }
        Some(DocTerms {
            terms,
            len: u32::try_from(toks.len()).unwrap_or(u32::MAX),
        })
    }

    pub fn posting(&self, term: &str) -> Option<FtPosting> {
        self.terms.get(term).map(|tf| FtPosting {
            tf: *tf,
            field_len: self.len,
        })
    }
}

/// Index maintenance required when a document's text changes.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct IndexDelta {
    /// Postings to delete (`FT/{term}/{id}`); each decrements `FT$/{term}`.
    pub removed_terms: Vec<String>,
    /// Postings to write for terms new to this document; each increments `FT$/{term}`.
    pub added: Vec<(String, FtPosting)>,
    /// Postings to rewrite for terms already present (tf/len changed).
    pub updated: Vec<(String, FtPosting)>,
    pub doc_count_delta: i64,
    pub total_tokens_delta: i64,
}

impl IndexDelta {
    pub fn is_empty(&self) -> bool {
        self.removed_terms.is_empty()
            && self.added.is_empty()
            && self.updated.is_empty()
            && self.doc_count_delta == 0
            && self.total_tokens_delta == 0
    }

    /// Apply the corpus-level part of the delta to `stats`.
    pub fn apply_stats(&self, stats: FtsStats) -> FtsStats {
        FtsStats {
            doc_count: add_signed(stats.doc_count, self.doc_count_delta),
            total_tokens: add_signed(stats.total_tokens, self.total_tokens_delta),
        }
    }
}

fn add_signed(v: u64, d: i64) -> u64 {
    if d >= 0 {
        v.saturating_add(d.unsigned_abs())
    } else {
        v.saturating_sub(d.unsigned_abs())
    }
}

/// Compute the delta between an old and new analyzed document.
pub fn diff(old: Option<&DocTerms>, new: Option<&DocTerms>) -> IndexDelta {
    let empty = DocTerms::default();
    let o = old.unwrap_or(&empty);
    let n = new.unwrap_or(&empty);
    let mut d = IndexDelta {
        doc_count_delta: i64::from(new.is_some()) - i64::from(old.is_some()),
        total_tokens_delta: i64::from(n.len) - i64::from(o.len),
        ..IndexDelta::default()
    };
    for (term, tf) in &n.terms {
        let posting = FtPosting {
            tf: *tf,
            field_len: n.len,
        };
        match o.terms.get(term) {
            None => d.added.push((term.clone(), posting)),
            Some(old_tf) if *old_tf != *tf || o.len != n.len => {
                d.updated.push((term.clone(), posting))
            }
            Some(_) => {}
        }
    }
    for term in o.terms.keys() {
        if !n.terms.contains_key(term) {
            d.removed_terms.push(term.clone());
        }
    }
    d
}

/// Distinct analyzed query terms.
pub fn query_terms(q: &str) -> Vec<String> {
    query_terms_version(q, crate::tokenizer::TOKEN_VERSION)
}

/// Distinct query terms analyzed as an index built at `version` was
/// (`FTS/version`), so the lookup matches the stored terms.
pub fn query_terms_version(q: &str, version: u32) -> Vec<String> {
    let set: BTreeSet<String> = crate::tokenizer::tokenize_version(q, version)
        .into_iter()
        .collect();
    set.into_iter().collect()
}

/// Accumulates BM25 scores across postings lists.
#[derive(Debug)]
pub struct Bm25Accumulator {
    params: Bm25Params,
    stats: FtsStats,
    scores: HashMap<ObjectId, f64>,
}

impl Bm25Accumulator {
    pub fn new(stats: FtsStats, params: Bm25Params) -> Self {
        Bm25Accumulator {
            params,
            stats,
            scores: HashMap::new(),
        }
    }

    /// Add one term's postings (`doc_freq` from `FT$/{term}`).
    pub fn add_term<I: IntoIterator<Item = (ObjectId, FtPosting)>>(
        &mut self,
        doc_freq: u32,
        postings: I,
    ) {
        let w = idf(self.stats.doc_count, u64::from(doc_freq));
        let avgdl = self.stats.avgdl();
        for (id, p) in postings {
            *self.scores.entry(id).or_insert(0.0) +=
                term_score(p.tf, p.field_len, avgdl, w, self.params);
        }
    }

    /// Top `k` documents by descending score (ties broken by id).
    pub fn top_k(self, k: usize) -> Vec<(ObjectId, f64)> {
        let mut v: Vec<(ObjectId, f64)> = self.scores.into_iter().collect();
        v.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        v.truncate(k);
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idf_is_positive_and_monotone() {
        assert!(idf(100, 1) > idf(100, 50));
        assert!(idf(100, 100) > 0.0);
        assert!(idf(0, 0) > 0.0);
    }

    #[test]
    fn score_matches_reference_formula() {
        let p = Bm25Params { k1: 1.2, b: 0.75 };
        // N = 2, n_t = 1, tf = 1, |d| = 8, avgdl = 6.5
        let w = idf(2, 1);
        assert!((w - (1.0f64 + 1.5 / 1.5).ln()).abs() < 1e-12);
        let s = term_score(1, 8, 6.5, w, p);
        let expected = w * 2.2 / (1.0 + 1.2 * (0.25 + 0.75 * 8.0 / 6.5));
        assert!((s - expected).abs() < 1e-12);
        assert_eq!(term_score(0, 8, 6.5, w, p), 0.0);
        let d = Bm25Params::default();
        assert_eq!((d.k1, d.b), (0.6, 0.75));
        let s = term_score(3, 8, 6.5, w, d);
        let expected = w * 3.0 * 1.6 / (3.0 + 0.6 * (0.25 + 0.75 * 8.0 / 6.5));
        assert!((s - expected).abs() < 1e-12);
    }

    #[test]
    fn diff_tracks_added_removed_updated() {
        let a = DocTerms::analyze("checkout-api timeout is 10 seconds").unwrap();
        let b = DocTerms::analyze("checkout-api timeout timeout 30").unwrap();
        let d = diff(Some(&a), Some(&b));
        assert_eq!(d.doc_count_delta, 0);
        assert_eq!(d.total_tokens_delta, 0);
        assert_eq!(
            d.removed_terms,
            vec!["10".to_string(), "second".to_string()]
        );
        assert_eq!(
            d.added.iter().map(|x| x.0.as_str()).collect::<Vec<_>>(),
            vec!["30"]
        );
        assert_eq!(
            d.updated.iter().map(|x| x.0.as_str()).collect::<Vec<_>>(),
            vec!["timeout"]
        );
        let create = diff(None, Some(&a));
        assert_eq!(create.doc_count_delta, 1);
        assert_eq!(create.added.len(), 4);
        let delete = diff(Some(&a), None);
        assert_eq!(delete.doc_count_delta, -1);
        assert_eq!(delete.removed_terms.len(), 4);
        assert!(diff(Some(&a), Some(&a)).is_empty());
        assert!(DocTerms::analyze("the of and").is_none());
    }

    #[test]
    fn exact_rare_term_wins() {
        let docs = [
            ("checkout-api timeout is 10 seconds", 1u128),
            (
                "Alex increased checkout-api timeout to 30 seconds after ERR_504",
                2,
            ),
            ("payments-api latency dashboards", 3),
        ];
        let mut stats = FtsStats::default();
        let mut postings: BTreeMap<String, Vec<(ObjectId, FtPosting)>> = BTreeMap::new();
        for (text, n) in docs {
            let id = ObjectId::from_uuid(uuid::Uuid::from_u128(
                0x019a0000_0000_7000_8000_000000000000 | n,
            ))
            .unwrap();
            let dt = DocTerms::analyze(text).unwrap();
            stats = diff(None, Some(&dt)).apply_stats(stats);
            for t in dt.terms.keys() {
                postings
                    .entry(t.clone())
                    .or_default()
                    .push((id, dt.posting(t).unwrap()));
            }
        }
        let mut acc = Bm25Accumulator::new(stats, Bm25Params::default());
        for t in query_terms("ERR_504 timeout") {
            let p = postings.get(&t).cloned().unwrap_or_default();
            acc.add_term(p.len() as u32, p);
        }
        let top = acc.top_k(10);
        assert_eq!(top.len(), 2);
        assert!(top[0].0.as_string().ends_with('2'));
    }
}
