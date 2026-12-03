// SPDX-License-Identifier: Elastic-2.0
//! Suggested memories: one test per rule, through Cypher.

use bamboo_core::config::BambooConfig;
use bamboo_core::error::{BambooError, Result};
use bamboo_core::keys::{Key, P_SUGGESTION};
use bamboo_core::model::{encode_record, SuggestionRecord, Value};
use bamboo_core::{ObjectId, ScopeSet};
use bamboo_engine::kv::KvRead;
use bamboo_engine::writer::{Begin, WriterIdentity};
use bamboo_engine::{Engine, QueryRequest, QueryResponse};
use serde_json::Value as J;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

async fn engine_with(enabled: bool, max_pending: usize) -> Engine {
    let mut cfg = BambooConfig::in_memory();
    cfg.engine.suggestions.enabled = enabled;
    cfg.engine.suggestions.max_pending = max_pending;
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

async fn engine() -> Engine {
    engine_with(true, 50).await
}

/// Callers whose name starts with `co:` may also publish company-wide.
fn scope(who: &str) -> ScopeSet {
    match who.strip_prefix("co:") {
        Some(name) => ScopeSet {
            company: true,
            ..ScopeSet::new(name)
        },
        None => ScopeSet::new(who),
    }
}

async fn run(e: &Engine, who: &str, q: &str, p: &[(&str, Value)]) -> Result<QueryResponse> {
    let params: BTreeMap<String, Value> =
        p.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
    e.execute(
        &scope(who),
        QueryRequest {
            query: q.into(),
            params,
            ..QueryRequest::default()
        },
    )
    .await
}

fn s(v: &str) -> Value {
    Value::String(v.into())
}

/// `memory.suggest` as `who`: (id, status, reason).
async fn suggest(e: &Engine, who: &str, text: &str, about: &[&str]) -> (J, String, J) {
    let about = Value::List(about.iter().map(|a| s(a)).collect());
    let r = run(
        e,
        who,
        "CALL memory.suggest($t, {about: $a}) YIELD id, status, reason RETURN id, status, reason",
        &[("t", s(text)), ("a", about)],
    )
    .await
    .unwrap();
    let row = &r.rows[0];
    (
        row[0].clone(),
        row[1].as_str().unwrap().to_string(),
        row[2].clone(),
    )
}

/// Suggestion texts listed for `who`.
async fn listed(e: &Engine, who: &str) -> Vec<String> {
    run(
        e,
        who,
        "CALL memory.suggestions() YIELD text RETURN text",
        &[],
    )
    .await
    .unwrap()
    .rows
    .iter()
    .map(|r| r[0].as_str().unwrap().to_string())
    .collect()
}

const APPROVE: &str = "CREATE (f:Fact {text: $t}) WITH f \
    CALL memory.approve($sg, f) YIELD node \
    RETURN id(node), labels(node), node.confidence, node.visibility";

async fn approve(e: &Engine, who: &str, sg: &J, text: &str) -> Result<QueryResponse> {
    run(
        e,
        who,
        APPROVE,
        &[("t", s(text)), ("sg", s(sg.as_str().unwrap()))],
    )
    .await
}

async fn nodes(e: &Engine, who: &str) -> i64 {
    run(e, who, "MATCH (n) RETURN count(n)", &[])
        .await
        .unwrap()
        .rows[0][0]
        .as_i64()
        .unwrap()
}

async fn keyword(e: &Engine, who: &str, q: &str) -> usize {
    run(
        e,
        who,
        "CALL memory.keyword($q, 10) YIELD id RETURN id",
        &[("q", s(q))],
    )
    .await
    .unwrap()
    .rows
    .len()
}

const FACT: &str = "Deploys go out on Tuesdays after the billing freeze";

#[tokio::test]
async fn rule_1_nothing_is_stored_until_a_person_approves() {
    let e = engine().await;
    let (id, status, _) = suggest(&e, "alice", FACT, &["billing"]).await;
    assert_eq!(status, "held");
    assert_eq!(nodes(&e, "alice").await, 0);
    assert_eq!(keyword(&e, "alice", "Tuesdays").await, 0);
    let recalled = run(
        &e,
        "alice",
        "CALL memory.recall('deploys Tuesdays', null, {hops: 0}) YIELD id RETURN id",
        &[],
    )
    .await
    .unwrap();
    assert!(recalled.rows.is_empty());
    assert_eq!(listed(&e, "alice").await, [FACT]);

    let r = approve(&e, "alice", &id, FACT).await.unwrap();
    assert_eq!(r.rows.len(), 1);
    assert_eq!(keyword(&e, "alice", "Tuesdays").await, 1);
    assert!(
        listed(&e, "alice").await.is_empty(),
        "approved: no longer held"
    );
    // A suggestion is approved once.
    let again = approve(&e, "alice", &id, FACT).await.unwrap_err();
    assert!(matches!(again, BambooError::NotFound(_)), "{again}");
    assert_eq!(
        nodes(&e, "alice").await,
        1,
        "the failed approval wrote nothing"
    );
}

#[tokio::test]
async fn rule_2_suggestions_are_about_the_work_not_people() {
    let e = engine().await;
    let (id, status, reason) = suggest(&e, "alice", "Chris is lazy and always late", &[]).await;
    assert_eq!((id, status.as_str()), (J::Null, "filtered"));
    assert!(reason
        .as_str()
        .unwrap()
        .contains("judgement about a person"));
    assert!(listed(&e, "alice").await.is_empty());
}

#[tokio::test]
async fn rule_3_health_hr_private_life_and_secrets_are_filtered() {
    let e = engine().await;
    for (text, why) in [
        ("Sam is on sick leave until March", "health"),
        ("Dana's salary goes up in June", "HR"),
        ("Kim is going through a divorce", "private life"),
        ("The staging password is hunter2", "secret"),
    ] {
        let (id, status, reason) = suggest(&e, "alice", text, &[]).await;
        assert_eq!((id, status.as_str()), (J::Null, "filtered"), "{text}");
        assert!(
            reason.as_str().unwrap().starts_with(why),
            "{text}: {reason}"
        );
    }
    assert!(listed(&e, "alice").await.is_empty());
    assert_eq!(nodes(&e, "alice").await, 0);
}

#[tokio::test]
async fn rule_4_approved_memories_are_private_and_shared_separately() {
    let e = engine().await;
    // Alice may publish company-wide, but not by approving a suggestion.
    let alice = "co:alice";
    let (id, _, _) = suggest(&e, alice, FACT, &[]).await;
    let err = run(
        &e,
        alice,
        "CREATE (f:Fact {text: $t, visibility: 'company'}) WITH f \
         CALL memory.approve($sg, f) YIELD node RETURN node",
        &[("t", s(FACT)), ("sg", s(id.as_str().unwrap()))],
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("private fact"), "{err}");
    assert_eq!(nodes(&e, alice).await, 0, "nothing was written");
    assert_eq!(listed(&e, alice).await, [FACT]);

    let r = approve(&e, alice, &id, FACT).await.unwrap();
    assert_eq!(r.rows[0][3], J::from("private"));
    let fact = r.rows[0][0].as_str().unwrap().to_string();
    assert_eq!(
        keyword(&e, "co:bob", "Tuesdays").await,
        0,
        "bob cannot see it"
    );

    // Sharing is a separate, deliberate step.
    run(
        &e,
        alice,
        "MATCH (f:Fact) WHERE id(f) = $id SET f.visibility = 'company'",
        &[("id", s(&fact))],
    )
    .await
    .unwrap();
    assert_eq!(keyword(&e, "co:bob", "Tuesdays").await, 1);
}

#[tokio::test]
async fn rule_5_labelled_lower_confidence_and_expiring() {
    let e = engine().await;
    let (id, _, _) = suggest(&e, "alice", FACT, &[]).await;
    let r = approve(&e, "alice", &id, FACT).await.unwrap();
    let labels = r.rows[0][1].as_array().unwrap();
    assert!(labels.contains(&J::from("Suggested")), "{labels:?}");
    assert_eq!(r.rows[0][2].as_f64(), Some(0.6));
    assert_eq!(
        run(&e, "alice", "MATCH (f:Suggested) RETURN count(f)", &[])
            .await
            .unwrap()
            .rows[0][0],
        J::from(1)
    );

    // An unapproved suggestion past its time is neither listed nor kept.
    let w = e
        .handle(&e.partitions()[0])
        .unwrap()
        .writer
        .clone()
        .unwrap();
    let old = SuggestionRecord {
        id: ObjectId::new(),
        owner: "alice".into(),
        text: "an old idea".into(),
        about: vec![],
        source: None,
        created_at: 1,
        expires_at: 2,
    };
    let Begin::Fresh(mut txn) = w.begin(None).await.unwrap() else {
        panic!("fresh write expected")
    };
    txn.tx.put(
        Key::Suggestion(old.id).encode().unwrap(),
        encode_record(&old).unwrap(),
    );
    w.commit(txn, "{}".into()).await.unwrap();
    assert!(listed(&e, "alice").await.is_empty());
    let stored = || async {
        let db = w.db();
        let kv: &dyn KvRead = db.as_ref();
        kv.scan_prefix(P_SUGGESTION, usize::MAX)
            .await
            .unwrap()
            .len()
    };
    assert_eq!(stored().await, 1);
    suggest(&e, "alice", "The on-call rota changes every Monday", &[]).await;
    assert_eq!(
        stored().await,
        1,
        "the expired one was dropped by the next write"
    );
    assert_eq!(
        listed(&e, "alice").await,
        ["The on-call rota changes every Monday"]
    );
}

#[tokio::test]
async fn rule_6_people_see_and_delete_what_is_held_about_them() {
    let e = engine().await;
    let text = "Alice owns the billing migration";
    let (id, _, _) = suggest(&e, "bob", text, &["Alice", "billing"]).await;
    assert_eq!(listed(&e, "bob").await, [text]);
    assert_eq!(listed(&e, "alice").await, [text], "it names alice");
    assert!(listed(&e, "carol").await.is_empty());

    // Only the person it was suggested for approves it.
    let err = approve(&e, "alice", &id, text).await.unwrap_err();
    assert!(matches!(err, BambooError::NotFound(_)), "{err}");

    let dismiss = |who: &'static str| {
        let id = id.as_str().unwrap().to_string();
        let e = &e;
        async move {
            run(
                e,
                who,
                "CALL memory.dismiss($id) YIELD dismissed RETURN dismissed",
                &[("id", s(&id))],
            )
            .await
            .unwrap()
            .rows[0][0]
                .clone()
        }
    };
    assert_eq!(
        dismiss("carol").await,
        J::from(false),
        "not carol's to delete"
    );
    assert_eq!(dismiss("alice").await, J::from(true));
    assert!(listed(&e, "bob").await.is_empty());
    assert_eq!(dismiss("alice").await, J::from(false));
}

#[tokio::test]
async fn rule_7_off_until_a_workspace_turns_it_on() {
    let e = engine_with(false, 50).await;
    let err = run(
        &e,
        "alice",
        "CALL memory.suggest('x') YIELD id RETURN id",
        &[],
    )
    .await
    .unwrap_err();
    assert!(matches!(err, BambooError::Config(_)), "{err}");
    assert!(err.to_string().contains("BAMBOO_SUGGESTIONS"), "{err}");
    let err = run(
        &e,
        "alice",
        "CREATE (f:Fact {text: 'x'}) WITH f CALL memory.approve($sg, f) YIELD node RETURN node",
        &[("sg", s(&ObjectId::new().as_string()))],
    )
    .await
    .unwrap_err();
    assert!(matches!(err, BambooError::Config(_)), "{err}");
    assert_eq!(nodes(&e, "alice").await, 0);
    // Listing and dismissing still work, so held suggestions can be cleared.
    assert!(listed(&e, "alice").await.is_empty());
}

#[tokio::test]
async fn duplicates_limits_and_bad_approvals() {
    let e = engine_with(true, 2).await;
    let (a, status, _) = suggest(&e, "alice", FACT, &[]).await;
    assert_eq!(status, "held");
    let (dup, status, _) = suggest(&e, "alice", &FACT.to_uppercase(), &[]).await;
    assert_eq!((dup, status.as_str()), (a.clone(), "duplicate"));
    suggest(&e, "alice", "The on-call rota changes every Monday", &[]).await;
    let (none, status, reason) = suggest(&e, "alice", "A third fact", &[]).await;
    assert_eq!((none, status.as_str()), (J::Null, "full"));
    assert!(reason.as_str().unwrap().contains("already waiting"));
    assert_eq!(suggest(&e, "bob", "A third fact", &[]).await.1, "held");

    // The fact must carry the suggestion's text and be new.
    let err = approve(&e, "alice", &a, "Something else")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("suggestion's text"), "{err}");
    let made = run(
        &e,
        "alice",
        "CREATE (f:Fact {text: $t}) RETURN id(f)",
        &[("t", s(FACT))],
    )
    .await
    .unwrap();
    let err = run(
        &e,
        "alice",
        "MATCH (f:Fact) WHERE id(f) = $f CALL memory.approve($sg, f) YIELD node RETURN node",
        &[
            ("f", s(made.rows[0][0].as_str().unwrap())),
            ("sg", s(a.as_str().unwrap())),
        ],
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("already existed"), "{err}");

    // Bad input.
    for (q, want) in [
        ("CALL memory.suggest('  ') YIELD id RETURN id", "empty"),
        (
            "CALL memory.suggest('x', {colour: 'red'}) YIELD id RETURN id",
            "colour",
        ),
        (
            "CALL memory.suggest('x', {about: [1]}) YIELD id RETURN id",
            "about",
        ),
        ("CALL memory.suggest(1) YIELD id RETURN id", "text"),
        ("CALL memory.dismiss(1) YIELD id RETURN id", "id string"),
    ] {
        let err = run(&e, "alice", q, &[]).await.unwrap_err();
        assert!(err.to_string().contains(want), "{q}: {err}");
    }
    let long = "x".repeat(3000);
    let err = run(
        &e,
        "alice",
        "CALL memory.suggest($t) YIELD id RETURN id",
        &[("t", s(&long))],
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("one fact"), "{err}");
}
