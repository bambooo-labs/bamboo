// SPDX-License-Identifier: Elastic-2.0
//! The `VI/` IVF vector index: it finds what the exact scan finds, stays
//! current as vectors are written, changed and deleted (also while a new
//! version is being built), switches versions atomically, and is never used
//! for vectors of another embedding model.

use bamboo_core::config::BambooConfig;
use bamboo_core::error::{BambooError, Result};
use bamboo_core::keys::{Key, P_VECTOR, P_VECTOR_INDEX};
use bamboo_core::model::Value;
use bamboo_core::ScopeSet;
use bamboo_engine::embed::VectorModel;
use bamboo_engine::ivf::{load, maintain};
use bamboo_engine::kv::KvRead;
use bamboo_engine::writer::{Begin, PartitionWriter, WriterIdentity};
use bamboo_engine::{Engine, QueryRequest, QueryResponse};
use slatedb::object_store::{memory::InMemory, ObjectStore};
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

const DIMS: usize = 32;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> f32 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        (z >> 11) as f32 / (1u64 << 53) as f32 * 2.0 - 1.0
    }
}

/// `per` noisy points around each of `k` random directions, interleaved.
fn blobs(k: usize, per: usize, noise: f32, seed: u64) -> Vec<Vec<f32>> {
    let mut rng = Rng(seed);
    let dirs: Vec<Vec<f32>> = (0..k)
        .map(|_| (0..DIMS).map(|_| rng.next()).collect())
        .collect();
    let mut out = Vec::new();
    for _ in 0..per {
        for d in &dirs {
            out.push(d.iter().map(|x| x + noise * rng.next()).collect());
        }
    }
    out
}

fn cfg(f: impl FnOnce(&mut BambooConfig)) -> BambooConfig {
    let mut c = BambooConfig::in_memory();
    c.engine.default_vec_dims = DIMS;
    c.engine.vector_index.min_vectors = 100;
    f(&mut c);
    c
}

async fn open(store: &Arc<dyn ObjectStore>, c: &BambooConfig) -> Engine {
    Engine::open_writers(
        store.clone(),
        c,
        None,
        WriterIdentity {
            holder: "w".into(),
            endpoint: String::new(),
            lease_wait: Duration::from_secs(5),
        },
        &c.engine.partitions,
    )
    .await
    .unwrap()
}

fn writer(e: &Engine) -> Arc<PartitionWriter> {
    let p = e.partitions()[0].clone();
    e.handle(&p).unwrap().writer.clone().unwrap()
}

async fn exec(e: &Engine, q: &str, p: &[(&str, Value)]) -> Result<QueryResponse> {
    let params: BTreeMap<String, Value> =
        p.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
    e.execute(
        &ScopeSet::new("me"),
        QueryRequest {
            query: q.into(),
            params,
            ..QueryRequest::default()
        },
    )
    .await
}

fn vecv(v: &[f32]) -> Value {
    Value::List(v.iter().map(|x| Value::Float(f64::from(*x))).collect())
}

/// Store each vector as a `:Fact` whose text is its position.
async fn store_all(e: &Engine, vs: &[Vec<f32>], first: usize) {
    for (n, chunk) in vs.chunks(500).enumerate() {
        let rows = chunk
            .iter()
            .enumerate()
            .map(|(i, v)| {
                let mut m = BTreeMap::new();
                m.insert(
                    "t".to_string(),
                    Value::String(format!("{}", first + n * 500 + i)),
                );
                m.insert("v".to_string(), vecv(v));
                Value::Map(m)
            })
            .collect();
        exec(
            e,
            "UNWIND $rows AS r CREATE (:Fact {text: r.t, embedding: r.v})",
            &[("rows", Value::List(rows))],
        )
        .await
        .unwrap();
    }
}

/// The texts of the `k` nearest facts.
async fn nearest(e: &Engine, q: &[f32], k: i64) -> Result<Vec<String>> {
    let r = exec(
        e,
        "CALL memory.vector($q, $k) YIELD node RETURN node.text AS t",
        &[("q", vecv(q)), ("k", Value::Int(k))],
    )
    .await?;
    Ok(r.rows
        .iter()
        .map(|row| row[0].as_str().unwrap_or_default().to_string())
        .collect())
}

/// Write keys directly through the writer, bypassing Cypher.
async fn raw_write(w: &PartitionWriter, puts: Vec<(Key, Vec<u8>)>, deletes: Vec<Key>) {
    let mut txn = match w.begin(None).await.unwrap() {
        Begin::Fresh(t) => t,
        Begin::Duplicate(_) => unreachable!("no idempotency key"),
    };
    for (k, v) in puts {
        txn.tx.put(k.encode().unwrap(), v);
    }
    for k in deletes {
        txn.tx.delete(k.encode().unwrap());
    }
    w.commit(txn, "{}".into()).await.unwrap();
}

async fn count(kv: &dyn KvRead, prefix: &[u8]) -> usize {
    kv.scan_prefix(prefix, usize::MAX).await.unwrap().len()
}

/// Every listed vector is a stored vector with the same bytes, and every
/// stored vector is listed exactly once in each version.
async fn assert_consistent(w: &PartitionWriter) {
    let db = w.db();
    let kv: &dyn KvRead = db.as_ref();
    let state = load(kv).await.unwrap().expect("an index");
    let stored: BTreeMap<Vec<u8>, Vec<u8>> = kv
        .scan_prefix(P_VECTOR, usize::MAX)
        .await
        .unwrap()
        .into_iter()
        .map(|(k, v)| (k.to_vec(), v.to_vec()))
        .collect();
    for v in state.versions() {
        let mut listed = BTreeMap::new();
        for (k, val) in kv
            .scan_prefix(
                &bamboo_core::keys::ivf_version_prefix(v.v.version),
                usize::MAX,
            )
            .await
            .unwrap()
        {
            if let Key::IvfEntry { id, piece, .. } = Key::decode(&k).unwrap() {
                let key = if piece == 0 {
                    Key::Vector(id)
                } else {
                    Key::VectorPiece { id, piece }
                };
                assert!(
                    listed.insert(key.encode().unwrap(), val.to_vec()).is_none(),
                    "listed twice"
                );
            }
        }
        assert_eq!(listed, stored, "version {:x}", v.v.version);
    }
}

#[tokio::test]
async fn the_index_finds_what_the_exact_scan_finds() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let data = blobs(40, 50, 0.35, 1);
    let queries: Vec<Vec<f32>> = blobs(40, 2, 0.35, 99);

    // With the index.
    let e = open(&store, &cfg(|_| {})).await;
    store_all(&e, &data, 0).await;
    let w = writer(&e);
    let r = maintain(&w, &e.config().vector_index, VectorModel::UNCHECKED, false)
        .await
        .unwrap();
    assert_eq!(
        (r.action.as_str(), r.vectors, r.indexed),
        ("built", 2000, 2000)
    );
    assert_eq!(r.nlist, 45);
    assert_consistent(&w).await;
    let mut with_index = Vec::new();
    for q in &queries {
        with_index.push(nearest(&e, q, 10).await.unwrap());
    }
    e.close().await.unwrap();

    // The same store, scanned exactly.
    let e = open(&store, &cfg(|c| c.engine.vector_index.enabled = false)).await;
    let (mut found, mut total) = (0, 0);
    for (q, got) in queries.iter().zip(&with_index) {
        let exact: HashSet<String> = nearest(&e, q, 10).await.unwrap().into_iter().collect();
        total += exact.len();
        found += got.iter().filter(|t| exact.contains(*t)).count();
    }
    e.close().await.unwrap();
    let recall = found as f64 / total as f64;
    assert!(recall >= 0.95, "recall@10 = {recall:.3}");

    // The index reads far fewer vectors: a scan budget the exact scan
    // exceeds is enough with it.
    let small = |c: &mut BambooConfig| c.engine.limits.max_scanned_keys = 1_200;
    let e = open(
        &store,
        &cfg(|c| {
            small(c);
            c.engine.vector_index.enabled = false;
        }),
    )
    .await;
    let err = nearest(&e, &queries[0], 10).await.unwrap_err();
    assert!(matches!(err, BambooError::ResourceLimit(_)), "{err}");
    e.close().await.unwrap();
    let e = open(&store, &cfg(small)).await;
    assert_eq!(nearest(&e, &queries[0], 10).await.unwrap(), with_index[0]);
    e.close().await.unwrap();
}

#[tokio::test]
async fn writes_keep_the_index_current() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    // Centres of the first 8 components only (a truncated probe).
    let e = open(&store, &cfg(|c| c.engine.vector_index.probe_dims = 8)).await;
    let data = blobs(8, 30, 0.3, 2);
    store_all(&e, &data, 0).await;
    let w = writer(&e);
    let vi = e.config().vector_index.clone();
    maintain(&w, &vi, VectorModel::UNCHECKED, false)
        .await
        .unwrap();

    // New memories are listed in the same write.
    let extra = blobs(8, 5, 0.3, 3);
    store_all(&e, &extra, 1_000).await;
    assert_consistent(&w).await;
    assert_eq!(nearest(&e, &extra[7], 1).await.unwrap(), vec!["1007"]);

    // A changed vector moves; removed and deleted ones leave the index.
    exec(
        &e,
        "MATCH (f:Fact {text: '1007'}) SET f.embedding = $v",
        &[("v", vecv(&data[0]))],
    )
    .await
    .unwrap();
    exec(&e, "MATCH (f:Fact {text: '0'}) REMOVE f.embedding", &[])
        .await
        .unwrap();
    exec(&e, "MATCH (f:Fact {text: '1'}) DETACH DELETE f", &[])
        .await
        .unwrap();
    assert_consistent(&w).await;
    assert_eq!(nearest(&e, &data[0], 1).await.unwrap(), vec!["1007"]);

    // Long memories list every piece.
    let fresh = blobs(3, 1, 0.3, 10);
    let pieces = Value::List(fresh.iter().map(|v| vecv(v)).collect());
    exec(
        &e,
        "CREATE (:Fact {text: 'long', embedding: $p})",
        &[("p", pieces)],
    )
    .await
    .unwrap();
    assert_consistent(&w).await;
    assert_eq!(nearest(&e, &fresh[1], 1).await.unwrap(), vec!["long"]);

    // Growth past `retrain_growth` retrains: a new version replaces the
    // old one and its keys are dropped.
    let before = load(w.db().as_ref()).await.unwrap().unwrap();
    let old = before.meta.active.clone().unwrap().version;
    let r = maintain(&w, &vi, VectorModel::UNCHECKED, false)
        .await
        .unwrap();
    assert_eq!(r.action, "current");
    store_all(&e, &blobs(8, 40, 0.3, 4), 2_000).await;
    let r = maintain(&w, &vi, VectorModel::UNCHECKED, false)
        .await
        .unwrap();
    assert_eq!(r.action, "built");
    let after = load(w.db().as_ref()).await.unwrap().unwrap();
    let new = after.meta.active.clone().unwrap().version;
    assert!(new > old);
    assert!(after.meta.building.is_none());
    let db = w.db();
    assert_eq!(
        count(db.as_ref(), &bamboo_core::keys::ivf_version_prefix(old)).await,
        0
    );
    assert_consistent(&w).await;
    e.close().await.unwrap();
}

#[tokio::test]
async fn small_and_disabled_stores_are_not_indexed() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let e = open(&store, &cfg(|_| {})).await;
    let w = writer(&e);
    let vi = e.config().vector_index.clone();
    let r = maintain(&w, &vi, VectorModel::UNCHECKED, false)
        .await
        .unwrap();
    assert_eq!(r.action, "empty");
    store_all(&e, &blobs(4, 10, 0.3, 5), 0).await;
    let r = maintain(&w, &vi, VectorModel::UNCHECKED, false)
        .await
        .unwrap();
    assert_eq!((r.action.as_str(), r.vectors), ("too-small", 40));
    let mut off = vi.clone();
    off.enabled = false;
    let r = maintain(&w, &off, VectorModel::UNCHECKED, true)
        .await
        .unwrap();
    assert_eq!(r.action, "disabled");
    assert_eq!(count(w.db().as_ref(), P_VECTOR_INDEX).await, 0);

    // `force` builds whatever the size, and the engine helper reports it.
    let r = e.maintain_vector_index(true).await.unwrap();
    assert_eq!(r.len(), 1);
    assert_eq!((r[0].action.as_str(), r[0].nlist), ("built", 6));
    e.close().await.unwrap();
}

#[tokio::test]
async fn interrupted_builds_and_damaged_versions_are_rebuilt() {
    use bamboo_core::model::{decode_record, encode_record, IvfMeta};
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let e = open(&store, &cfg(|_| {})).await;
    let data = blobs(4, 40, 0.3, 8);
    store_all(&e, &data, 0).await;
    let w = writer(&e);
    let vi = e.config().vector_index.clone();
    maintain(&w, &vi, VectorModel::UNCHECKED, false)
        .await
        .unwrap();
    let db = w.db();
    let meta_key = Key::IvfMeta.encode().unwrap();
    let meta: IvfMeta = decode_record(&db.get(&meta_key).await.unwrap().unwrap()).unwrap();
    let active = meta.active.clone().unwrap();

    // A build that stopped after its marker: a "building" version with
    // centres but no listings.
    let mut ghost = active.clone();
    ghost.version += 1;
    let mut puts = Vec::new();
    for c in 0..ghost.nlist {
        puts.push((
            Key::IvfCentroid {
                version: ghost.version,
                cluster: c,
            },
            bamboo_index::ivf::encode_centre(&[1.0; DIMS]),
        ));
    }
    let stuck = IvfMeta {
        active: Some(active.clone()),
        building: Some(ghost.clone()),
    };
    puts.push((Key::IvfMeta, encode_record(&stuck).unwrap()));
    raw_write(&w, puts, Vec::new()).await;
    let r = maintain(&w, &vi, VectorModel::UNCHECKED, false)
        .await
        .unwrap();
    assert_eq!(r.action, "built");
    let after = load(db.as_ref()).await.unwrap().unwrap();
    assert!(after.meta.building.is_none());
    for v in [active.version, ghost.version] {
        assert_eq!(
            count(db.as_ref(), &bamboo_core::keys::ivf_version_prefix(v)).await,
            0
        );
    }
    assert_consistent(&w).await;

    // An index whose centres are damaged is ignored: searches scan, writes
    // go on, and the next check rebuilds it.
    let v = after.meta.active.clone().unwrap().version;
    raw_write(
        &w,
        Vec::new(),
        vec![Key::IvfCentroid {
            version: v,
            cluster: 0,
        }],
    )
    .await;
    e.close().await.unwrap();
    let e = open(&store, &cfg(|_| {})).await;
    let w = writer(&e);
    assert!(load(w.db().as_ref())
        .await
        .unwrap()
        .unwrap()
        .active
        .is_none());
    assert_eq!(nearest(&e, &data[5], 1).await.unwrap(), vec!["5"]);
    store_all(&e, &data[..2], 900).await;
    let r = maintain(&w, &vi, VectorModel::UNCHECKED, false)
        .await
        .unwrap();
    assert_eq!(r.action, "built");
    assert_eq!(
        count(w.db().as_ref(), &bamboo_core::keys::ivf_version_prefix(v)).await,
        0
    );
    assert_consistent(&w).await;
    e.close().await.unwrap();
}

#[tokio::test]
async fn the_background_job_builds_the_index() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let e = Arc::new(open(&store, &cfg(|_| {})).await);
    store_all(&e, &blobs(4, 40, 0.3, 6), 0).await;
    let job = e.spawn_vector_index().expect("a writer");
    let w = writer(&e);
    let mut built = false;
    for _ in 0..100 {
        if load(w.db().as_ref())
            .await
            .unwrap()
            .is_some_and(|s| s.active.is_some())
        {
            built = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    job.abort();
    assert!(built, "the job built no index");
    e.close().await.unwrap();
}

#[tokio::test]
async fn another_models_index_is_not_used_and_mixed_stores_are_not_indexed() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let e = open(&store, &cfg(|_| {})).await;
    let data = blobs(4, 40, 0.3, 7);
    store_all(&e, &data, 0).await;
    let w = writer(&e);
    let vi = e.config().vector_index.clone();
    // Built for "model 7", which made none of these (untagged) vectors.
    let seven = VectorModel {
        tag: 7,
        accepts_untagged: true,
    };
    let r = maintain(&w, &vi, seven, false).await.unwrap();
    assert_eq!(r.action, "built");
    assert_eq!(
        load(w.db().as_ref())
            .await
            .unwrap()
            .unwrap()
            .meta
            .active
            .as_ref()
            .unwrap()
            .model_tag,
        7
    );
    // This engine has no model (tag 0): it ignores the index and scans,
    // and new vectors are not listed in another model's index.
    assert_eq!(nearest(&e, &data[5], 1).await.unwrap(), vec!["5"]);
    store_all(&e, &data[..1], 500).await;
    let db = w.db();
    let entries = count(db.as_ref(), P_VECTOR).await;
    let state = load(db.as_ref()).await.unwrap().unwrap();
    let v = state.active.as_ref().unwrap().v.version;
    let listed = count(
        db.as_ref(),
        &[bamboo_core::keys::ivf_version_prefix(v), b"r/".to_vec()].concat(),
    )
    .await;
    assert_eq!((entries, listed), (161, 160));

    // A model that accepts only its own tags sees the untagged vectors as
    // foreign: indexing some of them would hide the rest, so it refuses.
    let strict = VectorModel {
        tag: 9,
        accepts_untagged: false,
    };
    let r = maintain(&w, &vi, strict, true).await.unwrap();
    assert_eq!(r.action, "mixed-models");
    e.close().await.unwrap();
}
