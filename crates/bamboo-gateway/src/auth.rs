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
use slatedb::object_store::ObjectStore;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How long a fetched token record is trusted before it is re-read.
pub const ISSUED_TOKEN_TTL: Duration = Duration::from_secs(30);
/// How long "no such token" is remembered (limits lookups for bad tokens).
const NEGATIVE_TTL: Duration = Duration::from_secs(5);
/// The cache is cleared when it grows past this many ids.
const CACHE_CAP: usize = 10_000;

/// Validates bearer tokens.
#[derive(Clone, Debug)]
pub struct Authenticator {
    tokens: Vec<TokenConfig>,
    anonymous: Option<Caller>,
    issued: Option<Arc<IssuedTokens>>,
}

/// Issued tokens, read from the bucket with a short cache.
pub struct IssuedTokens {
    store: TokenStore,
    ttl: Duration,
    cache: tokio::sync::Mutex<HashMap<String, (Option<TokenRecord>, Instant)>>,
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
            store: TokenStore::new(store),
            ttl,
            cache: tokio::sync::Mutex::new(HashMap::new()),
        }
    }

    /// The active record matching `token`, if any.
    async fn lookup(&self, token: &str) -> Result<Option<TokenRecord>> {
        let Some((id, _)) = parse_token(token) else {
            return Ok(None);
        };
        let cached = {
            let c = self.cache.lock().await;
            c.get(id).and_then(|(rec, at)| {
                let ttl = if rec.is_some() {
                    self.ttl
                } else {
                    self.ttl.min(NEGATIVE_TTL)
                };
                (at.elapsed() < ttl).then(|| rec.clone())
            })
        };
        let rec = match cached {
            Some(r) => r,
            None => {
                let r = self.store.get(id).await.map_err(|e| {
                    BambooError::Unavailable(format!("cannot read token records: {e}"))
                })?;
                let mut c = self.cache.lock().await;
                if c.len() >= CACHE_CAP {
                    c.clear();
                }
                c.insert(id.to_string(), (r.clone(), Instant::now()));
                r
            }
        };
        Ok(rec.filter(|r| TokenStore::matches(r, token)))
    }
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
            },
            partitions: None,
        });
        Authenticator {
            tokens: cfg.tokens.clone(),
            anonymous,
            issued: None,
        }
    }

    /// Also accept tokens issued with `bamboo token create` in this bucket.
    pub fn with_issued_tokens(self, store: Arc<dyn ObjectStore>) -> Self {
        self.with_issued_tokens_ttl(store, ISSUED_TOKEN_TTL)
    }

    /// [`Authenticator::with_issued_tokens`] with a custom cache time (tests).
    pub fn with_issued_tokens_ttl(mut self, store: Arc<dyn ObjectStore>, ttl: Duration) -> Self {
        self.issued = Some(Arc::new(IssuedTokens::new(store, ttl)));
        self
    }

    /// Authenticate a request: anonymous, a `[[gateway.tokens]]` entry, or an
    /// issued token. Storage failures while checking an issued token are
    /// `Unavailable` (retryable), not `Unauthenticated`.
    pub async fn resolve(&self, authorization: Option<&str>) -> Result<Caller> {
        let err = match self.authenticate(authorization) {
            Ok(c) => return Ok(c),
            Err(e) => e,
        };
        let (Some(issued), Some(tok)) = (&self.issued, authorization.and_then(bearer)) else {
            return Err(err);
        };
        if parse_token(tok).is_none() {
            return Err(err);
        }
        match issued.lookup(tok).await? {
            Some(r) => Ok(caller_of_record(&r)),
            None => Err(BambooError::Unauthenticated(
                "unknown or revoked bearer token".into(),
            )),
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
}
