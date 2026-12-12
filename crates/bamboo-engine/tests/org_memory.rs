// SPDX-License-Identifier: Elastic-2.0
//! Organisation-wide memory: the default visibility in organisation mode,
//! confirmations ("confirmed by N"), contradictions flagged as they are
//! written, and stale memories. Restricted memories take no part.

use bamboo_core::config::BambooConfig;
use bamboo_core::error::Result;
use bamboo_core::model::Value;
use bamboo_core::ScopeSet;
use bamboo_engine::writer::WriterIdentity;
use bamboo_engine::{Engine, QueryRequest, QueryResponse};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

const DIMS: usize = 64;

/// A bag-of-words vector: each word adds ±1 to a hashed component, so
/// texts sharing most words point the same way.
fn embed(text: &str) -> Vec<f32> {
    let mut v = vec![0f32; DIMS];
    for w in text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
    {
        let h = w
            .to_lowercase()
            .bytes()
            .fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
                (h ^ u64::from(b)).wrapping_mul(0x100_0000_01b3)
            });
        v[(h % DIMS as u64) as usize] += if h & (1 << 40) == 0 { 1.0 } else { -1.0 };
    }
    v
}

async fn engine_with(f: impl FnOnce(&mut BambooConfig)) -> Engine {
    let mut cfg = BambooConfig::in_memory();
    cfg.engine.default_vec_dims = DIMS;
    f(&mut cfg);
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

/// `co:name` may also publish company-wide, `infra:name` to team infra.
fn who(name: &str) -> ScopeSet {
    if let Some(n) = name.strip_prefix("co:") {
        return ScopeSet {
            company: true,
            ..ScopeSet::new(n)
        };
    }
    if let Some(n) = name.strip_prefix("infra:") {
        return ScopeSet::new(n).with_team("infra");
    }
    ScopeSet::new(name)
}

async fn exec(e: &Engine, s: &ScopeSet, q: &str, p: &[(&str, Value)]) -> Result<QueryResponse> {
    let params: BTreeMap<String, Value> =
        p.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
    e.execute(
        s,
        QueryRequest {
            query: q.into(),
            params,
            ..QueryRequest::default()
        },
    )
    .await
}

/// Store a fact for `owner`, returning its id.
async fn fact(e: &Engine, owner: &str, text: &str, visibility: &str) -> String {
    let v = Value::List(
        embed(text)
            .into_iter()
            .map(|x| Value::Float(f64::from(x)))
            .collect(),
    );
    let r = exec(
        e,
        &who(owner),
        "CREATE (f:Fact {text: $t, embedding: $v, visibility: $vis}) RETURN f.id",
        &[
            ("t", Value::String(text.into())),
            ("v", v),
            ("vis", Value::String(visibility.into())),
        ],
    )
    .await
    .unwrap();
    r.rows[0][0].as_str().unwrap().to_string()
}

async fn engine() -> Engine {
    engine_with(|_| {}).await
}

fn s(x: &str) -> Value {
    Value::String(x.into())
}

/// The visibility of the vertex with id `id`.
async fn visibility(e: &Engine, id: &str) -> String {
    let r = exec(
        e,
        &admin(),
        "MATCH (n) WHERE id(n) = $id RETURN n.visibility",
        &[("id", s(id))],
    )
    .await
    .unwrap();
    r.rows[0][0].as_str().unwrap().to_string()
}

/// Write the statement `/v1/remember` and MCP `remember` send when no
/// visibility is given, returning (fact id, entity id).
async fn remember(e: &Engine, who: &ScopeSet, text: &str, about: &str) -> (String, String) {
    let r = exec(
        e,
        who,
        "MERGE (a0:Entity {name: $a0}) CREATE (f:Fact {text: $text}), (f)-[:ABOUT]->(a0) \
         RETURN id(f), id(a0)",
        &[("a0", s(about)), ("text", s(text))],
    )
    .await
    .unwrap();
    (
        r.rows[0][0].as_str().unwrap().to_string(),
        r.rows[0][1].as_str().unwrap().to_string(),
    )
}

#[tokio::test]
async fn default_visibility_follows_organisation_mode() {
    // Off (the default): private, exactly as before.
    let e = engine().await;
    let (f, a) = remember(&e, &who("co:alice"), "Builds run on Linux", "ci").await;
    assert_eq!(visibility(&e, &f).await, "private");
    assert_eq!(visibility(&e, &a).await, "private");

    let e = engine_with(|c| c.engine.organisation_mode = true).await;
    // A writer who may publish company-wide: company.
    let (f, a) = remember(&e, &who("co:alice"), "Builds run on Linux", "ci").await;
    assert_eq!(visibility(&e, &f).await, "company");
    assert_eq!(visibility(&e, &a).await, "company");
    assert_eq!(
        visibility(&e, &fact_default(&e, &admin(), "x").await).await,
        "company"
    );
    // One who may not: private, and the write still succeeds.
    let (f, _) = remember(&e, &who("bob"), "My desk is by the window", "office").await;
    assert_eq!(visibility(&e, &f).await, "private");
    // An explicit visibility always wins.
    assert_eq!(
        visibility(&e, &fact(&e, "co:alice", "Mine", "private").await).await,
        "private"
    );
    assert_eq!(
        visibility(&e, &fact(&e, "infra:carol", "Ours", "team:infra").await).await,
        "team:infra"
    );
}

async fn fact_default(e: &Engine, who: &ScopeSet, text: &str) -> String {
    let r = exec(
        e,
        who,
        "CREATE (f:Fact {text: $t}) RETURN id(f)",
        &[("t", s(text))],
    )
    .await
    .unwrap();
    r.rows[0][0].as_str().unwrap().to_string()
}

/// (confirmations, contributor names, stale) of `id` as `who` sees it.
async fn confirmations(e: &Engine, who: &ScopeSet, id: &str) -> Option<(i64, Vec<String>, bool)> {
    let r = exec(
        e,
        who,
        "CALL memory.confirmations([$id]) YIELD confirmations, contributors, stale \
         RETURN confirmations, contributors, stale",
        &[("id", s(id))],
    )
    .await
    .unwrap();
    let row = r.rows.first()?;
    let names = row[1]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["principal"].as_str().unwrap().to_string())
        .collect();
    Some((row[0].as_i64().unwrap(), names, row[2].as_bool().unwrap()))
}

async fn conflicts(e: &Engine) -> Vec<(String, String)> {
    exec(
        e,
        &admin(),
        "MATCH (a:Fact)-[:CONFLICTS_WITH]->(b:Fact) RETURN id(a), id(b)",
        &[],
    )
    .await
    .unwrap()
    .rows
    .iter()
    .map(|r| (r[0].as_str().unwrap().into(), r[1].as_str().unwrap().into()))
    .collect()
}

#[tokio::test]
async fn repeats_confirm_and_contradictions_are_flagged_on_write() {
    let e = engine().await;
    let t = "Deploys to production go out every week on Tuesdays right after the morning standup meeting ends";
    let a = fact(&e, "co:alice", t, "company").await;
    assert_eq!(
        confirmations(&e, &who("co:eve"), &a).await,
        Some((1, vec!["alice".into()], false))
    );
    // Bob says the same thing: one memory now counts two people.
    let b = fact(&e, "co:bob", t, "company").await;
    let (n, names, _) = confirmations(&e, &who("co:eve"), &a).await.unwrap();
    assert_eq!((n, names), (2, vec!["alice".into(), "bob".into()]));
    // Bob again: still two (once per person).
    fact(&e, "co:bob", &t.to_lowercase(), "company").await;
    assert_eq!(confirmations(&e, &who("co:eve"), &a).await.unwrap().0, 2);
    // An edit keeps them.
    exec(
        &e,
        &who("co:alice"),
        "MATCH (f:Fact) WHERE id(f) = $id SET f.confidence = 0.9",
        &[("id", s(&a))],
    )
    .await
    .unwrap();
    assert_eq!(confirmations(&e, &who("co:eve"), &a).await.unwrap().0, 2);
    assert!(conflicts(&e).await.is_empty(), "repeats are not conflicts");

    // Carol disagrees: queued for review as she writes it.
    let c = fact(
        &e,
        "co:carol",
        "Deploys to production go out every week on Thursdays right after the morning standup meeting ends",
        "company",
    )
    .await;
    let flagged = conflicts(&e).await;
    assert!(flagged.contains(&(c.clone(), a.clone())), "{flagged:?}");
    // Facts in another scope are not compared.
    fact(
        &e,
        "dave",
        "Deploys to production go out every week on Fridays right after the morning standup meeting ends",
        "private",
    )
    .await;
    assert!(conflicts(&e).await.iter().all(|(x, _)| *x == c));
    // `b` exists and was counted, not merged: consolidation does that.
    assert_eq!(confirmations(&e, &who("co:eve"), &b).await.unwrap().0, 2);
}

#[tokio::test]
async fn the_check_on_write_can_be_turned_off() {
    let e = engine_with(|c| c.engine.consolidation.check_on_write = false).await;
    let a = fact(
        &e,
        "co:alice",
        "The staging database listens on port 5433",
        "company",
    )
    .await;
    fact(
        &e,
        "co:bob",
        "The staging database listens on port 5432",
        "company",
    )
    .await;
    fact(
        &e,
        "co:carol",
        "The staging database listens on port 5433",
        "company",
    )
    .await;
    assert!(conflicts(&e).await.is_empty());
    assert_eq!(confirmations(&e, &who("co:eve"), &a).await.unwrap().0, 1);
}

#[tokio::test]
async fn consolidation_keeps_every_contributor() {
    let e = engine_with(|c| {
        c.engine.consolidation.enabled = true;
        c.engine.consolidation.check_on_write = false;
    })
    .await;
    let t = "The on-call rota changes every Monday at nine";
    let old = fact(&e, "co:alice", t, "company").await;
    let new = fact(&e, "co:bob", t, "company").await;
    exec(
        &e,
        &admin(),
        "CALL memory.consolidate() YIELD action RETURN action",
        &[],
    )
    .await
    .unwrap();
    let (n, names, _) = confirmations(&e, &who("co:eve"), &new).await.unwrap();
    assert_eq!((n, names), (2, vec!["bob".into(), "alice".into()]));
    // The older copy stays in history with its own author.
    assert_eq!(confirmations(&e, &admin(), &old).await.unwrap().0, 1);
}

#[tokio::test]
async fn confirm_procedure_and_staleness() {
    let e = engine_with(|c| c.engine.consolidation.stale_after_days = 30).await;
    let a = fact(
        &e,
        "co:alice",
        "Expense reports are due on the fifth",
        "company",
    )
    .await;
    let r = exec(
        &e,
        &who("co:bob"),
        "CALL memory.confirm($id) YIELD confirmations, stale RETURN confirmations, stale",
        &[("id", s(&a))],
    )
    .await
    .unwrap();
    assert_eq!(
        r.rows[0],
        vec![serde_json::json!(2), serde_json::json!(false)]
    );
    // Twice by the same person: still two.
    exec(
        &e,
        &who("co:bob"),
        "CALL memory.confirm($id) YIELD id RETURN id",
        &[("id", s(&a))],
    )
    .await
    .unwrap();
    assert_eq!(confirmations(&e, &who("co:eve"), &a).await.unwrap().0, 2);
    // Nothing is a month old yet.
    let r = exec(&e, &admin(), "CALL memory.stale() YIELD id RETURN id", &[])
        .await
        .unwrap();
    assert!(r.rows.is_empty());
    // A memory the caller cannot read cannot be confirmed.
    let p = fact(&e, "dave", "Dave's private note", "private").await;
    let err = exec(
        &e,
        &who("co:bob"),
        "CALL memory.confirm($id) YIELD id RETURN id",
        &[("id", s(&p))],
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("not found"), "{err}");
    // Options are checked; off without a configured age.
    assert!(exec(
        &e,
        &admin(),
        "CALL memory.stale({soon: 1}) YIELD id RETURN id",
        &[]
    )
    .await
    .is_err());
    let off = engine().await;
    let err = exec(
        &off,
        &admin(),
        "CALL memory.stale() YIELD id RETURN id",
        &[],
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("stale_after_days"), "{err}");
    exec(
        &off,
        &admin(),
        "CALL memory.stale({days: 1}) YIELD id RETURN id",
        &[],
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn restricted_memories_do_not_leak() {
    let e = engine().await;
    let t = "The incident review for the payment outage is on Friday";
    let a = fact(&e, "co:alice", t, "company").await;
    let b = fact(&e, "co:bob", t, "company").await;
    assert_eq!(confirmations(&e, &who("co:eve"), &a).await.unwrap().0, 2);
    // Bob restricts his copy: nobody learns from alice's memory that he holds it.
    exec(
        &e,
        &who("co:bob"),
        "CALL memory.restrict($id, true) YIELD changed RETURN changed",
        &[("id", s(&b))],
    )
    .await
    .unwrap();
    assert_eq!(
        confirmations(&e, &who("co:eve"), &a).await,
        Some((1, vec!["alice".into()], false))
    );
    // The restricted memory itself reports nothing and cannot be confirmed.
    assert_eq!(confirmations(&e, &who("co:bob"), &b).await, None);
    assert!(exec(
        &e,
        &who("co:bob"),
        "CALL memory.confirm($id) YIELD id RETURN id",
        &[("id", s(&b))]
    )
    .await
    .is_err());
    // A new write is never compared with it.
    let c = fact(
        &e,
        "co:carol",
        "The incident review for the payment outage is on Monday",
        "company",
    )
    .await;
    assert!(
        conflicts(&e).await.iter().all(|(_, other)| *other != b),
        "{c}"
    );
}

async fn set_visibility(e: &Engine, who: &ScopeSet, id: &str, vis: &str) {
    exec(
        e,
        who,
        "MATCH (f:Fact) WHERE id(f) = $id SET f.visibility = $v",
        &[("id", s(id)), ("v", s(vis))],
    )
    .await
    .unwrap();
}

fn names(c: Option<(i64, Vec<String>, bool)>) -> Vec<String> {
    c.map(|(_, n, _)| n).unwrap_or_default()
}

/// Bob confirms alice's company memory with his own copy; what each reader
/// is told depends on whether they can still find that copy.
#[tokio::test]
async fn contributors_are_scoped_to_the_reader() {
    let e = engine().await;
    let t = "The data warehouse refreshes its nightly snapshot at two in the morning UTC";
    let a = fact(&e, "co:alice", t, "company").await;
    let b = fact(&e, "co:bob", t, "company").await;
    let both = vec!["alice".to_string(), "bob".to_string()];
    assert_eq!(names(confirmations(&e, &who("co:eve"), &a).await), both);

    // Made private: eve no longer learns that bob holds it; bob still does.
    set_visibility(&e, &who("co:bob"), &b, "private").await;
    assert_eq!(
        names(confirmations(&e, &who("co:eve"), &a).await),
        ["alice"]
    );
    assert_eq!(names(confirmations(&e, &who("co:bob"), &a).await), both);

    // Shared with eve by name: she may find it again, frank still may not.
    exec(
        &e,
        &who("co:bob"),
        "CALL memory.share($id, 'eve', 'read') YIELD changed RETURN changed",
        &[("id", s(&b))],
    )
    .await
    .unwrap();
    assert_eq!(names(confirmations(&e, &who("co:eve"), &a).await), both);
    assert_eq!(
        names(confirmations(&e, &who("co:frank"), &a).await),
        ["alice"]
    );

    // Moved to a team: only its members see bob.
    let infra_bob = ScopeSet {
        company: true,
        ..ScopeSet::new("bob").with_team("infra")
    };
    set_visibility(&e, &infra_bob, &b, "team:infra").await;
    let infra_carol = ScopeSet {
        company: true,
        ..ScopeSet::new("carol").with_team("infra")
    };
    assert_eq!(names(confirmations(&e, &infra_carol, &a).await), both);
    assert_eq!(
        names(confirmations(&e, &who("co:frank"), &a).await),
        ["alice"]
    );
    // The console's confirmation count follows the same rule.
    assert_eq!(confirmations(&e, &who("co:frank"), &a).await.unwrap().0, 1);
}

#[tokio::test]
async fn confirmation_reads_count_against_the_scan_budget() {
    let e = engine_with(|c| c.engine.limits.max_scanned_keys = 3).await;
    let ids: Vec<Value> = (0..4)
        .map(|_| s(&bamboo_core::ObjectId::new().as_string()))
        .collect();
    let err = exec(
        &e,
        &admin(),
        "CALL memory.confirmations($ids) YIELD id RETURN id",
        &[("ids", Value::List(ids))],
    )
    .await
    .unwrap_err();
    assert!(err.to_string().to_lowercase().contains("limit"), "{err}");
}
