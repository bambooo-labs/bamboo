// SPDX-License-Identifier: Elastic-2.0
//! Security events and alerts.
//!
//! The gateway records sign-ins, account changes and token changes in the
//! audit trail by dropping [`AuditEvent`]s into the bucket's audit inbox
//! ([`bamboo_storage::audit_inbox`]); the writer of the home partition
//! takes them in. Recording never blocks or fails the request: each event
//! is stored by a background task, which logs a warning if it cannot.
//!
//! Alerts (`[gateway.alerts]`) are raised when
//!
//! * `failed_sign_ins` sign-ins fail for one account, or from one address,
//!   within `window_minutes` (once per window per account or address, not
//!   on every further failure),
//! * an account is locked after repeated wrong passwords (every time),
//! * one statement deletes at least `bulk_delete` nodes.
//!
//! Every read of a restricted memory is recorded as a `restricted_view`
//! event (actor: the reader, subject: the memory id), from the ids the
//! engine reports with each result.
//!
//! Each alert is logged at warn, recorded as an `alert` event by `system`
//! (subject: the account, address or principal; detail: what happened, in
//! words) and, with `webhook_url`, posted as a small JSON document with a
//! bounded timeout, in the background.

use crate::service::{Caller, CypherCall, GatewayResponse, HealthInfo, QueryService};
use async_trait::async_trait;
use bamboo_core::config::AlertsConfig;
use bamboo_core::error::Result;
use bamboo_core::model::{format_micros, AuditEvent};
use bamboo_storage::audit_inbox::AuditInbox;
use bamboo_storage::users::{UserChange, UserRecord};
use serde_json::json;
use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Actor of alerts.
pub const SYSTEM: &str = "system";
/// Actor of refused sign-ins.
pub const ANONYMOUS: &str = "anonymous";
/// How long a webhook POST may take.
pub const WEBHOOK_TIMEOUT: Duration = Duration::from_secs(5);
/// Accounts and addresses whose recent failures are remembered; past this
/// the oldest knowledge is dropped.
const MAX_KEYS: usize = 10_000;

/// Recent failures of one account or address.
#[derive(Default)]
struct Window {
    failures: VecDeque<Instant>,
    alerted: Option<Instant>,
}

/// Records security events and raises alerts. Shared by every request.
pub struct Auditor {
    inbox: Option<AuditInbox>,
    alerts: AlertsConfig,
    http: Option<reqwest::Client>,
    windows: Mutex<HashMap<String, Window>>,
    /// Background recordings and posts not yet finished (see [`Auditor::settled`]).
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl std::fmt::Debug for Auditor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Auditor")
            .field("inbox", &self.inbox.is_some())
            .field("webhook", &!self.alerts.webhook_url.trim().is_empty())
            .finish_non_exhaustive()
    }
}

impl Auditor {
    /// An auditor raising alerts per `alerts`, recording events in `inbox`
    /// (none: alerts are only logged and posted).
    pub fn new(alerts: &AlertsConfig, inbox: Option<AuditInbox>) -> Self {
        let http = (!alerts.webhook_url.trim().is_empty())
            .then(|| {
                reqwest::Client::builder()
                    .timeout(WEBHOOK_TIMEOUT)
                    .redirect(reqwest::redirect::Policy::none())
                    .build()
                    .map_err(|e| tracing::warn!("alert webhook disabled: {e}"))
                    .ok()
            })
            .flatten();
        Auditor {
            inbox,
            alerts: alerts.clone(),
            http,
            windows: Mutex::new(HashMap::new()),
            tasks: Mutex::new(Vec::new()),
        }
    }

    /// The alert settings.
    pub fn alerts(&self) -> &AlertsConfig {
        &self.alerts
    }

    /// The same settings, recording events in `inbox`.
    pub fn with_inbox(&self, inbox: AuditInbox) -> Self {
        Auditor::new(&self.alerts, Some(inbox))
    }

    fn spawn<F>(&self, f: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let h = rt.spawn(f);
        if let Ok(mut t) = self.tasks.lock() {
            t.retain(|h| !h.is_finished());
            t.push(h);
        }
    }

    /// Wait until every event recorded and alert posted so far is done
    /// (tests, and before a process exits).
    pub async fn settled(&self) {
        loop {
            let pending: Vec<_> = match self.tasks.lock() {
                Ok(mut t) => t.drain(..).collect(),
                Err(_) => return,
            };
            if pending.is_empty() {
                return;
            }
            for h in pending {
                let _ = h.await;
            }
        }
    }

    /// Record `event` in the background; a failure is logged, never
    /// returned.
    pub fn record(&self, event: AuditEvent) {
        let Some(inbox) = self.inbox.clone() else {
            return;
        };
        self.spawn(async move { inbox.record_or_warn(&event).await });
    }

    /// A successful sign-in by `username` (`how`: console, oauth, ...).
    pub fn sign_in(&self, username: &str, how: &str, peer: Option<IpAddr>) {
        self.record(
            AuditEvent::new(username, "sign_in")
                .subject(username)
                .detail(with_peer(format!("signed in ({how})"), peer)),
        );
    }

    /// A refused sign-in. `attempted`: the username typed (never the
    /// password), or what identifies the credential tried.
    pub fn sign_in_failed(&self, attempted: &str, how: &str, peer: Option<IpAddr>) {
        self.sign_in_failed_at(attempted, how, peer, Instant::now());
    }

    /// [`Auditor::sign_in_failed`] at a given time (tests).
    pub fn sign_in_failed_at(
        &self,
        attempted: &str,
        how: &str,
        peer: Option<IpAddr>,
        now: Instant,
    ) {
        // Nobody is signed in: the name typed is only the subject, so a
        // caller cannot file entries under someone else (or as `system`).
        self.record(
            AuditEvent::new(ANONYMOUS, "sign_in_failed")
                .subject(attempted)
                .detail(with_peer(format!("sign-in refused ({how})"), peer)),
        );
        if self.alerts.failed_sign_ins == 0 {
            return;
        }
        let mut keys = Vec::with_capacity(2);
        if !attempted.is_empty() {
            keys.push((
                format!("account:{attempted}"),
                attempted.to_string(),
                "account",
            ));
        }
        if let Some(ip) = peer {
            keys.push((format!("address:{ip}"), ip.to_string(), "address"));
        }
        for (key, subject, kind) in keys {
            if let Some(n) = self.count_failure(&key, now) {
                self.alert(
                    "failed_sign_ins",
                    &subject,
                    format!(
                        "{n} failed sign-ins for {kind} `{subject}` within {} minutes",
                        self.alerts.window_minutes
                    ),
                );
            }
        }
    }

    /// Count a failure for `key`; `Some(count)` when it should alert now.
    fn count_failure(&self, key: &str, now: Instant) -> Option<usize> {
        let window = Duration::from_secs(u64::from(self.alerts.window_minutes.max(1)) * 60);
        let threshold = usize::try_from(self.alerts.failed_sign_ins).unwrap_or(usize::MAX);
        let mut map = self.windows.lock().ok()?;
        if map.len() >= MAX_KEYS && !map.contains_key(key) {
            map.retain(|_, w| {
                w.failures
                    .back()
                    .is_some_and(|t| now.saturating_duration_since(*t) < window)
            });
            if map.len() >= MAX_KEYS {
                // Forget a tenth, not everything: those with the fewest
                // recent failures, the least recent first, so a spray of
                // one-off names does not wipe the count of a real target.
                let mut by_age: Vec<(usize, Option<Instant>, String)> = map
                    .iter()
                    .map(|(k, w)| (w.failures.len(), w.failures.back().copied(), k.clone()))
                    .collect();
                by_age.sort();
                for (_, _, k) in by_age.into_iter().take(MAX_KEYS / 10) {
                    map.remove(&k);
                }
            }
        }
        let w = map.entry(key.to_string()).or_default();
        w.failures.push_back(now);
        while w
            .failures
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) >= window)
        {
            w.failures.pop_front();
        }
        let quiet = w
            .alerted
            .is_none_or(|t| now.saturating_duration_since(t) >= window);
        if w.failures.len() >= threshold && quiet {
            w.alerted = Some(now);
            return Some(w.failures.len());
        }
        None
    }

    /// An account locked by the attempt that used its last try.
    pub fn lockout(&self, username: &str, peer: Option<IpAddr>) {
        let detail = with_peer(
            format!("account `{username}` locked after repeated wrong passwords"),
            peer,
        );
        self.record(
            AuditEvent::new(SYSTEM, "lockout")
                .subject(username)
                .detail(detail.clone()),
        );
        self.alert("lockout", username, detail);
    }

    /// A statement by `actor` finished; alert on a bulk delete.
    pub fn statement(&self, actor: &str, nodes_deleted: u64) {
        let limit = self.alerts.bulk_delete;
        if limit > 0 && nodes_deleted >= limit {
            self.alert(
                "bulk_delete",
                actor,
                format!(
                    "`{actor}` deleted {nodes_deleted} nodes in one statement (alert at {limit})"
                ),
            );
        }
    }

    /// `actor` read restricted memories by id: one `restricted_view` event
    /// per memory (subject: its id), recorded in the background.
    pub fn restricted_views(&self, actor: &str, ids: &[String]) {
        for id in ids {
            self.record(
                AuditEvent::new(actor, "restricted_view")
                    .subject(id.as_str())
                    .detail("read a restricted memory"),
            );
        }
    }

    /// Raise an alert: log it, record it, post it.
    pub fn alert(&self, kind: &str, subject: &str, detail: String) {
        tracing::warn!(alert = kind, subject, "{detail}");
        let ev = AuditEvent::new(SYSTEM, "alert")
            .subject(subject)
            .detail(format!("{kind}: {detail}"));
        if let Some(http) = &self.http {
            let body = json!({
                "source": "bamboo",
                "alert": kind,
                "subject": subject,
                "detail": detail,
                "at": format_micros(ev.at),
            });
            let (http, url) = (http.clone(), self.alerts.webhook_url.trim().to_string());
            let kind = kind.to_string();
            self.spawn(async move {
                match http.post(&url).json(&body).send().await {
                    Ok(r) if r.status().is_success() => {}
                    Ok(r) => tracing::warn!(alert = %kind, "alert webhook answered {}", r.status()),
                    // The URL may carry a secret: never log it.
                    Err(e) => {
                        tracing::warn!(alert = %kind, "alert webhook failed: {}", e.without_url())
                    }
                }
            });
        }
        self.record(ev);
    }
}

/// What a change to a person does, in words, for the audit trail: the
/// fields it changes, with their old and new values (`before`: the record
/// before the change, if it was read).
pub fn describe_change(before: Option<&UserRecord>, ch: &UserChange) -> String {
    let mut parts = Vec::new();
    let list = |t: &[String]| {
        if t.is_empty() {
            "none".to_string()
        } else {
            t.join(", ")
        }
    };
    if let Some(r) = ch.role {
        match before {
            Some(b) if b.role == r => {}
            Some(b) => parts.push(format!("role {} -> {r}", b.role)),
            None => parts.push(format!("role -> {r}")),
        }
    }
    if let Some(t) = &ch.teams {
        match before {
            Some(b) if b.teams == *t => {}
            Some(b) => parts.push(format!("teams [{}] -> [{}]", list(&b.teams), list(t))),
            None => parts.push(format!("teams -> [{}]", list(t))),
        }
    }
    if let Some(c) = ch.company {
        if before.is_none_or(|b| b.company != c) {
            parts.push(format!("company scope {}", if c { "on" } else { "off" }));
        }
    }
    if let Some(d) = ch.disabled {
        if before.is_none_or(|b| b.disabled != d) {
            parts.push(if d { "disabled" } else { "enabled" }.to_string());
        }
    }
    if let Some(n) = &ch.display_name {
        if before.is_none_or(|b| b.display_name != *n) {
            parts.push("display name changed".to_string());
        }
    }
    if parts.is_empty() {
        "no change".into()
    } else {
        parts.join("; ")
    }
}

fn with_peer(text: String, peer: Option<IpAddr>) -> String {
    match peer {
        Some(ip) => format!("{text} from {ip}"),
        None => text,
    }
}

/// A [`QueryService`] that tells the [`Auditor`] about each statement's
/// effect (bulk deletes, reads of restricted memories), whichever front
/// end ran it.
pub struct Watched {
    inner: Arc<dyn QueryService>,
    auditor: Arc<Auditor>,
}

impl Watched {
    pub fn new(inner: Arc<dyn QueryService>, auditor: Arc<Auditor>) -> Self {
        Watched { inner, auditor }
    }
}

#[async_trait]
impl QueryService for Watched {
    async fn execute(&self, caller: &Caller, call: CypherCall) -> Result<GatewayResponse> {
        let r = self.inner.execute(caller, call).await;
        if let Ok(resp) = &r {
            self.auditor
                .statement(&caller.scope.principal, resp.stats.nodes_deleted);
            self.auditor
                .restricted_views(&caller.scope.principal, &resp.restricted);
        }
        r
    }

    async fn health(&self) -> HealthInfo {
        self.inner.health().await
    }
}

/// Which entries an export holds (`GET /v1/admin/audit/export`,
/// `bamboo audit export`).
#[derive(Clone, Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExportQuery {
    /// Only entries at or after this time (RFC 3339).
    #[serde(default)]
    pub since: Option<String>,
    /// Only entries before this time (RFC 3339).
    #[serde(default)]
    pub until: Option<String>,
    /// Only entries by this principal.
    #[serde(default)]
    pub actor: Option<String>,
    /// Only entries with this action.
    #[serde(default)]
    pub action: Option<String>,
    /// The partition whose trail to export (default: the first, which also
    /// holds the security events).
    #[serde(default)]
    pub partition: Option<String>,
}

/// Entries read per call while exporting. A commit has at most 256
/// entries (a batch of security events), so a full page always ends with
/// at least one whole commit.
pub const EXPORT_PAGE: usize = 1000;

/// Refuse callers who are neither administrators nor auditors.
pub fn require_auditor(caller: &Caller) -> Result<()> {
    if caller.scope.admin || caller.scope.auditor {
        Ok(())
    } else {
        Err(bamboo_core::error::BambooError::Forbidden(
            "the audit trail export is for administrators and auditors".into(),
        ))
    }
}

/// The next page of an export: entries after commit `after_seq`, oldest
/// first, as JSON objects (the columns of `memory.audit`), and the commit
/// to continue after (`None`: the export is complete).
pub async fn export_page(
    svc: &dyn QueryService,
    caller: &Caller,
    partition: &str,
    q: &ExportQuery,
    after_seq: u64,
) -> Result<(Vec<serde_json::Map<String, serde_json::Value>>, Option<u64>)> {
    use bamboo_core::model::Value;
    let mut o = std::collections::BTreeMap::new();
    let text = |v: &Option<String>| v.as_ref().filter(|s| !s.trim().is_empty()).cloned();
    for (k, v) in [
        ("since", text(&q.since)),
        ("until", text(&q.until)),
        ("actor", text(&q.actor)),
        ("action", text(&q.action)),
    ] {
        if let Some(v) = v {
            o.insert(k.to_string(), Value::String(v));
        }
    }
    o.insert(
        "after_seq".into(),
        Value::Int(i64::try_from(after_seq).unwrap_or(i64::MAX)),
    );
    o.insert(
        "limit".into(),
        Value::Int(i64::try_from(EXPORT_PAGE).unwrap_or(i64::MAX)),
    );
    let r = svc
        .execute(
            caller,
            CypherCall {
                query: "CALL memory.audit($o)".into(),
                params: [("o".to_string(), Value::Map(o))].into_iter().collect(),
                partitions: vec![partition.to_string()],
                ..CypherCall::default()
            },
        )
        .await?;
    let mut rows: Vec<serde_json::Map<String, serde_json::Value>> = r
        .rows
        .into_iter()
        .map(|row| r.columns.iter().cloned().zip(row).collect())
        .collect();
    let seq =
        |m: &serde_json::Map<String, serde_json::Value>| m.get("seq").and_then(|v| v.as_u64());
    if rows.len() < EXPORT_PAGE {
        return Ok((rows, None));
    }
    // A full page may end inside a commit: leave that commit for the next.
    let last = rows.last().and_then(seq);
    let whole: Vec<_> = rows.iter().map(seq).collect();
    if let Some(cut) = whole.iter().position(|s| *s == last) {
        if cut > 0 {
            rows.truncate(cut);
        }
    }
    let next = rows.last().and_then(seq);
    Ok((rows, next))
}

#[cfg(test)]
mod tests {
    use super::*;
    use slatedb::object_store::memory::InMemory;

    fn cfg(n: u32) -> AlertsConfig {
        AlertsConfig {
            failed_sign_ins: n,
            window_minutes: 1,
            ..AlertsConfig::default()
        }
    }

    async fn events(inbox: &AuditInbox) -> Vec<AuditEvent> {
        inbox
            .pending(1000)
            .await
            .unwrap()
            .into_iter()
            .filter_map(|i| i.event)
            .collect()
    }

    #[tokio::test]
    async fn failed_sign_ins_alert_once_per_window_per_key() {
        let inbox = AuditInbox::new(Arc::new(InMemory::new()));
        let a = Auditor::new(&cfg(3), Some(inbox.clone()));
        let ip: IpAddr = "10.0.0.7".parse().unwrap();
        let t0 = Instant::now();
        for i in 0..2 {
            a.sign_in_failed_at("ana", "console", Some(ip), t0 + Duration::from_secs(i));
        }
        a.settled().await;
        assert!(events(&inbox)
            .await
            .iter()
            .all(|e| e.action == "sign_in_failed"));
        // The third failure alerts for the account and for the address…
        a.sign_in_failed_at("ana", "console", Some(ip), t0 + Duration::from_secs(2));
        // …and further failures in the same window do not.
        for i in 3..8 {
            a.sign_in_failed_at("ana", "console", Some(ip), t0 + Duration::from_secs(i));
        }
        a.settled().await;
        let alerts: Vec<_> = events(&inbox)
            .await
            .into_iter()
            .filter(|e| e.action == "alert")
            .collect();
        assert_eq!(alerts.len(), 2, "{alerts:?}");
        assert!(alerts.iter().all(|e| e.actor == SYSTEM));
        let subjects: Vec<_> = alerts.iter().filter_map(|e| e.subject.clone()).collect();
        assert!(subjects.contains(&"ana".to_string()) && subjects.contains(&ip.to_string()));
        assert!(alerts.iter().any(|e| e
            .detail
            .as_deref()
            .unwrap()
            .contains("3 failed sign-ins for account `ana`")));
        let failed = events(&inbox)
            .await
            .into_iter()
            .filter(|e| e.action == "sign_in_failed")
            .collect::<Vec<_>>();
        assert_eq!(failed.len(), 8);
        assert_eq!(failed[0].subject.as_deref(), Some("ana"));
        assert_eq!(
            failed[0].actor, ANONYMOUS,
            "the typed name is not the actor"
        );
        assert!(failed[0].detail.as_deref().unwrap().contains("10.0.0.7"));
        // A later window alerts again; a different address is counted alone.
        let later = t0 + Duration::from_secs(200);
        for i in 0..3 {
            a.sign_in_failed_at("ana", "console", None, later + Duration::from_secs(i));
        }
        a.sign_in_failed_at("ben", "console", Some("10.0.0.8".parse().unwrap()), later);
        a.settled().await;
        let n = events(&inbox)
            .await
            .iter()
            .filter(|e| e.action == "alert")
            .count();
        assert_eq!(n, 3);
    }

    #[test]
    fn changes_are_described() {
        use bamboo_core::model::Role;
        let before = UserRecord {
            username: "ana".into(),
            display_name: "Ana".into(),
            role: Role::Member,
            teams: vec!["sre".into()],
            company: false,
            disabled: false,
            password_hash: String::new(),
            created_at: String::new(),
            updated_at: String::new(),
            failed_logins: 0,
            locked_until: None,
        };
        let ch = UserChange {
            role: Some(Role::Admin),
            teams: Some(vec![]),
            company: Some(true),
            disabled: Some(true),
            display_name: Some("A".into()),
        };
        let d = describe_change(Some(&before), &ch);
        assert_eq!(
            d,
            "role member -> admin; teams [sre] -> [none]; company scope on; disabled; display name changed"
        );
        let same = UserChange {
            role: Some(Role::Member),
            disabled: Some(false),
            ..UserChange::default()
        };
        assert_eq!(describe_change(Some(&before), &same), "no change");
        let enable = UserChange {
            disabled: Some(false),
            teams: Some(vec!["a".into(), "b".into()]),
            ..UserChange::default()
        };
        assert_eq!(describe_change(None, &enable), "teams -> [a, b]; enabled");
    }

    #[test]
    fn a_spray_of_names_does_not_reset_recent_counters() {
        let a = Auditor::new(&cfg(3), None);
        let t0 = Instant::now();
        a.count_failure("account:ana", t0);
        a.count_failure("account:ana", t0 + Duration::from_millis(1));
        for i in 0..MAX_KEYS {
            a.count_failure(&format!("account:x{i}"), t0 + Duration::from_millis(2));
        }
        // The oldest names were dropped; ana's count was not.
        let map = a.windows.lock().unwrap();
        assert!(map.len() < MAX_KEYS);
        assert_eq!(map.get("account:ana").map(|w| w.failures.len()), Some(2));
        drop(map);
        assert_eq!(
            a.count_failure("account:ana", t0 + Duration::from_millis(3)),
            Some(3)
        );
    }

    #[tokio::test]
    async fn lockouts_and_bulk_deletes_alert() {
        let inbox = AuditInbox::new(Arc::new(InMemory::new()));
        let a = Auditor::new(
            &AlertsConfig {
                bulk_delete: 5,
                ..cfg(0)
            },
            Some(inbox.clone()),
        );
        a.lockout("ana", None);
        a.statement("bo", 4);
        a.statement("bo", 5);
        // Failed sign-ins never alert with the threshold at 0.
        for _ in 0..20 {
            a.sign_in_failed("", "oauth", None);
        }
        a.sign_in_failed("system", "console", None);
        a.settled().await;
        let ev = events(&inbox).await;
        let lock = ev.iter().find(|e| e.action == "lockout").unwrap();
        assert_eq!(
            (lock.actor.as_str(), lock.subject.as_deref()),
            (SYSTEM, Some("ana"))
        );
        let alerts: Vec<_> = ev.iter().filter(|e| e.action == "alert").collect();
        assert_eq!(alerts.len(), 2, "{alerts:?}");
        assert!(alerts.iter().any(|e| e.subject.as_deref() == Some("bo")
            && e.detail
                .as_deref()
                .unwrap()
                .starts_with("bulk_delete: `bo` deleted 5 nodes")));
        assert!(ev
            .iter()
            .filter(|e| e.action == "sign_in_failed")
            .all(|e| e.actor == "anonymous"));
        // Without an inbox nothing is stored and nothing fails.
        let quiet = Auditor::new(&cfg(1), None);
        quiet.sign_in_failed("x", "console", None);
        quiet.settled().await;
    }

    #[tokio::test]
    async fn alerts_are_posted_to_the_webhook() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/hook?k=1", l.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut s, _) = l.accept().await.unwrap();
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            loop {
                let n = s.read(&mut chunk).await.unwrap();
                buf.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&buf).to_string();
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let len = head
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap())
                        })
                        .unwrap_or(0);
                    if body.len() >= len {
                        s.write_all(b"HTTP/1.1 204 No Content\r\nconnection: close\r\n\r\n")
                            .await
                            .unwrap();
                        return (head.to_string(), body.to_string());
                    }
                }
                if n == 0 {
                    panic!("connection closed early");
                }
            }
        });
        let a = Auditor::new(
            &AlertsConfig {
                webhook_url: url,
                ..cfg(1)
            },
            None,
        );
        a.lockout("ana", Some("10.1.2.3".parse().unwrap()));
        let (head, body) = tokio::time::timeout(Duration::from_secs(10), server)
            .await
            .unwrap()
            .unwrap();
        a.settled().await;
        assert!(head.starts_with("POST /hook?k=1 "), "{head}");
        let j: serde_json::Value = serde_json::from_str(&body).unwrap();
        assert_eq!(j["alert"], "lockout");
        assert_eq!(j["subject"], "ana");
        assert!(j["detail"].as_str().unwrap().contains("10.1.2.3"));
        assert_eq!(j["source"], "bamboo");
        // A webhook that cannot be reached is logged, not an error.
        let down = Auditor::new(
            &AlertsConfig {
                webhook_url: "http://127.0.0.1:9/x".into(),
                ..cfg(1)
            },
            None,
        );
        down.alert("test", "x", "y".into());
        down.settled().await;
    }
}
