// SPDX-License-Identifier: Elastic-2.0
//! Security events and alerts.
//!
//! Sign-ins, sign-outs, changes to people and tokens go to the audit
//! inbox (`_catalog/audit-inbox/`), which the home partition's writer
//! folds into its audit trail. Some events also raise an alert
//! (`[gateway.alerts]`):
//!
//! * `failed_sign_ins` failed sign-ins for one account, or from one
//!   address, within `failed_sign_in_window_secs` (counted by this
//!   gateway);
//! * every account lockout;
//! * one statement deleting at least `bulk_delete` memories.
//!
//! An alert is logged at `warn`, recorded as an `alert` event, and, with a
//! `webhook_url`, POSTed there as JSON in the background (bounded by
//! `timeout_ms`; failures are logged). Alerts never carry passwords or
//! tokens.

use crate::service::{Caller, CypherCall, GatewayResponse, HealthInfo, QueryService};
use async_trait::async_trait;
use bamboo_core::config::AlertsConfig;
use bamboo_core::error::Result;
use bamboo_core::model::{format_micros, now_micros, AuditEvent};
use bamboo_storage::audit_inbox::AuditInbox;
use bamboo_storage::object_store::ObjectStore;
use serde_json::json;
use std::collections::{HashMap, VecDeque};
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Accounts and addresses whose failed sign-ins are counted at once; past
/// this, the oldest counts are dropped.
const MAX_COUNTED: usize = 10_000;

/// The actor of events that nobody signed in caused (failed sign-ins).
pub const ANONYMOUS: &str = "anonymous";
/// The actor of events the server itself raises (lockouts, alerts).
pub const SYSTEM: &str = "system";

/// Event actions written by the gateway and the command line.
pub mod action {
    pub const SIGN_IN: &str = "sign_in";
    pub const SIGN_IN_FAILED: &str = "sign_in_failed";
    pub const LOCKOUT: &str = "lockout";
    pub const SIGN_OUT: &str = "sign_out";
    pub const USER_ADDED: &str = "user_added";
    pub const USER_CHANGED: &str = "user_changed";
    pub const USER_DISABLED: &str = "user_disabled";
    pub const USER_ENABLED: &str = "user_enabled";
    pub const ROLE_CHANGED: &str = "role_changed";
    pub const PASSWORD_RESET: &str = "password_reset";
    pub const TOKEN_CREATED: &str = "token_created";
    pub const TOKEN_REVOKED: &str = "token_revoked";
    pub const ALERT: &str = "alert";
    pub const AUDIT_EXPORTED: &str = "audit_exported";

    /// Every action above.
    pub const ALL: [&str; 14] = [
        SIGN_IN,
        SIGN_IN_FAILED,
        LOCKOUT,
        SIGN_OUT,
        USER_ADDED,
        USER_CHANGED,
        USER_DISABLED,
        USER_ENABLED,
        ROLE_CHANGED,
        PASSWORD_RESET,
        TOKEN_CREATED,
        TOKEN_REVOKED,
        ALERT,
        AUDIT_EXPORTED,
    ];
}

/// Kinds of alert.
pub mod alert {
    pub const FAILED_SIGN_INS: &str = "failed_sign_ins";
    pub const LOCKOUT: &str = "lockout";
    pub const BULK_DELETE: &str = "bulk_delete";
}

/// Records security events and raises alerts.
#[derive(Debug)]
pub struct Security {
    cfg: AlertsConfig,
    inbox: Option<AuditInbox>,
    /// Recent failed sign-ins per `account:{name}` / `address:{ip}`.
    failures: Mutex<HashMap<String, VecDeque<Instant>>>,
    http: Option<reqwest::Client>,
}

impl Default for Security {
    fn default() -> Self {
        Security::new(AlertsConfig::default(), None)
    }
}

impl Security {
    /// Events go to `inbox` (none: they are only logged).
    pub fn new(cfg: AlertsConfig, inbox: Option<AuditInbox>) -> Self {
        let http = (!cfg.webhook_url.is_empty())
            .then(|| {
                reqwest::Client::builder()
                    .timeout(Duration::from_millis(cfg.timeout_ms.max(1)))
                    .redirect(reqwest::redirect::Policy::none())
                    .build()
                    .map_err(|e| tracing::warn!("alert webhook disabled: {e}"))
                    .ok()
            })
            .flatten();
        Security {
            cfg,
            inbox,
            failures: Mutex::new(HashMap::new()),
            http,
        }
    }

    /// The same settings, recording into the bucket's audit inbox.
    pub fn with_store(&self, store: Arc<dyn ObjectStore>) -> Self {
        Security::new(self.cfg.clone(), Some(AuditInbox::new(store)))
    }

    /// `[gateway.alerts]`.
    pub fn config(&self) -> &AlertsConfig {
        &self.cfg
    }

    /// Record one event. A failure to record is logged, never returned:
    /// the action it describes has already happened.
    pub async fn record(&self, ev: AuditEvent) {
        tracing::info!(
            actor = %ev.actor,
            action = %ev.action,
            subject = ev.subject.as_deref().unwrap_or(""),
            detail = ev.detail.as_deref().unwrap_or(""),
            "security event"
        );
        if let Some(i) = &self.inbox {
            i.record_or_warn(&ev).await;
        }
    }

    /// `actor` did `action` to `subject`.
    pub async fn event(&self, actor: &str, action: &str, subject: &str, detail: Option<String>) {
        let mut ev = AuditEvent::new(actor, action).subject(subject);
        if let Some(d) = detail {
            ev = ev.detail(d);
        }
        self.record(ev).await;
    }

    /// A successful sign-in by `username` (`via`: `console`, `agent
    /// sign-in page`, `company sign-in`).
    pub async fn sign_in(&self, username: &str, via: &str, peer: Option<IpAddr>) {
        self.event(username, action::SIGN_IN, username, Some(place(via, peer)))
            .await;
    }

    /// A refused sign-in. `attempted` is the username typed (never the
    /// password), or `None` when there is no username (a token). With
    /// `locked_now`, this attempt locked the account.
    pub async fn sign_in_failed(
        &self,
        attempted: Option<&str>,
        why: &str,
        locked_now: bool,
        via: &str,
        peer: Option<IpAddr>,
    ) {
        self.sign_in_failed_at(attempted, why, locked_now, via, peer, Instant::now())
            .await;
    }

    /// [`Security::sign_in_failed`] at a given time (tests).
    pub async fn sign_in_failed_at(
        &self,
        attempted: Option<&str>,
        why: &str,
        locked_now: bool,
        via: &str,
        peer: Option<IpAddr>,
        now: Instant,
    ) {
        let where_ = place(via, peer);
        let mut ev =
            AuditEvent::new(ANONYMOUS, action::SIGN_IN_FAILED).detail(format!("{where_}: {why}"));
        if let Some(a) = attempted {
            ev = ev.subject(a);
        }
        self.record(ev).await;
        if let (true, Some(a)) = (locked_now, attempted) {
            self.event(
                SYSTEM,
                action::LOCKOUT,
                a,
                Some(format!("too many wrong passwords; {where_}")),
            )
            .await;
            self.alert(
                alert::LOCKOUT,
                a,
                &format!("account locked after repeated wrong passwords; {where_}"),
            )
            .await;
        }
        let limit = self.cfg.failed_sign_ins;
        if limit == 0 {
            return;
        }
        let mut keys = Vec::new();
        if let Some(a) = attempted {
            keys.push((format!("account:{a}"), format!("account {a}")));
        }
        if let Some(ip) = peer {
            keys.push((format!("address:{ip}"), format!("address {ip}")));
        }
        let window = Duration::from_secs(self.cfg.failed_sign_in_window_secs.max(1));
        for (key, subject) in keys {
            if self.count_failure(&key, now, window) >= limit as usize {
                self.alert(
                    alert::FAILED_SIGN_INS,
                    &subject,
                    &format!(
                        "{limit} failed sign-ins within {} s",
                        self.cfg.failed_sign_in_window_secs.max(1)
                    ),
                )
                .await;
                if let Ok(mut f) = self.failures.lock() {
                    f.remove(&key);
                }
            }
        }
    }

    /// Count one failure for `key`; how many fall within `window` of `now`.
    fn count_failure(&self, key: &str, now: Instant, window: Duration) -> usize {
        let Ok(mut f) = self.failures.lock() else {
            return 0;
        };
        if f.len() >= MAX_COUNTED && !f.contains_key(key) {
            f.retain(|_, q| q.back().is_some_and(|t| now.duration_since(*t) < window));
            if f.len() >= MAX_COUNTED {
                let oldest = f
                    .iter()
                    .min_by_key(|(_, q)| q.back().copied())
                    .map(|(k, _)| k.clone());
                if let Some(k) = oldest {
                    f.remove(&k);
                }
            }
        }
        let q = f.entry(key.to_string()).or_default();
        q.push_back(now);
        while q.front().is_some_and(|t| now.duration_since(*t) >= window) {
            q.pop_front();
        }
        q.len()
    }

    /// One statement by `actor` deleted `n` memories.
    pub async fn deleted(&self, actor: &str, n: u64, partitions: &[String]) {
        let limit = self.cfg.bulk_delete;
        if limit == 0 || n < limit {
            return;
        }
        let at = if partitions.is_empty() {
            String::new()
        } else {
            format!(" in {}", partitions.join(", "))
        };
        self.alert(
            alert::BULK_DELETE,
            actor,
            &format!("one statement deleted {n} memories{at}"),
        )
        .await;
    }

    /// Raise an alert: log it, record it and send it to the webhook.
    pub async fn alert(&self, kind: &str, subject: &str, detail: &str) {
        tracing::warn!(alert = kind, subject, detail, "security alert");
        self.record(
            AuditEvent::new(SYSTEM, action::ALERT)
                .subject(subject)
                .detail(format!("{kind}: {detail}")),
        )
        .await;
        let Some(http) = self.http.clone() else {
            return;
        };
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let url = self.cfg.webhook_url.clone();
        let body = json!({
            "alert": kind,
            "subject": subject,
            "detail": detail,
            "at": format_micros(now_micros()),
        });
        rt.spawn(async move {
            match http.post(&url).json(&body).send().await {
                Ok(r) if r.status().is_success() => {}
                Ok(r) => tracing::warn!(status = %r.status(), "alert webhook refused the alert"),
                // Without the URL: it may carry a secret.
                Err(e) => tracing::warn!(
                    "could not send the alert to the webhook: {}",
                    e.without_url()
                ),
            }
        });
    }
}

/// `console from 10.0.0.1`.
fn place(via: &str, peer: Option<IpAddr>) -> String {
    match peer {
        Some(ip) => format!("{via} from {ip}"),
        None => via.to_string(),
    }
}

/// A [`QueryService`] that raises a bulk-delete alert after a statement
/// deletes many memories.
pub struct Alerting {
    inner: Arc<dyn QueryService>,
    security: Arc<Security>,
}

impl Alerting {
    pub fn new(inner: Arc<dyn QueryService>, security: Arc<Security>) -> Self {
        Alerting { inner, security }
    }
}

#[async_trait]
impl QueryService for Alerting {
    async fn execute(&self, caller: &Caller, call: CypherCall) -> Result<GatewayResponse> {
        let r = self.inner.execute(caller, call).await?;
        if r.stats.nodes_deleted > 0 {
            let parts: Vec<String> = r.partitions.iter().map(|p| p.partition.clone()).collect();
            self.security
                .deleted(&caller.scope.principal, r.stats.nodes_deleted, &parts)
                .await;
        }
        Ok(r)
    }

    async fn health(&self) -> HealthInfo {
        self.inner.health().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bamboo_storage::object_store::memory::InMemory;

    fn security(cfg: AlertsConfig) -> (Security, AuditInbox) {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let inbox = AuditInbox::new(store);
        (Security::new(cfg, Some(inbox.clone())), inbox)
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

    fn alerts(evs: &[AuditEvent]) -> Vec<String> {
        evs.iter()
            .filter(|e| e.action == action::ALERT)
            .map(|e| {
                format!(
                    "{} | {}",
                    e.subject.clone().unwrap_or_default(),
                    e.detail.clone().unwrap_or_default()
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn failed_sign_ins_alert_once_per_threshold() {
        let (s, inbox) = security(AlertsConfig {
            failed_sign_ins: 3,
            failed_sign_in_window_secs: 60,
            ..AlertsConfig::default()
        });
        let ip: IpAddr = "10.0.0.7".parse().unwrap();
        let t0 = Instant::now();
        for i in 0..2 {
            s.sign_in_failed_at(
                Some("ana"),
                "wrong password",
                false,
                "console",
                Some(ip),
                t0 + Duration::from_secs(i),
            )
            .await;
        }
        assert!(alerts(&events(&inbox).await).is_empty());
        s.sign_in_failed_at(
            Some("ana"),
            "wrong password",
            false,
            "console",
            Some(ip),
            t0 + Duration::from_secs(2),
        )
        .await;
        let evs = events(&inbox).await;
        assert_eq!(
            alerts(&evs),
            vec![
                "account ana | failed_sign_ins: 3 failed sign-ins within 60 s",
                "address 10.0.0.7 | failed_sign_ins: 3 failed sign-ins within 60 s",
            ]
        );
        let failed: Vec<_> = evs
            .iter()
            .filter(|e| e.action == action::SIGN_IN_FAILED)
            .collect();
        assert_eq!(failed.len(), 3);
        assert_eq!(failed[0].actor, ANONYMOUS);
        assert_eq!(failed[0].subject.as_deref(), Some("ana"));
        assert_eq!(
            failed[0].detail.as_deref(),
            Some("console from 10.0.0.7: wrong password")
        );
        // The count starts again after an alert…
        s.sign_in_failed_at(
            Some("ana"),
            "wrong password",
            false,
            "console",
            None,
            t0 + Duration::from_secs(3),
        )
        .await;
        assert_eq!(alerts(&events(&inbox).await).len(), 2);
        // …and failures older than the window do not count.
        let late = t0 + Duration::from_secs(1000);
        s.sign_in_failed_at(Some("ana"), "x", false, "console", None, late)
            .await;
        s.sign_in_failed_at(Some("ana"), "x", false, "console", None, late)
            .await;
        assert_eq!(alerts(&events(&inbox).await).len(), 2);
    }

    #[tokio::test]
    async fn every_lockout_is_an_event_and_an_alert() {
        let (s, inbox) = security(AlertsConfig {
            failed_sign_ins: 0,
            ..AlertsConfig::default()
        });
        s.sign_in_failed(Some("bo"), "wrong password", true, "console", None)
            .await;
        let evs = events(&inbox).await;
        let actions: Vec<&str> = evs.iter().map(|e| e.action.as_str()).collect();
        assert_eq!(actions, vec!["sign_in_failed", "lockout", "alert"]);
        assert_eq!(evs[1].subject.as_deref(), Some("bo"));
        assert_eq!(evs[1].actor, SYSTEM);
        assert!(alerts(&evs)[0].starts_with("bo | lockout: "));
    }

    #[tokio::test]
    async fn bulk_deletes_alert_at_the_threshold() {
        let (s, inbox) = security(AlertsConfig {
            bulk_delete: 5,
            ..AlertsConfig::default()
        });
        s.deleted("ana", 4, &[]).await;
        assert!(events(&inbox).await.is_empty());
        s.deleted("ana", 5, &["home".into()]).await;
        assert_eq!(
            alerts(&events(&inbox).await),
            vec!["ana | bulk_delete: one statement deleted 5 memories in home"]
        );
        let (off, inbox) = security(AlertsConfig {
            bulk_delete: 0,
            ..AlertsConfig::default()
        });
        off.deleted("ana", 1_000_000, &[]).await;
        assert!(events(&inbox).await.is_empty());
    }

    #[test]
    fn counts_stay_bounded() {
        let s = Security::default();
        let now = Instant::now();
        let w = Duration::from_secs(60);
        for i in 0..(MAX_COUNTED + 5) {
            s.count_failure(&format!("address:{i}"), now, w);
        }
        assert!(s.failures.lock().unwrap().len() <= MAX_COUNTED);
    }

    #[tokio::test]
    async fn alerts_are_posted_to_the_webhook() {
        use axum::routing::post;
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<serde_json::Value>();
        let app = axum::Router::new().route(
            "/hook",
            post(move |axum::Json(j): axum::Json<serde_json::Value>| {
                let tx = tx.clone();
                async move {
                    let _ = tx.send(j);
                    "ok"
                }
            }),
        );
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(l, app).await });
        let s = Security::new(
            AlertsConfig {
                webhook_url: format!("http://{addr}/hook"),
                ..AlertsConfig::default()
            },
            None,
        );
        s.alert(alert::LOCKOUT, "ana", "locked").await;
        let got = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(got["alert"], "lockout");
        assert_eq!(got["subject"], "ana");
        assert_eq!(got["detail"], "locked");
        assert!(got["at"].as_str().unwrap().ends_with('Z'));
    }

    #[tokio::test]
    async fn an_unreachable_webhook_does_not_hold_up_the_caller() {
        let s = Security::new(
            AlertsConfig {
                webhook_url: "http://127.0.0.1:9/hook".into(),
                timeout_ms: 200,
                ..AlertsConfig::default()
            },
            None,
        );
        let t = Instant::now();
        s.alert(alert::BULK_DELETE, "ana", "x").await;
        assert!(t.elapsed() < Duration::from_secs(1));
    }
}
