// SPDX-License-Identifier: Elastic-2.0
//! Graph expansion across sessions: a recall hop that reaches an `:Entity`
//! goes on to the entity's other facts, so facts recorded at different times
//! about the same person or project reach each other. Busy entities are not
//! crossed, hidden facts stay hidden, and a store without entities ranks
//! exactly as with the crossing turned off.

use bamboo_core::config::BambooConfig;
use bamboo_core::error::Result;
use bamboo_core::model::Value;
use bamboo_core::ScopeSet;
use bamboo_engine::writer::WriterIdentity;
use bamboo_engine::{Engine, QueryRequest, QueryResponse};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

async fn engine() -> Engine {
    let cfg = BambooConfig::in_memory();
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

fn alice() -> ScopeSet {
    ScopeSet {
        company: true,
        ..ScopeSet::new("alice")
    }
}

async fn run_as(e: &Engine, who: &ScopeSet, q: &str, p: &[(&str, Value)]) -> Result<QueryResponse> {
    e.execute(
        who,
        QueryRequest {
            query: q.into(),
            params: p.iter().map(|(k, v)| (k.to_string(), v.clone())).collect(),
            ..QueryRequest::default()
        },
    )
    .await
}

async fn run(e: &Engine, q: &str, p: &[(&str, Value)]) -> QueryResponse {
    run_as(e, &alice(), q, p).await.unwrap()
}

fn s(v: &str) -> Value {
    Value::String(v.into())
}

async fn fact(e: &Engine, text: &str) -> Value {
    let r = run(
        e,
        "CREATE (f:Fact {text: $t}) RETURN f.id AS id",
        &[("t", s(text))],
    )
    .await;
    s(r.rows[0][0].as_str().unwrap())
}

async fn entity(e: &Engine, name: &str) -> Value {
    let r = run(
        e,
        "CREATE (n:Entity {name: $n, visibility: 'company'}) RETURN n.id AS id",
        &[("n", s(name))],
    )
    .await;
    s(r.rows[0][0].as_str().unwrap())
}

async fn link(e: &Engine, who: &ScopeSet, from: &Value, rel: &str, to: &Value) {
    run_as(
        e,
        who,
        &format!("MATCH (a), (b) WHERE a.id = $a AND b.id = $b CREATE (a)-[:{rel}]->(b)"),
        &[("a", from.clone()), ("b", to.clone())],
    )
    .await
    .unwrap();
}

/// `(text, Some(1) when reached through the graph, else Some(0))` of each
/// recalled fact, best first.
async fn recall_as(
    e: &Engine,
    who: &ScopeSet,
    q: &str,
    extra: &[(&str, Value)],
) -> Vec<(String, Option<i64>)> {
    let opts: BTreeMap<String, Value> = extra
        .iter()
        .map(|(k, v)| (k.to_string(), v.clone()))
        .collect();
    let r = run_as(
        e,
        who,
        "CALL memory.recall($q, null, $o) YIELD fact, via RETURN fact.text AS t, via",
        &[("q", s(q)), ("o", Value::Map(opts))],
    )
    .await
    .unwrap();
    r.rows
        .iter()
        .map(|row| {
            let graph = row[1]
                .as_array()
                .unwrap()
                .iter()
                .any(|v| v.as_str() == Some("graph"));
            (row[0].as_str().unwrap().to_string(), Some(i64::from(graph)))
        })
        .collect()
}

async fn recall(e: &Engine, q: &str, extra: &[(&str, Value)]) -> Vec<(String, Option<i64>)> {
    recall_as(e, &alice(), q, extra).await
}

fn texts(v: &[(String, Option<i64>)]) -> Vec<&str> {
    v.iter().map(|x| x.0.as_str()).collect()
}

#[tokio::test]
async fn a_shared_entity_brings_in_facts_from_other_sessions() {
    let e = engine().await;
    let emma = entity(&e, "Emma").await;
    let negroni = fact(&e, "Emma showed me how to make a negroni").await;
    let later = fact(&e, "made three more at home this month").await;
    let other = fact(&e, "the bus was late again").await;
    link(&e, &alice(), &negroni, "MENTIONS", &emma).await;
    link(&e, &alice(), &later, "MENTIONS", &emma).await;

    let r = recall(&e, "negroni", &[]).await;
    assert_eq!(
        r[0],
        ("Emma showed me how to make a negroni".into(), Some(0))
    );
    assert!(
        r.contains(&("made three more at home this month".into(), Some(1))),
        "{r:?}"
    );
    assert!(!texts(&r).contains(&"the bus was late again"));
    let _ = other;

    // Turned off, the entity is a dead end at one hop.
    let off = recall(&e, "negroni", &[("entity_fanout", Value::Int(0))]).await;
    assert_eq!(texts(&off), vec!["Emma showed me how to make a negroni"]);
    // entity_decay scales what the related fact gets.
    let r = run(
        &e,
        "CALL memory.recall('negroni', null, {entity_decay: 0.25}) YIELD fact, score \
         RETURN fact.text AS t, score",
        &[],
    )
    .await;
    let rrf = |t: &str| {
        r.rows
            .iter()
            .find(|row| row[0].as_str() == Some(t))
            .and_then(|row| row[1].as_f64())
            .unwrap()
    };
    let ratio =
        rrf("made three more at home this month") / rrf("Emma showed me how to make a negroni");
    assert!((ratio - 0.25).abs() < 1e-9, "{ratio}");
}

#[tokio::test]
async fn a_fact_reached_through_entities_gains_once() {
    let e = engine().await;
    let a = fact(&e, "planning the launch with Priya and Tom").await;
    let b = fact(&e, "launch dinner booked").await;
    let c = fact(&e, "Priya moved desks").await;
    for name in ["Priya", "Tom"] {
        let n = entity(&e, name).await;
        link(&e, &alice(), &a, "MENTIONS", &n).await;
        if name == "Priya" {
            link(&e, &alice(), &c, "MENTIONS", &n).await;
        }
        link(&e, &alice(), &n, "ATTENDED", &b).await;
    }
    let r = run(
        &e,
        "CALL memory.recall('planning', null, {}) YIELD fact, score RETURN fact.text AS t, score",
        &[],
    )
    .await;
    let rrf = |t: &str| {
        r.rows
            .iter()
            .find(|row| row[0].as_str() == Some(t))
            .and_then(|row| row[1].as_f64())
            .unwrap()
    };
    // Reached through two entities, credited once (entity_decay 0.05 of the
    // seed); edge direction does not matter.
    let top = rrf("planning the launch with Priya and Tom");
    assert!((rrf("launch dinner booked") / top - 0.05).abs() < 1e-9);
    assert!((rrf("Priya moved desks") / top - 0.05).abs() < 1e-9);
}

#[tokio::test]
async fn only_the_top_seeds_cross_entities() {
    let e = engine().await;
    let n = entity(&e, "Dana").await;
    // "garden" matches three facts; the one ranked second mentions Dana.
    let mut seeds = Vec::new();
    for t in [
        "garden garden garden plans",
        "garden garden notes",
        "the garden needs water and soil and sun",
    ] {
        seeds.push(fact(&e, t).await);
    }
    let other = fact(&e, "Dana lent me a ladder").await;
    link(&e, &alice(), &seeds[1], "MENTIONS", &n).await;
    link(&e, &alice(), &other, "MENTIONS", &n).await;
    // The default (2) crosses from the top two.
    let r = recall(&e, "garden", &[]).await;
    assert_eq!(r[1].0, "garden garden notes", "{r:?}");
    assert!(texts(&r).contains(&"Dana lent me a ladder"));
    let one = recall(&e, "garden", &[("entity_seeds", Value::Int(1))]).await;
    assert!(!texts(&one).contains(&"Dana lent me a ladder"), "{one:?}");
}

#[tokio::test]
async fn busy_entities_are_not_crossed() {
    let e = engine().await;
    let me = entity(&e, "me").await;
    let seed = fact(&e, "renewed the passport").await;
    link(&e, &alice(), &seed, "MENTIONS", &me).await;
    for i in 0..4 {
        let f = fact(&e, &format!("unrelated note {i}")).await;
        link(&e, &alice(), &f, "MENTIONS", &me).await;
    }
    // Five links: crossed with room for them, not with a fanout of 4.
    let wide = recall(&e, "passport", &[("entity_fanout", Value::Int(5))]).await;
    assert_eq!(wide.len(), 5, "{wide:?}");
    let narrow = recall(&e, "passport", &[("entity_fanout", Value::Int(4))]).await;
    assert_eq!(texts(&narrow), vec!["renewed the passport"]);
}

#[tokio::test]
async fn crossing_an_entity_never_reveals_hidden_facts() {
    let e = engine().await;
    let project = entity(&e, "Atlas").await;
    let mine = fact(&e, "Atlas kickoff went well").await;
    link(&e, &alice(), &mine, "ABOUT", &project).await;
    let bob = ScopeSet {
        company: true,
        ..ScopeSet::new("bob")
    };
    let secret = run_as(
        &e,
        &bob,
        "CREATE (f:Fact {text: 'Atlas budget is being cut'}) RETURN f.id AS id",
        &[],
    )
    .await
    .unwrap();
    let secret = s(secret.rows[0][0].as_str().unwrap());
    link(&e, &bob, &secret, "ABOUT", &project).await;
    // A superseded fact is outside the current view as well.
    let old = fact(&e, "Atlas ships in May").await;
    link(&e, &alice(), &old, "ABOUT", &project).await;
    let new = fact(&e, "the release date moved").await;
    run(
        &e,
        "CALL memory.invalidate($old, $new) YIELD edge RETURN edge",
        &[("old", old), ("new", new)],
    )
    .await;

    let r = recall(&e, "kickoff", &[]).await;
    assert_eq!(texts(&r), vec!["Atlas kickoff went well"], "{r:?}");
    // Bob sees his own fact through the shared entity, not Alice's.
    let b = recall_as(&e, &bob, "budget", &[]).await;
    assert_eq!(texts(&b), vec!["Atlas budget is being cut"]);
}

#[tokio::test]
async fn without_entities_ranking_is_unchanged() {
    let e = engine().await;
    let mut ids = Vec::new();
    for t in [
        "deploy failed on friday",
        "rolled back the deploy",
        "deploy notes are in the wiki",
        "lunch with the team",
        "friday retro moved",
    ] {
        ids.push(fact(&e, t).await);
    }
    link(&e, &alice(), &ids[1], "FOLLOWS", &ids[0]).await;
    link(&e, &alice(), &ids[4], "SAME_AS", &ids[0]).await;
    link(&e, &alice(), &ids[3], "RELATED", &ids[2]).await;

    for q in ["deploy", "friday", "team lunch"] {
        for hops in [0, 1, 2] {
            let h = ("hops", Value::Int(hops));
            let on = recall(&e, q, std::slice::from_ref(&h)).await;
            let off = recall(&e, q, &[h, ("entity_fanout", Value::Int(0))]).await;
            assert_eq!(on, off, "query {q:?}, hops {hops}");
        }
    }
    // Every edge type is followed.
    let r = recall(&e, "rolled", &[]).await;
    assert!(
        r.contains(&("deploy failed on friday".into(), Some(1))),
        "{r:?}"
    );
    // SAME_AS too, but a twin of a returned fact says the same and is skipped.
    let r = recall(&e, "retro", &[]).await;
    assert_eq!(texts(&r), vec!["friday retro moved"]);
}

#[tokio::test]
async fn bad_expansion_options_are_rejected() {
    let e = engine().await;
    for o in [
        "{hop_decay: -1}",
        "{entity_fanout: -2}",
        "{entity_fanout: 'x'}",
        "{entity_decay: -0.1}",
    ] {
        let err = run_as(
            &e,
            &alice(),
            &format!("CALL memory.recall('x', null, {o}) YIELD fact RETURN fact"),
            &[],
        )
        .await;
        assert!(err.is_err(), "{o}");
    }
}

#[tokio::test]
async fn context_vertices_do_not_shrink_relevance() {
    // An entity mentioned by every match collects more score during
    // expansion than any fact; relevance is still relative to the best fact.
    let e = engine().await;
    let n = entity(&e, "Atlas").await;
    for t in [
        "deploy notes: Atlas rollout",
        "deploy window for Atlas",
        "Atlas deploy checklist",
    ] {
        let f = fact(&e, t).await;
        link(&e, &alice(), &f, "MENTIONS", &n).await;
    }
    let top = |hops: i64| {
        let e = &e;
        async move {
            let r = run(
                e,
                "CALL memory.recall('deploy Atlas', null, {hops: $h, entity_fanout: 0}) \
                 YIELD score RETURN max(score) AS s",
                &[("h", Value::Int(hops))],
            )
            .await;
            r.rows[0][0].as_f64().unwrap()
        }
    };
    let (alone, expanded) = (top(0).await, top(1).await);
    assert!((alone - expanded).abs() < 1e-9, "{alone} vs {expanded}");
    assert!((alone - 0.65).abs() < 1e-9, "{alone}");
}

#[tokio::test]
async fn hidden_links_do_not_make_an_entity_busy() {
    let e = engine().await;
    let project = entity(&e, "Atlas").await;
    let mine = fact(&e, "Atlas kickoff went well").await;
    let related = fact(&e, "booked the review room").await;
    link(&e, &alice(), &mine, "ABOUT", &project).await;
    link(&e, &alice(), &related, "ABOUT", &project).await;
    // Bob's private facts about the same entity: three more links Alice
    // cannot see, so five edges against a fanout of 4.
    let bob = ScopeSet {
        company: true,
        ..ScopeSet::new("bob")
    };
    for i in 0..3 {
        let r = run_as(
            &e,
            &bob,
            "CREATE (f:Fact {text: $t}) RETURN f.id AS id",
            &[("t", s(&format!("Atlas private note {i}")))],
        )
        .await
        .unwrap();
        let f = s(r.rows[0][0].as_str().unwrap());
        link(&e, &bob, &f, "ABOUT", &project).await;
    }
    let r = recall(&e, "kickoff", &[]).await;
    assert_eq!(
        texts(&r),
        vec!["Atlas kickoff went well", "booked the review room"],
        "{r:?}"
    );
}

#[tokio::test]
async fn fanout_counts_vertices_not_edges() {
    let e = engine().await;
    let n = entity(&e, "Dana").await;
    let seed = fact(&e, "Dana fixed the boiler").await;
    let mut all = vec![seed.clone()];
    for t in [
        "Dana lent me a ladder",
        "dinner at Dana's",
        "Dana moved to Leeds",
    ] {
        all.push(fact(&e, t).await);
    }
    // Two edges per fact: eight edges, four vertices.
    for f in &all {
        link(&e, &alice(), f, "MENTIONS", &n).await;
        link(&e, &alice(), f, "ABOUT", &n).await;
    }
    let r = recall(&e, "boiler", &[]).await;
    assert_eq!(r.len(), 4, "{r:?}");
}

/// Three "garden" seeds, best first.
async fn garden(e: &Engine) -> Vec<Value> {
    let mut seeds = Vec::new();
    for t in [
        "garden garden garden plans",
        "garden garden notes",
        "the garden needs water and soil and sun",
    ] {
        seeds.push(fact(e, t).await);
    }
    seeds
}

#[tokio::test]
async fn a_second_hop_does_not_favour_weaker_seeds() {
    // Seeds 1 and 3 each mention a quiet entity. Only seed 1 crosses its
    // entity; a second hop must not pass seed 3's entity on at hop_decay².
    let e = engine().await;
    let seeds = garden(&e).await;
    let near_best = fact(&e, "Dana lent me a ladder").await;
    let near_weak = fact(&e, "Lee painted the fence").await;
    for (seed, name, f) in [
        (&seeds[0], "Dana", &near_best),
        (&seeds[2], "Lee", &near_weak),
    ] {
        let n = entity(&e, name).await;
        link(&e, &alice(), seed, "MENTIONS", &n).await;
        link(&e, &alice(), f, "MENTIONS", &n).await;
    }
    let r = recall(&e, "garden", &[("hops", Value::Int(2))]).await;
    assert!(texts(&r).contains(&"Dana lent me a ladder"), "{r:?}");
    assert!(!texts(&r).contains(&"Lee painted the fence"), "{r:?}");
    // With crossing off, the second hop goes through entities as before.
    let off = recall(
        &e,
        "garden",
        &[("hops", Value::Int(2)), ("entity_fanout", Value::Int(0))],
    )
    .await;
    assert!(texts(&off).contains(&"Lee painted the fence"), "{off:?}");
}

#[tokio::test]
async fn a_fact_next_to_another_seed_does_not_gain_through_an_entity() {
    let e = engine().await;
    let seeds = garden(&e).await;
    let n = entity(&e, "Dana").await;
    let f = fact(&e, "Dana lent me a ladder").await;
    link(&e, &alice(), &seeds[0], "MENTIONS", &n).await;
    link(&e, &alice(), &f, "MENTIONS", &n).await;
    // The same fact is one hop from seed 2 directly.
    link(&e, &alice(), &seeds[1], "RELATES_TO", &f).await;
    let r = run(
        &e,
        "CALL memory.recall('garden', null, {}) YIELD fact, score RETURN fact.text AS t, score",
        &[],
    )
    .await;
    let score = |t: &str| {
        r.rows
            .iter()
            .find(|row| row[0].as_str() == Some(t))
            .and_then(|row| row[1].as_f64())
            .unwrap()
    };
    let ratio = score("Dana lent me a ladder") / score("garden garden notes");
    assert!((ratio - 0.5).abs() < 1e-9, "{ratio}");
}
