// SPDX-License-Identifier: Elastic-2.0
//! Issued access tokens, stored in the bucket's catalog.
//!
//! `bamboo token create` issues a token such as
//! `bmb_3f9a0c1d2e4b5a67_9c…` (16-hex id, 48-hex secret) and stores only a
//! SHA-256 of the secret at `_catalog/tokens/{id}.json`, next to the leases.
//! Every gateway that shares the bucket accepts it, with no restart and no
//! config change. Revoking sets `revoked_at` with a conditional update; the
//! record is kept for audit.

use crate::backend::map_os_err;
use bamboo_core::error::{BambooError, Result};
use bamboo_core::model::{format_micros, now_micros};
use futures::TryStreamExt;
use serde::{Deserialize, Serialize};
use slatedb::object_store::path::Path;
use slatedb::object_store::{
    ObjectStore, ObjectStoreExt, PutMode, PutOptions, PutPayload, UpdateVersion,
};
use std::sync::Arc;

/// Folder of token records.
pub const TOKEN_DIR: &str = "_catalog/tokens";
/// Every issued token starts with this, so secret scanners can find leaks.
pub const TOKEN_PREFIX: &str = "bmb_";
const ID_BYTES: usize = 8;
const SECRET_BYTES: usize = 24;

/// A stored token (the secret itself is never stored).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenRecord {
    pub id: String,
    /// Human label, unique among active tokens (e.g. `claude-desktop`).
    pub name: String,
    pub principal: String,
    #[serde(default)]
    pub teams: Vec<String>,
    #[serde(default)]
    pub company: bool,
    #[serde(default)]
    pub admin: bool,
    /// Partitions the token may use (empty = all).
    #[serde(default)]
    pub partitions: Vec<String>,
    /// Writes are refused (a read-only person's token, or one made read-only).
    #[serde(default)]
    pub read_only: bool,
    /// The audit trail only.
    #[serde(default)]
    pub auditor: bool,
    /// The person (username) this agent token belongs to: it works only
    /// while they are enabled, and never with wider scopes than theirs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// Hex SHA-256 of the secret part.
    pub secret_sha256: String,
    pub created_at: String,
    #[serde(default)]
    pub revoked_at: Option<String>,
}

impl TokenRecord {
    pub fn is_active(&self) -> bool {
        self.revoked_at.is_none()
    }
}

/// What to issue.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NewToken {
    pub name: String,
    /// Defaults to `name`.
    pub principal: Option<String>,
    pub teams: Vec<String>,
    pub company: bool,
    pub admin: bool,
    pub partitions: Vec<String>,
    pub read_only: bool,
    pub auditor: bool,
    pub owner: Option<String>,
}

/// A freshly issued token: `token` is shown once and never again.
#[derive(Clone, Debug)]
pub struct IssuedToken {
    pub token: String,
    pub record: TokenRecord,
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn random_hex(n: usize) -> Result<String> {
    use ring::rand::SecureRandom;
    let mut buf = vec![0u8; n];
    ring::rand::SystemRandom::new()
        .fill(&mut buf)
        .map_err(|_| BambooError::Internal("system random number generator failed".into()))?;
    Ok(hex(&buf))
}

/// Hex SHA-256 of a token secret.
pub fn hash_secret(secret: &str) -> String {
    hex(ring::digest::digest(&ring::digest::SHA256, secret.as_bytes()).as_ref())
}

/// Split `bmb_{id}_{secret}`; `None` if it is not an issued token.
pub fn parse_token(token: &str) -> Option<(&str, &str)> {
    let rest = token.strip_prefix(TOKEN_PREFIX)?;
    let (id, secret) = rest.split_once('_')?;
    let is_hex = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_hexdigit());
    (is_hex(id, ID_BYTES * 2) && is_hex(secret, SECRET_BYTES * 2)).then_some((id, secret))
}

/// Constant-time comparison of two equal-length strings.
pub(crate) fn ct_eq(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |acc, (x, y)| acc | (x ^ y))
            == 0
}

pub(crate) fn validate_label(kind: &str, s: &str) -> Result<()> {
    let ok = !s.is_empty()
        && s.len() <= 64
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '@'));
    if ok {
        Ok(())
    } else {
        Err(BambooError::InvalidArgument(format!(
            "token {kind} `{s}` must be 1-64 letters, digits, `-`, `_`, `.` or `@`"
        )))
    }
}

/// Reads and writes `_catalog/tokens/`.
#[derive(Clone, Debug)]
pub struct TokenStore {
    store: Arc<dyn ObjectStore>,
}

fn path(id: &str) -> Path {
    Path::from(format!("{TOKEN_DIR}/{id}.json"))
}

impl TokenStore {
    pub fn new(store: Arc<dyn ObjectStore>) -> Self {
        TokenStore { store }
    }

    /// Issue a new token. Fails if an active token already has this name.
    pub async fn create(&self, nt: NewToken) -> Result<IssuedToken> {
        validate_label("name", &nt.name)?;
        let principal = nt.principal.clone().unwrap_or_else(|| nt.name.clone());
        validate_label("principal", &principal)?;
        for t in &nt.teams {
            validate_label("team", t)?;
        }
        if self
            .list()
            .await?
            .iter()
            .any(|r| r.is_active() && r.name == nt.name)
        {
            return Err(BambooError::Constraint(format!(
                "an active token named `{}` already exists; revoke it first or pick another name",
                nt.name
            )));
        }
        let id = random_hex(ID_BYTES)?;
        let secret = random_hex(SECRET_BYTES)?;
        let record = TokenRecord {
            id: id.clone(),
            name: nt.name,
            principal,
            teams: nt.teams,
            company: nt.company,
            admin: nt.admin,
            partitions: nt.partitions,
            read_only: nt.read_only,
            auditor: nt.auditor,
            owner: nt.owner,
            secret_sha256: hash_secret(&secret),
            created_at: format_micros(now_micros()),
            revoked_at: None,
        };
        let body = PutPayload::from(serde_json::to_vec_pretty(&record)?);
        self.store
            .put_opts(&path(&id), body, PutOptions::from(PutMode::Create))
            .await
            .map_err(map_os_err)?;
        Ok(IssuedToken {
            token: format!("{TOKEN_PREFIX}{id}_{secret}"),
            record,
        })
    }

    async fn get_versioned(&self, id: &str) -> Result<Option<(TokenRecord, Option<String>)>> {
        match self.store.get(&path(id)).await {
            Ok(r) => {
                let etag = r.meta.e_tag.clone();
                let bytes = r.bytes().await.map_err(map_os_err)?;
                Ok(Some((serde_json::from_slice(&bytes)?, etag)))
            }
            Err(slatedb::object_store::Error::NotFound { .. }) => Ok(None),
            Err(e) => Err(map_os_err(e)),
        }
    }

    pub async fn get(&self, id: &str) -> Result<Option<TokenRecord>> {
        Ok(self.get_versioned(id).await?.map(|(r, _)| r))
    }

    /// Every token record, newest first.
    pub async fn list(&self) -> Result<Vec<TokenRecord>> {
        let metas: Vec<_> = self
            .store
            .list(Some(&Path::from(TOKEN_DIR)))
            .try_collect()
            .await
            .map_err(map_os_err)?;
        let mut out = Vec::with_capacity(metas.len());
        for m in metas {
            let id = m
                .location
                .filename()
                .and_then(|f| f.strip_suffix(".json"))
                .map(str::to_string);
            if let Some(id) = id {
                if let Some(r) = self.get(&id).await? {
                    out.push(r);
                }
            }
        }
        out.sort_by(|a, b| b.created_at.cmp(&a.created_at).then(a.name.cmp(&b.name)));
        Ok(out)
    }

    /// Revoke by id or by the name of an active token.
    pub async fn revoke(&self, id_or_name: &str) -> Result<TokenRecord> {
        let id = match self.get(id_or_name).await? {
            Some(r) => r.id,
            None => self
                .list()
                .await?
                .into_iter()
                .find(|r| r.is_active() && r.name == id_or_name)
                .map(|r| r.id)
                .ok_or_else(|| BambooError::NotFound(format!("no active token `{id_or_name}`")))?,
        };
        for _ in 0..4 {
            let (mut rec, etag) = self
                .get_versioned(&id)
                .await?
                .ok_or_else(|| BambooError::NotFound(format!("token `{id}`")))?;
            if !rec.is_active() {
                return Ok(rec);
            }
            rec.revoked_at = Some(format_micros(now_micros()));
            let body = PutPayload::from(serde_json::to_vec_pretty(&rec)?);
            let opts = PutOptions::from(PutMode::Update(UpdateVersion {
                e_tag: etag,
                version: None,
            }));
            match self.store.put_opts(&path(&id), body, opts).await {
                Ok(_) => return Ok(rec),
                Err(slatedb::object_store::Error::Precondition { .. }) => continue,
                Err(e) => return Err(map_os_err(e)),
            }
        }
        Err(BambooError::Unavailable(format!(
            "token `{id}` is being changed concurrently"
        )))
    }

    /// Revoke every active token that belongs to `owner` (a person).
    pub async fn revoke_owned(&self, owner: &str) -> Result<Vec<TokenRecord>> {
        let mut out = Vec::new();
        for r in self.list().await? {
            if r.is_active() && r.owner.as_deref() == Some(owner) {
                out.push(self.revoke(&r.id).await?);
            }
        }
        Ok(out)
    }

    /// The active record for `token`, or `None` if it is unknown, wrong or
    /// revoked. Storage failures are errors, so callers can answer "retry"
    /// rather than "unauthenticated".
    pub async fn verify(&self, token: &str) -> Result<Option<TokenRecord>> {
        let Some((id, secret)) = parse_token(token) else {
            return Ok(None);
        };
        Ok(self
            .get(id)
            .await?
            .filter(|r| r.is_active() && ct_eq(&r.secret_sha256, &hash_secret(secret))))
    }

    /// Check a token against an already-fetched record (used by caches).
    pub fn matches(record: &TokenRecord, token: &str) -> bool {
        parse_token(token).is_some_and(|(id, secret)| {
            record.id == id
                && record.is_active()
                && ct_eq(&record.secret_sha256, &hash_secret(secret))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slatedb::object_store::memory::InMemory;

    fn store() -> TokenStore {
        TokenStore::new(Arc::new(InMemory::new()))
    }

    fn new(name: &str) -> NewToken {
        NewToken {
            name: name.into(),
            ..NewToken::default()
        }
    }

    #[tokio::test]
    async fn issue_verify_and_revoke() {
        let s = store();
        let issued = s
            .create(NewToken {
                name: "claude-desktop".into(),
                teams: vec!["sre".into()],
                company: true,
                ..NewToken::default()
            })
            .await
            .unwrap();
        assert!(issued.token.starts_with(TOKEN_PREFIX));
        assert_eq!(issued.token.len(), 4 + 16 + 1 + 48);
        assert_eq!(issued.record.principal, "claude-desktop");
        let r = s.verify(&issued.token).await.unwrap().unwrap();
        assert_eq!(r.teams, vec!["sre"]);
        assert!(TokenStore::matches(&r, &issued.token));

        // The secret is never stored.
        let raw = s
            .store
            .get(&path(&r.id))
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        let secret = issued.token.rsplit('_').next().unwrap();
        assert!(!String::from_utf8_lossy(&raw).contains(secret));

        // A tampered secret or unknown id fails.
        let mut wrong = issued.token.clone();
        let last = wrong.pop().unwrap();
        wrong.push(if last == '0' { '1' } else { '0' });
        assert!(s.verify(&wrong).await.unwrap().is_none());
        assert!(s
            .verify("bmb_0000000000000000_000000000000000000000000000000000000000000000000")
            .await
            .unwrap()
            .is_none());
        assert!(s.verify("not-a-token").await.unwrap().is_none());

        // Revoking by name keeps the record for audit and stops it working.
        let rev = s.revoke("claude-desktop").await.unwrap();
        assert!(rev.revoked_at.is_some());
        assert!(s.verify(&issued.token).await.unwrap().is_none());
        assert!(!TokenStore::matches(&rev, &issued.token));
        assert_eq!(s.list().await.unwrap().len(), 1);
        // Revoking again is a no-op; unknown names are reported.
        assert!(s.revoke(&rev.id).await.unwrap().revoked_at.is_some());
        assert!(matches!(
            s.revoke("nope").await,
            Err(BambooError::NotFound(_))
        ));
    }

    #[tokio::test]
    async fn a_persons_tokens_are_revoked_together() {
        let s = store();
        for (name, owner) in [
            ("a1", Some("ana")),
            ("a2", Some("ana")),
            ("b1", Some("ben")),
            ("x", None),
        ] {
            s.create(NewToken {
                name: name.into(),
                owner: owner.map(str::to_string),
                read_only: owner == Some("ben"),
                ..NewToken::default()
            })
            .await
            .unwrap();
        }
        let gone = s.revoke_owned("ana").await.unwrap();
        assert_eq!(gone.len(), 2);
        let active: Vec<_> = s
            .list()
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.is_active())
            .collect();
        assert_eq!(active.len(), 2);
        assert!(active.iter().any(|r| r.name == "b1" && r.read_only));
        assert!(s.revoke_owned("ana").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn names_are_unique_among_active_tokens() {
        let s = store();
        s.create(new("cursor")).await.unwrap();
        assert!(matches!(
            s.create(new("cursor")).await,
            Err(BambooError::Constraint(_))
        ));
        s.revoke("cursor").await.unwrap();
        s.create(new("cursor")).await.unwrap();
        let all = s.list().await.unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all.iter().filter(|r| r.is_active()).count(), 1);
        for bad in ["", "has space", "slash/no", &"x".repeat(65)] {
            assert!(s.create(new(bad)).await.is_err(), "{bad:?}");
        }
    }

    #[test]
    fn token_parsing() {
        let t = format!("bmb_{}_{}", "a".repeat(16), "b".repeat(48));
        let (id, secret) = parse_token(&t).unwrap();
        assert_eq!(
            (id, secret),
            ("a".repeat(16).as_str(), "b".repeat(48).as_str())
        );
        assert!(parse_token("bmb_short_secret").is_none());
        assert!(parse_token(&format!("xyz_{}_{}", "a".repeat(16), "b".repeat(48))).is_none());
        assert!(parse_token(&format!("bmb_{}_{}", "g".repeat(16), "b".repeat(48))).is_none());
        assert_ne!(hash_secret("a"), hash_secret("b"));
        assert_eq!(hash_secret("a").len(), 64);
    }
}
