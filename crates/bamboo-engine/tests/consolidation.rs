// SPDX-License-Identifier: Elastic-2.0
//! Consolidation (`memory.consolidate`): duplicates are superseded or
//! linked `SAME_AS`, contradictions are flagged, nothing is deleted, no id
//! changes, only memories in the same scope are compared, and a dry run
//! lists exactly what a real run changes. Merge precision is measured on a
//! labelled set of pairs.

use bamboo_core::config::BambooConfig;
use bamboo_core::error::{BambooError, Result};
use bamboo_core::keys::{P_EDGE, P_VECTOR, P_VERTEX};
use bamboo_core::model::Value;
use bamboo_core::ScopeSet;
use bamboo_engine::kv::KvRead;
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

async fn engine(enabled: bool) -> Engine {
    let mut cfg = BambooConfig::in_memory();
    cfg.engine.default_vec_dims = DIMS;
    cfg.engine.consolidation.enabled = enabled;
    cfg.engine.consolidation.interval_secs = 1;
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

/// (action, kept, other) for each change.
async fn consolidate(e: &Engine, opts: &str) -> Result<Vec<(String, String, String)>> {
    let r = exec(
        e,
        &admin(),
        &format!(
            "CALL memory.consolidate({opts}) YIELD action, kept, other, similarity, reason \
             RETURN action, kept, other"
        ),
        &[],
    )
    .await?;
    Ok(r.rows
        .iter()
        .map(|row| {
            (
                row[0].as_str().unwrap().to_string(),
                row[1].as_str().unwrap().to_string(),
                row[2].as_str().unwrap().to_string(),
            )
        })
        .collect())
}

/// Every stored key under `prefix`, with its value.
async fn dump(e: &Engine, prefix: &[u8]) -> BTreeMap<Vec<u8>, Vec<u8>> {
    let p = e.partitions()[0].clone();
    let db = e.handle(&p).unwrap().writer.clone().unwrap().db();
    db.scan_prefix(prefix, usize::MAX)
        .await
        .unwrap()
        .into_iter()
        .map(|(k, v)| (k.to_vec(), v.to_vec()))
        .collect()
}

#[tokio::test]
async fn a_dry_run_lists_what_a_real_run_changes_and_nothing_is_lost() {
    let e = engine(true).await;
    let old = fact(&e, "alice", "Deploys go out on Tuesdays.", "private").await;
    let new = fact(&e, "alice", "deploys go out on tuesdays", "private").await;
    let a = fact(
        &e,
        "alice",
        "The staging database is on port 5432",
        "private",
    )
    .await;
    let b = fact(
        &e,
        "alice",
        "The staging database is on port 5433",
        "private",
    )
    .await;
    let c = fact(
        &e,
        "alice",
        "The team prefers dark mode in the editor",
        "private",
    )
    .await;
    let d = fact(
        &e,
        "alice",
        "The team prefers dark mode in their editor",
        "private",
    )
    .await;
    fact(
        &e,
        "alice",
        "Invoices are paid by the finance team",
        "private",
    )
    .await;

    let vertices = dump(&e, P_VERTEX).await;
    let vectors = dump(&e, P_VECTOR).await;
    // A one-word change leaves these bag-of-words vectors about 0.86 alike.
    let dry = consolidate(&e, "{dry_run: true, similarity: 0.8}")
        .await
        .unwrap();
    let mut want = vec![
        ("conflict".to_string(), b.clone(), a.clone()),
        ("same_as".to_string(), d.clone(), c.clone()),
        ("supersede".to_string(), new.clone(), old.clone()),
    ];
    let mut got = dry.clone();
    got.sort();
    want.sort();
    assert_eq!(got, want);
    // The dry run wrote nothing.
    assert_eq!(dump(&e, P_VERTEX).await, vertices);
    assert!(dump(&e, P_EDGE).await.is_empty());

    let real = consolidate(&e, "{similarity: 0.8}").await.unwrap();
    assert_eq!(real, dry, "a real run makes the changes the dry run listed");
    // Nothing deleted, no id changed, vectors untouched; only the
    // superseded fact's record changed (it gained valid_to).
    let after = dump(&e, P_VERTEX).await;
    assert_eq!(
        after.keys().collect::<Vec<_>>(),
        vertices.keys().collect::<Vec<_>>()
    );
    let changed = after
        .iter()
        .filter(|(k, v)| vertices.get(*k) != Some(*v))
        .count();
    assert_eq!(changed, 1);
    assert_eq!(dump(&e, P_VECTOR).await, vectors);

    let rels = exec(
        &e,
        &admin(),
        "MATCH (x)-[r]->(y) RETURN type(r), x.id, y.id ORDER BY type(r)",
        &[],
    )
    .await
    .unwrap();
    let rels: Vec<(String, String, String)> = rels
        .rows
        .iter()
        .map(|r| {
            (
                r[0].as_str().unwrap().into(),
                r[1].as_str().unwrap().into(),
                r[2].as_str().unwrap().into(),
            )
        })
        .collect();
    assert_eq!(
        rels,
        vec![
            ("CONFLICTS_WITH".into(), b.clone(), a.clone()),
            ("SAME_AS".into(), d.clone(), c.clone()),
            ("SUPERSEDES".into(), new.clone(), old.clone()),
        ]
    );
    // The contradiction is not resolved: both facts are still current.
    let current = exec(
        &e,
        &who("alice"),
        "MATCH (f:Fact) WHERE f.valid_to IS NULL RETURN count(f)",
        &[],
    )
    .await
    .unwrap();
    assert_eq!(current.rows[0][0], serde_json::json!(6));
    // The superseded fact is history, still stored.
    let gone = exec(
        &e,
        &who("alice"),
        "MATCH (f:Fact {id: $id}) RETURN f.valid_to IS NULL",
        &[("id", Value::String(old.clone()))],
    )
    .await
    .unwrap();
    assert_eq!(gone.rows[0][0], serde_json::json!(false));

    // Linked pairs are not proposed again.
    assert!(consolidate(&e, "{dry_run: true, similarity: 0.8}")
        .await
        .unwrap()
        .is_empty());
    e.close().await.unwrap();
}

#[tokio::test]
async fn only_memories_in_the_same_scope_are_compared() {
    let e = engine(true).await;
    let text = "The quarterly report is due on Friday";
    fact(&e, "alice", text, "private").await;
    fact(&e, "bob", text, "private").await;
    fact(&e, "co:alice", text, "company").await;
    fact(&e, "infra:alice", text, "team:infra").await;
    assert!(consolidate(&e, "{dry_run: true}").await.unwrap().is_empty());
    // Two company facts by different people are in the same scope.
    fact(&e, "co:bob", text, "company").await;
    let c = consolidate(&e, "{dry_run: true}").await.unwrap();
    assert_eq!(c.len(), 1);
    assert_eq!(c[0].0, "supersede");
    e.close().await.unwrap();
}

#[tokio::test]
async fn nearer_facts_in_other_scopes_do_not_use_up_the_neighbours() {
    let e = engine(true).await;
    fact(
        &e,
        "alice",
        "The quarterly report is due on Friday morning",
        "private",
    )
    .await;
    // Closer copies that alice's facts must never be compared with.
    let text = "The quarterly report is due on Friday";
    fact(&e, "bob", text, "private").await;
    fact(&e, "carol", text, "private").await;
    fact(&e, "infra:dave", text, "team:infra").await;
    fact(&e, "alice", text, "private").await;
    let c = consolidate(&e, "{dry_run: true, neighbours: 1}")
        .await
        .unwrap();
    assert_eq!(c.len(), 1, "{c:?}");
    assert_eq!(c[0].0, "same_as");
    e.close().await.unwrap();
}

#[tokio::test]
async fn off_by_default_admins_only_and_options_are_checked() {
    let e = engine(false).await;
    fact(&e, "alice", "Backups run on Sundays", "private").await;
    fact(&e, "alice", "backups run on sundays!", "private").await;
    let err = consolidate(&e, "{}").await.unwrap_err();
    assert!(
        matches!(&err, BambooError::Config(m) if m.contains("dry_run")),
        "{err}"
    );
    assert_eq!(consolidate(&e, "{dry_run: true}").await.unwrap().len(), 1);
    assert!(e.consolidate(None, false).await.is_err());
    assert_eq!(e.consolidate(None, true).await.unwrap()[0].1.len(), 1);
    assert!(matches!(
        exec(
            &e,
            &who("alice"),
            "CALL memory.consolidate({dry_run: true})",
            &[]
        )
        .await,
        Err(BambooError::Forbidden(_))
    ));
    for bad in [
        "{bogus: 1}",
        "{dry_run: 'yes'}",
        "{similarity: 2.0}",
        "{batch: 0}",
        "{since: 'never'}",
        "'x'",
    ] {
        assert!(consolidate(&e, bad).await.is_err(), "{bad}");
    }
    // A high threshold, a tiny batch or a future `since` finds nothing.
    assert_eq!(
        consolidate(&e, "{dry_run: true, similarity: 1, neighbours: 3}")
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(
        consolidate(&e, "{dry_run: true, since: '2999-01-01T00:00:00Z'}")
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        consolidate(&e, "{dry_run: true, batch: 1}")
            .await
            .unwrap()
            .len(),
        1
    );
    e.close().await.unwrap();
}

#[tokio::test]
async fn recall_returns_one_of_two_same_as_memories() {
    let e = engine(true).await;
    let c = fact(
        &e,
        "alice",
        "The team prefers dark mode in the editor",
        "private",
    )
    .await;
    let d = fact(
        &e,
        "alice",
        "The team prefers dark mode in their editor",
        "private",
    )
    .await;
    let recall = |e: &Engine| {
        let e = e.clone();
        async move {
            let q = Value::List(
                embed("team dark mode editor")
                    .into_iter()
                    .map(|x| Value::Float(f64::from(x)))
                    .collect(),
            );
            exec(
                &e,
                &who("alice"),
                "CALL memory.recall('dark mode editor', $q) YIELD id RETURN id",
                &[("q", q)],
            )
            .await
            .unwrap()
            .rows
            .len()
        }
    };
    assert_eq!(recall(&e).await, 2);
    consolidate(&e, "{}").await.unwrap();
    assert_eq!(recall(&e).await, 1);
    // Both are still there for direct queries.
    let both = exec(
        &e,
        &who("alice"),
        "MATCH (f:Fact) WHERE f.id IN [$c, $d] RETURN count(f)",
        &[("c", Value::String(c)), ("d", Value::String(d))],
    )
    .await
    .unwrap();
    assert_eq!(both.rows[0][0], serde_json::json!(2));
    e.close().await.unwrap();
}

#[tokio::test]
async fn the_background_job_consolidates_new_memories() {
    let e = Arc::new(engine(true).await);
    fact(&e, "alice", "Backups run on Sundays", "private").await;
    fact(&e, "alice", "backups run on sundays!", "private").await;
    let job = e.spawn_consolidation().expect("enabled with a writer");
    let mut done = false;
    for _ in 0..60 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if !dump(&e, P_EDGE).await.is_empty() {
            done = true;
            break;
        }
    }
    job.abort();
    assert!(done, "the job made no change");
    e.close().await.unwrap();
}

#[tokio::test]
async fn the_vector_index_supplies_the_same_neighbours() {
    let e = engine(true).await;
    for i in 0..30 {
        fact(
            &e,
            "alice",
            &format!("Service {i} is owned by team {i}"),
            "private",
        )
        .await;
    }
    fact(&e, "alice", "Backups run on Sundays", "private").await;
    fact(&e, "alice", "backups run on sundays!", "private").await;
    fact(&e, "alice", "The CI timeout is 30 minutes", "private").await;
    fact(&e, "alice", "The CI timeout is 45 minutes", "private").await;
    let exact = consolidate(&e, "{dry_run: true, similarity: 0.8}")
        .await
        .unwrap();
    let r = e.maintain_vector_index(true).await.unwrap();
    assert_eq!(r[0].action, "built");
    let indexed = consolidate(&e, "{dry_run: true, similarity: 0.8}")
        .await
        .unwrap();
    assert_eq!(indexed, exact);
    assert!(exact.iter().any(|c| c.0 == "supersede"));
    assert!(exact.iter().any(|c| c.0 == "conflict"));
    e.close().await.unwrap();
}

/// Labelled pairs: `dup` should be merged (superseded or `SAME_AS`),
/// `conflict` flagged, `different` left alone (a flag is a false alarm,
/// a merge an error).
const LABELLED: &[(&str, &str, &str)] = &[
    (
        "dup",
        "Deploys go out on Tuesdays.",
        "deploys go out on tuesdays",
    ),
    (
        "dup",
        "The staging cluster runs Postgres 16",
        "The staging cluster runs Postgres 16.",
    ),
    (
        "dup",
        "Alice is the on-call engineer this week",
        "Alice is the on-call engineer this week!",
    ),
    (
        "dup",
        "Our standup is at 9:30 every morning",
        "our standup is at 9:30 every morning",
    ),
    (
        "dup",
        "The team prefers dark mode in the editor",
        "The team prefers dark mode in their editor",
    ),
    (
        "dup",
        "Customer invoices are sent on the first day of the month",
        "Customer invoices are sent on the first day of each month",
    ),
    (
        "dup",
        "The API gateway applies rate limiting per token",
        "The API gateway applies rate limiting per access token",
    ),
    (
        "dup",
        "Bob owns the billing service",
        "Bob owns the billing service now",
    ),
    (
        "dup",
        "Release notes live in the docs folder",
        "The release notes live in the docs folder",
    ),
    (
        "dup",
        "Maria speaks Spanish and Portuguese",
        "Maria speaks Portuguese and Spanish",
    ),
    (
        "dup",
        "The office wifi password rotates monthly",
        "The office wifi password rotates every month",
    ),
    (
        "dup",
        "Tests must pass before merging",
        "Tests must pass before merging.",
    ),
    (
        "conflict",
        "The production database is on port 5432",
        "The production database is on port 5433",
    ),
    ("conflict", "Erin likes coffee", "Erin doesn't like coffee"),
    (
        "conflict",
        "Backups run on Sundays",
        "Backups run on Saturdays",
    ),
    ("conflict", "Rent is 1200 a month", "Rent is 1350 a month"),
    ("conflict", "Frank lives in Paris", "Frank lives in Berlin"),
    (
        "conflict",
        "The launch is scheduled for March 3",
        "The launch is scheduled for March 10",
    ),
    (
        "conflict",
        "Gina is allergic to peanuts",
        "Gina is not allergic to peanuts",
    ),
    (
        "conflict",
        "The CI timeout is 30 minutes",
        "The CI timeout is 45 minutes",
    ),
    (
        "conflict",
        "Our main region is eu-west-1",
        "Our main region is us-east-1",
    ),
    (
        "conflict",
        "Announcements go out by email",
        "Announcements go out by chat",
    ),
    ("different", "Hank likes tea", "Ivan likes tea"),
    (
        "different",
        "Judy manages the frontend team",
        "Karl manages the frontend team",
    ),
    ("different", "The cache holds 10 GB", "The disk holds 10 GB"),
    (
        "different",
        "Invoices go to finance",
        "Complaints go to support",
    ),
    (
        "different",
        "Dan owns the search service",
        "Dan owns the payments service",
    ),
    ("different", "Lena speaks Spanish", "Lena speaks French"),
];

#[tokio::test]
async fn merge_precision_on_a_labelled_set() {
    let e = engine(true).await;
    let mut pair_of: BTreeMap<String, usize> = BTreeMap::new();
    for (i, (_, a, b)) in LABELLED.iter().enumerate() {
        pair_of.insert(fact(&e, "alice", a, "private").await, i);
        pair_of.insert(fact(&e, "alice", b, "private").await, i);
    }
    // A low threshold sends every pair (and some unrelated ones) to the
    // word rules, which is the hard case for precision.
    let changes = consolidate(&e, "{dry_run: true, similarity: 0.5}")
        .await
        .unwrap();
    let label = |kept: &str, other: &str| match (pair_of.get(kept), pair_of.get(other)) {
        (Some(x), Some(y)) if x == y => LABELLED[*x].0,
        _ => "different",
    };
    let (mut merges, mut good_merges, mut flags, mut good_flags) = (0, 0, 0, 0);
    let mut dups_found = std::collections::BTreeSet::new();
    let mut conflicts_found = std::collections::BTreeSet::new();
    for (action, kept, other) in &changes {
        let l = label(kept, other);
        if action == "conflict" {
            flags += 1;
            if l == "conflict" {
                good_flags += 1;
                conflicts_found.insert(pair_of[kept]);
            }
        } else {
            merges += 1;
            if l == "dup" {
                good_merges += 1;
                dups_found.insert(pair_of[kept]);
            }
        }
    }
    let dups = LABELLED.iter().filter(|p| p.0 == "dup").count();
    let conflicts = LABELLED.iter().filter(|p| p.0 == "conflict").count();
    let precision = good_merges as f64 / merges.max(1) as f64;
    println!(
        "merges {good_merges}/{merges} correct (precision {precision:.2}); \
         duplicates found {}/{dups}; flags {good_flags}/{flags} correct; \
         contradictions flagged {}/{conflicts}",
        dups_found.len(),
        conflicts_found.len()
    );
    assert!(precision >= 0.95, "merge precision {precision:.2}");
    assert_eq!(merges, good_merges);
    assert!(dups_found.len() >= 10);
    assert!(conflicts_found.len() >= 8);
    e.close().await.unwrap();
}
