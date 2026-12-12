// SPDX-License-Identifier: Elastic-2.0
//! Security events over the real HTTP router: sign-ins, lockouts, account
//! and token changes reach the audit trail through the inbox; alerts are
//! raised; `GET /v1/admin/audit/export` streams the trail oldest first to
//! administrators and auditors only.

use axum::body::Body;
use axum::extract::ConnectInfo;
use bamboo_core::config::{AlertsConfig, BambooConfig, GatewayConfig, TokenConfig};
use bamboo_engine::writer::WriterIdentity;
use bamboo_engine::Engine;
use bamboo_gateway::audit::Watched;
use bamboo_gateway::auth::Authenticator;
use bamboo_gateway::http::{app, AppState};
use bamboo_gateway::metrics::Metrics;
use bamboo_gateway::router::Router;
use bamboo_gateway::users::COOKIE;
use bamboo_storage::audit_inbox::AuditInbox;
use bamboo_storage::tokens::{NewToken, TokenStore};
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

struct Server {
    app: axum::Router,
    engine: Arc<Engine>,
    store: Arc<dyn ObjectStore>,
    auth: Arc<Authenticator>,
}

async fn server() -> Server {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let mut c = BambooConfig::in_memory();
    c.engine.partitions = vec!["part-01".into()];
    let engine = Arc::new(
        Engine::open_writers(
            store.clone(),
            &c,
            None,
            WriterIdentity {
                holder: "w".into(),
                endpoint: String::new(),
                lease_wait: Duration::from_secs(10),
            },
            &c.engine.partitions,
        )
        .await
        .unwrap(),
    );
    let router = Arc::new(Router::new(
        Some(engine.clone()),
        Some(store.clone()),
        c.engine.partitions.clone(),
        vec![],
        String::new(),
    ));
    let tok = |t: &str, p: &str, admin: bool| TokenConfig {
        token: t.into(),
        principal: p.into(),
        teams: vec![],
        company: true,
        admin,
        partitions: vec![],
    };
    let gw = GatewayConfig {
        allow_anonymous: false,
        tokens: vec![tok(ROOT, "root", true), tok(MEMBER, "mo", false)],
        alerts: AlertsConfig {
            failed_sign_ins: 3,
            bulk_delete: 3,
            ..AlertsConfig::default()
        },
        ..GatewayConfig::default()
    };
    let auth = Arc::new(Authenticator::from_config(&gw).with_issued_tokens(store.clone()));
    let app = app(AppState {
        svc: Arc::new(Watched::new(router, auth.audit().clone())),
        auth: auth.clone(),
        metrics: Arc::new(Metrics::default()),
        embedder: None,
        oauth: None,
        oidc: None,
        info: Default::default(),
    });
    Server {
        app,
        engine,
        store,
        auth,
    }
}

struct Reply {
    status: u16,
    text: String,
    cookie: Option<String>,
}

impl Reply {
    fn json(&self) -> J {
        serde_json::from_str(&self.text).unwrap_or(J::Null)
    }
}

async fn call(
    s: &Server,
    method: &str,
    path: &str,
    auth: Option<String>,
    body: Option<J>,
) -> Reply {
    let mut b = axum::http::Request::builder().method(method).uri(path);
    if let Some(a) = auth {
        b = b.header("authorization", format!("Bearer {a}"));
    }
    let mut req = match body {
        Some(j) => b
            .header("content-type", "application/json")
            .body(Body::from(j.to_string()))
            .unwrap(),
        None => b.body(Body::empty()).unwrap(),
    };
    let addr: SocketAddr = "10.9.8.7:40000".parse().unwrap();
    req.extensions_mut().insert(ConnectInfo(addr));
    let resp = s.app.clone().oneshot(req).await.unwrap();
    let status = resp.status().as_u16();
    let cookie = resp
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find_map(|c| {
            let v = c.strip_prefix(&format!("{COOKIE}="))?.split(';').next()?;
            (!v.is_empty()).then(|| v.to_string())
        });
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    Reply {
        status,
        text: String::from_utf8_lossy(&bytes).into(),
        cookie,
    }
}

fn root() -> Option<String> {
    Some(ROOT.into())
}

/// Take in what the gateway put in the inbox.
async fn fold(s: &Server) {
    s.auth.audit().settled().await;
    s.engine
        .fold_audit_inbox(&AuditInbox::new(s.store.clone()), 256)
        .await
        .unwrap();
}

fn lines(text: &str) -> Vec<J> {
    text.lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

#[tokio::test]
async fn security_events_reach_the_trail_and_export() {
    let s = server().await;
    let r = call(
        &s,
        "POST",
        "/v1/admin/users",
        root(),
        Some(json!({"username": "ana", "password": PW, "teams": ["sre"]})),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    // Five wrong passwords lock the account.
    for _ in 0..5 {
        let r = call(
            &s,
            "POST",
            "/v1/auth/login",
            None,
            Some(json!({"username": "ana", "password": "wrong password!!"})),
        )
        .await;
        assert_eq!(r.status, 401);
    }
    let r = call(
        &s,
        "POST",
        "/v1/admin/users/ana/password",
        root(),
        Some(json!({"password": PW})),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    let r = call(
        &s,
        "POST",
        "/v1/auth/login",
        None,
        Some(json!({"username": "ana", "password": PW})),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    let session = r.cookie.unwrap();
    let r = call(
        &s,
        "POST",
        "/v1/me/tokens",
        Some(session.clone()),
        Some(json!({"name": "laptop"})),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    let tid = r.json()["record"]["id"].as_str().unwrap().to_string();
    let r = call(
        &s,
        "DELETE",
        &format!("/v1/me/tokens/{tid}"),
        Some(session.clone()),
        None,
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(
        call(&s, "POST", "/v1/auth/logout", Some(session), None)
            .await
            .status,
        200
    );
    let r = call(
        &s,
        "PATCH",
        "/v1/admin/users/ana",
        root(),
        Some(json!({"role": "read-only", "teams": [], "disabled": true})),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    let r = call(
        &s,
        "POST",
        "/v1/admin/tokens",
        root(),
        Some(json!({"name": "ci"})),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(
        call(&s, "DELETE", "/v1/admin/tokens/ci", root(), None)
            .await
            .status,
        200
    );
    // A bulk delete alerts.
    for q in [
        "UNWIND [1, 2, 3, 4] AS i CREATE (:Fact {text: 'x'})",
        "MATCH (f:Fact) DETACH DELETE f",
    ] {
        let r = call(&s, "POST", "/v1/cypher", root(), Some(json!({"query": q}))).await;
        assert_eq!(r.status, 200, "{}", r.text);
    }
    fold(&s).await;

    let r = call(&s, "GET", "/v1/admin/audit/export", root(), None).await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert!(!r.text.contains(PW) && !r.text.contains("wrong password!!"));
    let all = lines(&r.text);
    let seqs: Vec<u64> = all.iter().map(|e| e["seq"].as_u64().unwrap()).collect();
    assert!(seqs.windows(2).all(|w| w[0] <= w[1]), "oldest first");
    let actions: Vec<&str> = all.iter().map(|e| e["action"].as_str().unwrap()).collect();
    for a in [
        "user_added",
        "sign_in_failed",
        "lockout",
        "alert",
        "password_reset",
        "sign_in",
        "token_created",
        "token_revoked",
        "sign_out",
        "user_changed",
        "statement",
    ] {
        assert!(actions.contains(&a), "{a} missing from {actions:?}");
    }
    let find = |a: &str| all.iter().find(|e| e["action"] == a).unwrap();
    assert_eq!(find("sign_in_failed")["subject"], "ana");
    assert!(find("sign_in_failed")["detail"]
        .as_str()
        .unwrap()
        .contains("10.9.8.7"));
    assert_eq!(find("lockout")["subject"], "ana");
    assert_eq!(
        find("user_changed")["detail"],
        "role member -> read-only; teams [sre] -> [none]; disabled"
    );
    assert_eq!(find("user_added")["actor"], "root");
    let alerts: Vec<&J> = all.iter().filter(|e| e["action"] == "alert").collect();
    let kinds: Vec<&str> = alerts
        .iter()
        .map(|e| e["detail"].as_str().unwrap().split(':').next().unwrap())
        .collect();
    // Account and address thresholds once each, the lockout, the bulk delete.
    assert_eq!(
        kinds.iter().filter(|k| **k == "failed_sign_ins").count(),
        2,
        "{kinds:?}"
    );
    assert!(kinds.contains(&"lockout") && kinds.contains(&"bulk_delete"));
    assert!(alerts.iter().all(|e| e["actor"] == "system"));

    // Filters.
    let r = call(
        &s,
        "GET",
        "/v1/admin/audit/export?action=sign_in_failed",
        root(),
        None,
    )
    .await;
    let failed = lines(&r.text);
    assert_eq!(failed.len(), 5);
    let r = call(
        &s,
        "GET",
        "/v1/admin/audit/export?actor=ana&action=sign_in",
        root(),
        None,
    )
    .await;
    assert_eq!(lines(&r.text).len(), 1);
    let export = |q: &'static str| {
        let s = &s;
        async move {
            lines(
                &call(
                    s,
                    "GET",
                    &format!("/v1/admin/audit/export?{q}"),
                    root(),
                    None,
                )
                .await
                .text,
            )
        }
    };
    assert_eq!(
        export("since=2000-01-01T00%3A00%3A00Z").await.len(),
        all.len()
    );
    assert!(export("until=2000-01-01T00%3A00%3A00Z").await.is_empty());
    assert!(export("since=2100-01-01T00%3A00%3A00Z").await.is_empty());
    assert_eq!(
        export("until=2100-01-01T00%3A00%3A00Z").await.len(),
        all.len()
    );
    let r = call(&s, "GET", "/v1/admin/audit/export?bogus=1", root(), None).await;
    assert_eq!(r.status, 400, "{}", r.text);

    // Roles: members are refused, auditors allowed, no token is 401.
    let r = call(
        &s,
        "GET",
        "/v1/admin/audit/export",
        Some(MEMBER.into()),
        None,
    )
    .await;
    assert_eq!(r.status, 403, "{}", r.text);
    assert_eq!(
        call(&s, "GET", "/v1/admin/audit/export", None, None)
            .await
            .status,
        401
    );
    let issued = TokenStore::new(s.store.clone())
        .create(NewToken {
            name: "audit".into(),
            principal: Some("eve".into()),
            teams: vec![],
            company: false,
            admin: false,
            partitions: vec![],
            read_only: true,
            auditor: true,
            owner: None,
        })
        .await
        .unwrap();
    let r = call(
        &s,
        "GET",
        "/v1/admin/audit/export",
        Some(issued.token),
        None,
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert!(lines(&r.text).len() >= all.len());
}

async fn cypher(s: &Server, who: &str, q: &str, params: J) -> J {
    let r = call(
        s,
        "POST",
        "/v1/cypher",
        Some(who.into()),
        Some(json!({"query": q, "params": params})),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    r.json()
}

#[tokio::test]
async fn restricted_reads_are_logged_and_kept_out_of_recall() {
    let s = server().await;
    let r = cypher(
        &s,
        MEMBER,
        "CREATE (f:Fact {text: 'orion salary bands'}) RETURN id(f) AS id",
        json!({}),
    )
    .await;
    let id = r["rows"][0][0].as_str().unwrap().to_string();
    cypher(
        &s,
        MEMBER,
        "CALL memory.restrict($id) YIELD changed RETURN changed",
        json!({"id": id}),
    )
    .await;
    // Recall and search never return it, and report no read.
    let r = call(
        &s,
        "POST",
        "/v1/recall",
        Some(MEMBER.into()),
        Some(json!({"query": "orion salary bands"})),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.text);
    assert_eq!(r.json()["facts"], json!([]));
    let r = cypher(
        &s,
        MEMBER,
        "CALL memory.keyword('orion', 10) YIELD id RETURN id",
        json!({}),
    )
    .await;
    assert_eq!(r["rows"], json!([]));
    assert!(r.get("restricted").is_none());
    // A read by id is returned, reported and logged.
    let r = cypher(
        &s,
        MEMBER,
        "MATCH (f) WHERE id(f) = $id RETURN f.text",
        json!({"id": id}),
    )
    .await;
    assert_eq!(r["rows"][0][0], json!("orion salary bands"));
    assert_eq!(r["restricted"], json!([id]));
    // The administrator cannot read it by id (and so logs nothing).
    let r = cypher(
        &s,
        ROOT,
        "MATCH (f) WHERE id(f) = $id RETURN f.text",
        json!({"id": id}),
    )
    .await;
    assert_eq!(r["rows"], json!([]));
    fold(&s).await;
    let r = cypher(
        &s,
        ROOT,
        "CALL memory.audit({action: 'restricted_view'}) YIELD actor, subject RETURN actor, subject",
        json!({}),
    )
    .await;
    assert_eq!(r["rows"], json!([["mo", id]]));
    let r = cypher(
        &s,
        ROOT,
        "CALL memory.audit({action: 'restrict'}) YIELD actor, updated RETURN actor, updated",
        json!({}),
    )
    .await;
    assert_eq!(r["rows"], json!([["mo", [id]]]));
}
