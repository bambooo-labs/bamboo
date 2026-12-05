// SPDX-License-Identifier: Elastic-2.0
//! Organisation membership (`MB/`, `org.*`): who may read a team's memories
//! is resolved through membership when a statement runs, so moving teams
//! changes what a person sees without rewriting any memory; a sub-team
//! reads its parent's memories and not the other way round; and the check
//! stays inside the planner's scans, for MATCH and for recall alike.

use bamboo_core::config::BambooConfig;
use bamboo_core::error::{BambooError, Result};
use bamboo_core::model::Value;
use bamboo_core::ScopeSet;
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

fn admin() -> ScopeSet {
    ScopeSet::admin("root")
}

async fn run(e: &Engine, who: &ScopeSet, q: &str, p: &[(&str, Value)]) -> Result<QueryResponse> {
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

fn s(v: &str) -> Value {
    Value::String(v.into())
}

async fn org(e: &Engine, q: &str, p: &[(&str, Value)]) -> QueryResponse {
    run(e, &admin(), q, p).await.unwrap()
}

async fn team(e: &Engine, name: &str, parent: Option<&str>) {
    org(
        e,
        "CALL org.setTeam($t, $p) YIELD team RETURN team",
        &[("t", s(name)), ("p", parent.map_or(Value::Null, s))],
    )
    .await;
}

async fn join(e: &Engine, who: &str, t: &str) -> bool {
    let r = org(
        e,
        "CALL org.addMember($w, $t) YIELD changed RETURN changed",
        &[("w", s(who)), ("t", s(t))],
    )
    .await;
    r.rows[0][0].as_bool().unwrap()
}

async fn leave(e: &Engine, who: &str, t: &str) -> bool {
    let r = org(
        e,
        "CALL org.removeMember($w, $t) YIELD changed RETURN changed",
        &[("w", s(who)), ("t", s(t))],
    )
    .await;
    r.rows[0][0].as_bool().unwrap()
}

/// A memory shared with `team`, written by its owner (a member).
async fn share(e: &Engine, owner: &str, t: &str, text: &str) {
    let who = ScopeSet::new(owner).with_team(t);
    run(
        e,
        &who,
        "CREATE (:Fact {text: $x, visibility: $v})",
        &[("x", s(text)), ("v", s(&format!("team:{t}")))],
    )
    .await
    .unwrap();
}

/// Texts `who` (a token with no teams) can see, sorted, by MATCH and by
/// recall.
async fn seen(e: &Engine, who: &str) -> Vec<String> {
    let me = ScopeSet::new(who);
    let r = run(e, &me, "MATCH (f:Fact) RETURN f.text AS t ORDER BY t", &[])
        .await
        .unwrap();
    let matched: Vec<String> = r
        .rows
        .iter()
        .map(|row| row[0].as_str().unwrap().to_string())
        .collect();
    let r = run(
        e,
        &me,
        "CALL memory.recall('notes', null, {}) YIELD text RETURN text",
        &[],
    )
    .await
    .unwrap();
    let mut recalled: Vec<String> = r
        .rows
        .iter()
        .map(|row| row[0].as_str().unwrap().to_string())
        .collect();
    recalled.sort();
    assert_eq!(matched, recalled, "MATCH and recall disagree for {who}");
    matched
}

#[tokio::test]
async fn moving_teams_changes_what_a_person_sees() {
    let e = engine().await;
    team(&e, "infra", None).await;
    team(&e, "data", None).await;
    share(&e, "ops", "infra", "infra notes: rotate the keys").await;
    share(&e, "ana", "data", "data notes: warehouse moved").await;

    assert!(seen(&e, "alice").await.is_empty());
    assert!(join(&e, "alice", "infra").await);
    assert!(!join(&e, "alice", "infra").await, "already a member");
    assert_eq!(
        seen(&e, "alice").await,
        vec!["infra notes: rotate the keys"]
    );

    // The move: no memory is rewritten, the next statement sees the change.
    assert!(leave(&e, "alice", "infra").await);
    assert!(join(&e, "alice", "data").await);
    assert_eq!(seen(&e, "alice").await, vec!["data notes: warehouse moved"]);
    assert!(!leave(&e, "alice", "infra").await, "no longer a member");

    // Membership also lets her publish to the new team.
    let alice = ScopeSet::new("alice");
    run(
        &e,
        &alice,
        "CREATE (:Fact {text: 'data notes: new dashboard', visibility: 'team:data'})",
        &[],
    )
    .await
    .unwrap();
    let err = run(
        &e,
        &alice,
        "CREATE (:Fact {text: 'x', visibility: 'team:infra'})",
        &[],
    )
    .await
    .unwrap_err();
    assert!(matches!(err, BambooError::Forbidden(_)), "{err:?}");
}

#[tokio::test]
async fn a_sub_team_inherits_its_parent_not_the_reverse() {
    let e = engine().await;
    team(&e, "eng", None).await;
    team(&e, "eng-db", Some("eng")).await;
    team(&e, "eng-db-oncall", Some("eng-db")).await;
    share(&e, "cto", "eng", "eng notes: all hands friday").await;
    share(&e, "dba", "eng-db", "db notes: vacuum at night").await;
    share(&e, "sre", "eng-db-oncall", "oncall notes: pager rota").await;

    join(&e, "parent-member", "eng").await;
    join(&e, "child-member", "eng-db").await;
    join(&e, "grandchild-member", "eng-db-oncall").await;
    assert_eq!(
        seen(&e, "parent-member").await,
        vec!["eng notes: all hands friday"]
    );
    assert_eq!(
        seen(&e, "child-member").await,
        vec!["db notes: vacuum at night", "eng notes: all hands friday"]
    );
    assert_eq!(seen(&e, "grandchild-member").await.len(), 3);
    // EXPLAIN shows the inherited teams the scan admits too.
    let plan = e
        .plan(
            &ScopeSet::new("child-member"),
            &QueryRequest {
                query: "MATCH (f:Fact) RETURN f".into(),
                ..QueryRequest::default()
            },
        )
        .await
        .unwrap()
        .explain();
    assert!(
        plan.contains(r#"teams={"eng-db"}, inherited={"eng"}"#),
        "{plan}"
    );

    // Inheritance is for reading: publishing to the parent needs membership.
    let err = run(
        &e,
        &ScopeSet::new("child-member"),
        "CREATE (:Fact {text: 'x', visibility: 'team:eng'})",
        &[],
    )
    .await
    .unwrap_err();
    assert!(matches!(err, BambooError::Forbidden(_)), "{err:?}");

    // Teams granted by a token inherit too.
    let token = ScopeSet::new("bob").with_team("eng-db");
    let r = run(&e, &token, "MATCH (f:Fact) RETURN count(f) AS n", &[])
        .await
        .unwrap();
    assert_eq!(r.rows[0][0].as_i64(), Some(2));

    // Moving the sub-team moves what its members inherit.
    team(&e, "ops", None).await;
    share(&e, "boss", "ops", "ops notes: change freeze").await;
    team(&e, "eng-db", Some("ops")).await;
    assert_eq!(
        seen(&e, "child-member").await,
        vec!["db notes: vacuum at night", "ops notes: change freeze"]
    );
}

#[tokio::test]
async fn the_team_tree_rejects_cycles_and_unknown_teams() {
    let e = engine().await;
    team(&e, "a", None).await;
    team(&e, "b", Some("a")).await;
    team(&e, "c", Some("b")).await;
    for (t, p) in [("a", "c"), ("a", "a"), ("b", "c")] {
        let err = run(
            &e,
            &admin(),
            "CALL org.setTeam($t, $p) YIELD team RETURN team",
            &[("t", s(t)), ("p", s(p))],
        )
        .await
        .unwrap_err();
        assert!(
            matches!(err, BambooError::InvalidArgument(_)),
            "{t} under {p}: {err:?}"
        );
    }
    let err = run(
        &e,
        &admin(),
        "CALL org.setTeam('d', 'nowhere') YIELD team RETURN team",
        &[],
    )
    .await
    .unwrap_err();
    assert!(matches!(err, BambooError::NotFound(_)), "{err:?}");
    let err = run(
        &e,
        &admin(),
        "CALL org.addMember('x', 'nowhere') YIELD changed RETURN changed",
        &[],
    )
    .await
    .unwrap_err();
    assert!(matches!(err, BambooError::NotFound(_)), "{err:?}");
    for bad in ["a/b", ""] {
        assert!(run(
            &e,
            &admin(),
            "CALL org.setTeam($t) YIELD team RETURN team",
            &[("t", s(bad))],
        )
        .await
        .is_err());
    }

    // Listing.
    join(&e, "zoe", "b").await;
    join(&e, "yan", "b").await;
    join(&e, "zoe", "c").await;
    let r = org(
        &e,
        "CALL org.teams() YIELD team, parent RETURN team, parent",
        &[],
    )
    .await;
    let rows: Vec<(String, Option<String>)> = r
        .rows
        .iter()
        .map(|x| {
            (
                x[0].as_str().unwrap().to_string(),
                x[1].as_str().map(str::to_string),
            )
        })
        .collect();
    assert_eq!(
        rows,
        vec![
            ("a".into(), None),
            ("b".into(), Some("a".into())),
            ("c".into(), Some("b".into()))
        ]
    );
    let r = org(
        &e,
        "CALL org.members('b') YIELD principal RETURN principal",
        &[],
    )
    .await;
    let names: Vec<&str> = r.rows.iter().map(|x| x[0].as_str().unwrap()).collect();
    assert_eq!(names, vec!["yan", "zoe"]);
    let r = org(
        &e,
        "CALL org.members() YIELD principal, team RETURN principal, team",
        &[],
    )
    .await;
    assert_eq!(r.rows.len(), 3);
}

#[tokio::test]
async fn moving_a_team_counts_its_sub_teams_toward_the_depth_limit() {
    // Two chains of 20; hanging one under the other's leaf would make 40
    // levels, beyond the limit of 32.
    let e = engine().await;
    for chain in ["a", "b"] {
        team(&e, &format!("{chain}0"), None).await;
        for i in 1..20 {
            team(
                &e,
                &format!("{chain}{i}"),
                Some(&format!("{chain}{}", i - 1)),
            )
            .await;
        }
    }
    let err = run(
        &e,
        &admin(),
        "CALL org.setTeam('b0', 'a19') YIELD team RETURN team",
        &[],
    )
    .await
    .unwrap_err();
    assert!(matches!(err, BambooError::InvalidArgument(_)), "{err:?}");
    // A short subtree still fits: b15..b19 is 5 levels under a19 (25 deep).
    team(&e, "b15", Some("a19")).await;
    // Nothing deeper than the limit was written, so a cycle cannot hide
    // beyond it: moving a19 under b19 (now inside it) is refused.
    let err = run(
        &e,
        &admin(),
        "CALL org.setTeam('a0', 'b19') YIELD team RETURN team",
        &[],
    )
    .await
    .unwrap_err();
    assert!(matches!(err, BambooError::InvalidArgument(_)), "{err:?}");
}

#[tokio::test]
async fn only_administrators_manage_the_organisation() {
    let e = engine().await;
    team(&e, "infra", None).await;
    let alice = ScopeSet::new("alice").with_team("infra").with_company();
    for q in [
        "CALL org.setTeam('mine') YIELD team RETURN team",
        "CALL org.addMember('alice', 'infra') YIELD changed RETURN changed",
        "CALL org.removeMember('alice', 'infra') YIELD changed RETURN changed",
        "CALL org.teams() YIELD team RETURN team",
        "CALL org.members() YIELD team RETURN team",
    ] {
        let err = run(&e, &alice, q, &[]).await.unwrap_err();
        assert!(matches!(err, BambooError::Forbidden(_)), "{q}: {err:?}");
    }
    // Membership records are not memories: no MATCH or recall finds them.
    join(&e, "alice", "infra").await;
    let r = run(&e, &admin(), "MATCH (n) RETURN count(n) AS n", &[])
        .await
        .unwrap();
    assert_eq!(r.rows[0][0].as_i64(), Some(0));
}
