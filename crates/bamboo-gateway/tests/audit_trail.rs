// SPDX-License-Identifier: Elastic-2.0
//! Security events, alerts, exports and the dashboard summary over the
//! real HTTP router: sign-ins, changes to people and tokens reach the
//! audit trail; `GET /v1/admin/audit/export` streams it oldest first with
//! filters, for administrators and auditors only; a statement that deletes
//! many memories raises an alert.

use axum::body::Body;
use axum::extract::ConnectInfo;
use bamboo_core::config::{AlertsConfig, BambooConfig, GatewayConfig, TokenConfig};
use bamboo_core::model::AuditEvent;
use bamboo_engine::writer::WriterIdentity;
use bamboo_engine::Engine;
use bamboo_gateway::auth::Authenticator;
use bamboo_gateway::http::{app, AppState};
use bamboo_gateway::metrics::Metrics;
use bamboo_gateway::router::Router;
use bamboo_gateway::security::Alerting;
use bamboo_gateway::service::QueryService;
use bamboo_storage::audit_inbox::AuditInbox;
use http_body_util::BodyExt;
use serde_json::{json, Value as J};
use slatedb::object_store::memory::InMemory;
use slatedb::object_store::ObjectStore;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;

const ROOT: &str = "root-secret";
const MEMBER: &str = "member-secret";
const PW: &str = "correct horse battery";
const NEW_PW: &str = "a brand new passphrase";

struct Server {
    app: axum::Router,
    engine: Arc<Engine>,
    store: Arc<dyn ObjectStore>,
}

impl Server {
    /// Fold every pending security event into the home partition.
    async fn fold(&self) {
        while self.engine.fold_audit_inbox().await.unwrap() > 0 {}
    }
}

async fn server(alerts: AlertsConfig) -> Server {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let mut c = BambooConfig::in_memory();
    c.engine.partitions = vec!["home".into(), "other".into()];
    c.engine.default_vec_dims = 4;
    let engine = Arc::new(
        Engine::open_writers(
            store.clone(),
            &c,
            None,
            WriterIdentity {
                holder: format!("w-{}", uuid::Uuid::now_v7()),
                endpoint: String::new(),
                lease_wait: Duration::from_secs(10),
            },
            &c.engine.partitions,
        )
        .await
        .unwrap(),
    );
    let router: Arc<dyn QueryService> = Arc::new(Router::new(
        Some(engine.clone()),
        Some(store.clone()),
        c.engine.partitions.clone(),
        vec![],
        String::new(),
    ));
    let tok = |token: &str, principal: &str, admin: bool| TokenConfig {
        token: token.into(),
        principal: principal.into(),
        teams: vec![],
        company: true,
        admin,
        partitions: vec![],
    };
    let gw = GatewayConfig {
        tokens: vec![tok(ROOT, "root", true), tok(MEMBER, "mia", false)],
        alerts,
        allow_anonymous: false,
        ..GatewayConfig::default()
    };
    let auth = Arc::new(Authenticator::from_config(&gw).with_issued_tokens(store.clone()));
    let svc = Arc::new(Alerting::new(router, auth.security().clone()));
    let app = app(AppState {
        svc,
        auth,
        metrics: Arc::new(Metrics::default()),
        embedder: None,
        oauth: None,
        oidc: None,
        info: Default::default(),
    });
    Server { app, engine, store }
}

#[derive(Clone, Copy)]
enum As<'a> {
    Nobody,
    Token(&'a str),
    Cookie(&'a str),
}

struct Reply {
    status: u16,
    text: String,
    json: J,
    content_type: String,
    cookie: Option<String>,
}

async fn call(app: &axum::Router, method: &str, path: &str, who: As<'_>, body: Option<J>) -> Reply {
    let mut b = axum::http::Request::builder().method(method).uri(path);
    match who {
        As::Nobody => {}
        As::Token(t) => b = b.header("authorization", format!("Bearer {t}")),
        As::Cookie(c) => b = b.header("cookie", format!("bamboo_session={c}")),
    }
    let mut req = match body {
        Some(j) => b
            .header("content-type", "application/json")
            .body(Body::from(j.to_string()))
            .unwrap(),
        None => b.body(Body::empty()).unwrap(),
    };
    let addr: SocketAddr = "192.0.2.10:40000".parse().unwrap();
    req.extensions_mut().insert(ConnectInfo(addr));
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status().as_u16();
    let content_type = resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let cookie = resp
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(|c| {
            let v = c.strip_prefix("bamboo_session=")?.split(';').next()?;
            (!v.is_empty()).then(|| v.to_string())
        });
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8_lossy(&bytes).to_string();
    let json = serde_json::from_str(&text).unwrap_or(J::Null);
    Reply {
        status,
        text,
        json,
        content_type,
        cookie,
    }
}

async fn login(app: &axum::Router, user: &str, pw: &str) -> Reply {
    call(
        app,
        "POST",
        "/v1/auth/login",
        As::Nobody,
        Some(json!({"username": user, "password": pw})),
    )
    .await
}

/// Export as `who` with `query`: the lines, parsed.
async fn export(app: &axum::Router, who: As<'_>, query: &str) -> Vec<J> {
    let r = call(
        app,
        "GET",
        &format!("/v1/admin/audit/export{query}"),
        who,
        None,
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(r.content_type, "application/x-ndjson");
    r.text
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn actions(lines: &[J]) -> Vec<String> {
    lines
        .iter()
        .map(|l| l["action"].as_str().unwrap().to_string())
        .collect()
}

fn find<'a>(lines: &'a [J], action: &str) -> Vec<&'a J> {
    lines.iter().filter(|l| l["action"] == action).collect()
}

async fn cypher(app: &axum::Router, who: As<'_>, query: &str, partition: &str) -> Reply {
    call(
        app,
        "POST",
        "/v1/cypher",
        who,
        Some(json!({"query": query, "partition": partition})),
    )
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sign_ins_and_changes_to_people_and_tokens_reach_the_trail() {
    let s = server(AlertsConfig::default()).await;
    let app = &s.app;
    let r = call(
        app,
        "POST",
        "/v1/admin/users",
        As::Token(ROOT),
        Some(json!({"username": "ana", "teams": ["sre"], "password": PW})),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(login(app, "ana", "not the password").await.status, 401);
    assert_eq!(login(app, "nobody", PW).await.status, 401);
    let r = login(app, "ana", PW).await;
    assert_eq!(r.status, 200, "{}", r.text);
    let session = r.cookie.unwrap();
    let r = call(
        app,
        "POST",
        "/v1/me/tokens",
        As::Cookie(&session),
        Some(json!({"name": "laptop"})),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    let mine = r.json["record"]["id"].as_str().unwrap().to_string();
    let secret = r.json["token"].as_str().unwrap().to_string();
    let r = call(
        app,
        "DELETE",
        &format!("/v1/me/tokens/{mine}"),
        As::Cookie(&session),
        None,
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    let r = call(
        app,
        "POST",
        "/v1/admin/tokens",
        As::Token(ROOT),
        Some(json!({"name": "ci", "principal": "ci-bot", "teams": ["sre"]})),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    let ci = r.json["record"]["id"].as_str().unwrap().to_string();
    let ci_secret = r.json["token"].as_str().unwrap().to_string();
    let r = call(
        app,
        "DELETE",
        &format!("/v1/admin/tokens/{ci}"),
        As::Token(ROOT),
        None,
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    for change in [
        json!({"role": "read-only"}),
        json!({"disabled": true}),
        json!({"disabled": false, "display_name": "Ana Lima"}),
    ] {
        let r = call(
            app,
            "PATCH",
            "/v1/admin/users/ana",
            As::Token(ROOT),
            Some(change),
        )
        .await;
        assert_eq!(r.status, 200, "{}", r.text);
    }
    let r = call(
        app,
        "POST",
        "/v1/admin/users/ana/password",
        As::Token(ROOT),
        Some(json!({"password": NEW_PW})),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    let session = login(app, "ana", NEW_PW).await.cookie.unwrap();
    let r = call(
        app,
        "DELETE",
        "/v1/admin/users/ana/tokens",
        As::Token(ROOT),
        None,
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    let r = call(app, "POST", "/v1/auth/logout", As::Cookie(&session), None).await;
    assert_eq!(r.status, 200, "{}", r.text);

    s.fold().await;
    let lines = export(app, As::Token(ROOT), "").await;
    let security: Vec<String> = actions(&lines)
        .into_iter()
        .filter(|a| !a.starts_with("CREATE") && a != "audit_exported")
        .collect();
    assert_eq!(
        security,
        vec![
            "user_added",
            "sign_in_failed",
            "sign_in_failed",
            "sign_in",
            "token_created",
            "token_revoked",
            "token_created",
            "token_revoked",
            "role_changed",
            "user_disabled",
            "user_enabled",
            "user_changed",
            "password_reset",
            "sign_in",
            "sign_out",
        ],
        "{lines:#?}"
    );
    // Who did what to whom.
    let added = find(&lines, "user_added")[0];
    assert_eq!(
        (&added["actor"], &added["subject"]),
        (&json!("root"), &json!("ana"))
    );
    assert_eq!(added["detail"], "role member, teams sre");
    assert_eq!(added["partition"], "home");
    let failed = find(&lines, "sign_in_failed");
    assert_eq!(failed[0]["actor"], "anonymous");
    assert_eq!(failed[0]["subject"], "ana");
    assert_eq!(
        failed[0]["detail"],
        "console from 192.0.2.10: wrong password"
    );
    assert_eq!(failed[1]["subject"], "nobody");
    assert_eq!(
        failed[1]["detail"],
        "console from 192.0.2.10: no such account"
    );
    let signed = find(&lines, "sign_in")[0];
    assert_eq!(
        (&signed["actor"], &signed["subject"]),
        (&json!("ana"), &json!("ana"))
    );
    let created = find(&lines, "token_created");
    assert_eq!(created[0]["actor"], "ana");
    assert_eq!(created[0]["subject"], mine.as_str());
    assert_eq!(created[1]["actor"], "root");
    assert_eq!(created[1]["subject"], ci.as_str());
    assert_eq!(created[1]["detail"], "name ci, principal ci-bot, teams sre");
    assert_eq!(
        find(&lines, "role_changed")[0]["detail"],
        "member to read-only"
    );
    assert_eq!(find(&lines, "user_changed")[0]["detail"], "display name");
    assert_eq!(find(&lines, "sign_out")[0]["actor"], "ana");
    // No secret is ever recorded.
    let all = lines.iter().map(J::to_string).collect::<String>();
    for secret in [
        PW,
        NEW_PW,
        "not the password",
        &secret,
        &ci_secret,
        &session,
    ] {
        assert!(!all.contains(secret), "{secret} in the trail");
    }
    // Every entry is chained, and the chain verifies.
    assert!(lines.iter().all(|l| l["prev_hash"].is_string()));
    let r = call(
        app,
        "POST",
        "/v1/cypher",
        As::Token(ROOT),
        Some(json!({"query": "CALL memory.auditVerify()", "partitions": ["*"]})),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    let rows = r.json["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "{}", r.text);
    assert!(rows.iter().all(|row| row[2] == json!(true)), "{}", r.text);
    s.engine.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lockouts_and_repeated_failures_raise_alerts() {
    let s = server(AlertsConfig {
        failed_sign_ins: 3,
        ..AlertsConfig::default()
    })
    .await;
    let app = &s.app;
    call(
        app,
        "POST",
        "/v1/admin/users",
        As::Token(ROOT),
        Some(json!({"username": "bo", "password": PW})),
    )
    .await;
    for _ in 0..5 {
        assert_eq!(login(app, "bo", "not the password").await.status, 401);
    }
    s.fold().await;
    let lines = export(app, As::Token(ROOT), "?action=alert").await;
    let alerts: Vec<String> = lines
        .iter()
        .map(|l| {
            format!(
                "{} | {}",
                l["subject"].as_str().unwrap(),
                l["detail"].as_str().unwrap()
            )
        })
        .collect();
    assert_eq!(alerts.len(), 3, "{alerts:#?}");
    assert!(alerts[0].starts_with("account bo | failed_sign_ins: 3 failed sign-ins"));
    assert!(alerts[1].starts_with("address 192.0.2.10 | failed_sign_ins"));
    assert!(alerts[2].starts_with("bo | lockout: "), "{alerts:#?}");
    assert!(lines.iter().all(|l| l["actor"] == "system"));
    let lockouts = export(app, As::Token(ROOT), "?action=lockout").await;
    assert_eq!(lockouts.len(), 1);
    assert_eq!(lockouts[0]["subject"], "bo");
    s.engine.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_statement_that_deletes_many_memories_raises_an_alert() {
    let s = server(AlertsConfig {
        bulk_delete: 3,
        ..AlertsConfig::default()
    })
    .await;
    let app = &s.app;
    let r = cypher(
        app,
        As::Token(MEMBER),
        "UNWIND [1, 2, 3, 4, 5] AS i CREATE (:Note {i: i})",
        "other",
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    let r = cypher(
        app,
        As::Token(MEMBER),
        "MATCH (n:Note) WHERE n.i <= 2 DETACH DELETE n",
        "other",
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    let r = cypher(
        app,
        As::Token(MEMBER),
        "MATCH (n:Note) DETACH DELETE n",
        "other",
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    s.fold().await;
    let lines = export(app, As::Token(ROOT), "?action=alert").await;
    assert_eq!(lines.len(), 1, "{lines:#?}");
    assert_eq!(lines[0]["subject"], "mia");
    assert_eq!(
        lines[0]["detail"],
        "bulk_delete: one statement deleted 3 memories in other"
    );
    s.engine.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn exports_are_oldest_first_filtered_and_for_admins_and_auditors_only() {
    let s = server(AlertsConfig::default()).await;
    let app = &s.app;
    for (i, p) in ["home", "other", "home", "other"].iter().enumerate() {
        let r = cypher(
            app,
            As::Token(MEMBER),
            &format!("CREATE (:Note {{i: {i}}})"),
            p,
        )
        .await;
        assert_eq!(r.status, 200, "{}", r.text);
    }
    let lines = export(app, As::Token(ROOT), "").await;
    let writes: Vec<&J> = lines.iter().filter(|l| l["actor"] == "mia").collect();
    assert_eq!(writes.len(), 4, "{lines:#?}");
    let parts: Vec<&str> = writes
        .iter()
        .map(|l| l["partition"].as_str().unwrap())
        .collect();
    assert_eq!(parts, vec!["home", "other", "home", "other"]);
    let at: Vec<&str> = lines.iter().map(|l| l["at"].as_str().unwrap()).collect();
    let mut sorted = at.clone();
    sorted.sort();
    assert_eq!(at, sorted, "oldest first");

    // Filters.
    assert_eq!(export(app, As::Token(ROOT), "?actor=mia").await.len(), 4);
    assert!(export(app, As::Token(ROOT), "?actor=nobody")
        .await
        .is_empty());
    let future = "2999-01-01T00:00:00Z";
    assert!(export(app, As::Token(ROOT), &format!("?since={future}"))
        .await
        .is_empty());
    let past = "2000-01-01T00:00:00Z";
    assert!(export(app, As::Token(ROOT), &format!("?until={past}"))
        .await
        .is_empty());
    assert_eq!(
        export(
            app,
            As::Token(ROOT),
            &format!("?since={past}&until={future}&actor=mia")
        )
        .await
        .len(),
        4
    );
    let r = call(
        app,
        "GET",
        "/v1/admin/audit/export?since=yesterday",
        As::Token(ROOT),
        None,
    )
    .await;
    assert_eq!(r.status, 400, "{}", r.text);
    let r = call(
        app,
        "GET",
        "/v1/admin/audit/export?bogus=1",
        As::Token(ROOT),
        None,
    )
    .await;
    assert_eq!(r.status, 400, "{}", r.text);

    // Roles: members and nobody are refused; auditors may export.
    let r = call(
        app,
        "GET",
        "/v1/admin/audit/export",
        As::Token(MEMBER),
        None,
    )
    .await;
    assert_eq!(r.status, 403, "{}", r.text);
    let r = call(app, "GET", "/v1/admin/audit/export", As::Nobody, None).await;
    assert_eq!(r.status, 401, "{}", r.text);
    call(
        app,
        "POST",
        "/v1/admin/users",
        As::Token(ROOT),
        Some(json!({"username": "audra", "role": "auditor", "password": PW})),
    )
    .await;
    let session = login(app, "audra", PW).await.cookie.unwrap();
    assert_eq!(
        export(app, As::Cookie(&session), "?actor=mia").await.len(),
        4
    );
    // Exports are themselves recorded.
    s.fold().await;
    let exported = export(app, As::Token(ROOT), "?action=audit_exported").await;
    assert!(exported.iter().any(|l| l["actor"] == "audra"));
    assert!(exported.iter().any(|l| l["detail"] == "actor mia"));
    s.engine.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn exports_page_through_long_trails() {
    let s = server(AlertsConfig::default()).await;
    let inbox = AuditInbox::new(s.store.clone());
    let n = 1_234;
    for i in 0..n {
        inbox
            .record(&AuditEvent::new("cli", "token_created").subject(format!("t{i:05}")))
            .await
            .unwrap();
    }
    s.fold().await;
    let lines = export(&s.app, As::Token(ROOT), "?action=token_created").await;
    let subjects: Vec<&str> = lines
        .iter()
        .map(|l| l["subject"].as_str().unwrap())
        .collect();
    let expected: Vec<String> = (0..n).map(|i| format!("t{i:05}")).collect();
    assert_eq!(subjects, expected);
    s.engine.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_summary_counts_writes_sign_ins_actors_and_alerts() {
    let s = server(AlertsConfig {
        failed_sign_ins: 2,
        ..AlertsConfig::default()
    })
    .await;
    let app = &s.app;
    for i in 0..3 {
        cypher(
            app,
            As::Token(MEMBER),
            &format!("CREATE (:Note {{i: {i}}})"),
            "home",
        )
        .await;
    }
    call(
        app,
        "POST",
        "/v1/admin/users",
        As::Token(ROOT),
        Some(json!({"username": "ana", "password": PW})),
    )
    .await;
    login(app, "ana", PW).await;
    login(app, "ana", "wrong one").await;
    login(app, "ana", "wrong two").await;
    s.fold().await;
    let r = call(
        app,
        "GET",
        "/v1/admin/audit/summary?days=3",
        As::Token(ROOT),
        None,
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    let days = r.json["days"].as_array().unwrap();
    assert_eq!(days.len(), 3);
    let today = &days[2];
    assert_eq!(today["writes"], 3, "{}", r.text);
    assert_eq!(today["sign_ins"], 1);
    assert_eq!(today["failed_sign_ins"], 2);
    assert_eq!(
        r.json["top_actors"][0],
        json!({"actor": "mia", "entries": 3})
    );
    assert_eq!(r.json["alerts"].as_array().unwrap().len(), 2, "{}", r.text);
    assert_eq!(r.json["partial"], false);
    for bad in ["?days=0", "?days=32"] {
        let r = call(
            app,
            "GET",
            &format!("/v1/admin/audit/summary{bad}"),
            As::Token(ROOT),
            None,
        )
        .await;
        assert_eq!(r.status, 400, "{}", r.text);
    }
    let r = call(
        app,
        "GET",
        "/v1/admin/audit/summary",
        As::Token(MEMBER),
        None,
    )
    .await;
    assert_eq!(r.status, 403, "{}", r.text);
    s.engine.close().await.unwrap();
}
