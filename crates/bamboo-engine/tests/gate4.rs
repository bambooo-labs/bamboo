// SPDX-License-Identifier: Elastic-2.0
//! Gate 4 exit criteria — `memory.recall` ablations:
//! (a) exact error codes win via BM25, (b) zero-overlap paraphrases win via
//! the vector branch, (c) 1-hop entity context and 2-hop graph expansion,
//! (d) superseded facts hidden now but returned `as_of` before invalidation.

use bamboo_core::config::EngineConfig;
use bamboo_core::model::{parse_rfc3339, Micros, Value, Visibility};
use bamboo_core::{ObjectId, ScopeSet};
use bamboo_engine::graph::{GraphTx, NewEdge, NewVertex};
use bamboo_engine::kv::{KvRead, ScanBudget};
use bamboo_engine::procedures::invalidate;
use bamboo_engine::reader::PartitionReader;
use bamboo_engine::recall::{keyword, recall, vector, RecallOptions, RecallResult};
use bamboo_engine::writer::{Begin, PartitionWriter, WriterIdentity};
use slatedb::object_store::memory::InMemory;
use slatedb::object_store::ObjectStore;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

const DIMS: usize = 16;

struct Rng(u64);
impl Rng {
    fn f(&mut self) -> f32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        ((self.0 >> 11) as f64 / (1u64 << 53) as f64 * 2.0 - 1.0) as f32
    }
    fn vec(&mut self) -> Vec<f32> {
        (0..DIMS).map(|_| self.f()).collect()
    }
}

fn emb(v: &[f32]) -> Value {
    Value::List(v.iter().map(|x| Value::Float(f64::from(*x))).collect())
}

struct Corpus {
    writer: Arc<PartitionWriter>,
    store: Arc<dyn ObjectStore>,
    f1: ObjectId,
    f2: ObjectId,
    f4: ObjectId,
    f5: ObjectId,
    secret: ObjectId,
    e4: Vec<f32>,
    day2: Micros,
}

async fn fact(
    tx: &mut GraphTx,
    text: &str,
    e: &[f32],
    from: Micros,
    owner: &str,
    vis: Visibility,
) -> ObjectId {
    let mut nv = NewVertex::new(owner)
        .label("Fact")
        .visibility(vis)
        .prop("text", Value::String(text.into()))
        .prop("embedding", emb(e));
    nv.valid_from = Some(from);
    nv.confidence = 0.9;
    tx.create_vertex(nv).await.unwrap().id
}

async fn node(tx: &mut GraphTx, label: &str, key: &str, val: &str, from: Micros) -> ObjectId {
    let mut nv = NewVertex::new("ingest-bot")
        .label(label)
        .visibility(Visibility::Company)
        .prop(key, Value::String(val.into()));
    nv.valid_from = Some(from);
    tx.create_vertex(nv).await.unwrap().id
}

async fn link(tx: &mut GraphTx, src: ObjectId, t: &str, dst: ObjectId, from: Micros) {
    tx.create_edge(NewEdge {
        src,
        dst,
        rel_type: t.into(),
        properties: BTreeMap::new(),
        owner: "ingest-bot".into(),
        valid_from: Some(from),
        valid_to: None,
    })
    .await
    .unwrap();
}

async fn corpus() -> Corpus {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let cfg = EngineConfig {
        default_vec_dims: DIMS,
        manifest_poll_ms: 20,
        ..EngineConfig::default()
    };
    let writer = PartitionWriter::open(
        store.clone(),
        "part-01",
        &cfg,
        None,
        WriterIdentity {
            holder: "w".into(),
            endpoint: String::new(),
            lease_wait: Duration::from_secs(5),
        },
    )
    .await
    .unwrap();
    let day1 = parse_rfc3339("2026-11-18T09:00:00Z").unwrap();
    let day2 = parse_rfc3339("2026-11-19T14:30:00Z").unwrap();
    let mut rng = Rng(0xDEADBEEF);
    let Begin::Fresh(mut t) = writer.begin(None).await.unwrap() else {
        panic!()
    };
    let tx = &mut t.tx;
    let co = Visibility::Company;
    let checkout = node(tx, "Entity", "name", "checkout-api", day1).await;
    let alex = node(tx, "Entity", "name", "Alex", day1).await;
    let payments = node(tx, "Entity", "name", "payments-api", day1).await;
    let ep1 = node(tx, "Episode", "source_uri", "slack://eng-ops/p1", day1).await;
    let ep2 = node(tx, "Episode", "source_uri", "jira://OPS-482", day2).await;

    let f1 = fact(
        tx,
        "checkout-api timeout is 10 seconds",
        &rng.vec(),
        day1,
        "ingest-bot",
        co.clone(),
    )
    .await;
    link(tx, f1, "ABOUT", checkout, day1).await;
    link(tx, f1, "FROM", ep1, day1).await;
    let f2 = fact(
        tx,
        "Alex increased checkout-api timeout to 30 seconds after ERR_504",
        &rng.vec(),
        day2,
        "ingest-bot",
        co.clone(),
    )
    .await;
    link(tx, f2, "ABOUT", checkout, day2).await;
    link(tx, f2, "ABOUT", alex, day2).await;
    link(tx, f2, "FROM", ep2, day2).await;
    let f3 = fact(
        tx,
        "payments-api uses idempotency tokens for retries",
        &rng.vec(),
        day1,
        "ingest-bot",
        co.clone(),
    )
    .await;
    link(tx, f3, "ABOUT", payments, day1).await;
    let e4 = rng.vec();
    let f4 = fact(
        tx,
        "Deployments are paused starting Friday",
        &e4,
        day1,
        "ingest-bot",
        co.clone(),
    )
    .await;
    let f5 = fact(
        tx,
        "Alex owns the on-call rotation this week",
        &rng.vec(),
        day1,
        "ingest-bot",
        co.clone(),
    )
    .await;
    link(tx, f5, "ABOUT", alex, day1).await;
    for i in 0..30 {
        fact(
            tx,
            &format!("note {i} about the logging pipeline retention"),
            &rng.vec(),
            day1,
            "ingest-bot",
            co.clone(),
        )
        .await;
    }
    let secret = fact(
        tx,
        "mallory private ERR_504 workaround credentials",
        &e4,
        day2,
        "mallory",
        Visibility::Private,
    )
    .await;
    writer.commit(t, "{}".into()).await.unwrap();

    let Begin::Fresh(mut t) = writer.begin(None).await.unwrap() else {
        panic!()
    };
    invalidate(&mut t.tx, &ScopeSet::admin("ops"), f1, f2, Some(day2))
        .await
        .unwrap();
    writer.commit(t, "{}".into()).await.unwrap();
    Corpus {
        writer,
        store,
        f1,
        f2,
        f4,
        f5,
        secret,
        e4,
        day2,
    }
}

fn agent() -> ScopeSet {
    ScopeSet::new("ticket-agent").with_company()
}

async fn run(kv: &dyn KvRead, q: &str, v: Option<&[f32]>, opts: RecallOptions) -> RecallResult {
    recall(kv, &agent(), q, v, DIMS, &opts, &ScanBudget::unlimited())
        .await
        .unwrap()
}

fn ids(r: &RecallResult) -> Vec<ObjectId> {
    r.hits.iter().map(|h| h.record.id).collect()
}

#[tokio::test]
async fn a_exact_error_code_wins_via_bm25() {
    let c = corpus().await;
    let snap = c.writer.snapshot().unwrap();
    let noise = Rng(99).vec();
    let r = run(
        snap.as_ref(),
        "ERR_504",
        Some(&noise),
        RecallOptions::default(),
    )
    .await;
    let top = &r.hits[0];
    assert_eq!(top.record.id, c.f2, "{:#?}", ids(&r));
    assert_eq!(top.bm25_rank, Some(1));
    assert!(top.via().contains(&"bm25"));
    assert!(
        !ids(&r).contains(&c.secret),
        "private fact of another principal leaked"
    );
    // Even alone, the keyword procedure never surfaces the private fact.
    let kw = keyword(
        snap.as_ref(),
        &agent(),
        "ERR_504",
        10,
        bamboo_core::TemporalFilter::Current,
        5000,
        &ScanBudget::unlimited(),
    )
    .await
    .unwrap();
    assert_eq!(kw.len(), 1);
    assert_eq!(kw[0].0.id, c.f2);
}

#[tokio::test]
async fn b_zero_overlap_paraphrase_wins_via_vector() {
    let c = corpus().await;
    let snap = c.writer.snapshot().unwrap();
    let mut rng = Rng(7);
    let q: Vec<f32> = c.e4.iter().map(|x| x + 0.05 * rng.f()).collect();
    let text = "when does the code lock begin";
    let r = run(snap.as_ref(), text, Some(&q), RecallOptions::default()).await;
    let top = &r.hits[0];
    assert_eq!(top.record.id, c.f4);
    assert_eq!(
        top.bm25_rank, None,
        "query shares no keywords with the fact"
    );
    assert_eq!(top.vec_rank, Some(1));
    assert_eq!(top.via(), vec!["vector"]);
    // The secret shares the same embedding but is invisible to the agent.
    assert!(!ids(&r).contains(&c.secret));
    let v = vector(
        snap.as_ref(),
        &agent(),
        &bamboo_engine::recall::VectorQuery::new(
            &q,
            DIMS,
            bamboo_engine::embed::VectorModel::UNCHECKED,
        )
        .unwrap(),
        3,
        bamboo_core::TemporalFilter::Current,
        &ScanBudget::unlimited(),
    )
    .await
    .unwrap();
    assert_eq!(v[0].0.id, c.f4);
    assert!(v.iter().all(|(r, _)| r.id != c.secret));
    // Without the query vector, the paraphrase finds nothing relevant.
    let r = run(snap.as_ref(), text, None, RecallOptions::default()).await;
    assert!(!ids(&r).contains(&c.f4));
}

#[tokio::test]
async fn c_entity_context_and_graph_expansion() {
    let c = corpus().await;
    let snap = c.writer.snapshot().unwrap();
    let r = run(snap.as_ref(), "ERR_504", None, RecallOptions::default()).await;
    let top = &r.hits[0];
    assert_eq!(top.record.id, c.f2);
    assert_eq!(
        top.entities,
        vec!["Alex".to_string(), "checkout-api".to_string()]
    );
    assert_eq!(top.sources, vec!["jira://OPS-482".to_string()]);
    // hops = 1 crosses the entity Alex (linked to few facts) to Alex's
    // other facts, with a small share of the seed's score.
    let f5 = r
        .hits
        .iter()
        .find(|h| h.record.id == c.f5)
        .expect("fact reached through the entity");
    assert_eq!(f5.via(), vec!["graph"]);
    assert!(f5.score < top.score);
    // Without entity crossing, hops = 1 reaches only context vertices.
    let opts = RecallOptions {
        entity_fanout: 0,
        ..RecallOptions::default()
    };
    let r = run(snap.as_ref(), "ERR_504", None, opts).await;
    assert!(!ids(&r).contains(&c.f5));
    // hops = 2: ERR_504 fact -> Alex -> "Alex owns the on-call rotation".
    let opts = RecallOptions {
        hops: 2,
        entity_fanout: 0,
        ..RecallOptions::default()
    };
    let r = run(snap.as_ref(), "ERR_504", None, opts).await;
    let f5 = r
        .hits
        .iter()
        .find(|h| h.record.id == c.f5)
        .expect("2-hop fact recalled");
    assert_eq!(f5.via(), vec!["graph"]);
    assert_eq!(f5.graph_distance, Some(2));
    assert!(f5.score < r.hits[0].score);
    // The superseded fact is never pulled in through expansion either.
    assert!(!ids(&r).contains(&c.f1));
}

#[tokio::test]
async fn d_superseded_facts_respect_as_of() {
    let c = corpus().await;
    let snap = c.writer.snapshot().unwrap();
    let r = run(
        snap.as_ref(),
        "checkout-api timeout",
        None,
        RecallOptions::default(),
    )
    .await;
    assert!(ids(&r).contains(&c.f2));
    assert!(
        !ids(&r).contains(&c.f1),
        "superseded fact hidden from current recall"
    );

    let before = parse_rfc3339("2026-11-19T00:00:00Z").unwrap();
    let opts = RecallOptions {
        as_of: Some(before),
        ..RecallOptions::default()
    };
    let r = run(snap.as_ref(), "checkout-api timeout", None, opts).await;
    assert_eq!(r.hits[0].record.id, c.f1, "historical truth recalled as_of");
    assert!(!ids(&r).contains(&c.f2), "future fact not visible as_of");
    assert_eq!(r.hits[0].sources, vec!["slack://eng-ops/p1".to_string()]);
    assert_eq!(r.hits[0].entities, vec!["checkout-api".to_string()]);
    assert!(c.day2 > before);
}

#[tokio::test]
async fn token_budget_and_reader_parity() {
    let c = corpus().await;
    let snap = c.writer.snapshot().unwrap();
    let opts = RecallOptions {
        token_budget: 25,
        ..RecallOptions::default()
    };
    let r = run(snap.as_ref(), "logging pipeline retention note", None, opts).await;
    assert!(r.tokens_used <= 25);
    assert!(!r.hits.is_empty());
    assert!(r.hits.len() < 20);
    assert_eq!(
        r.hits.iter().map(|h| h.tokens).sum::<usize>(),
        r.tokens_used
    );

    // A stateless reader returns the same ranking as the writer snapshot.
    let reader = PartitionReader::open(
        c.store.clone(),
        "part-01",
        c.writer.config(),
        None,
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    reader
        .wait_for_seq(c.writer.last_seq().await, Duration::from_secs(10))
        .await
        .unwrap();
    let a = run(
        snap.as_ref(),
        "checkout-api ERR_504",
        None,
        RecallOptions::default(),
    )
    .await;
    let b = run(
        reader.kv().as_ref(),
        "checkout-api ERR_504",
        None,
        RecallOptions::default(),
    )
    .await;
    assert_eq!(ids(&a), ids(&b));
    reader.close().await.unwrap();

    // Options map parsing and validation.
    let mut m = BTreeMap::new();
    m.insert("hops".to_string(), Value::Int(2));
    m.insert(
        "as_of".to_string(),
        Value::String("2026-11-19T00:00:00Z".into()),
    );
    let o = RecallOptions::from_value(&Value::Map(m), 5000).unwrap();
    assert_eq!(o.hops, 2);
    assert!(o.as_of.is_some());
    let mut bad = BTreeMap::new();
    bad.insert("hops".to_string(), Value::Int(3));
    assert!(RecallOptions::from_value(&Value::Map(bad), 5000).is_err());
    let mut bad = BTreeMap::new();
    bad.insert("bogus".to_string(), Value::Int(3));
    assert!(RecallOptions::from_value(&Value::Map(bad), 5000).is_err());
    // Wrong query-vector dimensionality is rejected.
    assert!(recall(
        snap.as_ref(),
        &agent(),
        "x",
        Some(&[1.0; 3]),
        DIMS,
        &RecallOptions::default(),
        &ScanBudget::unlimited()
    )
    .await
    .is_err());
}

#[tokio::test]
async fn scan_budget_caps_recall() {
    let c = corpus().await;
    let snap = c.writer.snapshot().unwrap();
    let q = Rng(1).vec();
    let r = recall(
        snap.as_ref(),
        &agent(),
        "note",
        Some(&q),
        DIMS,
        &RecallOptions::default(),
        &ScanBudget::new(10),
    )
    .await;
    assert!(matches!(r, Err(bamboo_core::BambooError::ResourceLimit(_))));
}

#[tokio::test]
async fn tied_keyword_hits_report_a_shared_rank() {
    // The 30 notes score the same for these words, so fusion gives each
    // rank 1, and so does the reported `bm25_rank`.
    let c = corpus().await;
    let snap = c.writer.snapshot().unwrap();
    let opts = RecallOptions {
        k_kw: 50,
        limit: 50,
        ..RecallOptions::default()
    };
    let r = run(snap.as_ref(), "logging pipeline retention", None, opts).await;
    assert_eq!(r.hits.len(), 30, "{:#?}", ids(&r));
    assert!(r.hits.iter().all(|h| h.bm25_rank == Some(1)));
}

#[tokio::test]
async fn zero_keyword_weight_without_a_vector_still_recalls() {
    // The keyword list is the only one present; with its weight 0 it still
    // counts rather than the recall coming back empty.
    let c = corpus().await;
    let snap = c.writer.snapshot().unwrap();
    let mut o = BTreeMap::new();
    o.insert("w_keyword".to_string(), Value::Float(0.0));
    let opts = RecallOptions::from_value(&Value::Map(o), 5000).unwrap();
    let r = run(snap.as_ref(), "ERR_504", None, opts).await;
    assert_eq!(ids(&r).first(), Some(&c.f2));
}
