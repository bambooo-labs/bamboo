// SPDX-License-Identifier: Elastic-2.0
//! Bearer-token authentication → principal + allowed scopes.
//!
//! Tokens are static entries in `[[gateway.tokens]]`. Comparison is constant
//! time per candidate. When `allow_anonymous` is set (local development),
//! requests without a token act as `anonymous_principal`.
//!
//! mTLS client-certificate principals are a Phase 2 item; Phase 1 relies on
//! bearer tokens over a trusted network or a TLS-terminating proxy.

use crate::service::Caller;
use bamboo_core::config::{GatewayConfig, TokenConfig};
use bamboo_core::error::{BambooError, Result};
use bamboo_core::ScopeSet;

/// Validates bearer tokens.
#[derive(Clone, Debug)]
pub struct Authenticator {
    tokens: Vec<TokenConfig>,
    anonymous: Option<Caller>,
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
        }
    }

    /// Authenticate from an optional `Authorization` header value.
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
