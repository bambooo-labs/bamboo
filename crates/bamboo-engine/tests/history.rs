// SPDX-License-Identifier: Elastic-2.0
//! Change stamps on memories: the engine sets `updated_by` (the principal)
//! and `updated_at` whenever a `Fact` is created or changed (SET, REMOVE,
//! `memory.invalidate`, `memory.approve`), callers cannot set them, other
//! vertices are left alone, and facts stored without them still read.

use bamboo_core::config::BambooConfig;
use bamboo_core::error::{BambooError, Result};
use bamboo_core::keys::Key;
use bamboo_core::model::{encode_record, Value, VertexRecord, Visibility};
use bamboo_core::{ObjectId, ScopeSet};
use bamboo_engine::writer::{Begin, WriterIdentity};
use bamboo_engine::{Engine, QueryRequest, QueryResponse};
use serde_json::Value as J;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

async fn engine() -> Engine {
    let mut cfg = BambooConfig::in_memory();
    cfg.engine.default_vec_dims = 4;
    cfg.engine.suggestions.enabled = true;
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

fn admin() -> ScopeSet {
    admin_as("admin")
}

fn admin_as(who: &str) -> ScopeSet {
    ScopeSet {
        admin: true,
        ..ScopeSet::new(who)
    }
}

async fn run_as(
    e: &Engine,
    scope: &ScopeSet,
    q: &str,
    p: &[(&str, &str)],
) -> Result<QueryResponse> {
    e.execute(
        scope,
        QueryRequest {
            query: q.into(),
            params: p
                .iter()
                .map(|(k, v)| (k.to_string(), Value::String(v.to_string())))
                .collect(),
            ..QueryRequest::default()
        },
    )
    .await
}

async fn run(e: &Engine, who: &str, q: &str, p: &[(&str, &str)]) -> Result<QueryResponse> {
    run_as(e, &ScopeSet::new(who), q, p).await
}

/// (updated_by, updated_at) of vertex `id`, read as an administrator.
async fn stamps(e: &Engine, id: &str) -> (J, J) {
    let r = run_as(
        e,
        &admin(),
        "MATCH (n) WHERE id(n) = $id RETURN n.updated_by, n.updated_at",
        &[("id", id)],
    )
    .await
    .unwrap();
    (r.rows[0][0].clone(), r.rows[0][1].clone())
}

async fn create(e: &Engine, who: &str, text: &str) -> String {
    let r = run_as(
        e,
        &company(who),
        "CREATE (f:Fact {text: $t, visibility: 'company'}) RETURN id(f)",
        &[("t", text)],
    )
    .await
    .unwrap();
    r.rows[0][0].as_str().unwrap().to_string()
}

fn company(who: &str) -> ScopeSet {
    ScopeSet {
        company: true,
        ..ScopeSet::new(who)
    }
}

#[tokio::test]
async fn create_and_set_stamp_the_principal_and_time() {
    let e = engine().await;
    let id = create(&e, "ana", "checkout timeout is 30 s").await;
    let (by, at) = stamps(&e, &id).await;
    assert_eq!(by, J::String("ana".into()));
    let created = at.as_str().unwrap().to_string();
    assert!(created.ends_with('Z'), "{created}");

    // Another principal changes it: the stamp follows the change.
    run_as(
        &e,
        &admin_as("bo"),
        "MATCH (f:Fact) WHERE id(f) = $id SET f.text = 'checkout timeout is 45 s'",
        &[("id", &id)],
    )
    .await
    .unwrap();
    let (by, at) = stamps(&e, &id).await;
    assert_eq!(by, J::String("bo".into()));
    assert!(at.as_str().unwrap() >= created.as_str());

    // REMOVE of an ordinary property is a change too.
    run_as(
        &e,
        &admin(),
        "MATCH (f:Fact) WHERE id(f) = $id SET f.note = 'x'",
        &[("id", &id)],
    )
    .await
    .unwrap();
    assert_eq!(stamps(&e, &id).await.0, J::String("admin".into()));
    run_as(
        &e,
        &admin_as("dee"),
        "MATCH (f:Fact) WHERE id(f) = $id REMOVE f.note",
        &[("id", &id)],
    )
    .await
    .unwrap();
    assert_eq!(stamps(&e, &id).await.0, J::String("dee".into()));
}

#[tokio::test]
async fn stamps_cannot_be_set_by_callers() {
    let e = engine().await;
    for q in [
        "CREATE (f:Fact {text: 'a', updated_by: 'mallory'})",
        "CREATE (f:Fact {text: 'a', updated_at: '2020-01-01T00:00:00Z'})",
    ] {
        let err = run(&e, "ana", q, &[]).await.unwrap_err();
        assert!(matches!(err, BambooError::Constraint(_)), "{q}: {err}");
    }
    let id = create(&e, "ana", "the deploy window is Tuesday").await;
    let me = company("ana");
    for q in [
        "MATCH (f:Fact) WHERE id(f) = $id SET f.updated_by = 'mallory'",
        "MATCH (f:Fact) WHERE id(f) = $id SET f.updated_at = '2020-01-01T00:00:00Z'",
        "MATCH (f:Fact) WHERE id(f) = $id SET f += {updated_by: 'mallory'}",
        "MATCH (f:Fact) WHERE id(f) = $id SET f = {text: 'b', updated_by: 'mallory'}",
        "MATCH (f:Fact) WHERE id(f) = $id REMOVE f.updated_by",
        "MATCH (f:Fact) WHERE id(f) = $id REMOVE f.updated_at",
    ] {
        let err = run_as(&e, &me, q, &[("id", &id)]).await.unwrap_err();
        assert!(matches!(err, BambooError::Constraint(_)), "{q}: {err}");
    }
    assert_eq!(stamps(&e, &id).await.0, J::String("ana".into()));

    // Replacing every property keeps the stamps (the engine sets them again).
    run_as(
        &e,
        &me,
        "MATCH (f:Fact) WHERE id(f) = $id SET f = {text: 'the deploy window is Wednesday'}",
        &[("id", &id)],
    )
    .await
    .unwrap();
    assert_eq!(stamps(&e, &id).await.0, J::String("ana".into()));
}

#[tokio::test]
async fn other_vertices_are_left_alone() {
    let e = engine().await;
    let r = run(
        &e,
        "ana",
        "CREATE (n:Entity {name: 'checkout', updated_by: 'tool', updated_at: 'yesterday'}) RETURN id(n)",
        &[],
    )
    .await
    .unwrap();
    let id = r.rows[0][0].as_str().unwrap().to_string();
    assert_eq!(
        stamps(&e, &id).await,
        (J::String("tool".into()), J::String("yesterday".into()))
    );
}

#[tokio::test]
async fn invalidate_keeps_the_closed_version_as_it_was() {
    let e = engine().await;
    let old = create(&e, "ana", "the on-call rota is weekly").await;
    let before = stamps(&e, &old).await;
    assert_eq!(before.0, J::String("ana".into()));
    let new = create(&e, "bo", "the on-call rota is fortnightly").await;
    run_as(
        &e,
        &admin_as("bo"),
        "CALL memory.invalidate($old, $new) YIELD edge RETURN edge",
        &[("old", &old), ("new", &new)],
    )
    .await
    .unwrap();
    // History is immutable: closing the version leaves its stamps alone.
    assert_eq!(stamps(&e, &old).await, before);
    let r = run_as(
        &e,
        &admin(),
        "MATCH (o:Fact) WHERE id(o) = $id RETURN o.valid_to IS NOT NULL",
        &[("id", &old)],
    )
    .await
    .unwrap();
    assert_eq!(r.rows[0][0], J::Bool(true));
    // Who replaced it is on the SUPERSEDES edge.
    let r = run_as(
        &e,
        &admin(),
        "MATCH (n:Fact)-[r:SUPERSEDES]->(o:Fact) WHERE id(o) = $id RETURN r.owner",
        &[("id", &old)],
    )
    .await
    .unwrap();
    assert_eq!(r.rows[0][0], J::String("bo".into()));
    assert_eq!(stamps(&e, &new).await.0, J::String("bo".into()));
}

#[tokio::test]
async fn adding_the_fact_label_replaces_caller_stamps() {
    let e = engine().await;
    let r = run(
        &e,
        "ana",
        "CREATE (n:Entity {name: 'a note', text: 'a note', updated_by: 'mallory', updated_at: 'never'}) RETURN id(n)",
        &[],
    )
    .await
    .unwrap();
    let id = r.rows[0][0].as_str().unwrap().to_string();
    run(
        &e,
        "ana",
        "MATCH (n) WHERE id(n) = $id SET n:Fact",
        &[("id", &id)],
    )
    .await
    .unwrap();
    let (by, at) = stamps(&e, &id).await;
    assert_eq!(by, J::String("ana".into()));
    assert_ne!(at, J::String("never".into()));
}

#[tokio::test]
async fn removing_the_fact_label_writes_no_new_stamps() {
    let e = engine().await;
    let id = create(&e, "ana", "the build cache lives in S3").await;
    let before = stamps(&e, &id).await;
    run_as(
        &e,
        &admin_as("bo"),
        "MATCH (f:Fact) WHERE id(f) = $id REMOVE f:Fact",
        &[("id", &id)],
    )
    .await
    .unwrap();
    assert_eq!(stamps(&e, &id).await, before, "unstamped: still ana's");
    // No longer a memory: the properties are free again.
    run_as(
        &e,
        &admin_as("bo"),
        "MATCH (n) WHERE id(n) = $id SET n.updated_by = 'tool'",
        &[("id", &id)],
    )
    .await
    .unwrap();
    assert_eq!(stamps(&e, &id).await.0, J::String("tool".into()));
}

#[tokio::test]
async fn approve_stamps_the_approver() {
    let e = engine().await;
    let r = run(
        &e,
        "ana",
        "CALL memory.suggest($t) YIELD id RETURN id",
        &[("t", "the payments team owns checkout")],
    )
    .await
    .unwrap();
    let sg = r.rows[0][0].as_str().unwrap().to_string();
    let r = run(
        &e,
        "ana",
        "CREATE (f:Fact {text: $t}) WITH f CALL memory.approve($sg, f) YIELD node RETURN id(node)",
        &[("t", "the payments team owns checkout"), ("sg", &sg)],
    )
    .await
    .unwrap();
    let id = r.rows[0][0].as_str().unwrap().to_string();
    let (by, at) = stamps(&e, &id).await;
    assert_eq!(by, J::String("ana".into()));
    assert!(at.is_string());
}

#[tokio::test]
async fn facts_stored_without_stamps_still_read_and_change() {
    let e = engine().await;
    let p = e.partitions()[0].clone();
    let w = e.handle(&p).unwrap().writer.clone().unwrap();
    let rec = VertexRecord {
        id: ObjectId::new(),
        labels: vec!["Fact".into()],
        visibility: Visibility::Company,
        owner: "ana".into(),
        confidence: 1.0,
        valid_from: 1_700_000_000_000_000,
        valid_to: None,
        created_at: 1_700_000_000_000_000,
        properties: BTreeMap::from([("text".to_string(), Value::String("old fact".into()))]),
    };
    let Begin::Fresh(mut txn) = w.begin(None).await.unwrap() else {
        panic!("fresh write expected")
    };
    txn.tx.put_new(
        Key::Vertex(rec.id).encode().unwrap(),
        encode_record(&rec).unwrap(),
    );
    w.commit(txn, "{}".into()).await.unwrap();
    let id = rec.id.as_string();

    assert_eq!(stamps(&e, &id).await, (J::Null, J::Null));
    let r = run_as(
        &e,
        &admin_as("bo"),
        "MATCH (f) WHERE id(f) = $id RETURN f.text, f.owner, coalesce(f.updated_by, f.owner)",
        &[("id", &id)],
    )
    .await
    .unwrap();
    assert_eq!(r.rows[0][0], J::String("old fact".into()));
    assert_eq!(r.rows[0][2], J::String("ana".into()));

    run_as(
        &e,
        &admin_as("bo"),
        "MATCH (f) WHERE id(f) = $id SET f.text = 'newer fact'",
        &[("id", &id)],
    )
    .await
    .unwrap();
    assert_eq!(stamps(&e, &id).await.0, J::String("bo".into()));
}
