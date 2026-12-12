// SPDX-License-Identifier: Elastic-2.0
//! Hybrid recall: `memory.recall`, `memory.keyword`, `memory.vector`.
//!
//! Everything runs against **one** pinned read view (`DbSnapshot` on the
//! writer, `DbReader` checkpoint on readers):
//!
//! 1. **Seeds** (concurrently): BM25 over `FT/` postings (capped per term) and a
//!    SIMD `int8` scan over `VEC/`. Each branch keeps its top-k *visible*
//!    candidates — scope and temporal filters are applied before ranking so
//!    hidden objects never influence results.
//! 2. **Weighted RRF** fusion on the shared UUIDv7: an item at rank `r` of a
//!    list gains `w / (k + r)`, with the vector list weighted three times
//!    the keyword list and `k = 60` by default. Tied scores share a rank.
//! 3. **Expansion**: 1..=2 hops over `AO/`/`AI/` from the top `n_seed`
//!    seeds, following every edge type and skipping edges whose 17-byte hop
//!    header fails the temporal filter. Each hop keeps `hop_decay` of the
//!    score. From the top `entity_seeds` seeds, a hop that reaches an
//!    `:Entity` linking at most `entity_fanout` vertices goes on to that
//!    entity's facts within the same hop, so facts
//!    from different sessions about the same person, service or project
//!    reach each other; each gains `entity_decay` times the best seed that
//!    reaches it.
//! 4. **Rank**: `0.65·rrf̂` over `:Fact` candidates (recency and confidence
//!    are explicit options, 0 by default, and otherwise only break ties:
//!    higher confidence, then the newer fact), attaching entity context and
//!    `(:Episode)` provenance.
//!    When the query names a time ([`bamboo_index::timephrase`]: "last
//!    month", "two weeks ago", "before the migration"), facts whose valid
//!    interval overlaps that window are admitted even if superseded since, and
//!    `w_time · proximity` is added; "latest" / "current" adds `w_latest` times
//!    the fact's newness among the candidates. A query with no time phrase
//!    ranks exactly as without this step.
//! 5. **Pack** greedily into `token_budget` (`⌈bytes/4⌉`), skipping a fact
//!    linked `SAME_AS` to one already packed.

use crate::embed::VectorModel;
use crate::graph::{doc_freq, fts_header, get_vertex, hops, postings, Direction};
use crate::ivf::IvfSearch;
use crate::kv::{KvRead, ScanBudget};
use crate::procedures::FROM;
use bamboo_core::error::{BambooError, Result};
use bamboo_core::keys::{ivf_list_prefix, Key, P_VECTOR};
use bamboo_core::model::{format_micros, Micros, TemporalFilter, Value, VertexRecord};
use bamboo_core::{ObjectId, ScopeSet};
use bamboo_index::bm25::{query_terms, query_terms_version, Bm25Accumulator, Bm25Params};
use bamboo_index::fusion::{final_score, weighted_rrf_scored, RankWeights};
use bamboo_index::timephrase::{self, TimeIntent, TimeWindow};
use bamboo_index::vector::{encoded_model, QuantizedVec};
use std::collections::{BTreeMap, HashMap, HashSet};

/// Label of recallable memories.
pub const FACT_LABEL: &str = "Fact";
/// Label of entity context vertices.
pub const ENTITY_LABEL: &str = "Entity";
/// Label of provenance vertices.
pub const EPISODE_LABEL: &str = "Episode";

/// Score decay applied per expansion hop.
pub const HOP_DECAY: f64 = 0.5;
/// Maximum adjacency entries read per expanded vertex.
pub const MAX_HOPS_PER_VERTEX: usize = 256;
/// Hard cap on expansion depth.
pub const MAX_RECALL_HOPS: u32 = 2;

/// Tunables for `memory.recall` (all overridable from the Cypher options map).
#[derive(Clone, Debug, PartialEq)]
pub struct RecallOptions {
    pub k_kw: usize,
    pub k_vec: usize,
    pub n_seed: usize,
    pub hops: u32,
    /// `None` = current truth; `Some(t)` = as of `t`.
    pub as_of: Option<Micros>,
    pub token_budget: usize,
    pub max_postings_per_term: usize,
    /// Maximum facts returned (before budget packing).
    pub limit: usize,
    pub weights: RankWeights,
    /// Which stored vectors may be compared with the query vector. Set by
    /// the engine from its embedding model, never by callers.
    pub vector_model: VectorModel,
    /// Search the `VI/` index instead of scanning every vector. Set by the
    /// engine, never by callers.
    pub ivf: Option<IvfSearch>,
    /// Read time phrases in the query ("last month", "latest").
    pub time_phrases: bool,
    /// Weight of the time-window term when the query names a time.
    pub w_time: f64,
    /// Weight of the newest-first term when the query asks for the latest.
    pub w_latest: f64,
    /// Score kept per expansion hop (`HOP_DECAY` by default).
    pub hop_decay: f64,
    /// An expansion hop that reaches an `:Entity` continues to the entity's
    /// facts in the same hop when the entity links at most this many
    /// vertices; a busier entity is too generic to relate two facts. 0
    /// turns this off.
    pub entity_fanout: usize,
    /// Share of the best reaching seed's score that a fact found through an
    /// entity gains.
    pub entity_decay: f64,
    /// How many of the top seeds cross entities.
    pub entity_seeds: usize,
}

/// Default `w_time` (re-tuned with weighted fusion).
pub const DEFAULT_W_TIME: f64 = 0.2;
/// Default `w_latest`: off. Ranking the newest fact first scored no better
/// on the tuning questions; pass `w_latest` to turn it on.
pub const DEFAULT_W_LATEST: f64 = 0.0;
/// Default `entity_fanout`.
pub const DEFAULT_ENTITY_FANOUT: usize = 4;
/// Default `entity_decay`.
pub const DEFAULT_ENTITY_DECAY: f64 = 0.05;
/// Default `entity_seeds`.
pub const DEFAULT_ENTITY_SEEDS: usize = 2;

impl Default for RecallOptions {
    fn default() -> Self {
        RecallOptions {
            k_kw: 20,
            k_vec: 20,
            n_seed: 8,
            hops: 1,
            as_of: None,
            token_budget: 2_000,
            max_postings_per_term: 5_000,
            limit: 20,
            weights: RankWeights::default(),
            vector_model: VectorModel::UNCHECKED,
            ivf: None,
            time_phrases: true,
            w_time: DEFAULT_W_TIME,
            w_latest: DEFAULT_W_LATEST,
            hop_decay: HOP_DECAY,
            entity_fanout: DEFAULT_ENTITY_FANOUT,
            entity_decay: DEFAULT_ENTITY_DECAY,
            entity_seeds: DEFAULT_ENTITY_SEEDS,
        }
    }
}

fn opt_usize(m: &BTreeMap<String, Value>, k: &str, default: usize) -> Result<usize> {
    match m.get(k) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Int(i)) if *i >= 0 => Ok(usize::try_from(*i).unwrap_or(usize::MAX)),
        Some(other) => Err(BambooError::InvalidArgument(format!(
            "option `{k}` must be a non-negative integer, got {}",
            other.type_name()
        ))),
    }
}

/// 1-based ranks in a score-sorted list, with tied scores sharing a rank
/// ("1224"), as [`weighted_rrf_scored`] counts them.
fn shared_ranks(list: &[(ObjectId, f64)]) -> HashMap<ObjectId, usize> {
    let mut rank = 0;
    let mut out = HashMap::with_capacity(list.len());
    for (i, (id, s)) in list.iter().enumerate() {
        if i == 0 || list[i - 1].1 != *s {
            rank = i + 1;
        }
        out.insert(*id, rank);
    }
    out
}

/// A finite, non-negative number (ranking weights and the half-life). A
/// negative weight would invert its signal and a non-finite one would turn
/// every score into NaN, silently scrambling the ranking.
fn opt_f64(m: &BTreeMap<String, Value>, k: &str, default: f64) -> Result<f64> {
    match m.get(k) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => v
            .as_f64()
            .filter(|f| f.is_finite() && *f >= 0.0)
            .ok_or_else(|| {
                BambooError::InvalidArgument(format!(
                    "option `{k}` must be a finite, non-negative number"
                ))
            }),
    }
}

impl RecallOptions {
    /// Parse a Cypher options map; unknown keys are rejected.
    pub fn from_value(v: &Value, max_postings_default: usize) -> Result<Self> {
        let d = RecallOptions {
            max_postings_per_term: max_postings_default,
            ..RecallOptions::default()
        };
        let m = match v {
            Value::Null => return Ok(d),
            Value::Map(m) => m,
            other => {
                return Err(BambooError::InvalidArgument(format!(
                    "recall options must be a map, got {}",
                    other.type_name()
                )))
            }
        };
        const KNOWN: [&str; 23] = [
            "k_kw",
            "k_vec",
            "n_seed",
            "hops",
            "as_of",
            "token_budget",
            "max_postings_per_term",
            "limit",
            "w_rrf",
            "w_recency",
            "w_confidence",
            "half_life_days",
            "w_keyword",
            "w_vector",
            "rrf_k",
            "k",
            "time_phrases",
            "w_time",
            "hop_decay",
            "entity_fanout",
            "entity_decay",
            "entity_seeds",
            "w_latest",
        ];
        if let Some(bad) = m.keys().find(|k| !KNOWN.contains(&k.as_str())) {
            return Err(BambooError::InvalidArgument(format!(
                "unknown recall option `{bad}`"
            )));
        }
        let hops = opt_usize(m, "hops", 1)?;
        if hops > MAX_RECALL_HOPS as usize {
            return Err(BambooError::InvalidArgument(format!(
                "recall hops must be 0..={MAX_RECALL_HOPS}"
            )));
        }
        let as_of = match m.get("as_of") {
            None | Some(Value::Null) => None,
            Some(v) => Some(crate::graph::value_to_micros(v, "as_of")?),
        };
        let k = opt_usize(m, "k", 0)?;
        let time_phrases = match m.get("time_phrases") {
            None | Some(Value::Null) => d.time_phrases,
            Some(Value::Bool(b)) => *b,
            Some(other) => {
                return Err(BambooError::InvalidArgument(format!(
                    "option `time_phrases` must be a boolean, got {}",
                    other.type_name()
                )))
            }
        };
        let w_keyword = opt_f64(m, "w_keyword", d.weights.w_keyword)?;
        let w_vector = opt_f64(m, "w_vector", d.weights.w_vector)?;
        if w_keyword == 0.0 && w_vector == 0.0 {
            return Err(BambooError::InvalidArgument(
                "options `w_keyword` and `w_vector` cannot both be 0".into(),
            ));
        }
        Ok(RecallOptions {
            k_kw: opt_usize(m, "k_kw", if k > 0 { k } else { d.k_kw })?,
            k_vec: opt_usize(m, "k_vec", if k > 0 { k } else { d.k_vec })?,
            n_seed: opt_usize(m, "n_seed", d.n_seed)?,
            hops: u32::try_from(hops).unwrap_or(MAX_RECALL_HOPS),
            as_of,
            token_budget: opt_usize(m, "token_budget", d.token_budget)?,
            max_postings_per_term: opt_usize(m, "max_postings_per_term", d.max_postings_per_term)?,
            limit: opt_usize(m, "limit", d.limit)?,
            weights: RankWeights {
                w_rrf: opt_f64(m, "w_rrf", d.weights.w_rrf)?,
                w_recency: opt_f64(m, "w_recency", d.weights.w_recency)?,
                w_confidence: opt_f64(m, "w_confidence", d.weights.w_confidence)?,
                half_life_days: opt_f64(m, "half_life_days", d.weights.half_life_days)?,
                w_keyword,
                w_vector,
                rrf_k: opt_f64(m, "rrf_k", d.weights.rrf_k)?,
            },
            vector_model: d.vector_model,
            ivf: None,
            time_phrases,
            w_time: opt_f64(m, "w_time", d.w_time)?,
            w_latest: opt_f64(m, "w_latest", d.w_latest)?,
            hop_decay: opt_f64(m, "hop_decay", d.hop_decay)?.min(1.0),
            entity_fanout: opt_usize(m, "entity_fanout", d.entity_fanout)?.min(MAX_HOPS_PER_VERTEX),
            entity_decay: opt_f64(m, "entity_decay", d.entity_decay)?.min(1.0),
            entity_seeds: opt_usize(m, "entity_seeds", d.entity_seeds)?,
        })
    }

    pub fn temporal(&self) -> TemporalFilter {
        match self.as_of {
            Some(t) => TemporalFilter::AsOf(t),
            None => TemporalFilter::Current,
        }
    }
}

/// One recalled fact.
#[derive(Clone, Debug, PartialEq)]
pub struct RecallHit {
    pub record: VertexRecord,
    pub score: f64,
    pub rrf: f64,
    pub bm25_rank: Option<usize>,
    pub vec_rank: Option<usize>,
    /// Shortest expansion distance from a seed (0 = seed itself).
    pub graph_distance: Option<u32>,
    pub entities: Vec<String>,
    pub sources: Vec<String>,
    pub tokens: usize,
}

impl RecallHit {
    pub fn text(&self) -> &str {
        self.record.text().unwrap_or("")
    }

    /// Which retrieval paths produced this hit.
    pub fn via(&self) -> Vec<&'static str> {
        let mut v = Vec::new();
        if self.bm25_rank.is_some() {
            v.push("bm25");
        }
        if self.vec_rank.is_some() {
            v.push("vector");
        }
        if self.graph_distance.is_some_and(|d| d > 0) {
            v.push("graph");
        }
        v
    }

    /// Map form used for the Cypher `YIELD` columns and JSON output.
    pub fn to_value(&self) -> Value {
        let mut m = BTreeMap::new();
        m.insert("id".into(), Value::String(self.record.id.as_string()));
        m.insert("text".into(), Value::String(self.text().to_string()));
        m.insert("score".into(), Value::Float(self.score));
        m.insert("rrf".into(), Value::Float(self.rrf));
        m.insert("confidence".into(), Value::Float(self.record.confidence));
        m.insert(
            "valid_from".into(),
            Value::String(format_micros(self.record.valid_from)),
        );
        m.insert(
            "valid_to".into(),
            self.record
                .valid_to
                .map(|t| Value::String(format_micros(t)))
                .unwrap_or(Value::Null),
        );
        m.insert(
            "via".into(),
            Value::List(
                self.via()
                    .into_iter()
                    .map(|s| Value::String(s.into()))
                    .collect(),
            ),
        );
        m.insert(
            "entities".into(),
            Value::List(self.entities.iter().cloned().map(Value::String).collect()),
        );
        m.insert(
            "sources".into(),
            Value::List(self.sources.iter().cloned().map(Value::String).collect()),
        );
        m.insert("tokens".into(), Value::Int(self.tokens as i64));
        m.insert("owner".into(), Value::String(self.record.owner.clone()));
        m.insert(
            "created_at".into(),
            Value::String(format_micros(self.record.created_at)),
        );
        Value::Map(m)
    }
}

/// Result of a recall call.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RecallResult {
    pub hits: Vec<RecallHit>,
    pub tokens_used: usize,
    pub candidates: usize,
    pub vectors_scanned: usize,
    pub postings_scanned: usize,
}

/// Estimated token cost of a text (`⌈bytes / 4⌉`).
pub fn estimate_tokens(bytes: usize) -> usize {
    bytes.div_ceil(4)
}

/// Which versions recall admits: the call's temporal filter, widened by a
/// time window from the query to facts that were valid during it.
#[derive(Clone, Copy, Debug)]
struct Admit {
    temporal: TemporalFilter,
    now: Micros,
    /// `as_of`, or now.
    reference: Micros,
    window: Option<TimeWindow>,
}

impl Admit {
    fn new(temporal: TemporalFilter, now: Micros, reference: Micros) -> Self {
        Admit {
            temporal,
            now,
            reference,
            window: None,
        }
    }

    fn admits(&self, valid_from: Micros, valid_to: Option<Micros>) -> bool {
        self.temporal.admits(valid_from, valid_to, self.now)
            || self.window.is_some_and(|w| {
                // Superseded facts that were true during the window; never
                // facts from after the reference time.
                valid_to.is_some()
                    && valid_from <= self.reference
                    && w.overlaps(valid_from, valid_to)
            })
    }
}

/// Per-call vertex cache with visibility/temporal checks.
struct Visible<'a> {
    kv: &'a dyn KvRead,
    scope: &'a ScopeSet,
    admit: Admit,
    cache: HashMap<ObjectId, Option<VertexRecord>>,
}

impl<'a> Visible<'a> {
    fn new(kv: &'a dyn KvRead, scope: &'a ScopeSet, admit: Admit) -> Self {
        Visible {
            kv,
            scope,
            admit,
            cache: HashMap::new(),
        }
    }

    async fn get(&mut self, id: &ObjectId) -> Result<Option<VertexRecord>> {
        if let Some(v) = self.cache.get(id) {
            return Ok(v.clone());
        }
        let v = get_vertex(self.kv, id).await?.filter(|v| {
            self.scope.can_read(&v.visibility, &v.owner)
                && self.admit.admits(v.valid_from, v.valid_to)
        });
        self.cache.insert(*id, v.clone());
        Ok(v)
    }

    /// Keep the first `k` visible ids of a score-sorted list.
    async fn top_visible(
        &mut self,
        scored: Vec<(ObjectId, f64)>,
        k: usize,
    ) -> Result<Vec<(ObjectId, f64)>> {
        let mut out = Vec::with_capacity(k);
        for (id, s) in scored {
            if out.len() >= k {
                break;
            }
            if self.get(&id).await?.is_some() {
                out.push((id, s));
            }
        }
        Ok(out)
    }
}

/// BM25 branch: all scored candidates, descending (not yet visibility-filtered).
async fn bm25_candidates(
    kv: &dyn KvRead,
    text: &str,
    max_postings: usize,
    budget: &ScanBudget,
) -> Result<(Vec<(ObjectId, f64)>, usize)> {
    let (cands, scanned, _) = bm25_scan(kv, text, max_postings, budget).await?;
    Ok((cands, scanned))
}

/// [`bm25_candidates`], also returning each query term's document frequency.
async fn bm25_scan(
    kv: &dyn KvRead,
    text: &str,
    max_postings: usize,
    budget: &ScanBudget,
) -> Result<(Vec<(ObjectId, f64)>, usize, HashMap<String, u32>)> {
    // Analyze the query as the index was built: a store a writer has not yet
    // upgraded still holds unstemmed terms.
    let (version, stats) = fts_header(kv).await?;
    let terms = query_terms_version(text, version);
    let mut dfs = HashMap::new();
    if terms.is_empty() {
        return Ok((Vec::new(), 0, dfs));
    }
    let mut acc = Bm25Accumulator::new(stats, Bm25Params::default());
    let mut scanned = 0;
    for t in terms {
        let df = doc_freq(kv, &t).await?;
        dfs.insert(t.clone(), df);
        if df == 0 {
            continue;
        }
        let p = postings(kv, &t, max_postings).await?;
        scanned += p.len();
        budget.charge(p.len() as u64 + 1)?;
        acc.add_term(df, p);
    }
    Ok((acc.top_k(usize::MAX), scanned, dfs))
}

/// A query vector, the model that made it, and the index to search.
pub struct VectorQuery {
    pub vec: QuantizedVec,
    pub model: VectorModel,
    /// `None` scans every vector (the exact reference).
    pub ivf: Option<IvfSearch>,
}

impl VectorQuery {
    /// Normalize and quantize `v`, which must have `dims` components.
    pub fn new(v: &[f32], dims: usize, model: VectorModel) -> Result<Self> {
        Ok(VectorQuery {
            vec: quantize_query(v, dims)?,
            model,
            ivf: None,
        })
    }

    /// Search `ivf` instead of scanning every vector.
    pub fn with_index(mut self, ivf: Option<IvfSearch>) -> Self {
        self.ivf = ivf;
        self
    }
}

/// The `VEC/` entries to score: every one, or with the `VI/` index only
/// those listed in the clusters nearest the query.
async fn vector_entries(
    kv: &dyn KvRead,
    query: &VectorQuery,
    budget: &ScanBudget,
) -> Result<Vec<(ObjectId, Vec<u8>)>> {
    let mut out = Vec::new();
    match &query.ivf {
        None => {
            let entries = kv
                .scan_prefix(P_VECTOR, budget.remaining().saturating_add(1))
                .await?;
            budget.charge(entries.len() as u64)?;
            for (k, v) in entries {
                if let Key::Vector(id) | Key::VectorPiece { id, .. } = Key::decode(&k)? {
                    out.push((id, v.to_vec()));
                }
            }
        }
        Some(ix) => {
            let version = ix.version.v.version;
            let probe = ix.version.centroids.probe(&query.vec.to_f32(), ix.nprobe);
            for cluster in probe {
                let entries = kv
                    .scan_prefix(
                        &ivf_list_prefix(version, cluster)?,
                        budget.remaining().saturating_add(1),
                    )
                    .await?;
                budget.charge(entries.len() as u64)?;
                for (k, v) in entries {
                    if let Key::IvfEntry { id, .. } = Key::decode(&k)? {
                        out.push((id, v.to_vec()));
                    }
                }
            }
        }
    }
    Ok(out)
}

/// Vector branch: SIMD int8 dot product over the `VEC/` entries (all of
/// them, or those in the nearest `VI/` clusters).
///
/// Skips vectors from another embedding model (their scores would be
/// meaningless) and warns once per search, so keyword results and the
/// vectors already made with the current model keep working after a model
/// or prefix change, until `bamboo reembed` rebuilds the rest.
pub(crate) async fn vector_candidates(
    kv: &dyn KvRead,
    query: &VectorQuery,
    budget: &ScanBudget,
) -> Result<(Vec<(ObjectId, f64)>, usize)> {
    let entries = vector_entries(kv, query, budget).await?;
    let dims = query.vec.dims();
    // A long memory has one vector per piece and scores by its best piece.
    let mut best: HashMap<ObjectId, f64> = HashMap::with_capacity(entries.len());
    let mut foreign = 0usize;
    for (id, v) in &entries {
        let id = *id;
        if !query.model.accepts(encoded_model(v, dims)?) {
            foreign += 1;
            continue;
        }
        let score = f64::from(query.vec.dot_encoded(v)?);
        best.entry(id)
            .and_modify(|s| *s = s.max(score))
            .or_insert(score);
    }
    let mut scored: Vec<(ObjectId, f64)> = best.into_iter().collect();
    if foreign > 0 {
        tracing::warn!(
            "skipped {foreign} stored vector(s) made by a different embedding model or \
             prefix setting than the one configured now; run `bamboo reembed` to rebuild \
             them with the current model"
        );
    }
    scored.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    Ok((scored, entries.len()))
}

fn quantize_query(v: &[f32], dims: usize) -> Result<QuantizedVec> {
    if v.len() != dims {
        return Err(BambooError::InvalidArgument(format!(
            "query vector has {} dimensions, partition expects {dims}",
            v.len()
        )));
    }
    QuantizedVec::quantize_normalized(v)
}

/// `memory.keyword`: BM25 only, visible results.
pub async fn keyword(
    kv: &dyn KvRead,
    scope: &ScopeSet,
    text: &str,
    k: usize,
    temporal: TemporalFilter,
    max_postings: usize,
    budget: &ScanBudget,
) -> Result<Vec<(VertexRecord, f64)>> {
    let now = bamboo_core::model::now_micros();
    let (cands, _) = bm25_candidates(kv, text, max_postings, budget).await?;
    let mut vis = Visible::new(kv, scope, Admit::new(temporal, now, now));
    let top = vis.top_visible(cands, k).await?;
    collect_records(&mut vis, top).await
}

/// `memory.vector`: SIMD vector scan only, visible results.
pub async fn vector(
    kv: &dyn KvRead,
    scope: &ScopeSet,
    query: &VectorQuery,
    k: usize,
    temporal: TemporalFilter,
    budget: &ScanBudget,
) -> Result<Vec<(VertexRecord, f64)>> {
    let now = bamboo_core::model::now_micros();
    let (cands, _) = vector_candidates(kv, query, budget).await?;
    let mut vis = Visible::new(kv, scope, Admit::new(temporal, now, now));
    let top = vis.top_visible(cands, k).await?;
    collect_records(&mut vis, top).await
}

async fn collect_records(
    vis: &mut Visible<'_>,
    top: Vec<(ObjectId, f64)>,
) -> Result<Vec<(VertexRecord, f64)>> {
    let mut out = Vec::with_capacity(top.len());
    for (id, s) in top {
        if let Some(v) = vis.get(&id).await? {
            out.push((v, s));
        }
    }
    Ok(out)
}

/// `memory.recall`: hybrid BM25 + vector + graph recall.
pub async fn recall(
    kv: &dyn KvRead,
    scope: &ScopeSet,
    query_text: &str,
    query_vec: Option<&[f32]>,
    dims: usize,
    opts: &RecallOptions,
    budget: &ScanBudget,
) -> Result<RecallResult> {
    let now = bamboo_core::model::now_micros();
    let temporal = opts.temporal();
    let reference = opts.as_of.unwrap_or(now);
    let qv = match query_vec {
        Some(v) => Some(VectorQuery::new(v, dims, opts.vector_model)?.with_index(opts.ivf.clone())),
        None => None,
    };

    // 1. Seeds, concurrently.
    let bm25_branch = bm25_scan(kv, query_text, opts.max_postings_per_term, budget);
    let vec_branch = async {
        match &qv {
            Some(q) => vector_candidates(kv, q, budget).await,
            None => Ok((Vec::new(), 0)),
        }
    };
    let (bm, vc) = tokio::join!(bm25_branch, vec_branch);
    let (bm_all, postings_scanned, dfs) = bm?;
    let (vec_all, vectors_scanned) = vc?;

    // Time phrases: a window (resolving "before / after <event>" through
    // BM25) that widens admission and adds a ranking term.
    let mut admit = Admit::new(temporal, now, reference);
    let intent = match opts.time_phrases {
        true => timephrase::parse(query_text, reference),
        false => None,
    };
    let seeds = Seeds {
        bm_all,
        vec_all,
        postings_scanned,
        vectors_scanned,
    };
    let Some(t) = &intent else {
        return rank(kv, scope, admit, None, seeds, opts, reference, budget).await;
    };
    // Placing an event bound is optional: if the lookup, or the rest of the
    // recall with the window it gives, would run out of scan budget, the keys
    // charged from here on are given back and the recall runs without the
    // window, at exactly the cost of a recall without the time phrase.
    let mark = budget.used();
    let (window, scanned) = match time_window(
        kv,
        scope,
        admit,
        t,
        &dfs,
        opts.max_postings_per_term,
        budget,
    )
    .await
    {
        Err(BambooError::ResourceLimit(_)) if t.window.is_none() => {
            budget.rewind(mark);
            (None, 0)
        }
        r => r?,
    };
    if window.is_none() || t.window.is_some() {
        admit.window = window;
        let mut seeds = seeds;
        seeds.postings_scanned += scanned;
        return rank(kv, scope, admit, Some(t), seeds, opts, reference, budget).await;
    }
    let mut with_window = seeds.clone();
    with_window.postings_scanned += scanned;
    admit.window = window;
    match rank(
        kv,
        scope,
        admit,
        Some(t),
        with_window,
        opts,
        reference,
        budget,
    )
    .await
    {
        Err(BambooError::ResourceLimit(_)) => {
            budget.rewind(mark);
            admit.window = None;
            rank(kv, scope, admit, Some(t), seeds, opts, reference, budget).await
        }
        r => r,
    }
}

/// What the seeding stage of [`recall`] found.
#[derive(Clone)]
struct Seeds {
    bm_all: Vec<(ObjectId, f64)>,
    vec_all: Vec<(ObjectId, f64)>,
    postings_scanned: usize,
    vectors_scanned: usize,
}

/// Stages 2 to 5 of [`recall`]: fuse the seeds, expand, rank and pack.
#[allow(clippy::too_many_arguments)]
async fn rank(
    kv: &dyn KvRead,
    scope: &ScopeSet,
    admit: Admit,
    intent: Option<&TimeIntent>,
    seeds: Seeds,
    opts: &RecallOptions,
    reference: Micros,
    budget: &ScanBudget,
) -> Result<RecallResult> {
    let Seeds {
        bm_all,
        vec_all,
        postings_scanned,
        vectors_scanned,
    } = seeds;
    let mut vis = Visible::new(kv, scope, admit);
    let bm_top = vis.top_visible(bm_all, opts.k_kw).await?;
    let vec_top = vis.top_visible(vec_all, opts.k_vec).await?;
    // Reported ranks follow fusion: tied scores share a rank.
    let bm_rank = shared_ranks(&bm_top);
    let vec_rank = shared_ranks(&vec_top);

    // 2. Weighted RRF on the shared UUIDv7. When every list that returned
    //    something has weight 0 (`w_keyword: 0` without a query vector, say),
    //    those lists count equally rather than the recall coming back empty.
    let w = &opts.weights;
    let (mut w_kw, mut w_vec) = (w.w_keyword, w.w_vector);
    let weight_of = |list: &[(ObjectId, f64)], w: f64| if list.is_empty() { 0.0 } else { w };
    if weight_of(&bm_top, w_kw) == 0.0 && weight_of(&vec_top, w_vec) == 0.0 {
        (w_kw, w_vec) = (1.0, 1.0);
    }
    let fused = weighted_rrf_scored(
        &[(bm_top.as_slice(), w_kw), (vec_top.as_slice(), w_vec)],
        w.rrf_k,
    );
    let mut score: HashMap<ObjectId, f64> = fused.iter().cloned().collect();
    let mut distance: HashMap<ObjectId, u32> = fused.iter().map(|(id, _)| (*id, 0)).collect();

    // 3. Bounded graph expansion from the top seeds. A hop that reaches an
    //    `:Entity` goes on to the entity's other facts within the same hop,
    //    so facts about the same person, service or project, recorded in
    //    different sessions, are one hop apart. Such a fact gains
    //    `entity_decay` times the best seed that reaches it: fused scores
    //    are close together, so a sum over seeds would outrank the direct
    //    matches. With crossing on, entities are passed through only that
    //    way: a second hop does not expand an `:Entity`, or the facts of an
    //    entity next to a weaker seed would gain `hop_decay²` and outrank
    //    those crossed from the best seeds.
    let crossing = opts.entity_fanout > 0;
    let mut frontier: Vec<(ObjectId, f64)> = fused.iter().take(opts.n_seed).cloned().collect();
    let mut expanded: HashSet<ObjectId> = HashSet::new();
    let mut entity_facts: HashMap<ObjectId, Option<Vec<ObjectId>>> = HashMap::new();
    for level in 1..=opts.hops.min(MAX_RECALL_HOPS) {
        let mut next = Vec::new();
        let mut bridged: HashMap<ObjectId, f64> = HashMap::new();
        // Facts reached directly at this level, and the vertices expanded:
        // neither gains again through an entity.
        let mut direct: HashSet<ObjectId> = frontier.iter().map(|(id, _)| *id).collect();
        for (i, (id, parent_score)) in frontier.iter().enumerate() {
            // Only the best seeds cross entities: weaker ones would credit
            // facts that merely share a name with an off-topic match.
            let crosses = level == 1 && i < opts.entity_seeds && crossing;
            if !expanded.insert(*id) {
                continue;
            }
            if level > 1
                && crossing
                && vis
                    .get(id)
                    .await?
                    .is_some_and(|v| v.has_label(ENTITY_LABEL))
            {
                continue;
            }
            let adj = hops(kv, id, Direction::Both, &[], MAX_HOPS_PER_VERTEX).await?;
            budget.charge(adj.len() as u64)?;
            let propagated = parent_score * opts.hop_decay;
            let mut entities = Vec::new();
            for h in adj {
                if !admit.admits(h.header.valid_from, h.header.valid_to) {
                    continue;
                }
                let Some(n) = vis.get(&h.neighbor).await? else {
                    continue;
                };
                direct.insert(h.neighbor);
                if crosses && n.has_label(ENTITY_LABEL) {
                    entities.push(h.neighbor);
                }
                reach(
                    &mut score,
                    &mut distance,
                    &mut next,
                    h.neighbor,
                    level,
                    propagated,
                );
            }
            for e in entities {
                if let std::collections::hash_map::Entry::Vacant(slot) = entity_facts.entry(e) {
                    slot.insert(
                        facts_of_entity(kv, &mut vis, admit, &e, opts.entity_fanout, budget)
                            .await?,
                    );
                }
                let Some(Some(facts)) = entity_facts.get(&e) else {
                    continue;
                };
                let gain = parent_score * opts.entity_decay;
                for f in facts {
                    let b = bridged.entry(*f).or_insert(0.0);
                    *b = b.max(gain);
                }
            }
        }
        let mut bridged: Vec<(ObjectId, f64)> = bridged
            .into_iter()
            .filter(|(f, _)| !direct.contains(f))
            .collect();
        bridged.sort_by_key(|a| a.0);
        for (f, gain) in bridged {
            reach(&mut score, &mut distance, &mut next, f, level, gain);
        }
        frontier = next;
    }

    // 4. Rank :Fact candidates. Relevance is relative to the best fact:
    //    entities and other context vertices can collect more score than
    //    any fact during expansion, and must not shrink every fact's share.
    let mut facts: Vec<(VertexRecord, f64)> = Vec::new();
    for (id, s) in &score {
        let Some(v) = vis.get(id).await? else {
            continue;
        };
        if v.has_label(FACT_LABEL) {
            facts.push((v, *s));
        }
    }
    let max_rrf = facts.iter().map(|(_, s)| *s).fold(0.0, f64::max);
    let mut ranked: Vec<(VertexRecord, f64, f64)> = Vec::new();
    for (v, s) in facts {
        let rrf_norm = if max_rrf > 0.0 { s / max_rrf } else { 0.0 };
        // Recency is closeness to the time asked about: the query's window
        // when it names one, the reference time otherwise.
        let age = match admit.window {
            Some(w) => w.gap(v.valid_from, v.valid_to),
            None => reference - v.valid_from,
        };
        let age_days = age as f64 / timephrase::DAY as f64;
        let mut f = final_score(rrf_norm, age_days, v.confidence, &opts.weights);
        if let Some(w) = admit.window {
            f += opts.w_time * w.proximity(v.valid_from, v.valid_to);
        }
        ranked.push((v, f, s));
    }
    if intent.is_some_and(|t| t.prefer_latest) {
        prefer_latest(&mut ranked, opts.w_latest);
    }
    // Ties: higher confidence, then the newer fact.
    ranked.sort_by(|a, b| {
        b.1.total_cmp(&a.1)
            .then(b.0.confidence.total_cmp(&a.0.confidence))
            .then(b.0.valid_from.cmp(&a.0.valid_from))
            .then(a.0.id.cmp(&b.0.id))
    });
    let candidates = ranked.len();

    // 5. Context + provenance, then greedy token packing. A memory linked
    //    `SAME_AS` to one already returned says the same thing: skip it. With
    //    a time window, superseded facts come back too, so a fact linked
    //    `SUPERSEDES` to a returned one with the same text is skipped as well
    //    (consolidation closes the older of two identical facts that way).
    let mut hits = Vec::new();
    let mut used = 0usize;
    let mut returned: HashMap<ObjectId, Option<String>> = HashMap::new();
    let twin_types = match admit.window {
        Some(_) => vec![
            crate::consolidate::SAME_AS.to_string(),
            crate::procedures::SUPERSEDES.to_string(),
        ],
        None => vec![crate::consolidate::SAME_AS.to_string()],
    };
    for (v, f, s) in ranked {
        if hits.len() >= opts.limit {
            break;
        }
        let twin = hops(kv, &v.id, Direction::Both, &twin_types, MAX_HOPS_PER_VERTEX)
            .await?
            .iter()
            .any(|h| match returned.get(&h.neighbor) {
                None => false,
                Some(text) if h.rel_type == crate::procedures::SUPERSEDES => {
                    text.is_some() && text.as_deref() == v.text()
                }
                Some(_) => admit.admits(h.header.valid_from, h.header.valid_to),
            });
        if twin {
            continue;
        }
        let (entities, sources) = context(kv, &mut vis, &v).await?;
        let bytes =
            v.text().map(str::len).unwrap_or(0) + sources.iter().map(String::len).sum::<usize>();
        let tokens = estimate_tokens(bytes);
        if used + tokens > opts.token_budget {
            continue;
        }
        used += tokens;
        returned.insert(v.id, v.text().map(str::to_string));
        hits.push(RecallHit {
            bm25_rank: bm_rank.get(&v.id).copied(),
            vec_rank: vec_rank.get(&v.id).copied(),
            graph_distance: distance.get(&v.id).copied(),
            record: v,
            score: f,
            rrf: s,
            entities,
            sources,
            tokens,
        });
    }
    Ok(RecallResult {
        hits,
        tokens_used: used,
        candidates,
        vectors_scanned,
        postings_scanned,
    })
}

/// The window a time phrase names, and the postings scanned to place it. An
/// event bound ("before the migration") is placed at the `valid_from` of the
/// best BM25 match for the event's words among the facts the caller can
/// see; no match, no window. The lookup is optional: when its postings might
/// not fit in what is left of the scan budget, the event is dropped instead
/// of failing the recall.
async fn time_window(
    kv: &dyn KvRead,
    scope: &ScopeSet,
    admit: Admit,
    t: &TimeIntent,
    dfs: &HashMap<String, u32>,
    max_postings: usize,
    budget: &ScanBudget,
) -> Result<(Option<TimeWindow>, usize)> {
    if let Some(w) = t.window {
        return Ok((Some(w), 0));
    }
    let Some(e) = &t.event else {
        return Ok((None, 0));
    };
    if bm25_cost(&e.words, dfs, max_postings) > budget.remaining() as u64 {
        return Ok((None, 0));
    }
    let (cands, scanned) = bm25_candidates(kv, &e.words, max_postings, budget).await?;
    let mut vis = Visible::new(kv, scope, admit);
    for (id, _) in cands.into_iter().take(EVENT_LOOKUP) {
        if let Some(v) = vis.get(&id).await? {
            if v.has_label(FACT_LABEL) {
                return Ok((e.window(v.valid_from, admit.reference), scanned));
            }
        }
    }
    Ok((None, scanned))
}

/// An upper bound on what [`bm25_candidates`] charges for `text`, from the
/// document frequencies `dfs` the query's own BM25 pass read (the event's
/// words come from the query, so no reads are needed; a term not among them
/// counts as `max_postings`): per term, its postings and two more keys,
/// counted twice because `kv` may charge the same keys as it reads them;
/// plus the term statistics and the facts examined afterwards.
fn bm25_cost(text: &str, dfs: &HashMap<String, u32>, max_postings: usize) -> u64 {
    let mut cost = 2 + EVENT_LOOKUP as u64;
    for t in query_terms(text) {
        let df = dfs.get(&t).map_or(max_postings as u64, |d| u64::from(*d));
        if df > 0 {
            cost += 2 * (df.min(max_postings as u64) + 2);
        }
    }
    cost
}

/// Credit `id`, reached at expansion `level`, with `s`.
fn reach(
    score: &mut HashMap<ObjectId, f64>,
    distance: &mut HashMap<ObjectId, u32>,
    next: &mut Vec<(ObjectId, f64)>,
    id: ObjectId,
    level: u32,
    s: f64,
) {
    distance
        .entry(id)
        .and_modify(|d| *d = (*d).min(level))
        .or_insert(level);
    *score.entry(id).or_insert(0.0) += s;
    next.push((id, s));
}

/// The visible `:Fact` neighbours of entity `e` over live edges, or `None`
/// when `e` links more than `fanout` distinct vertices. Only what the caller
/// may see counts: edges outside the time filter and vertices of other
/// scopes neither make an entity busy nor reveal that they exist. An entity
/// with more than [`MAX_HOPS_PER_VERTEX`] edges is always busy, since the
/// rest is never read.
async fn facts_of_entity(
    kv: &dyn KvRead,
    vis: &mut Visible<'_>,
    admit: Admit,
    e: &ObjectId,
    fanout: usize,
    budget: &ScanBudget,
) -> Result<Option<Vec<ObjectId>>> {
    let adj = hops(kv, e, Direction::Both, &[], MAX_HOPS_PER_VERTEX + 1).await?;
    budget.charge(adj.len() as u64)?;
    if adj.len() > MAX_HOPS_PER_VERTEX {
        return Ok(None);
    }
    let mut seen: HashSet<ObjectId> = HashSet::new();
    let mut out = Vec::new();
    for h in adj {
        if !admit.admits(h.header.valid_from, h.header.valid_to) || seen.contains(&h.neighbor) {
            continue;
        }
        let Some(v) = vis.get(&h.neighbor).await? else {
            continue;
        };
        seen.insert(h.neighbor);
        if seen.len() > fanout {
            return Ok(None);
        }
        if v.has_label(FACT_LABEL) {
            out.push(h.neighbor);
        }
    }
    Ok(Some(out))
}

/// BM25 matches examined when placing an event bound.
const EVENT_LOOKUP: usize = 64;

/// "latest" / "current": add `w · newness`, where newness runs from 0 for
/// the oldest candidate to 1 for the newest (by `valid_from`).
fn prefer_latest(ranked: &mut [(VertexRecord, f64, f64)], w: f64) {
    let lo = ranked.iter().map(|r| r.0.valid_from).min();
    let hi = ranked.iter().map(|r| r.0.valid_from).max();
    let (Some(lo), Some(hi)) = (lo, hi) else {
        return;
    };
    if hi <= lo {
        return;
    }
    let span = (hi - lo) as f64;
    for r in ranked.iter_mut() {
        r.1 += w * (r.0.valid_from - lo) as f64 / span;
    }
}

/// Names of 1-hop `:Entity` neighbours and `source_uri`s of `[:FROM]->(:Episode)`.
async fn context(
    kv: &dyn KvRead,
    vis: &mut Visible<'_>,
    v: &VertexRecord,
) -> Result<(Vec<String>, Vec<String>)> {
    let admit = vis.admit;
    let mut entities = Vec::new();
    let mut sources = Vec::new();
    for h in hops(kv, &v.id, Direction::Both, &[], MAX_HOPS_PER_VERTEX).await? {
        // Provenance is historical: keep it even if the FROM edge was closed.
        let is_from = h.outgoing && h.rel_type == FROM;
        if !is_from && !admit.admits(h.header.valid_from, h.header.valid_to) {
            continue;
        }
        if is_from {
            // Episodes are checked for scope only: provenance predates any as_of.
            let Some(n) = get_vertex(kv, &h.neighbor).await? else {
                continue;
            };
            if !vis.scope.can_read(&n.visibility, &n.owner) || !n.has_label(EPISODE_LABEL) {
                continue;
            }
            if let Some(Value::String(uri)) = n.properties.get("source_uri") {
                if !sources.contains(uri) {
                    sources.push(uri.clone());
                }
            }
            continue;
        }
        let Some(n) = vis.get(&h.neighbor).await? else {
            continue;
        };
        if n.has_label(ENTITY_LABEL) {
            if let Some(Value::String(name)) = n.properties.get("name") {
                if !entities.contains(name) {
                    entities.push(name.clone());
                }
            }
        }
    }
    entities.sort();
    sources.sort();
    Ok((entities, sources))
}
