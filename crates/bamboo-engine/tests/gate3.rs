// SPDX-License-Identifier: Elastic-2.0
//! Gate 3 exit criteria: fenced writer, `TX/` dedup, atomic index batching,
//! `memory.invalidate`, stateless reader with `min_seq`.

use bamboo_core::config::EngineConfig;
use bamboo_core::keys::{Key, P_DOC_FREQ, P_FTS, P_LABEL, P_POSTING};
use bamboo_core::model::{
    decode_doc_freq, decode_record, decode_token_version, encode_doc_freq, encode_record,
    encode_token_version, parse_rfc3339, EdgeHopHeader, FtPosting, FtsStats, PartitionMeta,
    TemporalFilter, Value, VertexRecord, Visibility, FORMAT_VERSION,
};
use bamboo_core::{BambooError, IdempotencyKey, ObjectId, ScopeSet};
use bamboo_engine::graph::{
    fts_version, fulltext_rebuild, get_vertex, hops, label_scan, vertex_visible, Direction,
    NewEdge, NewVertex, NO_LIMIT, REBUILD_CHUNK,
};
use bamboo_engine::kv::KvRead;
use bamboo_engine::kv::ScanBudget;
use bamboo_engine::procedures::invalidate;
use bamboo_engine::reader::PartitionReader;
use bamboo_engine::recall::keyword;
use bamboo_engine::writer::{Begin, CommitOutcome, PartitionWriter, StoredResult, WriterIdentity};
use bamboo_index::tokenizer::TOKEN_VERSION;
use bytes::Bytes;
use slatedb::object_store::memory::InMemory;
use slatedb::object_store::ObjectStore;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

const DIMS: usize = 8;

fn cfg() -> EngineConfig {
    EngineConfig {
        default_vec_dims: DIMS,
        lease_ttl_ms: 500,
        manifest_poll_ms: 20,
        ..EngineConfig::default()
    }
}

fn ident(name: &str) -> WriterIdentity {
    WriterIdentity {
        holder: name.into(),
        endpoint: format!("http://{name}"),
        lease_wait: Duration::from_secs(10),
    }
}

async fn open(store: &Arc<dyn ObjectStore>, name: &str) -> Arc<PartitionWriter> {
    PartitionWriter::open(store.clone(), "part-01", &cfg(), None, ident(name))
        .await
        .unwrap()
}

/// A successor writer with a normal lease: with the short test TTL its lease
/// could expire while it opens the database on a loaded CI runner.
async fn open_successor(store: &Arc<dyn ObjectStore>, name: &str) -> Arc<PartitionWriter> {
    let cfg = EngineConfig {
        lease_ttl_ms: 10_000,
        ..cfg()
    };
    PartitionWriter::open(store.clone(), "part-01", &cfg, None, ident(name))
        .await
        .unwrap()
}

fn fresh(b: Begin) -> Box<bamboo_engine::writer::WriteTxn> {
    match b {
        Begin::Fresh(t) => t,
        Begin::Duplicate(o) => panic!("unexpected duplicate {o:?}"),
    }
}

fn result_with_id(id: ObjectId) -> String {
    serde_json::to_string(&StoredResult {
        columns: vec!["id".into()],
        rows: vec![vec![serde_json::Value::String(id.as_string())]],
        ..StoredResult::default()
    })
    .unwrap()
}

fn id_from(outcome: &CommitOutcome) -> ObjectId {
    let r: StoredResult = serde_json::from_str(&outcome.result_json).unwrap();
    ObjectId::parse(r.rows[0][0].as_str().unwrap()).unwrap()
}

async fn dump(kv: &dyn KvRead) -> BTreeMap<Bytes, Bytes> {
    kv.scan_prefix(&[], NO_LIMIT)
        .await
        .unwrap()
        .into_iter()
        .collect()
}

async fn count_prefix(kv: &dyn KvRead, p: &[u8]) -> usize {
    kv.scan_prefix(p, NO_LIMIT).await.unwrap().len()
}

#[tokio::test]
async fn one_statement_writes_every_index_atomically() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let w = open(&store, "w1").await;
    let mut t = fresh(w.begin(None).await.unwrap());
    let fact =
        t.tx.create_vertex(
            NewVertex::new("ticket-agent")
                .label("Fact")
                .visibility(Visibility::Company)
                .prop(
                    "text",
                    Value::String(
                        "Alex increased checkout-api timeout to 30 seconds after ERR_504".into(),
                    ),
                )
                .prop(
                    "embedding",
                    Value::List((0..DIMS).map(|i| Value::Float(i as f64)).collect()),
                ),
        )
        .await
        .unwrap();
    let ent =
        t.tx.create_vertex(
            NewVertex::new("ticket-agent")
                .label("Entity")
                .prop("name", Value::String("checkout-api".into())),
        )
        .await
        .unwrap();
    let edge =
        t.tx.create_edge(NewEdge {
            src: fact.id,
            dst: ent.id,
            rel_type: "ABOUT".into(),
            properties: BTreeMap::new(),
            owner: "ticket-agent".into(),
            valid_from: None,
            valid_to: None,
        })
        .await
        .unwrap();
    // Nothing is visible before commit.
    let db = w.db();
    let kv: &dyn KvRead = db.as_ref();
    assert!(kv
        .get(&Key::Vertex(fact.id).encode().unwrap())
        .await
        .unwrap()
        .is_none());
    let out = w.commit(t, "{}".into()).await.unwrap();
    assert_eq!(out.stats.nodes_created, 2);
    assert_eq!(out.stats.relationships_created, 1);

    let db = w.db();
    let kv: &dyn KvRead = db.as_ref();
    let v: VertexRecord = decode_record(
        &kv.get(&Key::Vertex(fact.id).encode().unwrap())
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert!(
        !v.properties.contains_key("embedding"),
        "raw floats stripped from V/"
    );
    let vec = kv
        .get(&Key::Vector(fact.id).encode().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(vec.len(), 4 + DIMS);
    for k in [
        Key::Label {
            label: "Fact".into(),
            id: fact.id,
        },
        Key::Label {
            label: "Entity".into(),
            id: ent.id,
        },
        Key::Posting {
            term: "err_504".into(),
            id: fact.id,
        },
        Key::DocFreq {
            term: "checkout-api".into(),
        },
        Key::Edge(edge.id),
        Key::AdjOut {
            src: fact.id,
            rel_type: "ABOUT".into(),
            dst: ent.id,
            edge: edge.id,
        },
        Key::AdjIn {
            dst: ent.id,
            rel_type: "ABOUT".into(),
            src: fact.id,
            edge: edge.id,
        },
        Key::PropIndex {
            index: "entity_name".into(),
            value: bamboo_core::keys::SortableValue::String("checkout-api".into()),
            id: ent.id,
        },
    ] {
        assert!(
            kv.get(&k.encode().unwrap()).await.unwrap().is_some(),
            "missing {k}"
        );
    }
    let stats = FtsStats::decode(
        &kv.get(&Key::FtsStats.encode().unwrap())
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        stats,
        FtsStats {
            doc_count: 1,
            total_tokens: 8
        }
    );

    // Update text: postings swap, stats track.
    let mut t = fresh(w.begin(None).await.unwrap());
    let old = get_vertex(&t.tx, &fact.id).await.unwrap().unwrap();
    let mut new = old.clone();
    new.properties.insert(
        "text".into(),
        Value::String("checkout-api timeout 45".into()),
    );
    t.tx.update_vertex(&old, &new).await.unwrap();
    w.commit(t, "{}".into()).await.unwrap();
    let db = w.db();
    let kv: &dyn KvRead = db.as_ref();
    assert!(kv
        .get(
            &Key::Posting {
                term: "err_504".into(),
                id: fact.id
            }
            .encode()
            .unwrap()
        )
        .await
        .unwrap()
        .is_none());
    assert!(kv
        .get(
            &Key::DocFreq {
                term: "err_504".into()
            }
            .encode()
            .unwrap()
        )
        .await
        .unwrap()
        .is_none());
    assert!(kv
        .get(
            &Key::Posting {
                term: "45".into(),
                id: fact.id
            }
            .encode()
            .unwrap()
        )
        .await
        .unwrap()
        .is_some());

    // Plain DELETE refuses while edges exist; DETACH DELETE removes everything.
    let mut t = fresh(w.begin(None).await.unwrap());
    assert!(matches!(
        t.tx.delete_vertex(&fact.id, false).await,
        Err(BambooError::Constraint(_))
    ));
    assert!(t.tx.delete_vertex(&fact.id, true).await.unwrap());
    assert!(t.tx.delete_vertex(&ent.id, true).await.unwrap());
    w.commit(t, "{}".into()).await.unwrap();
    let all = dump(w.db().as_ref()).await;
    let left: Vec<String> = all
        .keys()
        .map(|k| bamboo_core::keys::render_key(k))
        .collect();
    // Only catalog, schema, the (zeroed) corpus stats, the analysis version
    // and the audit trail (one entry per committed statement, never deleted,
    // plus the chain head) remain.
    assert!(
        left.iter().all(|k| k.starts_with("CAT/")
            || k.starts_with("SC/")
            || k.starts_with("AU/")
            || k == "FTS/stats"
            || k == "FTS/version"),
        "{left:?}"
    );
    assert_eq!(left.iter().filter(|k| k.starts_with("AU/t/")).count(), 3);
    let db = w.db();
    let kv: &dyn KvRead = db.as_ref();
    let stats = FtsStats::decode(
        &kv.get(&Key::FtsStats.encode().unwrap())
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(stats, FtsStats::default());
    w.close().await.unwrap();
}

/// 32 concurrent statements, each with a retried duplicate, produce exactly
/// 32 facts and no lost read-modify-write updates.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_writes_with_duplicate_retries() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let w = open(&store, "w1").await;
    let mut t = fresh(w.begin(None).await.unwrap());
    let counter =
        t.tx.create_vertex(
            NewVertex::new("sys")
                .label("Counter")
                .prop("n", Value::Int(0)),
        )
        .await
        .unwrap();
    w.commit(t, "{}".into()).await.unwrap();

    let mut tasks = Vec::new();
    for attempt in 0..2 {
        for i in 0..32 {
            let w = w.clone();
            tasks.push(tokio::spawn(async move {
                let key = IdempotencyKey::new(format!("idem-{i}")).unwrap();
                if attempt == 1 {
                    tokio::task::yield_now().await;
                }
                match w.begin(Some(key)).await.unwrap() {
                    Begin::Duplicate(o) => (i, o),
                    Begin::Fresh(mut t) => {
                        let f =
                            t.tx.create_vertex(
                                NewVertex::new("agent").label("Fact").prop(
                                    "text",
                                    Value::String(format!("fact number {i} checkout")),
                                ),
                            )
                            .await
                            .unwrap();
                        let old = get_vertex(&t.tx, &counter.id).await.unwrap().unwrap();
                        let mut new = old.clone();
                        let n = match old.properties.get("n") {
                            Some(Value::Int(n)) => *n,
                            _ => panic!("counter missing"),
                        };
                        new.properties.insert("n".into(), Value::Int(n + 1));
                        t.tx.update_vertex(&old, &new).await.unwrap();
                        (i, w.commit(t, result_with_id(f.id)).await.unwrap())
                    }
                }
            }));
        }
    }
    let mut by_key: BTreeMap<i32, Vec<CommitOutcome>> = BTreeMap::new();
    for t in tasks {
        let (i, o) = t.await.unwrap();
        by_key.entry(i).or_default().push(o);
    }
    let mut fresh_commits = 0;
    for (i, outs) in &by_key {
        assert_eq!(outs.len(), 2);
        fresh_commits += outs.iter().filter(|o| !o.deduplicated).count();
        assert_eq!(
            id_from(&outs[0]),
            id_from(&outs[1]),
            "key {i} returned different facts"
        );
        assert_eq!(outs[0].seq, outs[1].seq, "key {i} seq mismatch");
    }
    assert_eq!(fresh_commits, 32, "each key applied exactly once");

    let db = w.db();
    let kv: &dyn KvRead = db.as_ref();
    assert_eq!(label_scan(kv, "Fact", NO_LIMIT).await.unwrap().len(), 32);
    let c = get_vertex(kv, &counter.id).await.unwrap().unwrap();
    assert_eq!(
        c.properties.get("n"),
        Some(&Value::Int(32)),
        "no lost updates"
    );
    let stats = FtsStats::decode(
        &kv.get(&Key::FtsStats.encode().unwrap())
            .await
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(stats.doc_count, 32);
    assert_eq!(count_prefix(kv, b"TX/").await, 32);

    // A third retry after the fact is still deduplicated.
    match w
        .begin(Some(IdempotencyKey::new("idem-7").unwrap()))
        .await
        .unwrap()
    {
        Begin::Duplicate(o) => assert!(o.deduplicated),
        Begin::Fresh(_) => panic!("retry must be deduplicated"),
    }
    w.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn restart_and_fresh_reader_reconstruct_identical_state() {
    let dir = tempfile::tempdir().unwrap();
    let store: Arc<dyn ObjectStore> =
        Arc::new(bamboo_storage::backend::LocalConditionalStore::new(dir.path()).unwrap());
    let w = open(&store, "w1").await;
    let mut last = None;
    for i in 0..20 {
        let mut t = fresh(
            w.begin(Some(IdempotencyKey::new(format!("k{i}")).unwrap()))
                .await
                .unwrap(),
        );
        let f =
            t.tx.create_vertex(
                NewVertex::new("agent")
                    .label("Fact")
                    .prop("text", Value::String(format!("restart fact {i}")))
                    .prop("embedding", Value::List(vec![Value::Float(1.0); DIMS])),
            )
            .await
            .unwrap();
        last = Some(w.commit(t, result_with_id(f.id)).await.unwrap());
    }
    let before = dump(w.db().as_ref()).await;
    let last = last.unwrap();

    // A stateless reader honours the min_seq barrier and sees the same keys.
    let reader = PartitionReader::open(
        store.clone(),
        "part-01",
        &cfg(),
        None,
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    reader
        .wait_for_seq(last.seq, Duration::from_secs(10))
        .await
        .unwrap();
    assert_eq!(dump(reader.kv().as_ref()).await, before);
    reader.close().await.unwrap();
    w.close().await.unwrap();

    // Restart the writer on the same directory.
    let w2 = open_successor(&store, "w2").await;
    assert_eq!(w2.epoch(), 2);
    let mut after = dump(w2.db().as_ref()).await;
    let mut before_wo_meta = before.clone();
    // A starting writer rewrites both catalog keys (epoch and start seq).
    for k in [Key::CatalogMeta, Key::CatalogSeq] {
        let k = Bytes::from(k.encode().unwrap());
        before_wo_meta.remove(&k);
        after.remove(&k);
    }
    assert_eq!(
        after, before_wo_meta,
        "restart reconstructs identical state"
    );
    // Idempotency survives restarts too.
    match w2
        .begin(Some(IdempotencyKey::new("k3").unwrap()))
        .await
        .unwrap()
    {
        Begin::Duplicate(o) => assert!(o.deduplicated),
        Begin::Fresh(_) => panic!("TX/ record lost across restart"),
    }
    w2.close().await.unwrap();
}

#[tokio::test]
async fn invalidate_supersedes_and_preserves_history() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let w = open(&store, "w1").await;
    let agent = ScopeSet::new("ticket-agent").with_company();
    let day1 = parse_rfc3339("2026-11-18T09:00:00Z").unwrap();
    let at = parse_rfc3339("2026-11-19T14:30:00Z").unwrap();

    let mut t = fresh(w.begin(None).await.unwrap());
    let mut nv = NewVertex::new("ticket-agent")
        .label("Fact")
        .visibility(Visibility::Company)
        .prop(
            "text",
            Value::String("checkout-api timeout is 10 seconds".into()),
        )
        .prop("embedding", Value::List(vec![Value::Float(0.5); DIMS]));
    nv.valid_from = Some(day1);
    let f1 = t.tx.create_vertex(nv).await.unwrap();
    let ent =
        t.tx.create_vertex(
            NewVertex::new("ticket-agent")
                .label("Entity")
                .prop("name", Value::String("checkout-api".into())),
        )
        .await
        .unwrap();
    let about =
        t.tx.create_edge(NewEdge {
            src: f1.id,
            dst: ent.id,
            rel_type: "ABOUT".into(),
            properties: BTreeMap::new(),
            owner: "ticket-agent".into(),
            valid_from: Some(day1),
            valid_to: None,
        })
        .await
        .unwrap();
    let mut nv = NewVertex::new("ticket-agent")
        .label("Fact")
        .visibility(Visibility::Company)
        .prop(
            "text",
            Value::String("Alex increased checkout-api timeout to 30 seconds after ERR_504".into()),
        );
    nv.valid_from = Some(at);
    let f2 = t.tx.create_vertex(nv).await.unwrap();
    w.commit(t, "{}".into()).await.unwrap();

    // Another principal cannot see (and so cannot invalidate) private data.
    let mut t = fresh(w.begin(None).await.unwrap());
    let outsider = ScopeSet::new("mallory");
    assert!(matches!(
        invalidate(&mut t.tx, &outsider, f1.id, f2.id, Some(at)).await,
        Err(BambooError::NotFound(_))
    ));
    let edge = invalidate(&mut t.tx, &agent, f1.id, f2.id, Some(at))
        .await
        .unwrap();
    w.commit(t, "{}".into()).await.unwrap();

    let db = w.db();
    let kv: &dyn KvRead = db.as_ref();
    let old = get_vertex(kv, &f1.id).await.unwrap().unwrap();
    assert_eq!(old.valid_to, Some(at));
    let now = bamboo_core::model::now_micros();
    assert!(
        !vertex_visible(&old, &agent, TemporalFilter::Current, now),
        "hidden from current reads"
    );
    let before = parse_rfc3339("2026-11-19T00:00:00Z").unwrap();
    assert!(
        vertex_visible(&old, &agent, TemporalFilter::AsOf(before), now),
        "visible as_of before"
    );
    assert!(!vertex_visible(&old, &agent, TemporalFilter::AsOf(at), now));
    let new = get_vertex(kv, &f2.id).await.unwrap().unwrap();
    assert!(vertex_visible(&new, &agent, TemporalFilter::Current, now));

    // FT/ and VEC/ entries of the superseded fact are preserved.
    assert!(kv
        .get(
            &Key::Posting {
                term: "10".into(),
                id: f1.id
            }
            .encode()
            .unwrap()
        )
        .await
        .unwrap()
        .is_some());
    assert!(kv
        .get(&Key::Vector(f1.id).encode().unwrap())
        .await
        .unwrap()
        .is_some());

    // (f2)-[:SUPERSEDES]->(f1) with both hop directions.
    let out = hops(kv, &f2.id, Direction::Out, &["SUPERSEDES".into()], NO_LIMIT)
        .await
        .unwrap();
    assert_eq!(out.len(), 1);
    assert_eq!(out[0].neighbor, f1.id);
    assert_eq!(out[0].edge, edge.id);
    assert_eq!(
        out[0].header,
        EdgeHopHeader {
            valid_from: at,
            valid_to: None
        }
    );
    let inc = hops(kv, &f1.id, Direction::In, &["SUPERSEDES".into()], NO_LIMIT)
        .await
        .unwrap();
    assert_eq!(inc[0].neighbor, f2.id);

    // The superseded fact's ABOUT edge is closed in both AO/ and AI/ headers.
    let ao = kv
        .get(
            &Key::AdjOut {
                src: f1.id,
                rel_type: "ABOUT".into(),
                dst: ent.id,
                edge: about.id,
            }
            .encode()
            .unwrap(),
        )
        .await
        .unwrap()
        .unwrap();
    let ai = kv
        .get(
            &Key::AdjIn {
                dst: ent.id,
                rel_type: "ABOUT".into(),
                src: f1.id,
                edge: about.id,
            }
            .encode()
            .unwrap(),
        )
        .await
        .unwrap()
        .unwrap();
    for h in [ao, ai] {
        assert_eq!(EdgeHopHeader::decode(&h).unwrap().valid_to, Some(at));
    }

    // Invalidating twice is rejected.
    let mut t = fresh(w.begin(None).await.unwrap());
    assert!(matches!(
        invalidate(&mut t.tx, &agent, f1.id, f2.id, None).await,
        Err(BambooError::Constraint(_))
    ));
    drop(t);
    w.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn crashed_writer_is_fenced_after_takeover() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let a = open(&store, "writer-a").await;
    let mut t = fresh(
        a.begin(Some(IdempotencyKey::new("before-crash").unwrap()))
            .await
            .unwrap(),
    );
    let f =
        t.tx.create_vertex(
            NewVertex::new("agent")
                .label("Fact")
                .prop("text", Value::String("durable before crash".into())),
        )
        .await
        .unwrap();
    a.commit(t, result_with_id(f.id)).await.unwrap();
    a.crash().await;

    let b = open_successor(&store, "writer-b").await; // waits for A's lease to expire
    assert_eq!(b.epoch(), a.epoch() + 1);
    assert!(matches!(a.begin(None).await, Err(BambooError::Fenced(_))));

    // The client retries its earlier request against B: deduplicated.
    match b
        .begin(Some(IdempotencyKey::new("before-crash").unwrap()))
        .await
        .unwrap()
    {
        Begin::Duplicate(o) => assert_eq!(id_from(&o), f.id),
        Begin::Fresh(_) => panic!("retry must be deduplicated by the successor"),
    }
    let db = b.db();
    let kv: &dyn KvRead = db.as_ref();
    assert_eq!(count_prefix(kv, P_LABEL).await, 1);
    b.close().await.unwrap();
}

/// Regression: SlateDB publishes a reader's new `durable_seq` slightly before
/// it installs the state holding those writes. `wait_for_seq` must only return
/// once a read through the reader actually sees the commit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn min_seq_barrier_guarantees_read_your_writes() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let w = open(&store, "w1").await;
    let reader = PartitionReader::open(
        store.clone(),
        "part-01",
        &cfg(),
        None,
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    // The writer's starting sequence is already marked visible.
    reader
        .wait_for_seq(w.last_seq().await, Duration::from_secs(10))
        .await
        .unwrap();
    for i in 0..100 {
        let mut t = fresh(w.begin(None).await.unwrap());
        let f =
            t.tx.create_vertex(
                NewVertex::new("agent")
                    .label("Fact")
                    .prop("text", Value::String(format!("barrier {i}"))),
            )
            .await
            .unwrap();
        let out = w.commit(t, "{}".into()).await.unwrap();
        reader
            .wait_for_seq(out.seq, Duration::from_secs(10))
            .await
            .unwrap();
        assert!(
            get_vertex(reader.kv().as_ref(), &f.id)
                .await
                .unwrap()
                .is_some(),
            "commit {i} (seq {}) not visible after the barrier",
            out.seq
        );
        assert!(reader.visible_seq().await.unwrap() >= out.seq);
    }
    reader.close().await.unwrap();
    w.close().await.unwrap();
}

/// Rolling upgrade, readers first: a writer that predates `CAT/seq` never
/// writes the marker, and `wait_for_seq` must not time out on its commits.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn min_seq_barrier_works_without_the_marker() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let w = open(&store, "old-writer").await;
    let mut t = fresh(w.begin(None).await.unwrap());
    t.tx.create_vertex(NewVertex::new("agent").label("Fact"))
        .await
        .unwrap();
    let out = w.commit(t, "{}".into()).await.unwrap();
    // Remove the marker, as an older writer would never have written it.
    w.db()
        .delete(Key::CatalogSeq.encode().unwrap())
        .await
        .unwrap();
    let reader = PartitionReader::open(
        store.clone(),
        "part-01",
        &cfg(),
        None,
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while reader.visible_seq().await.unwrap() != 0 {
        assert!(
            std::time::Instant::now() < deadline,
            "reader never saw the delete"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let started = std::time::Instant::now();
    reader
        .wait_for_seq(out.seq, Duration::from_secs(3))
        .await
        .expect("falls back instead of timing out");
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "{:?}",
        started.elapsed()
    );
    reader.close().await.unwrap();
    w.close().await.unwrap();
}

async fn keyword_index(kv: &dyn KvRead) -> BTreeMap<Bytes, Bytes> {
    let mut out = BTreeMap::new();
    for p in [P_POSTING, P_DOC_FREQ, P_FTS] {
        out.extend(kv.scan_prefix(p, NO_LIMIT).await.unwrap());
    }
    out
}

/// Turn a current keyword index back into a version-1 one: no version key,
/// unstemmed terms, stale statistics, and one stemmed posting missing.
async fn downgrade_keyword_index(db: &slatedb::Db, ids: &[ObjectId]) {
    db.delete(Key::FtsVersion.encode().unwrap()).await.unwrap();
    db.delete(
        Key::Posting {
            term: "fail".into(),
            id: ids[0],
        }
        .encode()
        .unwrap(),
    )
    .await
    .unwrap();
    for (term, id) in [("deployments", ids[0]), ("deployed", ids[1])] {
        db.put(
            Key::Posting {
                term: term.into(),
                id,
            }
            .encode()
            .unwrap(),
            FtPosting {
                tf: 1,
                field_len: 5,
            }
            .encode(),
        )
        .await
        .unwrap();
        db.put(
            Key::DocFreq { term: term.into() }.encode().unwrap(),
            encode_doc_freq(1),
        )
        .await
        .unwrap();
    }
    db.put(
        Key::FtsStats.encode().unwrap(),
        FtsStats {
            doc_count: 9,
            total_tokens: 99,
        }
        .encode(),
    )
    .await
    .unwrap();
}

/// A store written before stemming (no `FTS/version`, unstemmed terms) has its
/// keyword index rebuilt once when a writer opens it, to exactly what
/// statement writes produce with the current analysis.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn old_keyword_index_is_rebuilt_on_open() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let w = open(&store, "w1").await;
    let version_key = Key::FtsVersion.encode().unwrap();
    let db = w.db();
    let kv: &dyn KvRead = db.as_ref();
    // A new store records the current version straight away.
    assert_eq!(
        decode_token_version(&kv.get(&version_key).await.unwrap().unwrap()).unwrap(),
        TOKEN_VERSION
    );
    let mut t = fresh(w.begin(None).await.unwrap());
    let mut ids = Vec::new();
    for text in [
        "Deployments failed twice on Friday",
        "Alex deployed payments-api after ERR_504",
    ] {
        let v =
            t.tx.create_vertex(
                NewVertex::new("agent")
                    .label("Fact")
                    .prop("text", Value::String(text.into())),
            )
            .await
            .unwrap();
        ids.push(v.id);
    }
    t.tx.create_vertex(NewVertex::new("agent").label("Entity"))
        .await
        .unwrap();
    w.commit(t, "{}".into()).await.unwrap();
    let expected = keyword_index(db.as_ref()).await;
    let deploy = Key::DocFreq {
        term: "deploy".into(),
    }
    .encode()
    .unwrap();
    assert_eq!(
        decode_doc_freq(expected.get(deploy.as_slice()).unwrap()).unwrap(),
        2,
        "`deployments` and `deployed` share one stemmed term"
    );

    downgrade_keyword_index(&db, &ids).await;
    // ... and a version-1 format, as an older binary wrote it.
    let meta_key = Key::CatalogMeta.encode().unwrap();
    let mut meta: PartitionMeta =
        decode_record(&db.get(&meta_key).await.unwrap().unwrap()).unwrap();
    assert_eq!(meta.format_version, FORMAT_VERSION);
    meta.format_version = 1;
    db.put(meta_key.clone(), encode_record(&meta).unwrap())
        .await
        .unwrap();
    assert_eq!(fts_version(db.as_ref()).await.unwrap(), 1);
    assert_ne!(keyword_index(db.as_ref()).await, expected);

    // Until a writer upgrades it, queries use the analysis the index was built
    // with: `Deployments` looks up the unstemmed term, not `deploy` (which
    // would also match the second fact).
    let kw = |q: &'static str, kv: Arc<slatedb::Db>| async move {
        keyword(
            kv.as_ref(),
            &ScopeSet::new("agent"),
            q,
            10,
            TemporalFilter::Current,
            NO_LIMIT,
            &ScanBudget::unlimited(),
        )
        .await
        .unwrap()
        .into_iter()
        .map(|(v, _)| v.id)
        .collect::<Vec<_>>()
    };
    assert_eq!(kw("Deployments", db.clone()).await, vec![ids[0]]);
    drop(db);
    w.close().await.unwrap();

    // The next writer rebuilds the index in its opening batch, and records
    // the current format so older writers refuse the partition.
    let w2 = open_successor(&store, "w2").await;
    let db = w2.db();
    assert_eq!(keyword_index(db.as_ref()).await, expected);
    assert_eq!(fts_version(db.as_ref()).await.unwrap(), TOKEN_VERSION);
    let meta: PartitionMeta = decode_record(&db.get(&meta_key).await.unwrap().unwrap()).unwrap();
    assert_eq!(meta.format_version, FORMAT_VERSION);
    let mut both = kw("Deployments", db.clone()).await;
    both.sort();
    let mut want = ids.clone();
    want.sort();
    assert_eq!(
        both, want,
        "stemmed: `deployments` and `deployed` both match"
    );
    assert!(fulltext_rebuild(db.as_ref(), REBUILD_CHUNK)
        .await
        .unwrap()
        .is_none());
    drop(db);
    w2.close().await.unwrap();

    // Once current, reopening leaves the index untouched.
    let w3 = open_successor(&store, "w3").await;
    assert_eq!(keyword_index(w3.db().as_ref()).await, expected);
    // The rebuild goes in bounded batches: one vertex or key at a time gives
    // the same index.
    let db = w3.db();
    downgrade_keyword_index(&db, &ids).await;
    let r = fulltext_rebuild(db.as_ref(), 1).await.unwrap().unwrap();
    assert_eq!((r.from_version, r.documents), (1, 2));
    assert!(r.batches > 10, "{r:?}");
    assert_eq!(keyword_index(db.as_ref()).await, expected);

    // A rebuild interrupted after the switch to the new version, while the
    // old entries were being removed: the index already answers with the
    // new analysis, and the next rebuild call finishes the cleanup.
    downgrade_keyword_index(&db, &ids).await;
    // Everything the new analysis writes is in place (steps 1 to 3) ...
    for k in [
        Key::FtsVersion,
        Key::FtsStats,
        Key::Posting {
            term: "fail".into(),
            id: ids[0],
        },
    ] {
        let k = k.encode().unwrap();
        db.put(k.clone(), expected.get(k.as_slice()).unwrap().clone())
            .await
            .unwrap();
    }
    // ... and the version-1 entries are still there, so a reader that saw
    // the old version before the switch still finds the unstemmed word.
    let version_now = db.get(&version_key).await.unwrap().unwrap();
    db.put(version_key.clone(), encode_token_version(1))
        .await
        .unwrap();
    assert_eq!(kw("Deployments", db.clone()).await, vec![ids[0]]);
    db.put(version_key.clone(), version_now).await.unwrap();
    let cleanup_key = Key::FtsCleanup.encode().unwrap();
    db.put(cleanup_key.clone(), encode_token_version(1))
        .await
        .unwrap();
    let mut both = kw("Deployments", db.clone()).await;
    both.sort();
    assert_eq!(both, want, "readers use the new entries during cleanup");
    let r = fulltext_rebuild(db.as_ref(), 1).await.unwrap().unwrap();
    assert_eq!(r.from_version, 1);
    assert!(db.get(&cleanup_key).await.unwrap().is_none());
    assert_eq!(keyword_index(db.as_ref()).await, expected);
    assert!(fulltext_rebuild(db.as_ref(), 1).await.unwrap().is_none());

    // An index built by a newer analysis is refused, by queries and by the
    // rebuild a writer runs on open, instead of being mixed with this one.
    db.put(version_key.clone(), encode_token_version(TOKEN_VERSION + 1))
        .await
        .unwrap();
    let err = keyword(
        db.as_ref(),
        &ScopeSet::new("agent"),
        "Deployments",
        10,
        TemporalFilter::Current,
        NO_LIMIT,
        &ScanBudget::unlimited(),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&err, BambooError::Config(m) if m.contains("text analysis version")),
        "{err}"
    );
    assert!(fulltext_rebuild(db.as_ref(), 1).await.is_err());
    db.put(version_key.clone(), encode_token_version(TOKEN_VERSION))
        .await
        .unwrap();
    drop(db);
    // A partition written by a newer format is refused, as an older binary
    // refuses this one now.
    let db = w3.db();
    let newer = PartitionMeta {
        format_version: FORMAT_VERSION + 1,
        ..meta
    };
    db.put(meta_key, encode_record(&newer).unwrap())
        .await
        .unwrap();
    drop(db);
    w3.close().await.unwrap();
    let cfg = EngineConfig {
        lease_ttl_ms: 10_000,
        ..cfg()
    };
    let err = match PartitionWriter::open(store.clone(), "part-01", &cfg, None, ident("w4")).await {
        Ok(_) => panic!("a newer format must be refused"),
        Err(e) => e,
    };
    assert!(
        matches!(&err, BambooError::Config(m) if m.contains("format version")),
        "{err}"
    );
}
