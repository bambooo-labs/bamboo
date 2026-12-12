// SPDX-License-Identifier: Elastic-2.0
//! The admin console: a page at `GET /admin` and the admin-only JSON API it
//! uses beside `/v1/cypher`, `/v1/recall` and `/v1/remember`.
//!
//! * `GET /admin` (and `/admin/app.js`, `/admin/app.css`) — the console, built
//!   into the binary. The page holds no data: everything it shows comes from
//!   the API with the caller's own token, so it can do nothing the API
//!   cannot, and visibility, quotas and the audit trail apply unchanged.
//! * `GET /v1/admin/overview` — server, health, request metrics and counts.
//! * `GET /v1/admin/tokens[?all=true]`, `POST /v1/admin/tokens`,
//!   `DELETE /v1/admin/tokens/{id or name}` — issued tokens (the secret is
//!   returned once, on creation).
//! * `GET /v1/admin/config` — the effective settings, secrets redacted.
//! * `GET /v1/admin/audit/export` — the audit trail as NDJSON, oldest first
//!   (administrators and auditors).
//!
//! Every `/v1/admin/*` endpoint needs an administrator (`403 FORBIDDEN`
//! otherwise). On this computer in single-user mode the anonymous caller is
//! one (`gateway.anonymous_admin`); elsewhere use a token made with
//! `bamboo token create <name> --admin`.

use crate::http::AppState;
use crate::service::{Caller, CypherCall, QueryService};
use bamboo_core::error::{BambooError, Result};
use bamboo_core::model::{format_micros, now_micros, TemporalFilter};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value as J};

/// The console page.
pub const PAGE: &str = include_str!("admin/index.html");
/// The console script.
pub const SCRIPT: &str = include_str!("admin/app.js");
/// The console style sheet.
pub const STYLE: &str = include_str!("admin/app.css");

/// Content security policy for the console: nothing but its own files and
/// its own API, no framing, no inline script.
pub const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; \
connect-src 'self'; img-src 'self' data:; base-uri 'none'; form-action 'none'; \
frame-ancestors 'none'";

/// What the server knows about itself, shown on the console's overview and
/// settings pages. Built once at startup.
#[derive(Clone, Debug, Default, Serialize)]
pub struct ServerInfo {
    pub version: String,
    /// `serve` or `gateway`.
    pub role: String,
    /// When the process started (RFC 3339).
    pub started_at: String,
    /// The storage connection string, credentials redacted.
    pub storage: String,
    pub http_url: String,
    pub mcp_url: String,
    pub admin_url: String,
    /// The embedding model (`None`: keyword and graph search only).
    pub embedding: Option<String>,
    /// Whether callers without a token are let in.
    pub allow_anonymous: bool,
    /// Whether they are administrators.
    pub anonymous_admin: bool,
    /// The effective settings, secrets redacted ([`redact`]).
    #[serde(skip)]
    pub settings: J,
}

impl ServerInfo {
    /// The info for a server started now.
    pub fn new(role: &str) -> Self {
        ServerInfo {
            version: env!("CARGO_PKG_VERSION").into(),
            role: role.into(),
            started_at: format_micros(now_micros()),
            ..ServerInfo::default()
        }
    }
}

fn secret_key(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    [
        "token",
        "secret",
        "api_key",
        "apikey",
        "password",
        "webhook_url",
    ]
    .iter()
    .any(|s| n.ends_with(s))
}

/// Replace secrets in a settings document: values under keys that end in
/// `token`, `secret`, `api_key` or `password`, and credentials inside URLs.
pub fn redact(v: &J) -> J {
    match v {
        J::Object(m) => J::Object(
            m.iter()
                .map(|(k, v)| {
                    let v = match v {
                        J::String(s) if secret_key(k) && !s.is_empty() => json!("***"),
                        J::Array(items) if secret_key(k) => {
                            J::Array(items.iter().map(|_| json!("***")).collect())
                        }
                        other => redact(other),
                    };
                    (k.clone(), v)
                })
                .collect(),
        ),
        J::Array(items) => J::Array(items.iter().map(redact).collect()),
        J::String(s) => J::String(redact_url(s)),
        other => other.clone(),
    }
}

/// Hide a URL's password and secret-looking query values.
pub fn redact_url(s: &str) -> String {
    let Some((scheme, rest)) = s.split_once("://") else {
        return s.to_string();
    };
    let (rest, query) = match rest.split_once('?') {
        Some((r, q)) => (r, Some(q)),
        None => (rest, None),
    };
    let authority_end = rest.find('/').unwrap_or(rest.len());
    let (authority, path) = rest.split_at(authority_end);
    let authority = match authority.rsplit_once('@') {
        Some((user, host)) => {
            let user = user.split_once(':').map_or(user, |(u, _)| u);
            format!("{user}:***@{host}")
        }
        None => authority.to_string(),
    };
    let mut out = format!("{scheme}://{authority}{path}");
    if let Some(q) = query {
        let pairs: Vec<String> = q
            .split('&')
            .map(|pair| match pair.split_once('=') {
                Some((k, _)) if secret_key(k) || k.to_ascii_lowercase().contains("key") => {
                    format!("{k}=***")
                }
                _ => pair.to_string(),
            })
            .collect();
        out.push('?');
        out.push_str(&pairs.join("&"));
    }
    out
}

/// Refuse callers who are not administrators.
pub fn require_admin(caller: &Caller) -> Result<()> {
    if caller.scope.admin {
        Ok(())
    } else {
        Err(BambooError::Forbidden(
            "the admin console and /v1/admin need an administrator; \
             create a token with `bamboo token create <name> --admin`"
                .into(),
        ))
    }
}

/// Counts shown on the overview. Each is `None` when its query failed (for
/// example a store too large for the query budget); `errors` says why.
#[derive(Clone, Debug, Default, Serialize)]
pub struct Counts {
    pub facts: Option<u64>,
    pub current_facts: Option<u64>,
    pub entities: Option<u64>,
    pub sources: Option<u64>,
    pub superseded: Option<u64>,
    pub conflicts: Option<u64>,
    pub tokens: Option<u64>,
    pub errors: Vec<String>,
}

async fn count(
    svc: &dyn QueryService,
    caller: &Caller,
    partitions: &[String],
    query: &str,
    temporal: TemporalFilter,
) -> Result<u64> {
    let r = svc
        .execute(
            caller,
            CypherCall {
                query: query.into(),
                partitions: partitions.to_vec(),
                temporal,
                ..CypherCall::default()
            },
        )
        .await?;
    Ok(r.rows
        .iter()
        .filter_map(|row| row.first().and_then(J::as_u64))
        .sum())
}

/// Count memories, entities, sources, supersessions and conflicts in every
/// partition the caller may use.
pub async fn counts(svc: &dyn QueryService, caller: &Caller, partitions: &[String]) -> Counts {
    let mut c = Counts::default();
    let queries: [(&str, TemporalFilter); 6] = [
        ("MATCH (f:Fact) RETURN count(f)", TemporalFilter::All),
        ("MATCH (f:Fact) RETURN count(f)", TemporalFilter::Current),
        ("MATCH (e:Entity) RETURN count(e)", TemporalFilter::All),
        ("MATCH (s:Episode) RETURN count(s)", TemporalFilter::All),
        (
            "MATCH ()-[r:SUPERSEDES]->() RETURN count(r)",
            TemporalFilter::All,
        ),
        (
            "MATCH ()-[r:CONFLICTS_WITH]->() RETURN count(r)",
            TemporalFilter::All,
        ),
    ];
    let mut out = Vec::new();
    for (q, t) in queries {
        out.push(match count(svc, caller, partitions, q, t).await {
            Ok(n) => Some(n),
            Err(e) => {
                c.errors.push(format!("{q}: {e}"));
                None
            }
        });
    }
    if let [facts, current, entities, sources, superseded, conflicts] = out[..] {
        c.facts = facts;
        c.current_facts = current;
        c.entities = entities;
        c.sources = sources;
        c.superseded = superseded;
        c.conflicts = conflicts;
    }
    c
}

/// `GET /v1/admin/overview`.
pub async fn overview(st: &AppState, caller: &Caller) -> Result<J> {
    require_admin(caller)?;
    let health = st.svc.health().await;
    let partitions: Vec<String> = health
        .partitions
        .iter()
        .filter(|p| caller.may_access(p))
        .cloned()
        .collect();
    let mut counts = counts(st.svc.as_ref(), caller, &partitions).await;
    if let Some(store) = st.auth.token_store() {
        match store.list().await {
            Ok(list) => {
                counts.tokens = Some(list.iter().filter(|t| t.is_active()).count() as u64);
            }
            Err(e) => counts.errors.push(format!("tokens: {e}")),
        }
    }
    let uptime = bamboo_core::model::parse_rfc3339(&st.info.started_at)
        .map(|t| (now_micros() - t).max(0) / 1_000_000)
        .unwrap_or(0);
    Ok(json!({
        "server": &*st.info,
        "uptime_seconds": uptime,
        "health": health,
        "metrics": st.metrics.snapshot(),
        "counts": counts,
        "memory": memory_settings(&st.info.settings),
        "caller": {
            "principal": caller.scope.principal,
            "teams": caller.scope.teams,
            "company": caller.scope.company,
            "admin": caller.scope.admin,
        },
    }))
}

/// The memory-sharing settings the console shows: organisation mode and
/// the stale age (0 = off).
pub fn memory_settings(settings: &J) -> J {
    json!({
        "organisation_mode": settings
            .pointer("/engine/organisation_mode")
            .and_then(J::as_bool)
            .unwrap_or(false),
        "stale_after_days": settings
            .pointer("/engine/consolidation/stale_after_days")
            .and_then(J::as_u64)
            .unwrap_or(0),
    })
}

/// `GET /v1/admin/config`.
pub fn config(st: &AppState, caller: &Caller) -> Result<J> {
    require_admin(caller)?;
    Ok(json!({"server": &*st.info, "settings": st.info.settings}))
}

/// Body of `POST /v1/admin/tokens`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewTokenBody {
    pub name: String,
    #[serde(default)]
    pub principal: Option<String>,
    #[serde(default)]
    pub teams: Vec<String>,
    #[serde(default)]
    pub company: bool,
    #[serde(default)]
    pub admin: bool,
    #[serde(default)]
    pub partitions: Vec<String>,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub auditor: bool,
}

fn store(st: &AppState) -> Result<&bamboo_storage::tokens::TokenStore> {
    st.auth.token_store().ok_or_else(|| {
        BambooError::Precondition(
            "this server does not issue tokens: its tokens are set in the config file".into(),
        )
    })
}

/// `GET /v1/admin/tokens`: active tokens, or all with `all`.
pub async fn tokens(st: &AppState, caller: &Caller, all: bool) -> Result<J> {
    require_admin(caller)?;
    let mut list = store(st)?.list().await?;
    if !all {
        list.retain(|t| t.is_active());
    }
    let list: Vec<J> = list
        .into_iter()
        .map(|t| {
            json!({
                "id": t.id, "name": t.name, "principal": t.principal, "teams": t.teams,
                "company": t.company, "admin": t.admin, "partitions": t.partitions,
                "created_at": t.created_at, "revoked_at": t.revoked_at, "owner": t.owner,
            })
        })
        .collect();
    Ok(json!({ "tokens": list }))
}

/// `POST /v1/admin/tokens`: issue a token; its secret is in the answer once.
pub async fn create_token(st: &AppState, caller: &Caller, body: NewTokenBody) -> Result<J> {
    require_admin(caller)?;
    let name = body.name.trim().to_string();
    if name.is_empty() {
        return Err(BambooError::InvalidArgument("`name` is required".into()));
    }
    let issued = store(st)?
        .create(bamboo_storage::tokens::NewToken {
            name,
            principal: body.principal.filter(|p| !p.trim().is_empty()),
            teams: body.teams,
            company: body.company,
            admin: body.admin,
            partitions: body.partitions,
            read_only: body.read_only,
            auditor: body.auditor,
            owner: None,
        })
        .await?;
    let r = issued.record;
    crate::users::token_event(st, &caller.scope.principal, "token_created", &r);
    Ok(json!({
        "token": issued.token,
        "record": {
            "id": r.id, "name": r.name, "principal": r.principal, "teams": r.teams,
            "company": r.company, "admin": r.admin, "partitions": r.partitions,
            "created_at": r.created_at, "revoked_at": r.revoked_at,
        },
    }))
}

/// `DELETE /v1/admin/tokens/{id or name}`: revoke a token at once on this
/// gateway (other gateways within their cache time, 30 s).
pub async fn revoke_token(st: &AppState, caller: &Caller, id_or_name: &str) -> Result<J> {
    require_admin(caller)?;
    let r = store(st)?.revoke(id_or_name).await?;
    st.auth.forget_token(&r.id).await;
    crate::users::token_event(st, &caller.scope.principal, "token_revoked", &r);
    Ok(json!({"id": r.id, "name": r.name, "revoked_at": r.revoked_at}))
}

/// `GET /v1/admin/audit/export`: the audit trail as NDJSON (one entry per
/// line, oldest first), filtered by `since`,`until`, `actor` and `action`;
/// administrators and auditors only. Entries are read a page at a time
/// while the answer is sent, so the trail is never held in memory. An
/// error after the first page ends the stream with an `{"error": ...}`
/// line.
pub async fn audit_export(
    st: AppState,
    caller: Caller,
    q: crate::audit::ExportQuery,
) -> Result<axum::response::Response> {
    use crate::audit::{export_page, require_auditor};
    use axum::http::header;
    use axum::response::IntoResponse;
    require_auditor(&caller)?;
    let partition = match &q.partition {
        Some(p) => p.clone(),
        None => st
            .svc
            .health()
            .await
            .partitions
            .into_iter()
            .next()
            .ok_or_else(|| BambooError::Unavailable("no partitions".into()))?,
    };
    let lines = |rows: Vec<serde_json::Map<String, J>>| {
        let mut out = Vec::new();
        for r in rows {
            if let Ok(mut line) = serde_json::to_vec(&J::Object(r)) {
                line.push(b'\n');
                out.extend(line);
            }
        }
        bytes::Bytes::from(out)
    };
    // The first page is read before answering, so refusals get a status.
    let (rows, next) = export_page(st.svc.as_ref(), &caller, &partition, &q, 0).await?;
    let first = lines(rows);
    let rest = futures::stream::unfold(next, move |after| {
        let (svc, caller, partition, q) =
            (st.svc.clone(), caller.clone(), partition.clone(), q.clone());
        async move {
            let after = after?;
            Some(
                match export_page(svc.as_ref(), &caller, &partition, &q, after).await {
                    Ok((rows, next)) => (lines(rows), next),
                    Err(e) => {
                        let mut line = serde_json::to_vec(&json!({"error": {
                            "code": e.code(), "message": e.to_string(),
                        }}))
                        .unwrap_or_default();
                        line.push(b'\n');
                        (bytes::Bytes::from(line), None)
                    }
                },
            )
        }
    });
    let body = futures::StreamExt::map(
        futures::StreamExt::chain(futures::stream::once(async move { first }), rest),
        Ok::<_, std::convert::Infallible>,
    );
    Ok((
        [
            (header::CONTENT_TYPE, "application/x-ndjson"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        axum::body::Body::from_stream(body),
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_settings_from_the_effective_config() {
        assert_eq!(
            memory_settings(&json!({})),
            json!({"organisation_mode": false, "stale_after_days": 0})
        );
        let on = json!({"engine": {"organisation_mode": true, "consolidation": {"stale_after_days": 90}}});
        assert_eq!(
            memory_settings(&on),
            json!({"organisation_mode": true, "stale_after_days": 90})
        );
    }

    #[test]
    fn secrets_are_redacted() {
        let cfg = json!({
            "storage": {"url": "s3://AKIA:hunter2@bucket/prefix?region=eu&secret_access_key=abc&access_key_id=def"},
            "gateway": {
                "engine_token": "s3cr3t", "allowed_origins": ["https://a.example"],
                "tokens": [{"token": "bmb_x", "principal": "alex"}],
                "oidc": {"client_secret": "x", "client_id": "bamboo"},
                "tls_key": "/etc/key.pem",
            },
            "embedding": {"api_key": "sk-1", "url": "https://api.openai.com/v1", "dims": 768},
            "empty_token": "",
        });
        let r = redact(&cfg);
        let text = r.to_string();
        for secret in [
            "hunter2", "s3cr3t", "bmb_x", "sk-1", "\"x\"", "=abc", "=def",
        ] {
            assert!(!text.contains(secret), "{secret} leaked: {text}");
        }
        assert_eq!(
            r["storage"]["url"],
            "s3://AKIA:***@bucket/prefix?region=eu&secret_access_key=***&access_key_id=***"
        );
        assert_eq!(r["gateway"]["tokens"][0]["principal"], "alex");
        assert_eq!(r["gateway"]["oidc"]["client_id"], "bamboo");
        assert_eq!(r["gateway"]["tls_key"], "/etc/key.pem");
        assert_eq!(r["embedding"]["dims"], 768);
        assert_eq!(r["empty_token"], "", "nothing to hide");
        assert_eq!(redact_url("file:///data"), "file:///data");
        assert_eq!(redact_url("not a url"), "not a url");
        assert_eq!(redact_url("https://user@host/x"), "https://user:***@host/x");
    }

    #[test]
    fn page_files_are_built_in() {
        assert!(PAGE.contains("<script src=\"/admin/app.js\""));
        assert!(!SCRIPT.is_empty() && !STYLE.is_empty());
        assert!(CSP.contains("script-src 'self'") && !CSP.contains("unsafe"));
    }
}
