// SPDX-License-Identifier: Elastic-2.0
//! Roles enforced inside the engine, whoever routed the statement: a
//! read-only caller's writes (Cypher, memory procedures, index commands)
//! are refused, and an auditor may read the whole audit trail and nothing
//! else. Admin and member behave as before.

use bamboo_core::config::BambooConfig;
use bamboo_core::error::{BambooError, Result};
use bamboo_core::model::Value;
use bamboo_core::{Role, ScopeSet};
use bamboo_engine::writer::WriterIdentity;
use bamboo_engine::{Engine, QueryRequest, QueryResponse};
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

fn as_role(name: &str, role: Role) -> ScopeSet {
    let mut s = ScopeSet::new(name).with_company();
    role.apply(&mut s);
    s
}

async fn run(e: &Engine, who: &ScopeSet, q: &str) -> Result<QueryResponse> {
    e.execute(
        who,
        QueryRequest {
            query: q.into(),
            params: [("t".to_string(), Value::String("vault rotates keys".into()))]
                .into_iter()
                .collect(),
            ..QueryRequest::default()
        },
    )
    .await
}

fn forbidden(r: Result<QueryResponse>) -> bool {
    matches!(r, Err(BambooError::Forbidden(_)))
}

const WRITES: [&str; 5] = [
    "CREATE (f:Fact {text: $t, visibility: 'company'}) RETURN f.id",
    "MATCH (f:Fact) SET f.text = 'changed' RETURN f",
    "MATCH (f:Fact) DETACH DELETE f",
    "CREATE INDEX fact_text FOR (n:Fact) ON (n.text)",
    "MERGE (e:Entity {name: 'vault'}) RETURN e",
];

#[tokio::test]
async fn read_only_reads_but_never_writes() {
    let e = engine().await;
    let member = as_role("ana", Role::Member);
    run(&e, &member, WRITES[0]).await.unwrap();
    let ro = as_role("rex", Role::ReadOnly);
    let r = run(&e, &ro, "MATCH (f:Fact) RETURN f.text").await.unwrap();
    assert_eq!(r.rows.len(), 1, "company memory is readable");
    for q in WRITES {
        assert!(forbidden(run(&e, &ro, q).await), "{q}");
    }
    // Nothing changed, and the refused writes left no audit entries.
    let r = run(&e, &member, "MATCH (f:Fact) RETURN f.text")
        .await
        .unwrap();
    assert_eq!(r.rows[0][0], serde_json::json!("vault rotates keys"));
    let admin = ScopeSet::admin("root");
    let audit = run(
        &e,
        &admin,
        "CALL memory.audit({actor: 'rex'}) YIELD at RETURN at",
    )
    .await
    .unwrap();
    assert!(audit.rows.is_empty());
}

#[tokio::test]
async fn auditors_read_the_whole_trail_and_nothing_else() {
    let e = engine().await;
    let member = as_role("ana", Role::Member);
    run(&e, &member, WRITES[0]).await.unwrap();
    run(&e, &as_role("ben", Role::Member), WRITES[0])
        .await
        .unwrap();
    let aud = as_role("ivy", Role::Auditor);
    let all = run(&e, &aud, "CALL memory.audit({}) YIELD actor RETURN actor")
        .await
        .unwrap();
    let mut actors: Vec<_> = all.rows.iter().map(|r| r[0].clone()).collect();
    actors.sort_by_key(|v| v.to_string());
    assert_eq!(actors, [serde_json::json!("ana"), serde_json::json!("ben")]);
    let one = run(
        &e,
        &aud,
        "CALL memory.audit({actor: 'ben'}) YIELD actor RETURN actor",
    )
    .await
    .unwrap();
    assert_eq!(one.rows.len(), 1);
    // Bare CALL works too; anything else is refused, reads included.
    run(&e, &aud, "CALL memory.audit({limit: 1})")
        .await
        .unwrap();
    for q in [
        "MATCH (f:Fact) RETURN f.text",
        "CALL memory.recall('vault', {k: 3}) YIELD fact RETURN fact",
        "CALL memory.audit({}) YIELD actor WITH actor MATCH (f:Fact) RETURN f",
        "SHOW INDEXES",
        WRITES[0],
    ] {
        assert!(forbidden(run(&e, &aud, q).await), "{q}");
    }
    // A member still sees only their own entries.
    let own = run(
        &e,
        &member,
        "CALL memory.audit({}) YIELD actor RETURN actor",
    )
    .await
    .unwrap();
    assert_eq!(own.rows.len(), 1);
}

#[tokio::test]
async fn admins_and_members_are_unchanged() {
    let e = engine().await;
    let admin = as_role("root", Role::Admin);
    assert!(admin.admin && !admin.read_only && !admin.auditor);
    for q in WRITES {
        run(&e, &admin, q).await.unwrap();
    }
    let member = as_role("ana", Role::Member);
    run(&e, &member, WRITES[0]).await.unwrap();
    assert!(forbidden(run(&e, &member, WRITES[3]).await));
}

#[test]
fn role_names() {
    for r in Role::ALL {
        assert_eq!(Role::parse(r.as_str()), Some(r));
        assert_eq!(r.to_string(), r.as_str());
    }
    assert_eq!(Role::parse("READ_ONLY"), Some(Role::ReadOnly));
    assert_eq!(Role::parse("readonly"), Some(Role::ReadOnly));
    assert_eq!(Role::parse("owner"), None);
    assert_eq!(Role::default(), Role::Member);
}
