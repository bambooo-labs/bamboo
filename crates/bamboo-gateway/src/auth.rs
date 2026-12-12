// SPDX-License-Identifier: Elastic-2.0
//! Bearer-token authentication → principal + allowed scopes.
//!
//! Two kinds of token are accepted:
//!
//! * static entries in `[[gateway.tokens]]` (compared in constant time);
//! * tokens issued with `bamboo token create`, stored hashed in the bucket's
//!   `_catalog/tokens/` (see [`bamboo_storage::tokens`]). Every gateway that
//!   shares the bucket accepts them; lookups are cached for
//!   [`ISSUED_TOKEN_TTL`], so a revocation takes effect within that time.
//!
//! * console sessions (`bms_…`) made by a password sign-in
//!   (`POST /v1/auth/login`, see [`crate::users`]): they act as the person,
//!   with the scopes of their current role, until they expire or sign out.
//!
//! A person's agent tokens (`owner`, or a principal that is a person's
//! username) stop working while that person is disabled, and never carry
//! wider scopes than the person has now: their role's limits and teams are
//! applied on every lookup. The same holds for `[[gateway.tokens]]` and
//! `[[gateway.cert_principals]]` entries whose principal is a person.
//!
//! When `allow_anonymous` is set (local development), requests without a
//! token act as `anonymous_principal`.
//!
//! mTLS client-certificate principals are a Phase 2 item; Phase 1 relies on
//! bearer tokens over a trusted network or a TLS-terminating proxy.

use crate::service::Caller;
use bamboo_core::config::{GatewayConfig, TokenConfig};
use bamboo_core::error::{BambooError, Result};
use bamboo_core::ScopeSet;
use bamboo_storage::tokens::{parse_token, TokenRecord, TokenStore};
use bamboo_storage::users::{parse_session, SessionRecord, SessionStore, UserRecord, UserStore};
use slatedb::object_store::ObjectStore;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long a fetched token record is trusted before it is re-read.
pub const ISSUED_TOKEN_TTL: Duration = Duration::from_secs(30);
/// How long "no such token" is remembered (limits lookups for bad tokens).
const NEGATIVE_TTL: Duration = Duration::from_secs(5);
/// The cache is cleared when it grows past this many ids.
const CACHE_CAP: usize = 10_000;
/// Failed issued-token lookups allowed per address at once…
const FAILURE_BURST: u32 = 20;
/// …and how fast that budget refills.
const FAILURE_REFILL: Duration = Duration::from_secs(3);

/// Validates bearer tokens.
#[derive(Clone, Debug)]
pub struct Authenticator {
    tokens: Vec<TokenConfig>,
    anonymous: Option<Caller>,
    issued: Option<Arc<IssuedTokens>>,
    /// Allowed non-loopback browser origins (`scheme://host[:port]`, lowercase).
    origins: Vec<String>,
    /// `[[gateway.team_quotas]]`.
    quotas: Option<Arc<crate::limit::TeamQuotas>>,
    /// `[[gateway.cert_principals]]` by certificate common name (mTLS).
    certs: HashMap<String, Caller>,
    /// How long a console session lasts (`gateway.session_hours`).
    session_ttl: Duration,
    /// Password sign-ins per address (each costs an Argon2 verification).
    logins: Arc<crate::limit::Limiter>,
    /// Security events and alerts (`[gateway.alerts]`).
    audit: Arc<crate::audit::Auditor>,
}

/// Password sign-ins allowed per address at once…
const LOGIN_BURST: u32 = 10;
/// …and how fast that budget refills.
const LOGIN_REFILL: Duration = Duration::from_secs(2);

/// `scheme://host[:port]` of a URL, lowercased, without a trailing slash or path.
pub fn origin_of(url: &str) -> Option<String> {
    let u = url.trim().to_ascii_lowercase();
    let (scheme, rest) = u.split_once("://")?;
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    (!host.is_empty() && !scheme.is_empty()).then(|| format!("{scheme}://{host}"))
}

/// Is the host of an origin loopback (`localhost`, `127.x`, `[::1]`)?
fn loopback_origin(origin: &str) -> bool {
    let Some((_, hostport)) = origin.split_once("://") else {
        return false;
    };
    let host = if let Some(rest) = hostport.strip_prefix('[') {
        rest.split(']').next().unwrap_or("")
    } else {
        hostport.rsplit_once(':').map_or(hostport, |(h, _)| h)
    };
    host == "localhost"
        || host.ends_with(".localhost")
        || host == "::1"
        || host
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Records read from the bucket, kept for `ttl` ("no such record" for at
/// most [`NEGATIVE_TTL`], so a person added later is found quickly).
struct Cached<T> {
    ttl: Duration,
    map: tokio::sync::Mutex<HashMap<String, (Option<T>, Instant)>>,
    /// Bumped by every `forget`: a load that started before it does not
    /// put its (possibly stale) result in the cache.
    generation: std::sync::atomic::AtomicU64,
}

impl<T: Clone> Cached<T> {
    fn new(ttl: Duration) -> Self {
        Cached {
            ttl,
            map: tokio::sync::Mutex::new(HashMap::new()),
            generation: std::sync::atomic::AtomicU64::new(0),
        }
    }

    fn fresh(&self, v: &Option<T>, at: Instant) -> bool {
        let ttl = if v.is_some() {
            self.ttl
        } else {
            self.ttl.min(NEGATIVE_TTL)
        };
        at.elapsed() < ttl
    }

    /// The cached value, if it is still fresh (`Some(None)`: cached as missing).
    async fn peek(&self, key: &str) -> Option<Option<T>> {
        let m = self.map.lock().await;
        m.get(key)
            .and_then(|(v, at)| self.fresh(v, *at).then(|| v.clone()))
    }

    /// The value for `key`, from the cache or else from `load`. The flag
    /// says whether `load` ran (the bucket was read).
    async fn get<F, Fut>(&self, key: &str, load: F) -> Result<(Option<T>, bool)>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<Option<T>>>,
    {
        if let Some(v) = self.peek(key).await {
            return Ok((v, false));
        }
        let gen = self.generation.load(std::sync::atomic::Ordering::SeqCst);
        let v = load().await?;
        let mut m = self.map.lock().await;
        if self.generation.load(std::sync::atomic::Ordering::SeqCst) == gen {
            if m.len() >= CACHE_CAP {
                m.clear();
            }
            m.insert(key.to_string(), (v.clone(), Instant::now()));
        }
        Ok((v, true))
    }

    async fn forget(&self, key: &str) {
        let mut m = self.map.lock().await;
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        m.remove(key);
    }
}

/// Issued tokens, people and console sessions, read from the bucket with
/// a short cache.
pub struct IssuedTokens {
    store: TokenStore,
    ttl: Duration,
    cache: tokio::sync::Mutex<HashMap<String, (Option<TokenRecord>, Instant)>>,
    /// Unknown or wrong tokens per address: each costs a bucket read.
    failures: crate::limit::Limiter,
    users: UserStore,
    sessions: SessionStore,
    user_cache: Cached<UserRecord>,
    session_cache: Cached<SessionRecord>,
}

impl std::fmt::Debug for IssuedTokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IssuedTokens")
            .field("ttl", &self.ttl)
            .finish()
    }
}

impl IssuedTokens {
    pub fn new(store: Arc<dyn ObjectStore>, ttl: Duration) -> Self {
        IssuedTokens {
            store: TokenStore::new(store.clone()),
            ttl,
            cache: tokio::sync::Mutex::new(HashMap::new()),
            failures: crate::limit::Limiter::new(FAILURE_BURST, FAILURE_REFILL),
            users: UserStore::new(store.clone()),
            sessions: SessionStore::new(store),
            user_cache: Cached::new(ttl),
            session_cache: Cached::new(ttl),
        }
    }

    /// The person called `name` (cached).
    async fn user(&self, name: &str) -> Result<Option<UserRecord>> {
        self.user_cache
            .get(name, || async {
                self.users
                    .get(name)
                    .await
                    .map_err(|e| BambooError::Unavailable(format!("cannot read user records: {e}")))
            })
            .await
            .map(|(u, _)| u)
    }

    /// The session and person behind a session token, if it is active and
    /// the person is enabled. Only lookups that read the bucket and find
    /// nothing count against the address, and the limit is checked only
    /// before such a read: a session already in the cache is always
    /// answered, so one stale cookie behind a shared address does not
    /// lock out everyone else there.
    async fn session(
        &self,
        token: &str,
        peer: Option<IpAddr>,
    ) -> Result<Option<(SessionRecord, UserRecord)>> {
        let Some((id, _)) = parse_session(token) else {
            return Ok(None);
        };
        let (rec, read) = match self.session_cache.peek(id).await {
            Some(r) => (r, false),
            None => {
                if let Some(ip) = peer {
                    if !self.failures.allows(ip) {
                        return Err(BambooError::RateLimited(
                            "too many unknown sessions from this address; try again shortly".into(),
                        ));
                    }
                }
                self.session_cache
                    .get(id, || async {
                        self.sessions.get(id).await.map_err(|e| {
                            BambooError::Unavailable(format!("cannot read sessions: {e}"))
                        })
                    })
                    .await?
            }
        };
        let rec = rec.filter(|r| SessionStore::matches(r, token, bamboo_core::model::now_micros()));
        let found = match rec {
            Some(r) => self
                .user(&r.username)
                .await?
                .filter(|u| !u.disabled)
                .map(|u| (r, u)),
            None => None,
        };
        if let (None, true, Some(ip)) = (&found, read, peer) {
            self.failures.charge(ip);
        }
        Ok(found)
    }

    /// The caller for an issued token, limited by the person it belongs to.
    async fn token_caller(&self, r: &TokenRecord) -> Result<Caller> {
        let person = r.owner.as_deref().unwrap_or(&r.principal);
        self.limited_by_person(caller_of_record(r), person, r.owner.is_some())
            .await
    }

    /// Narrow `c` to what `person` may do now, if there is such a person:
    /// refused while they are disabled, never wider than their role and
    /// teams. `owned`: the credential was made by that person, so it stops
    /// working if they are deleted.
    async fn limited_by_person(&self, mut c: Caller, person: &str, owned: bool) -> Result<Caller> {
        match self.user(person).await? {
            Some(u) if u.disabled => Err(BambooError::Unauthenticated(format!(
                "`{person}` is disabled, and so are their tokens"
            ))),
            Some(u) => {
                limit_to(&mut c.scope, &u.scope());
                Ok(c)
            }
            None if owned => Err(BambooError::Unauthenticated(format!(
                "this token belonged to `{person}`, who no longer exists"
            ))),
            None => Ok(c),
        }
    }

    fn fresh(&self, rec: &Option<TokenRecord>, at: Instant) -> bool {
        let ttl = if rec.is_some() {
            self.ttl
        } else {
            self.ttl.min(NEGATIVE_TTL)
        };
        at.elapsed() < ttl
    }

    /// The active record matching `token`, if any. An address that keeps
    /// sending unknown or wrong tokens is limited before the bucket read.
    async fn lookup(&self, token: &str, peer: Option<IpAddr>) -> Result<Option<TokenRecord>> {
        let Some((id, _)) = parse_token(token) else {
            return Ok(None);
        };
        let cached = {
            let c = self.cache.lock().await;
            c.get(id)
                .and_then(|(rec, at)| self.fresh(rec, *at).then(|| rec.clone()))
        };
        let rec = match cached {
            Some(r) => r,
            None => {
                if let Some(ip) = peer {
                    if !self.failures.allows(ip) {
                        return Err(BambooError::RateLimited(
                            "too many unknown tokens from this address; try again shortly".into(),
                        ));
                    }
                }
                let r = self.store.get(id).await.map_err(|e| {
                    BambooError::Unavailable(format!("cannot read token records: {e}"))
                })?;
                let mut c = self.cache.lock().await;
                if c.len() >= CACHE_CAP {
                    c.retain(|_, (rec, at)| self.fresh(rec, *at));
                    if c.len() >= CACHE_CAP {
                        c.clear();
                    }
                }
                c.insert(id.to_string(), (r.clone(), Instant::now()));
                r
            }
        };
        let found = rec.filter(|r| TokenStore::matches(r, token));
        if let (None, Some(ip)) = (&found, peer) {
            self.failures.charge(ip);
        }
        Ok(found)
    }
}

/// Narrow `scope` to what `person` may do now: their role's limits, their
/// teams and company scope, and admin only if they are one.
pub fn limit_to(scope: &mut ScopeSet, person: &ScopeSet) {
    scope.admin &= person.admin;
    scope.company &= person.company;
    scope.teams.retain(|t| person.teams.contains(t));
    scope.read_only |= person.read_only;
    scope.auditor |= person.auditor;
}

/// Constant-time byte comparison (length leaks, contents do not).
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Extract the token from an `Authorization: Bearer <token>` header value.
pub fn bearer(header: &str) -> Option<&str> {
    let h = header.trim();
    let (scheme, tok) = h.split_once(' ')?;
    if scheme.eq_ignore_ascii_case("bearer") && !tok.trim().is_empty() {
        Some(tok.trim())
    } else {
        None
    }
}

fn caller_of(t: &TokenConfig) -> Caller {
    let mut scope = ScopeSet::new(t.principal.clone());
    for team in &t.teams {
        scope = scope.with_team(team.clone());
    }
    scope.company = t.company;
    scope.admin = t.admin;
    Caller {
        scope,
        partitions: if t.partitions.is_empty() {
            None
        } else {
            Some(t.partitions.clone())
        },
    }
}

fn caller_of_record(r: &TokenRecord) -> Caller {
    let mut scope = ScopeSet::new(r.principal.clone());
    for team in &r.teams {
        scope = scope.with_team(team.clone());
    }
    scope.company = r.company;
    scope.admin = r.admin;
    scope.read_only = r.read_only;
    scope.auditor = r.auditor;
    Caller {
        scope,
        partitions: (!r.partitions.is_empty()).then(|| r.partitions.clone()),
    }
}

impl Authenticator {
    pub fn from_config(cfg: &GatewayConfig) -> Self {
        let anonymous = cfg.allow_anonymous.then(|| Caller {
            scope: ScopeSet {
                principal: cfg.anonymous_principal.clone(),
                teams: Default::default(),
                company: true,
                admin: cfg.anonymous_admin,
                inherited: Default::default(),
                read_only: false,
                auditor: false,
                shared: Default::default(),
            },
            partitions: None,
        });
        let mut origins: Vec<String> = cfg
            .allowed_origins
            .iter()
            .chain(std::iter::once(&cfg.public_url))
            .filter_map(|o| origin_of(o))
            .collect();
        origins.sort();
        origins.dedup();
        let certs = cfg
            .cert_principals
            .iter()
            .map(|c| {
                let t = TokenConfig {
                    token: String::new(),
                    principal: c.principal.clone(),
                    teams: c.teams.clone(),
                    company: c.company,
                    admin: c.admin,
                    partitions: c.partitions.clone(),
                };
                (c.common_name.clone(), caller_of(&t))
            })
            .collect();
        Authenticator {
            tokens: cfg.tokens.clone(),
            anonymous,
            issued: None,
            origins,
            quotas: crate::limit::TeamQuotas::new(&cfg.team_quotas).map(Arc::new),
            certs,
            session_ttl: Duration::from_secs(cfg.session_hours.clamp(1, 24 * 30) * 3600),
            logins: Arc::new(crate::limit::Limiter::new(LOGIN_BURST, LOGIN_REFILL)),
            audit: Arc::new(crate::audit::Auditor::new(&cfg.alerts, None)),
        }
    }

    /// May a browser page from `origin` call the API? Requests without an
    /// `Origin` header (every non-browser client) are always allowed.
    pub fn origin_allowed(&self, origin: Option<&str>) -> bool {
        let Some(o) = origin else {
            return true;
        };
        let Some(o) = origin_of(o) else {
            return false; // includes the opaque origin `null`
        };
        loopback_origin(&o) || self.origins.contains(&o)
    }

    /// Also accept tokens issued with `bamboo token create` in this bucket.
    pub fn with_issued_tokens(self, store: Arc<dyn ObjectStore>) -> Self {
        self.with_issued_tokens_ttl(store, ISSUED_TOKEN_TTL)
    }

    /// [`Authenticator::with_issued_tokens`] with a custom cache time (tests).
    pub fn with_issued_tokens_ttl(mut self, store: Arc<dyn ObjectStore>, ttl: Duration) -> Self {
        self.audit = Arc::new(
            self.audit
                .with_inbox(bamboo_storage::audit_inbox::AuditInbox::new(store.clone())),
        );
        self.issued = Some(Arc::new(IssuedTokens::new(store, ttl)));
        self
    }

    /// Records security events (in the bucket's audit inbox, when this
    /// authenticator reads the bucket) and raises alerts.
    pub fn audit(&self) -> &Arc<crate::audit::Auditor> {
        &self.audit
    }

    /// The bucket's issued tokens, when this authenticator accepts them.
    pub fn token_store(&self) -> Option<&TokenStore> {
        self.issued.as_ref().map(|i| &i.store)
    }

    /// The bucket's people, when this authenticator reads the bucket.
    pub fn user_store(&self) -> Option<&UserStore> {
        self.issued.as_ref().map(|i| &i.users)
    }

    /// The bucket's console sessions, when this authenticator reads the bucket.
    pub fn session_store(&self) -> Option<&SessionStore> {
        self.issued.as_ref().map(|i| &i.sessions)
    }

    /// Take one password sign-in attempt from `peer`'s budget (10 at
    /// once, then one every 2 s); `false` when it is spent.
    pub fn take_login(&self, peer: Option<IpAddr>) -> bool {
        peer.is_none_or(|ip| self.logins.take(ip))
    }

    /// How long a new console session lasts.
    pub fn session_ttl(&self) -> Duration {
        self.session_ttl
    }

    /// The active session and enabled person behind `Authorization: Bearer
    /// bms_…`, if that is what the request carries.
    pub async fn person(
        &self,
        authorization: Option<&str>,
        peer: Option<IpAddr>,
    ) -> Result<Option<(SessionRecord, UserRecord)>> {
        match (&self.issued, authorization.and_then(bearer)) {
            (Some(i), Some(tok)) if parse_session(tok).is_some() => i.session(tok, peer).await,
            _ => Ok(None),
        }
    }

    /// Drop a session from the cache so signing out applies at once here.
    pub async fn forget_session(&self, id: &str) {
        if let Some(i) = &self.issued {
            i.session_cache.forget(id).await;
        }
    }

    /// Drop a person from the cache so a change (disabled, new role)
    /// applies at once here.
    pub async fn forget_user(&self, name: &str) {
        if let Some(i) = &self.issued {
            i.user_cache.forget(name).await;
        }
    }

    /// Drop a token from the cache so a revocation applies at once here.
    pub async fn forget_token(&self, id: &str) {
        if let Some(i) = &self.issued {
            i.cache.lock().await.remove(id);
        }
    }

    /// Authenticate a request: anonymous, a `[[gateway.tokens]]` entry, or an
    /// issued token. Storage failures while checking an issued token are
    /// `Unavailable` (retryable), not `Unauthenticated`.
    pub async fn resolve(&self, authorization: Option<&str>) -> Result<Caller> {
        self.resolve_from(authorization, None).await
    }

    /// [`Authenticator::resolve`] for a request from `peer`: unknown issued
    /// tokens from one address are rate limited (`RATE_LIMITED`, HTTP 429)
    /// before they cost a bucket read.
    pub async fn resolve_from(
        &self,
        authorization: Option<&str>,
        peer: Option<IpAddr>,
    ) -> Result<Caller> {
        self.resolve_request(authorization, peer, None).await
    }

    /// [`Authenticator::resolve_from`] for a request that may have come
    /// with a verified client certificate (`cert`: its common name). A
    /// bearer token wins; without one, a certificate named in
    /// `[[gateway.cert_principals]]` acts as that principal. Then the
    /// caller's team quotas are charged (`RATE_LIMITED` when one is spent).
    pub async fn resolve_request(
        &self,
        authorization: Option<&str>,
        peer: Option<IpAddr>,
        cert: Option<&str>,
    ) -> Result<Caller> {
        let caller = match (authorization, cert.and_then(|cn| self.certs.get(cn))) {
            (None, Some(c)) => self.as_person(c.clone()).await?,
            _ => self.identify(authorization, peer).await?,
        };
        if let Some(q) = &self.quotas {
            if !caller.scope.admin {
                q.take(&caller.scope.teams).map_err(|t| {
                    BambooError::RateLimited(format!(
                        "team `{t}` has used its request quota; try again shortly"
                    ))
                })?;
            }
        }
        Ok(caller)
    }

    async fn identify(&self, authorization: Option<&str>, peer: Option<IpAddr>) -> Result<Caller> {
        let err = match self.authenticate(authorization) {
            Ok(c) if authorization.is_some() => return self.as_person(c).await,
            Ok(c) => return Ok(c),
            Err(e) => e,
        };
        let (Some(issued), Some(tok)) = (&self.issued, authorization.and_then(bearer)) else {
            return Err(err);
        };
        if parse_session(tok).is_some() {
            return match issued.session(tok, peer).await? {
                Some((_, u)) => Ok(Caller {
                    scope: u.scope(),
                    partitions: None,
                }),
                None => Err(BambooError::Unauthenticated(
                    "the session has expired or ended; sign in again".into(),
                )),
            };
        }
        if parse_token(tok).is_none() {
            return Err(err);
        }
        match issued.lookup(tok, peer).await? {
            Some(r) => issued.token_caller(&r).await,
            None => Err(BambooError::Unauthenticated(
                "unknown or revoked bearer token".into(),
            )),
        }
    }

    /// A `[[gateway.tokens]]` or `[[gateway.cert_principals]]` caller whose
    /// principal is a person (`bamboo user`) is held to that person, like
    /// their issued tokens: refused while they are disabled, never wider
    /// than their current role and teams.
    async fn as_person(&self, c: Caller) -> Result<Caller> {
        match &self.issued {
            Some(i) => {
                let person = c.scope.principal.clone();
                i.limited_by_person(c, &person, false).await
            }
            None => Ok(c),
        }
    }

    /// Authenticate against anonymous access and `[[gateway.tokens]]` only
    /// (no storage access). Servers use [`Authenticator::resolve`].
    pub fn authenticate(&self, authorization: Option<&str>) -> Result<Caller> {
        match authorization {
            None => self
                .anonymous
                .clone()
                .ok_or_else(|| BambooError::Unauthenticated("missing bearer token".into())),
            Some(h) => {
                let tok = bearer(h).ok_or_else(|| {
                    BambooError::Unauthenticated("malformed Authorization header".into())
                })?;
                let mut found = None;
                // Check every token so timing does not reveal which one matched.
                for t in &self.tokens {
                    if ct_eq(t.token.as_bytes(), tok.as_bytes()) && found.is_none() {
                        found = Some(caller_of(t));
                    }
                }
                found.ok_or_else(|| BambooError::Unauthenticated("unknown bearer token".into()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(anon: bool) -> GatewayConfig {
        GatewayConfig {
            allow_anonymous: anon,
            tokens: vec![TokenConfig {
                token: "s3cret".into(),
                principal: "ticket-agent".into(),
                teams: vec!["sre".into()],
                company: true,
                admin: false,
                partitions: vec!["part-01".into()],
            }],
            ..GatewayConfig::default()
        }
    }

    #[test]
    fn tokens_map_to_scopes() {
        let a = Authenticator::from_config(&cfg(false));
        let c = a.authenticate(Some("Bearer s3cret")).unwrap();
        assert_eq!(c.scope.principal, "ticket-agent");
        assert!(c.scope.teams.contains("sre") && c.scope.company && !c.scope.admin);
        assert!(c.may_access("part-01") && !c.may_access("part-02"));
        assert!(a.authenticate(Some("bearer s3cret")).is_ok());
        assert!(matches!(
            a.authenticate(Some("Bearer nope")),
            Err(BambooError::Unauthenticated(_))
        ));
        assert!(matches!(
            a.authenticate(Some("Basic s3cret")),
            Err(BambooError::Unauthenticated(_))
        ));
        assert!(matches!(
            a.authenticate(None),
            Err(BambooError::Unauthenticated(_))
        ));
    }

    #[tokio::test]
    async fn issued_tokens_are_accepted_and_revocation_applies() {
        use bamboo_storage::tokens::NewToken;
        let store: Arc<dyn ObjectStore> = Arc::new(slatedb::object_store::memory::InMemory::new());
        let tokens = TokenStore::new(store.clone());
        let issued = tokens
            .create(NewToken {
                name: "claude-desktop".into(),
                teams: vec!["sre".into()],
                partitions: vec!["part-01".into()],
                ..NewToken::default()
            })
            .await
            .unwrap();
        let header = format!("Bearer {}", issued.token);
        let a = Authenticator::from_config(&cfg(false))
            .with_issued_tokens_ttl(store.clone(), Duration::ZERO);
        let c = a.resolve(Some(&header)).await.unwrap();
        assert_eq!(c.scope.principal, "claude-desktop");
        assert!(c.scope.teams.contains("sre") && !c.scope.company && !c.scope.admin);
        assert_eq!(c.partitions, Some(vec!["part-01".to_string()]));
        // Static tokens still work, and are checked first.
        assert_eq!(
            a.resolve(Some("Bearer s3cret"))
                .await
                .unwrap()
                .scope
                .principal,
            "ticket-agent"
        );
        tokens.revoke("claude-desktop").await.unwrap();
        assert!(matches!(
            a.resolve(Some(&header)).await,
            Err(BambooError::Unauthenticated(_))
        ));
        // Without issued tokens enabled, the same token is unknown.
        let plain = Authenticator::from_config(&cfg(false));
        assert!(plain.resolve(Some(&header)).await.is_err());
    }

    #[tokio::test]
    async fn issued_token_lookups_are_cached() {
        use bamboo_storage::tokens::NewToken;
        let store: Arc<dyn ObjectStore> = Arc::new(slatedb::object_store::memory::InMemory::new());
        let tokens = TokenStore::new(store.clone());
        let t = tokens
            .create(NewToken {
                name: "a".into(),
                ..NewToken::default()
            })
            .await
            .unwrap();
        let header = format!("Bearer {}", t.token);
        let a = Authenticator::from_config(&cfg(false))
            .with_issued_tokens_ttl(store.clone(), Duration::from_secs(60));
        a.resolve(Some(&header)).await.unwrap();
        tokens.revoke("a").await.unwrap();
        // Still accepted from the cache until the TTL passes.
        assert!(a.resolve(Some(&header)).await.is_ok());
        // A wrong secret for a cached id is still rejected.
        let mut wrong = t.token.clone();
        let last = wrong.pop().unwrap();
        wrong.push(if last == '0' { '1' } else { '0' });
        assert!(a.resolve(Some(&format!("Bearer {wrong}"))).await.is_err());
    }

    #[tokio::test]
    async fn unknown_tokens_are_rate_limited_per_address() {
        use bamboo_storage::tokens::NewToken;
        let store: Arc<dyn ObjectStore> = Arc::new(slatedb::object_store::memory::InMemory::new());
        let good = TokenStore::new(store.clone())
            .create(NewToken {
                name: "good".into(),
                ..NewToken::default()
            })
            .await
            .unwrap();
        let a = Authenticator::from_config(&cfg(false))
            .with_issued_tokens_ttl(store.clone(), Duration::from_secs(60));
        let attacker: IpAddr = "203.0.113.9".parse().unwrap();
        let other: IpAddr = "198.51.100.4".parse().unwrap();
        // A valid token is cached and never counts as a failure.
        let good_header = format!("Bearer {}", good.token);
        a.resolve_from(Some(&good_header), Some(attacker))
            .await
            .unwrap();
        let fake = |i: usize| format!("Bearer bmb_{i:016x}_{}", "0".repeat(48));
        let mut limited = 0;
        for i in 0..(FAILURE_BURST as usize + 5) {
            match a.resolve_from(Some(&fake(i)), Some(attacker)).await {
                Err(BambooError::Unauthenticated(_)) => {}
                Err(BambooError::RateLimited(_)) => limited += 1,
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(
            limited, 5,
            "after {FAILURE_BURST} misses the bucket is not read"
        );
        assert!(matches!(
            a.resolve_from(Some(&fake(999)), Some(other)).await,
            Err(BambooError::Unauthenticated(_))
        ));
        assert!(a
            .resolve_from(Some(&good_header), Some(attacker))
            .await
            .is_ok());
        assert!(BambooError::RateLimited("x".into()).is_retryable());
    }

    #[tokio::test]
    async fn the_cache_forgets_missing_records_quickly_and_ignores_stale_loads() {
        let c: Cached<u32> = Cached::new(Duration::from_secs(60));
        // A record is kept for the ttl, "missing" only for NEGATIVE_TTL.
        assert_eq!(
            c.get("a", || async { Ok(Some(1)) }).await.unwrap(),
            (Some(1), true)
        );
        assert_eq!(
            c.get("a", || async { Ok(Some(2)) }).await.unwrap(),
            (Some(1), false)
        );
        c.get("b", || async { Ok(None) }).await.unwrap();
        assert!(c.fresh(&Some(1), Instant::now() - Duration::from_secs(30)));
        assert!(!c.fresh(&None, Instant::now() - NEGATIVE_TTL));
        // A load that was running when the key was forgotten is not cached.
        let (v, read) = c
            .get("c", || async {
                c.forget("c").await;
                Ok(Some(3))
            })
            .await
            .unwrap();
        assert_eq!((v, read), (Some(3), true));
        assert_eq!(c.peek("c").await, None);
        c.forget("a").await;
        assert_eq!(c.peek("a").await, None);
    }

    #[test]
    fn anonymous_local_dev() {
        let a = Authenticator::from_config(&cfg(true));
        let c = a.authenticate(None).unwrap();
        assert_eq!(c.scope.principal, "local");
        assert!(c.partitions.is_none());
    }

    #[test]
    fn constant_time_eq() {
        assert!(ct_eq(b"abc", b"abc"));
        assert!(!ct_eq(b"abc", b"abd"));
        assert!(!ct_eq(b"abc", b"ab"));
    }

    #[test]
    fn origins_stop_dns_rebinding() {
        let a = Authenticator::from_config(&GatewayConfig {
            public_url: "https://Memory.Example.com/".into(),
            allowed_origins: vec!["https://app.example.com".into(), "junk".into()],
            ..GatewayConfig::default()
        });
        for ok in [
            None,
            Some("http://localhost:3000"),
            Some("http://127.0.0.1:8080"),
            Some("http://[::1]:8080"),
            Some("http://app.localhost"),
            Some("https://memory.example.com"),
            Some("https://app.example.com"),
        ] {
            assert!(a.origin_allowed(ok), "{ok:?}");
        }
        for bad in [
            Some("http://rebind.attacker.example:8080"),
            Some("null"),
            Some("http://localhost.attacker.example"),
            Some("http://127.0.0.1.attacker.example"),
            Some("https://app.example.com.evil"),
        ] {
            assert!(!a.origin_allowed(bad), "{bad:?}");
        }
        assert_eq!(
            origin_of("HTTPS://X.io:8443/path?q"),
            Some("https://x.io:8443".into())
        );
        assert_eq!(origin_of("nope"), None);
    }
}
