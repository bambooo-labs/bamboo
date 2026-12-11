// SPDX-License-Identifier: Elastic-2.0
//! People, password sign-in and console sessions over HTTP.
//!
//! * `POST /v1/auth/login` `{username, password}` — a console session in an
//!   `HttpOnly`, `SameSite=Strict` cookie (`Secure` over HTTPS). Every
//!   refusal (unknown person, wrong password, disabled or locked account)
//!   is the same `401`; five failures in a row lock the account for
//!   15 minutes, and each address may try 10 times at once, then once
//!   every 2 seconds (`429`).
//! * `POST /v1/auth/logout` — ends the session and clears the cookie.
//! * `GET /v1/auth/me` — who the request acts as.
//! * `GET /v1/me/tokens[?all=true]`, `POST /v1/me/tokens`,
//!   `DELETE /v1/me/tokens/{id}` — a signed-in person's own agent tokens:
//!   principal = their username, scopes no wider than theirs.
//! * `GET /v1/admin/users`, `POST /v1/admin/users`,
//!   `PATCH /v1/admin/users/{name}`, `POST /v1/admin/users/{name}/password`,
//!   `DELETE /v1/admin/users/{name}/tokens` — managing people
//!   (administrators only).

use crate::admin::require_admin;
use crate::http::{as_caller, body_error, error_response, ip, AppState};
use crate::service::Caller;
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use bamboo_core::error::{BambooError, Result};
use bamboo_core::model::{format_micros, now_micros, Role};
use bamboo_storage::tokens::{NewToken, TokenRecord, TokenStore};
use bamboo_storage::users::{
    LoginOutcome, NewUser, SessionStore, UserChange, UserRecord, UserStore,
};
use crate::security::action;
use serde::Deserialize;
use serde_json::{json, Value as J};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicI64, Ordering};

/// The console's session cookie.
pub const COOKIE: &str = "bamboo_session";
/// The one answer to every refused sign-in.
pub const LOGIN_REFUSED: &str =
    "wrong username or password (after 5 failed attempts an account is locked for 15 minutes)";
/// Where console sign-ins come from, in the audit trail.
const VIA_CONSOLE: &str = "console";
/// Longest token name (`bamboo_storage::tokens`).
const MAX_TOKEN_NAME: usize = 64;
/// Expired sessions are deleted at most this often (microseconds).
const SWEEP_EVERY: i64 = 3600 * 1_000_000;

type JsonBody<T> = std::result::Result<Json<T>, axum::extract::rejection::JsonRejection>;

/// The session token in a `Cookie` header, if any.
pub fn session_cookie(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|kv| kv.trim().split_once('='))
        .find(|(k, _)| *k == COOKIE)
        .map(|(_, v)| v.trim().to_string())
}

/// Requests without an `Authorization` header that carry the console's
/// session cookie are treated as `Authorization: Bearer <session>`, so every
/// API checks sessions the same way as tokens. The cookie is `SameSite=Strict`
/// and browsers send JSON bodies and `DELETE` cross-site only after a CORS
/// preflight, which this server never grants.
///
/// A cookie whose session has ended, expired or never existed is ignored
/// (the request goes on as if it had none, so anonymous access still works
/// where it is allowed) and the answer clears it.
pub async fn cookie_to_bearer(
    State(st): State<AppState>,
    mut req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    if req.headers().contains_key(header::AUTHORIZATION) {
        return next.run(req).await;
    }
    let Some(tok) =
        session_cookie(req.headers()).filter(|t| bamboo_storage::users::parse_session(t).is_some())
    else {
        return next.run(req).await;
    };
    let bearer = format!("Bearer {tok}");
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0.ip());
    if matches!(st.auth.person(Some(&bearer), peer).await, Ok(None)) {
        let secure = https(
            &st,
            req.headers(),
            req.extensions().get::<crate::tls::ClientCert>().is_some(),
        );
        let mut r = next.run(req).await;
        if let Ok(v) = HeaderValue::from_str(&cookie("", 0, secure)) {
            r.headers_mut().append(header::SET_COOKIE, v);
        }
        return r;
    }
    // Active, or the check failed (busy bucket, rate limit): let the
    // request's own authentication answer.
    if let Ok(v) = HeaderValue::from_str(&bearer) {
        req.headers_mut().insert(header::AUTHORIZATION, v);
    }
    next.run(req).await
}

fn authorization(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
}

/// Is this request on HTTPS (built-in TLS, or a proxy that says so)?
fn https(st: &AppState, headers: &HeaderMap, tls: bool) -> bool {
    tls || st.info.http_url.starts_with("https://")
        || headers
            .get("x-forwarded-proto")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|p| p.eq_ignore_ascii_case("https"))
}

fn cookie(value: &str, max_age: u64, secure: bool) -> String {
    format!(
        "{COOKIE}={value}; Path=/; HttpOnly; SameSite=Strict; Max-Age={max_age}{}",
        if secure { "; Secure" } else { "" }
    )
}

fn with_cookie(mut r: Response, c: &str) -> Response {
    if let Ok(v) = HeaderValue::from_str(c) {
        r.headers_mut().insert(header::SET_COOKIE, v);
    }
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

fn users(st: &AppState) -> Result<(&UserStore, &SessionStore, &TokenStore)> {
    match (
        st.auth.user_store(),
        st.auth.session_store(),
        st.auth.token_store(),
    ) {
        (Some(u), Some(s), Some(t)) => Ok((u, s, t)),
        _ => Err(BambooError::Precondition(
            "this server keeps no people: it does not read the bucket's catalog".into(),
        )),
    }
}

/// What may be shown about a person.
pub fn user_json(u: &UserRecord) -> J {
    serde_json::to_value(u.summary()).unwrap_or(J::Null)
}

/// A token's name and scope, for the audit trail (never its secret).
pub fn token_detail(t: &TokenRecord) -> String {
    let mut d = format!("name {}, principal {}", t.name, t.principal);
    if !t.teams.is_empty() {
        d.push_str(&format!(", teams {}", t.teams.join(" ")));
    }
    for (on, what) in [
        (t.company, "company"),
        (t.admin, "admin"),
        (t.read_only, "read-only"),
        (t.auditor, "auditor"),
    ] {
        if on {
            d.push_str(", ");
            d.push_str(what);
        }
    }
    if !t.partitions.is_empty() {
        d.push_str(&format!(", partitions {}", t.partitions.join(" ")));
    }
    d
}

/// What may be shown about a token (never its hash).
pub fn token_json(t: &TokenRecord) -> J {
    json!({
        "id": t.id, "name": t.name, "principal": t.principal, "teams": t.teams,
        "company": t.company, "admin": t.admin, "read_only": t.read_only,
        "auditor": t.auditor, "owner": t.owner, "partitions": t.partitions,
        "created_at": t.created_at, "revoked_at": t.revoked_at,
    })
}

/// Body of `POST /v1/auth/login`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LoginBody {
    pub username: String,
    pub password: String,
}

impl std::fmt::Debug for LoginBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoginBody")
            .field("username", &self.username)
            .finish_non_exhaustive()
    }
}

/// `POST /v1/auth/login`.
pub async fn login(
    State(st): State<AppState>,
    headers: HeaderMap,
    peer: Option<ConnectInfo<SocketAddr>>,
    tls: Option<axum::Extension<crate::tls::ClientCert>>,
    body: JsonBody<LoginBody>,
) -> Response {
    let body = match body {
        Ok(Json(b)) => b,
        Err(e) => return body_error(e),
    };
    let secure = https(&st, &headers, tls.is_some());
    let result: Result<(String, J)> = async {
        let (users, sessions, _) = users(&st)?;
        if !st.auth.take_login(ip(&peer)) {
            return Err(BambooError::RateLimited(
                "too many sign-in attempts from this address; try again shortly".into(),
            ));
        }
        let attempted = body.username.trim();
        let u = match users.login_checked(attempted, &body.password).await? {
            LoginOutcome::SignedIn(u) => u,
            LoginOutcome::Refused { reason, locked_now } => {
                st.auth
                    .security()
                    .sign_in_failed(
                        Some(attempted),
                        reason.as_str(),
                        locked_now,
                        VIA_CONSOLE,
                        ip(&peer),
                    )
                    .await;
                return Err(BambooError::Unauthenticated(LOGIN_REFUSED.into()));
            }
        };
        let (token, rec) = sessions.create(&u.username, st.auth.session_ttl()).await?;
        sweep_now_and_then(sessions);
        st.auth
            .security()
            .sign_in(&u.username, VIA_CONSOLE, ip(&peer))
            .await;
        Ok((
            token,
            json!({
                "username": u.username, "display_name": u.display_name, "role": u.role,
                "expires_at": format_micros(rec.expires_at),
            }),
        ))
    }
    .await;
    match result {
        Ok((token, j)) => with_cookie(
            (StatusCode::OK, Json(j)).into_response(),
            &cookie(&token, st.auth.session_ttl().as_secs(), secure),
        ),
        Err(e) => error_response(&e),
    }
}

/// Delete expired sessions in the background, at most once an hour.
fn sweep_now_and_then(sessions: &SessionStore) {
    static LAST: AtomicI64 = AtomicI64::new(0);
    let now = now_micros();
    let last = LAST.load(Ordering::Relaxed);
    if now - last < SWEEP_EVERY
        || LAST
            .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
            .is_err()
    {
        return;
    }
    let s = sessions.clone();
    tokio::spawn(async move {
        if let Err(e) = s.sweep(now).await {
            tracing::warn!("could not delete expired sessions: {e}");
        }
    });
}

/// `POST /v1/auth/logout`.
pub async fn logout(
    State(st): State<AppState>,
    headers: HeaderMap,
    peer: Option<ConnectInfo<SocketAddr>>,
    tls: Option<axum::Extension<crate::tls::ClientCert>>,
) -> Response {
    let secure = https(&st, &headers, tls.is_some());
    let result = async {
        if let Some((s, u)) = st.auth.person(authorization(&headers), ip(&peer)).await? {
            if let Some(store) = st.auth.session_store() {
                store.end(&s.id).await?;
            }
            st.auth.forget_session(&s.id).await;
            st.auth
                .security()
                .event(&u.username, action::SIGN_OUT, &u.username, None)
                .await;
        }
        Ok::<_, BambooError>(json!({"signed_out": true}))
    }
    .await;
    match result {
        Ok(j) => with_cookie(
            (StatusCode::OK, Json(j)).into_response(),
            &cookie("", 0, secure),
        ),
        Err(e) => error_response(&e),
    }
}

/// `GET /v1/auth/me`: who the request acts as, and how.
pub async fn me(
    State(st): State<AppState>,
    headers: HeaderMap,
    peer: Option<ConnectInfo<SocketAddr>>,
) -> Response {
    let person = st.auth.person(authorization(&headers), ip(&peer)).await;
    as_caller(&st, &headers, &peer, false, |c| async move {
        let person = person?;
        let role = if c.scope.admin {
            Role::Admin
        } else if c.scope.auditor {
            Role::Auditor
        } else if c.scope.read_only {
            Role::ReadOnly
        } else {
            Role::Member
        };
        Ok(json!({
            "principal": c.scope.principal,
            "teams": c.scope.teams,
            "company": c.scope.company,
            "admin": c.scope.admin,
            "read_only": c.scope.read_only,
            "auditor": c.scope.auditor,
            "role": role,
            "session": person.as_ref().map(|(s, u)| json!({
                "display_name": u.display_name,
                "expires_at": format_micros(s.expires_at),
            })),
        }))
    })
    .await
}

/// The signed-in person (a console session is required).
async fn signed_in(
    st: &AppState,
    headers: &HeaderMap,
    peer: &Option<ConnectInfo<SocketAddr>>,
) -> Result<UserRecord> {
    match st.auth.person(authorization(headers), ip(peer)).await? {
        Some((_, u)) => Ok(u),
        None => Err(BambooError::Unauthenticated(
            "sign in with a username and password first (POST /v1/auth/login)".into(),
        )),
    }
}

fn reply<T: serde::Serialize>(r: Result<T>) -> Response {
    match r {
        Ok(v) => (StatusCode::OK, Json(v)).into_response(),
        Err(e) => error_response(&e),
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct AllQuery {
    #[serde(default)]
    pub all: bool,
}

/// `GET /v1/me/tokens`: the signed-in person's own tokens.
pub async fn my_tokens(
    State(st): State<AppState>,
    headers: HeaderMap,
    peer: Option<ConnectInfo<SocketAddr>>,
    q: Query<AllQuery>,
) -> Response {
    reply(
        async {
            let u = signed_in(&st, &headers, &peer).await?;
            let (_, _, tokens) = users(&st)?;
            let list: Vec<J> = tokens
                .list()
                .await?
                .iter()
                .filter(|t| t.owner.as_deref() == Some(u.username.as_str()))
                .filter(|t| q.all || t.is_active())
                .map(token_json)
                .collect();
            Ok(json!({ "tokens": list }))
        }
        .await,
    )
}

/// Body of `POST /v1/me/tokens`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MyTokenBody {
    pub name: String,
    /// Default: all of the person's teams.
    #[serde(default)]
    pub teams: Option<Vec<String>>,
    /// Default: the person's company scope.
    #[serde(default)]
    pub company: Option<bool>,
    #[serde(default)]
    pub admin: bool,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub partitions: Vec<String>,
}

/// The token a person may have for `b`: never wider than `u`.
pub fn token_for(u: &UserRecord, b: MyTokenBody) -> Result<NewToken> {
    let scope = u.scope();
    let name = b.name.trim();
    if name.is_empty() {
        return Err(BambooError::InvalidArgument("`name` is required".into()));
    }
    let teams = b.teams.unwrap_or_else(|| u.teams.clone());
    if let Some(t) = teams.iter().find(|t| !scope.teams.contains(*t)) {
        return Err(BambooError::Forbidden(format!(
            "you are not in team `{t}`, so your tokens cannot be"
        )));
    }
    let company = b.company.unwrap_or(u.company);
    if company && !u.company {
        return Err(BambooError::Forbidden(
            "you have no company scope, so your tokens cannot have it".into(),
        ));
    }
    if b.admin && !scope.admin {
        return Err(BambooError::Forbidden(
            "only administrators can make administrator tokens".into(),
        ));
    }
    let prefix = format!("{}.", u.username);
    let full = if name.starts_with(&prefix) {
        name.to_string()
    } else {
        format!("{prefix}{name}")
    };
    if full.len() > MAX_TOKEN_NAME {
        return Err(BambooError::InvalidArgument(format!(
            "token names are at most {MAX_TOKEN_NAME} characters including your username: \
             `{full}` is {}; pick a name of at most {} characters",
            full.len(),
            MAX_TOKEN_NAME.saturating_sub(prefix.len())
        )));
    }
    Ok(NewToken {
        name: full,
        principal: Some(u.username.clone()),
        teams,
        company,
        admin: b.admin,
        partitions: b.partitions,
        read_only: b.read_only || scope.read_only,
        auditor: scope.auditor,
        owner: Some(u.username.clone()),
    })
}

/// `POST /v1/me/tokens`: issue a token for the signed-in person (the
/// secret is in the answer once).
pub async fn my_token_create(
    State(st): State<AppState>,
    headers: HeaderMap,
    peer: Option<ConnectInfo<SocketAddr>>,
    body: JsonBody<MyTokenBody>,
) -> Response {
    let body = match body {
        Ok(Json(b)) => b,
        Err(e) => return body_error(e),
    };
    reply(
        async {
            let u = signed_in(&st, &headers, &peer).await?;
            let (_, _, tokens) = users(&st)?;
            let issued = tokens.create(token_for(&u, body)?).await?;
            st.auth
                .security()
                .event(
                    &u.username,
                    action::TOKEN_CREATED,
                    &issued.record.id,
                    Some(token_detail(&issued.record)),
                )
                .await;
            Ok(json!({"token": issued.token, "record": token_json(&issued.record)}))
        }
        .await,
    )
}

/// `DELETE /v1/me/tokens/{id}`: revoke one of the signed-in person's tokens.
pub async fn my_token_revoke(
    State(st): State<AppState>,
    headers: HeaderMap,
    peer: Option<ConnectInfo<SocketAddr>>,
    Path(id): Path<String>,
) -> Response {
    reply(
        async {
            let u = signed_in(&st, &headers, &peer).await?;
            let (_, _, tokens) = users(&st)?;
            let mine = tokens
                .get(&id)
                .await?
                .filter(|t| t.owner.as_deref() == Some(u.username.as_str()))
                .ok_or_else(|| BambooError::NotFound(format!("you have no token `{id}`")))?;
            let r = tokens.revoke(&mine.id).await?;
            st.auth.forget_token(&r.id).await;
            st.auth
                .security()
                .event(
                    &u.username,
                    action::TOKEN_REVOKED,
                    &r.id,
                    Some(format!("name {}", r.name)),
                )
                .await;
            Ok(token_json(&r))
        }
        .await,
    )
}

// ------------------------------------------------------------------ admin

/// `GET /v1/admin/users`.
pub async fn list(
    State(st): State<AppState>,
    headers: HeaderMap,
    peer: Option<ConnectInfo<SocketAddr>>,
) -> Response {
    let st2 = st.clone();
    as_caller(&st, &headers, &peer, false, |c| async move {
        require_admin(&c)?;
        let (users, _, tokens) = users(&st2)?;
        let tokens = tokens.list().await?;
        let list: Vec<J> = users
            .list()
            .await?
            .iter()
            .map(|u| {
                let mut j = user_json(u);
                let n = tokens
                    .iter()
                    .filter(|t| t.is_active() && person_token(t, &u.username))
                    .count();
                j["tokens"] = json!(n);
                j
            })
            .collect();
        Ok(json!({ "users": list, "roles": Role::ALL }))
    })
    .await
}

/// Does `t` belong to the person `name` (made by them, or acting as them)?
pub fn person_token(t: &TokenRecord, name: &str) -> bool {
    t.owner.as_deref() == Some(name) || t.principal == name
}

/// Body of `POST /v1/admin/users`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewUserBody {
    pub username: String,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub role: Role,
    #[serde(default)]
    pub teams: Vec<String>,
    #[serde(default)]
    pub company: bool,
    pub password: String,
}

/// `POST /v1/admin/users`.
pub async fn create(
    State(st): State<AppState>,
    headers: HeaderMap,
    peer: Option<ConnectInfo<SocketAddr>>,
    body: JsonBody<NewUserBody>,
) -> Response {
    let body = match body {
        Ok(Json(b)) => b,
        Err(e) => return body_error(e),
    };
    let st2 = st.clone();
    as_caller(&st, &headers, &peer, true, |c| async move {
        require_admin(&c)?;
        let (users, _, _) = users(&st2)?;
        let u = users
            .create(NewUser {
                username: body.username.trim().to_string(),
                display_name: body.display_name,
                role: body.role,
                teams: body.teams,
                company: body.company,
                password: body.password,
            })
            .await?;
        st2.auth.forget_user(&u.username).await;
        st2.auth
            .security()
            .event(
                &c.scope.principal,
                action::USER_ADDED,
                &u.username,
                Some(user_detail(&u)),
            )
            .await;
        Ok(user_json(&u))
    })
    .await
}

/// A person's role and scope, for the audit trail.
pub fn user_detail(u: &UserRecord) -> String {
    let mut d = format!("role {}", u.role);
    if !u.teams.is_empty() {
        d.push_str(&format!(", teams {}", u.teams.join(" ")));
    }
    if u.company {
        d.push_str(", company");
    }
    d
}

/// The audit events for a change from `before` to `after`: disabling,
/// enabling, a new role, and anything else (display name, teams, company
/// scope) as `user_changed`.
pub fn user_changes(
    before: Option<&UserRecord>,
    after: &UserRecord,
    sessions_ended: usize,
) -> Vec<(&'static str, Option<String>)> {
    let Some(b) = before else {
        return vec![(action::USER_CHANGED, Some(user_detail(after)))];
    };
    let mut out = Vec::new();
    if !b.disabled && after.disabled {
        out.push((
            action::USER_DISABLED,
            Some(format!("{sessions_ended} sessions ended")),
        ));
    }
    if b.disabled && !after.disabled {
        out.push((action::USER_ENABLED, None));
    }
    if b.role != after.role {
        out.push((
            action::ROLE_CHANGED,
            Some(format!("{} to {}", b.role, after.role)),
        ));
    }
    let mut other = Vec::new();
    if b.display_name != after.display_name {
        other.push("display name".to_string());
    }
    if b.teams != after.teams {
        other.push(format!("teams {}", after.teams.join(" ")));
    }
    if b.company != after.company {
        other.push(format!("company {}", after.company));
    }
    if !other.is_empty() {
        out.push((action::USER_CHANGED, Some(other.join(", "))));
    }
    out
}

/// Refuse an administrator's change that would lock themselves out.
fn not_self_lockout(c: &Caller, name: &str, ch: &UserChange) -> Result<()> {
    let demote = ch.role.is_some_and(|r| r != Role::Admin);
    if c.scope.principal == name && (ch.disabled == Some(true) || demote) {
        return Err(BambooError::Forbidden(
            "you cannot disable yourself or give up your own admin role; ask another administrator"
                .into(),
        ));
    }
    Ok(())
}

/// End every session of `name` here and in the bucket.
async fn end_sessions(st: &AppState, sessions: &SessionStore, name: &str) -> Result<usize> {
    let ended = sessions.end_all(name).await?;
    for id in &ended {
        st.auth.forget_session(id).await;
    }
    Ok(ended.len())
}

/// `PATCH /v1/admin/users/{name}`: change display name, role, teams,
/// company scope, or disable / enable. Disabling ends their sessions.
pub async fn change(
    State(st): State<AppState>,
    headers: HeaderMap,
    peer: Option<ConnectInfo<SocketAddr>>,
    Path(name): Path<String>,
    body: JsonBody<UserChange>,
) -> Response {
    let body = match body {
        Ok(Json(b)) => b,
        Err(e) => return body_error(e),
    };
    let st2 = st.clone();
    as_caller(&st, &headers, &peer, true, |c| async move {
        require_admin(&c)?;
        not_self_lockout(&c, &name, &body)?;
        let (users, sessions, _) = users(&st2)?;
        let before = users.get(&name).await?;
        let u = users.change(&name, &body).await?;
        st2.auth.forget_user(&name).await;
        let ended = if u.disabled {
            end_sessions(&st2, sessions, &name).await?
        } else {
            0
        };
        for (act, detail) in user_changes(before.as_ref(), &u, ended) {
            st2.auth
                .security()
                .event(&c.scope.principal, act, &name, detail)
                .await;
        }
        let mut j = user_json(&u);
        j["sessions_ended"] = json!(ended);
        Ok(j)
    })
    .await
}

/// Body of `POST /v1/admin/users/{name}/password`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PasswordBody {
    pub password: String,
}

/// `POST /v1/admin/users/{name}/password`: set a new password, clear a
/// lockout and end the person's sessions.
pub async fn reset_password(
    State(st): State<AppState>,
    headers: HeaderMap,
    peer: Option<ConnectInfo<SocketAddr>>,
    Path(name): Path<String>,
    body: JsonBody<PasswordBody>,
) -> Response {
    let body = match body {
        Ok(Json(b)) => b,
        Err(e) => return body_error(e),
    };
    let st2 = st.clone();
    as_caller(&st, &headers, &peer, true, |c| async move {
        require_admin(&c)?;
        let (users, sessions, _) = users(&st2)?;
        let u = users.set_password(&name, &body.password).await?;
        st2.auth.forget_user(&name).await;
        let ended = end_sessions(&st2, sessions, &name).await?;
        st2.auth
            .security()
            .event(
                &c.scope.principal,
                action::PASSWORD_RESET,
                &name,
                Some(format!("lockout cleared, {ended} sessions ended")),
            )
            .await;
        let mut j = user_json(&u);
        j["sessions_ended"] = json!(ended);
        Ok(j)
    })
    .await
}

/// `DELETE /v1/admin/users/{name}/tokens`: revoke every token of a person
/// (theirs, or acting as them) at once.
pub async fn revoke_tokens(
    State(st): State<AppState>,
    headers: HeaderMap,
    peer: Option<ConnectInfo<SocketAddr>>,
    Path(name): Path<String>,
) -> Response {
    let st2 = st.clone();
    as_caller(&st, &headers, &peer, true, |c| async move {
        require_admin(&c)?;
        let (_, _, tokens) = users(&st2)?;
        let mut revoked = Vec::new();
        for t in tokens.list().await? {
            if t.is_active() && person_token(&t, &name) {
                let r = tokens.revoke(&t.id).await?;
                st2.auth.forget_token(&r.id).await;
                st2.auth
                    .security()
                    .event(
                        &c.scope.principal,
                        action::TOKEN_REVOKED,
                        &r.id,
                        Some(format!("name {}; every token of {name}", r.name)),
                    )
                    .await;
                revoked.push(token_json(&r));
            }
        }
        Ok(json!({ "revoked": revoked }))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn person(role: Role) -> UserRecord {
        UserRecord {
            username: "ana".into(),
            display_name: "Ana".into(),
            role,
            teams: vec!["sre".into(), "ops".into()],
            company: false,
            disabled: false,
            password_hash: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
            failed_logins: 0,
            locked_until: None,
        }
    }

    fn body(name: &str) -> MyTokenBody {
        MyTokenBody {
            name: name.into(),
            ..MyTokenBody::default()
        }
    }

    #[test]
    fn a_persons_tokens_are_never_wider_than_them() {
        let t = token_for(&person(Role::Member), body("laptop")).unwrap();
        assert_eq!(t.name, "ana.laptop");
        assert_eq!(t.principal.as_deref(), Some("ana"));
        assert_eq!(t.owner.as_deref(), Some("ana"));
        assert_eq!(t.teams, vec!["sre", "ops"]);
        assert!(!t.company && !t.admin && !t.read_only && !t.auditor);
        assert_eq!(
            token_for(&person(Role::Member), body("ana.x"))
                .unwrap()
                .name,
            "ana.x"
        );
        let narrower = token_for(
            &person(Role::Member),
            MyTokenBody {
                teams: Some(vec!["sre".into()]),
                read_only: true,
                ..body("ci")
            },
        )
        .unwrap();
        assert_eq!(narrower.teams, vec!["sre"]);
        assert!(narrower.read_only);
        for wider in [
            MyTokenBody {
                teams: Some(vec!["finance".into()]),
                ..body("x")
            },
            MyTokenBody {
                company: Some(true),
                ..body("x")
            },
            MyTokenBody {
                admin: true,
                ..body("x")
            },
        ] {
            assert!(matches!(
                token_for(&person(Role::Member), wider),
                Err(BambooError::Forbidden(_))
            ));
        }
        assert!(token_for(&person(Role::Member), body(" ")).is_err());
        // The `ana.` prefix counts toward the 64-character limit, with a
        // clear answer instead of a refusal from the store.
        assert_eq!(
            token_for(&person(Role::Member), body(&"x".repeat(60)))
                .unwrap()
                .name
                .len(),
            64
        );
        match token_for(&person(Role::Member), body(&"x".repeat(61))) {
            Err(BambooError::InvalidArgument(m)) => assert!(m.contains("at most 60"), "{m}"),
            other => panic!("{other:?}"),
        }
        assert!(
            token_for(&person(Role::ReadOnly), body("r"))
                .unwrap()
                .read_only
        );
        assert!(
            token_for(&person(Role::Auditor), body("a"))
                .unwrap()
                .auditor
        );
        assert!(
            token_for(
                &person(Role::Admin),
                MyTokenBody {
                    admin: true,
                    ..body("a")
                }
            )
            .unwrap()
            .admin
        );
    }

    #[test]
    fn cookies() {
        let mut h = HeaderMap::new();
        h.insert(
            header::COOKIE,
            HeaderValue::from_static("theme=dark; bamboo_session=bms_x ; other=1"),
        );
        assert_eq!(session_cookie(&h).as_deref(), Some("bms_x"));
        assert_eq!(session_cookie(&HeaderMap::new()), None);
        let c = cookie("v", 60, true);
        assert!(c.contains("HttpOnly") && c.contains("SameSite=Strict") && c.ends_with("; Secure"));
        assert!(!cookie("v", 60, false).contains("Secure"));
        let b: LoginBody =
            serde_json::from_str(r#"{"username":"ana","password":"hunter2 hunter2"}"#).unwrap();
        assert!(!format!("{b:?}").contains("hunter2"));
    }

    #[test]
    fn admins_cannot_lock_themselves_out() {
        let c = Caller {
            scope: bamboo_core::ScopeSet::admin("root"),
            partitions: None,
        };
        let off = UserChange {
            disabled: Some(true),
            ..UserChange::default()
        };
        let demote = UserChange {
            role: Some(Role::Member),
            ..UserChange::default()
        };
        assert!(not_self_lockout(&c, "root", &off).is_err());
        assert!(not_self_lockout(&c, "root", &demote).is_err());
        assert!(not_self_lockout(&c, "ana", &off).is_ok());
        assert!(not_self_lockout(&c, "root", &UserChange::default()).is_ok());
    }
}
