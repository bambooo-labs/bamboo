// SPDX-License-Identifier: Elastic-2.0
//! `bamboo-bench`: retrieval benchmark harness (crate `bamboo-bench`).
//!
//! Reads one JSON object per line (a question plus its timestamped documents,
//! as written by `bench/longmemeval/prepare.py`), loads the documents into a
//! fresh in-memory engine through ordinary Cypher writes, asks the question
//! through one of the memory procedures, and writes the ranked document ids.
//! Scoring is left to the benchmark's own tooling (`bench/longmemeval/score.py`
//! uses LongMemEval's `eval_utils.py`).
//!
//! ```text
//! bamboo-bench --input corpus_turn.jsonl --output ranks.jsonl --mode keyword
//! bamboo-bench --input corpus_turn.jsonl --output ranks.jsonl --mode recall \
//!           --embeddings emb.bin --hops 1 --as-of-query-time
//! ```

mod embeddings;
mod entities;

use anyhow::{bail, Context, Result};
use bamboo_core::config::BambooConfig;
use bamboo_core::model::Value;
use bamboo_core::ScopeSet;
use bamboo_engine::writer::WriterIdentity;
use bamboo_engine::{Engine, QueryRequest};
use clap::{Parser, ValueEnum};
use embeddings::Embeddings;
use futures::stream::{self, StreamExt};
use serde::{Deserialize, Serialize};
use slatedb::object_store::memory::InMemory;
use slatedb::object_store::ObjectStore;
use std::collections::BTreeMap;
use std::io::{BufRead, BufWriter, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum, Serialize)]
#[serde(rename_all = "lowercase")]
enum Mode {
    /// `memory.keyword`: BM25 only.
    Keyword,
    /// `memory.vector`: int8 vector scan only (needs `--embeddings`).
    Vector,
    /// `memory.recall`: RRF of BM25 and vectors (when `--embeddings` is
    /// given), graph expansion and time phrases (recency and confidence
    /// only with `--w-recency` / `--w-confidence`).
    Recall,
}

#[derive(Parser, Debug)]
#[command(
    name = "bamboo-bench",
    about = "Rank benchmark documents with bamboo's memory procedures"
)]
struct Args {
    /// Prepared questions (JSONL).
    #[arg(long)]
    input: PathBuf,
    /// Rankings (JSONL), one line per question, in input order.
    #[arg(long)]
    output: PathBuf,
    #[arg(long, value_enum, default_value = "keyword")]
    mode: Mode,
    /// Documents returned per question.
    #[arg(long, default_value_t = 50)]
    k: usize,
    /// Embedding cache written by `bench/longmemeval/embed_openai.py`.
    #[arg(long)]
    embeddings: Option<PathBuf>,
    /// `memory.recall` graph expansion depth (0..=2).
    #[arg(long, default_value_t = 1)]
    hops: u32,
    /// Pass the question time as `memory.recall`'s `as_of`, so recency is
    /// measured from when the question was asked rather than from today.
    #[arg(long)]
    as_of_query_time: bool,
    /// Like `--as-of-query-time`, but never before the question's last
    /// session: LongMemEval dates some sessions later on the question's day
    /// than the question, and an exact `as_of` would hide them. `as_of` is
    /// also the reference time for recency and for time phrases, so when a
    /// session is later than the question, "yesterday" or "two weeks ago" is
    /// resolved from that session's time rather than the question's.
    #[arg(long, conflicts_with = "as_of_query_time")]
    as_of_after_history: bool,
    /// `memory.recall` weight of the recency term (engine default 0).
    #[arg(long)]
    w_recency: Option<f64>,
    /// `memory.recall` weight of the confidence term (engine default 0).
    #[arg(long)]
    w_confidence: Option<f64>,
    /// `memory.recall` fusion weight of the keyword list (engine default 1).
    #[arg(long)]
    w_keyword: Option<f64>,
    /// `memory.recall` fusion weight of the vector list (engine default 3).
    #[arg(long)]
    w_vector: Option<f64>,
    /// `memory.recall` fusion `k` (engine default 60).
    #[arg(long)]
    rrf_k: Option<f64>,
    /// `memory.recall` recency half-life in days (engine default 30).
    #[arg(long)]
    half_life_days: Option<f64>,
    /// `memory.recall` weight of the time-window term for queries that name
    /// a time ("two weeks ago", "last month"); engine default 0.2.
    #[arg(long)]
    w_time: Option<f64>,
    /// `memory.recall` weight of the newest-first term for "latest" /
    /// "current" queries; engine default 0 (off).
    #[arg(long)]
    w_latest: Option<f64>,
    /// Turn off `memory.recall`'s time phrases (`time_phrases: false`).
    #[arg(long)]
    no_time_phrases: bool,
    /// Link each document to the names it mentions (`(:Fact)-[:MENTIONS]->
    /// (:Entity)`, rule-based, see `entities.rs`), so graph expansion has
    /// something to follow. Report such runs separately: the raw benchmark
    /// has no entities.
    #[arg(long)]
    entities: bool,
    /// `memory.recall` seeds expanded through the graph (engine default 8).
    #[arg(long)]
    n_seed: Option<usize>,
    /// `memory.recall` score kept per expansion hop (engine default 0.5).
    #[arg(long)]
    hop_decay: Option<f64>,
    /// `memory.recall` busiest entity crossed in one hop (engine default 4;
    /// 0 turns crossing off).
    #[arg(long)]
    entity_fanout: Option<usize>,
    /// `memory.recall` share of the best seed's score a fact reached through
    /// an entity gains (engine default 0.05).
    #[arg(long)]
    entity_decay: Option<f64>,
    /// `memory.recall` top seeds that cross entities (engine default 2).
    #[arg(long)]
    entity_seeds: Option<usize>,
    /// Only the first N questions.
    #[arg(long)]
    limit: Option<usize>,
    /// Questions processed concurrently (each in its own engine).
    #[arg(long, default_value_t = 4)]
    concurrency: usize,
    /// Documents per ingest statement.
    #[arg(long, default_value_t = 256)]
    batch: usize,
}

#[derive(Clone, Debug, Deserialize)]
struct Question {
    question_id: String,
    query: String,
    #[serde(default)]
    query_h: Option<String>,
    #[serde(default)]
    query_time: Option<String>,
    docs: Vec<Doc>,
}

#[derive(Clone, Debug, Deserialize)]
struct Doc {
    id: String,
    text: String,
    ts: String,
    #[serde(default)]
    h: Option<String>,
}

#[derive(Debug, Serialize)]
struct Ranked {
    question_id: String,
    mode: Mode,
    ranked_ids: Vec<String>,
    scores: Vec<f64>,
    ingest_ms: f64,
    query_ms: f64,
    /// What `--entities` extracted for this question; absent without it.
    #[serde(skip_serializing_if = "Option::is_none")]
    entities: Option<Extracted>,
}

/// The harness's own entity extraction for one question, reported apart
/// from recall so a gain can be traced to it.
#[derive(Debug, Default, Serialize)]
struct Extracted {
    /// Distinct names kept (each in at least two documents).
    names: usize,
    /// `MENTIONS` edges written.
    links: usize,
    /// Documents that mention at least one kept name.
    linked_ids: Vec<String>,
}

fn main() -> std::process::ExitCode {
    let args = Args::parse();
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("error: {e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    match rt.block_on(run(args)) {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e:#}");
            std::process::ExitCode::FAILURE
        }
    }
}

async fn run(args: Args) -> Result<()> {
    if args.mode == Mode::Vector && args.embeddings.is_none() {
        bail!("--mode vector needs --embeddings");
    }
    let emb = match &args.embeddings {
        Some(p) => Some(Arc::new(
            Embeddings::load(p).with_context(|| format!("loading {}", p.display()))?,
        )),
        None => None,
    };
    if let Some(e) = &emb {
        eprintln!("loaded {} embeddings of {} dims", e.len(), e.dims());
    }

    let reader = std::io::BufReader::new(
        std::fs::File::open(&args.input)
            .with_context(|| format!("opening {}", args.input.display()))?,
    );
    let mut questions = Vec::new();
    for (n, line) in reader.lines().enumerate() {
        if args.limit.is_some_and(|l| questions.len() >= l) {
            break;
        }
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let q: Question =
            serde_json::from_str(&line).with_context(|| format!("input line {}", n + 1))?;
        questions.push(q);
    }
    let total = questions.len();
    eprintln!("ranking {total} questions with {:?}", args.mode);

    let args = Arc::new(args);
    let mut out = BufWriter::new(
        std::fs::File::create(&args.output)
            .with_context(|| format!("creating {}", args.output.display()))?,
    );
    let started = Instant::now();
    let mut results = stream::iter(questions.into_iter().map(|q| {
        let args = args.clone();
        let emb = emb.clone();
        async move { rank_question(q, &args, emb.as_deref()).await }
    }))
    .buffered(args.concurrency.max(1));
    let mut done = 0usize;
    while let Some(r) = results.next().await {
        let r = r?;
        serde_json::to_writer(&mut out, &r)?;
        out.write_all(b"\n")?;
        done += 1;
        if done.is_multiple_of(50) || done == total {
            eprintln!("{done}/{total} ({:.1}s)", started.elapsed().as_secs_f64());
        }
    }
    out.flush()?;
    Ok(())
}

fn engine_config(dims: usize) -> BambooConfig {
    let mut cfg = BambooConfig::in_memory();
    cfg.engine.default_vec_dims = dims;
    cfg
}

async fn open_engine(cfg: &BambooConfig) -> Result<Engine> {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    Ok(Engine::open_writers(
        store,
        cfg,
        None,
        WriterIdentity {
            holder: "bamboo-bench".into(),
            endpoint: String::new(),
            lease_wait: Duration::from_secs(5),
        },
        &cfg.engine.partitions,
    )
    .await?)
}

fn vec_value(v: &[f32]) -> Value {
    Value::List(v.iter().map(|x| Value::Float(f64::from(*x))).collect())
}

fn lookup<'a>(emb: &'a Embeddings, h: Option<&str>, what: &str) -> Result<&'a [f32]> {
    let h = h.with_context(|| format!("{what} has no text hash (`h`)"))?;
    emb.get_hex(h)
        .with_context(|| format!("no embedding for {what} (hash {h})"))
}

/// The question time, or with `after_history` the later of it and the
/// question's newest session.
fn as_of(q: &Question, after_history: bool) -> Result<Option<String>> {
    let Some(t) = &q.query_time else {
        return Ok(None);
    };
    if !after_history {
        return Ok(Some(t.clone()));
    }
    let parse = |s: &str| {
        bamboo_core::model::parse_rfc3339(s).with_context(|| format!("bad timestamp {s:?}"))
    };
    let mut best = (parse(t)?, t.clone());
    for d in &q.docs {
        let at = parse(&d.ts)?;
        if at > best.0 {
            best = (at, d.ts.clone());
        }
    }
    Ok(Some(best.1))
}

async fn rank_question(q: Question, args: &Args, emb: Option<&Embeddings>) -> Result<Ranked> {
    let cfg = engine_config(emb.map_or(768, Embeddings::dims));
    let engine = open_engine(&cfg).await?;
    let scope = ScopeSet::new("bench");
    let run = |query: &str, params: BTreeMap<String, Value>| {
        engine.execute(
            &scope,
            QueryRequest {
                query: query.into(),
                params,
                ..QueryRequest::default()
            },
        )
    };

    // 1. Ingest: one statement per batch, each committing atomically.
    let t0 = Instant::now();
    let create = if emb.is_some() {
        "UNWIND $docs AS d CREATE (:Fact {cid: d.id, text: d.text, valid_from: d.ts, embedding: d.vec})"
    } else {
        "UNWIND $docs AS d CREATE (:Fact {cid: d.id, text: d.text, valid_from: d.ts})"
    };
    for chunk in q.docs.chunks(args.batch.max(1)) {
        let mut docs = Vec::with_capacity(chunk.len());
        for d in chunk {
            let mut m = BTreeMap::new();
            m.insert("id".to_string(), Value::String(d.id.clone()));
            m.insert("text".to_string(), Value::String(d.text.clone()));
            m.insert("ts".to_string(), Value::String(d.ts.clone()));
            if let Some(e) = emb {
                let v = lookup(e, d.h.as_deref(), &format!("document {}", d.id))?;
                m.insert("vec".to_string(), vec_value(v));
            }
            docs.push(Value::Map(m));
        }
        let mut p = BTreeMap::new();
        p.insert("docs".to_string(), Value::List(docs));
        run(create, p)
            .await
            .with_context(|| format!("ingesting question {}", q.question_id))?;
    }
    let entities = if args.entities {
        Some(link_entities(&q, &run).await?)
    } else {
        None
    };
    let ingest_ms = t0.elapsed().as_secs_f64() * 1e3;

    // 2. Query.
    let qvec = match emb {
        Some(e) => Some(lookup(
            e,
            q.query_h.as_deref(),
            &format!("question {}", q.question_id),
        )?),
        None => None,
    };
    let mut p = BTreeMap::new();
    p.insert("q".to_string(), Value::String(q.query.clone()));
    p.insert("k".to_string(), Value::Int(args.k as i64));
    p.insert("qv".to_string(), qvec.map_or(Value::Null, vec_value));
    let stmt = match args.mode {
        Mode::Keyword => {
            "CALL memory.keyword($q, $k) YIELD node, score RETURN node.cid AS id, score"
        }
        Mode::Vector => {
            "CALL memory.vector($qv, $k) YIELD node, score RETURN node.cid AS id, score"
        }
        Mode::Recall => {
            let mut o = BTreeMap::new();
            o.insert("k_kw".to_string(), Value::Int(args.k as i64));
            o.insert("k_vec".to_string(), Value::Int(args.k as i64));
            o.insert("limit".to_string(), Value::Int(args.k as i64));
            o.insert("hops".to_string(), Value::Int(i64::from(args.hops)));
            // Rank everything that qualifies; packing is not under test.
            o.insert("token_budget".to_string(), Value::Int(1 << 40));
            for (name, v) in [
                ("w_recency", args.w_recency),
                ("w_confidence", args.w_confidence),
                ("w_keyword", args.w_keyword),
                ("w_vector", args.w_vector),
                ("rrf_k", args.rrf_k),
                ("half_life_days", args.half_life_days),
                ("w_time", args.w_time),
                ("w_latest", args.w_latest),
            ] {
                if let Some(v) = v {
                    o.insert(name.to_string(), Value::Float(v));
                }
            }
            for (name, v) in [
                ("n_seed", args.n_seed),
                ("entity_fanout", args.entity_fanout),
                ("entity_seeds", args.entity_seeds),
            ] {
                if let Some(v) = v {
                    o.insert(name.to_string(), Value::Int(v as i64));
                }
            }
            for (name, v) in [
                ("hop_decay", args.hop_decay),
                ("entity_decay", args.entity_decay),
            ] {
                if let Some(v) = v {
                    o.insert(name.to_string(), Value::Float(v));
                }
            }
            if args.no_time_phrases {
                o.insert("time_phrases".to_string(), Value::Bool(false));
            }
            if args.as_of_query_time || args.as_of_after_history {
                if let Some(t) = as_of(&q, args.as_of_after_history)? {
                    o.insert("as_of".to_string(), Value::String(t));
                }
            }
            p.insert("opts".to_string(), Value::Map(o));
            "CALL memory.recall($q, $qv, $opts) YIELD fact, score RETURN fact.cid AS id, score"
        }
    };
    let t1 = Instant::now();
    let r = run(stmt, p)
        .await
        .with_context(|| format!("querying question {}", q.question_id))?;
    let query_ms = t1.elapsed().as_secs_f64() * 1e3;
    engine.close().await?;

    let mut ranked_ids = Vec::with_capacity(r.rows.len());
    let mut scores = Vec::with_capacity(r.rows.len());
    for row in &r.rows {
        let id = row
            .first()
            .and_then(|v| v.as_str())
            .context("result row without a document id")?;
        ranked_ids.push(id.to_string());
        scores.push(row.get(1).and_then(|v| v.as_f64()).unwrap_or(f64::NAN));
    }
    Ok(Ranked {
        question_id: q.question_id,
        mode: args.mode,
        ranked_ids,
        scores,
        ingest_ms,
        query_ms,
        entities,
    })
}

/// Create one `:Entity` per name the question's documents share and link
/// each document to the names it mentions.
async fn link_entities<F, Fut>(q: &Question, run: &F) -> Result<Extracted>
where
    F: Fn(&str, BTreeMap<String, Value>) -> Fut,
    Fut: std::future::Future<Output = bamboo_core::error::Result<bamboo_engine::QueryResponse>>,
{
    let texts: Vec<&str> = q.docs.iter().map(|d| d.text.as_str()).collect();
    let per_doc = entities::extract(&texts);
    // Dated like the documents, so an `as_of` at the question's time sees
    // them: a link when its document was written, an entity at its first
    // mention.
    let mut links = Vec::new();
    let mut first: BTreeMap<&str, (bamboo_core::model::Micros, &str)> = BTreeMap::new();
    for (d, names) in q.docs.iter().zip(&per_doc) {
        let at = bamboo_core::model::parse_rfc3339(&d.ts)
            .with_context(|| format!("timestamp of document {}", d.id))?;
        for n in names {
            let mut m = BTreeMap::new();
            m.insert("f".to_string(), Value::String(d.id.clone()));
            m.insert("e".to_string(), Value::String(n.clone()));
            m.insert("ts".to_string(), Value::String(d.ts.clone()));
            links.push(Value::Map(m));
            let e = first.entry(n.as_str()).or_insert((at, d.ts.as_str()));
            if at < e.0 {
                *e = (at, d.ts.as_str());
            }
        }
    }
    let extracted = Extracted {
        names: first.len(),
        links: links.len(),
        linked_ids: q
            .docs
            .iter()
            .zip(&per_doc)
            .filter(|(_, names)| !names.is_empty())
            .map(|(d, _)| d.id.clone())
            .collect(),
    };
    if links.is_empty() {
        return Ok(extracted);
    }
    let names = first
        .into_iter()
        .map(|(n, (_, ts))| {
            let mut m = BTreeMap::new();
            m.insert("name".to_string(), Value::String(n.to_string()));
            m.insert("ts".to_string(), Value::String(ts.to_string()));
            Value::Map(m)
        })
        .collect();
    let mut p = BTreeMap::new();
    p.insert("names".to_string(), Value::List(names));
    run(
        "UNWIND $names AS n CREATE (:Entity {name: n.name, valid_from: n.ts})",
        p,
    )
    .await
    .with_context(|| format!("creating entities for question {}", q.question_id))?;
    let mut p = BTreeMap::new();
    p.insert("links".to_string(), Value::List(links));
    run(
        "UNWIND $links AS l MATCH (f:Fact {cid: l.f}), (e:Entity {name: l.e}) \
         CREATE (f)-[:MENTIONS {valid_from: l.ts}]->(e)",
        p,
    )
    .await
    .with_context(|| format!("linking entities for question {}", q.question_id))?;
    Ok(extracted)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn question(docs: &[(&str, &str)]) -> Question {
        Question {
            question_id: "q1".into(),
            query: "where did I park the blue car".into(),
            query_h: Some("00".repeat(20)),
            query_time: Some("2023-05-30T23:40:00Z".into()),
            docs: docs
                .iter()
                .enumerate()
                .map(|(i, (id, text))| Doc {
                    id: (*id).into(),
                    text: (*text).into(),
                    ts: format!("2023-05-{:02}T10:00:00Z", 10 + i),
                    h: Some(format!("{:040x}", i + 1)),
                })
                .collect(),
        }
    }

    fn args(mode: Mode) -> Args {
        Args {
            input: PathBuf::new(),
            output: PathBuf::new(),
            mode,
            k: 10,
            embeddings: None,
            hops: 1,
            as_of_query_time: true,
            as_of_after_history: false,
            w_recency: None,
            w_confidence: None,
            w_keyword: None,
            w_vector: None,
            rrf_k: None,
            half_life_days: None,
            w_time: None,
            w_latest: None,
            no_time_phrases: false,
            entities: false,
            n_seed: None,
            hop_decay: None,
            entity_fanout: None,
            entity_decay: None,
            entity_seeds: None,
            limit: None,
            concurrency: 1,
            batch: 2,
        }
    }

    const DOCS: [(&str, &str); 4] = [
        ("s1_1", "I baked sourdough bread this weekend"),
        (
            "answer_s2_1",
            "I parked the blue car on level 3 of the garage",
        ),
        ("s3_1", "My sister visited from Ohio"),
        ("s4_1", "The red car needs new tires"),
    ];

    #[tokio::test]
    async fn keyword_mode_ranks_the_matching_turn_first() {
        let r = rank_question(question(&DOCS), &args(Mode::Keyword), None)
            .await
            .unwrap();
        assert_eq!(
            r.ranked_ids.first().map(String::as_str),
            Some("answer_s2_1")
        );
        assert!(
            !r.ranked_ids.contains(&"s3_1".to_string()),
            "no shared terms"
        );
        assert_eq!(r.ranked_ids.len(), r.scores.len());
        assert!(r.scores.windows(2).all(|w| w[0] >= w[1]), "{:?}", r.scores);
    }

    #[tokio::test]
    async fn recall_mode_works_without_embeddings() {
        let r = rank_question(question(&DOCS), &args(Mode::Recall), None)
            .await
            .unwrap();
        assert_eq!(
            r.ranked_ids.first().map(String::as_str),
            Some("answer_s2_1")
        );
    }

    #[tokio::test]
    async fn entities_let_recall_reach_sessions_about_the_same_name() {
        let docs = [
            (
                "s1",
                "I parked the blue car near Lakeside Mall this morning.",
            ),
            ("s2", "We had lunch at Lakeside Mall with Dana."),
            ("s3", "The weather is nice today."),
        ];
        let mut a = args(Mode::Recall);
        let plain = rank_question(question(&docs), &a, None).await.unwrap();
        assert!(!plain.ranked_ids.contains(&"s2".to_string()), "{plain:?}");
        a.entities = true;
        let linked = rank_question(question(&docs), &a, None).await.unwrap();
        assert_eq!(linked.ranked_ids.first().map(String::as_str), Some("s1"));
        assert!(linked.ranked_ids.contains(&"s2".to_string()), "{linked:?}");
        assert!(!linked.ranked_ids.contains(&"s3".to_string()));
        assert!(plain.entities.is_none());
        let x = linked.entities.as_ref().unwrap();
        assert_eq!((x.names, x.links), (1, 2), "{x:?}");
        assert_eq!(x.linked_ids, ["s1", "s2"]);
        // Crossing turned off: the entity is a dead end again.
        a.entity_fanout = Some(0);
        a.n_seed = Some(4);
        a.hop_decay = Some(0.5);
        let off = rank_question(question(&docs), &a, None).await.unwrap();
        assert_eq!(off.ranked_ids, plain.ranked_ids);
    }

    #[tokio::test]
    async fn as_of_after_history_keeps_sessions_dated_after_the_question() {
        let mut q = question(&DOCS);
        // The answer session is dated later on the question's day.
        q.docs[1].ts = "2023-05-31T08:00:00Z".into();
        q.query_time = Some("2023-05-31T07:00:00Z".into());
        assert_eq!(
            as_of(&q, true).unwrap().as_deref(),
            Some("2023-05-31T08:00:00Z")
        );
        assert_eq!(
            as_of(&q, false).unwrap().as_deref(),
            Some("2023-05-31T07:00:00Z")
        );
        let exact = rank_question(q.clone(), &args(Mode::Recall), None)
            .await
            .unwrap();
        assert!(!exact.ranked_ids.contains(&"answer_s2_1".to_string()));
        let mut a = args(Mode::Recall);
        a.as_of_query_time = false;
        a.as_of_after_history = true;
        let after = rank_question(q.clone(), &a, None).await.unwrap();
        assert_eq!(
            after.ranked_ids.first().map(String::as_str),
            Some("answer_s2_1")
        );
        q.query_time = None;
        assert_eq!(as_of(&q, true).unwrap(), None);
        q.query_time = Some("yesterday".into());
        assert!(as_of(&q, true).is_err());
    }

    #[tokio::test]
    async fn vector_and_hybrid_modes_use_the_embedding_cache() {
        // Unit vectors: the query points at document 2.
        let dims = 4;
        let mut e = Embeddings::with_dims(dims);
        e.insert_hex(&"00".repeat(20), vec![0.0, 1.0, 0.0, 0.0])
            .unwrap();
        for (i, v) in [
            [1.0, 0.0, 0.0, 0.0],
            [0.0, 1.0, 0.0, 0.0],
            [0.0, 0.0, 1.0, 0.0],
            [0.0, 0.0, 0.0, 1.0],
        ]
        .iter()
        .enumerate()
        {
            e.insert_hex(&format!("{:040x}", i + 1), v.to_vec())
                .unwrap();
        }
        let mut docs = DOCS;
        // No keyword overlap with the query any more: only vectors can find it.
        docs[1].1 = "level 3, next to the elevator";
        let r = rank_question(question(&docs), &args(Mode::Vector), Some(&e))
            .await
            .unwrap();
        assert_eq!(
            r.ranked_ids.first().map(String::as_str),
            Some("answer_s2_1")
        );
        assert!((r.scores[0] - 1.0).abs() < 0.02, "{:?}", r.scores);
        // Hybrid recall must still retrieve vector-only evidence. (It need not
        // rank it first here: with k larger than this 4-document corpus every
        // document also enters the vector list, and RRF rightly favours the
        // two documents that both branches return.)
        let r = rank_question(question(&docs), &args(Mode::Recall), Some(&e))
            .await
            .unwrap();
        assert!(
            r.ranked_ids.contains(&"answer_s2_1".to_string()),
            "{:?}",
            r.ranked_ids
        );
        let r_kw = rank_question(question(&docs), &args(Mode::Keyword), None)
            .await
            .unwrap();
        assert!(
            !r_kw.ranked_ids.contains(&"answer_s2_1".to_string()),
            "{:?}",
            r_kw.ranked_ids
        );
    }

    fn write_input(dir: &std::path::Path) -> PathBuf {
        let path = dir.join("in.jsonl");
        let line = |id: &str| {
            serde_json::json!({
                "question_id": id,
                "question_type": "single-session-user",
                "query": "where did I park the blue car",
                "query_time": "2023-05-30T23:40:00Z",
                "docs": DOCS.iter().map(|(i, t)| serde_json::json!({
                    "id": i, "text": t, "ts": "2023-05-20T02:21:00Z"
                })).collect::<Vec<_>>()
            })
            .to_string()
        };
        std::fs::write(
            &path,
            format!("{}\n\n{}\n{}\n", line("a"), line("b"), line("c")),
        )
        .unwrap();
        path
    }

    #[tokio::test]
    async fn run_writes_one_ranking_per_question_in_input_order() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = args(Mode::Keyword);
        a.input = write_input(dir.path());
        a.output = dir.path().join("out.jsonl");
        a.concurrency = 3;
        run(a).await.unwrap();
        let out = std::fs::read_to_string(dir.path().join("out.jsonl")).unwrap();
        let rows: Vec<serde_json::Value> = out
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let ids: Vec<&str> = rows
            .iter()
            .map(|r| r["question_id"].as_str().unwrap())
            .collect();
        assert_eq!(ids, ["a", "b", "c"]);
        assert_eq!(rows[0]["mode"], "keyword");
        assert_eq!(rows[0]["ranked_ids"][0], "answer_s2_1");
        assert!(rows[0]["ingest_ms"].as_f64().unwrap() >= 0.0);

        let mut a = args(Mode::Recall);
        a.input = write_input(dir.path());
        a.output = dir.path().join("out2.jsonl");
        a.limit = Some(2);
        a.w_recency = Some(0.0);
        a.half_life_days = Some(365.0);
        run(a).await.unwrap();
        let out = std::fs::read_to_string(dir.path().join("out2.jsonl")).unwrap();
        assert_eq!(out.lines().count(), 2);
    }

    #[tokio::test]
    async fn run_rejects_bad_setups() {
        let dir = tempfile::tempdir().unwrap();
        let mut a = args(Mode::Vector);
        a.input = write_input(dir.path());
        a.output = dir.path().join("o.jsonl");
        assert!(run(a)
            .await
            .unwrap_err()
            .to_string()
            .contains("--embeddings"));

        let mut a = args(Mode::Keyword);
        a.input = dir.path().join("missing.jsonl");
        a.output = dir.path().join("o.jsonl");
        assert!(format!("{:#}", run(a).await.unwrap_err()).contains("missing.jsonl"));

        let bad = dir.path().join("bad.jsonl");
        std::fs::write(&bad, "{\"question_id\": 1}\n").unwrap();
        let mut a = args(Mode::Keyword);
        a.input = bad;
        a.output = dir.path().join("o.jsonl");
        assert!(format!("{:#}", run(a).await.unwrap_err()).contains("input line 1"));

        let mut a = args(Mode::Keyword);
        a.input = write_input(dir.path());
        a.embeddings = Some(dir.path().join("nope.bin"));
        a.output = dir.path().join("o.jsonl");
        assert!(format!("{:#}", run(a).await.unwrap_err()).contains("nope.bin"));
    }

    #[tokio::test]
    async fn missing_embeddings_are_reported() {
        let e = Embeddings::with_dims(4);
        let err = rank_question(question(&DOCS), &args(Mode::Vector), Some(&e))
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("no embedding"), "{err:#}");
    }
}
