// SPDX-License-Identifier: Elastic-2.0
//! Time-aware recall: time phrases in a `memory.recall` query ("two weeks
//! ago", "last year", "before the migration", "latest") rank and admit facts
//! by their valid interval, and queries without one rank exactly as with
//! `time_phrases: false`.

use bamboo_core::config::BambooConfig;
use bamboo_core::error::{BambooError, Result};
use bamboo_core::model::Value;
use bamboo_core::ScopeSet;
use bamboo_engine::writer::WriterIdentity;
use bamboo_engine::{Engine, QueryRequest, QueryResponse};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

/// Tuesday 2023-04-18, noon: the `as_of` of every query here.
const NOW: &str = "2023-04-18T12:00:00Z";

async fn engine() -> Engine {
    engine_with(|_| {}).await
}

async fn engine_with(tune: impl FnOnce(&mut BambooConfig)) -> Engine {
    let mut cfg = BambooConfig::in_memory();
    tune(&mut cfg);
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

async fn run(e: &Engine, q: &str, p: &[(&str, Value)]) -> Result<QueryResponse> {
    e.execute(
        &ScopeSet::new("alice"),
        QueryRequest {
            query: q.into(),
            params: p.iter().map(|(k, v)| (k.to_string(), v.clone())).collect(),
            ..QueryRequest::default()
        },
    )
    .await
}

fn s(v: &str) -> Value {
    Value::String(v.into())
}

/// Create a fact valid from `from`; returns its id.
async fn fact(e: &Engine, text: &str, from: &str) -> Value {
    let r = run(
        e,
        "CREATE (f:Fact {text: $t, valid_from: $f}) RETURN f.id AS id",
        &[("t", s(text)), ("f", s(from))],
    )
    .await
    .unwrap();
    s(r.rows[0][0].as_str().unwrap())
}

/// `(text, score)` of each recalled fact, best first.
async fn recall(e: &Engine, q: &str, extra: &[(&str, Value)]) -> Result<Vec<(String, f64)>> {
    let mut opts: BTreeMap<String, Value> = BTreeMap::new();
    opts.insert("as_of".into(), s(NOW));
    for (k, v) in extra {
        opts.insert(k.to_string(), v.clone());
    }
    let r = run(
        e,
        "CALL memory.recall($q, null, $o) YIELD fact, score RETURN fact.text AS t, score",
        &[("q", s(q)), ("o", Value::Map(opts))],
    )
    .await?;
    Ok(r.rows
        .iter()
        .map(|row| {
            (
                row[0].as_str().unwrap_or_default().to_string(),
                row[1].as_f64().unwrap_or(f64::NAN),
            )
        })
        .collect())
}

fn off() -> (&'static str, Value) {
    ("time_phrases", Value::Bool(false))
}

/// The recency weight recall used before it left relevance (0 by default).
fn recency() -> (&'static str, Value) {
    ("w_recency", Value::Float(0.2))
}

fn texts(r: &[(String, f64)]) -> Vec<&str> {
    r.iter().map(|x| x.0.as_str()).collect()
}

async fn hiking() -> Engine {
    hiking_with(|_| {}).await
}

async fn hiking_with(tune: impl FnOnce(&mut BambooConfig)) -> Engine {
    let e = engine_with(tune).await;
    fact(&e, "I went hiking at Yosemite", "2023-03-01T10:00:00Z").await;
    fact(&e, "I went hiking at Big Sur", "2023-04-03T10:00:00Z").await;
    fact(&e, "I went hiking at Mount Tam", "2023-04-15T10:00:00Z").await;
    fact(&e, "I baked sourdough bread", "2023-04-04T10:00:00Z").await;
    fact(
        &e,
        "The team finished the database migration",
        "2023-03-20T09:00:00Z",
    )
    .await;
    fact(&e, "I cooked lasagna for the team", "2023-03-10T19:00:00Z").await;
    fact(&e, "I cooked ramen for the team", "2023-04-12T19:00:00Z").await;
    e
}

#[tokio::test]
async fn queries_without_a_time_phrase_rank_exactly_as_before() {
    let e = hiking().await;
    for q in [
        "Where did I go hiking?",
        "hiking",
        "What did I cook for the team?",
        "How many days ago did I go hiking at Big Sur?",
        "How long did the database migration take?",
        "What did I bake",
        "",
    ] {
        let on = recall(&e, q, &[]).await.unwrap();
        let without = recall(&e, q, &[off()]).await.unwrap();
        assert_eq!(on, without, "{q}");
        // Weights only matter when a phrase is found.
        let heavy = recall(
            &e,
            q,
            &[
                ("w_time", Value::Float(5.0)),
                ("w_latest", Value::Float(5.0)),
            ],
        )
        .await
        .unwrap();
        assert_eq!(on, heavy, "{q}");
    }
}

#[tokio::test]
async fn a_window_ranks_facts_from_that_time_first() {
    let e = hiking().await;
    // With an explicit recency weight (0 by default) and no phrase, the
    // newest hike comes first.
    let plain = recall(
        &e,
        "Where did I go hiking two weeks ago?",
        &[off(), recency()],
    )
    .await
    .unwrap();
    assert_eq!(plain[0].0, "I went hiking at Mount Tam");
    // Two weeks before 2023-04-18 is 2023-04-04, ± 3.5 days: Big Sur.
    let r = recall(&e, "Where did I go hiking two weeks ago?", &[])
        .await
        .unwrap();
    assert_eq!(r[0].0, "I went hiking at Big Sur", "{:?}", texts(&r));
    let r = recall(&e, "Where did I go hiking in March?", &[])
        .await
        .unwrap();
    assert_eq!(r[0].0, "I went hiking at Yosemite", "{:?}", texts(&r));
    let r = recall(&e, "Where did I go hiking last Saturday?", &[])
        .await
        .unwrap();
    assert_eq!(r[0].0, "I went hiking at Mount Tam", "{:?}", texts(&r));
    // The window adds to the score; it never removes current facts.
    assert_eq!(r.len(), plain.len());
    // Even with w_time 0 the window sets what "recent" means: closeness to
    // the time asked about, not to now.
    let r = recall(
        &e,
        "Where did I go hiking two weeks ago?",
        &[("w_time", Value::Float(0.0)), recency()],
    )
    .await
    .unwrap();
    assert_eq!(r[0].0, "I went hiking at Big Sur", "{:?}", texts(&r));
}

#[tokio::test]
async fn an_event_bound_uses_the_events_time() {
    let e = hiking().await;
    let plain = recall(
        &e,
        "What did I cook before the migration?",
        &[off(), recency()],
    )
    .await
    .unwrap();
    assert_eq!(plain[0].0, "I cooked ramen for the team");
    let r = recall(&e, "What did I cook before the migration?", &[])
        .await
        .unwrap();
    let pos = |t: &str| texts(&r).iter().position(|x| *x == t).unwrap();
    assert!(
        pos("I cooked lasagna for the team") < pos("I cooked ramen for the team"),
        "{:?}",
        texts(&r)
    );
    let r = recall(&e, "What did I cook after the migration?", &[])
        .await
        .unwrap();
    let pos = |t: &str| texts(&r).iter().position(|x| *x == t).unwrap();
    assert!(pos("I cooked ramen for the team") < pos("I cooked lasagna for the team"));
    // An event nobody wrote down names no window.
    let a = recall(&e, "What did I cook before the zeppelin launch?", &[])
        .await
        .unwrap();
    let b = recall(&e, "What did I cook before the zeppelin launch?", &[off()])
        .await
        .unwrap();
    assert_eq!(a, b);
}

#[tokio::test]
async fn a_window_admits_facts_superseded_since() {
    let e = engine().await;
    let paris = fact(&e, "I live in Paris", "2021-01-01T00:00:00Z").await;
    let berlin = fact(&e, "I live in Berlin", "2023-02-01T00:00:00Z").await;
    run(
        &e,
        "CALL memory.invalidate($o, $n, '2023-02-01T00:00:00Z') YIELD edge RETURN edge",
        &[("o", paris), ("n", berlin)],
    )
    .await
    .unwrap();
    // Current truth only: Paris was superseded.
    let r = recall(&e, "Where do I live?", &[]).await.unwrap();
    assert_eq!(texts(&r), ["I live in Berlin"]);
    // "last year" (2022) is when Paris was true.
    let r = recall(&e, "Where did I live last year?", &[])
        .await
        .unwrap();
    assert_eq!(texts(&r), ["I live in Paris", "I live in Berlin"]);
    let r = recall(&e, "Where did I live last year?", &[off()])
        .await
        .unwrap();
    assert_eq!(texts(&r), ["I live in Berlin"]);
    // A window that ends before Paris began admits nothing new.
    let r = recall(&e, "Where did I live in 2019?", &[]).await.unwrap();
    assert_eq!(texts(&r), ["I live in Berlin"]);
}

#[tokio::test]
async fn latest_prefers_the_newest_fact() {
    let e = engine().await;
    fact(&e, "My phone is a Pixel", "2023-01-05T00:00:00Z").await;
    fact(&e, "My phone is an iPhone", "2023-04-01T00:00:00Z").await;
    fact(&e, "My phone is a Nokia", "2022-06-01T00:00:00Z").await;
    let no_recency = ("w_recency", Value::Float(0.0));
    // Off by default; a caller who wants it passes a weight.
    let latest = ("w_latest", Value::Float(0.05));
    let r = recall(
        &e,
        "What is my latest phone?",
        &[no_recency.clone(), latest.clone()],
    )
    .await
    .unwrap();
    assert_eq!(
        texts(&r),
        [
            "My phone is an iPhone",
            "My phone is a Pixel",
            "My phone is a Nokia"
        ]
    );
    let base = recall(
        &e,
        "What is my latest phone?",
        &[no_recency.clone(), latest, off()],
    )
    .await
    .unwrap();
    let score = |r: &[(String, f64)], t: &str| r.iter().find(|x| x.0 == t).unwrap().1;
    let gain = score(&r, "My phone is an iPhone") - score(&base, "My phone is an iPhone");
    assert!((gain - 0.05).abs() < 1e-9, "{gain}");
    assert_eq!(
        score(&r, "My phone is a Nokia"),
        score(&base, "My phone is a Nokia")
    );
}

#[tokio::test]
async fn recency_and_confidence_only_break_ties_by_default() {
    let e = engine().await;
    for (from, conf) in [
        ("2023-01-01T00:00:00Z", 1.0),
        ("2023-03-01T00:00:00Z", 1.0),
        ("2023-02-01T00:00:00Z", 0.5),
    ] {
        run(
            &e,
            "CREATE (f:Fact {text: 'standup is at ten', valid_from: $f, confidence: $c}) RETURN f",
            &[("f", s(from)), ("c", Value::Float(conf))],
        )
        .await
        .unwrap();
    }
    // Same text, same relevance: higher confidence first, then the newer.
    let r = recall(&e, "when is standup", &[]).await.unwrap();
    assert_eq!(r.len(), 3);
    assert!(r.iter().all(|x| x.1 == r[0].1), "{r:?}");
    let rows = standup(&e, &[]).await;
    let conf: Vec<f64> = rows.iter().map(|r| r[1].as_f64().unwrap()).collect();
    assert_eq!(conf, [1.0, 1.0, 0.5]);
    assert!(rows[0][0].as_str().unwrap() > rows[1][0].as_str().unwrap());
    // As explicit options they are part of the score again.
    let rows = standup(&e, &[("w_confidence", Value::Float(0.15)), recency()]).await;
    let scores: Vec<f64> = rows.iter().map(|r| r[2].as_f64().unwrap()).collect();
    assert!(scores[0] > scores[1] && scores[1] > scores[2], "{scores:?}");
}

/// `(valid_from, confidence, score)` rows for the standup question.
async fn standup(e: &Engine, extra: &[(&str, Value)]) -> Vec<Vec<serde_json::Value>> {
    let mut o: BTreeMap<String, Value> = BTreeMap::new();
    o.insert("as_of".into(), s(NOW));
    for (k, v) in extra {
        o.insert(k.to_string(), v.clone());
    }
    run(
        e,
        "CALL memory.recall('when is standup', null, $o) YIELD fact, score \
         RETURN fact.valid_from AS f, fact.confidence AS c, score",
        &[("o", Value::Map(o))],
    )
    .await
    .unwrap()
    .rows
}

#[tokio::test]
async fn time_options_are_checked() {
    let e = engine().await;
    for (k, v) in [
        ("time_phrases", s("yes")),
        ("w_time", Value::Float(-1.0)),
        ("w_latest", s("x")),
    ] {
        let err = recall(&e, "hiking", &[(k, v)]).await.unwrap_err();
        assert!(matches!(err, BambooError::InvalidArgument(_)), "{k}: {err}");
    }
    assert!(
        recall(&e, "hiking last week", &[("time_phrases", Value::Null)])
            .await
            .is_ok()
    );
}

/// Consolidation closes the older of two identical facts with
/// `SUPERSEDES`; a window that admits the old one must not return the same
/// text twice.
#[tokio::test]
async fn a_window_does_not_return_a_superseded_twin() {
    let e = engine().await;
    let old = fact(&e, "I live in Paris", "2022-03-01T00:00:00Z").await;
    let new = fact(&e, "I live in Paris", "2023-02-01T00:00:00Z").await;
    run(
        &e,
        "CALL memory.invalidate($o, $n, '2023-02-01T00:00:00Z') YIELD edge RETURN edge",
        &[("o", old), ("n", new)],
    )
    .await
    .unwrap();
    let r = recall(&e, "Where did I live last year?", &[])
        .await
        .unwrap();
    assert_eq!(texts(&r), ["I live in Paris"]);
}

/// Placing an event bound costs a second posting scan, and the window it
/// gives can admit more facts. When the lookup or the recall with its window
/// would not fit in the scan budget, the event is dropped: a recall that fits
/// without time phrases never fails because of one, at any budget.
#[tokio::test]
async fn an_event_lookup_never_exceeds_the_scan_budget() {
    let q = "What did I cook before the migration?";
    let fits = |limit: u64| async move {
        let e = hiking_with(|c| c.engine.limits.max_scanned_keys = limit).await;
        recall(&e, q, &[off()]).await.is_ok()
    };
    // Smallest budget the plain recall fits in.
    let (mut lo, mut hi) = (1u64, 4_096u64);
    assert!(fits(hi).await);
    while lo < hi {
        let mid = (lo + hi) / 2;
        if fits(mid).await {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    let e = hiking_with(|c| c.engine.limits.max_scanned_keys = lo).await;
    let with = recall(&e, q, &[]).await.unwrap();
    let without = recall(&e, q, &[off()]).await.unwrap();
    assert_eq!(with, without, "no room for the lookup: no window");
    // Every budget between that and one that fits the windowed recall works,
    // including those where the lookup fits but the rest of the recall with
    // the window would not.
    let mut full = lo;
    loop {
        let e = hiking_with(|c| c.engine.limits.max_scanned_keys = full).await;
        let r = recall(&e, q, &[]).await;
        assert!(r.is_ok(), "budget {full}: {r:?}");
        if r.unwrap() != without {
            break;
        }
        full += 1;
        assert!(full < lo + 4_096, "the window never applied");
    }
    // With room to spare, the event places the window as usual.
    let e = hiking_with(|c| c.engine.limits.max_scanned_keys = 100_000).await;
    let r = recall(&e, q, &[]).await.unwrap();
    let pos = |t: &str| texts(&r).iter().position(|x| *x == t).unwrap();
    assert!(pos("I cooked lasagna for the team") < pos("I cooked ramen for the team"));
}
