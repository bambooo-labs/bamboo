// SPDX-License-Identifier: Elastic-2.0
//! Attribution and the who-knows-what map: `memory.recall` yields each
//! fact's owner and write time, and `org.whoKnows` counts, per subject, the
//! memories each person and team holds, over what the caller can see only.

use bamboo_core::config::BambooConfig;
use bamboo_core::error::{BambooError, Result};
use bamboo_core::model::Value;
use bamboo_core::{Role, ScopeSet};
use bamboo_engine::writer::WriterIdentity;
use bamboo_engine::{Engine, QueryRequest, QueryResponse};
use serde_json::json;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

async fn engine() -> Engine {
    engine_with(|_| {}).await
}

async fn engine_with(f: impl FnOnce(&mut BambooConfig)) -> Engine {
    let mut cfg = BambooConfig::in_memory();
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

async fn run(
    e: &Engine,
    who: &ScopeSet,
    q: &str,
    params: &[(&str, Value)],
) -> Result<QueryResponse> {
    e.execute(
        who,
        QueryRequest {
            query: q.into(),
            params: params
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
            ..QueryRequest::default()
        },
    )
    .await
}

fn s(v: &str) -> Value {
    Value::String(v.into())
}

/// Write one fact about `subjects` as `who`, the way `/v1/remember` does.
async fn remember(e: &Engine, who: &ScopeSet, text: &str, vis: &str, subjects: &[&str]) {
    let mut q = String::new();
    let mut p = vec![("t", s(text)), ("v", s(vis))];
    let names: Vec<String> = (0..subjects.len()).map(|i| format!("a{i}")).collect();
    for n in &names {
        q.push_str(&format!(
            "MERGE ({n}:Entity {{name: ${n}}}) ON CREATE SET {n}.visibility = $v "
        ));
    }
    q.push_str("CREATE (f:Fact {text: $t, visibility: $v})");
    for n in &names {
        q.push_str(&format!(", (f)-[:ABOUT]->({n})"));
    }
    q.push_str(" RETURN id(f)");
    for (n, sub) in names.iter().zip(subjects) {
        p.push((n.as_str(), s(sub)));
    }
    run(e, who, &q, &p).await.unwrap();
}

fn ana() -> ScopeSet {
    ScopeSet::new("ana").with_team("ops").with_company()
}
fn ben() -> ScopeSet {
    ScopeSet::new("ben").with_company()
}
fn cara() -> ScopeSet {
    ScopeSet::new("cara").with_team("ops").with_company()
}

/// ana, ben and cara write; see the module docs for who can see what.
async fn seeded() -> Engine {
    let e = engine().await;
    remember(
        &e,
        &ana(),
        "vault rotates keys nightly",
        "company",
        &["vault", "checkout-api"],
    )
    .await;
    remember(
        &e,
        &ben(),
        "vault tokens last one hour",
        "company",
        &["vault"],
    )
    .await;
    remember(
        &e,
        &ana(),
        "vault unseal keys sit with ops",
        "team:ops",
        &["vault"],
    )
    .await;
    remember(
        &e,
        &cara(),
        "checkout-api pages ops on 504s",
        "team:ops",
        &["checkout-api"],
    )
    .await;
    remember(
        &e,
        &ana(),
        "vault root token is in my drawer",
        "private",
        &["vault"],
    )
    .await;
    remember(
        &e,
        &ana(),
        "payroll runs on the 25th",
        "private",
        &["payroll"],
    )
    .await;
    e
}

/// `(subject, kind, holder, facts)` rows of `org.whoKnows(opts)`.
async fn who_knows(
    e: &Engine,
    who: &ScopeSet,
    opts: &str,
    p: &[(&str, Value)],
) -> Result<Vec<(String, String, String, i64)>> {
    let r = run(
        e,
        who,
        &format!("CALL org.whoKnows({opts}) YIELD subject, kind, holder, facts, latest RETURN subject, kind, holder, facts, latest"),
        p,
    )
    .await?;
    let mut out: Vec<_> = r
        .rows
        .iter()
        .map(|row| {
            assert!(row[4].as_str().is_some_and(|t| t.ends_with('Z')), "{row:?}");
            (
                row[0].as_str().unwrap().to_string(),
                row[1].as_str().unwrap().to_string(),
                row[2].as_str().unwrap().to_string(),
                row[3].as_i64().unwrap(),
            )
        })
        .collect();
    out.sort();
    Ok(out)
}

fn rows(list: &[(&str, &str, &str, i64)]) -> Vec<(String, String, String, i64)> {
    let mut v: Vec<_> = list
        .iter()
        .map(|(a, b, c, d)| (a.to_string(), b.to_string(), c.to_string(), *d))
        .collect();
    v.sort();
    v
}

#[tokio::test]
async fn who_knows_counts_only_what_the_caller_can_see() {
    let e = seeded().await;
    // ben sees the two company facts and nothing of ana's private or team
    // memories: no `payroll` row, and ana counts once for vault.
    assert_eq!(
        who_knows(&e, &ben(), "", &[]).await.unwrap(),
        rows(&[
            ("checkout-api", "person", "ana", 1),
            ("vault", "person", "ana", 1),
            ("vault", "person", "ben", 1),
        ])
    );
    // cara also sees what was shared with ops.
    assert_eq!(
        who_knows(&e, &cara(), "", &[]).await.unwrap(),
        rows(&[
            ("checkout-api", "person", "ana", 1),
            ("checkout-api", "person", "cara", 1),
            ("checkout-api", "team", "ops", 1),
            ("vault", "person", "ana", 2),
            ("vault", "person", "ben", 1),
            ("vault", "team", "ops", 1),
        ])
    );
    // ana sees her own private memories too.
    assert_eq!(
        who_knows(&e, &ana(), "", &[]).await.unwrap(),
        rows(&[
            ("checkout-api", "person", "ana", 1),
            ("checkout-api", "person", "cara", 1),
            ("checkout-api", "team", "ops", 1),
            ("payroll", "person", "ana", 1),
            ("vault", "person", "ana", 3),
            ("vault", "person", "ben", 1),
            ("vault", "team", "ops", 1),
        ])
    );
    // An administrator sees everything, like any other read.
    let all = who_knows(&e, &ScopeSet::admin("root"), "", &[])
        .await
        .unwrap();
    assert_eq!(all, who_knows(&e, &ana(), "", &[]).await.unwrap());
}

#[tokio::test]
async fn who_knows_filters_and_limits() {
    let e = seeded().await;
    let m = |pairs: &[(&str, Value)]| {
        Value::Map(
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect::<BTreeMap<_, _>>(),
        )
    };
    let by_subject = who_knows(&e, &ana(), "$o", &[("o", m(&[("match", s("VAU"))]))])
        .await
        .unwrap();
    assert!(by_subject.iter().all(|r| r.0 == "vault") && by_subject.len() == 3);
    // `subject` is the exact name, found through the name index.
    let exact = who_knows(&e, &ana(), "$o", &[("o", m(&[("subject", s("vault"))]))])
        .await
        .unwrap();
    assert_eq!(exact, by_subject);
    assert!(
        who_knows(&e, &ana(), "$o", &[("o", m(&[("subject", s("VAU"))]))])
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        who_knows(&e, &ana(), "$o", &[("o", m(&[("team", s("ops"))]))])
            .await
            .unwrap(),
        rows(&[
            ("checkout-api", "person", "cara", 1),
            ("checkout-api", "team", "ops", 1),
            ("vault", "person", "ana", 1),
            ("vault", "team", "ops", 1),
        ])
    );
    // ben cannot reach the ops team's memories by naming the team.
    assert!(
        who_knows(&e, &ben(), "$o", &[("o", m(&[("team", s("ops"))]))])
            .await
            .unwrap()
            .is_empty()
    );
    // Nor ana's private subject by naming it.
    assert!(
        who_knows(&e, &ben(), "$o", &[("o", m(&[("subject", s("payroll"))]))])
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        who_knows(&e, &ana(), "$o", &[("o", m(&[("person", s("ben"))]))])
            .await
            .unwrap(),
        rows(&[("vault", "person", "ben", 1)])
    );
    // Rows come most facts first; `limit` keeps the top ones.
    let top = run(
        &e,
        &ana(),
        "CALL org.whoKnows({limit: 1}) YIELD subject, holder, facts RETURN subject, holder, facts",
        &[],
    )
    .await
    .unwrap();
    assert_eq!(top.rows, vec![vec![json!("vault"), json!("ana"), json!(3)]]);
    for bad in ["{limit: 0}", "{limit: 5000}", "{colour: 'red'}", "'vault'"] {
        let r = run(
            &e,
            &ana(),
            &format!("CALL org.whoKnows({bad}) YIELD subject RETURN subject"),
            &[],
        )
        .await;
        assert!(
            matches!(r, Err(BambooError::InvalidArgument(_))),
            "{bad}: {r:?}"
        );
    }
}

#[tokio::test]
async fn who_knows_skips_closed_memories() {
    let e = seeded().await;
    // ben's vault fact is replaced: it no longer counts as current knowledge.
    let old = run(
        &e,
        &ben(),
        "MATCH (f:Fact) WHERE f.owner = 'ben' RETURN id(f)",
        &[],
    )
    .await
    .unwrap();
    let old = old.rows[0][0].as_str().unwrap().to_string();
    run(
        &e,
        &ben(),
        "CREATE (f:Fact {text: 'vault tokens last two hours', visibility: 'company'}) WITH f CALL memory.invalidate($old, f) YIELD edge RETURN id(f)",
        &[("old", s(&old))],
    )
    .await
    .unwrap();
    assert_eq!(
        who_knows(&e, &ben(), "", &[]).await.unwrap(),
        rows(&[
            ("checkout-api", "person", "ana", 1),
            ("vault", "person", "ana", 1),
        ])
    );
}

#[tokio::test]
async fn who_knows_follows_roles() {
    let e = seeded().await;
    let mut ro = ScopeSet::new("rex").with_company();
    Role::ReadOnly.apply(&mut ro);
    assert_eq!(
        who_knows(&e, &ro, "", &[]).await.unwrap(),
        who_knows(&e, &ben(), "", &[]).await.unwrap(),
        "read-only callers see what their scopes allow"
    );
    let mut member = ScopeSet::new("mo").with_company();
    Role::Member.apply(&mut member);
    assert_eq!(
        who_knows(&e, &member, "", &[]).await.unwrap(),
        who_knows(&e, &ben(), "", &[]).await.unwrap(),
    );
    let mut auditor = ScopeSet::new("aud").with_company();
    Role::Auditor.apply(&mut auditor);
    let r = who_knows(&e, &auditor, "", &[]).await;
    assert!(matches!(r, Err(BambooError::Forbidden(_))), "{r:?}");
    // As for every other memory read.
    let r = run(
        &e,
        &auditor,
        "CALL memory.recall('vault') YIELD id RETURN id",
        &[],
    )
    .await;
    assert!(matches!(r, Err(BambooError::Forbidden(_))), "{r:?}");
}

#[tokio::test]
async fn recall_names_the_owner_and_time() {
    let e = seeded().await;
    let q = "CALL memory.recall('vault keys token', null, {}) YIELD text, owner, created_at, valid_from RETURN text, owner, created_at, valid_from";
    let r = run(&e, &ben(), q, &[]).await.unwrap();
    let got: Vec<(&str, &str)> = r
        .rows
        .iter()
        .map(|row| (row[0].as_str().unwrap(), row[1].as_str().unwrap()))
        .collect();
    assert!(
        got.contains(&("vault rotates keys nightly", "ana")),
        "{got:?}"
    );
    assert!(
        got.contains(&("vault tokens last one hour", "ben")),
        "{got:?}"
    );
    // ana's private and team memories never reach ben.
    assert!(
        got.iter()
            .all(|(t, _)| !t.contains("drawer") && !t.contains("unseal")),
        "{got:?}"
    );
    for row in &r.rows {
        let created = row[2].as_str().unwrap();
        let from = row[3].as_str().unwrap();
        assert!(created.ends_with('Z') && from.ends_with('Z'), "{row:?}");
        assert_eq!(created.get(..10), from.get(..10));
    }
    // ana gets her own private fact, attributed to her.
    let r = run(&e, &ana(), q, &[]).await.unwrap();
    assert!(r
        .rows
        .iter()
        .any(|row| row[0] == json!("vault root token is in my drawer") && row[1] == json!("ana")));
    // Existing columns are unchanged and still come first in the signature.
    let cols = bamboo_cypher::planner::Procedure::Recall.columns();
    assert_eq!(&cols[..4], &["fact", "id", "text", "score"]);
    assert_eq!(
        &cols[cols.len() - 6..],
        &[
            "owner",
            "created_at",
            "updated_by",
            "updated_at",
            "confirmations",
            "contributors"
        ]
    );
}

async fn id_of(e: &Engine, who: &ScopeSet, text: &str) -> String {
    let r = run(
        e,
        who,
        "MATCH (f:Fact) WHERE f.text = $t RETURN id(f)",
        &[("t", s(text))],
    )
    .await
    .unwrap();
    r.rows[0][0].as_str().unwrap().to_string()
}

#[tokio::test]
async fn who_knows_hides_restricted_and_follows_shares() {
    let e = seeded().await;
    // ana restricts her company fact: nobody finds it any more, not even an
    // administrator, so it leaves every count.
    let id = id_of(&e, &ana(), "vault rotates keys nightly").await;
    run(
        &e,
        &ana(),
        "CALL memory.restrict($id) YIELD changed RETURN changed",
        &[("id", s(&id))],
    )
    .await
    .unwrap();
    assert_eq!(
        who_knows(&e, &ben(), "", &[]).await.unwrap(),
        rows(&[("vault", "person", "ben", 1)])
    );
    let admin = who_knows(&e, &ScopeSet::admin("root"), "", &[])
        .await
        .unwrap();
    assert!(
        !admin.iter().any(|r| r.0 == "checkout-api" && r.2 == "ana"),
        "{admin:?}"
    );

    // A private memory shared with ben counts for ben once the share exists,
    // and still not for cara.
    let secret = id_of(&e, &ana(), "payroll runs on the 25th").await;
    run(
        &e,
        &ana(),
        "CALL memory.share($id, 'ben') YIELD changed RETURN changed",
        &[("id", s(&secret))],
    )
    .await
    .unwrap();
    // The private `payroll` subject itself stays hidden from ben, so the
    // shared memory is not attributed to a subject he cannot see.
    assert!(!who_knows(&e, &ben(), "", &[])
        .await
        .unwrap()
        .iter()
        .any(|r| r.0 == "payroll"));
    assert!(!who_knows(&e, &cara(), "", &[])
        .await
        .unwrap()
        .iter()
        .any(|r| r.0 == "payroll"));
}

#[tokio::test]
async fn shared_memory_about_a_visible_subject_counts_only_for_the_reader() {
    let e = seeded().await;
    // ana's private vault fact is linked to the company `vault` subject.
    let id = id_of(&e, &ana(), "vault root token is in my drawer").await;
    run(
        &e,
        &ana(),
        "CALL memory.share($id, 'ben') YIELD changed RETURN changed",
        &[("id", s(&id))],
    )
    .await
    .unwrap();
    // Shares are read by the engine for every statement.
    let got = who_knows(&e, &ben(), "", &[]).await.unwrap();
    assert!(
        got.contains(&("vault".into(), "person".into(), "ana".into(), 2)),
        "{got:?}"
    );
    // cara (who shares ops with ana) still counts ana's vault facts as 2:
    // the company and the ops one, never the private one shared with ben.
    let got = who_knows(&e, &cara(), "", &[]).await.unwrap();
    assert!(
        got.contains(&("vault".into(), "person".into(), "ana".into(), 2)),
        "{got:?}"
    );
}

#[tokio::test]
async fn recall_names_who_confirmed_and_hides_the_rest() {
    let e = seeded().await;
    let id = id_of(&e, &ana(), "vault rotates keys nightly").await;
    run(
        &e,
        &cara(),
        "CALL memory.confirm($id) YIELD confirmations RETURN confirmations",
        &[("id", s(&id))],
    )
    .await
    .unwrap();
    let q = "CALL memory.recall('vault rotates keys', null, {}) YIELD id, owner, updated_by, updated_at, confirmations, contributors RETURN id, owner, updated_by, updated_at, confirmations, contributors";
    let r = run(&e, &ben(), q, &[]).await.unwrap();
    let row = r.rows.iter().find(|row| row[0] == json!(id)).unwrap();
    assert_eq!(row[1], json!("ana"));
    assert_eq!(row[2], json!("ana"));
    assert!(row[3].as_str().unwrap().ends_with('Z'));
    assert_eq!(row[4], json!(2));
    assert_eq!(row[5], json!(["ana", "cara"]));
    // Restricted: recall no longer returns it at all, so no attribution leaks.
    run(
        &e,
        &ana(),
        "CALL memory.restrict($id) YIELD changed RETURN changed",
        &[("id", s(&id))],
    )
    .await
    .unwrap();
    let r = run(&e, &ben(), q, &[]).await.unwrap();
    assert!(r.rows.iter().all(|row| row[0] != json!(id)));
}

fn kv(e: &Engine) -> Arc<slatedb::Db> {
    e.handle("part-01").unwrap().writer.clone().unwrap().db()
}

#[tokio::test]
async fn caps_read_newest_first_and_say_so() {
    use bamboo_core::model::TemporalFilter;
    use bamboo_engine::whoknows::{who_knows as wk, Caps, WhoKnowsOptions};
    let e = seeded().await;
    // Many older subjects nobody can see: a subject created after them is
    // still found by name, and newest first.
    for i in 0..40 {
        remember(
            &e,
            &ben(),
            &format!("note {i}"),
            "private",
            &[&format!("old-{i}")],
        )
        .await;
    }
    remember(
        &e,
        &ana(),
        "kafka lag alert at 5 minutes",
        "company",
        &["kafka"],
    )
    .await;
    let db = kv(&e);
    let opts = |caps: Caps| WhoKnowsOptions {
        caps,
        ..WhoKnowsOptions::default()
    };
    let all = wk(
        &*db,
        &cara(),
        TemporalFilter::Current,
        &opts(Caps::default()),
    )
    .await
    .unwrap();
    assert!(!all.truncated);
    // Hidden subjects do not use up the subject cap, and the newest comes first.
    let one = wk(
        &*db,
        &cara(),
        TemporalFilter::Current,
        &opts(Caps {
            subjects: 1,
            ..Caps::default()
        }),
    )
    .await
    .unwrap();
    assert!(one.truncated);
    assert_eq!(one.rows.len(), 1);
    assert_eq!(one.rows[0].subject, "kafka");
    // Listing only the newest ids still finds the newest subject.
    let ids = wk(
        &*db,
        &cara(),
        TemporalFilter::Current,
        &opts(Caps {
            ids: 1,
            ..Caps::default()
        }),
    )
    .await
    .unwrap();
    // Dropping older ids is not reported: they include hidden subjects.
    assert!(!ids.truncated);
    assert_eq!(ids.rows[0].subject, "kafka");
    // Link caps are reported too.
    for caps in [
        Caps {
            links_per_subject: 1,
            ..Caps::default()
        },
        Caps {
            links: 1,
            ..Caps::default()
        },
    ] {
        assert!(
            wk(&*db, &ana(), TemporalFilter::Current, &opts(caps))
                .await
                .unwrap()
                .truncated
        );
    }
    // By name, through the index, whatever the id caps.
    let named = wk(
        &*db,
        &cara(),
        TemporalFilter::Current,
        &WhoKnowsOptions {
            subject: Some("kafka".into()),
            caps: Caps {
                ids: 1,
                subjects: 1,
                ..Caps::default()
            },
            ..WhoKnowsOptions::default()
        },
    )
    .await
    .unwrap();
    assert_eq!((named.rows.len(), named.truncated), (1, false));
    // The flag is a column on every row.
    let r = run(
        &e,
        &cara(),
        "CALL org.whoKnows() YIELD subject, truncated RETURN DISTINCT truncated",
        &[],
    )
    .await
    .unwrap();
    assert_eq!(r.rows, vec![vec![json!(false)]]);
}

#[tokio::test]
async fn who_knows_counts_against_the_scan_budget() {
    let e = engine_with(|c| c.engine.limits.max_scanned_keys = 20).await;
    for i in 0..10 {
        remember(
            &e,
            &ana(),
            &format!("fact {i}"),
            "company",
            &[&format!("s{i}")],
        )
        .await;
    }
    let r = run(
        &e,
        &ana(),
        "CALL org.whoKnows() YIELD subject RETURN subject",
        &[],
    )
    .await;
    assert!(matches!(r, Err(BambooError::ResourceLimit(_))), "{r:?}");
}

#[tokio::test]
async fn hidden_memories_never_make_the_map_partial() {
    use bamboo_core::model::TemporalFilter;
    use bamboo_engine::whoknows::{who_knows as wk, Caps, WhoKnowsOptions};
    let e = engine().await;
    // One company memory about payroll that ben can see, many he cannot
    // (ana's private ones, linked to the same subject), and newer subjects
    // he cannot see either.
    remember(
        &e,
        &ana(),
        "payroll runs on the 25th",
        "company",
        &["payroll"],
    )
    .await;
    for i in 0..30 {
        remember(
            &e,
            &ana(),
            &format!("payroll note {i}"),
            "private",
            &["payroll"],
        )
        .await;
    }
    for i in 0..10 {
        remember(
            &e,
            &ana(),
            &format!("secret {i}"),
            "private",
            &[&format!("hidden-{i}")],
        )
        .await;
    }
    let db = kv(&e);
    for caps in [
        Caps {
            links_per_subject: 2,
            links: 2,
            ..Caps::default()
        },
        Caps {
            subjects: 1,
            ids: 2,
            reads_per_subject: 5,
            ..Caps::default()
        },
    ] {
        let r = wk(
            &*db,
            &ben(),
            TemporalFilter::Current,
            &WhoKnowsOptions {
                caps,
                ..WhoKnowsOptions::default()
            },
        )
        .await
        .unwrap();
        assert!(!r.truncated, "{caps:?}");
    }
    // The real map for ben: one memory, not partial.
    let r = wk(
        &*db,
        &ben(),
        TemporalFilter::Current,
        &WhoKnowsOptions {
            caps: Caps {
                links_per_subject: 2,
                links: 2,
                ..Caps::default()
            },
            ..WhoKnowsOptions::default()
        },
    )
    .await
    .unwrap();
    assert_eq!((r.rows.len(), r.rows[0].facts, r.truncated), (1, 1, false));
    // ana, who can see all 31, is told her map is partial.
    let r = wk(
        &*db,
        &ana(),
        TemporalFilter::Current,
        &WhoKnowsOptions {
            subject: Some("payroll".into()),
            caps: Caps {
                links_per_subject: 2,
                ..Caps::default()
            },
            ..WhoKnowsOptions::default()
        },
    )
    .await
    .unwrap();
    assert_eq!((r.rows[0].facts, r.truncated), (2, true));
}
