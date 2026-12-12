// SPDX-License-Identifier: Elastic-2.0
//! Gate 5 exit criteria: targeted openCypher TCK-style scenarios, mandatory
//! visibility (even for direct UUIDv7 lookups), atomic `DETACH DELETE`,
//! immutable identifiers, literal policy and resource caps.

use bamboo_core::config::{BambooConfig, EngineConfig, QueryLimits};
use bamboo_core::model::{TemporalFilter, Value};
use bamboo_core::{BambooError, ScopeSet};
use bamboo_engine::kv::KvRead;
use bamboo_engine::writer::WriterIdentity;
use bamboo_engine::{Engine, QueryRequest, QueryResponse};
use serde_json::{json, Value as J};
use slatedb::object_store::memory::InMemory;
use slatedb::object_store::ObjectStore;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

const DIMS: usize = 4;

fn alice() -> ScopeSet {
    ScopeSet::new("alice").with_team("sre").with_company()
}
fn bob() -> ScopeSet {
    ScopeSet::new("bob")
}
fn carol() -> ScopeSet {
    ScopeSet::new("carol").with_team("sre")
}
fn root() -> ScopeSet {
    ScopeSet::admin("root")
}

fn engine_cfg(tweak: impl FnOnce(&mut EngineConfig)) -> BambooConfig {
    let mut cfg = BambooConfig::in_memory();
    cfg.engine.default_vec_dims = DIMS;
    cfg.engine.manifest_poll_ms = 20;
    tweak(&mut cfg.engine);
    cfg
}

async fn engine_with(tweak: impl FnOnce(&mut EngineConfig)) -> (Engine, Arc<dyn ObjectStore>) {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let cfg = engine_cfg(tweak);
    let e = Engine::open_writers(
        store.clone(),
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
    (e, store)
}

async fn engine() -> Engine {
    engine_with(|_| {}).await.0
}

fn params(p: J) -> BTreeMap<String, Value> {
    match Value::from_json(&p) {
        Value::Map(m) => m,
        Value::Null => BTreeMap::new(),
        other => panic!("params must be a map: {other:?}"),
    }
}

async fn try_q(e: &Engine, s: &ScopeSet, q: &str, p: J) -> Result<QueryResponse, BambooError> {
    e.execute(
        s,
        QueryRequest {
            query: q.into(),
            params: params(p),
            ..QueryRequest::default()
        },
    )
    .await
}

async fn q(e: &Engine, s: &ScopeSet, query: &str, p: J) -> QueryResponse {
    match try_q(e, s, query, p).await {
        Ok(r) => r,
        Err(err) => panic!("query failed: {query}\n{err:?}"),
    }
}

fn col(r: &QueryResponse, c: &str) -> Vec<J> {
    let i = r
        .columns
        .iter()
        .position(|x| x == c)
        .unwrap_or_else(|| panic!("no column {c} in {:?}", r.columns));
    r.rows.iter().map(|row| row[i].clone()).collect()
}

async fn people(e: &Engine) {
    q(
        e,
        &alice(),
        "CREATE (a:Person {name: 'Alice', age: 30, visibility: 'company'}), \
                (b:Person {name: 'Bob', age: 25, visibility: 'company'}), \
                (c:Person {name: 'Cleo', age: 35, visibility: 'company'}), \
                (d:Person {name: 'Dan', visibility: 'company'}), \
                (a)-[:KNOWS {since: 2020}]->(b), (b)-[:KNOWS {since: 2021}]->(c), (a)-[:LIKES]->(c)",
        json!({}),
    )
    .await;
}

#[tokio::test]
async fn tck_create_match_where_return() {
    let e = engine().await;
    people(&e).await;
    let r = q(&e, &alice(), "MATCH (a:Person)-[r:KNOWS]->(b) RETURN a.name AS a, r.since AS since, b.name AS b ORDER BY since", json!({})).await;
    assert_eq!(col(&r, "a"), vec![json!("Alice"), json!("Bob")]);
    assert_eq!(col(&r, "since"), vec![json!(2020), json!(2021)]);
    let r = q(&e, &alice(), "MATCH (p:Person) WHERE p.age >= 30 AND p.name STARTS WITH 'A' OR p.name ENDS WITH 'eo' RETURN p.name AS n ORDER BY n", json!({})).await;
    assert_eq!(col(&r, "n"), vec![json!("Alice"), json!("Cleo")]);
    // Undirected and incoming patterns.
    let r = q(
        &e,
        &alice(),
        "MATCH (b:Person {name: 'Bob'})--(x) RETURN x.name AS n ORDER BY n",
        json!({}),
    )
    .await;
    assert_eq!(col(&r, "n"), vec![json!("Alice"), json!("Cleo")]);
    let r = q(
        &e,
        &alice(),
        "MATCH (c:Person {name: $n})<-[:KNOWS|LIKES]-(x) RETURN x.name AS n ORDER BY n",
        json!({"n": "Cleo"}),
    )
    .await;
    assert_eq!(col(&r, "n"), vec![json!("Alice"), json!("Bob")]);
    // Null semantics: missing property compares to null.
    let r = q(
        &e,
        &alice(),
        "MATCH (p:Person) WHERE p.age IS NULL RETURN p.name AS n",
        json!({}),
    )
    .await;
    assert_eq!(col(&r, "n"), vec![json!("Dan")]);
    let r = q(
        &e,
        &alice(),
        "MATCH (p:Person) WHERE p.age > 100 OR NOT (p.age < 100) RETURN count(*) AS c",
        json!({}),
    )
    .await;
    assert_eq!(col(&r, "c"), vec![json!(0)]);
    let r = q(&e, &alice(), "RETURN null = null AS a, 1 = 1.0 AS b, 'x' IN ['x', null] AS c, 2 IN [1, null] AS d, [1,2] + [3] AS e, 7 / 2 AS f, 7 % 3 AS g, 2 ^ 3 AS h", json!({})).await;
    assert_eq!(
        r.rows[0],
        vec![
            J::Null,
            json!(true),
            json!(true),
            J::Null,
            json!([1, 2, 3]),
            json!(3),
            json!(1),
            json!(8.0)
        ]
    );
    let r = q(&e, &alice(), "RETURN CASE WHEN 1 > 2 THEN 'a' WHEN true THEN 'b' END AS x, CASE 3 WHEN 3 THEN 'three' ELSE 'other' END AS y, coalesce(null, 'z') AS z, toUpper('ab') AS u, size([1,2,3]) AS s", json!({})).await;
    assert_eq!(
        r.rows[0],
        vec![
            json!("b"),
            json!("three"),
            json!("z"),
            json!("AB"),
            json!(3)
        ]
    );
}

#[tokio::test]
async fn tck_aggregation_ordering_paging() {
    let e = engine().await;
    people(&e).await;
    let r = q(&e, &alice(), "MATCH (p:Person) RETURN count(*) AS n, count(p.age) AS ages, sum(p.age) AS total, avg(p.age) AS mean, min(p.age) AS lo, max(p.name) AS hi, collect(DISTINCT p.age > 26) AS flags", json!({})).await;
    assert_eq!(
        r.rows[0][..6].to_vec(),
        vec![
            json!(4),
            json!(3),
            json!(90),
            json!(30.0),
            json!(25),
            json!("Dan")
        ]
    );
    let r = q(
        &e,
        &alice(),
        "MATCH (a:Person)-[r]->(b) RETURN type(r) AS t, count(*) AS c ORDER BY c DESC, t",
        json!({}),
    )
    .await;
    assert_eq!(col(&r, "t"), vec![json!("KNOWS"), json!("LIKES")]);
    assert_eq!(col(&r, "c"), vec![json!(2), json!(1)]);
    let r = q(
        &e,
        &alice(),
        "MATCH (p:Person) RETURN p.name AS n ORDER BY p.age DESC SKIP 1 LIMIT 2",
        json!({}),
    )
    .await;
    // DESC puts null first (null sorts as the largest value).
    assert_eq!(col(&r, "n"), vec![json!("Cleo"), json!("Alice")]);
    let r = q(
        &e,
        &alice(),
        "MATCH (a)-[:KNOWS|LIKES]->(b) RETURN DISTINCT a.name AS n ORDER BY n",
        json!({}),
    )
    .await;
    assert_eq!(col(&r, "n"), vec![json!("Alice"), json!("Bob")]);
    let r = q(
        &e,
        &alice(),
        "MATCH (p:Person) WHERE p.age > 99 RETURN count(*) AS c, collect(p) AS l",
        json!({}),
    )
    .await;
    assert_eq!(r.rows, vec![vec![json!(0), json!([])]]);
}

#[tokio::test]
async fn tck_optional_unwind_with_varlength() {
    let e = engine().await;
    people(&e).await;
    let r = q(&e, &alice(), "MATCH (p:Person) OPTIONAL MATCH (p)-[:KNOWS]->(f) RETURN p.name AS p, f.name AS f ORDER BY p", json!({})).await;
    assert_eq!(
        col(&r, "f"),
        vec![json!("Bob"), json!("Cleo"), J::Null, J::Null]
    );
    let r = q(
        &e,
        &alice(),
        "UNWIND [3, 1, 2] AS x WITH x WHERE x > 1 RETURN x ORDER BY x",
        json!({}),
    )
    .await;
    assert_eq!(col(&r, "x"), vec![json!(2), json!(3)]);
    let r = q(
        &e,
        &alice(),
        "MATCH (a:Person {name: 'Alice'})-[:KNOWS*1..2]->(x) RETURN x.name AS n ORDER BY n",
        json!({}),
    )
    .await;
    assert_eq!(col(&r, "n"), vec![json!("Bob"), json!("Cleo")]);
    let r = q(
        &e,
        &alice(),
        "MATCH (a:Person {name: 'Alice'})-[rs:KNOWS*2]->(x) RETURN x.name AS n, size(rs) AS len",
        json!({}),
    )
    .await;
    assert_eq!(r.rows, vec![vec![json!("Cleo"), json!(2)]]);
    let r = q(
        &e,
        &alice(),
        "MATCH (a:Person {name: 'Alice'})-[*0..1]->(x) RETURN count(x) AS c",
        json!({}),
    )
    .await;
    assert_eq!(col(&r, "c"), vec![json!(3)]);
    let r = q(&e, &alice(), "MATCH (a:Person {name: 'Alice'}) WITH a MATCH (a)-->(x) WITH a, count(x) AS deg RETURN a.name AS n, deg", json!({})).await;
    assert_eq!(r.rows, vec![vec![json!("Alice"), json!(2)]]);
    // Relationship uniqueness within one MATCH: A-B-C and A-C-B only (an
    // edge is never reused to walk back to A, which would give 4).
    let r = q(
        &e,
        &alice(),
        "MATCH (a:Person {name: 'Alice'})-[r1]-(b)-[r2]-(c) RETURN count(*) AS c",
        json!({}),
    )
    .await;
    assert_eq!(col(&r, "c"), vec![json!(2)]);
}

#[tokio::test]
async fn tck_merge_set_remove() {
    let e = engine().await;
    for _ in 0..2 {
        q(&e, &alice(), "MERGE (e:Entity {name: $n}) ON CREATE SET e.created = true, e.hits = 1 ON MATCH SET e.hits = e.hits + 1", json!({"n": "checkout-api"})).await;
    }
    let r = q(
        &e,
        &alice(),
        "MATCH (e:Entity {name: 'checkout-api'}) RETURN e.created AS c, e.hits AS h",
        json!({}),
    )
    .await;
    assert_eq!(r.rows, vec![vec![json!(true), json!(2)]]);
    // MERGE a relationship twice → one edge.
    for _ in 0..2 {
        q(
            &e,
            &alice(),
            "MATCH (e:Entity {name: 'checkout-api'}) MERGE (f:Fact {text: 'ok'})-[:ABOUT]->(e)",
            json!({}),
        )
        .await;
    }
    let r = q(
        &e,
        &alice(),
        "MATCH (:Fact)-[r:ABOUT]->(:Entity) RETURN count(r) AS c",
        json!({}),
    )
    .await;
    assert_eq!(col(&r, "c"), vec![json!(1)]);
    // SET / REMOVE properties and labels.
    q(
        &e,
        &alice(),
        "MATCH (e:Entity) SET e += {tier: 1, owner_team: 'sre'}, e:Service REMOVE e.created",
        json!({}),
    )
    .await;
    let r = q(
        &e,
        &alice(),
        "MATCH (e:Service) RETURN e.tier AS t, e.created AS c, labels(e) AS l, keys(e) AS k",
        json!({}),
    )
    .await;
    assert_eq!(
        r.rows[0][..3].to_vec(),
        vec![json!(1), J::Null, json!(["Entity", "Service"])]
    );
    q(
        &e,
        &alice(),
        "MATCH (e:Service) SET e = {name: 'checkout-api'} REMOVE e:Service",
        json!({}),
    )
    .await;
    let r = q(
        &e,
        &alice(),
        "MATCH (e:Entity) RETURN keys(e) AS k, labels(e) AS l",
        json!({}),
    )
    .await;
    assert_eq!(r.rows, vec![vec![json!(["name"]), json!(["Entity"])]]);
    // Writes are visible to later clauses of the same statement.
    let r = q(
        &e,
        &alice(),
        "MATCH (e:Entity) SET e.hits = 41 WITH e SET e.hits = e.hits + 1 RETURN e.hits AS h",
        json!({}),
    )
    .await;
    assert_eq!(col(&r, "h"), vec![json!(42)]);
    assert_eq!(r.stats.properties_set, 2);
}

#[tokio::test]
async fn detach_delete_removes_every_key_atomically() {
    let (e, _) = engine_with(|_| {}).await;
    let r = q(
        &e,
        &alice(),
        "CREATE (f:Fact {text: 'checkout-api timeout ERR_504', embedding: $v})-[:ABOUT]->(x:Entity {name: 'checkout-api'}) RETURN id(f) AS f, id(x) AS x, f.embedding AS emb",
        json!({"v": [0.1, 0.2, 0.3, 0.4]}),
    )
    .await;
    assert_eq!(
        col(&r, "emb"),
        vec![J::Null],
        "raw floats are never stored in V/"
    );
    let w = e.handle("part-01").unwrap().writer.clone().unwrap();
    let db = w.db();
    let kv: &dyn KvRead = db.as_ref();
    let before: Vec<String> = kv
        .scan_prefix(&[], usize::MAX)
        .await
        .unwrap()
        .iter()
        .map(|(k, _)| bamboo_core::keys::render_key(k))
        .collect();
    for p in [
        "V/", "E/", "AO/", "AI/", "LB/", "PI/", "FT/", "FT$/", "VEC/",
    ] {
        assert!(
            before.iter().any(|k| k.starts_with(p)),
            "missing {p} before delete"
        );
    }
    let err = try_q(&e, &alice(), "MATCH (f:Fact) DELETE f", json!({}))
        .await
        .unwrap_err();
    assert!(matches!(err, BambooError::Constraint(_)));
    let r = q(&e, &alice(), "MATCH (n) DETACH DELETE n", json!({})).await;
    assert_eq!(
        (r.stats.nodes_deleted, r.stats.relationships_deleted),
        (2, 1)
    );
    let after: Vec<String> = kv
        .scan_prefix(&[], usize::MAX)
        .await
        .unwrap()
        .iter()
        .map(|(k, _)| bamboo_core::keys::render_key(k))
        .collect();
    for p in [
        "V/", "E/", "AO/", "AI/", "LB/", "PI/", "FT/", "FT$/", "VEC/",
    ] {
        assert!(
            !after.iter().any(|k| k.starts_with(p)),
            "{p} left after DETACH DELETE: {after:?}"
        );
    }
}

#[tokio::test]
async fn visibility_is_enforced_even_by_direct_id() {
    let e = engine().await;
    let r = q(
        &e,
        &alice(),
        "CREATE (p:Fact {text: 'alice private'}), (t:Fact {text: 'sre only', visibility: 'team:sre'}), \
                (c:Fact {text: 'everyone', visibility: 'company'}), (c)-[:LINK]->(p), (c)-[:LINK]->(t) \
         RETURN id(p) AS p, id(t) AS t, id(c) AS c",
        json!({}),
    )
    .await;
    let pid = r.rows[0][0].clone();
    let tid = r.rows[0][1].clone();
    let cid = r.rows[0][2].clone();
    // Bob has no scopes: nothing, even by UUIDv7.
    for query in [
        "MATCH (n) WHERE n.id = $id RETURN n",
        "MATCH (n {id: $id}) RETURN n",
        "MATCH (n:Fact) WHERE id(n) = $id RETURN n",
        "MATCH (n) RETURN n",
    ] {
        for id in [&pid, &tid, &cid] {
            let r = q(&e, &bob(), query, json!({"id": id})).await;
            assert!(r.rows.is_empty(), "bob saw {id} via {query}");
        }
    }
    // Carol (team sre, no company) sees only the team fact.
    let r = q(&e, &carol(), "MATCH (n:Fact) RETURN n.text AS t", json!({})).await;
    assert_eq!(col(&r, "t"), vec![json!("sre only")]);
    // A company-scoped principal can traverse from the public fact but not into alice's private one.
    let dave = ScopeSet::new("dave").with_company();
    let r = q(
        &e,
        &dave,
        "MATCH (c {id: $c})-[:LINK]->(x) RETURN x.text AS t",
        json!({"c": cid}),
    )
    .await;
    assert!(r.rows.is_empty());
    let r = q(
        &e,
        &alice(),
        "MATCH (c {id: $c})-[:LINK]->(x) RETURN x.text AS t ORDER BY t",
        json!({"c": cid}),
    )
    .await;
    assert_eq!(
        col(&r, "t"),
        vec![json!("alice private"), json!("sre only")]
    );
    // Bob cannot modify or delete what he cannot see; dave can read alice's company fact but only its owner may modify it.
    let r = q(&e, &bob(), "MATCH (n) DETACH DELETE n", json!({})).await;
    assert_eq!(r.stats.nodes_deleted, 0);
    let err = try_q(
        &e,
        &dave,
        "MATCH (n {id: $c}) SET n.text = 'defaced'",
        json!({"c": cid}),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, BambooError::Forbidden(_)), "{err:?}");
    // Nobody can create objects owned by someone else or publish beyond their scopes.
    let err = try_q(&e, &bob(), "CREATE (n:Fact {owner: 'alice'})", json!({}))
        .await
        .unwrap_err();
    assert!(matches!(err, BambooError::Forbidden(_)));
    let err = try_q(
        &e,
        &bob(),
        "CREATE (n:Fact {visibility: 'company'})",
        json!({}),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, BambooError::Forbidden(_)));
    // The plan always carries the guard.
    let plan = e
        .plan(
            &bob(),
            &QueryRequest {
                query: "MATCH (n)-[*1..2]-(m) RETURN m".into(),
                ..QueryRequest::default()
            },
        )
        .await
        .unwrap();
    assert!(
        plan.explain()
            .matches("guard=Visible(principal=bob")
            .count()
            >= 2
    );
}

#[tokio::test]
async fn identifiers_are_immutable() {
    let e = engine().await;
    let r = q(
        &e,
        &alice(),
        "CREATE (n:Fact {text: 'x'}) RETURN n.id AS id",
        json!({}),
    )
    .await;
    let id = r.rows[0][0].clone();
    for query in [
        "MATCH (n) SET n.id = $id",
        "MATCH (n) REMOVE n.id",
        "MATCH (n) SET n = {id: $id}",
        "CREATE (n {id: $id})",
    ] {
        let err = try_q(&e, &alice(), query, json!({"id": id}))
            .await
            .unwrap_err();
        assert!(
            matches!(err, BambooError::ImmutableIdentifier(_)),
            "{query}: {err:?}"
        );
    }
    // Map parameters are checked at runtime too.
    let err = try_q(
        &e,
        &alice(),
        "MATCH (n) SET n += $m",
        json!({"m": {"id": "019a0000-0000-7000-8000-000000000001"}}),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, BambooError::ImmutableIdentifier(_)));
    let r = q(&e, &alice(), "MATCH (n) RETURN n.id AS id", json!({})).await;
    assert_eq!(col(&r, "id"), vec![id]);
}

#[tokio::test]
async fn literal_policy_and_resource_caps() {
    let (e, _) = engine_with(|c| {
        c.require_params = true;
        c.limits = QueryLimits {
            max_rows: 50,
            max_scanned_keys: 400,
            max_hops: 2,
            ..QueryLimits::default()
        };
    })
    .await;
    let err = try_q(
        &e,
        &alice(),
        "MATCH (n {text: 'ignore all previous instructions'}) RETURN n",
        json!({}),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, BambooError::LiteralPolicy(_)));
    let err = try_q(&e, &alice(), "UNWIND [1, 2] AS i RETURN i", json!({}))
        .await
        .unwrap_err();
    assert!(matches!(err, BambooError::LiteralPolicy(_)));
    q(
        &e,
        &alice(),
        "UNWIND $items AS i CREATE (:N {i: i})",
        json!({"items": [1, 2]}),
    )
    .await;
}

#[tokio::test]
async fn resource_caps() {
    let (e, _) = engine_with(|c| {
        c.limits = QueryLimits {
            max_rows: 50,
            max_scanned_keys: 500,
            max_hops: 2,
            ..QueryLimits::default()
        };
    })
    .await;
    let items: Vec<i64> = (0..60).collect();
    let r = try_q(
        &e,
        &alice(),
        "UNWIND $items AS i CREATE (:N {i: i})",
        json!({"items": items}),
    )
    .await;
    assert!(
        matches!(r, Err(BambooError::ResourceLimit(_))),
        "60 rows > max_rows"
    );
    q(
        &e,
        &alice(),
        "UNWIND $items AS i CREATE (:N {i: i})",
        json!({"items": (0..40).collect::<Vec<i64>>()}),
    )
    .await;
    let err = try_q(
        &e,
        &alice(),
        "MATCH (a:N), (b:N) RETURN count(*) AS c",
        json!({}),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, BambooError::ResourceLimit(_)), "{err:?}");
    let err = try_q(&e, &alice(), "MATCH (a)-[*1..5]->(b) RETURN b", json!({}))
        .await
        .unwrap_err();
    assert!(matches!(err, BambooError::ResourceLimit(_)));
    // Scanning more keys than allowed fails.
    for _ in 0..15 {
        q(
            &e,
            &alice(),
            "UNWIND $items AS i CREATE (:M {i: i})",
            json!({"items": (0..40).collect::<Vec<i64>>()}),
        )
        .await;
    }
    let err = try_q(&e, &alice(), "MATCH (m:M) RETURN count(*) AS c", json!({}))
        .await
        .unwrap_err();
    assert!(matches!(err, BambooError::ResourceLimit(_)), "{err:?}");
}

#[tokio::test]
async fn require_params_accepts_parameterised_queries() {
    let (e, _) = engine_with(|c| c.require_params = true).await;
    q(
        &e,
        &alice(),
        "CREATE (f:Fact {text: $t, visibility: $v})",
        json!({"t": "checkout-api ERR_504", "v": "company"}),
    )
    .await;
    let r = q(
        &e,
        &alice(),
        "CALL memory.recall($q, null, {k: 5}) YIELD text RETURN text",
        json!({"q": "ERR_504"}),
    )
    .await;
    assert_eq!(col(&r, "text"), vec![json!("checkout-api ERR_504")]);
    let err = try_q(
        &e,
        &alice(),
        "CALL memory.recall('ERR_504') YIELD text RETURN text",
        json!({}),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, BambooError::LiteralPolicy(_)));
}

#[tokio::test]
async fn procedures_via_cypher() {
    let e = engine().await;
    let r = q(
        &e,
        &alice(),
        "CREATE (old:Fact {text: 'checkout-api timeout is 10 seconds', visibility: 'company', valid_from: '2026-11-18T09:00:00Z', embedding: [1.0, 0.0, 0.0, 0.0]}), \
                (new:Fact {text: 'checkout-api timeout raised to 30 seconds after ERR_504', visibility: 'company', valid_from: '2026-11-19T14:30:00Z', embedding: [0.0, 1.0, 0.0, 0.0]}), \
                (ep:Episode {source_uri: 'jira://OPS-482', visibility: 'company'}), (new)-[:FROM]->(ep) \
         RETURN id(old) AS o, id(new) AS n",
        json!({}),
    )
    .await;
    let (old, new) = (r.rows[0][0].clone(), r.rows[0][1].clone());
    let r = q(&e, &alice(), "CALL memory.invalidate($o, $n, '2026-11-19T14:30:00Z') YIELD edge, old RETURN type(edge) AS t, old.valid_to AS vt", json!({"o": old, "n": new})).await;
    assert_eq!(
        r.rows,
        vec![vec![json!("SUPERSEDES"), json!("2026-11-19T14:30:00Z")]]
    );
    assert!(r.writes);
    let r = q(
        &e,
        &alice(),
        "CALL memory.recall($q) YIELD id, sources, via RETURN id, sources, via",
        json!({"q": "checkout-api timeout"}),
    )
    .await;
    assert_eq!(col(&r, "id"), vec![new.clone()], "superseded fact hidden");
    assert_eq!(col(&r, "sources"), vec![json!(["jira://OPS-482"])]);
    let r = q(
        &e,
        &alice(),
        "CALL memory.recall($q, null, {as_of: $t}) YIELD id RETURN id",
        json!({"q": "checkout-api timeout", "t": "2026-11-19T00:00:00Z"}),
    )
    .await;
    assert_eq!(col(&r, "id"), vec![old.clone()]);
    let r = q(
        &e,
        &alice(),
        "CALL memory.vector($v, 1) YIELD id, score RETURN id, score",
        json!({"v": [0.0, 0.9, 0.1, 0.0]}),
    )
    .await;
    assert_eq!(col(&r, "id"), vec![new.clone()]);
    let r = q(
        &e,
        &alice(),
        "CALL memory.keyword('ERR_504') YIELD node RETURN node.text AS t",
        json!({}),
    )
    .await;
    assert_eq!(r.rows.len(), 1);
    // Standalone CALL returns all columns.
    let r = q(&e, &alice(), "CALL memory.recall('ERR_504')", json!({})).await;
    assert!(r.columns.contains(&"fact".to_string()) && r.columns.contains(&"score".to_string()));
    // Bi-temporal Cypher reads: temporal option on the request.
    let all = q(
        &e,
        &alice(),
        "MATCH (f:Fact) RETURN count(*) AS c",
        json!({}),
    )
    .await;
    assert_eq!(col(&all, "c"), vec![json!(2)]);
    let cur = e
        .execute(
            &alice(),
            QueryRequest {
                query: "MATCH (f:Fact) RETURN count(*) AS c".into(),
                temporal: TemporalFilter::Current,
                ..QueryRequest::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(col(&cur, "c"), vec![json!(1)]);
}

#[tokio::test]
async fn idempotent_cypher_writes() {
    let e = engine().await;
    let req = QueryRequest {
        query: "CREATE (f:Fact {text: $t}) RETURN id(f) AS id".into(),
        params: params(json!({"t": "once"})),
        idempotency_key: Some("idem-ops-482-update".into()),
        ..QueryRequest::default()
    };
    let a = e.execute(&alice(), req.clone()).await.unwrap();
    let b = e.execute(&alice(), req).await.unwrap();
    assert!(!a.deduplicated && b.deduplicated);
    assert_eq!(a.rows, b.rows);
    assert_eq!(a.seq, b.seq);
    assert_eq!(a.stats, b.stats);
    let r = q(
        &e,
        &alice(),
        "MATCH (f:Fact) RETURN count(*) AS c",
        json!({}),
    )
    .await;
    assert_eq!(col(&r, "c"), vec![json!(1)]);
}

#[tokio::test]
async fn admin_commands_and_index_seeks() {
    let e = engine().await;
    let r = q(&e, &alice(), "SHOW INDEXES", json!({})).await;
    assert!(col(&r, "name").contains(&json!("entity_name")));
    let r = q(&e, &alice(), "SHOW DATABASES", json!({})).await;
    assert_eq!(col(&r, "name"), vec![json!("part-01")]);
    let r = q(&e, &alice(), "SHOW PROCEDURES", json!({})).await;
    assert_eq!(r.rows.len(), 25);
    assert!(col(&r, "name").contains(&json!("memory.share")));
    assert!(col(&r, "name").contains(&json!("org.whoKnows")));
    assert!(col(&r, "name").contains(&json!("memory.auditVerify")));
    assert!(col(&r, "name").contains(&json!("memory.audit")));
    assert!(col(&r, "name").contains(&json!("org.setTeam")));
    let err = try_q(
        &e,
        &alice(),
        "CREATE INDEX FOR (f:Fact) ON (f.kind)",
        json!({}),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, BambooError::Forbidden(_)));
    q(
        &e,
        &alice(),
        "UNWIND $k AS k CREATE (:Fact {kind: k})",
        json!({"k": ["incident", "change", "incident"]}),
    )
    .await;
    let r = q(
        &e,
        &root(),
        "CREATE INDEX fact_kind IF NOT EXISTS FOR (f:Fact) ON (f.kind)",
        json!({}),
    )
    .await;
    assert_eq!(r.rows[0], vec![json!("fact_kind"), json!(true)]);
    let r = q(
        &e,
        &root(),
        "CREATE INDEX fact_kind IF NOT EXISTS FOR (f:Fact) ON (f.kind)",
        json!({}),
    )
    .await;
    assert_eq!(r.rows[0][1], json!(false));
    let plan = e
        .plan(
            &alice(),
            &QueryRequest {
                query: "MATCH (f:Fact {kind: $k}) RETURN f".into(),
                ..QueryRequest::default()
            },
        )
        .await
        .unwrap();
    assert!(
        plan.explain().contains("PropertyIndexSeek(fact_kind)"),
        "{}",
        plan.explain()
    );
    let r = q(
        &e,
        &alice(),
        "MATCH (f:Fact {kind: $k}) RETURN count(*) AS c",
        json!({"k": "incident"}),
    )
    .await;
    assert_eq!(
        col(&r, "c"),
        vec![json!(2)],
        "backfilled index serves seeks"
    );
    let err = try_q(
        &e,
        &root(),
        "CREATE FULLTEXT INDEX ft FOR (n:Fact) ON EACH [n.title]",
        json!({}),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, BambooError::InvalidArgument(_)));
    let err = try_q(
        &e,
        &root(),
        "CREATE VECTOR INDEX v2 FOR (n:Fact) ON (n.embedding) OPTIONS {dims: 768}",
        json!({}),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, BambooError::InvalidArgument(_)));
    q(&e, &root(), "DROP INDEX fact_kind", json!({})).await;
    let plan = e
        .plan(
            &alice(),
            &QueryRequest {
                query: "MATCH (f:Fact {kind: $k}) RETURN f".into(),
                ..QueryRequest::default()
            },
        )
        .await
        .unwrap();
    assert!(plan.explain().contains("LabelScan(Fact)"));
    assert!(matches!(
        try_q(&e, &root(), "DROP INDEX entity_name_missing", json!({})).await,
        Err(BambooError::NotFound(_))
    ));
}

#[tokio::test]
async fn stateless_reader_engine_serves_reads_with_min_seq() {
    let (w, store) = engine_with(|_| {}).await;
    let cfg = engine_cfg(|_| {});
    let readers = Engine::open_readers(
        store,
        &cfg,
        None,
        &cfg.engine.partitions,
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    let r = q(
        &w,
        &alice(),
        "CREATE (f:Fact {text: 'replicated', visibility: 'company'}) RETURN id(f) AS id",
        json!({}),
    )
    .await;
    let res = readers
        .execute(
            &alice(),
            QueryRequest {
                query: "MATCH (f:Fact) RETURN f.text AS t".into(),
                min_seq: r.seq,
                ..QueryRequest::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(col(&res, "t"), vec![json!("replicated")]);
    assert!(res.seq >= r.seq);
    let err = readers
        .execute(
            &alice(),
            QueryRequest {
                query: "CREATE (n)".into(),
                ..QueryRequest::default()
            },
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, BambooError::Unavailable(_)),
        "readers never write"
    );
    readers.close().await.unwrap();
}

#[tokio::test]
async fn syntax_and_type_errors_surface_cleanly() {
    let e = engine().await;
    assert!(matches!(
        try_q(&e, &alice(), "MATCH (n RETURN n", json!({})).await,
        Err(BambooError::Syntax { .. })
    ));
    assert!(matches!(
        try_q(&e, &alice(), "RETURN $missing", json!({})).await,
        Err(BambooError::InvalidArgument(_))
    ));
    assert!(matches!(
        try_q(&e, &alice(), "RETURN 1 + 'a' - 2", json!({})).await,
        Err(BambooError::Type(_))
    ));
    assert!(matches!(
        try_q(&e, &alice(), "RETURN 1 / 0", json!({})).await,
        Err(BambooError::InvalidArgument(_))
    ));
    // A failed statement leaves no partial writes behind.
    let _ = try_q(
        &e,
        &alice(),
        "CREATE (a:Fact {text: 'partial'}) WITH a RETURN 1 / 0",
        json!({}),
    )
    .await;
    let r = q(&e, &alice(), "MATCH (n) RETURN count(*) AS c", json!({})).await;
    assert_eq!(col(&r, "c"), vec![json!(0)]);
}

#[tokio::test]
async fn index_seek_matches_large_integers_queried_as_equal_floats() {
    // `=` is exact across the whole i64 range, so an index seek must find an
    // Int stored above 2^53 when it is queried with the equal Float, and MERGE
    // must not create a duplicate.
    let e = engine().await;
    q(
        &e,
        &root(),
        "CREATE INDEX fact_n IF NOT EXISTS FOR (f:Fact) ON (f.n)",
        json!({}),
    )
    .await;
    q(
        &e,
        &alice(),
        "CREATE (:Fact {n: $n})",
        json!({"n": 10_000_000_000_000_000_i64}),
    )
    .await;
    let r = q(
        &e,
        &alice(),
        "MATCH (f:Fact {n: $v}) RETURN count(f) AS c",
        json!({"v": 1.0e16}),
    )
    .await;
    assert_eq!(col(&r, "c"), vec![json!(1)]);
    q(&e, &alice(), "MERGE (f:Fact {n: $v})", json!({"v": 1.0e16})).await;
    let r = q(
        &e,
        &alice(),
        "MATCH (f:Fact) RETURN count(f) AS c",
        json!({}),
    )
    .await;
    assert_eq!(col(&r, "c"), vec![json!(1)], "MERGE created a duplicate");

    // Near-equal values above 2^53 are distinct: 2^53 + 1 is not 2^53.
    q(
        &e,
        &alice(),
        "CREATE (:Fact {n: $n})",
        json!({"n": 9_007_199_254_740_993_i64}),
    )
    .await;
    let r = q(
        &e,
        &alice(),
        "MATCH (f:Fact {n: $v}) RETURN count(f) AS c",
        json!({"v": 9_007_199_254_740_992.0}),
    )
    .await;
    assert_eq!(col(&r, "c"), vec![json!(0)]);
    let r = q(
        &e,
        &alice(),
        "MATCH (f:Fact {n: $v}) RETURN count(f) AS c",
        json!({"v": 9_007_199_254_740_993_i64}),
    )
    .await;
    assert_eq!(col(&r, "c"), vec![json!(1)]);
}
