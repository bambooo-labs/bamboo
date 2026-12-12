// SPDX-License-Identifier: Elastic-2.0
//! Company sign-in (OpenID Connect) against a provider that runs inside the
//! test: discovery, the redirect with state, nonce and PKCE, the code
//! exchange, the ID token check, and the Bamboo token the app ends up with.

use axum::body::Body;
use axum::extract::{Form, State};
use axum::routing::{get, post};
use axum::Json;
use bamboo_core::config::{BambooConfig, GatewayConfig, OidcConfig, TokenConfig};
use bamboo_engine::writer::WriterIdentity;
use bamboo_engine::Engine;
use bamboo_gateway::auth::Authenticator;
use bamboo_gateway::http::{app, AppState};
use bamboo_gateway::metrics::Metrics;
use bamboo_gateway::oauth::{base64url, pkce_challenge, OAuth};
use bamboo_gateway::oidc::{base64url_decode, callback_url, Oidc};
use bamboo_gateway::router::Router;
use http_body_util::BodyExt;
use ring::rand::SystemRandom;
use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};
use serde_json::{json, Value as J};
use slatedb::object_store::memory::InMemory;
use slatedb::object_store::ObjectStore;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tower::ServiceExt;

const PUBLIC: &str = "https://memory.example.com";
const CLIENT: &str = "bamboo-at-acme";
const VERIFIER: &str = "a-very-long-pkce-code-verifier-that-is-at-least-43-characters";
const APP_CB: &str = "https://app.example/cb";

/// The test's identity provider.
struct Idp {
    issuer: String,
    key: EcdsaKeyPair,
    /// What the provider remembers between its authorize and token steps.
    nonce: Mutex<String>,
    challenge: Mutex<String>,
    /// Changes made to the next ID token's claims.
    tamper: Mutex<J>,
}

fn now() -> i64 {
    bamboo_core::model::now_micros() / 1_000_000
}

impl Idp {
    fn id_token(&self, claims: &J) -> String {
        let header = base64url(json!({"alg": "ES256", "kid": "k1"}).to_string().as_bytes());
        let body = base64url(claims.to_string().as_bytes());
        let signed = format!("{header}.{body}");
        let sig = self
            .key
            .sign(&SystemRandom::new(), signed.as_bytes())
            .unwrap();
        format!("{signed}.{}", base64url(sig.as_ref()))
    }

    fn claims(&self, nonce: &str) -> J {
        let mut c = json!({
            "iss": self.issuer,
            "aud": CLIENT,
            "sub": "u-123",
            "email": "dana@acme.example",
            "groups": ["eng", "eng", "bad/name", ""],
            "iat": now(),
            "exp": now() + 300,
            "nonce": nonce,
        });
        if let J::Object(t) = &*self.tamper.lock().unwrap() {
            for (k, v) in t {
                c[k] = v.clone();
            }
        }
        c
    }
}

async fn discovery(State(idp): State<Arc<Idp>>) -> Json<J> {
    Json(json!({
        "issuer": idp.issuer,
        "authorization_endpoint": format!("{}/authorize", idp.issuer),
        "token_endpoint": format!("{}/token", idp.issuer),
        "jwks_uri": format!("{}/jwks", idp.issuer),
    }))
}

async fn jwks(State(idp): State<Arc<Idp>>) -> Json<J> {
    let point = idp.key.public_key().as_ref();
    Json(json!({"keys": [
        {"kid": "other", "kty": "oct", "k": "AAAA"},
        {"kid": "k1", "kty": "EC", "crv": "P-256",
         "x": base64url(&point[1..33]), "y": base64url(&point[33..65])},
    ]}))
}

async fn token(
    State(idp): State<Arc<Idp>>,
    Form(f): Form<HashMap<String, String>>,
) -> axum::response::Response {
    use axum::response::IntoResponse;
    let ok = f.get("grant_type").map(String::as_str) == Some("authorization_code")
        && f.get("code").map(String::as_str) == Some("idp-code")
        && f.get("client_id").map(String::as_str) == Some(CLIENT)
        && f.get("client_secret").map(String::as_str) == Some("s3cret")
        && f.get("redirect_uri").map(String::as_str) == Some(&callback_url(PUBLIC))
        && f.get("code_verifier")
            .is_some_and(|v| pkce_challenge(v) == *idp.challenge.lock().unwrap());
    if !ok {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({"error": "invalid_grant"})),
        )
            .into_response();
    }
    let nonce = idp.nonce.lock().unwrap().clone();
    Json(json!({"id_token": idp.id_token(&idp.claims(&nonce)), "token_type": "Bearer"}))
        .into_response()
}

async fn provider() -> Arc<Idp> {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rng = SystemRandom::new();
    let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
    let key =
        EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng).unwrap();
    let idp = Arc::new(Idp {
        issuer: format!("http://{}", l.local_addr().unwrap()),
        key,
        nonce: Mutex::default(),
        challenge: Mutex::default(),
        tamper: Mutex::new(J::Null),
    });
    let routes = axum::Router::new()
        .route("/.well-known/openid-configuration", get(discovery))
        .route("/jwks", get(jwks))
        .route("/token", post(token))
        .with_state(idp.clone());
    tokio::spawn(async move { axum::serve(l, routes).await.unwrap() });
    idp
}

fn oidc_config(idp: &Idp) -> OidcConfig {
    OidcConfig {
        issuer: format!("{}/", idp.issuer),
        client_id: CLIENT.into(),
        client_secret: "s3cret".into(),
        ..OidcConfig::default()
    }
}

async fn bamboo(idp: &Idp) -> axum::Router {
    bamboo_with(oidc_config(idp)).await
}

async fn bamboo_with(oidc: OidcConfig) -> axum::Router {
    bamboo_and_store(oidc).await.0
}

/// The app and its bucket (to read the audit inbox).
async fn bamboo_and_store(oidc: OidcConfig) -> (axum::Router, Arc<dyn ObjectStore>) {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let c = BambooConfig::in_memory();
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
    let gw = GatewayConfig {
        allow_anonymous: false,
        public_url: PUBLIC.into(),
        tokens: vec![TokenConfig {
            token: "root-token".into(),
            principal: "root".into(),
            teams: vec![],
            company: true,
            admin: true,
            partitions: vec![],
        }],
        ..GatewayConfig::default()
    };
    let router = Router::new(
        Some(Arc::new(e)),
        Some(store.clone()),
        c.engine.partitions.clone(),
        vec![],
        String::new(),
    );
    let app = app(AppState {
        svc: Arc::new(router),
        auth: Arc::new(
            Authenticator::from_config(&gw).with_issued_tokens_ttl(store.clone(), Duration::ZERO),
        ),
        metrics: Arc::new(Metrics::default()),
        embedder: None,
        oauth: Some(Arc::new(OAuth::new(store.clone(), PUBLIC, false))),
        oidc: Some(Arc::new(Oidc::new(oidc).unwrap())),
        info: Default::default(),
    });
    (app, store)
}

/// Company sign-in events recorded so far (`action`, `subject`), waiting
/// briefly for the background recordings.
async fn company_events(store: &Arc<dyn ObjectStore>, want: usize) -> Vec<(String, String)> {
    let inbox = bamboo_storage::audit_inbox::AuditInbox::new(store.clone());
    for _ in 0..100 {
        let got: Vec<(String, String)> = inbox
            .pending(1000)
            .await
            .unwrap()
            .into_iter()
            .filter_map(|i| i.event)
            .filter(|e| {
                e.detail
                    .as_deref()
                    .is_some_and(|d| d.contains("company sign-in"))
            })
            .map(|e| (e.action, e.subject.unwrap_or_default()))
            .collect();
        if got.len() >= want {
            return got;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("company sign-in events not recorded");
}

struct Resp {
    status: u16,
    headers: axum::http::HeaderMap,
    body: String,
}

impl Resp {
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
    body: String,
    auth: Option<&str>,
) -> Resp {
    let mut b = axum::http::Request::builder().method(method).uri(uri);
    if method == "POST" || method == "PATCH" {
        b = b.header(
            "content-type",
            if body.starts_with('{') {
                "application/json"
            } else {
                "application/x-www-form-urlencoded"
            },
        );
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

fn enc(pairs: &[(&str, &str)]) -> String {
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

fn param(url: &str, key: &str) -> Option<String> {
    url.split_once('?')?.1.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=')?;
        (k == key).then(|| {
            percent_encoding::percent_decode_str(v)
                .decode_utf8_lossy()
                .into_owned()
        })
    })
}

/// Register an app; returns the OAuth request's query string.
async fn oauth_request(app: &axum::Router) -> String {
    let reg = send(
        app,
        "POST",
        "/oauth/register",
        json!({"client_name": "Notes app", "redirect_uris": [APP_CB]}).to_string(),
        None,
    )
    .await;
    assert_eq!(reg.status, 201, "{}", reg.body);
    let id = serde_json::from_str::<J>(&reg.body).unwrap()["client_id"]
        .as_str()
        .unwrap()
        .to_string();
    enc(&[
        ("response_type", "code"),
        ("client_id", &id),
        ("redirect_uri", APP_CB),
        ("state", "app-state"),
        ("code_challenge", &pkce_challenge(VERIFIER)),
        ("code_challenge_method", "S256"),
        ("scope", "memory"),
    ])
}

/// Start a company sign-in; the provider "signs the person in" and the
/// callback URL it would send the browser to is returned.
async fn at_provider(app: &axum::Router, idp: &Idp, query: &str) -> String {
    let r = send(
        app,
        "GET",
        &format!("/oauth/oidc/start?{query}"),
        String::new(),
        None,
    )
    .await;
    assert!((300..400).contains(&r.status), "{} {}", r.status, r.body);
    let to = r.location();
    assert!(
        to.starts_with(&format!("{}/authorize?", idp.issuer)),
        "{to}"
    );
    assert_eq!(param(&to, "client_id").as_deref(), Some(CLIENT));
    assert_eq!(
        param(&to, "redirect_uri").as_deref(),
        Some(&*callback_url(PUBLIC))
    );
    assert_eq!(param(&to, "scope").as_deref(), Some("openid email profile"));
    assert_eq!(param(&to, "code_challenge_method").as_deref(), Some("S256"));
    *idp.nonce.lock().unwrap() = param(&to, "nonce").unwrap();
    *idp.challenge.lock().unwrap() = param(&to, "code_challenge").unwrap();
    let state = param(&to, "state").unwrap();
    assert!(state.starts_with("bml_"), "{state}");
    format!(
        "/oauth/oidc/callback?{}",
        enc(&[("code", "idp-code"), ("state", &state)])
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_person_signs_in_with_their_company_account() {
    let idp = provider().await;
    let (app, store) = bamboo_and_store(oidc_config(&idp)).await;
    let query = oauth_request(&app).await;

    // The sign-in page offers the company account, and may send the
    // browser to the provider.
    let page = send(
        &app,
        "GET",
        &format!("/oauth/authorize?{query}"),
        String::new(),
        None,
    )
    .await;
    assert_eq!(page.status, 200, "{}", page.body);
    assert!(page.body.contains("Sign in with your company account"));
    assert!(page.body.contains("action=\"/oauth/oidc/start\""));
    let csp = page.headers["content-security-policy"].to_str().unwrap();
    assert!(
        csp.contains(&idp.issuer) && csp.contains("https://app.example"),
        "{csp}"
    );

    let callback = at_provider(&app, &idp, &query).await;
    let back = send(&app, "GET", &callback, String::new(), None).await;
    assert_eq!(back.status, 302, "{}", back.body);
    let to = back.location();
    assert!(to.starts_with(APP_CB), "{to}");
    assert_eq!(param(&to, "state").as_deref(), Some("app-state"));
    let code = param(&to, "code").unwrap();

    // The sign-in cannot be finished twice.
    let again = send(&app, "GET", &callback, String::new(), None).await;
    assert_eq!(again.status, 400);
    assert!(
        again.body.contains("expired or was already used"),
        "{}",
        again.body
    );

    // The app redeems its code for a Bamboo token for dana, in team eng.
    let client_id = param(&format!("?{query}"), "client_id").unwrap();
    let tok = send(
        &app,
        "POST",
        "/oauth/token",
        enc(&[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", APP_CB),
            ("client_id", &client_id),
            ("code_verifier", VERIFIER),
        ]),
        None,
    )
    .await;
    assert_eq!(tok.status, 200, "{}", tok.body);
    let access = serde_json::from_str::<J>(&tok.body).unwrap()["access_token"]
        .as_str()
        .unwrap()
        .to_string();
    let write = |vis: &str| {
        json!({
            "query": "CREATE (f:Fact {text: 'standup at ten', visibility: $v}) RETURN f.owner AS owner",
            "params": {"v": vis},
        })
        .to_string()
    };
    let r = send(&app, "POST", "/v1/cypher", write("team:eng"), Some(&access)).await;
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.body.contains("dana@acme.example"), "{}", r.body);
    let r = send(&app, "POST", "/v1/cypher", write("company"), Some(&access)).await;
    assert_eq!(
        r.status, 200,
        "company sign-in reads company memories: {}",
        r.body
    );
    // Not a member of `ops`, and the bad group names were dropped.
    let r = send(&app, "POST", "/v1/cypher", write("team:ops"), Some(&access)).await;
    assert_eq!(r.status, 403, "{}", r.body);
    assert_eq!(
        company_events(&store, 1).await,
        [("sign_in".to_string(), "dana@acme.example".to_string())]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_provider_saying_no_goes_back_to_the_app() {
    let idp = provider().await;
    let (app, store) = bamboo_and_store(oidc_config(&idp)).await;
    let query = oauth_request(&app).await;
    let callback = at_provider(&app, &idp, &query).await;
    let state = param(&callback, "state").unwrap();
    let r = send(
        &app,
        "GET",
        &format!(
            "/oauth/oidc/callback?{}",
            enc(&[("error", "access_denied"), ("state", &state)])
        ),
        String::new(),
        None,
    )
    .await;
    assert_eq!(r.status, 302);
    let to = r.location();
    assert!(to.starts_with(APP_CB), "{to}");
    assert_eq!(param(&to, "error").as_deref(), Some("access_denied"));
    assert_eq!(param(&to, "state").as_deref(), Some("app-state"));

    // A forged ID token (another audience) is refused at the callback.
    let callback = at_provider(&app, &idp, &query).await;
    *idp.tamper.lock().unwrap() = json!({"aud": "someone-else"});
    let r = send(&app, "GET", &callback, String::new(), None).await;
    assert_eq!(r.status, 401, "{}", r.body);
    assert!(r.body.contains("another client"), "{}", r.body);
    // Both refusals are recorded.
    let ev = company_events(&store, 2).await;
    assert_eq!(ev.len(), 2, "{ev:?}");
    assert!(ev.iter().all(|(a, _)| a == "sign_in_failed"), "{ev:?}");

    // An unknown state, and a start request from an unregistered app.
    let r = send(
        &app,
        "GET",
        "/oauth/oidc/callback?code=x&state=bml_nope",
        String::new(),
        None,
    )
    .await;
    assert_eq!(r.status, 400);
    let r = send(
        &app,
        "GET",
        "/oauth/oidc/start?client_id=nobody&redirect_uri=https%3A%2F%2Fevil.example%2F",
        String::new(),
        None,
    )
    .await;
    assert_eq!(r.status, 400);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn id_tokens_are_checked() {
    let idp = provider().await;
    let oidc = Oidc::new(oidc_config(&idp)).unwrap();
    let t = now();
    let good = idp.claims("n1");
    let who = oidc.verify(&idp.id_token(&good), "n1", t).await.unwrap();
    assert_eq!(who.principal, "dana@acme.example");
    assert_eq!(who.teams, vec!["eng".to_string()]);

    let with = |k: &str, v: J| {
        let mut c = good.clone();
        c[k] = v;
        idp.id_token(&c)
    };
    let cases = [
        (with("aud", json!(["x", CLIENT])), "n1", true),
        (with("aud", json!("x")), "n1", false),
        (with("iss", json!("https://evil.example")), "n1", false),
        (with("exp", json!(t - 120)), "n1", false),
        (with("exp", json!(t - 30)), "n1", true),
        (with("iat", json!(t + 600)), "n1", false),
        (with("email", json!("a/b")), "n1", false),
        (with("email", json!(null)), "n1", false),
        (with("email_verified", json!(false)), "n1", false),
        (with("email_verified", json!("false")), "n1", false),
        (with("email_verified", json!(true)), "n1", true),
        (idp.id_token(&good), "other-nonce", false),
    ];
    for (i, (tok, nonce, ok)) in cases.iter().enumerate() {
        assert_eq!(oidc.verify(tok, nonce, t).await.is_ok(), *ok, "case {i}");
    }

    // The signature must match the provider's key.
    let tok = idp.id_token(&good);
    let (signed, sig) = tok.rsplit_once('.').unwrap();
    let mut bytes = base64url_decode(sig).unwrap();
    bytes[0] ^= 1;
    let forged = format!("{signed}.{}", base64url(&bytes));
    assert!(oidc.verify(&forged, "n1", t).await.is_err());
    // As must the algorithm, and the key id must be published.
    let none = format!(
        "{}.{}.",
        base64url(br#"{"alg":"none","kid":"k1"}"#),
        signed.split_once('.').unwrap().1
    );
    assert!(oidc.verify(&none, "n1", t).await.is_err());
    let unknown = format!(
        "{}.{}",
        base64url(br#"{"alg":"ES256","kid":"gone"}"#),
        tok.split_once('.').unwrap().1
    );
    assert!(oidc.verify(&unknown, "n1", t).await.is_err());
    assert!(oidc.verify("not-a-jwt", "n1", t).await.is_err());
    assert!(base64url_decode("a").is_none());
    assert_eq!(base64url_decode("aGk").unwrap(), b"hi");
}

#[tokio::test]
async fn the_sign_in_page_does_not_wait_for_the_provider() {
    // A provider that accepts connections and never answers.
    let silent = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let app = bamboo_with(OidcConfig {
        issuer: format!("http://{}", silent.local_addr().unwrap()),
        client_id: CLIENT.into(),
        ..OidcConfig::default()
    })
    .await;
    let query = oauth_request(&app).await;
    for _ in 0..2 {
        let r = tokio::time::timeout(
            Duration::from_secs(3),
            send(
                &app,
                "GET",
                &format!("/oauth/authorize?{query}"),
                String::new(),
                None,
            ),
        )
        .await
        .expect("the page waited for the provider");
        assert_eq!(r.status, 200, "{}", r.body);
        assert!(r.body.contains("Sign in with your company account"));
    }
    drop(silent);
}

#[tokio::test]
async fn a_failed_discovery_is_remembered_briefly() {
    let closed = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let issuer = format!("http://{}", closed.local_addr().unwrap());
    drop(closed);
    let oidc = Oidc::new(OidcConfig {
        issuer,
        client_id: CLIENT.into(),
        ..OidcConfig::default()
    })
    .unwrap();
    let first = oidc.discovery().await.unwrap_err();
    let again = oidc.discovery().await.unwrap_err();
    assert_eq!(first.to_string(), again.to_string());
}

#[tokio::test]
async fn starting_sign_ins_is_limited_per_address() {
    let idp = provider().await;
    let app = bamboo(&idp).await;
    let query = oauth_request(&app).await;
    let start = |from: [u8; 4]| {
        let mut req = axum::http::Request::builder()
            .uri(format!("/oauth/oidc/start?{query}"))
            .body(Body::empty())
            .unwrap();
        req.extensions_mut()
            .insert(axum::extract::ConnectInfo(std::net::SocketAddr::from((
                from, 4000,
            ))));
        let app = app.clone();
        async move { app.oneshot(req).await.unwrap().status().as_u16() }
    };
    for _ in 0..10 {
        assert_eq!(start([10, 0, 0, 1]).await, 303);
    }
    assert_eq!(start([10, 0, 0, 1]).await, 429);
    // Another address has its own budget.
    assert_eq!(start([10, 0, 0, 2]).await, 303);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_company_account_that_is_a_person_gets_their_limits() {
    let idp = provider().await;
    let app = bamboo(&idp).await;
    let add = json!({"username": "dana@acme.example", "role": "read-only", "password": "correct horse battery"});
    let r = send(
        &app,
        "POST",
        "/v1/admin/users",
        add.to_string(),
        Some("root-token"),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);

    let query = oauth_request(&app).await;
    let client_id = param(&format!("?{query}"), "client_id").unwrap();
    let redeem = |code: String| {
        enc(&[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", APP_CB),
            ("client_id", &client_id),
            ("code_verifier", VERIFIER),
        ])
    };
    let callback = at_provider(&app, &idp, &query).await;
    let back = send(&app, "GET", &callback, String::new(), None).await;
    assert_eq!(back.status, 302, "{}", back.body);
    let code = param(&back.location(), "code").unwrap();
    let tok = send(&app, "POST", "/oauth/token", redeem(code), None).await;
    assert_eq!(tok.status, 200, "{}", tok.body);
    let access = serde_json::from_str::<J>(&tok.body).unwrap()["access_token"]
        .as_str()
        .unwrap()
        .to_string();
    // Dana is read-only, so her company sign-in cannot write.
    let write = json!({"query": "CREATE (f:Fact {text: 'x'}) RETURN f"}).to_string();
    let r = send(&app, "POST", "/v1/cypher", write, Some(&access)).await;
    assert_eq!(r.status, 403, "{}", r.body);
    // The token is hers: it shows under her name.
    let list = send(
        &app,
        "GET",
        "/v1/admin/users",
        String::new(),
        Some("root-token"),
    )
    .await;
    assert!(list.body.contains("\"tokens\":1"), "{}", list.body);

    // Once she is disabled, company sign-in is refused.
    let off = json!({"disabled": true}).to_string();
    let r = send(
        &app,
        "PATCH",
        "/v1/admin/users/dana@acme.example",
        off,
        Some("root-token"),
    )
    .await;
    assert_eq!(r.status, 200, "{}", r.body);
    let callback = at_provider(&app, &idp, &oauth_request(&app).await).await;
    let back = send(&app, "GET", &callback, String::new(), None).await;
    assert_eq!(back.status, 403, "{}", back.body);
    assert!(back.body.contains("disabled"), "{}", back.body);
}
