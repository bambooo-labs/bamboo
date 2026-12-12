// SPDX-License-Identifier: Elastic-2.0
//! Sharing memories with named people and restricted memories
//! (`memory.share`, `memory.unshare`, `memory.shares`, `memory.restrict`,
//! `memory.restricted`): read and edit rights are enforced inside the
//! scans for every path, a restricted memory never appears in a scan,
//! traversal, recall, keyword or vector search or expansion (even for the
//! people it is shared with), its reads by id are reported, and changes
//! are in the audit trail.

use bamboo_core::config::BambooConfig;
use bamboo_core::error::{BambooError, Result};
use bamboo_core::model::Value;
use bamboo_core::ScopeSet;
use bamboo_engine::writer::WriterIdentity;
use bamboo_engine::{Engine, QueryRequest, QueryResponse};
use serde_json::Value as J;
use std::sync::Arc;
use std::time::Duration;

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

fn who(name: &str) -> ScopeSet {
    ScopeSet::new(name).with_team("eng")
}

async fn run(e: &Engine, s: &ScopeSet, q: &str, p: &[(&str, Value)]) -> Result<QueryResponse> {
    e.execute(
        s,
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

fn vecv(v: &[f64]) -> Value {
    Value::List(v.iter().map(|x| Value::Float(*x)).collect())
}

/// A fact by `owner` with `text`, `visibility` and a vector.
async fn fact(e: &Engine, owner: &str, text: &str, vis: &str) -> String {
    let r = run(
        e,
        &who(owner).with_company(),
        "CREATE (f:Fact {text: $t, visibility: $v, embedding: $e}) RETURN id(f) AS id",
        &[
            ("t", s(text)),
            ("v", s(vis)),
            ("e", vecv(&[1.0, 0.0, 0.0, 0.0])),
        ],
    )
    .await
    .unwrap();
    r.rows[0][0].as_str().unwrap().to_string()
}

async fn share(e: &Engine, by: &ScopeSet, id: &str, to: &str, right: &str) -> Result<bool> {
    let r = run(
        e,
        by,
        "CALL memory.share($id, $p, $r) YIELD changed RETURN changed",
        &[("id", s(id)), ("p", s(to)), ("r", s(right))],
    )
    .await?;
    Ok(r.rows[0][0].as_bool().unwrap())
}

async fn unshare(e: &Engine, by: &ScopeSet, id: &str, to: &str) -> Result<bool> {
    let r = run(
        e,
        by,
        "CALL memory.unshare($id, $p) YIELD changed RETURN changed",
        &[("id", s(id)), ("p", s(to))],
    )
    .await?;
    Ok(r.rows[0][0].as_bool().unwrap())
}

async fn restrict(e: &Engine, by: &ScopeSet, id: &str, on: bool) -> Result<bool> {
    let r = run(
        e,
        by,
        "CALL memory.restrict($id, $on) YIELD changed RETURN changed",
        &[("id", s(id)), ("on", Value::Bool(on))],
    )
    .await?;
    Ok(r.rows[0][0].as_bool().unwrap())
}

/// The text of `id`, read by id (`None` when invisible).
async fn by_id(e: &Engine, as_: &ScopeSet, id: &str) -> Option<String> {
    let r = run(
        e,
        as_,
        "MATCH (f) WHERE id(f) = $id RETURN f.text AS t",
        &[("id", s(id))],
    )
    .await
    .unwrap();
    r.rows
        .first()
        .map(|row| row[0].as_str().unwrap().to_string())
}

/// Ids every discovery path returns for `as_`: label scan, keyword,
/// vector, recall (with expansion) and a traversal from the entity.
async fn found(e: &Engine, as_: &ScopeSet, word: &str) -> Vec<(String, Vec<String>)> {
    let col = |r: QueryResponse| -> Vec<String> {
        r.rows
            .iter()
            .map(|row| row[0].as_str().unwrap().to_string())
            .collect()
    };
    let q = |x: &str| x.to_string();
    let mut out = Vec::new();
    for (name, query) in [
        ("scan", q("MATCH (f:Fact) RETURN id(f)")),
        (
            "keyword",
            q("CALL memory.keyword($w, 50) YIELD id RETURN id"),
        ),
        ("vector", q("CALL memory.vector($v, 50) YIELD id RETURN id")),
        (
            "recall",
            q("CALL memory.recall($w, $v, {limit: 50, hops: 2}) YIELD id RETURN id"),
        ),
        (
            "traversal",
            q("MATCH (:Entity {name: 'atlas'})<-[:ABOUT]-(f) RETURN id(f)"),
        ),
    ] {
        let r = run(
            e,
            as_,
            &query,
            &[("w", s(word)), ("v", vecv(&[1.0, 0.0, 0.0, 0.0]))],
        )
        .await
        .unwrap();
        assert!(r.restricted.is_empty(), "{name} reported a restricted read");
        out.push((name.to_string(), col(r)));
    }
    out
}

fn has(found: &[(String, Vec<String>)], id: &str) -> Vec<String> {
    found
        .iter()
        .filter(|(_, ids)| ids.iter().any(|x| x == id))
        .map(|(n, _)| n.clone())
        .collect()
}

fn forbidden(r: Result<impl std::fmt::Debug>) {
    match r {
        Err(BambooError::Forbidden(_)) => {}
        other => panic!("expected FORBIDDEN, got {other:?}"),
    }
}

fn not_found(r: Result<impl std::fmt::Debug>) {
    match r {
        Err(BambooError::NotFound(_)) => {}
        other => panic!("expected NOT_FOUND, got {other:?}"),
    }
}

#[tokio::test]
async fn shares_grant_read_and_edit_and_unshare_applies_at_once() {
    let e = engine().await;
    let (ana, bo, cy) = (
        ScopeSet::new("ana"),
        ScopeSet::new("bo"),
        ScopeSet::new("cy"),
    );
    let id = fact(&e, "ana", "atlas launch date is March", "private").await;

    // Without a share: bo neither finds nor reads nor edits it.
    assert_eq!(by_id(&e, &bo, &id).await, None);
    assert!(has(&found(&e, &bo, "atlas").await, &id).is_empty());
    let set = "MATCH (f) WHERE id(f) = $id SET f.text = $t RETURN f.text";
    let r = run(&e, &bo, set, &[("id", s(&id)), ("t", s("x"))])
        .await
        .unwrap();
    assert!(r.rows.is_empty(), "an unreadable memory is not matched");
    not_found(share(&e, &bo, &id, "bo", "edit").await);

    // A read share: found everywhere a memory of bo's own would be.
    assert!(share(&e, &ana, &id, "bo", "read").await.unwrap());
    assert!(
        !share(&e, &ana, &id, "bo", "read").await.unwrap(),
        "unchanged"
    );
    assert_eq!(
        by_id(&e, &bo, &id).await.as_deref(),
        Some("atlas launch date is March")
    );
    let where_ = has(&found(&e, &bo, "atlas").await, &id);
    for path in ["scan", "keyword", "vector", "recall"] {
        assert!(where_.iter().any(|p| p == path), "{path}: {where_:?}");
    }
    // ... but read-only: no edits, no re-sharing, no superseding.
    forbidden(run(&e, &bo, set, &[("id", s(&id)), ("t", s("x"))]).await);
    forbidden(
        run(
            &e,
            &bo,
            "MATCH (f) WHERE id(f) = $id REMOVE f.text",
            &[("id", s(&id))],
        )
        .await,
    );
    forbidden(share(&e, &bo, &id, "cy", "read").await);
    let newer = fact(&e, "bo", "atlas launch date is April", "private").await;
    forbidden(
        run(
            &e,
            &bo,
            "CALL memory.invalidate($o, $n) YIELD at RETURN at",
            &[("o", s(&id)), ("n", s(&newer))],
        )
        .await,
    );
    // Others still see nothing.
    assert_eq!(by_id(&e, &cy, &id).await, None);

    // An edit share: content edits and sharing on, but not who can read it
    // and not deleting it.
    assert!(share(&e, &ana, &id, "bo", "edit").await.unwrap());
    let r = run(
        &e,
        &bo,
        set,
        &[("id", s(&id)), ("t", s("atlas launch is in March"))],
    )
    .await
    .unwrap();
    assert_eq!(r.rows[0][0], J::from("atlas launch is in March"));
    forbidden(
        run(
            &e,
            &bo,
            "MATCH (f) WHERE id(f) = $id SET f.visibility = 'team:eng'",
            &[("id", s(&id))],
        )
        .await,
    );
    forbidden(
        run(
            &e,
            &bo,
            "MATCH (f) WHERE id(f) = $id DETACH DELETE f",
            &[("id", s(&id))],
        )
        .await,
    );
    assert!(share(&e, &bo, &id, "cy", "read").await.unwrap());
    assert!(by_id(&e, &cy, &id).await.is_some());

    // memory.shares lists them; strangers get NOT_FOUND.
    let r = run(
        &e,
        &ana,
        "CALL memory.shares($id) YIELD owner, visibility, restricted, shares \
         RETURN owner, visibility, restricted, shares",
        &[("id", s(&id))],
    )
    .await
    .unwrap();
    assert_eq!(r.rows[0][0], J::from("ana"));
    assert_eq!(r.rows[0][1], J::from("private"));
    assert_eq!(r.rows[0][2], J::from(false));
    let people: Vec<(String, String, String)> = r.rows[0][3]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| {
            (
                m["principal"].as_str().unwrap().into(),
                m["right"].as_str().unwrap().into(),
                m["by"].as_str().unwrap().into(),
            )
        })
        .collect();
    assert_eq!(
        people,
        vec![
            ("bo".into(), "edit".into(), "ana".into()),
            ("cy".into(), "read".into(), "bo".into())
        ]
    );
    not_found(
        run(
            &e,
            &ScopeSet::new("dee"),
            "CALL memory.shares($id) YIELD owner RETURN owner",
            &[("id", s(&id))],
        )
        .await,
    );

    // Unsharing applies from the next statement; anyone may drop their own.
    assert!(unshare(&e, &ana, &id, "bo").await.unwrap());
    assert!(!unshare(&e, &ana, &id, "bo").await.unwrap());
    assert_eq!(by_id(&e, &bo, &id).await, None);
    assert!(has(&found(&e, &bo, "atlas").await, &id).is_empty());
    let r = run(&e, &bo, set, &[("id", s(&id)), ("t", s("x"))])
        .await
        .unwrap();
    assert!(r.rows.is_empty(), "no longer matched, so not edited");
    not_found(unshare(&e, &ScopeSet::new("dee"), &id, "cy").await);
    assert!(unshare(&e, &cy, &id, "cy").await.unwrap());
    assert_eq!(by_id(&e, &cy, &id).await, None);
}

#[tokio::test]
async fn sharing_needs_owner_editor_or_admin() {
    let e = engine().await;
    let ana = ScopeSet::new("ana");
    let team = who("tim");
    let id = fact(&e, "ana", "eng retro notes", "team:eng").await;
    // A team member reads it but may not share it, or restrict it.
    assert!(by_id(&e, &team, &id).await.is_some());
    forbidden(share(&e, &team, &id, "zed", "read").await);
    forbidden(restrict(&e, &team, &id, true).await);
    // An administrator may share an ordinary memory.
    assert!(share(&e, &ScopeSet::admin("root"), &id, "zed", "read")
        .await
        .unwrap());
    assert!(by_id(&e, &ScopeSet::new("zed"), &id).await.is_some());
    // Bad arguments.
    let bad = share(&e, &ana, &id, "zed", "owner").await;
    assert!(
        matches!(bad, Err(BambooError::InvalidArgument(_))),
        "{bad:?}"
    );
    let bad = share(&e, &ana, &id, "ana", "read").await;
    assert!(
        matches!(bad, Err(BambooError::InvalidArgument(_))),
        "{bad:?}"
    );
    let bad = share(&e, &ana, &id, "a/b", "read").await;
    assert!(bad.is_err());
    // Only :Fact memories are shared.
    let r = run(&e, &ana, "CREATE (x:Entity {name: 'n'}) RETURN id(x)", &[])
        .await
        .unwrap();
    not_found(share(&e, &ana, r.rows[0][0].as_str().unwrap(), "zed", "read").await);
    // A read-only account writes nothing, shares included.
    let mut ro = ScopeSet::new("ana");
    ro.read_only = true;
    forbidden(share(&e, &ro, &id, "zed", "edit").await);
}

#[tokio::test]
async fn restricted_memories_are_read_only_by_id() {
    let e = engine().await;
    let (ana, bo) = (who("ana"), who("bo"));
    let root = ScopeSet::admin("root");
    let secret = fact(&e, "ana", "atlas acquisition target is Corvid", "team:eng").await;
    let open = fact(&e, "ana", "atlas standup moved to ten", "team:eng").await;
    // Both are about the same entity, so expansion could cross from one
    // to the other.
    run(
        &e,
        &ana,
        "MATCH (a), (b) WHERE id(a) = $a AND id(b) = $b \
         CREATE (n:Entity {name: 'atlas', visibility: 'team:eng'}), (a)-[:ABOUT]->(n), (b)-[:ABOUT]->(n)",
        &[("a", s(&secret)), ("b", s(&open))],
    )
    .await
    .unwrap();
    assert!(share(&e, &ana, &secret, "bo", "edit").await.unwrap());
    assert!(restrict(&e, &ana, &secret, true).await.unwrap());
    assert!(!restrict(&e, &ana, &secret, true).await.unwrap());

    // Nobody finds it: owner, the person it is shared with, a team member,
    // an administrator. The ordinary memory is still found.
    for as_ in [&ana, &bo, &who("tim"), &root] {
        let f = found(&e, as_, "atlas").await;
        assert!(has(&f, &secret).is_empty(), "{}: {f:?}", as_.principal);
        assert!(!has(&f, &open).is_empty(), "{}", as_.principal);
    }
    // Owner and sharee read it by id, and the read is reported.
    for as_ in [&ana, &bo] {
        let r = run(
            &e,
            as_,
            "MATCH (f) WHERE id(f) = $id RETURN f.text",
            &[("id", s(&secret))],
        )
        .await
        .unwrap();
        assert_eq!(r.rows.len(), 1);
        assert_eq!(r.restricted, vec![secret.clone()]);
    }
    // The ordinary one by id: no report.
    let r = run(
        &e,
        &ana,
        "MATCH (f) WHERE id(f) = $id RETURN f",
        &[("id", s(&open))],
    )
    .await
    .unwrap();
    assert!(r.restricted.is_empty());
    // The team and the administrator cannot read it by id.
    assert_eq!(by_id(&e, &who("tim"), &secret).await, None);
    assert_eq!(by_id(&e, &root, &secret).await, None);
    // The editor edits it by id (a write reports the read too).
    let r = run(
        &e,
        &bo,
        "MATCH (f) WHERE id(f) = $id SET f.note = 'checked' RETURN f.note",
        &[("id", s(&secret))],
    )
    .await
    .unwrap();
    assert_eq!(r.restricted, vec![secret.clone()]);
    // SET f = {...} keeps it restricted; the marker cannot be written.
    run(
        &e,
        &ana,
        "MATCH (f) WHERE id(f) = $id SET f = {text: 'atlas target is Corvid'}",
        &[("id", s(&secret))],
    )
    .await
    .unwrap();
    assert!(has(&found(&e, &ana, "atlas").await, &secret).is_empty());
    let mut m = std::collections::BTreeMap::new();
    m.insert("bamboo:restricted".to_string(), Value::Bool(false));
    for q in [
        "MATCH (f) WHERE id(f) = $id SET f.`bamboo:restricted` = false",
        "MATCH (f) WHERE id(f) = $id REMOVE f.`bamboo:restricted`",
        "MATCH (f) WHERE id(f) = $id SET f += $m",
        "CREATE (f:Fact $m)",
    ] {
        let r = run(
            &e,
            &ana,
            q,
            &[("id", s(&secret)), ("m", Value::Map(m.clone()))],
        )
        .await;
        assert!(
            matches!(r, Err(BambooError::InvalidArgument(_))),
            "{q}: {r:?}"
        );
    }
    // An ordinary property called `restricted` (as old data may have)
    // restricts nothing.
    run(
        &e,
        &ana,
        "MATCH (f) WHERE id(f) = $id SET f.restricted = true",
        &[("id", s(&open))],
    )
    .await
    .unwrap();
    assert!(!has(&found(&e, &who("tim"), "atlas").await, &open).is_empty());

    // Administrators: see that it exists and who can see it, nothing more.
    let r = run(
        &e,
        &root,
        "CALL memory.restricted() YIELD id, owner, shares RETURN id, owner, shares",
        &[],
    )
    .await
    .unwrap();
    assert_eq!(
        r.rows,
        vec![vec![J::from(secret.clone()), J::from("ana"), J::from(1)]]
    );
    let r = run(
        &e,
        &root,
        "CALL memory.shares($id) YIELD restricted, shares RETURN restricted, size(shares)",
        &[("id", s(&secret))],
    )
    .await
    .unwrap();
    assert_eq!(r.rows[0], vec![J::from(true), J::from(1)]);
    assert!(
        r.restricted.is_empty(),
        "metadata is not a read of the memory"
    );
    forbidden(run(&e, &ana, "CALL memory.restricted() YIELD id RETURN id", &[]).await);
    forbidden(share(&e, &root, &secret, "root", "read").await);
    forbidden(restrict(&e, &root, &secret, false).await);
    // ... and cannot delete or edit it (it is never matched).
    let r = run(
        &e,
        &root,
        "MATCH (f) WHERE id(f) = $id DETACH DELETE f RETURN 1",
        &[("id", s(&secret))],
    )
    .await
    .unwrap();
    assert!(r.rows.is_empty());
    // The editor may not unrestrict it or delete it; the owner may.
    forbidden(restrict(&e, &bo, &secret, false).await);
    forbidden(
        run(
            &e,
            &bo,
            "MATCH (f) WHERE id(f) = $id DETACH DELETE f",
            &[("id", s(&secret))],
        )
        .await,
    );
    assert!(restrict(&e, &ana, &secret, false).await.unwrap());
    let f = found(&e, &who("tim"), "atlas").await;
    assert!(!has(&f, &secret).is_empty(), "unrestricted: found again");
    let r = run(
        &e,
        &root,
        "CALL memory.restricted() YIELD id RETURN id",
        &[],
    )
    .await
    .unwrap();
    assert!(r.rows.is_empty());

    // An administrator may restrict an ordinary memory (removes access).
    assert!(restrict(&e, &root, &open, true).await.unwrap());
    assert!(has(&found(&e, &who("tim"), "atlas").await, &open).is_empty());
    assert_eq!(by_id(&e, &who("tim"), &open).await, None);
    assert!(by_id(&e, &ana, &open).await.is_some());
}

#[tokio::test]
async fn shares_and_restrictions_are_audited() {
    let e = engine().await;
    let ana = ScopeSet::new("ana");
    let id = fact(&e, "ana", "budget memo", "private").await;
    share(&e, &ana, &id, "bo", "read").await.unwrap();
    unshare(&e, &ana, &id, "bo").await.unwrap();
    restrict(&e, &ana, &id, true).await.unwrap();
    restrict(&e, &ana, &id, false).await.unwrap();
    let r = run(
        &e,
        &ana,
        "CALL memory.audit({object: $id}) YIELD action, actor, updated RETURN action, actor, updated",
        &[("id", s(&id))],
    )
    .await
    .unwrap();
    let actions: Vec<&str> = r.rows.iter().map(|row| row[0].as_str().unwrap()).collect();
    assert_eq!(
        actions,
        vec!["unrestrict", "restrict", "unshare", "share", "statement"]
    );
    for row in &r.rows[..4] {
        assert_eq!(row[1], J::from("ana"));
        assert_eq!(row[2], J::from(vec![id.clone()]));
    }
}

#[tokio::test]
async fn deleting_a_memory_removes_its_shares() {
    let e = engine().await;
    let ana = ScopeSet::new("ana");
    let id = fact(&e, "ana", "temp", "private").await;
    share(&e, &ana, &id, "bo", "read").await.unwrap();
    restrict(&e, &ana, &id, true).await.unwrap();
    run(
        &e,
        &ana,
        "MATCH (f) WHERE id(f) = $id DETACH DELETE f",
        &[("id", s(&id))],
    )
    .await
    .unwrap();
    let r = run(
        &e,
        &ScopeSet::admin("root"),
        "CALL memory.restricted() YIELD id RETURN id",
        &[],
    )
    .await
    .unwrap();
    assert!(r.rows.is_empty());
    // A new memory is unaffected by the old share.
    not_found(
        run(
            &e,
            &ana,
            "CALL memory.shares($id) YIELD owner RETURN owner",
            &[("id", s(&id))],
        )
        .await,
    );
}

#[tokio::test]
async fn memories_without_shares_behave_as_before() {
    let e = engine().await;
    let mine = fact(&e, "ana", "atlas private note", "private").await;
    let team = fact(&e, "ana", "atlas team note", "team:eng").await;
    let co = fact(&e, "ana", "atlas company note", "company").await;
    let bo = who("bo");
    let f = found(&e, &bo, "atlas").await;
    assert!(has(&f, &mine).is_empty());
    assert!(!has(&f, &team).is_empty());
    assert!(has(&f, &co).is_empty(), "bo has no company scope");
    let f = found(&e, &ScopeSet::new("x").with_company(), "atlas").await;
    assert!(!has(&f, &co).is_empty());
    let f = found(&e, &ScopeSet::admin("root"), "atlas").await;
    for id in [&mine, &team, &co] {
        assert!(!has(&f, id).is_empty());
    }
    // Team members still supersede team memories; owners still edit.
    let newer = fact(&e, "bo", "atlas team note v2", "team:eng").await;
    run(
        &e,
        &bo,
        "CALL memory.invalidate($o, $n) YIELD at RETURN at",
        &[("o", s(&team)), ("n", s(&newer))],
    )
    .await
    .unwrap();
    let other = fact(&e, "ana", "atlas second team note", "team:eng").await;
    forbidden(
        run(
            &e,
            &bo,
            "MATCH (f) WHERE id(f) = $id SET f.text = 'x'",
            &[("id", s(&other))],
        )
        .await,
    );
}

async fn write_with_key(
    e: &Engine,
    as_: &ScopeSet,
    q: &str,
    id: &str,
    key: &str,
) -> Result<QueryResponse> {
    e.execute(
        as_,
        QueryRequest {
            query: q.into(),
            params: [("id".to_string(), s(id))].into_iter().collect(),
            idempotency_key: Some(key.into()),
            ..QueryRequest::default()
        },
    )
    .await
}

/// An idempotent retry returns the stored result only to the principal who
/// ran it, only while they may still read the restricted memories in it,
/// and reports those reads again.
#[tokio::test]
async fn replays_cannot_bypass_restriction_or_unshare() {
    let e = engine().await;
    let (ana, bo) = (ScopeSet::new("ana"), ScopeSet::new("bo"));
    let id = fact(&e, "ana", "orion salary bands", "private").await;
    share(&e, &ana, &id, "bo", "edit").await.unwrap();
    restrict(&e, &ana, &id, true).await.unwrap();
    let q = "MATCH (f) WHERE id(f) = $id SET f.seen = true RETURN f.text";
    let first = write_with_key(&e, &bo, q, &id, "k-1").await.unwrap();
    assert_eq!(first.rows[0][0], J::from("orion salary bands"));
    assert_eq!(first.restricted, vec![id.clone()]);
    // The same principal replays: same rows, the read reported again.
    let again = write_with_key(&e, &bo, q, &id, "k-1").await.unwrap();
    assert!(again.deduplicated);
    assert_eq!(again.rows, first.rows);
    assert_eq!(again.restricted, vec![id.clone()]);
    // Anyone else reusing the key is refused, administrators included.
    for other in [ScopeSet::admin("root"), ScopeSet::new("cy")] {
        forbidden(write_with_key(&e, &other, q, &id, "k-1").await);
    }
    // Once the share is gone, bo's own replay is refused too.
    unshare(&e, &ana, &id, "bo").await.unwrap();
    forbidden(write_with_key(&e, &bo, q, &id, "k-1").await);
    // The owner's own replays keep working.
    write_with_key(&e, &ana, q, &id, "k-2").await.unwrap();
    let r = write_with_key(&e, &ana, q, &id, "k-2").await.unwrap();
    assert!(r.deduplicated);
    assert_eq!(r.restricted, vec![id.clone()]);
}

/// An editor cannot take a memory out of sharing by removing its label,
/// and a share or marker on a vertex without it can still be removed.
#[tokio::test]
async fn editors_cannot_lock_in_their_share() {
    let e = engine().await;
    let (ana, bo) = (ScopeSet::new("ana"), ScopeSet::new("bo"));
    let id = fact(&e, "ana", "roadmap draft", "private").await;
    share(&e, &ana, &id, "bo", "edit").await.unwrap();
    forbidden(
        run(
            &e,
            &bo,
            "MATCH (f) WHERE id(f) = $id REMOVE f:Fact",
            &[("id", s(&id))],
        )
        .await,
    );
    // Other label changes are content edits.
    run(
        &e,
        &bo,
        "MATCH (f) WHERE id(f) = $id SET f:Draft",
        &[("id", s(&id))],
    )
    .await
    .unwrap();
    // The owner may drop the label; shares and markers stay manageable.
    restrict(&e, &ana, &id, true).await.unwrap();
    run(
        &e,
        &ana,
        "MATCH (f) WHERE id(f) = $id REMOVE f:Fact",
        &[("id", s(&id))],
    )
    .await
    .unwrap();
    let r = run(
        &e,
        &ScopeSet::admin("root"),
        "CALL memory.shares($id) YIELD shares RETURN size(shares)",
        &[("id", s(&id))],
    )
    .await
    .unwrap();
    assert_eq!(r.rows[0][0], J::from(1));
    assert!(unshare(&e, &ScopeSet::admin("root"), &id, "bo")
        .await
        .unwrap());
    assert_eq!(by_id(&e, &bo, &id).await, None);
    assert!(restrict(&e, &ana, &id, false).await.unwrap());
    // But a vertex without `:Fact` cannot be newly shared or restricted.
    not_found(share(&e, &ana, &id, "cy", "read").await);
    not_found(restrict(&e, &ana, &id, true).await);
}

/// The full list of named people is for the owner, editors and
/// administrators; someone with read access sees only their own share.
#[tokio::test]
async fn read_only_people_see_only_their_own_share() {
    let e = engine().await;
    let ana = ScopeSet::new("ana");
    let id = fact(&e, "ana", "offsite plan", "team:eng").await;
    share(&e, &ana, &id, "bo", "read").await.unwrap();
    share(&e, &ana, &id, "cy", "edit").await.unwrap();
    let names = |as_: ScopeSet| {
        let e = &e;
        let id = id.clone();
        async move {
            let r = run(
                e,
                &as_,
                "CALL memory.shares($id) YIELD shares RETURN shares",
                &[("id", s(&id))],
            )
            .await
            .unwrap();
            J::from(
                r.rows[0][0]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|m| m["principal"].as_str().unwrap().to_string())
                    .collect::<Vec<_>>(),
            )
        }
    };
    assert_eq!(names(ScopeSet::new("bo")).await, J::from(vec!["bo"]));
    assert_eq!(names(who("tim")).await, J::from(Vec::<String>::new()));
    for full in [ana.clone(), ScopeSet::new("cy"), ScopeSet::admin("root")] {
        assert_eq!(names(full).await, J::from(vec!["bo", "cy"]));
    }
}
