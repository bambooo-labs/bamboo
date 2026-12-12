// SPDX-License-Identifier: Elastic-2.0
//! Company sign-in through an OpenID Connect provider (`[gateway.oidc]`).
//!
//! It sits beside token sign-in on the OAuth page that remote MCP clients
//! open ([`crate::oauth`]): instead of pasting a Bamboo token, the person
//! chooses "Sign in with your company account", signs in at the provider,
//! and the client gets its own Bamboo token for that person.
//!
//! * `GET /oauth/oidc/start` (the OAuth request's parameters) stores the
//!   request, a nonce and a PKCE verifier in the bucket (one-time, ten
//!   minutes; every gateway can finish it) and redirects to the provider's
//!   authorization endpoint with `state`, `nonce` and an S256 challenge.
//! * `GET /oauth/oidc/callback` takes that record back, redeems the code at
//!   the provider's token endpoint, and checks the ID token: its signature
//!   against the provider's published keys (RS256 or ES256), `iss`, `aud`,
//!   `exp`, and the nonce. The principal is the `principal_claim`, the teams
//!   the `teams_claim`; then it issues the OAuth code as token sign-in does.
//!
//! Endpoints come from `{issuer}/.well-known/openid-configuration`, read
//! once; the keys are read again when a token names a key id not seen yet.

use crate::http::AppState;
use axum::extract::{ConnectInfo, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use bamboo_core::config::OidcConfig;
use bamboo_core::error::{BambooError, Result};
use bamboo_core::model::now_micros;
use bamboo_storage::oauth::PendingLogin;
use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use serde::Deserialize;
use serde_json::Value as J;
use std::collections::{BTreeMap, HashMap};
use std::net::SocketAddr;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

/// Clock difference allowed when checking `exp` and `iat`, in seconds.
const LEEWAY_SECS: i64 = 60;
/// Most bytes read from the provider in one response.
const MAX_RESPONSE: usize = 1 << 20;
/// Longest principal or team name taken from a claim.
const MAX_NAME: usize = 200;

/// The provider's endpoints (from discovery).
#[derive(Clone, Debug, Deserialize)]
pub struct Discovery {
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub jwks_uri: String,
}

/// One verification key from the provider's JWKS.
#[derive(Clone, Debug)]
enum Jwk {
    Rsa { n: Vec<u8>, e: Vec<u8> },
    P256 { point: Vec<u8> },
}

/// Company sign-in for one gateway.
pub struct Oidc {
    cfg: OidcConfig,
    http: reqwest::Client,
    discovery: Mutex<Cached>,
    keys: Mutex<HashMap<String, Jwk>>,
    /// Sign-ins started per address: each writes a pending login to the bucket.
    starts: crate::limit::Limiter,
}

/// The provider's configuration as last read: a success is kept for
/// [`DISCOVERY_TTL`], a failure for [`DISCOVERY_RETRY`], so an unreachable
/// provider is asked at most that often rather than on every request.
#[derive(Default)]
struct Cached {
    value: Option<(Discovery, Instant)>,
    failed: Option<(BambooError, Instant)>,
}

/// How long the provider's configuration is trusted before it is read again.
pub const DISCOVERY_TTL: Duration = Duration::from_secs(3600);
/// How long a failed read is remembered before the provider is asked again.
pub const DISCOVERY_RETRY: Duration = Duration::from_secs(30);
/// Sign-ins an address may start at once, then one more every few seconds.
const START_BURST: u32 = 10;
const START_REFILL: Duration = Duration::from_secs(6);

/// Who signed in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    pub principal: String,
    pub teams: Vec<String>,
}

fn err(msg: impl Into<String>) -> BambooError {
    BambooError::Unauthenticated(msg.into())
}

/// Base64url (padding optional), as JWTs and JWKs use it.
pub fn base64url_decode(s: &str) -> Option<Vec<u8>> {
    let s = s.trim_end_matches('=');
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0u32);
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => return None,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    (bits < 6).then_some(out)
}

fn random_url_token(bytes: usize) -> Result<String> {
    let mut buf = vec![0u8; bytes];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut buf)
        .map_err(|_| BambooError::Internal("no randomness".into()))?;
    Ok(crate::oauth::base64url(&buf))
}

fn enc(s: &str) -> String {
    utf8_percent_encode(s, NON_ALPHANUMERIC).to_string()
}

impl Oidc {
    pub fn new(cfg: OidcConfig) -> Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| BambooError::Internal(format!("HTTP client: {e}")))?;
        Ok(Oidc {
            cfg,
            http,
            discovery: Mutex::new(Cached::default()),
            keys: Mutex::new(HashMap::new()),
            starts: crate::limit::Limiter::new(START_BURST, START_REFILL),
        })
    }

    pub fn config(&self) -> &OidcConfig {
        &self.cfg
    }

    async fn get_json(&self, url: &str) -> Result<J> {
        let r = self
            .http
            .get(url)
            .send()
            .await
            .map_err(|e| BambooError::Unavailable(format!("identity provider: {e}")))?;
        Self::read_json(r).await
    }

    async fn read_json(r: reqwest::Response) -> Result<J> {
        let status = r.status();
        let body = r
            .bytes()
            .await
            .map_err(|e| BambooError::Unavailable(format!("identity provider: {e}")))?;
        if body.len() > MAX_RESPONSE {
            return Err(BambooError::Unavailable(
                "identity provider response is too large".into(),
            ));
        }
        if !status.is_success() {
            return Err(err(format!(
                "identity provider answered {status}: {}",
                String::from_utf8_lossy(&body[..body.len().min(200)])
            )));
        }
        serde_json::from_slice(&body)
            .map_err(|e| BambooError::Unavailable(format!("identity provider sent bad JSON: {e}")))
    }

    /// The provider's endpoints: cached for [`DISCOVERY_TTL`]; after a
    /// failure, the same error for [`DISCOVERY_RETRY`] without asking again.
    pub async fn discovery(&self) -> Result<Discovery> {
        let mut c = self.discovery.lock().await;
        if let Some((x, at)) = &c.value {
            if at.elapsed() < DISCOVERY_TTL {
                return Ok(x.clone());
            }
        }
        if let Some((e, at)) = &c.failed {
            if at.elapsed() < DISCOVERY_RETRY {
                return Err(e.clone());
            }
        }
        match self.fetch_discovery().await {
            Ok(x) => {
                *c = Cached {
                    value: Some((x.clone(), Instant::now())),
                    failed: None,
                };
                Ok(x)
            }
            Err(e) => {
                c.failed = Some((e.clone(), Instant::now()));
                Err(e)
            }
        }
    }

    /// The provider's endpoints if they are known now, without waiting on
    /// the provider. When they are not, a read starts in the background.
    pub fn discovery_now(self: &std::sync::Arc<Self>) -> Option<Discovery> {
        if let Ok(c) = self.discovery.try_lock() {
            if let Some((x, at)) = &c.value {
                if at.elapsed() < DISCOVERY_TTL {
                    return Some(x.clone());
                }
            }
        }
        let me = self.clone();
        tokio::spawn(async move {
            if let Err(e) = me.discovery().await {
                tracing::warn!("company sign-in: {e}");
            }
        });
        None
    }

    /// Read the provider's configuration again on next use: its endpoints or
    /// keys may have moved.
    async fn forget_discovery(&self) {
        *self.discovery.lock().await = Cached::default();
    }

    async fn fetch_discovery(&self) -> Result<Discovery> {
        let issuer = self.cfg.issuer.trim().trim_end_matches('/');
        let j = self
            .get_json(&format!("{issuer}/.well-known/openid-configuration"))
            .await?;
        let x: Discovery = serde_json::from_value(j)
            .map_err(|e| BambooError::Unavailable(format!("bad provider configuration: {e}")))?;
        if x.issuer.trim_end_matches('/') != issuer {
            return Err(BambooError::Unavailable(format!(
                "provider says its issuer is `{}`, not `{issuer}`",
                x.issuer
            )));
        }
        Ok(x)
    }

    async fn key(&self, kid: &str) -> Result<Jwk> {
        if let Some(k) = self.keys.lock().await.get(kid) {
            return Ok(k.clone());
        }
        let d = self.discovery().await?;
        let j = match self.get_json(&d.jwks_uri).await {
            Ok(j) => j,
            Err(e) => {
                self.forget_discovery().await;
                return Err(e);
            }
        };
        let mut fresh = HashMap::new();
        for k in j["keys"].as_array().into_iter().flatten() {
            let (Some(id), Some(kty)) = (k["kid"].as_str(), k["kty"].as_str()) else {
                continue;
            };
            let b = |f: &str| k[f].as_str().and_then(base64url_decode);
            let key = match kty {
                "RSA" => match (b("n"), b("e")) {
                    (Some(n), Some(e)) => Jwk::Rsa { n, e },
                    _ => continue,
                },
                "EC" if k["crv"].as_str() == Some("P-256") => match (b("x"), b("y")) {
                    (Some(x), Some(y)) if x.len() == 32 && y.len() == 32 => {
                        let mut point = vec![4u8];
                        point.extend(x);
                        point.extend(y);
                        Jwk::P256 { point }
                    }
                    _ => continue,
                },
                _ => continue,
            };
            fresh.insert(id.to_string(), key);
        }
        let found = {
            let mut keys = self.keys.lock().await;
            *keys = fresh;
            keys.get(kid).cloned()
        };
        match found {
            Some(k) => Ok(k),
            None => {
                self.forget_discovery().await;
                Err(err(format!("the provider publishes no key `{kid}`")))
            }
        }
    }

    /// Where to send the person, for an OAuth request already checked by
    /// the caller. Stores the pending login.
    pub async fn start(
        &self,
        store: &bamboo_storage::oauth::OAuthStore,
        request: BTreeMap<String, String>,
        callback: &str,
    ) -> Result<String> {
        let d = self.discovery().await?;
        let nonce = random_url_token(24)?;
        let verifier = random_url_token(48)?;
        let state = store
            .start_login(PendingLogin {
                request,
                nonce: nonce.clone(),
                verifier: verifier.clone(),
                expires_at: PendingLogin::expires_from_now(),
                used: false,
            })
            .await?;
        let sep = if d.authorization_endpoint.contains('?') {
            '&'
        } else {
            '?'
        };
        Ok(format!(
            "{}{sep}response_type=code&client_id={}&redirect_uri={}&scope={}&state={}&nonce={}&code_challenge={}&code_challenge_method=S256",
            d.authorization_endpoint,
            enc(&self.cfg.client_id),
            enc(callback),
            enc(&self.cfg.scopes),
            enc(&state),
            enc(&nonce),
            enc(&crate::oauth::pkce_challenge(&verifier)),
        ))
    }

    /// Redeem the provider's `code` and check its ID token.
    pub async fn finish(
        &self,
        code: &str,
        login: &PendingLogin,
        callback: &str,
    ) -> Result<Identity> {
        let d = self.discovery().await?;
        let mut form = vec![
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", callback),
            ("client_id", self.cfg.client_id.as_str()),
            ("code_verifier", login.verifier.as_str()),
        ];
        if !self.cfg.client_secret.is_empty() {
            form.push(("client_secret", self.cfg.client_secret.as_str()));
        }
        let body: String = form
            .iter()
            .map(|(k, v)| format!("{k}={}", enc(v)))
            .collect::<Vec<_>>()
            .join("&");
        let r = self
            .http
            .post(&d.token_endpoint)
            .header("content-type", "application/x-www-form-urlencoded")
            .header("accept", "application/json")
            .body(body)
            .send()
            .await;
        let j = match r {
            Ok(r) => Self::read_json(r).await,
            Err(e) => Err(BambooError::Unavailable(format!("identity provider: {e}"))),
        };
        let j = match j {
            Ok(j) => j,
            Err(e) => {
                self.forget_discovery().await;
                return Err(e);
            }
        };
        let id_token = j["id_token"]
            .as_str()
            .ok_or_else(|| err("the provider returned no ID token"))?;
        self.verify(id_token, &login.nonce, now_micros() / 1_000_000)
            .await
    }

    /// Check an ID token's signature and claims at `now` (seconds).
    pub async fn verify(&self, id_token: &str, nonce: &str, now: i64) -> Result<Identity> {
        let mut parts = id_token.split('.');
        let (Some(h), Some(p), Some(s), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return Err(err("the ID token is not a signed JWT"));
        };
        let header: J = base64url_decode(h)
            .and_then(|b| serde_json::from_slice(&b).ok())
            .ok_or_else(|| err("bad ID token header"))?;
        let claims: J = base64url_decode(p)
            .and_then(|b| serde_json::from_slice(&b).ok())
            .ok_or_else(|| err("bad ID token claims"))?;
        let sig = base64url_decode(s).ok_or_else(|| err("bad ID token signature"))?;
        let kid = header["kid"].as_str().unwrap_or("");
        let signed = &id_token.as_bytes()[..h.len() + 1 + p.len()];
        let ok = match (header["alg"].as_str(), self.key(kid).await?) {
            (Some("RS256"), Jwk::Rsa { n, e }) => ring::signature::RsaPublicKeyComponents { n, e }
                .verify(&ring::signature::RSA_PKCS1_2048_8192_SHA256, signed, &sig)
                .is_ok(),
            (Some("ES256"), Jwk::P256 { point }) => ring::signature::UnparsedPublicKey::new(
                &ring::signature::ECDSA_P256_SHA256_FIXED,
                point,
            )
            .verify(signed, &sig)
            .is_ok(),
            (alg, _) => {
                return Err(err(format!(
                    "ID token algorithm {} does not match key `{kid}`",
                    alg.unwrap_or("none")
                )))
            }
        };
        if !ok {
            return Err(err("the ID token signature is not valid"));
        }
        let issuer = self.cfg.issuer.trim().trim_end_matches('/');
        if claims["iss"].as_str().map(|i| i.trim_end_matches('/')) != Some(issuer) {
            return Err(err("the ID token is from another issuer"));
        }
        let aud_ok = match &claims["aud"] {
            J::String(a) => *a == self.cfg.client_id,
            J::Array(a) => a.iter().any(|x| x.as_str() == Some(&self.cfg.client_id)),
            _ => false,
        };
        if !aud_ok {
            return Err(err("the ID token is for another client"));
        }
        match claims["exp"].as_i64() {
            Some(exp) if exp + LEEWAY_SECS >= now => {}
            _ => return Err(err("the ID token has expired")),
        }
        if claims["iat"]
            .as_i64()
            .is_some_and(|iat| iat > now + LEEWAY_SECS)
        {
            return Err(err("the ID token is issued in the future"));
        }
        if claims["nonce"].as_str() != Some(nonce) {
            return Err(err("the ID token does not answer this sign-in"));
        }
        let principal = claims[self.cfg.principal_claim.as_str()]
            .as_str()
            .map(str::trim)
            .filter(|p| !p.is_empty() && p.len() <= MAX_NAME && !p.contains(['/', '\0']))
            .ok_or_else(|| {
                err(format!(
                    "the ID token has no usable `{}` claim",
                    self.cfg.principal_claim
                ))
            })?
            .to_string();
        // An address the provider says it has not verified could be anyone's.
        // Providers that do not send `email_verified` are trusted as configured.
        if self.cfg.principal_claim == "email"
            && matches!(&claims["email_verified"], J::Bool(false))
                | matches!(&claims["email_verified"], J::String(s) if s == "false")
        {
            return Err(err("the provider has not verified this email address"));
        }
        let names: Vec<&str> = match &claims[self.cfg.teams_claim.as_str()] {
            J::String(t) => vec![t.as_str()],
            J::Array(a) => a.iter().filter_map(J::as_str).collect(),
            _ => Vec::new(),
        };
        let mut teams: Vec<String> = names
            .into_iter()
            .map(str::trim)
            .filter(|t| !t.is_empty() && t.len() <= MAX_NAME && !t.contains(['/', '\0']))
            .map(str::to_string)
            .collect();
        teams.sort();
        teams.dedup();
        Ok(Identity { principal, teams })
    }
}

/// The callback URL registered with the provider.
pub fn callback_url(base: &str) -> String {
    format!("{base}/oauth/oidc/callback")
}

fn page_error(status: StatusCode, msg: &str) -> Response {
    crate::oauth::error_page(status, msg)
}

/// `GET /oauth/oidc/start`
pub async fn start(
    State(st): State<AppState>,
    peer: Option<ConnectInfo<SocketAddr>>,
    headers: HeaderMap,
    Query(p): Query<HashMap<String, String>>,
) -> Response {
    let (Some(o), Some(oidc)) = (st.oauth.as_ref(), st.oidc.as_ref()) else {
        return page_error(StatusCode::NOT_FOUND, "company sign-in is not configured");
    };
    if let Some(ip) = crate::http::ip(&peer) {
        if !oidc.starts.take(ip) {
            return page_error(
                StatusCode::TOO_MANY_REQUESTS,
                "too many sign-ins from this address; try again in a minute",
            );
        }
    }
    if let Err(r) = crate::oauth::check_request(o, &p).await {
        return *r;
    }
    let request: BTreeMap<String, String> = crate::oauth::carried(&p);
    let callback = callback_url(&o.base(&headers));
    match oidc.start(o.store(), request, &callback).await {
        Ok(url) => Redirect::to(&url).into_response(),
        Err(e) => page_error(StatusCode::BAD_GATEWAY, &e.to_string()),
    }
}

/// `GET /oauth/oidc/callback`
pub async fn callback(
    State(st): State<AppState>,
    headers: HeaderMap,
    peer: Option<axum::extract::ConnectInfo<std::net::SocketAddr>>,
    Query(p): Query<HashMap<String, String>>,
) -> Response {
    let ip = crate::http::ip(&peer);
    let (Some(o), Some(oidc)) = (st.oauth.as_ref(), st.oidc.as_ref()) else {
        return page_error(StatusCode::NOT_FOUND, "company sign-in is not configured");
    };
    let state = p.get("state").map(String::as_str).unwrap_or("");
    let login = match o.store().finish_login(state).await {
        Ok(Some(l)) => l,
        Ok(None) => {
            return page_error(
                StatusCode::BAD_REQUEST,
                "This sign-in has expired or was already used. Start again from your app.",
            )
        }
        Err(e) => return page_error(StatusCode::SERVICE_UNAVAILABLE, &e.to_string()),
    };
    let request: HashMap<String, String> = login.request.clone().into_iter().collect();
    let client = match crate::oauth::check_request(o, &request).await {
        Ok(c) => c,
        Err(r) => return *r,
    };
    if let Some(e) = p.get("error") {
        record_failure(&st, "", ip);
        let redirect = request
            .get("redirect_uri")
            .map(String::as_str)
            .unwrap_or("");
        let st = request.get("state").map(String::as_str).unwrap_or("");
        let why = format!("company sign-in failed: {e}");
        return crate::oauth::redirect_to(
            redirect,
            &[
                ("error", "access_denied"),
                ("error_description", &why),
                ("state", st),
            ],
        );
    }
    let code = p.get("code").map(String::as_str).unwrap_or("");
    let callback = callback_url(&o.base(&headers));
    let who = match oidc.finish(code, &login, &callback).await {
        Ok(w) => w,
        Err(e) => {
            record_failure(&st, "", ip);
            return page_error(StatusCode::UNAUTHORIZED, &e.to_string());
        }
    };
    // A company account whose principal is a person's username is that
    // person: their role limits carry over and the token is theirs.
    let person = match st.auth.user_store() {
        Some(users) => match person_for(users, &who.principal).await {
            Ok(u) => u,
            Err(e) => return page_error(StatusCode::SERVICE_UNAVAILABLE, &e.to_string()),
        },
        None => None,
    };
    if person.as_ref().is_some_and(|u| u.disabled) {
        record_failure(&st, &who.principal, ip);
        return page_error(
            StatusCode::FORBIDDEN,
            "this account is disabled; ask an administrator",
        );
    }
    let limits = person.as_ref().map(|u| u.scope());
    let signed_in = person
        .as_ref()
        .map_or(who.principal.as_str(), |u| u.username.as_str());
    st.auth.audit().sign_in(signed_in, "company sign-in", ip);
    crate::oauth::grant(
        o,
        &client,
        &request,
        crate::oauth::Grantee {
            // The person's own username, so principal and owner agree.
            principal: person
                .as_ref()
                .map_or(who.principal, |u| u.username.clone()),
            teams: who.teams,
            company: oidc.config().company,
            partitions: Vec::new(),
            read_only: limits.as_ref().is_some_and(|s| s.read_only),
            auditor: limits.as_ref().is_some_and(|s| s.auditor),
            owner: person.map(|u| u.username),
        },
    )
    .await
}

/// Record a refused company sign-in (`who`: the principal, when known).
fn record_failure(st: &AppState, who: &str, ip: Option<std::net::IpAddr>) {
    st.auth.audit().sign_in_failed(who, "company sign-in", ip);
}

/// The person a company principal belongs to: the username equal to it,
/// or else to its lowercase form (identity providers often vary the case
/// of an email address, and usernames are usually written in lowercase).
pub(crate) async fn person_for(
    users: &bamboo_storage::users::UserStore,
    principal: &str,
) -> bamboo_core::error::Result<Option<bamboo_storage::users::UserRecord>> {
    if let Some(u) = users.get(principal).await? {
        return Ok(Some(u));
    }
    let lower = principal.to_lowercase();
    if lower != principal {
        return users.get(&lower).await;
    }
    Ok(None)
}

#[cfg(test)]
mod person_tests {
    use super::person_for;
    use bamboo_storage::users::{NewUser, UserStore};
    use slatedb::object_store::memory::InMemory;
    use std::sync::Arc;

    #[tokio::test]
    async fn a_company_principal_finds_its_person_whatever_the_case() {
        let users = UserStore::new(Arc::new(InMemory::new()));
        users
            .create(NewUser {
                username: "dana@acme.example".into(),
                password: "correct horse battery".into(),
                ..NewUser::default()
            })
            .await
            .unwrap();
        for p in ["dana@acme.example", "Dana@Acme.Example"] {
            let u = person_for(&users, p).await.unwrap().unwrap();
            assert_eq!(u.username, "dana@acme.example", "{p}");
        }
        assert!(person_for(&users, "erin@acme.example")
            .await
            .unwrap()
            .is_none());
    }
}
