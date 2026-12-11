// SPDX-License-Identifier: Elastic-2.0
//! Public HTTPS and OAuth sign-in for remote MCP clients.

use axum::body::Body;
use bamboo_core::config::{BambooConfig, GatewayConfig, TokenConfig};
use bamboo_engine::writer::WriterIdentity;
use bamboo_engine::Engine;
use bamboo_gateway::auth::Authenticator;
use bamboo_gateway::http::{app, AppState};
use bamboo_gateway::metrics::Metrics;
use bamboo_gateway::oauth::{pkce_challenge, OAuth};
use bamboo_gateway::router::Router;
use bamboo_storage::tokens::TokenStore;
use http_body_util::BodyExt;
use serde_json::{json, Value as J};
use slatedb::object_store::memory::InMemory;
use slatedb::object_store::ObjectStore;
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;

const PUBLIC: &str = "https://memory.example.com";
const VERIFIER: &str = "a-very-long-pkce-code-verifier-that-is-at-least-43-characters";

async fn engine(store: &Arc<dyn ObjectStore>) -> (Arc<Engine>, BambooConfig) {
    let mut c = BambooConfig::in_memory();
    c.engine.default_vec_dims = 4;
    let e = Engine::open_writers(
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
    (Arc::new(e), c)
}

fn state(
    store: &Arc<dyn ObjectStore>,
    engine: Arc<Engine>,
    c: &BambooConfig,
    oauth: bool,
) -> AppState {
    let gw = GatewayConfig {
        allow_anonymous: false,
        public_url: PUBLIC.into(),
        tokens: vec![TokenConfig {
            token: "alice-token".into(),
            principal: "alice".into(),
            teams: vec!["ops".into()],
            company: true,
            admin: true,
            partitions: vec![],
        }],
        ..GatewayConfig::default()
    };
    let router = Router::new(
        Some(engine),
        Some(store.clone()),
        c.engine.partitions.clone(),
        vec![],
        String::new(),
    );
    AppState {
        svc: Arc::new(router),
        auth: Arc::new(
            Authenticator::from_config(&gw).with_issued_tokens_ttl(store.clone(), Duration::ZERO),
        ),
        metrics: Arc::new(Metrics::default()),
        embedder: None,
        oauth: oauth.then(|| Arc::new(OAuth::new(store.clone(), PUBLIC, false))),
        oidc: None,
        info: Default::default(),
    }
}

struct Resp {
    status: u16,
    headers: axum::http::HeaderMap,
    body: String,
}

impl Resp {
    fn json(&self) -> J {
        serde_json::from_str(&self.body).unwrap_or(J::Null)
    }
    fn location(&self) -> String {
        self.headers
            .get("location")
            .map(|v| v.to_str().unwrap().to_string())
            .unwrap_or_default()
    }
}

async fn send(
    app: &axum::Router,
    method: &str,
    uri: &str,
    ctype: Option<&str>,
    body: String,
    auth: Option<&str>,
) -> Resp {
    let mut b = axum::http::Request::builder().method(method).uri(uri);
    if let Some(c) = ctype {
        b = b.header("content-type", c);
    }
    if let Some(t) = auth {
        b = b.header("authorization", format!("Bearer {t}"));
    }
    let resp = app
        .clone()
        .oneshot(b.body(Body::from(body)).unwrap())
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let headers = resp.headers().clone();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    Resp {
        status,
        headers,
        body: String::from_utf8_lossy(&bytes).into(),
    }
}

fn form(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| {
            format!(
                "{k}={}",
                percent_encoding::utf8_percent_encode(v, percent_encoding::NON_ALPHANUMERIC)
            )
        })
        .collect::<Vec<_>>()
        .join("&")
}

fn query_param(url: &str, key: &str) -> Option<String> {
    let q = url.split_once('?')?.1;
    q.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        (k == key).then(|| {
            percent_encoding::percent_decode_str(v)
                .decode_utf8_lossy()
                .into_owned()
        })
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remote_mcp_client_signs_in_with_oauth() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let (engine, c) = engine(&store).await;
    let app = app(state(&store, engine.clone(), &c, true));
    const FORM: Option<&str> = Some("application/x-www-form-urlencoded");
    const JSON: Option<&str> = Some("application/json");

    // 1. The client finds out how to sign in.
    let r = send(
        &app,
        "POST",
        "/mcp",
        JSON,
        json!({"jsonrpc": "2.0", "id": 1, "method": "ping"}).to_string(),
        None,
    )
    .await;
    assert_eq!(r.status, 401);
    let challenge = r.headers["www-authenticate"].to_str().unwrap();
    assert!(
        challenge.contains(&format!(
            "resource_metadata=\"{PUBLIC}/.well-known/oauth-protected-resource/mcp\""
        )),
        "{challenge}"
    );
    let pr = send(
        &app,
        "GET",
        "/.well-known/oauth-protected-resource/mcp",
        None,
        String::new(),
        None,
    )
    .await
    .json();
    assert_eq!(pr["resource"], format!("{PUBLIC}/mcp"));
    assert_eq!(pr["authorization_servers"], json!([PUBLIC]));
    let md = send(
        &app,
        "GET",
        "/.well-known/oauth-authorization-server",
        None,
        String::new(),
        None,
    )
    .await
    .json();
    assert_eq!(md["issuer"], PUBLIC);
    assert_eq!(md["code_challenge_methods_supported"], json!(["S256"]));
    assert_eq!(md["token_endpoint"], format!("{PUBLIC}/oauth/token"));

    // 2. It registers itself.
    let cb = "https://chatgpt.com/connector/oauth/cb";
    let reg = send(
        &app,
        "POST",
        "/oauth/register",
        JSON,
        json!({"client_name": "ChatGPT <script>", "redirect_uris": [cb]}).to_string(),
        None,
    )
    .await;
    assert_eq!(reg.status, 201, "{}", reg.body);
    let client_id = reg.json()["client_id"].as_str().unwrap().to_string();
    for bad in [
        json!({"redirect_uris": ["javascript:alert(1)"]}),
        json!({"redirect_uris": []}),
        json!({"redirect_uris": ["http://evil.example/cb"]}),
    ] {
        let r = send(&app, "POST", "/oauth/register", JSON, bad.to_string(), None).await;
        assert_eq!(
            (r.status, r.json()["error"].as_str()),
            (400, Some("invalid_redirect_uri")),
            "{bad}"
        );
    }

    // 3. The person sees Bamboo's sign-in page.
    let challenge = pkce_challenge(VERIFIER);
    let authz = |redirect: &str| {
        format!(
            "/oauth/authorize?{}",
            form(&[
                ("response_type", "code"),
                ("client_id", &client_id),
                ("redirect_uri", redirect),
                ("state", "xyz"),
                ("code_challenge", &challenge),
                ("code_challenge_method", "S256"),
                ("scope", "memory"),
            ])
        )
    };
    let page = send(&app, "GET", &authz(cb), None, String::new(), None).await;
    assert_eq!(page.status, 200);
    assert!(
        page.body
            .contains("Allow ChatGPT &lt;script&gt; to use your Bamboo memory?"),
        "{}",
        page.body
    );
    assert!(!page.body.contains("<script>"));
    assert_eq!(page.headers["x-frame-options"], "DENY");
    // Browsers apply form-action to the redirect after Allow/Deny.
    let csp = page.headers["content-security-policy"].to_str().unwrap();
    assert!(
        csp.contains("form-action 'self' https://chatgpt.com;"),
        "{csp}"
    );
    let wrong = send(
        &app,
        "GET",
        &authz("https://evil.example/cb"),
        None,
        String::new(),
        None,
    )
    .await;
    assert_eq!(
        wrong.status, 400,
        "a bad redirect_uri is never redirected to"
    );
    let no_pkce = send(
        &app,
        "GET",
        &format!(
            "/oauth/authorize?{}",
            form(&[
                ("response_type", "code"),
                ("client_id", &client_id),
                ("redirect_uri", cb),
                ("state", "s")
            ])
        ),
        None,
        String::new(),
        None,
    )
    .await;
    assert_eq!(no_pkce.status, 302);
    assert_eq!(
        query_param(&no_pkce.location(), "error").as_deref(),
        Some("invalid_request")
    );

    let submit = |token: &str, action: &str| {
        form(&[
            ("response_type", "code"),
            ("client_id", &client_id),
            ("redirect_uri", cb),
            ("state", "xyz"),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
            ("scope", "memory"),
            ("token", token),
            ("action", action),
        ])
    };
    let bad = send(
        &app,
        "POST",
        "/oauth/authorize",
        FORM,
        submit("nope", "allow"),
        None,
    )
    .await;
    assert_eq!(bad.status, 401);
    assert!(bad.body.contains("not accepted"));
    let denied = send(
        &app,
        "POST",
        "/oauth/authorize",
        FORM,
        submit("", "deny"),
        None,
    )
    .await;
    assert_eq!(
        query_param(&denied.location(), "error").as_deref(),
        Some("access_denied")
    );
    let ok = send(
        &app,
        "POST",
        "/oauth/authorize",
        FORM,
        submit("alice-token", "allow"),
        None,
    )
    .await;
    assert_eq!(ok.status, 302, "{}", ok.body);
    let loc = ok.location();
    assert!(loc.starts_with(cb), "{loc}");
    assert_eq!(query_param(&loc, "state").as_deref(), Some("xyz"));
    let code = query_param(&loc, "code").unwrap();

    // 4. The client trades the code; a wrong verifier spends it.
    let exchange = |code: &str, verifier: &str| {
        form(&[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("client_id", &client_id),
            ("redirect_uri", cb),
            ("code_verifier", verifier),
        ])
    };
    let t = send(
        &app,
        "POST",
        "/oauth/token",
        FORM,
        exchange(&code, &"x".repeat(50)),
        None,
    )
    .await;
    assert_eq!(
        (t.status, t.json()["error"].as_str()),
        (400, Some("invalid_grant"))
    );
    let t = send(
        &app,
        "POST",
        "/oauth/token",
        FORM,
        exchange(&code, VERIFIER),
        None,
    )
    .await;
    assert_eq!(
        t.json()["error"],
        "invalid_grant",
        "a spent code never works"
    );

    let code = query_param(
        &send(
            &app,
            "POST",
            "/oauth/authorize",
            FORM,
            submit("alice-token", "allow"),
            None,
        )
        .await
        .location(),
        "code",
    )
    .unwrap();
    let t = send(
        &app,
        "POST",
        "/oauth/token",
        FORM,
        exchange(&code, VERIFIER),
        None,
    )
    .await;
    assert_eq!(t.status, 200, "{}", t.body);
    assert_eq!(t.headers["cache-control"], "no-store");
    let access = t.json()["access_token"].as_str().unwrap().to_string();
    assert!(access.starts_with("bmb_"));
    let again = send(
        &app,
        "POST",
        "/oauth/token",
        FORM,
        exchange(&code, VERIFIER),
        None,
    )
    .await;
    assert_eq!(again.json()["error"], "invalid_grant");

    // 5. The new token works on /mcp, as alice, and is not an admin.
    let call = |id: i64, name: &str, args: J| {
        json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {"name": name, "arguments": args}}).to_string()
    };
    let saved = send(
        &app,
        "POST",
        "/mcp",
        JSON,
        call(2, "remember", json!({"text": "Signed in from the cloud"})),
        Some(&access),
    )
    .await
    .json();
    let id = saved["result"]["structuredContent"]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let owner = send(&app, "POST", "/v1/cypher", JSON, json!({"query": "MATCH (f:Fact) WHERE id(f) = $id RETURN f.owner AS o", "params": {"id": id}}).to_string(), Some("alice-token")).await.json();
    assert_eq!(owner["rows"], json!([["alice"]]));
    let records = TokenStore::new(store.clone()).list().await.unwrap();
    let rec = records
        .iter()
        .find(|r| r.name.starts_with("oauth-chatgpt-script-"))
        .unwrap();
    assert_eq!(
        (rec.principal.as_str(), rec.admin, rec.company),
        ("alice", false, true)
    );
    assert_eq!(rec.teams, vec!["ops"]);

    // Revoking it cuts the cloud client off.
    TokenStore::new(store.clone())
        .revoke(&rec.id)
        .await
        .unwrap();
    let r = send(
        &app,
        "POST",
        "/mcp",
        JSON,
        call(3, "recall", json!({"query": "cloud"})),
        Some(&access),
    )
    .await;
    assert_eq!(r.status, 401);
    engine.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sign_in_is_off_without_oauth() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let (engine, c) = engine(&store).await;
    let app = app(state(&store, engine.clone(), &c, false));
    let r = send(
        &app,
        "GET",
        "/.well-known/oauth-authorization-server",
        None,
        String::new(),
        None,
    )
    .await;
    assert_eq!(r.status, 404);
    let r = send(
        &app,
        "POST",
        "/mcp",
        Some("application/json"),
        "{}".into(),
        None,
    )
    .await;
    assert_eq!(r.headers["www-authenticate"], "Bearer realm=\"bamboo\"");
    engine.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn https_with_a_certificate() {
    let dir = tempfile::tempdir().unwrap();
    let ck = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let (cert, key) = (dir.path().join("cert.pem"), dir.path().join("key.pem"));
    std::fs::write(&cert, ck.cert.pem()).unwrap();
    std::fs::write(&key, ck.key_pair.serialize_pem()).unwrap();
    let tls = bamboo_gateway::tls::load(cert.to_str().unwrap(), key.to_str().unwrap()).unwrap();

    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let (engine, c) = engine(&store).await;
    let st = state(&store, engine.clone(), &c, false);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(bamboo_gateway::tls::serve_https(listener, st, tls, async {
        let _ = rx.await;
    }));

    let client = reqwest::Client::builder()
        .add_root_certificate(reqwest::Certificate::from_pem(ck.cert.pem().as_bytes()).unwrap())
        .no_proxy()
        .build()
        .unwrap();
    let url = format!("https://localhost:{port}");
    let r = client.get(format!("{url}/v1/health")).send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.version(), reqwest::Version::HTTP_2, "ALPN offers h2");
    let r = client
        .post(format!("{url}/v1/remember"))
        .bearer_auth("alice-token")
        .json(&json!({"text": "served over TLS"}))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);

    // Plain HTTP to the TLS port gets nowhere.
    let plain = reqwest::Client::builder().no_proxy().build().unwrap();
    assert!(plain
        .get(format!("http://localhost:{port}/v1/health"))
        .send()
        .await
        .is_err());
    tx.send(()).unwrap();
    server.await.unwrap().unwrap();

    // Bad files are explained.
    let other = rcgen::generate_simple_self_signed(vec!["x".to_string()]).unwrap();
    std::fs::write(&key, other.key_pair.serialize_pem()).unwrap();
    let e = bamboo_gateway::tls::load(cert.to_str().unwrap(), key.to_str().unwrap()).unwrap_err();
    assert!(e.to_string().contains("do not match"), "{e}");
    let e = bamboo_gateway::tls::load("/nope.pem", key.to_str().unwrap()).unwrap_err();
    assert!(e.to_string().contains("/nope.pem"), "{e}");
    std::fs::write(&cert, "not a pem").unwrap();
    let e = bamboo_gateway::tls::load(cert.to_str().unwrap(), key.to_str().unwrap()).unwrap_err();
    assert!(e.to_string().contains("no certificate"), "{e}");
    engine.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sign_in_rejects_bad_requests() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let (engine, c) = engine(&store).await;
    let app = app(state(&store, engine.clone(), &c, true));
    const FORM: Option<&str> = Some("application/x-www-form-urlencoded");
    let r = send(
        &app,
        "POST",
        "/oauth/register",
        Some("application/json"),
        "{nope".into(),
        None,
    )
    .await;
    assert_eq!(r.json()["error"], "invalid_client_metadata");
    let r = send(
        &app,
        "GET",
        "/oauth/authorize?client_id=bmc_0000000000000000&redirect_uri=https://x/cb",
        None,
        String::new(),
        None,
    )
    .await;
    assert_eq!(r.status, 400);
    assert!(r.body.contains("Unknown client_id"));
    let reg = send(
        &app,
        "POST",
        "/oauth/register",
        Some("application/json"),
        json!({"redirect_uris": ["https://app.example/cb"]}).to_string(),
        None,
    )
    .await
    .json();
    let id = reg["client_id"].as_str().unwrap();
    assert_eq!(reg["client_name"], "MCP client");
    let r = send(&app, "GET", &format!("/oauth/authorize?response_type=token&client_id={id}&redirect_uri=https://app.example/cb&state=s"), None, String::new(), None).await;
    assert_eq!(
        query_param(&r.location(), "error").as_deref(),
        Some("unsupported_response_type")
    );
    for (body, err) in [
        (
            form(&[("grant_type", "client_credentials")]),
            "unsupported_grant_type",
        ),
        (
            form(&[
                ("grant_type", "authorization_code"),
                ("code_verifier", "short"),
            ]),
            "invalid_request",
        ),
        (
            form(&[
                ("grant_type", "authorization_code"),
                ("code", "bmo_x"),
                ("code_verifier", VERIFIER),
            ]),
            "invalid_grant",
        ),
    ] {
        let r = send(&app, "POST", "/oauth/token", FORM, body, None).await;
        assert_eq!((r.status, r.json()["error"].as_str()), (400, Some(err)));
    }
    // A code is bound to the client that asked for it.
    let challenge = pkce_challenge(VERIFIER);
    let ok = send(
        &app,
        "POST",
        "/oauth/authorize",
        FORM,
        form(&[
            ("response_type", "code"),
            ("client_id", id),
            ("redirect_uri", "https://app.example/cb"),
            ("code_challenge", &challenge),
            ("code_challenge_method", "S256"),
            ("token", "alice-token"),
            ("action", "allow"),
        ]),
        None,
    )
    .await;
    let code = query_param(&ok.location(), "code").unwrap();
    let r = send(
        &app,
        "POST",
        "/oauth/token",
        FORM,
        form(&[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("client_id", "bmc_1111111111111111"),
            ("redirect_uri", "https://app.example/cb"),
            ("code_verifier", VERIFIER),
        ]),
        None,
    )
    .await;
    assert_eq!(r.json()["error"], "invalid_grant");
    let pr = send(
        &app,
        "GET",
        "/.well-known/oauth-protected-resource",
        None,
        String::new(),
        None,
    )
    .await
    .json();
    assert_eq!(pr["resource"], PUBLIC);
    engine.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn registrations_are_rate_limited_per_address() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let (engine, c) = engine(&store).await;
    let app = app(state(&store, engine.clone(), &c, true));
    let register = |ip: &str| {
        let mut req = axum::http::Request::builder()
            .method("POST")
            .uri("/oauth/register")
            .header("content-type", "application/json")
            .body(Body::from(
                json!({"redirect_uris": ["https://app.example/cb"]}).to_string(),
            ))
            .unwrap();
        let addr: std::net::SocketAddr = format!("{ip}:5000").parse().unwrap();
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(addr));
        let app = app.clone();
        async move { app.oneshot(req).await.unwrap().status().as_u16() }
    };
    let mut codes = Vec::new();
    for _ in 0..7 {
        codes.push(register("203.0.113.5").await);
    }
    assert_eq!(codes, [201, 201, 201, 201, 201, 429, 429]);
    assert_eq!(
        register("198.51.100.7").await,
        201,
        "other addresses are unaffected"
    );
    engine.close().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_person_connects_an_agent_with_a_password() {
    use bamboo_storage::users::{NewUser, UserChange, UserStore};
    const FORM: Option<&str> = Some("application/x-www-form-urlencoded");
    const JSON: Option<&str> = Some("application/json");
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let (engine, c) = engine(&store).await;
    let app = app(state(&store, engine.clone(), &c, true));
    let users = UserStore::new(store.clone());
    users
        .create(NewUser {
            username: "ana".into(),
            role: bamboo_core::Role::ReadOnly,
            teams: vec!["sre".into()],
            password: "correct horse battery".into(),
            ..NewUser::default()
        })
        .await
        .unwrap();

    let cb = "https://chatgpt.com/connector/oauth/cb";
    let reg = send(
        &app,
        "POST",
        "/oauth/register",
        JSON,
        json!({"client_name": "ChatGPT", "redirect_uris": [cb]}).to_string(),
        None,
    )
    .await;
    let client_id = reg.json()["client_id"].as_str().unwrap().to_string();
    let challenge = pkce_challenge(VERIFIER);
    let base = [
        ("response_type", "code"),
        ("client_id", client_id.as_str()),
        ("redirect_uri", cb),
        ("state", "xyz"),
        ("code_challenge", challenge.as_str()),
        ("code_challenge_method", "S256"),
        ("scope", "memory"),
    ];
    let page = send(
        &app,
        "GET",
        &format!("/oauth/authorize?{}", form(&base)),
        None,
        String::new(),
        None,
    )
    .await;
    assert_eq!(page.status, 200);
    assert!(
        page.body.contains("name=\"username\"") && page.body.contains("name=\"password\""),
        "the page offers password sign-in"
    );
    assert!(page.body.contains("name=\"token\""), "tokens still work");

    let submit = |username: &str, password: &str| {
        let mut pairs = base.to_vec();
        pairs.extend([
            ("username", username),
            ("password", password),
            ("action", "allow"),
        ]);
        form(&pairs)
    };
    for (who, pw) in [
        ("ana", "wrong password!!"),
        ("nobody", "correct horse battery"),
    ] {
        let r = send(
            &app,
            "POST",
            "/oauth/authorize",
            FORM,
            submit(who, pw),
            None,
        )
        .await;
        assert_eq!(r.status, 401, "{who}");
        assert!(r.body.contains("wrong username or password"), "{}", r.body);
        assert!(!r.body.contains(pw), "the password is never echoed");
    }

    let ok = send(
        &app,
        "POST",
        "/oauth/authorize",
        FORM,
        submit("ana", "correct horse battery"),
        None,
    )
    .await;
    assert_eq!(ok.status, 302, "{}", ok.body);
    let code = query_param(&ok.location(), "code").unwrap();
    let t = send(
        &app,
        "POST",
        "/oauth/token",
        FORM,
        form(&[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("client_id", &client_id),
            ("redirect_uri", cb),
            ("code_verifier", VERIFIER),
        ]),
        None,
    )
    .await;
    assert_eq!(t.status, 200, "{}", t.body);
    let access = t.json()["access_token"].as_str().unwrap().to_string();

    // The token is Ana's: her principal, teams and read-only role.
    let me = send(
        &app,
        "GET",
        "/v1/auth/me",
        None,
        String::new(),
        Some(&access),
    )
    .await;
    assert_eq!(me.status, 200, "{}", me.body);
    assert_eq!(me.json()["principal"], "ana");
    assert_eq!(me.json()["teams"], json!(["sre"]));
    assert_eq!(me.json()["role"], "read-only");
    let rec = TokenStore::new(store.clone())
        .list()
        .await
        .unwrap()
        .into_iter()
        .find(|t| t.principal == "ana")
        .unwrap();
    assert_eq!(rec.owner.as_deref(), Some("ana"));

    // Disabling Ana stops the agent's token.
    users
        .change(
            "ana",
            &UserChange {
                disabled: Some(true),
                ..UserChange::default()
            },
        )
        .await
        .unwrap();
    let me = send(
        &app,
        "GET",
        "/v1/auth/me",
        None,
        String::new(),
        Some(&access),
    )
    .await;
    assert_eq!(me.status, 401, "{}", me.body);
    // …and so does connecting another agent with her password.
    let r = send(
        &app,
        "POST",
        "/oauth/authorize",
        FORM,
        submit("ana", "correct horse battery"),
        None,
    )
    .await;
    assert_eq!(r.status, 401, "{}", r.body);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn agent_password_sign_in_locks_out_and_limits_each_address() {
    use bamboo_storage::users::{NewUser, UserStore};
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let (engine, c) = engine(&store).await;
    let app = app(state(&store, engine.clone(), &c, true));
    for name in ["ana", "ben"] {
        UserStore::new(store.clone())
            .create(NewUser {
                username: name.into(),
                password: "correct horse battery".into(),
                ..NewUser::default()
            })
            .await
            .unwrap();
    }
    let cb = "https://app.example/cb";
    let reg = send(
        &app,
        "POST",
        "/oauth/register",
        Some("application/json"),
        json!({"client_name": "App", "redirect_uris": [cb]}).to_string(),
        None,
    )
    .await;
    let client_id = reg.json()["client_id"].as_str().unwrap().to_string();
    let challenge = pkce_challenge(VERIFIER);
    let attempt = |ip: &str, user: &str, password: &str| {
        let body = form(&[
            ("response_type", "code"),
            ("client_id", client_id.as_str()),
            ("redirect_uri", cb),
            ("state", "s"),
            ("code_challenge", challenge.as_str()),
            ("code_challenge_method", "S256"),
            ("username", user),
            ("password", password),
            ("action", "allow"),
        ]);
        let mut req = axum::http::Request::builder()
            .method("POST")
            .uri("/oauth/authorize")
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from(body))
            .unwrap();
        let addr: std::net::SocketAddr = format!("{ip}:5000").parse().unwrap();
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(addr));
        let app = app.clone();
        async move { app.oneshot(req).await.unwrap().status().as_u16() }
    };
    // Five failed attempts lock Ana's account: then even her password is
    // refused, with the same answer.
    for i in 0..5 {
        let ip = format!("198.51.100.{i}");
        assert_eq!(attempt(&ip, "ana", "not her password").await, 401);
    }
    assert_eq!(
        attempt("198.51.100.9", "ana", "correct horse battery").await,
        401,
        "locked"
    );
    // One address gets a burst of attempts, then 429, whoever they are for.
    let mut codes = Vec::new();
    for _ in 0..12 {
        codes.push(attempt("203.0.113.5", "nobody", "x").await);
    }
    assert!(codes.contains(&429), "{codes:?}");
    assert_eq!(codes[0], 401);
    // Another address and account are unaffected.
    assert_eq!(
        attempt("192.0.2.7", "ben", "correct horse battery").await,
        302,
        "ben signs in"
    );
    engine.close().await.unwrap();
}
