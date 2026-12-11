// SPDX-License-Identifier: Elastic-2.0
//! OAuth sign-in state in the bucket's catalog, shared by every gateway.
//!
//! * `_catalog/oauth/clients/{client_id}.json`: dynamically registered
//!   clients (RFC 7591), such as a cloud assistant's MCP connector.
//! * `_catalog/oauth/codes/{sha256(code)}.json`: one-time authorization
//!   codes. Only the hash is stored; redeeming one is a conditional update,
//!   so a code works once even if two gateways race.

use crate::backend::map_os_err;
use crate::tokens::{hash_secret, random_hex};
use bamboo_core::error::Result;
use bamboo_core::model::{format_micros, now_micros, Micros};
use serde::{Deserialize, Serialize};
use slatedb::object_store::path::Path;
use slatedb::object_store::{
    ObjectStore, ObjectStoreExt, PutMode, PutOptions, PutPayload, UpdateVersion,
};
use std::sync::Arc;

/// Folder of OAuth state.
pub const OAUTH_DIR: &str = "_catalog/oauth";
/// Client ids look like `bmc_` + 16 hex.
pub const CLIENT_PREFIX: &str = "bmc_";
/// Authorization codes look like `bmo_` + 64 hex.
pub const CODE_PREFIX: &str = "bmo_";
/// How long an authorization code may be redeemed.
pub const CODE_TTL_MICROS: Micros = 5 * 60 * 1_000_000;
/// Company-login states look like `bml_` + 64 hex.
pub const LOGIN_PREFIX: &str = "bml_";
/// How long a person has to finish signing in at the company's provider.
pub const LOGIN_TTL_MICROS: Micros = 10 * 60 * 1_000_000;

/// A registered OAuth client.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OAuthClient {
    pub client_id: String,
    pub client_name: String,
    pub redirect_uris: Vec<String>,
    pub created_at: String,
    /// Set when someone first signs in through this client; clients that
    /// never get there are cleaned up by [`OAuthStore::gc`].
    #[serde(default)]
    pub used_at: Option<String>,
}

/// Registered clients nobody signs in with are deleted after this long.
pub const UNUSED_CLIENT_TTL_MICROS: Micros = 24 * 3600 * 1_000_000;

/// What [`OAuthStore::gc`] removed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GcReport {
    pub codes: usize,
    pub clients: usize,
    pub logins: usize,
}

/// A sign-in through the company's identity provider (OIDC) that has been
/// started but not finished: the OAuth request it will answer, and the
/// nonce and PKCE verifier sent to the provider.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PendingLogin {
    pub request: std::collections::BTreeMap<String, String>,
    pub nonce: String,
    pub verifier: String,
    pub expires_at: Micros,
    #[serde(default)]
    pub used: bool,
}

/// What an authorization code grants once redeemed.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AuthCode {
    pub client_id: String,
    pub redirect_uri: String,
    /// PKCE S256 challenge.
    pub code_challenge: String,
    pub principal: String,
    #[serde(default)]
    pub teams: Vec<String>,
    #[serde(default)]
    pub company: bool,
    #[serde(default)]
    pub partitions: Vec<String>,
    /// The signer's role limits carry over to the issued token.
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub auditor: bool,
    /// The person the signer's token belongs to, if any.
    #[serde(default)]
    pub owner: Option<String>,
    pub expires_at: Micros,
    #[serde(default)]
    pub used: bool,
}

/// Reads and writes `_catalog/oauth/`.
#[derive(Clone, Debug)]
pub struct OAuthStore {
    store: Arc<dyn ObjectStore>,
}

fn is_hex(s: &str, n: usize) -> bool {
    s.len() == n && s.bytes().all(|b| b.is_ascii_hexdigit())
}

impl OAuthStore {
    pub fn new(store: Arc<dyn ObjectStore>) -> Self {
        OAuthStore { store }
    }

    fn client_path(id: &str) -> Path {
        Path::from(format!("{OAUTH_DIR}/clients/{id}.json"))
    }

    fn code_path(hash: &str) -> Path {
        Path::from(format!("{OAUTH_DIR}/codes/{hash}.json"))
    }

    fn login_path(hash: &str) -> Path {
        Path::from(format!("{OAUTH_DIR}/logins/{hash}.json"))
    }

    /// Store a pending company login and return its one-time `state`.
    pub async fn start_login(&self, mut login: PendingLogin) -> Result<String> {
        let secret = random_hex(32)?;
        login.used = false;
        self.store
            .put_opts(
                &Self::login_path(&hash_secret(&secret)),
                PutPayload::from(serde_json::to_vec(&login)?),
                PutOptions::from(PutMode::Create),
            )
            .await
            .map_err(map_os_err)?;
        Ok(format!("{LOGIN_PREFIX}{secret}"))
    }

    /// Take the pending login for `state`, once: `None` when it does not
    /// exist, has expired or was already taken.
    pub async fn finish_login(&self, state: &str) -> Result<Option<PendingLogin>> {
        let Some(secret) = state.strip_prefix(LOGIN_PREFIX).filter(|s| is_hex(s, 64)) else {
            return Ok(None);
        };
        let path = Self::login_path(&hash_secret(secret));
        let (mut login, etag): (PendingLogin, _) = match self.store.get(&path).await {
            Ok(r) => {
                let etag = r.meta.e_tag.clone();
                (
                    serde_json::from_slice(&r.bytes().await.map_err(map_os_err)?)?,
                    etag,
                )
            }
            Err(slatedb::object_store::Error::NotFound { .. }) => return Ok(None),
            Err(e) => return Err(map_os_err(e)),
        };
        if login.used || login.expires_at < now_micros() {
            return Ok(None);
        }
        login.used = true;
        let opts = PutOptions::from(PutMode::Update(UpdateVersion {
            e_tag: etag,
            version: None,
        }));
        match self
            .store
            .put_opts(&path, PutPayload::from(serde_json::to_vec(&login)?), opts)
            .await
        {
            Ok(_) => Ok(Some(login)),
            Err(slatedb::object_store::Error::Precondition { .. }) => Ok(None),
            Err(e) => Err(map_os_err(e)),
        }
    }

    /// Register a client (inputs are validated by the caller).
    pub async fn register(
        &self,
        client_name: &str,
        redirect_uris: Vec<String>,
    ) -> Result<OAuthClient> {
        let c = OAuthClient {
            client_id: format!("{CLIENT_PREFIX}{}", random_hex(8)?),
            client_name: client_name.to_string(),
            redirect_uris,
            created_at: format_micros(now_micros()),
            used_at: None,
        };
        self.store
            .put_opts(
                &Self::client_path(&c.client_id),
                PutPayload::from(serde_json::to_vec_pretty(&c)?),
                PutOptions::from(PutMode::Create),
            )
            .await
            .map_err(map_os_err)?;
        Ok(c)
    }

    /// The client with this id, if registered.
    pub async fn client(&self, client_id: &str) -> Result<Option<OAuthClient>> {
        let Some(hex) = client_id.strip_prefix(CLIENT_PREFIX) else {
            return Ok(None);
        };
        if !is_hex(hex, 16) {
            return Ok(None);
        }
        match self.store.get(&Self::client_path(client_id)).await {
            Ok(r) => Ok(Some(serde_json::from_slice(
                &r.bytes().await.map_err(map_os_err)?,
            )?)),
            Err(slatedb::object_store::Error::NotFound { .. }) => Ok(None),
            Err(e) => Err(map_os_err(e)),
        }
    }

    /// Record that someone signed in through `client` (once; best effort).
    pub async fn mark_used(&self, client: &OAuthClient) -> Result<()> {
        if client.used_at.is_some() {
            return Ok(());
        }
        let mut c = client.clone();
        c.used_at = Some(format_micros(now_micros()));
        self.store
            .put(
                &Self::client_path(&c.client_id),
                PutPayload::from(serde_json::to_vec_pretty(&c)?),
            )
            .await
            .map_err(map_os_err)?;
        Ok(())
    }

    /// Delete spent or expired codes, and clients registered more than
    /// [`UNUSED_CLIENT_TTL_MICROS`] ago that nobody ever signed in with.
    pub async fn gc(&self, now: Micros) -> Result<GcReport> {
        use futures::TryStreamExt;
        let mut report = GcReport::default();
        let codes: Vec<_> = self
            .store
            .list(Some(&Path::from(format!("{OAUTH_DIR}/codes"))))
            .try_collect()
            .await
            .map_err(map_os_err)?;
        for m in codes {
            let stale = match self.store.get(&m.location).await {
                Ok(r) => {
                    let bytes = r.bytes().await.map_err(map_os_err)?;
                    serde_json::from_slice::<AuthCode>(&bytes)
                        .map(|g| g.used || g.expires_at < now)
                        .unwrap_or(true)
                }
                Err(slatedb::object_store::Error::NotFound { .. }) => false,
                Err(e) => return Err(map_os_err(e)),
            };
            if stale {
                self.delete(&m.location).await?;
                report.codes += 1;
            }
        }
        let logins: Vec<_> = self
            .store
            .list(Some(&Path::from(format!("{OAUTH_DIR}/logins"))))
            .try_collect()
            .await
            .map_err(map_os_err)?;
        for m in logins {
            let stale = match self.store.get(&m.location).await {
                Ok(r) => {
                    let bytes = r.bytes().await.map_err(map_os_err)?;
                    serde_json::from_slice::<PendingLogin>(&bytes)
                        .map(|l| l.used || l.expires_at < now)
                        .unwrap_or(true)
                }
                Err(slatedb::object_store::Error::NotFound { .. }) => false,
                Err(e) => return Err(map_os_err(e)),
            };
            if stale {
                self.delete(&m.location).await?;
                report.logins += 1;
            }
        }
        let clients: Vec<_> = self
            .store
            .list(Some(&Path::from(format!("{OAUTH_DIR}/clients"))))
            .try_collect()
            .await
            .map_err(map_os_err)?;
        for m in clients {
            let unused = match self.store.get(&m.location).await {
                Ok(r) => {
                    let bytes = r.bytes().await.map_err(map_os_err)?;
                    match serde_json::from_slice::<OAuthClient>(&bytes) {
                        Ok(c) => {
                            c.used_at.is_none()
                                && bamboo_core::model::parse_rfc3339(&c.created_at)
                                    .map(|t| t + UNUSED_CLIENT_TTL_MICROS < now)
                                    .unwrap_or(true)
                        }
                        Err(_) => true,
                    }
                }
                Err(slatedb::object_store::Error::NotFound { .. }) => false,
                Err(e) => return Err(map_os_err(e)),
            };
            if unused {
                self.delete(&m.location).await?;
                report.clients += 1;
            }
        }
        Ok(report)
    }

    async fn delete(&self, path: &Path) -> Result<()> {
        match self.store.delete(path).await {
            Ok(()) | Err(slatedb::object_store::Error::NotFound { .. }) => Ok(()),
            Err(e) => Err(map_os_err(e)),
        }
    }

    /// Store a grant and return its one-time code.
    pub async fn issue_code(&self, mut grant: AuthCode) -> Result<String> {
        let secret = random_hex(32)?;
        grant.used = false;
        self.store
            .put_opts(
                &Self::code_path(&hash_secret(&secret)),
                PutPayload::from(serde_json::to_vec(&grant)?),
                PutOptions::from(PutMode::Create),
            )
            .await
            .map_err(map_os_err)?;
        Ok(format!("{CODE_PREFIX}{secret}"))
    }

    /// Redeem a code: the grant if it exists, is unexpired and unused.
    /// Marks it used, so a second redemption gets `None`.
    pub async fn redeem(&self, code: &str) -> Result<Option<AuthCode>> {
        let Some(secret) = code.strip_prefix(CODE_PREFIX).filter(|s| is_hex(s, 64)) else {
            return Ok(None);
        };
        let path = Self::code_path(&hash_secret(secret));
        let (mut grant, etag): (AuthCode, _) = match self.store.get(&path).await {
            Ok(r) => {
                let etag = r.meta.e_tag.clone();
                (
                    serde_json::from_slice(&r.bytes().await.map_err(map_os_err)?)?,
                    etag,
                )
            }
            Err(slatedb::object_store::Error::NotFound { .. }) => return Ok(None),
            Err(e) => return Err(map_os_err(e)),
        };
        if grant.used || grant.expires_at < now_micros() {
            return Ok(None);
        }
        grant.used = true;
        let opts = PutOptions::from(PutMode::Update(UpdateVersion {
            e_tag: etag,
            version: None,
        }));
        match self
            .store
            .put_opts(&path, PutPayload::from(serde_json::to_vec(&grant)?), opts)
            .await
        {
            Ok(_) => Ok(Some(grant)),
            // Someone redeemed it first.
            Err(slatedb::object_store::Error::Precondition { .. }) => Ok(None),
            Err(e) => Err(map_os_err(e)),
        }
    }
}

impl PendingLogin {
    /// A login that expires [`LOGIN_TTL_MICROS`] from now.
    pub fn expires_from_now() -> Micros {
        now_micros() + LOGIN_TTL_MICROS
    }
}

impl AuthCode {
    /// A grant that expires [`CODE_TTL_MICROS`] from now.
    pub fn expires_from_now() -> Micros {
        now_micros() + CODE_TTL_MICROS
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slatedb::object_store::memory::InMemory;

    fn grant() -> AuthCode {
        AuthCode {
            client_id: "bmc_0011223344556677".into(),
            redirect_uri: "https://app.example/cb".into(),
            code_challenge: "abc".into(),
            principal: "alice".into(),
            teams: vec!["ops".into()],
            company: true,
            partitions: vec![],
            read_only: false,
            auditor: false,
            owner: None,
            expires_at: AuthCode::expires_from_now(),
            used: false,
        }
    }

    #[tokio::test]
    async fn clients_and_one_time_codes() {
        let s = OAuthStore::new(Arc::new(InMemory::new()));
        let c = s
            .register("ChatGPT", vec!["https://chatgpt.com/cb".into()])
            .await
            .unwrap();
        assert!(c.client_id.starts_with(CLIENT_PREFIX));
        assert_eq!(s.client(&c.client_id).await.unwrap(), Some(c.clone()));
        for bad in ["bmc_../../tokens/x", "nope", "bmc_00112233445566778"] {
            assert_eq!(s.client(bad).await.unwrap(), None, "{bad}");
        }

        let code = s.issue_code(grant()).await.unwrap();
        assert!(code.starts_with(CODE_PREFIX));
        assert_eq!(s.redeem(&code).await.unwrap().unwrap().principal, "alice");
        assert_eq!(s.redeem(&code).await.unwrap(), None, "codes work once");
        assert_eq!(s.redeem("bmo_zz").await.unwrap(), None);

        let mut old = grant();
        old.expires_at = now_micros() - 1;
        let stale = s.issue_code(old).await.unwrap();
        assert_eq!(s.redeem(&stale).await.unwrap(), None, "expired");
    }

    #[tokio::test]
    async fn gc_removes_spent_codes_and_unused_clients() {
        let s = OAuthStore::new(Arc::new(InMemory::new()));
        let unused = s
            .register("never", vec!["https://a/cb".into()])
            .await
            .unwrap();
        let used = s
            .register("used", vec!["https://b/cb".into()])
            .await
            .unwrap();
        s.mark_used(&used).await.unwrap();
        let spent = s.issue_code(grant()).await.unwrap();
        s.redeem(&spent).await.unwrap();
        let live = s.issue_code(grant()).await.unwrap();
        // Nothing is old enough yet: only the spent code goes.
        let r = s.gc(now_micros()).await.unwrap();
        assert_eq!(
            r,
            GcReport {
                codes: 1,
                clients: 0,
                logins: 0
            }
        );
        assert!(s.client(&unused.client_id).await.unwrap().is_some());
        // A day later the unused client and the expired code go too.
        let later = now_micros() + UNUSED_CLIENT_TTL_MICROS + 1;
        let r = s.gc(later).await.unwrap();
        assert_eq!(
            r,
            GcReport {
                codes: 1,
                clients: 1,
                logins: 0
            }
        );
        assert!(s.client(&unused.client_id).await.unwrap().is_none());
        assert!(
            s.client(&used.client_id).await.unwrap().is_some(),
            "used clients stay"
        );
        assert_eq!(s.redeem(&live).await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_company_login_finishes_once_and_expires() {
        let s = OAuthStore::new(Arc::new(InMemory::new()));
        let login = PendingLogin {
            request: [("client_id".to_string(), "bmc_x".to_string())].into(),
            nonce: "n".into(),
            verifier: "v".into(),
            expires_at: PendingLogin::expires_from_now(),
            used: false,
        };
        let state = s.start_login(login.clone()).await.unwrap();
        assert!(state.starts_with(LOGIN_PREFIX));
        let got = s.finish_login(&state).await.unwrap().unwrap();
        assert_eq!(got.request, login.request);
        assert_eq!(s.finish_login(&state).await.unwrap(), None, "one time");
        for bad in [
            "",
            "bml_zz",
            "bmo_00",
            &format!("{LOGIN_PREFIX}{}", "0".repeat(64)),
        ] {
            assert_eq!(s.finish_login(bad).await.unwrap(), None, "{bad}");
        }
        let old = s
            .start_login(PendingLogin {
                expires_at: now_micros() - 1,
                ..login.clone()
            })
            .await
            .unwrap();
        assert_eq!(s.finish_login(&old).await.unwrap(), None, "expired");
        let live = s.start_login(login).await.unwrap();
        let r = s.gc(now_micros()).await.unwrap();
        assert_eq!(r.logins, 2, "the finished and the expired one");
        assert!(s.finish_login(&live).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn racing_redemptions_succeed_once() {
        let s = OAuthStore::new(Arc::new(InMemory::new()));
        let code = s.issue_code(grant()).await.unwrap();
        let tasks: Vec<_> = (0..8)
            .map(|_| {
                let (s, c) = (s.clone(), code.clone());
                tokio::spawn(async move { s.redeem(&c).await.unwrap().is_some() })
            })
            .collect();
        let mut wins = 0;
        for t in tasks {
            wins += usize::from(t.await.unwrap());
        }
        assert_eq!(wins, 1);
    }
}
