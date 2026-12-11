// SPDX-License-Identifier: Elastic-2.0
//! Reading the whole audit trail over HTTP (administrators and auditors).
//!
//! * `GET /v1/admin/audit/export[?since=&until=&actor=&action=]` — every
//!   matching entry of every partition the caller may read, as
//!   newline-delimited JSON (`application/x-ndjson`), streamed page by
//!   page so the gateway never holds the trail in memory. Each partition's
//!   entries come in the order they were committed (oldest first);
//!   partitions are interleaved by entry time. An error after the first
//!   line ends the stream with one `{"error": …}` line.
//! * `GET /v1/admin/audit/summary[?days=7]` — counts for the console's
//!   dashboard: entries per day (writes, sign-ins, failed sign-ins), the
//!   most active actors and the latest alerts.

use crate::http::{client_cn, error_response, ip, AppState};
use crate::security::action;
use crate::service::{Caller, CypherCall, QueryService};
use axum::body::Body;
use axum::extract::{ConnectInfo, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use bamboo_core::error::{BambooError, Result};
use bamboo_core::model::{format_micros, now_micros, parse_rfc3339, Micros, Value};
use serde::Deserialize;
use serde_json::{json, Map, Value as J};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::Arc;

/// Entries read from one partition per call.
pub const PAGE: i64 = 500;
/// Lines buffered between the reader and the client.
const CHANNEL: usize = 4;
/// The summary reads at most this many entries (and says so).
pub const SUMMARY_MAX_ENTRIES: u64 = 200_000;
/// Longest summary window.
pub const SUMMARY_MAX_DAYS: u32 = 31;
/// Alerts listed in the summary.
const SUMMARY_ALERTS: usize = 10;
/// Actors listed in the summary.
const SUMMARY_ACTORS: usize = 10;
const DAY: Micros = 86_400 * 1_000_000;

/// The columns of `memory.audit`, as exported.
const COLUMNS: &str = "id, at, seq, actor, action, maintenance, statement_sha256, \
                       idempotency_key, created, updated, deleted, ids_omitted, subject, \
                       detail, prev_hash";

/// Filters of `GET /v1/admin/audit/export`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExportQuery {
    /// RFC 3339 time: entries at or after it.
    #[serde(default)]
    pub since: Option<String>,
    /// RFC 3339 time: entries at or before it.
    #[serde(default)]
    pub until: Option<String>,
    #[serde(default)]
    pub actor: Option<String>,
    #[serde(default)]
    pub action: Option<String>,
}

impl ExportQuery {
    /// The `memory.audit` options for these filters (oldest first).
    fn options(&self) -> Result<BTreeMap<String, Value>> {
        let mut o = BTreeMap::new();
        o.insert("order".into(), Value::String("oldest".into()));
        o.insert("limit".into(), Value::Int(PAGE));
        for (k, v) in [("since", &self.since), ("until", &self.until)] {
            if let Some(t) = v.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
                parse_rfc3339(t).map_err(|_| {
                    BambooError::InvalidArgument(format!(
                        "`{k}` must be an RFC 3339 time such as 2026-01-31T00:00:00Z"
                    ))
                })?;
                o.insert(k.into(), Value::String(t.into()));
            }
        }
        for (k, v) in [("actor", &self.actor), ("action", &self.action)] {
            if let Some(s) = v.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                o.insert(k.into(), Value::String(s.into()));
            }
        }
        Ok(o)
    }
}

/// One partition's place in an export.
struct Part {
    name: String,
    buf: VecDeque<(Micros, J)>,
    after_seq: Option<i64>,
    done: bool,
}

/// Every matching entry of every readable partition, page by page.
pub struct AuditPager {
    svc: Arc<dyn QueryService>,
    caller: Caller,
    options: BTreeMap<String, Value>,
    parts: Vec<Part>,
}

/// Refuse callers who are neither administrators nor auditors.
pub fn require_audit_reader(c: &Caller) -> Result<()> {
    if c.scope.admin || c.scope.auditor {
        Ok(())
    } else {
        Err(BambooError::Forbidden(
            "reading the whole audit trail needs an administrator or auditor".into(),
        ))
    }
}

impl AuditPager {
    pub async fn new(svc: Arc<dyn QueryService>, caller: Caller, q: &ExportQuery) -> Result<Self> {
        require_audit_reader(&caller)?;
        let options = q.options()?;
        let parts = svc
            .health()
            .await
            .partitions
            .into_iter()
            .filter(|p| caller.may_access(p))
            .map(|name| Part {
                name,
                buf: VecDeque::new(),
                after_seq: None,
                done: false,
            })
            .collect();
        Ok(AuditPager {
            svc,
            caller,
            options,
            parts,
        })
    }

    /// Read the next page of partition `i`.
    async fn fill(&mut self, i: usize) -> Result<()> {
        let mut o = self.options.clone();
        if let Some(s) = self.parts[i].after_seq {
            o.insert("after_seq".into(), Value::Int(s));
        }
        let mut params = BTreeMap::new();
        params.insert("o".to_string(), Value::Map(o));
        let r = self
            .svc
            .execute(
                &self.caller,
                CypherCall {
                    query: format!("CALL memory.audit($o) YIELD {COLUMNS} RETURN {COLUMNS}"),
                    params,
                    partitions: vec![self.parts[i].name.clone()],
                    ..CypherCall::default()
                },
            )
            .await?;
        let part = &mut self.parts[i];
        if r.rows.len() < usize::try_from(PAGE).unwrap_or(usize::MAX) {
            part.done = true;
        }
        for row in r.rows {
            let mut m = Map::new();
            m.insert("partition".into(), J::String(part.name.clone()));
            for (c, v) in r.columns.iter().zip(row) {
                m.insert(c.clone(), v);
            }
            let at = m
                .get("at")
                .and_then(J::as_str)
                .and_then(|t| parse_rfc3339(t).ok())
                .unwrap_or(0);
            if let Some(s) = m.get("seq").and_then(J::as_i64) {
                part.after_seq = Some(s);
            }
            part.buf.push_back((at, J::Object(m)));
        }
        Ok(())
    }

    /// The next entry, or `None` at the end.
    pub async fn next(&mut self) -> Result<Option<J>> {
        for i in 0..self.parts.len() {
            if self.parts[i].buf.is_empty() && !self.parts[i].done {
                self.fill(i).await?;
            }
        }
        let next = self
            .parts
            .iter()
            .enumerate()
            .filter_map(|(i, p)| p.buf.front().map(|(at, _)| (*at, i)))
            .min();
        Ok(next.and_then(|(_, i)| self.parts[i].buf.pop_front().map(|(_, j)| j)))
    }
}

/// The caller of an HTTP request.
async fn caller(
    st: &AppState,
    headers: &HeaderMap,
    peer: &Option<ConnectInfo<SocketAddr>>,
) -> Result<Caller> {
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok());
    st.auth
        .resolve_request(auth, ip(peer), client_cn(headers))
        .await
}

/// `GET /v1/admin/audit/export`.
pub async fn export(
    State(st): State<AppState>,
    headers: HeaderMap,
    peer: Option<ConnectInfo<SocketAddr>>,
    q: std::result::Result<Query<ExportQuery>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let q = match q {
        Ok(Query(q)) => q,
        Err(e) => {
            return error_response(&BambooError::InvalidArgument(e.body_text()));
        }
    };
    let c = match caller(&st, &headers, &peer).await {
        Ok(c) => c,
        Err(e) => return error_response(&e),
    };
    let mut pager = match AuditPager::new(st.svc.clone(), c.clone(), &q).await {
        Ok(p) => p,
        Err(e) => return error_response(&e),
    };
    // The first page now, so a refusal is still a proper error status.
    let first = match pager.next().await {
        Ok(f) => f,
        Err(e) => return error_response(&e),
    };
    let mut filters = Vec::new();
    for (k, v) in [
        ("since", &q.since),
        ("until", &q.until),
        ("actor", &q.actor),
        ("action", &q.action),
    ] {
        if let Some(v) = v.as_deref().filter(|v| !v.trim().is_empty()) {
            filters.push(format!("{k} {}", v.trim()));
        }
    }
    st.auth
        .security()
        .event(
            &c.scope.principal,
            action::AUDIT_EXPORTED,
            "audit trail",
            (!filters.is_empty()).then(|| filters.join(", ")),
        )
        .await;
    let (tx, rx) = tokio::sync::mpsc::channel::<std::io::Result<bytes::Bytes>>(CHANNEL);
    tokio::spawn(async move {
        let mut next = first;
        while let Some(j) = next {
            let mut line = j.to_string();
            line.push('\n');
            if tx.send(Ok(line.into())).await.is_err() {
                return; // the client went away
            }
            next = match pager.next().await {
                Ok(n) => n,
                Err(e) => {
                    tracing::warn!("audit export stopped: {e}");
                    let line = format!(
                        "{}\n",
                        json!({"error": {"code": e.code(), "message": e.to_string()}})
                    );
                    let _ = tx.send(Ok(line.into())).await;
                    return;
                }
            };
        }
    });
    let mut r = Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(rx)).into_response();
    let h = r.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/x-ndjson"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static("attachment; filename=\"bamboo-audit.ndjson\""),
    );
    r
}

/// Query of `GET /v1/admin/audit/summary`.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SummaryQuery {
    #[serde(default)]
    pub days: Option<u32>,
}

/// Is `action` a security event rather than a write?
pub fn security_action(a: &str) -> bool {
    action::ALL.contains(&a)
}

/// Counts for the dashboard over the last `days` days (UTC), ending `now`.
pub async fn summary_of(pager: &mut AuditPager, days: u32, now: Micros) -> Result<J> {
    let today = now - now.rem_euclid(DAY);
    let start = today - i64::from(days.saturating_sub(1)) * DAY;
    let mut per_day: BTreeMap<i64, [u64; 3]> = (0..i64::from(days))
        .map(|d| (start + d * DAY, [0; 3]))
        .collect();
    let mut actors: HashMap<String, u64> = HashMap::new();
    let mut alerts: VecDeque<J> = VecDeque::new();
    let (mut n, mut partial) = (0u64, false);
    while let Some(e) = pager.next().await? {
        n += 1;
        if n > SUMMARY_MAX_ENTRIES {
            partial = true;
            break;
        }
        let s = |k: &str| e.get(k).and_then(J::as_str).unwrap_or("").to_string();
        let at = parse_rfc3339(&s("at")).unwrap_or(0);
        let act = s("action");
        let maintenance = e.get("maintenance").and_then(J::as_bool).unwrap_or(false);
        if let Some(c) = per_day.get_mut(&(at - at.rem_euclid(DAY))) {
            match act.as_str() {
                action::SIGN_IN => c[1] += 1,
                action::SIGN_IN_FAILED => c[2] += 1,
                a if !maintenance && !security_action(a) => c[0] += 1,
                _ => {}
            }
        }
        if !maintenance {
            *actors.entry(s("actor")).or_default() += 1;
        }
        if act == action::ALERT {
            if alerts.len() == SUMMARY_ALERTS {
                alerts.pop_front();
            }
            alerts.push_back(json!({
                "at": s("at"), "subject": e.get("subject"), "detail": e.get("detail"),
                "partition": e.get("partition"),
            }));
        }
    }
    let mut top: Vec<(String, u64)> = actors.into_iter().collect();
    top.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    top.truncate(SUMMARY_ACTORS);
    Ok(json!({
        "since": format_micros(start),
        "days": per_day.into_iter().map(|(d, c)| json!({
            "day": format_micros(d).get(..10).unwrap_or_default(),
            "writes": c[0], "sign_ins": c[1], "failed_sign_ins": c[2],
        })).collect::<Vec<_>>(),
        "top_actors": top.into_iter().map(|(a, n)| json!({"actor": a, "entries": n})).collect::<Vec<_>>(),
        "alerts": alerts.into_iter().rev().collect::<Vec<_>>(),
        "entries": n.min(SUMMARY_MAX_ENTRIES),
        "partial": partial,
    }))
}

/// `GET /v1/admin/audit/summary`.
pub async fn summary(
    State(st): State<AppState>,
    headers: HeaderMap,
    peer: Option<ConnectInfo<SocketAddr>>,
    q: std::result::Result<Query<SummaryQuery>, axum::extract::rejection::QueryRejection>,
) -> Response {
    let result = async {
        let q = q
            .map_err(|e| BambooError::InvalidArgument(e.body_text()))?
            .0;
        let days = q.days.unwrap_or(7);
        if !(1..=SUMMARY_MAX_DAYS).contains(&days) {
            return Err(BambooError::InvalidArgument(format!(
                "`days` must be 1 to {SUMMARY_MAX_DAYS}"
            )));
        }
        let c = caller(&st, &headers, &peer).await?;
        let now = now_micros();
        let start = now - now.rem_euclid(DAY) - i64::from(days - 1) * DAY;
        let mut pager = AuditPager::new(
            st.svc.clone(),
            c,
            &ExportQuery {
                since: Some(format_micros(start)),
                ..ExportQuery::default()
            },
        )
        .await?;
        summary_of(&mut pager, days, now).await
    }
    .await;
    match result {
        Ok(j) => (StatusCode::OK, Json(j)).into_response(),
        Err(e) => error_response(&e),
    }
}
