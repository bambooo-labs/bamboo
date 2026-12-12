// SPDX-License-Identifier: Elastic-2.0
//! HTTP/2 (and HTTP/1.1) JSON API via axum.
//!
//! * `POST /v1/cypher` — `{query, params?, partition?, partitions?,
//!   idempotency_key?, temporal?, as_of?, min_seq?}`; the idempotency key may
//!   also be sent as an `Idempotency-Key` header.
//! * `POST /v1/recall` — `{query, vector?, partition?, partitions?, k?,
//!   token_budget?, hops?, as_of?, min_seq?, format?}` → `{context, facts,
//!   tokens, partitions}`, or the bare block as `text/plain` with
//!   `format: "text"` (see [`crate::context`])
//! * `POST /v1/remember` — `{text, about?, source?, visibility?, confidence?,
//!   valid_from?, supersedes?, partition?, idempotency_key?}` → `{id,
//!   partition, seq, deduplicated, embedded}` (see [`crate::remember`])
//! * `GET /v1/suggestions`, `POST /v1/suggestions` (`{suggestions: [{text,
//!   about?, source?}]}`), `POST /v1/suggestions/{id}/approve`,
//!   `DELETE /v1/suggestions/{id}` — suggested memories (see
//!   [`crate::suggest`])
//! * `POST /mcp` — Model Context Protocol (Streamable HTTP, JSON responses;
//!   see [`crate::mcp`])
//! * `GET /v1/health`
//! * `GET /v1/metrics` — Prometheus text format
//! * `GET /admin` and `/v1/admin/*` — the admin console and its API (see
//!   [`crate::admin`])
//! * `/v1/auth/*`, `/v1/me/tokens` and `/v1/admin/users` — people, password
//!   sign-in and console sessions (see [`crate::users`])

use crate::auth::Authenticator;
use crate::metrics::Metrics;
use crate::service::{params_from_json, parse_temporal, CypherCall, QueryService};
use axum::extract::{ConnectInfo, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::Json;
use bamboo_core::error::{BambooError, Result};
use serde::Deserialize;
use serde_json::json;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Instant;

/// The client's address, when the server knows it (tests often do not).
pub fn ip(peer: &Option<ConnectInfo<SocketAddr>>) -> Option<IpAddr> {
    peer.as_ref().map(|c| c.0.ip())
}

/// Shared state of the HTTP app.
#[derive(Clone)]
pub struct AppState {
    pub svc: Arc<dyn QueryService>,
    pub auth: Arc<Authenticator>,
    pub metrics: Arc<Metrics>,
    /// Embeds `/v1/remember` text (`[embedding]`); `None` = keyword-only.
    pub embedder: Option<Arc<dyn bamboo_engine::embed::Embedder>>,
    /// OAuth sign-in for remote MCP clients (when anonymous access is off).
    pub oauth: Option<Arc<crate::oauth::OAuth>>,
    /// Company sign-in on the OAuth page (`[gateway.oidc]`); needs `oauth`.
    pub oidc: Option<Arc<crate::oidc::Oidc>>,
    /// What the admin console shows about this server.
    pub info: Arc<crate::admin::ServerInfo>,
}

/// Carries a verified client certificate's common name from the TLS layer
/// to the handlers. Whatever a client sends under this name is removed
/// first ([`client_cert_header`]).
pub const CLIENT_CN_HEADER: &str = "x-bamboo-client-cn";

/// The verified client certificate's common name, if any.
pub fn client_cn(headers: &HeaderMap) -> Option<&str> {
    headers.get(CLIENT_CN_HEADER).and_then(|v| v.to_str().ok())
}

async fn client_cert_header(mut req: axum::extract::Request) -> axum::extract::Request {
    req.headers_mut().remove(CLIENT_CN_HEADER);
    let cn = req
        .extensions()
        .get::<crate::tls::ClientCert>()
        .and_then(|c| c.0.clone());
    if let Some(v) = cn.and_then(|cn| axum::http::HeaderValue::from_str(&cn).ok()) {
        req.headers_mut().insert(CLIENT_CN_HEADER, v);
    }
    req
}

/// JSON request body of `POST /v1/cypher`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CypherBody {
    pub query: String,
    #[serde(default)]
    pub params: serde_json::Value,
    #[serde(default)]
    pub partition: Option<String>,
    #[serde(default)]
    pub partitions: Vec<String>,
    #[serde(default)]
    pub idempotency_key: Option<String>,
    /// `"all"` (default), `"current"`, or RFC 3339.
    #[serde(default)]
    pub temporal: Option<String>,
    /// Shorthand for `temporal: <RFC 3339>`.
    #[serde(default)]
    pub as_of: Option<String>,
    #[serde(default)]
    pub min_seq: u64,
}

/// JSON request body of `POST /v1/recall`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecallBody {
    pub query: String,
    #[serde(default)]
    pub vector: Option<Vec<f32>>,
    #[serde(default)]
    pub partition: Option<String>,
    #[serde(default)]
    pub partitions: Vec<String>,
    #[serde(default)]
    pub k: Option<usize>,
    #[serde(default)]
    pub token_budget: Option<usize>,
    #[serde(default)]
    pub hops: Option<u32>,
    #[serde(default)]
    pub as_of: Option<String>,
    #[serde(default)]
    pub min_seq: u64,
    /// `"json"` (default) or `"text"` (the block alone, as `text/plain`).
    #[serde(default)]
    pub format: Option<String>,
}

/// JSON request body of `POST /v1/remember`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RememberBody {
    pub text: String,
    #[serde(default)]
    pub about: Vec<String>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub visibility: Option<String>,
    #[serde(default)]
    pub confidence: Option<f64>,
    #[serde(default)]
    pub valid_from: Option<String>,
    #[serde(default)]
    pub supersedes: Option<String>,
    #[serde(default)]
    pub partition: Option<String>,
    #[serde(default)]
    pub idempotency_key: Option<String>,
}

/// HTTP status for an error.
pub fn status_of(e: &BambooError) -> StatusCode {
    match e {
        BambooError::Syntax { .. }
        | BambooError::Plan(_)
        | BambooError::LiteralPolicy(_)
        | BambooError::Type(_)
        | BambooError::InvalidArgument(_)
        | BambooError::InvalidId(_)
        | BambooError::InvalidKey(_)
        | BambooError::InvalidIdempotencyKey(_)
        | BambooError::ImmutableIdentifier(_)
        | BambooError::Codec(_) => StatusCode::BAD_REQUEST,
        BambooError::Unauthenticated(_) => StatusCode::UNAUTHORIZED,
        BambooError::Forbidden(_) => StatusCode::FORBIDDEN,
        BambooError::NotFound(_) => StatusCode::NOT_FOUND,
        BambooError::Constraint(_) | BambooError::Precondition(_) => StatusCode::CONFLICT,
        BambooError::ResourceLimit(_) => StatusCode::UNPROCESSABLE_ENTITY,
        BambooError::RateLimited(_) => StatusCode::TOO_MANY_REQUESTS,
        BambooError::Timeout(_) => StatusCode::GATEWAY_TIMEOUT,
        BambooError::Unavailable(_)
        | BambooError::Fenced(_)
        | BambooError::LeaseHeld { .. }
        | BambooError::OutcomeUnknown(_) => StatusCode::SERVICE_UNAVAILABLE,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

pub(crate) fn error_response(e: &BambooError) -> Response {
    let body = json!({
        "error": {
            "code": e.code(),
            "message": e.to_string(),
            "retryable": e.is_retryable(),
        }
    });
    (status_of(e), Json(body)).into_response()
}

async fn cypher(
    State(st): State<AppState>,
    headers: HeaderMap,
    peer: Option<ConnectInfo<SocketAddr>>,
    body: std::result::Result<Json<CypherBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let start = Instant::now();
    let auth = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let body = match body {
        Ok(Json(b)) => b,
        Err(e) => return body_error(e),
    };
    let write = bamboo_engine::classify(&body.query).unwrap_or(false);
    let result: Result<crate::service::GatewayResponse> = async {
        let caller = st
            .auth
            .resolve_request(auth, ip(&peer), client_cn(&headers))
            .await?;
        let mut partitions = body.partitions.clone();
        if let Some(p) = &body.partition {
            partitions.push(p.clone());
        }
        let temporal = match (&body.as_of, &body.temporal) {
            (Some(t), _) => parse_temporal(t)?,
            (None, Some(t)) => parse_temporal(t)?,
            (None, None) => parse_temporal("")?,
        };
        let idem = body.idempotency_key.clone().or_else(|| {
            headers
                .get("idempotency-key")
                .and_then(|v| v.to_str().ok())
                .map(str::to_string)
        });
        let call = CypherCall {
            query: body.query.clone(),
            params: params_from_json(&body.params)?,
            partitions,
            idempotency_key: idem,
            temporal,
            min_seq: body.min_seq,
            server_vectors: false,
        };
        st.svc.execute(&caller, call).await
    }
    .await;
    st.metrics.record(
        write,
        start.elapsed(),
        result.as_ref().err().map(|e| e.code()),
    );
    match result {
        Ok(r) => (StatusCode::OK, Json(r)).into_response(),
        Err(e) => error_response(&e),
    }
}

pub(crate) fn body_error(e: axum::extract::rejection::JsonRejection) -> Response {
    // An oversized body is not malformed: say so, with a 413.
    if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
        let mut r = error_response(&BambooError::ResourceLimit(e.body_text()));
        *r.status_mut() = StatusCode::PAYLOAD_TOO_LARGE;
        return r;
    }
    error_response(&BambooError::InvalidArgument(e.body_text()))
}

async fn recall(
    State(st): State<AppState>,
    headers: HeaderMap,
    peer: Option<ConnectInfo<SocketAddr>>,
    body: std::result::Result<Json<RecallBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let start = Instant::now();
    let auth = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let body = match body {
        Ok(Json(b)) => b,
        Err(e) => return body_error(e),
    };
    let text = match body.format.as_deref() {
        None | Some("json") => false,
        Some("text") => true,
        Some(other) => {
            return error_response(&BambooError::InvalidArgument(format!(
                "format must be \"json\" or \"text\", got `{other}`"
            )))
        }
    };
    let result = async {
        let caller = st
            .auth
            .resolve_request(auth, ip(&peer), client_cn(&headers))
            .await?;
        let mut partitions = body.partitions;
        if let Some(p) = body.partition {
            partitions.push(p);
        }
        crate::context::recall_named(
            st.svc.as_ref(),
            &caller,
            crate::context::RecallCall {
                query: body.query,
                vector: body.vector,
                partitions,
                k: body.k,
                token_budget: body.token_budget,
                hops: body.hops,
                as_of: body.as_of,
                min_seq: body.min_seq,
            },
            st.auth.user_store(),
        )
        .await
    }
    .await;
    st.metrics.record(
        false,
        start.elapsed(),
        result.as_ref().err().map(|e| e.code()),
    );
    match result {
        Ok(r) if text => (
            [(
                axum::http::header::CONTENT_TYPE,
                "text/plain; charset=utf-8",
            )],
            r.context,
        )
            .into_response(),
        Ok(r) => (StatusCode::OK, Json(r)).into_response(),
        Err(e) => error_response(&e),
    }
}

async fn remember(
    State(st): State<AppState>,
    headers: HeaderMap,
    peer: Option<ConnectInfo<SocketAddr>>,
    body: std::result::Result<Json<RememberBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let start = Instant::now();
    let auth = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let body = match body {
        Ok(Json(b)) => b,
        Err(e) => return body_error(e),
    };
    let idem = body.idempotency_key.or_else(|| {
        headers
            .get("idempotency-key")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string)
    });
    let result = async {
        let caller = st
            .auth
            .resolve_request(auth, ip(&peer), client_cn(&headers))
            .await?;
        crate::remember::remember(
            st.svc.as_ref(),
            &caller,
            st.embedder.as_deref(),
            crate::remember::RememberCall {
                text: body.text,
                about: body.about,
                source: body.source,
                visibility: body.visibility,
                confidence: body.confidence,
                valid_from: body.valid_from,
                supersedes: body.supersedes,
                partition: body.partition,
                idempotency_key: idem,
                suggestion: None,
            },
        )
        .await
    }
    .await;
    st.metrics.record(
        true,
        start.elapsed(),
        result.as_ref().err().map(|e| e.code()),
    );
    match result {
        Ok(r) => (StatusCode::OK, Json(r)).into_response(),
        Err(e) => error_response(&e),
    }
}

/// JSON request body of `POST /v1/suggestions`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SuggestBody {
    pub suggestions: Vec<crate::suggest::SuggestItem>,
}

/// Resolve the caller, run `f`, record metrics and turn the result into a
/// JSON response.
pub(crate) async fn as_caller<T, F, Fut>(
    st: &AppState,
    headers: &HeaderMap,
    peer: &Option<ConnectInfo<SocketAddr>>,
    write: bool,
    f: F,
) -> Response
where
    T: serde::Serialize,
    F: FnOnce(crate::service::Caller) -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let start = Instant::now();
    let auth = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let result = match st
        .auth
        .resolve_request(auth, ip(peer), client_cn(headers))
        .await
    {
        Ok(caller) => f(caller).await,
        Err(e) => Err(e),
    };
    st.metrics.record(
        write,
        start.elapsed(),
        result.as_ref().err().map(|e| e.code()),
    );
    match result {
        Ok(r) => (StatusCode::OK, Json(r)).into_response(),
        Err(e) => error_response(&e),
    }
}

async fn suggestions_list(
    State(st): State<AppState>,
    headers: HeaderMap,
    peer: Option<ConnectInfo<SocketAddr>>,
) -> Response {
    let svc = st.svc.clone();
    as_caller(&st, &headers, &peer, false, |c| async move {
        let held = crate::suggest::list(svc.as_ref(), &c).await?;
        Ok(json!({ "suggestions": held }))
    })
    .await
}

async fn suggestions_add(
    State(st): State<AppState>,
    headers: HeaderMap,
    peer: Option<ConnectInfo<SocketAddr>>,
    body: std::result::Result<Json<SuggestBody>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let body = match body {
        Ok(Json(b)) => b,
        Err(e) => return body_error(e),
    };
    let svc = st.svc.clone();
    as_caller(&st, &headers, &peer, true, |c| async move {
        let results = crate::suggest::suggest(svc.as_ref(), &c, body.suggestions).await?;
        Ok(json!({ "results": results }))
    })
    .await
}

async fn suggestion_approve(
    State(st): State<AppState>,
    headers: HeaderMap,
    peer: Option<ConnectInfo<SocketAddr>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    let (svc, embedder) = (st.svc.clone(), st.embedder.clone());
    as_caller(&st, &headers, &peer, true, |c| async move {
        crate::suggest::approve(svc.as_ref(), &c, embedder.as_deref(), &id).await
    })
    .await
}

async fn suggestion_dismiss(
    State(st): State<AppState>,
    headers: HeaderMap,
    peer: Option<ConnectInfo<SocketAddr>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    let svc = st.svc.clone();
    as_caller(&st, &headers, &peer, true, |c| async move {
        let dismissed = crate::suggest::dismiss(svc.as_ref(), &c, &id).await?;
        Ok(json!({ "id": id, "dismissed": dismissed }))
    })
    .await
}

/// `WWW-Authenticate` value for MCP clients that must sign in: points to
/// the OAuth metadata when sign-in is enabled.
pub fn www_authenticate(st: &AppState, headers: &HeaderMap) -> String {
    match &st.oauth {
        Some(o) => o.challenge(headers),
        None => "Bearer realm=\"bamboo\"".to_string(),
    }
}

async fn mcp(
    State(st): State<AppState>,
    headers: HeaderMap,
    peer: Option<ConnectInfo<SocketAddr>>,
    body: axum::body::Bytes,
) -> Response {
    let auth = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let caller = match st
        .auth
        .resolve_request(auth, ip(&peer), client_cn(&headers))
        .await
    {
        Ok(c) => c,
        Err(e @ BambooError::Unauthenticated(_)) => {
            let mut r = error_response(&e);
            if let Ok(v) = www_authenticate(&st, &headers).parse() {
                r.headers_mut()
                    .insert(axum::http::header::WWW_AUTHENTICATE, v);
            }
            return r;
        }
        Err(e) => return error_response(&e),
    };
    let msg: serde_json::Value = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(e) => {
            return (
                StatusCode::BAD_REQUEST,
                Json(crate::mcp::parse_error(&e.to_string())),
            )
                .into_response()
        }
    };
    match crate::mcp::handle(
        st.svc.as_ref(),
        st.embedder.as_deref(),
        st.auth.user_store(),
        &caller,
        msg,
    )
    .await
    {
        Some(r) => (StatusCode::OK, Json(r)).into_response(),
        None => StatusCode::ACCEPTED.into_response(),
    }
}

async fn mcp_get() -> Response {
    // No server-initiated stream: this server only answers requests.
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(axum::http::header::ALLOW, "POST")],
    )
        .into_response()
}

/// Refuse browser requests from origins that are neither loopback nor
/// allowed (DNS-rebinding protection for a localhost server).
async fn check_origin(
    State(st): State<AppState>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let origin = req
        .headers()
        .get(axum::http::header::ORIGIN)
        .map(|v| v.to_str().unwrap_or("null"));
    // Sign-in endpoints expose no memory (the form needs a valid token), and
    // browsers post the sign-in form from Bamboo's own, possibly unlisted, origin.
    let path = req.uri().path();
    let exempt = path.starts_with("/oauth/") || path.starts_with("/.well-known/");
    if !exempt && !st.auth.origin_allowed(origin) {
        return error_response(&BambooError::Forbidden(format!(
            "origin `{}` is not allowed; add it to gateway.allowed_origins",
            origin.unwrap_or_default()
        )));
    }
    next.run(req).await
}

async fn health(State(st): State<AppState>) -> Response {
    Json(st.svc.health().await).into_response()
}

async fn metrics(State(st): State<AppState>) -> Response {
    (
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4",
        )],
        st.metrics.render(),
    )
        .into_response()
}

/// One of the console's files, with headers that keep it to itself.
fn console_file(content_type: &'static str, body: &'static str) -> Response {
    use axum::http::header;
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::CONTENT_SECURITY_POLICY, crate::admin::CSP),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::X_FRAME_OPTIONS, "DENY"),
            (header::REFERRER_POLICY, "no-referrer"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
        .into_response()
}

async fn admin_page() -> Response {
    console_file("text/html; charset=utf-8", crate::admin::PAGE)
}

async fn admin_script() -> Response {
    console_file("text/javascript; charset=utf-8", crate::admin::SCRIPT)
}

async fn admin_style() -> Response {
    console_file("text/css; charset=utf-8", crate::admin::STYLE)
}

async fn admin_overview(
    State(st): State<AppState>,
    headers: HeaderMap,
    peer: Option<ConnectInfo<SocketAddr>>,
) -> Response {
    let st2 = st.clone();
    as_caller(&st, &headers, &peer, false, |c| async move {
        crate::admin::overview(&st2, &c).await
    })
    .await
}

async fn admin_config(
    State(st): State<AppState>,
    headers: HeaderMap,
    peer: Option<ConnectInfo<SocketAddr>>,
) -> Response {
    let st2 = st.clone();
    as_caller(&st, &headers, &peer, false, |c| async move {
        crate::admin::config(&st2, &c)
    })
    .await
}

#[derive(Debug, Default, Deserialize)]
struct TokenListQuery {
    #[serde(default)]
    all: bool,
}

async fn admin_tokens(
    State(st): State<AppState>,
    headers: HeaderMap,
    peer: Option<ConnectInfo<SocketAddr>>,
    q: axum::extract::Query<TokenListQuery>,
) -> Response {
    let st2 = st.clone();
    as_caller(&st, &headers, &peer, false, |c| async move {
        crate::admin::tokens(&st2, &c, q.all).await
    })
    .await
}

async fn admin_token_create(
    State(st): State<AppState>,
    headers: HeaderMap,
    peer: Option<ConnectInfo<SocketAddr>>,
    body: std::result::Result<
        Json<crate::admin::NewTokenBody>,
        axum::extract::rejection::JsonRejection,
    >,
) -> Response {
    let body = match body {
        Ok(Json(b)) => b,
        Err(e) => return body_error(e),
    };
    let st2 = st.clone();
    as_caller(&st, &headers, &peer, true, |c| async move {
        crate::admin::create_token(&st2, &c, body).await
    })
    .await
}

async fn admin_token_revoke(
    State(st): State<AppState>,
    headers: HeaderMap,
    peer: Option<ConnectInfo<SocketAddr>>,
    axum::extract::Path(id): axum::extract::Path<String>,
) -> Response {
    let st2 = st.clone();
    as_caller(&st, &headers, &peer, true, |c| async move {
        crate::admin::revoke_token(&st2, &c, &id).await
    })
    .await
}

async fn admin_audit_export(
    State(st): State<AppState>,
    headers: HeaderMap,
    peer: Option<ConnectInfo<SocketAddr>>,
    q: std::result::Result<
        axum::extract::Query<crate::audit::ExportQuery>,
        axum::extract::rejection::QueryRejection,
    >,
) -> Response {
    let q = match q {
        Ok(axum::extract::Query(q)) => q,
        Err(e) => return error_response(&BambooError::InvalidArgument(e.body_text())),
    };
    let start = Instant::now();
    let auth = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    let result = match st
        .auth
        .resolve_request(auth, ip(&peer), client_cn(&headers))
        .await
    {
        Ok(caller) => crate::admin::audit_export(st.clone(), caller, q).await,
        Err(e) => Err(e),
    };
    st.metrics.record(
        false,
        start.elapsed(),
        result.as_ref().err().map(|e| e.code()),
    );
    result.unwrap_or_else(|e| error_response(&e))
}

/// Build the axum router.
pub fn app(state: AppState) -> axum::Router {
    axum::Router::new()
        .route("/v1/cypher", post(cypher))
        .route("/v1/recall", post(recall))
        .route("/v1/remember", post(remember))
        .route(
            "/v1/suggestions",
            get(suggestions_list).post(suggestions_add),
        )
        .route(
            "/v1/suggestions/:id",
            axum::routing::delete(suggestion_dismiss),
        )
        .route("/v1/suggestions/:id/approve", post(suggestion_approve))
        .route("/mcp", post(mcp).get(mcp_get).delete(mcp_get))
        .route(
            "/.well-known/oauth-protected-resource",
            get(crate::oauth::protected_resource),
        )
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(crate::oauth::protected_resource_mcp),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(crate::oauth::authorization_server),
        )
        .route("/oauth/register", post(crate::oauth::register))
        .route(
            "/oauth/authorize",
            get(crate::oauth::authorize_get).post(crate::oauth::authorize_post),
        )
        .route("/oauth/token", post(crate::oauth::token))
        .route("/oauth/oidc/start", get(crate::oidc::start))
        .route("/oauth/oidc/callback", get(crate::oidc::callback))
        .route("/admin", get(admin_page))
        .route("/admin/", get(admin_page))
        .route("/admin/app.js", get(admin_script))
        .route("/admin/app.css", get(admin_style))
        .route("/v1/admin/overview", get(admin_overview))
        .route("/v1/admin/config", get(admin_config))
        .route(
            "/v1/admin/tokens",
            get(admin_tokens).post(admin_token_create),
        )
        .route(
            "/v1/admin/tokens/:id",
            axum::routing::delete(admin_token_revoke),
        )
        .route("/v1/admin/audit/export", get(admin_audit_export))
        .route("/v1/auth/login", post(crate::users::login))
        .route("/v1/auth/logout", post(crate::users::logout))
        .route("/v1/auth/me", get(crate::users::me))
        .route(
            "/v1/me/tokens",
            get(crate::users::my_tokens).post(crate::users::my_token_create),
        )
        .route(
            "/v1/me/tokens/:id",
            axum::routing::delete(crate::users::my_token_revoke),
        )
        .route(
            "/v1/admin/users",
            get(crate::users::list).post(crate::users::create),
        )
        .route(
            "/v1/admin/users/:name",
            axum::routing::patch(crate::users::change),
        )
        .route(
            "/v1/admin/users/:name/password",
            post(crate::users::reset_password),
        )
        .route(
            "/v1/admin/users/:name/tokens",
            axum::routing::delete(crate::users::revoke_tokens),
        )
        .route("/v1/health", get(health))
        .route("/v1/metrics", get(metrics))
        .layer(axum::extract::DefaultBodyLimit::max(8 * 1024 * 1024))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            crate::users::cookie_to_bearer,
        ))
        .layer(axum::middleware::map_request(client_cert_header))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            check_origin,
        ))
        .with_state(state)
}

/// Serve the HTTP app (HTTP/1.1 and h2c HTTP/2) until `shutdown`.
pub async fn serve_http(
    listener: tokio::net::TcpListener,
    state: AppState,
    shutdown: impl std::future::Future<Output = ()> + Send + 'static,
) -> Result<()> {
    axum::serve(
        listener,
        app(state).into_make_service_with_connect_info::<SocketAddr>(),
    )
    .with_graceful_shutdown(shutdown)
    .await
    .map_err(|e| BambooError::Unavailable(format!("HTTP server: {e}")))
}
