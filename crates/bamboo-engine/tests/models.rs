// SPDX-License-Identifier: Elastic-2.0
//! Embedding model profiles: prefixes, model tags on stored vectors, recall
//! refusing vectors from another model, `reembed` rebuilding them, and long
//! memories stored as one vector per piece.

use async_trait::async_trait;
use bamboo_core::config::BambooConfig;
use bamboo_core::error::Result;
use bamboo_core::model::Value;
use bamboo_core::ScopeSet;
use bamboo_engine::embed::Embedder;
use bamboo_engine::reembed::reembed;
use bamboo_engine::writer::WriterIdentity;
use bamboo_engine::{Engine, QueryRequest, QueryResponse};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// A model that maps payment words to one direction and everything else
/// to another, after stripping its own prefixes. Records what it was sent.
#[derive(Debug)]
struct Model {
    tag: u64,
    query: &'static str,
    document: &'static str,
    seen: Mutex<Vec<String>>,
}

impl Model {
    fn new(tag: u64, query: &'static str, document: &'static str) -> Arc<Self> {
        Arc::new(Model {
            tag,
            query,
            document,
            seen: Mutex::default(),
        })
    }
}

#[async_trait]
impl Embedder for Model {
    fn dims(&self) -> usize {
        4
    }
    fn describe(&self) -> String {
        format!("model {}", self.tag)
    }
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        self.seen.lock().unwrap().extend(texts.iter().cloned());
        Ok(texts
            .iter()
            .map(|t| {
                if t.contains("card") || t.contains("checkout") {
                    vec![1.0, 0.0, 0.0, 0.0]
                } else {
                    vec![0.0, 1.0, 0.0, 0.0]
                }
            })
            .collect())
    }
    fn query_prefix(&self) -> &str {
        self.query
    }
    fn document_prefix(&self) -> &str {
        self.document
    }
    fn model_tag(&self) -> u64 {
        self.tag
    }
}

async fn engine() -> Engine {
    let mut cfg = BambooConfig::in_memory();
    cfg.engine.default_vec_dims = 4;
    Engine::open_writers(
        Arc::new(slatedb::object_store::memory::InMemory::new()),
        &cfg,
        None,
        WriterIdentity {
            holder: "w".into(),
            endpoint: String::new(),
            lease_wait: Duration::from_secs(5),
        },
        &cfg.engine.partitions,
    )
    .await
    .unwrap()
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

/// Store a fact with a vector the server's embedder made (as `remember`
/// does), so it is tagged with the current model.
async fn store(e: &Engine, text: &str, v: [f32; 4]) {
    let mut params = BTreeMap::new();
    params.insert("t".to_string(), Value::String(text.into()));
    params.insert("v".to_string(), vecv(&v));
    e.execute(
        &ScopeSet::new("me"),
        QueryRequest {
            query: "CREATE (f:Fact {text: $t, embedding: $v})".into(),
            params,
            server_vectors: true,
            ..QueryRequest::default()
        },
    )
    .await
    .unwrap();
}

/// Recall by meaning only: the query shares no word with the payment fact.
async fn recall(e: &Engine) -> Result<Vec<String>> {
    recall_q(e, "checkout trouble").await
}

async fn recall_q(e: &Engine, q: &str) -> Result<Vec<String>> {
    let r = exec(
        e,
        "CALL memory.recall($q, null, {hops: 0}) YIELD text RETURN text",
        &[("q", Value::String(q.into()))],
    )
    .await?;
    Ok(r.rows
        .iter()
        .map(|row| row[0].as_str().unwrap_or_default().to_string())
        .collect())
}

async fn vector_only(e: &Engine) -> Result<QueryResponse> {
    exec(
        e,
        "CALL memory.vector($v, 5) YIELD id RETURN id",
        &[("v", vecv(&[1.0, 0.0, 0.0, 0.0]))],
    )
    .await
}

fn writer(e: &Engine) -> Arc<bamboo_engine::writer::PartitionWriter> {
    let p = e.partitions()[0].clone();
    e.handle(&p).unwrap().writer.clone().unwrap()
}

#[tokio::test]
async fn queries_get_the_query_prefix_and_vectors_carry_the_model() {
    let mut e = engine().await;
    let a = Model::new(11, "ask: ", "doc: ");
    e.set_embedder(a.clone());
    store(&e, "card declined at the till", [1.0, 0.0, 0.0, 0.0]).await;
    store(&e, "rain all weekend", [0.0, 1.0, 0.0, 0.0]).await;
    let found = recall(&e).await.unwrap();
    assert_eq!(
        found.first().map(String::as_str),
        Some("card declined at the till")
    );
    assert_eq!(a.seen.lock().unwrap().as_slice(), ["ask: checkout trouble"]);

    // Another model's vectors are skipped, not compared; recall still works.
    let b = Model::new(22, "", "");
    e.set_embedder(b.clone());
    recall(&e).await.unwrap();
    assert!(vector_only(&e).await.unwrap().rows.is_empty());

    // reembed rebuilds both vectors with model B and its document prefix.
    let r = reembed(&writer(&e), b.as_ref(), 64, false).await.unwrap();
    assert_eq!((r.reembedded, r.added, r.current), (2, 0, 0));
    assert!(b
        .seen
        .lock()
        .unwrap()
        .iter()
        .any(|t| t == "card declined at the till"));
    let found = recall(&e).await.unwrap();
    assert_eq!(
        found.first().map(String::as_str),
        Some("card declined at the till")
    );

    // Running it again changes nothing.
    let again = reembed(&writer(&e), b.as_ref(), 64, false).await.unwrap();
    assert_eq!((again.reembedded, again.current), (0, 2));
}

#[tokio::test]
async fn untagged_vectors_work_only_without_prefixes() {
    // Written with no embedder configured: no tag, as before tags existed.
    let mut e = engine().await;
    store(&e, "card declined at the till", [1.0, 0.0, 0.0, 0.0]).await;
    // Memories stored while embeddings were down have no vector at all.
    exec(&e, "CREATE (f:Fact {text: 'checkout page timed out'})", &[])
        .await
        .unwrap();

    e.set_embedder(Model::new(33, "", ""));
    assert!(
        !recall(&e).await.unwrap().is_empty(),
        "no prefixes: old vectors still match"
    );

    let prefixed = Model::new(44, "ask: ", "doc: ");
    e.set_embedder(prefixed.clone());
    assert!(vector_only(&e).await.unwrap().rows.is_empty());

    let r = reembed(&writer(&e), prefixed.as_ref(), 1, false)
        .await
        .unwrap();
    assert_eq!((r.reembedded, r.added), (1, 1));
    assert!(prefixed
        .seen
        .lock()
        .unwrap()
        .iter()
        .any(|t| t == "doc: checkout page timed out"));
    let found = recall(&e).await.unwrap();
    assert_eq!(found.len(), 2, "{found:?}");
}

#[tokio::test]
async fn vectors_without_text_are_reported_or_dropped() {
    let mut e = engine().await;
    store(&e, "card declined at the till", [1.0, 0.0, 0.0, 0.0]).await;
    exec(
        &e,
        "CREATE (n:Thing {embedding: $v})",
        &[("v", vecv(&[1.0, 0.0, 0.0, 0.0]))],
    )
    .await
    .unwrap();
    let m = Model::new(55, "ask: ", "doc: ");
    e.set_embedder(m.clone());

    let kept = reembed(&writer(&e), m.as_ref(), 64, false).await.unwrap();
    assert_eq!(
        (kept.reembedded, kept.without_text, kept.dropped),
        (1, 1, 0)
    );
    // The untextual vector is still foreign: skipped, the other one used.
    recall(&e).await.unwrap();
    assert_eq!(vector_only(&e).await.unwrap().rows.len(), 1);

    let dropped = reembed(&writer(&e), m.as_ref(), 64, true).await.unwrap();
    assert_eq!(
        (dropped.current, dropped.without_text, dropped.dropped),
        (1, 1, 1)
    );
    assert_eq!(recall(&e).await.unwrap().len(), 1);
    assert_eq!(vector_only(&e).await.unwrap().rows.len(), 1);
}

#[tokio::test]
async fn reembed_checks_the_vector_size() {
    #[derive(Debug)]
    struct Wide;
    #[async_trait]
    impl Embedder for Wide {
        fn dims(&self) -> usize {
            8
        }
        fn describe(&self) -> String {
            "wide".into()
        }
        async fn embed(&self, _: &[String]) -> Result<Vec<Vec<f32>>> {
            Ok(Vec::new())
        }
    }
    let e = engine().await;
    let err = reembed(&writer(&e), &Wide, 64, false).await.unwrap_err();
    assert!(err.to_string().contains("8 dimensions"), "{err}");
}

/// Like a real model with a short context: reads only the first 2,048 bytes.
#[derive(Debug)]
struct ShortContext;

#[async_trait]
impl Embedder for ShortContext {
    fn dims(&self) -> usize {
        4
    }
    fn describe(&self) -> String {
        "short context".into()
    }
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        Ok(texts
            .iter()
            .map(|t| {
                let end = (0..=t.len().min(2048))
                    .rev()
                    .find(|i| t.is_char_boundary(*i))
                    .unwrap_or(0);
                if t[..end].contains("card") {
                    vec![1.0, 0.0, 0.0, 0.0]
                } else {
                    vec![0.0, 1.0, 0.0, 0.0]
                }
            })
            .collect())
    }
    fn model_tag(&self) -> u64 {
        77
    }
}

async fn vector_keys(e: &Engine) -> Vec<String> {
    use bamboo_engine::kv::KvRead;
    let w = writer(e);
    let db = w.db();
    let kv: &dyn KvRead = db.as_ref();
    kv.scan_prefix(bamboo_core::keys::P_VECTOR, usize::MAX)
        .await
        .unwrap()
        .into_iter()
        .map(|(k, _)| String::from_utf8_lossy(&k).into_owned())
        .collect()
}

/// A session whose payment fact is near the end, past the model's context.
fn long_session() -> String {
    format!(
        "{}Later that day my card declined at the till.",
        "We talked about rain all weekend and the garden. ".repeat(120)
    )
}

#[tokio::test]
async fn long_memories_are_found_by_their_last_piece() {
    let mut e = engine().await;
    e.set_embedder(Arc::new(ShortContext));
    let text = long_session();
    exec(
        &e,
        "CREATE (f:Fact {text: $t})",
        &[("t", Value::String(text.clone()))],
    )
    .await
    .unwrap();
    store(&e, "rain all weekend", [0.0, 1.0, 0.0, 0.0]).await;

    let r = reembed(&writer(&e), &ShortContext, 64, false)
        .await
        .unwrap();
    assert_eq!((r.added, r.current), (1, 1), "{r:?}");
    let keys = vector_keys(&e).await;
    assert!(keys.len() > 3, "{keys:?}");
    assert!(keys.iter().any(|k| k.ends_with("/001")), "{keys:?}");

    // The long memory ranks first, once, on the strength of its last piece:
    // the query embeds like that piece ("card") and shares no word with
    // either memory.
    let found = recall_q(&e, "cardholder trouble").await.unwrap();
    assert_eq!(found.first(), Some(&text));
    assert_eq!(found.iter().filter(|t| **t == text).count(), 1);
    let ids = vector_only(&e).await.unwrap();
    assert_eq!(ids.rows.len(), 2, "one row per memory, not per piece");

    // Nothing left to do on a second run.
    let again = reembed(&writer(&e), &ShortContext, 64, false)
        .await
        .unwrap();
    assert_eq!((again.reembedded, again.added, again.current), (0, 0, 2));
}

#[tokio::test]
async fn single_vectors_on_long_text_are_split_by_reembed() {
    let mut e = engine().await;
    e.set_embedder(Arc::new(ShortContext));
    // Stored before pieces existed: one vector from the start of the text.
    exec(
        &e,
        "CREATE (f:Fact {text: $t, embedding: $v})",
        &[
            ("t", Value::String(long_session())),
            ("v", vecv(&[0.0, 1.0, 0.0, 0.0])),
        ],
    )
    .await
    .unwrap();
    assert_eq!(vector_keys(&e).await.len(), 1);
    let r = reembed(&writer(&e), &ShortContext, 64, false)
        .await
        .unwrap();
    assert_eq!((r.reembedded, r.current), (1, 0), "{r:?}");
    assert!(vector_keys(&e).await.len() > 3);
}

#[tokio::test]
async fn pieces_are_replaced_and_deleted_with_the_memory() {
    let e = engine().await;
    let pieces = Value::List(vec![
        vecv(&[0.0, 1.0, 0.0, 0.0]),
        vecv(&[0.0, 0.0, 1.0, 0.0]),
        vecv(&[1.0, 0.0, 0.0, 0.0]),
    ]);
    let r = exec(
        &e,
        "CREATE (f:Fact {text: 'long', embedding: $p}) RETURN id(f)",
        &[("p", pieces.clone())],
    )
    .await
    .unwrap();
    let raw = r.rows[0][0].clone();
    let id = Value::String(raw.as_str().unwrap_or_default().to_string());
    assert_eq!(vector_keys(&e).await.len(), 3);
    // The last piece matches; the memory is returned once.
    let hits = vector_only(&e).await.unwrap();
    assert_eq!(hits.rows, vec![vec![raw]]);

    // Fewer pieces: the extra ones go.
    exec(
        &e,
        "MATCH (f:Fact) WHERE id(f) = $id SET f.embedding = $p",
        &[
            ("id", id.clone()),
            (
                "p",
                Value::List(vec![
                    vecv(&[0.0, 1.0, 0.0, 0.0]),
                    vecv(&[1.0, 0.0, 0.0, 0.0]),
                ]),
            ),
        ],
    )
    .await
    .unwrap();
    let keys = vector_keys(&e).await;
    assert_eq!(keys.len(), 2, "{keys:?}");
    assert!(keys.iter().any(|k| k.ends_with("/001")));

    // A plain vector replaces them all.
    exec(
        &e,
        "MATCH (f:Fact) WHERE id(f) = $id SET f.embedding = $v",
        &[("id", id.clone()), ("v", vecv(&[0.0, 1.0, 0.0, 0.0]))],
    )
    .await
    .unwrap();
    assert_eq!(vector_keys(&e).await.len(), 1);

    exec(
        &e,
        "MATCH (f:Fact) WHERE id(f) = $id SET f.embedding = $p",
        &[("id", id.clone()), ("p", pieces)],
    )
    .await
    .unwrap();
    exec(
        &e,
        "MATCH (f:Fact) WHERE id(f) = $id DETACH DELETE f",
        &[("id", id)],
    )
    .await
    .unwrap();
    assert!(vector_keys(&e).await.is_empty());

    // Too many pieces, or pieces of the wrong size, are refused.
    let many = Value::List(vec![vecv(&[1.0, 0.0, 0.0, 0.0]); 65]);
    let err = exec(&e, "CREATE (f:Fact {embedding: $p})", &[("p", many)])
        .await
        .unwrap_err();
    assert!(err.to_string().contains("at most 64"), "{err}");
    let bad = Value::List(vec![vecv(&[1.0, 0.0, 0.0, 0.0]), vecv(&[1.0, 0.0])]);
    let err = exec(&e, "CREATE (f:Fact {embedding: $p})", &[("p", bad)])
        .await
        .unwrap_err();
    assert!(err.to_string().contains("dimensions"), "{err}");
}

#[tokio::test]
async fn client_vectors_are_not_tagged_as_the_servers_model() {
    let mut e = engine().await;
    e.set_embedder(Model::new(66, "ask: ", "doc: "));
    // A vector the client computed, maybe with another model: untagged, so
    // a model with prefixes does not compare it.
    exec(
        &e,
        "CREATE (f:Fact {text: 'client side', embedding: $v})",
        &[("v", vecv(&[1.0, 0.0, 0.0, 0.0]))],
    )
    .await
    .unwrap();
    assert!(vector_only(&e).await.unwrap().rows.is_empty());
    // One the server embedded is tagged and found.
    store(&e, "server side", [1.0, 0.0, 0.0, 0.0]).await;
    assert_eq!(vector_only(&e).await.unwrap().rows.len(), 1);
}
