// SPDX-License-Identifier: Elastic-2.0
//! Server-side embeddings: `memory.recall` embeds query text itself.

use async_trait::async_trait;
use bamboo_core::config::BambooConfig;
use bamboo_core::error::{BambooError, Result};
use bamboo_core::model::Value;
use bamboo_core::ScopeSet;
use bamboo_engine::embed::Embedder;
use bamboo_engine::writer::WriterIdentity;
use bamboo_engine::{Engine, QueryRequest};
use slatedb::object_store::memory::InMemory;
use slatedb::object_store::ObjectStore;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// Maps a few topics to fixed directions, so meaning matches without shared words.
#[derive(Debug, Default)]
struct Topics {
    calls: AtomicUsize,
    fail: bool,
}

#[async_trait]
impl Embedder for Topics {
    fn dims(&self) -> usize {
        4
    }
    fn describe(&self) -> String {
        "topics".into()
    }
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.fail {
            return Err(BambooError::Unavailable("down".into()));
        }
        Ok(texts
            .iter()
            .map(|t| {
                let t = t.to_lowercase();
                if ["checkout", "card", "payment"]
                    .iter()
                    .any(|w| t.contains(w))
                {
                    vec![1.0, 0.0, 0.0, 0.0]
                } else {
                    vec![0.0, 1.0, 0.0, 0.0]
                }
            })
            .collect())
    }
}

async fn engine(e: Arc<Topics>) -> Engine {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let mut cfg = BambooConfig::in_memory();
    cfg.engine.default_vec_dims = 4;
    let mut engine = Engine::open_writers(
        store,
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
    .unwrap();
    engine.set_embedder(e);
    engine
}

async fn run(e: &Engine, q: &str, p: &[(&str, Value)]) -> Vec<Vec<serde_json::Value>> {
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
    .unwrap()
    .rows
}

fn vecv(v: &[f32]) -> Value {
    Value::List(v.iter().map(|x| Value::Float(f64::from(*x))).collect())
}

#[tokio::test]
async fn recall_embeds_the_query_text() {
    let topics = Arc::new(Topics::default());
    let e = engine(topics.clone()).await;
    for (text, v) in [
        (
            "card charges were declined at the till",
            [1.0, 0.0, 0.0, 0.0],
        ),
        ("it rained all weekend", [0.0, 1.0, 0.0, 0.0]),
    ] {
        run(
            &e,
            "CREATE (f:Fact {text: $t, embedding: $v})",
            &[("t", Value::String(text.into())), ("v", vecv(&v))],
        )
        .await;
    }
    // No word in common with the stored fact: only the vector can find it.
    let rows = run(
        &e,
        "CALL memory.recall($q) YIELD text, via RETURN text, via",
        &[("q", Value::String("checkout problems".into()))],
    )
    .await;
    assert_eq!(
        rows[0][0], "card charges were declined at the till",
        "{rows:?}"
    );
    assert_eq!(rows[0][1], serde_json::json!(["vector"]));
    assert_eq!(topics.calls.load(Ordering::SeqCst), 1);

    // A vector passed by the caller is used as is.
    run(
        &e,
        "CALL memory.recall($q, $v) YIELD text RETURN text",
        &[
            ("q", Value::String("x".into())),
            ("v", vecv(&[0.0, 1.0, 0.0, 0.0])),
        ],
    )
    .await;
    assert_eq!(topics.calls.load(Ordering::SeqCst), 1);
    e.close().await.unwrap();
}

#[tokio::test]
async fn recall_falls_back_to_keywords_when_embedding_fails() {
    let topics = Arc::new(Topics {
        fail: true,
        ..Topics::default()
    });
    let e = engine(topics.clone()).await;
    run(
        &e,
        "CREATE (f:Fact {text: 'checkout-api returns ERR_504'})",
        &[],
    )
    .await;
    let rows = run(
        &e,
        "CALL memory.recall($q) YIELD text, via RETURN text, via",
        &[("q", Value::String("ERR_504".into()))],
    )
    .await;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][1], serde_json::json!(["bm25"]));
    assert_eq!(topics.calls.load(Ordering::SeqCst), 1);
    e.close().await.unwrap();
}
