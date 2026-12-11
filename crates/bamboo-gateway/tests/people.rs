// SPDX-License-Identifier: Elastic-2.0
//! People, password sign-in, console sessions and person-owned tokens over
//! the real HTTP router (`POST /v1/auth/login`, `/v1/auth/me`,
//! `/v1/me/tokens`, `/v1/admin/users`).

use axum::body::Body;
use axum::extract::ConnectInfo;
use bamboo_core::config::{BambooConfig, GatewayConfig, TokenConfig};
use bamboo_engine::writer::WriterIdentity;
use bamboo_engine::Engine;
use bamboo_gateway::auth::Authenticator;
use bamboo_gateway::http::{app, AppState};
use bamboo_gateway::metrics::Metrics;
use bamboo_gateway::router::Router;
use bamboo_gateway::users::{COOKIE, LOGIN_REFUSED};
use bamboo_storage::users::{NewUser, UserStore, MAX_FAILED_LOGINS};
use http_body_util::BodyExt;
use serde_json::{json, Value as J};
use slatedb::object_store::memory::InMemory;
use slatedb::object_store::ObjectStore;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;

const ROOT: &str = "root-secret";
const PW: &str = "correct horse battery";

struct Server {
    app: axum::Router,
    engine: Arc<Engine>,
    store: Arc<dyn ObjectStore>,
}

async fn server(anonymous: bool, tokens: Vec<TokenConfig>) -> Server {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let mut c = BambooConfig::in_memory();
    c.engine.partitions = vec!["part-01".into()];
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
    let router = Arc::new(Router::new(
        Some(engine.clone()),
        Some(store.clone()),
        c.engine.partitions.clone(),
        vec![],
        String::new(),
    ));
    let mut all = vec![TokenConfig {
        token: ROOT.into(),
        principal: "root".into(),
        teams: vec![],
        company: true,
        admin: true,
        partitions: vec![],
    }];
    all.extend(tokens);
    let gw = GatewayConfig {
        allow_anonymous: anonymous,
        tokens: all,
        ..GatewayConfig::default()
    };
    let app = app(AppState {
        svc: router,
        auth: Arc::new(Authenticator::from_config(&gw).with_issued_tokens(store.clone())),
        metrics: Arc::new(Metrics::default()),
        embedder: None,
        oauth: None,
        oidc: None,
        info: Default::default(),
    });
    Server { app, engine, store }
}

/// How a request authenticates.
#[derive(Clone, Copy)]
enum As<'a> {
    Nobody,
    Token(&'a str),
    Cookie(&'a str),
}

struct Reply {
    status: u16,
    json: J,
    set_cookie: Vec<String>,
}

impl Reply {
    fn code(&self) -> Option<&str> {
        self.json["error"]["code"].as_str()
    }

    /// The session token the answer set, if any.
    fn session(&self) -> Option<String> {
        self.set_cookie.iter().find_map(|c| {
            let v = c.strip_prefix(&format!("{COOKIE}="))?.split(';').next()?;
            (!v.is_empty()).then(|| v.to_string())
        })
    }

    fn clears_cookie(&self) -> bool {
        self.set_cookie
            .iter()
            .any(|c| c.starts_with(&format!("{COOKIE}=;")) && c.contains("Max-Age=0"))
    }
}

async fn call(
    app: &axum::Router,
    method: &str,
    path: &str,
    who: As<'_>,
    body: Option<J>,
    peer: Option<&str>,
) -> Reply {
    let mut b = axum::http::Request::builder().method(method).uri(path);
    match who {
        As::Nobody => {}
        As::Token(t) => b = b.header("authorization", format!("Bearer {t}")),
        As::Cookie(c) => b = b.header("cookie", format!("theme=dark; {COOKIE}={c}")),
    }
    let mut req = match body {
        Some(j) => b
            .header("content-type", "application/json")
            .body(Body::from(j.to_string()))
            .unwrap(),
        None => b.body(Body::empty()).unwrap(),
    };
    if let Some(ip) = peer {
        let addr: SocketAddr = format!("{ip}:40000").parse().unwrap();
        req.extensions_mut().insert(ConnectInfo(addr));
    }
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status().as_u16();
    let set_cookie = resp
        .headers()
        .get_all("set-cookie")
        .iter()
        .filter_map(|v| v.to_str().ok().map(str::to_string))
        .collect();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let json = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| J::String(String::from_utf8_lossy(&bytes).into()));
    Reply {
        status,
        json,
        set_cookie,
    }
}

async fn login(app: &axum::Router, user: &str, pw: &str) -> Reply {
    call(
        app,
        "POST",
        "/v1/auth/login",
        As::Nobody,
        Some(json!({"username": user, "password": pw})),
        None,
    )
    .await
}

async fn add_user(app: &axum::Router, body: J) -> Reply {
    call(
        app,
        "POST",
        "/v1/admin/users",
        As::Token(ROOT),
        Some(body),
        None,
    )
    .await
}

fn create(text: &str) -> J {
    json!({"query": format!("CREATE (f:Fact {{text: '{text}'}}) RETURN f.owner AS owner")})
}

/// A well-formed session token that was never issued.
fn unknown_session(i: usize) -> String {
    format!("bms_{i:016x}_{}", "0".repeat(48))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_person_signs_in_works_and_signs_out() {
    let s = server(false, vec![]).await;
    let app = &s.app;
    let r = add_user(
        app,
        json!({"username": "ana", "display_name": "Ana Lima", "teams": ["sre"], "password": PW}),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.json);
    assert_eq!(r.json["role"], "member");
    assert!(r.json.get("password_hash").is_none(), "{}", r.json);

    // Unknown person and wrong password get the same answer.
    for (u, p) in [("ana", "not the password"), ("nobody", PW)] {
        let r = login(app, u, p).await;
        assert_eq!((r.status, r.code()), (401, Some("UNAUTHENTICATED")));
        assert!(r.json["error"]["message"]
            .as_str()
            .unwrap()
            .contains(LOGIN_REFUSED));
        assert!(r.session().is_none());
    }

    let r = login(app, "ana", PW).await;
    assert_eq!(r.status, 200, "{}", r.json);
    assert_eq!(r.json["display_name"], "Ana Lima");
    let cookie = r.set_cookie.join("\n");
    assert!(cookie.contains("HttpOnly") && cookie.contains("SameSite=Strict"));
    assert!(!cookie.contains("Secure"), "plain HTTP: {cookie}");
    let session = r.session().unwrap();

    // The cookie acts as the person.
    let r = call(app, "GET", "/v1/auth/me", As::Cookie(&session), None, None).await;
    assert_eq!(r.status, 200, "{}", r.json);
    assert_eq!(r.json["principal"], "ana");
    assert_eq!(r.json["role"], "member");
    assert_eq!(r.json["session"]["display_name"], "Ana Lima");
    let r = call(
        app,
        "POST",
        "/v1/cypher",
        As::Cookie(&session),
        Some(create("from the console")),
        None,
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.json);
    assert_eq!(r.json["rows"], json!([["ana"]]));

    // People are managed by administrators only.
    let r = call(
        app,
        "GET",
        "/v1/admin/users",
        As::Cookie(&session),
        None,
        None,
    )
    .await;
    assert_eq!((r.status, r.code()), (403, Some("FORBIDDEN")));
    let r = call(app, "GET", "/v1/admin/users", As::Token(ROOT), None, None).await;
    assert_eq!(r.status, 200, "{}", r.json);
    assert_eq!(r.json["users"][0]["username"], "ana");
    assert_eq!(r.json["roles"].as_array().unwrap().len(), 4);

    // Signing out ends the session and clears the cookie.
    let r = call(
        app,
        "POST",
        "/v1/auth/logout",
        As::Cookie(&session),
        None,
        None,
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.json);
    assert!(r.clears_cookie(), "{:?}", r.set_cookie);
    let r = call(app, "GET", "/v1/auth/me", As::Cookie(&session), None, None).await;
    assert_eq!(r.status, 401, "{}", r.json);
    assert!(r.clears_cookie(), "{:?}", r.set_cookie);
    s.engine.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn five_failures_lock_the_account_over_http() {
    let s = server(false, vec![]).await;
    let app = &s.app;
    add_user(app, json!({"username": "ana", "password": PW})).await;
    for _ in 0..MAX_FAILED_LOGINS {
        assert_eq!(login(app, "ana", "not the password").await.status, 401);
    }
    // Locked: the right password gets the same refusal.
    let r = login(app, "ana", PW).await;
    assert_eq!((r.status, r.code()), (401, Some("UNAUTHENTICATED")));
    let r = call(app, "GET", "/v1/admin/users", As::Token(ROOT), None, None).await;
    assert_eq!(r.json["users"][0]["locked"], true);
    // An administrator's password reset opens it again.
    let r = call(
        app,
        "POST",
        "/v1/admin/users/ana/password",
        As::Token(ROOT),
        Some(json!({"password": "a brand new passphrase"})),
        None,
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.json);
    assert_eq!(r.json["locked"], false);
    assert_eq!(
        login(app, "ana", "a brand new passphrase").await.status,
        200
    );
    s.engine.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn roles_and_disabling_apply_to_sessions_and_tokens() {
    let s = server(false, vec![]).await;
    let app = &s.app;
    add_user(
        app,
        json!({"username": "ana", "teams": ["sre"], "password": PW}),
    )
    .await;
    let session = login(app, "ana", PW).await.session().unwrap();

    // A person's own agent token: named after them, never wider than them.
    let r = call(
        app,
        "POST",
        "/v1/me/tokens",
        As::Cookie(&session),
        Some(json!({"name": "laptop"})),
        None,
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.json);
    assert_eq!(r.json["record"]["name"], "ana.laptop");
    assert_eq!(r.json["record"]["owner"], "ana");
    let token = r.json["token"].as_str().unwrap().to_string();
    let id = r.json["record"]["id"].as_str().unwrap().to_string();
    let r = call(
        app,
        "POST",
        "/v1/me/tokens",
        As::Cookie(&session),
        Some(json!({"name": "x", "admin": true})),
        None,
    )
    .await;
    assert_eq!((r.status, r.code()), (403, Some("FORBIDDEN")));
    let r = call(
        app,
        "GET",
        "/v1/me/tokens",
        As::Cookie(&session),
        None,
        None,
    )
    .await;
    assert_eq!(r.json["tokens"].as_array().unwrap().len(), 1);
    // The token API needs a session, not a token.
    let r = call(app, "GET", "/v1/me/tokens", As::Token(&token), None, None).await;
    assert_eq!(r.status, 401, "{}", r.json);
    let r = call(
        app,
        "POST",
        "/v1/cypher",
        As::Token(&token),
        Some(create("t")),
        None,
    )
    .await;
    assert_eq!(r.json["rows"], json!([["ana"]]));

    // Read-only: the session and the token both stop writing.
    let r = call(
        app,
        "PATCH",
        "/v1/admin/users/ana",
        As::Token(ROOT),
        Some(json!({"role": "read-only"})),
        None,
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.json);
    for who in [As::Cookie(&session), As::Token(&token)] {
        let r = call(app, "POST", "/v1/cypher", who, Some(create("no")), None).await;
        assert_eq!((r.status, r.code()), (403, Some("FORBIDDEN")), "{}", r.json);
    }
    let r = call(
        app,
        "POST",
        "/v1/cypher",
        As::Cookie(&session),
        Some(json!({"query": "MATCH (f:Fact) RETURN count(f) AS n"})),
        None,
    )
    .await;
    assert_eq!(r.status, 200, "reads still work: {}", r.json);

    // Disabled: sessions end, tokens stop working, sign-in is refused.
    let r = call(
        app,
        "PATCH",
        "/v1/admin/users/ana",
        As::Token(ROOT),
        Some(json!({"disabled": true})),
        None,
    )
    .await;
    assert_eq!(r.json["sessions_ended"], 1, "{}", r.json);
    assert_eq!(
        call(app, "GET", "/v1/auth/me", As::Cookie(&session), None, None)
            .await
            .status,
        401
    );
    assert_eq!(
        call(
            app,
            "POST",
            "/v1/cypher",
            As::Token(&token),
            Some(create("n")),
            None
        )
        .await
        .status,
        401
    );
    assert_eq!(login(app, "ana", PW).await.status, 401);

    // Enabled again, an administrator can revoke all of a person's tokens.
    call(
        app,
        "PATCH",
        "/v1/admin/users/ana",
        As::Token(ROOT),
        Some(json!({"disabled": false, "role": "member"})),
        None,
    )
    .await;
    assert_eq!(
        call(
            app,
            "POST",
            "/v1/cypher",
            As::Token(&token),
            Some(create("y")),
            None
        )
        .await
        .status,
        200
    );
    let r = call(
        app,
        "DELETE",
        "/v1/admin/users/ana/tokens",
        As::Token(ROOT),
        None,
        None,
    )
    .await;
    assert_eq!(r.json["revoked"][0]["id"], id.as_str(), "{}", r.json);
    assert_eq!(
        call(
            app,
            "POST",
            "/v1/cypher",
            As::Token(&token),
            Some(create("z")),
            None
        )
        .await
        .status,
        401
    );

    // An administrator cannot lock themselves out.
    add_user(
        app,
        json!({"username": "boss", "role": "admin", "password": PW}),
    )
    .await;
    let boss = login(app, "boss", PW).await.session().unwrap();
    let r = call(
        app,
        "PATCH",
        "/v1/admin/users/boss",
        As::Cookie(&boss),
        Some(json!({"role": "member"})),
        None,
    )
    .await;
    assert_eq!((r.status, r.code()), (403, Some("FORBIDDEN")), "{}", r.json);
    s.engine.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stale_cookie_falls_back_to_anonymous_and_is_cleared() {
    let s = server(true, vec![]).await;
    let r = call(
        &s.app,
        "POST",
        "/v1/cypher",
        As::Cookie(&unknown_session(1)),
        Some(create("anon")),
        None,
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.json);
    assert_eq!(r.json["rows"], json!([["local"]]));
    assert!(r.clears_cookie(), "{:?}", r.set_cookie);
    // A cookie that is not a session at all is left alone.
    let r = call(
        &s.app,
        "POST",
        "/v1/cypher",
        As::Cookie("something-else"),
        Some(create("anon")),
        None,
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.json);
    assert!(r.set_cookie.is_empty());
    s.engine.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stale_cookies_do_not_lock_out_valid_sessions_on_the_same_address() {
    let s = server(false, vec![]).await;
    let app = &s.app;
    add_user(app, json!({"username": "ana", "password": PW})).await;
    let session = login(app, "ana", PW).await.session().unwrap();
    let office = Some("203.0.113.7");
    assert_eq!(
        call(
            app,
            "GET",
            "/v1/auth/me",
            As::Cookie(&session),
            None,
            office
        )
        .await
        .status,
        200
    );
    // One tab polling with an ended session: a few bucket reads, and the
    // misses are remembered, so the address's budget is barely touched.
    let stale = unknown_session(7);
    for _ in 0..50 {
        let r = call(app, "GET", "/v1/auth/me", As::Cookie(&stale), None, office).await;
        assert_eq!(r.status, 401, "{}", r.json);
    }
    // Someone sending many unknown sessions gets rate limited…
    let mut limited = false;
    for i in 0..40 {
        let r = call(
            app,
            "GET",
            "/v1/auth/me",
            As::Cookie(&unknown_session(100 + i)),
            None,
            office,
        )
        .await;
        limited |= r.status == 429;
    }
    assert!(limited);
    // …but a signed-in person at the same address keeps working.
    for _ in 0..5 {
        let r = call(
            app,
            "GET",
            "/v1/auth/me",
            As::Cookie(&session),
            None,
            office,
        )
        .await;
        assert_eq!(r.status, 200, "{}", r.json);
    }
    s.engine.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn config_tokens_for_a_person_follow_that_person() {
    let s = server(
        false,
        vec![TokenConfig {
            token: "ana-static".into(),
            principal: "ana".into(),
            teams: vec![],
            company: true,
            admin: true,
            partitions: vec![],
        }],
    )
    .await;
    let app = &s.app;
    // No such person yet: the entry works as configured.
    let r = call(
        app,
        "GET",
        "/v1/auth/me",
        As::Token("ana-static"),
        None,
        None,
    )
    .await;
    assert_eq!(r.json["admin"], true, "{}", r.json);
    // Once `ana` is a read-only person, the entry is held to that.
    UserStore::new(s.store.clone())
        .create(NewUser {
            username: "ana".into(),
            role: bamboo_core::model::Role::ReadOnly,
            password: PW.into(),
            ..NewUser::default()
        })
        .await
        .unwrap();
    // (The admin API forgets cached people at once; another gateway sees
    // a new person within a few seconds.)
    tokio::time::sleep(Duration::from_millis(5_200)).await;
    let r = call(
        app,
        "GET",
        "/v1/auth/me",
        As::Token("ana-static"),
        None,
        None,
    )
    .await;
    assert_eq!(r.json["admin"], false, "{}", r.json);
    assert_eq!(r.json["read_only"], true, "{}", r.json);
    assert_eq!(r.json["company"], false, "{}", r.json);
    let r = call(
        app,
        "PATCH",
        "/v1/admin/users/ana",
        As::Token(ROOT),
        Some(json!({"disabled": true})),
        None,
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.json);
    let r = call(
        app,
        "GET",
        "/v1/auth/me",
        As::Token("ana-static"),
        None,
        None,
    )
    .await;
    assert_eq!(r.status, 401, "{}", r.json);
    s.engine.close().await.unwrap();
}
