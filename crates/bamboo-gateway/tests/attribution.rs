// SPDX-License-Identifier: Elastic-2.0
//! Recall says who and when: `/v1/recall` and the MCP `recall` tool name
//! each fact's owner (by display name where the gateway knows the person)
//! and date, and never reveal memories the caller cannot see.

use axum::body::Body;
use bamboo_core::config::{BambooConfig, GatewayConfig, TokenConfig};
use bamboo_engine::writer::WriterIdentity;
use bamboo_engine::Engine;
use bamboo_gateway::auth::Authenticator;
use bamboo_gateway::http::{app, AppState};
use bamboo_gateway::metrics::Metrics;
use bamboo_gateway::router::Router;
use bamboo_storage::users::{NewUser, UserStore};
use http_body_util::BodyExt;
use serde_json::{json, Value as J};
use slatedb::object_store::memory::InMemory;
use slatedb::object_store::ObjectStore;
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;

fn token(tok: &str, principal: &str, teams: &[&str]) -> TokenConfig {
    TokenConfig {
        token: tok.into(),
        principal: principal.into(),
        teams: teams.iter().map(|t| t.to_string()).collect(),
        company: true,
        admin: false,
        partitions: vec![],
    }
}

async fn setup() -> axum::Router {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let c = BambooConfig::in_memory();
    let engine = Engine::open_writers(
        store.clone(),
        &c,
        None,
        WriterIdentity {
            holder: "w".into(),
            endpoint: String::new(),
            lease_wait: Duration::from_secs(5),
        },
        &c.engine.partitions,
    )
    .await
    .unwrap();
    UserStore::new(store.clone())
        .create(NewUser {
            username: "ana".into(),
            display_name: Some("Ana Lima".into()),
            role: Default::default(),
            teams: vec!["ops".into()],
            company: true,
            password: "a long enough password".into(),
        })
        .await
        .unwrap();
    let gw = GatewayConfig {
        allow_anonymous: false,
        tokens: vec![
            token("ana-token", "ana", &["ops"]),
            token("ben-token", "ben", &[]),
        ],
        ..GatewayConfig::default()
    };
    let router = Router::new(
        Some(Arc::new(engine)),
        Some(store.clone()),
        c.engine.partitions.clone(),
        vec![],
        String::new(),
    );
    app(AppState {
        svc: Arc::new(router),
        auth: Arc::new(
            Authenticator::from_config(&gw).with_issued_tokens_ttl(store, Duration::ZERO),
        ),
        metrics: Arc::new(Metrics::default()),
        embedder: None,
        oauth: None,
        oidc: None,
        info: Default::default(),
    })
}

async fn post(app: &axum::Router, uri: &str, tok: &str, body: J) -> (u16, J) {
    let req = axum::http::Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("authorization", format!("Bearer {tok}"))
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status().as_u16();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap_or(J::Null))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn recall_names_people_and_hides_what_the_caller_cannot_see() {
    let app = setup().await;
    for (tok, text, vis) in [
        ("ana-token", "vault rotates keys nightly", "company"),
        ("ana-token", "vault root token sits in my drawer", "private"),
        ("ana-token", "vault unseal keys are with ops", "team:ops"),
        ("ben-token", "vault tokens last one hour", "company"),
    ] {
        let (st, r) = post(
            &app,
            "/v1/remember",
            tok,
            json!({"text": text, "about": ["vault"], "visibility": vis}),
        )
        .await;
        assert_eq!(st, 200, "{r}");
    }

    let (st, r) = post(
        &app,
        "/v1/recall",
        "ben-token",
        json!({"query": "vault keys token"}),
    )
    .await;
    assert_eq!(st, 200, "{r}");
    let ctx = r["context"].as_str().unwrap();
    assert!(ctx.contains("naming who and when"), "{ctx}");
    // ana is known to the gateway: her display name; ben is a token only.
    assert!(ctx.contains("    Ana Lima, 20"), "{ctx}");
    assert!(ctx.contains("    ben, 20"), "{ctx}");
    assert!(!ctx.contains("drawer") && !ctx.contains("unseal"), "{ctx}");
    let facts = r["facts"].as_array().unwrap();
    assert_eq!(facts.len(), 2, "{r}");
    let ana = facts.iter().find(|f| f["owner"] == "ana").unwrap();
    assert_eq!(ana["owner_name"], "Ana Lima");
    assert_eq!(ana["confirmations"], 1);
    assert_eq!(ana["contributors"], json!(["ana"]));
    assert!(ana["created_at"].as_str().unwrap().ends_with('Z'));

    // The owner sees all three of her own.
    let (_, r) = post(
        &app,
        "/v1/recall",
        "ana-token",
        json!({"query": "vault keys token"}),
    )
    .await;
    assert_eq!(r["facts"].as_array().unwrap().len(), 4, "{r}");

    // MCP: the same block, the same rules.
    let (st, r) = post(
        &app,
        "/mcp",
        "ben-token",
        json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
               "params": {"name": "recall", "arguments": {"query": "vault keys token"}}}),
    )
    .await;
    assert_eq!(st, 200, "{r}");
    let text = r["result"]["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("Ana Lima, 20") && !text.contains("drawer"),
        "{text}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn who_knows_over_http_counts_only_visible_memories() {
    let app = setup().await;
    for (tok, text, vis) in [
        ("ana-token", "vault rotates keys nightly", "company"),
        ("ana-token", "vault root token sits in my drawer", "private"),
    ] {
        post(
            &app,
            "/v1/remember",
            tok,
            json!({"text": text, "about": ["vault"], "visibility": vis}),
        )
        .await;
    }
    let q = json!({"query": "CALL org.whoKnows({}) YIELD subject, holder, kind, facts RETURN subject, holder, kind, facts"});
    let (st, r) = post(&app, "/v1/cypher", "ben-token", q.clone()).await;
    assert_eq!(st, 200, "{r}");
    assert_eq!(r["rows"], json!([["vault", "ana", "person", 1]]));
    let (_, r) = post(&app, "/v1/cypher", "ana-token", q).await;
    assert_eq!(r["rows"], json!([["vault", "ana", "person", 2]]));
}
