// SPDX-License-Identifier: Elastic-2.0
//! OAuth 2.1 sign-in, so cloud assistants (ChatGPT, Claude and other remote
//! MCP clients) can connect to a Bamboo that requires tokens.
//!
//! The person signs in by pasting a Bamboo token on Bamboo's own page; the
//! client gets a new, separately revocable Bamboo token with the same
//! principal, teams, company scope and partitions (never admin). Endpoints:
//!
//! * `GET /.well-known/oauth-protected-resource[/mcp]` (RFC 9728)
//! * `GET /.well-known/oauth-authorization-server` (RFC 8414)
//! * `POST /oauth/register` (RFC 7591, public clients)
//! * `GET|POST /oauth/authorize` (authorization code with PKCE S256 only)
//! * `POST /oauth/token`
//!
//! Enabled when anonymous access is off. Clients and one-time codes live in
//! the bucket ([`bamboo_storage::oauth`]), so every gateway shares them.

use crate::http::AppState;
use axum::extract::{ConnectInfo, Form, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::Json;
use bamboo_core::error::BambooError;
use bamboo_storage::oauth::{AuthCode, OAuthClient, OAuthStore};
use bamboo_storage::tokens::{NewToken, TokenStore};
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use serde_json::json;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

/// Most redirect URIs per client.
pub const MAX_REDIRECT_URIS: usize = 5;
const MAX_URI_LEN: usize = 2_000;
const MAX_NAME_LEN: usize = 100;
/// The one scope Bamboo grants.
pub const SCOPE: &str = "memory";

/// OAuth endpoints for one gateway.
pub struct OAuth {
    store: OAuthStore,
    tokens: TokenStore,
    public_url: String,
    tls: bool,
    /// Registrations per address: each writes an object to the bucket.
    registrations: crate::limit::Limiter,
}

/// Registrations allowed per address at once, then one per minute.
const REGISTRATION_BURST: u32 = 5;
const REGISTRATION_REFILL: std::time::Duration = std::time::Duration::from_secs(60);
/// How often [`OAuth::spawn_gc`] cleans up `_catalog/oauth/`.
pub const GC_INTERVAL: std::time::Duration = std::time::Duration::from_secs(3600);

impl OAuth {
    pub fn new(
        store: Arc<dyn slatedb::object_store::ObjectStore>,
        public_url: &str,
        tls: bool,
    ) -> Self {
        OAuth {
            store: OAuthStore::new(store.clone()),
            tokens: TokenStore::new(store),
            public_url: public_url.trim().trim_end_matches('/').to_string(),
            tls,
            registrations: crate::limit::Limiter::new(REGISTRATION_BURST, REGISTRATION_REFILL),
        }
    }

    /// Delete spent or expired codes and clients nobody signed in with.
    pub async fn gc(&self) -> bamboo_core::error::Result<bamboo_storage::oauth::GcReport> {
        self.store.gc(bamboo_core::model::now_micros()).await
    }

    /// Run [`OAuth::gc`] now and every [`GC_INTERVAL`] until the task is dropped.
    pub fn spawn_gc(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let me = self.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(GC_INTERVAL);
            loop {
                tick.tick().await;
                match me.gc().await {
                    Ok(r) if r.codes + r.clients + r.logins > 0 => tracing::info!(
                        codes = r.codes,
                        clients = r.clients,
                        logins = r.logins,
                        "removed stale sign-in records"
                    ),
                    Ok(_) => {}
                    Err(e) => tracing::warn!("sign-in cleanup failed: {e}"),
                }
            }
        })
    }

    /// The issuer / base URL: `public_url`, else this request's host.
    pub fn base(&self, headers: &HeaderMap) -> String {
        if !self.public_url.is_empty() {
            return self.public_url.clone();
        }
        let host = headers
            .get(header::HOST)
            .and_then(|h| h.to_str().ok())
            .filter(|h| !h.is_empty() && h.chars().all(|c| c.is_ascii_graphic()))
            .unwrap_or("127.0.0.1");
        let scheme = if self.tls { "https" } else { "http" };
        format!("{scheme}://{host}")
    }

    /// The bucket's sign-in records.
    pub fn store(&self) -> &OAuthStore {
        &self.store
    }

    /// `WWW-Authenticate` for a 401 from `/mcp`.
    pub fn challenge(&self, headers: &HeaderMap) -> String {
        format!(
            "Bearer realm=\"bamboo\", resource_metadata=\"{}/.well-known/oauth-protected-resource/mcp\"",
            self.base(headers)
        )
    }
}

fn oauth_of(st: &AppState) -> Result<&OAuth, Box<Response>> {
    st.oauth.as_deref().ok_or_else(|| {
        Box::new(
        (
            StatusCode::NOT_FOUND,
            Json(json!({"error": "not_found", "error_description": "sign-in is enabled when anonymous access is off (--require-token)"})),
        )
            .into_response(),
        )
    })
}

fn oauth_error(status: StatusCode, error: &str, description: impl Into<String>) -> Response {
    (
        status,
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({"error": error, "error_description": description.into()})),
    )
        .into_response()
}

fn storage_error(e: &BambooError) -> Response {
    let status = if e.is_retryable() {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::INTERNAL_SERVER_ERROR
    };
    oauth_error(status, "temporarily_unavailable", e.to_string())
}

// ---------------------------------------------------------------- metadata

pub async fn protected_resource(State(st): State<AppState>, headers: HeaderMap) -> Response {
    resource_metadata(&st, &headers, "")
}

pub async fn protected_resource_mcp(State(st): State<AppState>, headers: HeaderMap) -> Response {
    resource_metadata(&st, &headers, "/mcp")
}

fn resource_metadata(st: &AppState, headers: &HeaderMap, path: &str) -> Response {
    let o = match oauth_of(st) {
        Ok(o) => o,
        Err(r) => return *r,
    };
    let base = o.base(headers);
    Json(json!({
        "resource": format!("{base}{path}"),
        "authorization_servers": [base],
        "scopes_supported": [SCOPE],
        "bearer_methods_supported": ["header"],
        "resource_name": "Bamboo memory",
    }))
    .into_response()
}

pub async fn authorization_server(State(st): State<AppState>, headers: HeaderMap) -> Response {
    let o = match oauth_of(&st) {
        Ok(o) => o,
        Err(r) => return *r,
    };
    let base = o.base(&headers);
    Json(json!({
        "issuer": base,
        "authorization_endpoint": format!("{base}/oauth/authorize"),
        "token_endpoint": format!("{base}/oauth/token"),
        "registration_endpoint": format!("{base}/oauth/register"),
        "scopes_supported": [SCOPE],
        "response_types_supported": ["code"],
        "response_modes_supported": ["query"],
        "grant_types_supported": ["authorization_code"],
        "token_endpoint_auth_methods_supported": ["none"],
        "code_challenge_methods_supported": ["S256"],
    }))
    .into_response()
}

// ------------------------------------------------------------ registration

/// Is `uri` an acceptable redirect target? `https://`, `http://` on
/// loopback only, or an app's own scheme (`cursor://…`); never a script,
/// data or file URL, and no fragment.
pub fn valid_redirect_uri(uri: &str) -> bool {
    // `\\` is read as `/` by browsers, which would move the host part.
    if uri.is_empty()
        || uri.len() > MAX_URI_LEN
        || uri.contains('#')
        || uri.contains('\\')
        || uri.contains(char::is_whitespace)
    {
        return false;
    }
    let Some((scheme, rest)) = uri.split_once(':') else {
        return false;
    };
    let scheme = scheme.to_ascii_lowercase();
    if !scheme.starts_with(|c: char| c.is_ascii_alphabetic())
        || !scheme
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
    {
        return false;
    }
    // A browser reads `user@` before the host as credentials, so
    // `http://localhost:80@evil.example/` really goes to evil.example.
    let authority = rest
        .strip_prefix("//")
        .and_then(|r| r.split(['/', '?']).next())
        .unwrap_or("");
    if authority.contains('@') {
        return false;
    }
    match scheme.as_str() {
        "https" => !authority.is_empty(),
        "http" => {
            let host = authority;
            let host = if let Some(v6) = host.strip_prefix('[') {
                v6.split(']').next().unwrap_or("")
            } else {
                host.rsplit_once(':').map_or(host, |(h, _)| h)
            };
            host == "localhost" || host == "127.0.0.1" || host == "::1"
        }
        "javascript" | "data" | "file" | "vbscript" | "about" | "blob" | "ftp" | "ws" | "wss" => {
            false
        }
        _ => !rest.is_empty(),
    }
}

pub async fn register(
    State(st): State<AppState>,
    peer: Option<ConnectInfo<SocketAddr>>,
    body: axum::body::Bytes,
) -> Response {
    let o = match oauth_of(&st) {
        Ok(o) => o,
        Err(r) => return *r,
    };
    if let Some(ip) = crate::http::ip(&peer) {
        if !o.registrations.take(ip) {
            return oauth_error(
                StatusCode::TOO_MANY_REQUESTS,
                "temporarily_unavailable",
                "too many registrations from this address; try again in a minute",
            );
        }
    }
    let req: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return oauth_error(
                StatusCode::BAD_REQUEST,
                "invalid_client_metadata",
                e.to_string(),
            )
        }
    };
    let uris: Vec<String> = req
        .get("redirect_uris")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|u| u.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    if uris.is_empty() || uris.len() > MAX_REDIRECT_URIS {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_redirect_uri",
            format!("give 1 to {MAX_REDIRECT_URIS} redirect_uris"),
        );
    }
    if let Some(bad) = uris.iter().find(|u| !valid_redirect_uri(u)) {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_redirect_uri",
            format!("`{bad}` is not allowed: use https://, http://localhost, or an app scheme"),
        );
    }
    let name: String = req
        .get("client_name")
        .and_then(|v| v.as_str())
        .unwrap_or("MCP client")
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_NAME_LEN)
        .collect();
    let name = if name.trim().is_empty() {
        "MCP client".to_string()
    } else {
        name.trim().to_string()
    };
    match o.store.register(&name, uris).await {
        Ok(c) => (
            StatusCode::CREATED,
            [(header::CACHE_CONTROL, "no-store")],
            Json(json!({
                "client_id": c.client_id,
                "client_name": c.client_name,
                "redirect_uris": c.redirect_uris,
                "client_id_issued_at": chrono::Utc::now().timestamp(),
                "token_endpoint_auth_method": "none",
                "grant_types": ["authorization_code"],
                "response_types": ["code"],
                "scope": SCOPE,
            })),
        )
            .into_response(),
        Err(e) => storage_error(&e),
    }
}

// ----------------------------------------------------------- authorization

fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// Parameters carried from the client through the sign-in form.
const CARRIED: [&str; 6] = [
    "client_id",
    "redirect_uri",
    "state",
    "code_challenge",
    "code_challenge_method",
    "scope",
];

/// The CSP source for a redirect URI: its origin (`https://app.example`),
/// or `scheme:` for an app's own scheme. `None` if it cannot be expressed
/// safely in a header.
pub fn csp_source(redirect_uri: &str) -> Option<String> {
    let (scheme, _) = redirect_uri.split_once(':')?;
    let scheme = scheme.to_ascii_lowercase();
    let src = if scheme == "http" || scheme == "https" {
        crate::auth::origin_of(redirect_uri)?
    } else {
        format!("{scheme}:")
    };
    let safe = src
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "+-.:/[]".contains(c));
    safe.then_some(src)
}

/// A sign-in page. `targets` are where its forms may lead: the registered
/// redirect URI, and the company provider's sign-in page. Browsers apply
/// `form-action` to the redirect that follows a form submission, so their
/// origins must be allowed or the browser never gets there.
fn page(status: StatusCode, body: String, targets: &[&str]) -> Response {
    let mut form_action = "'self'".to_string();
    for src in targets.iter().filter_map(|t| csp_source(t)) {
        form_action.push(' ');
        form_action.push_str(&src);
    }
    let csp = format!(
        "default-src 'none'; style-src 'unsafe-inline'; form-action {form_action}; frame-ancestors 'none'"
    );
    (
        status,
        [
            (header::CACHE_CONTROL, "no-store".to_string()),
            (header::X_FRAME_OPTIONS, "DENY".to_string()),
            (header::CONTENT_SECURITY_POLICY, csp),
            (header::REFERRER_POLICY, "no-referrer".to_string()),
        ],
        Html(format!(
            "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
             <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
             <title>Sign in to Bamboo</title><style>\
             body{{font:16px/1.5 system-ui,sans-serif;max-width:28rem;margin:3rem auto;padding:0 1rem;color:#1d2b1f;background:#f7faf6}}\
             h1{{font-size:1.3rem}} input[type=password],input[name=username]{{width:100%;padding:.6rem;font:inherit;box-sizing:border-box}}\
             button{{padding:.6rem 1.2rem;font:inherit;margin:.8rem .5rem 0 0;cursor:pointer}}\
             .err{{color:#a3261b}} code{{background:#e8efe6;padding:0 .25rem}}\
             @media (prefers-color-scheme: dark){{body{{background:#121a13;color:#dfe9dc}}code{{background:#223024}}}}\
             </style></head><body>{body}</body></html>"
        )),
    )
        .into_response()
}

/// An error shown on Bamboo's own page (never redirected).
pub fn error_page(status: StatusCode, msg: &str) -> Response {
    page(
        status,
        format!("<h1>Cannot sign in</h1><p class=\"err\">{}</p>", esc(msg)),
        &[],
    )
}

/// Check the request against the registered client. Errors here are shown
/// on Bamboo's page and never redirected, as OAuth requires for a bad
/// client or redirect URI.
async fn check_client(
    o: &OAuth,
    p: &HashMap<String, String>,
) -> Result<OAuthClient, Box<Response>> {
    let get = |k: &str| p.get(k).map(String::as_str).unwrap_or("");
    let client = match o.store.client(get("client_id")).await {
        Ok(Some(c)) => c,
        Ok(None) => {
            return Err(Box::new(error_page(
                StatusCode::BAD_REQUEST,
                "Unknown client_id. The app must register first.",
            )))
        }
        Err(e) => {
            return Err(Box::new(error_page(
                StatusCode::SERVICE_UNAVAILABLE,
                &e.to_string(),
            )))
        }
    };
    if !client
        .redirect_uris
        .iter()
        .any(|u| u == get("redirect_uri"))
    {
        return Err(Box::new(error_page(
            StatusCode::BAD_REQUEST,
            "redirect_uri does not match the registered client.",
        )));
    }
    Ok(client)
}

/// Where to send the browser back, with `params` added to the query.
pub fn redirect_to(uri: &str, params: &[(&str, &str)]) -> Response {
    let mut url = uri.to_string();
    for (k, v) in params {
        if v.is_empty() {
            continue;
        }
        url.push(if url.contains('?') { '&' } else { '?' });
        url.push_str(k);
        url.push('=');
        url.push_str(&utf8_percent_encode(v, NON_ALPHANUMERIC).to_string());
    }
    (
        StatusCode::FOUND,
        [
            (header::LOCATION, url),
            (header::CACHE_CONTROL, "no-store".into()),
        ],
    )
        .into_response()
}

/// Errors after the client is known go back to the app.
fn validate_request(p: &HashMap<String, String>) -> Result<(), (&'static str, &'static str)> {
    let get = |k: &str| p.get(k).map(String::as_str).unwrap_or("");
    if get("response_type") != "code" {
        return Err((
            "unsupported_response_type",
            "only response_type=code is supported",
        ));
    }
    if get("code_challenge").len() < 43 || get("code_challenge_method") != "S256" {
        return Err((
            "invalid_request",
            "PKCE with code_challenge_method=S256 is required",
        ));
    }
    Ok(())
}

/// [`check_client`], then [`validate_request`]: a bad client is shown on
/// Bamboo's page, a bad request goes back to the app.
pub async fn check_request(
    o: &OAuth,
    p: &HashMap<String, String>,
) -> Result<OAuthClient, Box<Response>> {
    let client = check_client(o, p).await?;
    if let Err((code, why)) = validate_request(p) {
        let get = |k: &str| p.get(k).map(String::as_str).unwrap_or("");
        return Err(Box::new(redirect_to(
            get("redirect_uri"),
            &[
                ("error", code),
                ("error_description", why),
                ("state", get("state")),
            ],
        )));
    }
    Ok(client)
}

/// The OAuth request's own parameters, to carry through a company sign-in.
pub fn carried(p: &HashMap<String, String>) -> std::collections::BTreeMap<String, String> {
    CARRIED
        .iter()
        .chain(std::iter::once(&"response_type"))
        .filter_map(|k| p.get(*k).map(|v| (k.to_string(), v.clone())))
        .collect()
}

/// Who a sign-in grants access to.
pub struct Grantee {
    pub principal: String,
    pub teams: Vec<String>,
    pub company: bool,
    pub partitions: Vec<String>,
    /// Role limits that carry over to the issued token.
    pub read_only: bool,
    pub auditor: bool,
    /// The person the new token belongs to, if any.
    pub owner: Option<String>,
}

/// Issue the one-time code for `who` and send the browser back to the app.
pub async fn grant(
    o: &OAuth,
    client: &OAuthClient,
    p: &HashMap<String, String>,
    who: Grantee,
) -> Response {
    let get = |k: &str| p.get(k).map(String::as_str).unwrap_or("");
    let (redirect, state) = (get("redirect_uri"), get("state"));
    let code = AuthCode {
        client_id: client.client_id.clone(),
        redirect_uri: redirect.to_string(),
        code_challenge: get("code_challenge").to_string(),
        principal: who.principal,
        teams: who.teams,
        company: who.company,
        partitions: who.partitions,
        read_only: who.read_only,
        auditor: who.auditor,
        owner: who.owner,
        expires_at: AuthCode::expires_from_now(),
        used: false,
    };
    match o.store.issue_code(code).await {
        Ok(code) => {
            // Keeps the client from being cleaned up as never used.
            if let Err(e) = o.store.mark_used(client).await {
                tracing::warn!("could not mark OAuth client as used: {e}");
            }
            redirect_to(redirect, &[("code", &code), ("state", state)])
        }
        Err(e) => error_page(StatusCode::SERVICE_UNAVAILABLE, &e.to_string()),
    }
}

/// The company provider's sign-in page, when company sign-in is on (its
/// issuer while the provider's configuration is not known yet). Never waits
/// on the provider, so token sign-in works when it is down.
async fn company_page(st: &AppState) -> Option<String> {
    let oidc = st.oidc.as_ref()?;
    Some(match oidc.discovery_now() {
        Some(d) => d.authorization_endpoint,
        None => oidc.config().issuer.clone(),
    })
}

fn form(
    client: &OAuthClient,
    p: &HashMap<String, String>,
    base: &str,
    err: Option<&str>,
    company: bool,
    people: bool,
) -> String {
    let hidden: String = CARRIED
        .iter()
        .chain(std::iter::once(&"response_type"))
        .map(|k| {
            format!(
                "<input type=\"hidden\" name=\"{k}\" value=\"{}\">",
                esc(p.get(*k).map(String::as_str).unwrap_or(""))
            )
        })
        .collect();
    let err = err
        .map(|e| format!("<p class=\"err\">{}</p>", esc(e)))
        .unwrap_or_default();
    // Company sign-in leaves through `/oauth/oidc/start` with the same
    // parameters (a GET form, so they arrive as the query).
    let company = if company {
        format!(
            "<form method=\"get\" action=\"/oauth/oidc/start\">{hidden}\
             <button>Sign in with your company account</button></form><p>or</p>"
        )
    } else {
        String::new()
    };
    // People with an account sign in with their password; a token still works.
    let password = if people {
        format!(
            "<form method=\"post\" action=\"/oauth/authorize\">{hidden}\
             <label for=\"u\">Username</label>\
             <input id=\"u\" name=\"username\" autocomplete=\"username\" required>\
             <label for=\"p\">Password</label>\
             <input id=\"p\" name=\"password\" type=\"password\" autocomplete=\"current-password\" required>\
             <button name=\"action\" value=\"allow\">Allow</button>\
             <button name=\"action\" value=\"deny\" formnovalidate>Deny</button></form><p>or use a token</p>"
        )
    } else {
        String::new()
    };
    format!(
        "<h1>Allow {name} to use your Bamboo memory?</h1>\
         <p><strong>{name}</strong> wants to recall and remember facts in the memory at <code>{base}</code>, \
         with your access. It gets its own token, which you can revoke with <code>bamboo token revoke</code>.</p>\
         <p>It will be sent back to <code>{redirect}</code>.</p>{err}{company}{password}\
         <form method=\"post\" action=\"/oauth/authorize\">{hidden}\
         <label for=\"t\">Your Bamboo token (from <code>bamboo token create</code>)</label>\
         <input id=\"t\" name=\"token\" type=\"password\" autocomplete=\"off\" required>\
         <button name=\"action\" value=\"allow\">Allow</button>\
         <button name=\"action\" value=\"deny\" formnovalidate>Deny</button></form>",
        name = esc(&client.client_name),
        base = esc(base),
        redirect = esc(p.get("redirect_uri").map(String::as_str).unwrap_or("")),
    )
}

pub async fn authorize_get(
    State(st): State<AppState>,
    headers: HeaderMap,
    Query(p): Query<HashMap<String, String>>,
) -> Response {
    let o = match oauth_of(&st) {
        Ok(o) => o,
        Err(r) => return *r,
    };
    let client = match check_request(o, &p).await {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let redirect = p.get("redirect_uri").map(String::as_str).unwrap_or("");
    let provider = company_page(&st).await;
    page(
        StatusCode::OK,
        form(
            &client,
            &p,
            &o.base(&headers),
            None,
            provider.is_some(),
            st.auth.user_store().is_some(),
        ),
        &[redirect, provider.as_deref().unwrap_or("")],
    )
}

pub async fn authorize_post(
    State(st): State<AppState>,
    headers: HeaderMap,
    peer: Option<ConnectInfo<SocketAddr>>,
    Form(p): Form<HashMap<String, String>>,
) -> Response {
    let o = match oauth_of(&st) {
        Ok(o) => o,
        Err(r) => return *r,
    };
    let client = match check_request(o, &p).await {
        Ok(c) => c,
        Err(r) => return *r,
    };
    let get = |k: &str| p.get(k).map(String::as_str).unwrap_or("");
    let (redirect, state) = (get("redirect_uri"), get("state"));
    if get("action") != "allow" {
        return redirect_to(
            redirect,
            &[
                ("error", "access_denied"),
                ("error_description", "the user denied access"),
                ("state", state),
            ],
        );
    }
    let refused = |msg: &str| {
        let provider = company_page(&st);
        let base = o.base(&headers);
        let people = st.auth.user_store().is_some();
        let msg = msg.to_string();
        let client = &client;
        let p = &p;
        async move {
            let provider = provider.await;
            page(
                StatusCode::UNAUTHORIZED,
                form(client, p, &base, Some(&msg), provider.is_some(), people),
                &[redirect, provider.as_deref().unwrap_or("")],
            )
        }
    };
    let username = get("username").trim();
    if !username.is_empty() {
        // Password sign-in: the same limits and answers as the console's.
        let Some(users) = st.auth.user_store() else {
            return refused("Password sign-in is not available on this server.").await;
        };
        if !st.auth.take_login(crate::http::ip(&peer)) {
            return error_page(
                StatusCode::TOO_MANY_REQUESTS,
                "too many sign-in attempts from this address; try again shortly",
            );
        }
        let ip = crate::http::ip(&peer);
        let u = match users.login_checked(username, get("password")).await {
            Ok(bamboo_storage::users::LoginOutcome::SignedIn(u)) => u,
            Ok(bamboo_storage::users::LoginOutcome::Refused { locked }) => {
                tracing::info!(username = %username, "password sign-in for an agent refused");
                st.auth
                    .audit()
                    .sign_in_failed(username, "oauth password", ip);
                if locked {
                    st.auth.audit().lockout(username, ip);
                }
                return refused(crate::users::LOGIN_REFUSED).await;
            }
            Err(e) => return error_page(StatusCode::SERVICE_UNAVAILABLE, &e.to_string()),
        };
        tracing::info!(username = %u.username, client = %client.client_name, "agent connected with a password");
        st.auth.audit().sign_in(&u.username, "oauth password", ip);
        let scope = u.scope();
        return grant(
            o,
            &client,
            &p,
            Grantee {
                principal: u.username.clone(),
                teams: scope.teams.iter().cloned().collect(),
                company: scope.company,
                partitions: Vec::new(),
                read_only: scope.read_only,
                auditor: scope.auditor,
                owner: Some(u.username),
            },
        )
        .await;
    }
    let token = get("token").trim();
    let caller = if token.is_empty() {
        None
    } else {
        match st
            .auth
            .resolve_from(Some(&format!("Bearer {token}")), crate::http::ip(&peer))
            .await
        {
            Ok(c) => Some(c),
            Err(BambooError::Unauthenticated(_)) => None,
            Err(e @ BambooError::RateLimited(_)) => {
                return error_page(StatusCode::TOO_MANY_REQUESTS, &e.to_string())
            }
            Err(e) => return error_page(StatusCode::SERVICE_UNAVAILABLE, &e.to_string()),
        }
    };
    let Some(caller) = caller else {
        let tried = bamboo_storage::tokens::parse_token(token).map_or("", |(id, _)| id);
        st.auth
            .audit()
            .sign_in_failed(tried, "oauth", crate::http::ip(&peer));
        return refused("That token was not accepted. Check it and try again.").await;
    };
    st.auth
        .audit()
        .sign_in(&caller.scope.principal, "oauth", crate::http::ip(&peer));
    // A person (signed in, or with one of their own tokens) keeps the new
    // token under their account, so they can see and revoke it.
    let owner = match st.auth.user_store() {
        Some(users) => match users.get(&caller.scope.principal).await {
            Ok(u) => u.map(|u| u.username),
            Err(e) => return error_page(StatusCode::SERVICE_UNAVAILABLE, &e.to_string()),
        },
        None => None,
    };
    grant(
        o,
        &client,
        &p,
        Grantee {
            principal: caller.scope.principal.clone(),
            teams: caller.scope.teams.iter().cloned().collect(),
            company: caller.scope.company,
            partitions: caller.partitions.clone().unwrap_or_default(),
            read_only: caller.scope.read_only,
            auditor: caller.scope.auditor,
            owner,
        },
    )
    .await
}

// ------------------------------------------------------------------- token

/// Base64url without padding (RFC 4648 §5), for PKCE.
pub fn base64url(bytes: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..=chunk.len() {
            out.push(char::from(A[((n >> (18 - 6 * i)) & 63) as usize]));
        }
    }
    out
}

/// The S256 challenge of a PKCE verifier.
pub fn pkce_challenge(verifier: &str) -> String {
    base64url(ring::digest::digest(&ring::digest::SHA256, verifier.as_bytes()).as_ref())
}

/// A token name for `client_name`: `oauth-<slug>-<6 hex>`.
fn token_name(client_name: &str) -> String {
    let slug: String = client_name
        .to_ascii_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-")
        .chars()
        .take(40)
        .collect();
    let mut buf = [0u8; 3];
    let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut buf);
    let suffix: String = buf.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "oauth-{}-{suffix}",
        if slug.is_empty() { "client" } else { &slug }
    )
}

pub async fn token(State(st): State<AppState>, Form(p): Form<HashMap<String, String>>) -> Response {
    let o = match oauth_of(&st) {
        Ok(o) => o,
        Err(r) => return *r,
    };
    let get = |k: &str| p.get(k).map(String::as_str).unwrap_or("");
    if get("grant_type") != "authorization_code" {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "unsupported_grant_type",
            "only authorization_code is supported",
        );
    }
    let verifier = get("code_verifier");
    if !(43..=128).contains(&verifier.len()) {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_request",
            "code_verifier must be 43 to 128 characters",
        );
    }
    let grant = match o.store.redeem(get("code")).await {
        Ok(Some(g)) => g,
        Ok(None) => {
            return oauth_error(
                StatusCode::BAD_REQUEST,
                "invalid_grant",
                "unknown, expired or already used code",
            )
        }
        Err(e) => return storage_error(&e),
    };
    // The code is spent either way: a mismatch here may be an attack.
    if grant.client_id != get("client_id") || grant.redirect_uri != get("redirect_uri") {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "client_id or redirect_uri does not match the code",
        );
    }
    if !crate::auth::ct_eq(
        pkce_challenge(verifier).as_bytes(),
        grant.code_challenge.as_bytes(),
    ) {
        return oauth_error(
            StatusCode::BAD_REQUEST,
            "invalid_grant",
            "code_verifier does not match code_challenge",
        );
    }
    let client_name = match o.store.client(&grant.client_id).await {
        Ok(Some(c)) => c.client_name,
        Ok(None) => "client".to_string(),
        Err(e) => return storage_error(&e),
    };
    let issued = o
        .tokens
        .create(NewToken {
            name: token_name(&client_name),
            principal: Some(grant.principal),
            teams: grant.teams,
            company: grant.company,
            admin: false,
            partitions: grant.partitions,
            read_only: grant.read_only,
            auditor: grant.auditor,
            owner: grant.owner,
        })
        .await;
    if let Ok(t) = &issued {
        crate::users::token_event(&st, &t.record.principal, "token_created", &t.record);
    }
    match issued {
        Ok(t) => (
            StatusCode::OK,
            [
                (header::CACHE_CONTROL, "no-store"),
                (header::PRAGMA, "no-cache"),
            ],
            Json(json!({"access_token": t.token, "token_type": "Bearer", "scope": SCOPE})),
        )
            .into_response(),
        Err(e) => storage_error(&e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pkce_matches_rfc7636_example() {
        // RFC 7636, appendix B.
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
        assert_eq!(base64url(b""), "");
        assert_eq!(base64url(b"f"), "Zg");
        assert_eq!(base64url(b"fo"), "Zm8");
        assert_eq!(base64url(b"foo"), "Zm9v");
        assert_eq!(base64url(&[0xfb, 0xff]), "-_8");
    }

    #[test]
    fn redirect_uris() {
        for ok in [
            "https://chatgpt.com/connector_platform_oauth_redirect",
            "https://claude.ai/api/mcp/auth_callback",
            "http://localhost:6274/oauth/callback",
            "http://127.0.0.1/cb",
            "http://[::1]:8000/cb?x=1",
            "cursor://anysphere.cursor-retrieval/oauth/callback",
        ] {
            assert!(valid_redirect_uri(ok), "{ok}");
        }
        for bad in [
            "",
            "javascript:alert(1)",
            "data:text/html,hi",
            "http://evil.example/cb",
            "http://localhost.evil.example/cb",
            "http://localhost:80@evil.example/cb",
            "http://localhost@evil.example/cb",
            "https://good.example@evil.example/cb",
            "http://localhost\\@evil.example/cb",
            "https://x/cb#frag",
            "https:",
            "file:///etc/passwd",
            "1abc://x",
            "https://a b",
        ] {
            assert!(!valid_redirect_uri(bad), "{bad}");
        }
    }

    #[test]
    fn csp_sources_for_redirects() {
        assert_eq!(
            csp_source("https://ChatGPT.com/connector/oauth/cb?x=1").as_deref(),
            Some("https://chatgpt.com")
        );
        assert_eq!(
            csp_source("http://localhost:6274/cb").as_deref(),
            Some("http://localhost:6274")
        );
        assert_eq!(
            csp_source("cursor://anysphere.cursor-retrieval/oauth").as_deref(),
            Some("cursor:")
        );
        assert_eq!(csp_source("https://a;b/cb"), None, "no header injection");
    }

    #[test]
    fn names_and_escaping() {
        let n = token_name("ChatGPT (Connectors) ✨");
        assert!(
            n.starts_with("oauth-chatgpt-connectors-") && n.len() <= 64,
            "{n}"
        );
        assert!(token_name("✨").starts_with("oauth-client-"));
        assert_eq!(
            esc("<a href=\"x\">'&"),
            "&lt;a href=&quot;x&quot;&gt;&#39;&amp;"
        );
    }
}
