// SPDX-License-Identifier: Elastic-2.0
//! Audit trail (`AU/`): every write path leaves one entry in the same batch
//! as its change, a failed write leaves none, a retried write leaves one,
//! and `memory.audit` shows administrators everything and anyone else only
//! their own writes.

use async_trait::async_trait;
use bamboo_core::config::BambooConfig;
use bamboo_core::error::Result;
use bamboo_core::keys::{Key, P_AUDIT_TIME, P_VERTEX};
use bamboo_core::model::{decode_record, encode_record, AuditRecord, SuggestionRecord, Value};
use bamboo_core::{ObjectId, ScopeSet};
use bamboo_engine::audit::sha256_hex;
use bamboo_engine::embed::Embedder;
use bamboo_engine::kv::KvRead;
use bamboo_engine::reembed::reembed;
use bamboo_engine::writer::{Begin, PartitionWriter, WriterIdentity};
use bamboo_engine::{Engine, QueryRequest, QueryResponse};
use serde_json::Value as J;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

const DIMS: usize = 4;

async fn engine() -> Engine {
    engine_with(|_| {}).await
}

async fn engine_with(tune: impl FnOnce(&mut BambooConfig)) -> Engine {
    let mut cfg = BambooConfig::in_memory();
    cfg.engine.default_vec_dims = DIMS;
    cfg.engine.consolidation.enabled = true;
    cfg.engine.suggestions.enabled = true;
    cfg.engine.vector_index.min_vectors = 8;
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

fn admin() -> ScopeSet {
    ScopeSet {
        admin: true,
        ..ScopeSet::new("admin")
    }
}

async fn run_as(
    e: &Engine,
    scope: &ScopeSet,
    q: &str,
    p: &[(&str, Value)],
    idem: Option<&str>,
) -> Result<QueryResponse> {
    e.execute(
        scope,
        QueryRequest {
            query: q.into(),
            params: p.iter().map(|(k, v)| (k.to_string(), v.clone())).collect(),
            idempotency_key: idem.map(str::to_string),
            ..QueryRequest::default()
        },
    )
    .await
}

async fn run(e: &Engine, who: &str, q: &str, p: &[(&str, Value)]) -> Result<QueryResponse> {
    run_as(e, &ScopeSet::new(who), q, p, None).await
}

fn s(v: &str) -> Value {
    Value::String(v.into())
}

fn vecv(v: &[f32]) -> Value {
    Value::List(v.iter().map(|x| Value::Float(f64::from(*x))).collect())
}

fn writer(e: &Engine) -> Arc<PartitionWriter> {
    let p = e.partitions()[0].clone();
    e.handle(&p).unwrap().writer.clone().unwrap()
}

/// Every `AU/` entry, oldest first (read directly from the store).
async fn entries(e: &Engine) -> Vec<AuditRecord> {
    let db = writer(e).db();
    let kv: &dyn KvRead = db.as_ref();
    let mut v: Vec<AuditRecord> = kv
        .scan_prefix(P_AUDIT_TIME, usize::MAX)
        .await
        .unwrap()
        .iter()
        .map(|(_, v)| decode_record(v).unwrap())
        .collect();
    v.sort_by_key(|r| r.seq);
    v
}

async fn created_id(e: &Engine, who: &str, text: &str) -> String {
    let r = run(
        e,
        who,
        "CREATE (f:Fact {text: $t}) RETURN id(f) AS id",
        &[("t", s(text))],
    )
    .await
    .unwrap();
    r.rows[0][0].as_str().unwrap().to_string()
}

fn ids(v: &[bamboo_core::ObjectId]) -> Vec<String> {
    v.iter().map(|i| i.as_string()).collect()
}

#[derive(Debug)]
struct Model;

#[async_trait]
impl Embedder for Model {
    fn dims(&self) -> usize {
        DIMS
    }
    fn describe(&self) -> String {
        "test model".into()
    }
    async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>> {
        Ok(texts.iter().map(|_| vec![1.0, 0.0, 0.0, 0.0]).collect())
    }
    fn model_tag(&self) -> u64 {
        7
    }
}

/// Cypher statements and memory procedures: one entry each, naming the
/// caller, the statement's hash and the objects it touched.
#[tokio::test]
async fn statements_and_procedures_are_audited() {
    let e = engine().await;
    let q = "CREATE (f:Fact {text: $t}) RETURN id(f) AS id";
    let r = run(&e, "alex", q, &[("t", s("checkout timeout is 30 s"))])
        .await
        .unwrap();
    let old = r.rows[0][0].as_str().unwrap().to_string();
    let a = entries(&e).await;
    assert_eq!(a.len(), 1);
    assert_eq!(
        (a[0].actor.as_str(), a[0].action.as_str()),
        ("alex", "statement")
    );
    assert_eq!(a[0].statement_sha256, Some(sha256_hex(q)));
    assert_eq!(ids(&a[0].created), vec![old.clone()]);
    assert!(a[0].updated.is_empty() && a[0].deleted.is_empty());
    assert_eq!(a[0].nodes_created, 1);
    assert_eq!(a[0].seq, r.seq);

    // SET updates.
    run(
        &e,
        "alex",
        "MATCH (f:Fact) WHERE id(f) = $id SET f.confidence = 0.5",
        &[("id", s(&old))],
    )
    .await
    .unwrap();
    let a = entries(&e).await;
    assert_eq!(ids(&a[1].updated), vec![old.clone()]);
    assert_eq!(a[1].properties_set, 1);

    // memory.invalidate: the old fact is updated, the SUPERSEDES edge created.
    let new = created_id(&e, "alex", "checkout timeout is 45 s").await;
    run(
        &e,
        "alex",
        "CALL memory.invalidate($old, $new) YIELD edge RETURN edge",
        &[("old", s(&old)), ("new", s(&new))],
    )
    .await
    .unwrap();
    let inv = entries(&e).await.pop().unwrap();
    assert_eq!(ids(&inv.updated), vec![old.clone()]);
    assert_eq!(inv.created.len(), 1, "the SUPERSEDES edge");
    assert_eq!(inv.relationships_created, 1);

    // Suggestions: suggest creates SG/, dismiss deletes it.
    let r = run(
        &e,
        "alex",
        "CALL memory.suggest($t) YIELD id, status RETURN id, status",
        &[("t", s("the payments team owns checkout"))],
    )
    .await
    .unwrap();
    assert_eq!(r.rows[0][1], J::String("held".into()));
    let sid = r.rows[0][0].as_str().unwrap().to_string();
    let sug = entries(&e).await.pop().unwrap();
    assert_eq!(ids(&sug.created), vec![sid.clone()]);
    run(
        &e,
        "alex",
        "CALL memory.dismiss($id) YIELD dismissed RETURN dismissed",
        &[("id", s(&sid))],
    )
    .await
    .unwrap();
    assert_eq!(ids(&entries(&e).await.pop().unwrap().deleted), vec![sid]);

    // DETACH DELETE deletes the fact and its edge.
    run(
        &e,
        "alex",
        "MATCH (f:Fact) WHERE id(f) = $id DETACH DELETE f",
        &[("id", s(&new))],
    )
    .await
    .unwrap();
    let del = entries(&e).await.pop().unwrap();
    assert!(ids(&del.deleted).contains(&new));
    assert_eq!(del.deleted.len(), 2);
    assert_eq!((del.nodes_deleted, del.relationships_deleted), (1, 1));

    // Administrative commands.
    run_as(
        &e,
        &admin(),
        "CREATE INDEX FOR (n:Fact) ON (n.topic)",
        &[],
        None,
    )
    .await
    .unwrap();
    let ad = entries(&e).await.pop().unwrap();
    assert_eq!((ad.actor.as_str(), ad.action.as_str()), ("admin", "admin"));

    // Reads leave nothing.
    let before = entries(&e).await.len();
    run(&e, "alex", "MATCH (f:Fact) RETURN count(f)", &[])
        .await
        .unwrap();
    run(
        &e,
        "alex",
        "CALL memory.keyword('checkout') YIELD id RETURN id",
        &[],
    )
    .await
    .unwrap();
    assert_eq!(entries(&e).await.len(), before);
}

/// Consolidation, vector-index builds and re-embedding are recorded as the
/// system's own writes.
#[tokio::test]
async fn maintenance_writes_are_audited() {
    let e = engine().await;
    for i in 0..10 {
        let v = [1.0, i as f32 * 0.01, 0.0, 0.0];
        run(
            &e,
            "alex",
            "CREATE (f:Fact {text: $t, embedding: $v})",
            &[
                ("t", s(&format!("deploy freeze on fridays {i}"))),
                ("v", vecv(&v)),
            ],
        )
        .await
        .unwrap();
    }
    run(
        &e,
        "alex",
        "CREATE (f:Fact {text: 'deploy freeze on fridays 0', embedding: $v})",
        &[("v", vecv(&[1.0, 0.0, 0.0, 0.0]))],
    )
    .await
    .unwrap();

    let done = e.consolidate(None, false).await.unwrap();
    assert!(done.iter().any(|(_, c)| !c.is_empty()), "{done:?}");
    let last = entries(&e).await.pop().unwrap();
    assert_eq!(
        (last.actor.as_str(), last.action.as_str()),
        ("system", "consolidate")
    );
    assert_eq!(last.statement_sha256, None);

    let built = e.maintain_vector_index(true).await.unwrap();
    assert_eq!(built[0].action, "built", "{built:?}");
    assert!(entries(&e)
        .await
        .iter()
        .any(|r| r.action == "vector-index" && r.actor == "system"));

    let rep = reembed(&writer(&e), &Model, 64, false).await.unwrap();
    assert!(rep.reembedded > 0, "{rep:?}");
    let re: Vec<AuditRecord> = entries(&e)
        .await
        .into_iter()
        .filter(|r| r.action == "reembed")
        .collect();
    assert!(!re.is_empty());
    assert!(re.iter().all(|r| r.actor == "system"));
    // Re-embedding writes only vectors; its entries name the memories.
    let touched: usize = re.iter().map(|r| r.updated.len()).sum();
    assert_eq!(touched, rep.reembedded + rep.added, "{re:?}");
    assert!(re
        .iter()
        .all(|r| r.created.is_empty() && r.deleted.is_empty()));
}

/// `DETACH DELETE` removes relationships other principals drew to the
/// vertex; those the caller cannot see go into the `system` entry.
#[tokio::test]
async fn detached_relationships_the_caller_cannot_see_are_housekeeping() {
    let e = engine().await;
    let member = |who: &str| ScopeSet {
        company: true,
        ..ScopeSet::new(who)
    };
    let shared = run_as(
        &e,
        &member("alex"),
        "CREATE (a:Fact {text: 'shared', visibility: 'company'}) RETURN id(a) AS id",
        &[],
        None,
    )
    .await
    .unwrap()
    .rows[0][0]
        .as_str()
        .unwrap()
        .to_string();
    let link = "MATCH (a) WHERE id(a) = $a CREATE (b:Fact {text: $t})-[r:ABOUT]->(a) \
                RETURN id(r) AS id";
    let edge_of = |who: &'static str, text: &'static str| {
        let (e, shared, who) = (&e, shared.clone(), member(who));
        async move {
            run_as(e, &who, link, &[("a", s(&shared)), ("t", s(text))], None)
                .await
                .unwrap()
                .rows[0][0]
                .as_str()
                .unwrap()
                .to_string()
        }
    };
    let alex_edge = edge_of("alex", "alex's note").await;
    let bo_edge = edge_of("bo", "bo's private note").await;

    run_as(
        &e,
        &member("alex"),
        "MATCH (a) WHERE id(a) = $a DETACH DELETE a",
        &[("a", s(&shared))],
        None,
    )
    .await
    .unwrap();
    let all = entries(&e).await;
    let (mine, swept) = (&all[all.len() - 2], &all[all.len() - 1]);
    assert_eq!(
        (mine.actor.as_str(), mine.action.as_str()),
        ("alex", "statement")
    );
    let mut want = vec![shared.clone(), alex_edge];
    want.sort();
    let mut got = ids(&mine.deleted);
    got.sort();
    assert_eq!(got, want, "only what alex can see");
    assert_eq!(
        (
            swept.actor.as_str(),
            swept.action.as_str(),
            swept.maintenance
        ),
        ("system", "housekeeping", true)
    );
    assert_eq!(ids(&swept.deleted), vec![bo_edge]);
}

/// A statement that fails leaves neither its change nor an entry; one
/// retried with the same idempotency key leaves exactly one entry.
#[tokio::test]
async fn failed_writes_leave_no_entry_and_retries_leave_one() {
    let e = engine().await;
    let alex = ScopeSet::new("alex");
    let err = run(
        &e,
        "alex",
        "CREATE (f:Fact {text: 'never stored'}) WITH f CALL memory.invalidate(id(f), 'not-an-id') YIELD edge RETURN edge",
        &[],
    )
    .await;
    assert!(err.is_err());
    assert!(entries(&e).await.is_empty());
    let db = writer(&e).db();
    let kv: &dyn KvRead = db.as_ref();
    assert!(kv.scan_prefix(P_VERTEX, 10).await.unwrap().is_empty());

    let q = "CREATE (f:Fact {text: 'pager rota changes monday'}) RETURN id(f) AS id";
    let first = run_as(&e, &alex, q, &[], Some("ops-1")).await.unwrap();
    let again = run_as(&e, &alex, q, &[], Some("ops-1")).await.unwrap();
    assert!(again.deduplicated);
    assert_eq!(first.rows, again.rows);
    let a = entries(&e).await;
    assert_eq!(a.len(), 1);
    assert_eq!(a[0].idempotency_key.as_deref(), Some("ops-1"));
}

/// `memory.audit`: newest first, filters, and visibility checked in the
/// scan (anyone sees their own writes, administrators see all).
#[tokio::test]
async fn audit_query_respects_visibility_and_filters() {
    let e = engine().await;
    let a1 = created_id(&e, "alex", "first").await;
    let _b1 = created_id(&e, "bo", "second").await;
    let a2 = created_id(&e, "alex", "third").await;
    let q = "CALL memory.audit($o) YIELD id, actor, action, created, seq, at, \
             statement_sha256, idempotency_key, updated, deleted, ids_omitted \
             RETURN actor, created, seq";
    let audit = |who: ScopeSet, o: Value| {
        let e = &e;
        async move { run_as(e, &who, q, &[("o", o)], None).await }
    };
    let empty = Value::Map(BTreeMap::new());

    let mine = audit(ScopeSet::new("alex"), empty.clone()).await.unwrap();
    let actors: Vec<&str> = mine.rows.iter().map(|r| r[0].as_str().unwrap()).collect();
    assert_eq!(actors, vec!["alex", "alex"]);
    assert_eq!(
        mine.rows[0][1],
        J::Array(vec![J::String(a2.clone())]),
        "newest first"
    );
    assert!(mine.rows[0][2].as_i64() > mine.rows[1][2].as_i64());
    assert!(!mine.writes, "memory.audit is a read");

    let all = audit(admin(), empty.clone()).await.unwrap();
    assert_eq!(all.rows.len(), 3);

    let mut f = BTreeMap::new();
    f.insert("actor".to_string(), s("bo"));
    // Asking for someone else's writes shows nothing to a non-administrator.
    assert!(audit(ScopeSet::new("alex"), Value::Map(f.clone()))
        .await
        .unwrap()
        .rows
        .is_empty());
    assert_eq!(audit(admin(), Value::Map(f)).await.unwrap().rows.len(), 1);

    let mut f = BTreeMap::new();
    f.insert("object".to_string(), s(&a1));
    let r = audit(admin(), Value::Map(f)).await.unwrap();
    assert_eq!(r.rows.len(), 1);
    assert_eq!(r.rows[0][1], J::Array(vec![J::String(a1)]));

    let mut f = BTreeMap::new();
    f.insert("limit".to_string(), Value::Int(1));
    assert_eq!(audit(admin(), Value::Map(f)).await.unwrap().rows.len(), 1);

    let mut f = BTreeMap::new();
    f.insert("since".to_string(), s("2999-01-01T00:00:00Z"));
    assert!(audit(admin(), Value::Map(f)).await.unwrap().rows.is_empty());
    let mut f = BTreeMap::new();
    f.insert("until".to_string(), s("2000-01-01T00:00:00Z"));
    assert!(audit(admin(), Value::Map(f)).await.unwrap().rows.is_empty());

    for (k, v) in [
        ("colour", s("x")),
        ("actor", Value::Int(1)),
        ("object", Value::Int(1)),
        ("limit", Value::Int(0)),
    ] {
        let mut f = BTreeMap::new();
        f.insert(k.to_string(), v);
        assert!(audit(admin(), Value::Map(f)).await.is_err(), "{k}");
    }
    assert!(audit(admin(), s("not a map")).await.is_err());
    let no_args = run_as(
        &e,
        &admin(),
        "CALL memory.audit() YIELD id RETURN id",
        &[],
        None,
    )
    .await
    .unwrap();
    assert_eq!(no_args.rows.len(), 3);
}

/// Store a suggestion for `owner` that expired long ago, outside any
/// statement (the commit is recorded as the server's own maintenance).
async fn expired_suggestion(e: &Engine, owner: &str) -> ObjectId {
    let w = writer(e);
    let old = SuggestionRecord {
        id: ObjectId::new(),
        owner: owner.into(),
        text: "an old idea".into(),
        about: vec![],
        source: None,
        created_at: 1,
        expires_at: 2,
    };
    let Begin::Fresh(mut txn) = w.begin(None).await.unwrap() else {
        panic!("fresh write expected")
    };
    txn.tx.put_new(
        Key::Suggestion(old.id).encode().unwrap(),
        encode_record(&old).unwrap(),
    );
    w.commit(txn, "{}".into()).await.unwrap();
    old.id
}

const AUDIT_Q: &str = "CALL memory.audit($o) YIELD actor, action, maintenance, created, deleted \
                       RETURN actor, action, maintenance, created, deleted";

async fn audit_rows(e: &Engine, who: &ScopeSet, o: &[(&str, Value)]) -> Result<Vec<Vec<J>>> {
    let o: BTreeMap<String, Value> = o.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
    Ok(run_as(e, who, AUDIT_Q, &[("o", Value::Map(o))], None)
        .await?
        .rows)
}

/// Expired suggestions swept by someone else's statement are recorded in a
/// separate `system` entry, so the caller's entry (and what they can read)
/// never names other principals' suggestions.
#[tokio::test]
async fn housekeeping_is_recorded_under_system() {
    let e = engine().await;
    let bos = expired_suggestion(&e, "bo").await;
    let r = run(
        &e,
        "alex",
        "CALL memory.suggest($t) YIELD id, status RETURN id, status",
        &[("t", s("the payments team owns checkout"))],
    )
    .await
    .unwrap();
    assert_eq!(r.rows[0][1], J::String("held".into()));
    let sid = r.rows[0][0].as_str().unwrap().to_string();

    let all = entries(&e).await;
    let last_seq = all.last().unwrap().seq;
    let batch: Vec<&AuditRecord> = all.iter().filter(|r| r.seq == last_seq).collect();
    assert_eq!(batch.len(), 2, "one batch, two entries");
    let alex = batch.iter().find(|r| r.actor == "alex").unwrap();
    assert_eq!(ids(&alex.created), vec![sid]);
    assert!(
        alex.deleted.is_empty(),
        "bo's suggestion is not alex's change"
    );
    assert!(!alex.maintenance);
    let sys = batch.iter().find(|r| r.actor == "system").unwrap();
    assert_eq!(
        (sys.action.as_str(), sys.maintenance),
        ("housekeeping", true)
    );
    assert_eq!(ids(&sys.deleted), vec![bos.as_string()]);
    assert_eq!(sys.idempotency_key, None);

    let bos = J::String(bos.as_string());
    let mine = audit_rows(&e, &ScopeSet::new("alex"), &[]).await.unwrap();
    assert_eq!(mine.len(), 1);
    assert!(mine
        .iter()
        .all(|r| !r[4].as_array().unwrap().contains(&bos)));
    let found = audit_rows(&e, &admin(), &[("object", s(bos.as_str().unwrap()))])
        .await
        .unwrap();
    let actions: Vec<(&str, bool)> = found
        .iter()
        .map(|r| (r[1].as_str().unwrap(), r[2].as_bool().unwrap()))
        .collect();
    assert_eq!(actions, vec![("housekeeping", true), ("internal", true)]);
}

/// Maintenance entries are recorded as `system`, but a principal that
/// happens to be called `system` only reads its own writes.
#[tokio::test]
async fn a_principal_named_system_cannot_read_maintenance() {
    let e = engine().await;
    expired_suggestion(&e, "bo").await;
    created_id(&e, "system", "written by a principal called system").await;
    let rows = audit_rows(&e, &ScopeSet::new("system"), &[]).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0][1], J::String("statement".into()));
    assert_eq!(rows[0][2], J::Bool(false));
    let rows = audit_rows(&e, &ScopeSet::new("system"), &[("actor", s("system"))])
        .await
        .unwrap();
    assert_eq!(rows.len(), 1);
    // Administrators asking for `system` see both kinds.
    let rows = audit_rows(&e, &admin(), &[("actor", s("system"))])
        .await
        .unwrap();
    let kinds: Vec<bool> = rows.iter().map(|r| r[2].as_bool().unwrap()).collect();
    assert_eq!(kinds, vec![false, true]);
}

/// Reading the trail is charged once per key and stops early, so a short
/// answer stays within the scan budget however long the trail is.
#[tokio::test]
async fn audit_reads_stop_early_within_the_scan_budget() {
    let e = engine_with(|c| c.engine.limits.max_scanned_keys = 40).await;
    for i in 0..30 {
        created_id(&e, "alex", &format!("fact {i}")).await;
        created_id(&e, "bo", &format!("other {i}")).await;
    }
    assert_eq!(entries(&e).await.len(), 60);
    for who in [ScopeSet::new("alex"), admin()] {
        let rows = audit_rows(&e, &who, &[("limit", Value::Int(5))])
            .await
            .unwrap();
        assert_eq!(rows.len(), 5);
    }
    // alex reads only their own index (each entry is one index key and one
    // point read), never bo's entries.
    let rows = audit_rows(&e, &ScopeSet::new("alex"), &[("limit", Value::Int(15))])
        .await
        .unwrap();
    assert_eq!(rows.len(), 15);
    assert!(rows.iter().all(|r| r[0] == J::String("alex".into())));
    // Stops at the first entry older than `since`.
    let rows = audit_rows(&e, &admin(), &[("since", s("2999-01-01T00:00:00Z"))])
        .await
        .unwrap();
    assert!(rows.is_empty());
    // Reading all 60 entries still exceeds the budget.
    assert!(audit_rows(&e, &admin(), &[("limit", Value::Int(100))])
        .await
        .is_err());
}
