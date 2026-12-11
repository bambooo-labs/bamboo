// SPDX-License-Identifier: Elastic-2.0
//! People and their console sessions, stored in the bucket's catalog next
//! to the issued tokens.
//!
//! * `_catalog/users/{username}.json` — a person: display name, [`Role`],
//!   teams, company flag, disabled flag and an Argon2id password hash (PHC
//!   string with its own random salt). The password itself is never stored.
//!   Sign-in attempts are counted in the record before the password is
//!   checked, so every gateway sharing the bucket applies the same lockout,
//!   even to guesses sent in parallel: [`MAX_FAILED_LOGINS`] attempts without
//!   a success lock the account for [`LOCKOUT`].
//! * `_catalog/sessions/{id}.json` — a console session made by a password
//!   sign-in: the username, its expiry and a SHA-256 of the session secret.
//!   The session token (`bms_<16 hex id>_<48 hex secret>`) lives only in the
//!   browser's cookie.
//!
//! Every change is a conditional put on the record's ETag, retried a few
//! times, so concurrent gateways do not lose updates.

use crate::backend::map_os_err;
use crate::tokens::{ct_eq, hash_secret, random_hex};
use bamboo_core::error::{BambooError, Result};
use bamboo_core::model::{format_micros, now_micros, Micros, Role, ScopeSet};
use futures::TryStreamExt;
use serde::{Deserialize, Serialize};
use slatedb::object_store::path::Path;
use slatedb::object_store::{
    ObjectStore, ObjectStoreExt, PutMode, PutOptions, PutPayload, UpdateVersion,
};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

/// Folder of person records.
pub const USER_DIR: &str = "_catalog/users";
/// Folder of console session records.
pub const SESSION_DIR: &str = "_catalog/sessions";
/// Every session token starts with this.
pub const SESSION_PREFIX: &str = "bms_";
/// Written by refused sign-ins, so they cost the same as real ones.
const LOGIN_DECOY: &str = "_catalog/login-decoy.json";
/// Sign-in attempts since the last success that lock an account…
pub const MAX_FAILED_LOGINS: u32 = 5;
/// …and for how long.
pub const LOCKOUT: Duration = Duration::from_secs(15 * 60);
/// How long a console session lasts unless configured otherwise.
pub const DEFAULT_SESSION_TTL: Duration = Duration::from_secs(12 * 3600);
/// Longest new username, leaving room in agent-token names, which are
/// `<username>.<name>` and at most 64 characters.
pub const MAX_USERNAME_CHARS: usize = 32;
/// Shortest password accepted.
pub const MIN_PASSWORD_CHARS: usize = 12;
/// Longest password accepted (hashing cost grows with length).
pub const MAX_PASSWORD_BYTES: usize = 1024;

/// The result of a password sign-in.
#[derive(Clone, Debug, PartialEq)]
pub enum LoginOutcome {
    SignedIn(UserRecord),
    Refused {
        reason: LoginRefusal,
        /// This failed attempt locked the account.
        locked_now: bool,
    },
}

/// Why a password sign-in was refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoginRefusal {
    UnknownUser,
    Disabled,
    Locked,
    WrongPassword,
    /// Another attempt on the same account changed it first.
    Busy,
}

impl LoginRefusal {
    /// A short description for the audit trail.
    pub fn as_str(self) -> &'static str {
        match self {
            LoginRefusal::UnknownUser => "no such account",
            LoginRefusal::Disabled => "account disabled",
            LoginRefusal::Locked => "account locked",
            LoginRefusal::WrongPassword => "wrong password",
            LoginRefusal::Busy => "another attempt at the same time",
        }
    }
}
const ID_BYTES: usize = 8;
const SECRET_BYTES: usize = 24;
const SALT_BYTES: usize = 16;
const RETRIES: usize = 4;

/// A person who can sign in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserRecord {
    /// The sign-in name and the principal their memory is owned by.
    pub username: String,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub role: Role,
    #[serde(default)]
    pub teams: Vec<String>,
    #[serde(default)]
    pub company: bool,
    #[serde(default)]
    pub disabled: bool,
    /// Argon2id PHC string (`$argon2id$v=19$m=…,t=…,p=…$salt$hash`).
    pub password_hash: String,
    pub created_at: String,
    pub updated_at: String,
    /// Sign-in attempts since the last success or lockout (counted before
    /// the password is checked).
    #[serde(default)]
    pub failed_logins: u32,
    /// Sign-in is refused until then (microseconds since the epoch).
    #[serde(default)]
    pub locked_until: Option<Micros>,
}

/// What may be shown about a person: everything but the password hash.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct UserSummary {
    pub username: String,
    pub display_name: String,
    pub role: Role,
    pub teams: Vec<String>,
    pub company: bool,
    pub disabled: bool,
    pub locked: bool,
    pub created_at: String,
    pub updated_at: String,
}

impl UserRecord {
    /// The scopes this person acts with.
    pub fn scope(&self) -> ScopeSet {
        let mut s = ScopeSet::new(self.username.clone());
        s.teams = self.teams.iter().cloned().collect();
        s.company = self.company;
        self.role.apply(&mut s);
        s
    }

    /// Is sign-in locked at `now`?
    pub fn locked_at(&self, now: Micros) -> bool {
        self.locked_until.is_some_and(|t| t > now)
    }

    /// The record without its password hash.
    pub fn summary(&self) -> UserSummary {
        UserSummary {
            username: self.username.clone(),
            display_name: self.display_name.clone(),
            role: self.role,
            teams: self.teams.clone(),
            company: self.company,
            disabled: self.disabled,
            locked: self.locked_at(now_micros()),
            created_at: self.created_at.clone(),
            updated_at: self.updated_at.clone(),
        }
    }
}

/// A person to add.
#[derive(Clone, Debug, Default)]
pub struct NewUser {
    pub username: String,
    /// Defaults to the username.
    pub display_name: Option<String>,
    pub role: Role,
    pub teams: Vec<String>,
    pub company: bool,
    pub password: String,
}

/// A change to a person (`None` keeps the field).
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserChange {
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub role: Option<Role>,
    #[serde(default)]
    pub teams: Option<Vec<String>>,
    #[serde(default)]
    pub company: Option<bool>,
    #[serde(default)]
    pub disabled: Option<bool>,
}

/// Check a username: 1-32 letters, digits, `-`, `_`, `.` or `@`, and not
/// a name the server uses itself.
pub fn validate_username(name: &str) -> Result<()> {
    if !name_shape_ok(name) || name.len() > MAX_USERNAME_CHARS {
        return Err(BambooError::InvalidArgument(format!(
            "username `{name}` must be 1-{MAX_USERNAME_CHARS} letters, digits, `-`, `_`, `.` or `@`"
        )));
    }
    if ["system", "bamboo", "anonymous"].contains(&name.to_ascii_lowercase().as_str()) {
        return Err(BambooError::InvalidArgument(format!(
            "username `{name}` is reserved"
        )));
    }
    Ok(())
}

/// Could `name` be a stored username? Looser than [`validate_username`]
/// on length, so records made with an older limit are still found.
fn name_shape_ok(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '@'))
        && !name.starts_with('.')
}

fn validate_teams(teams: &[String]) -> Result<()> {
    for t in teams {
        crate::tokens::validate_label("team", t)?;
    }
    Ok(())
}

/// Check a new password's length (the only rule: long passphrases beat
/// composition rules).
pub fn validate_password(password: &str) -> Result<()> {
    if password.chars().count() < MIN_PASSWORD_CHARS {
        return Err(BambooError::InvalidArgument(format!(
            "passwords need at least {MIN_PASSWORD_CHARS} characters"
        )));
    }
    if password.len() > MAX_PASSWORD_BYTES {
        return Err(BambooError::InvalidArgument(format!(
            "passwords may be at most {MAX_PASSWORD_BYTES} bytes"
        )));
    }
    Ok(())
}

/// Hash a password with Argon2id (default parameters: 19 MiB, 2 passes) and
/// a fresh 16-byte random salt, as a PHC string.
pub fn hash_password(password: &str) -> Result<String> {
    use argon2::password_hash::{PasswordHasher, SaltString};
    use ring::rand::SecureRandom;
    let mut salt = [0u8; SALT_BYTES];
    ring::rand::SystemRandom::new()
        .fill(&mut salt)
        .map_err(|_| BambooError::Internal("system random number generator failed".into()))?;
    let salt = SaltString::encode_b64(&salt)
        .map_err(|e| BambooError::Internal(format!("password salt: {e}")))?;
    argon2::Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map(|h| h.to_string())
        .map_err(|e| BambooError::Internal(format!("password hashing failed: {e}")))
}

/// Check a password against a PHC string. The hash comparison is constant
/// time; an unreadable hash never matches.
pub fn verify_password(password: &str, phc: &str) -> bool {
    use argon2::password_hash::{PasswordHash, PasswordVerifier};
    if password.len() > MAX_PASSWORD_BYTES {
        return false;
    }
    PasswordHash::new(phc).is_ok_and(|h| {
        argon2::Argon2::default()
            .verify_password(password.as_bytes(), &h)
            .is_ok()
    })
}

/// A hash of a random password, verified against when there is no real
/// one, so an unknown, disabled or locked account takes as long to refuse
/// as a wrong password.
fn decoy_hash() -> &'static str {
    static DECOY: OnceLock<String> = OnceLock::new();
    DECOY.get_or_init(|| {
        random_hex(16)
            .and_then(|p| hash_password(&p))
            .unwrap_or_default()
    })
}

fn user_path(name: &str) -> Path {
    Path::from(format!("{USER_DIR}/{name}.json"))
}

fn session_path(id: &str) -> Path {
    Path::from(format!("{SESSION_DIR}/{id}.json"))
}

async fn get_json<T: serde::de::DeserializeOwned>(
    store: &dyn ObjectStore,
    path: &Path,
) -> Result<Option<(T, Option<String>)>> {
    match store.get(path).await {
        Ok(r) => {
            let etag = r.meta.e_tag.clone();
            let bytes = r.bytes().await.map_err(map_os_err)?;
            Ok(Some((serde_json::from_slice(&bytes)?, etag)))
        }
        Err(slatedb::object_store::Error::NotFound { .. }) => Ok(None),
        Err(e) => Err(map_os_err(e)),
    }
}

/// Write `value` over the version `etag`; `Ok(false)` if someone else
/// changed it first.
async fn put_if<T: Serialize>(
    store: &dyn ObjectStore,
    path: &Path,
    value: &T,
    etag: Option<String>,
) -> Result<bool> {
    let body = PutPayload::from(serde_json::to_vec_pretty(value)?);
    let opts = PutOptions::from(PutMode::Update(UpdateVersion {
        e_tag: etag,
        version: None,
    }));
    match store.put_opts(path, body, opts).await {
        Ok(_) => Ok(true),
        Err(slatedb::object_store::Error::Precondition { .. }) => Ok(false),
        Err(e) => Err(map_os_err(e)),
    }
}

async fn list_names(store: &dyn ObjectStore, dir: &str) -> Result<Vec<String>> {
    let metas: Vec<_> = store
        .list(Some(&Path::from(dir)))
        .try_collect()
        .await
        .map_err(map_os_err)?;
    Ok(metas
        .into_iter()
        .filter_map(|m| {
            m.location
                .filename()
                .and_then(|f| f.strip_suffix(".json"))
                .map(str::to_string)
        })
        .collect())
}

/// Reads and writes `_catalog/users/`.
#[derive(Clone, Debug)]
pub struct UserStore {
    store: Arc<dyn ObjectStore>,
}

impl UserStore {
    pub fn new(store: Arc<dyn ObjectStore>) -> Self {
        UserStore { store }
    }

    /// Add a person. Fails if the username is taken.
    pub async fn create(&self, nu: NewUser) -> Result<UserRecord> {
        validate_username(&nu.username)?;
        validate_teams(&nu.teams)?;
        validate_password(&nu.password)?;
        let now = format_micros(now_micros());
        let display_name = nu
            .display_name
            .map(|d| d.trim().to_string())
            .filter(|d| !d.is_empty())
            .unwrap_or_else(|| nu.username.clone());
        let rec = UserRecord {
            username: nu.username,
            display_name,
            role: nu.role,
            teams: nu.teams,
            company: nu.company,
            disabled: false,
            password_hash: hash_password(&nu.password)?,
            created_at: now.clone(),
            updated_at: now,
            failed_logins: 0,
            locked_until: None,
        };
        let body = PutPayload::from(serde_json::to_vec_pretty(&rec)?);
        match self
            .store
            .put_opts(
                &user_path(&rec.username),
                body,
                PutOptions::from(PutMode::Create),
            )
            .await
        {
            Ok(_) => Ok(rec),
            Err(slatedb::object_store::Error::AlreadyExists { .. }) => Err(
                BambooError::Constraint(format!("user `{}` already exists", rec.username)),
            ),
            Err(e) => Err(map_os_err(e)),
        }
    }

    /// The person called `username`, if any.
    pub async fn get(&self, username: &str) -> Result<Option<UserRecord>> {
        if !name_shape_ok(username) {
            return Ok(None);
        }
        Ok(get_json(self.store.as_ref(), &user_path(username))
            .await?
            .map(|(r, _)| r))
    }

    /// Everyone, by username.
    pub async fn list(&self) -> Result<Vec<UserRecord>> {
        let mut out = Vec::new();
        for name in list_names(self.store.as_ref(), USER_DIR).await? {
            if let Some(r) = self.get(&name).await? {
                out.push(r);
            }
        }
        out.sort_by(|a, b| a.username.cmp(&b.username));
        Ok(out)
    }

    /// Apply `f` to the stored record with a conditional update (retried
    /// when another gateway changed it first). `f` may refuse.
    pub async fn update<F>(&self, username: &str, mut f: F) -> Result<UserRecord>
    where
        F: FnMut(&mut UserRecord) -> Result<()>,
    {
        let path = user_path(username);
        for _ in 0..RETRIES {
            let Some((mut rec, etag)) = get_json::<UserRecord>(self.store.as_ref(), &path).await?
            else {
                return Err(BambooError::NotFound(format!("no user `{username}`")));
            };
            f(&mut rec)?;
            rec.updated_at = format_micros(now_micros());
            if put_if(self.store.as_ref(), &path, &rec, etag).await? {
                return Ok(rec);
            }
        }
        Err(BambooError::Unavailable(format!(
            "user `{username}` is being changed concurrently"
        )))
    }

    /// Change a person's name, role, teams, company flag or disabled flag.
    pub async fn change(&self, username: &str, c: &UserChange) -> Result<UserRecord> {
        if let Some(t) = &c.teams {
            validate_teams(t)?;
        }
        self.update(username, |r| {
            if let Some(d) = &c.display_name {
                let d = d.trim();
                r.display_name = if d.is_empty() {
                    r.username.clone()
                } else {
                    d.to_string()
                };
            }
            if let Some(role) = c.role {
                r.role = role;
            }
            if let Some(t) = &c.teams {
                r.teams.clone_from(t);
            }
            if let Some(company) = c.company {
                r.company = company;
            }
            if let Some(d) = c.disabled {
                r.disabled = d;
            }
            Ok(())
        })
        .await
    }

    /// Set a new password (also clears a lockout).
    pub async fn set_password(&self, username: &str, password: &str) -> Result<UserRecord> {
        validate_password(password)?;
        let hash = hash_password(password)?;
        self.update(username, |r| {
            r.password_hash.clone_from(&hash);
            r.failed_logins = 0;
            r.locked_until = None;
            Ok(())
        })
        .await
    }

    /// Check a sign-in. `Ok(None)` for every refusal — unknown user, wrong
    /// password, disabled or locked account.
    ///
    /// Each attempt on a usable account first takes one try from the
    /// account's budget with a conditional write, and only then checks the
    /// password, so parallel guesses (from many addresses) still get at
    /// most [`MAX_FAILED_LOGINS`] checks per [`LOCKOUT`]. A refusal that
    /// takes no try writes a decoy object instead, so every attempt costs
    /// one bucket read, one bucket write and one Argon2 verification, and
    /// timing does not show whether the account exists.
    pub async fn login(&self, username: &str, password: &str) -> Result<Option<UserRecord>> {
        self.login_at(username, password, now_micros()).await
    }

    /// [`UserStore::login`] at a given time (tests).
    pub async fn login_at(
        &self,
        username: &str,
        password: &str,
        now: Micros,
    ) -> Result<Option<UserRecord>> {
        Ok(
            match self.login_checked_at(username, password, now).await? {
                LoginOutcome::SignedIn(u) => Some(u),
                LoginOutcome::Refused { .. } => None,
            },
        )
    }

    /// [`UserStore::login`], saying why a sign-in was refused and whether
    /// this attempt locked the account (for the audit trail; the person is
    /// told the same thing whatever the reason).
    pub async fn login_checked(&self, username: &str, password: &str) -> Result<LoginOutcome> {
        self.login_checked_at(username, password, now_micros())
            .await
    }

    /// [`UserStore::login_checked`] at a given time (tests).
    pub async fn login_checked_at(
        &self,
        username: &str,
        password: &str,
        now: Micros,
    ) -> Result<LoginOutcome> {
        let current = if name_shape_ok(username) {
            get_json::<UserRecord>(self.store.as_ref(), &user_path(username)).await?
        } else {
            None
        };
        let refused = |reason| LoginOutcome::Refused {
            reason,
            locked_now: false,
        };
        let (taken, early) = match current {
            Some((rec, etag)) if !rec.disabled && !rec.locked_at(now) => {
                let t = self.take_try(rec, etag, now).await?;
                let busy = t.is_none().then_some(LoginRefusal::Busy);
                (t, busy)
            }
            other => {
                self.touch_decoy(now).await?;
                let why = match other {
                    None => LoginRefusal::UnknownUser,
                    Some((r, _)) if r.disabled => LoginRefusal::Disabled,
                    Some(_) => LoginRefusal::Locked,
                };
                (None, Some(why))
            }
        };
        let phc = taken
            .as_ref()
            .map_or(decoy_hash(), |r| r.password_hash.as_str());
        let right = verify_password(password, phc);
        if let Some(why) = early {
            return Ok(refused(why));
        }
        let Some(taken) = taken else {
            return Ok(refused(LoginRefusal::Busy));
        };
        if !right {
            return Ok(LoginOutcome::Refused {
                reason: LoginRefusal::WrongPassword,
                locked_now: taken.locked_at(now),
            });
        }
        // Right password: start the count again. Re-read inside the
        // conditional update, so a person disabled meanwhile is refused.
        match self
            .update(username, |r| {
                if r.disabled {
                    return Err(BambooError::Unauthenticated("disabled".into()));
                }
                r.failed_logins = 0;
                r.locked_until = None;
                Ok(())
            })
            .await
        {
            Ok(r) => Ok(LoginOutcome::SignedIn(r)),
            Err(BambooError::Unauthenticated(_)) => Ok(refused(LoginRefusal::Disabled)),
            Err(BambooError::NotFound(_)) => Ok(refused(LoginRefusal::UnknownUser)),
            Err(e) => Err(e),
        }
    }

    /// Count one sign-in attempt on `rec` (read at version `etag`), locking
    /// the account when it reaches [`MAX_FAILED_LOGINS`]. One conditional
    /// put and no retry: `None` if another attempt changed the record first
    /// (that attempt is refused; the person can simply try again).
    async fn take_try(
        &self,
        mut rec: UserRecord,
        etag: Option<String>,
        now: Micros,
    ) -> Result<Option<UserRecord>> {
        rec.failed_logins += 1;
        if rec.failed_logins >= MAX_FAILED_LOGINS {
            let lockout = i64::try_from(LOCKOUT.as_micros()).unwrap_or(i64::MAX);
            rec.failed_logins = 0;
            rec.locked_until = Some(now.saturating_add(lockout));
        }
        rec.updated_at = format_micros(now_micros());
        let path = user_path(&rec.username);
        Ok(put_if(self.store.as_ref(), &path, &rec, etag)
            .await?
            .then_some(rec))
    }

    /// The write a refused sign-in does in place of [`UserStore::take_try`].
    async fn touch_decoy(&self, now: Micros) -> Result<()> {
        let body = PutPayload::from(serde_json::to_vec_pretty(
            &serde_json::json!({ "at": now }),
        )?);
        self.store
            .put(&Path::from(LOGIN_DECOY), body)
            .await
            .map(|_| ())
            .map_err(map_os_err)
    }
}

/// A console session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRecord {
    pub id: String,
    pub username: String,
    /// Hex SHA-256 of the secret part.
    pub secret_sha256: String,
    pub created_at: Micros,
    pub expires_at: Micros,
    #[serde(default)]
    pub ended_at: Option<Micros>,
}

impl SessionRecord {
    /// Usable at `now`: not ended and not expired.
    pub fn active_at(&self, now: Micros) -> bool {
        self.ended_at.is_none() && now < self.expires_at
    }
}

/// Split `bms_{id}_{secret}`; `None` if it is not a session token.
pub fn parse_session(token: &str) -> Option<(&str, &str)> {
    let rest = token.strip_prefix(SESSION_PREFIX)?;
    let (id, secret) = rest.split_once('_')?;
    let is_hex = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_hexdigit());
    (is_hex(id, ID_BYTES * 2) && is_hex(secret, SECRET_BYTES * 2)).then_some((id, secret))
}

/// Reads and writes `_catalog/sessions/`.
#[derive(Clone, Debug)]
pub struct SessionStore {
    store: Arc<dyn ObjectStore>,
}

impl SessionStore {
    pub fn new(store: Arc<dyn ObjectStore>) -> Self {
        SessionStore { store }
    }

    /// Start a session for `username` lasting `ttl`; returns the token
    /// (shown once, for the cookie) and the record.
    pub async fn create(&self, username: &str, ttl: Duration) -> Result<(String, SessionRecord)> {
        let id = random_hex(ID_BYTES)?;
        let secret = random_hex(SECRET_BYTES)?;
        let now = now_micros();
        let rec = SessionRecord {
            id: id.clone(),
            username: username.to_string(),
            secret_sha256: hash_secret(&secret),
            created_at: now,
            expires_at: now.saturating_add(i64::try_from(ttl.as_micros()).unwrap_or(i64::MAX)),
            ended_at: None,
        };
        let body = PutPayload::from(serde_json::to_vec_pretty(&rec)?);
        self.store
            .put_opts(&session_path(&id), body, PutOptions::from(PutMode::Create))
            .await
            .map_err(map_os_err)?;
        Ok((format!("{SESSION_PREFIX}{id}_{secret}"), rec))
    }

    /// The stored record with this id (active or not).
    pub async fn get(&self, id: &str) -> Result<Option<SessionRecord>> {
        if !id.bytes().all(|b| b.is_ascii_hexdigit()) || id.len() != ID_BYTES * 2 {
            return Ok(None);
        }
        Ok(get_json(self.store.as_ref(), &session_path(id))
            .await?
            .map(|(r, _)| r))
    }

    /// Does `token` belong to `rec`, and is the session active at `now`?
    pub fn matches(rec: &SessionRecord, token: &str, now: Micros) -> bool {
        parse_session(token).is_some_and(|(id, secret)| {
            rec.id == id && rec.active_at(now) && ct_eq(&rec.secret_sha256, &hash_secret(secret))
        })
    }

    /// The active session for `token`, if any.
    pub async fn verify(&self, token: &str) -> Result<Option<SessionRecord>> {
        let Some((id, _)) = parse_session(token) else {
            return Ok(None);
        };
        let now = now_micros();
        Ok(self.get(id).await?.filter(|r| Self::matches(r, token, now)))
    }

    /// End a session by id (signing out). `false` if there was none.
    pub async fn end(&self, id: &str) -> Result<bool> {
        let path = session_path(id);
        for _ in 0..RETRIES {
            let Some((mut rec, etag)) =
                get_json::<SessionRecord>(self.store.as_ref(), &path).await?
            else {
                return Ok(false);
            };
            if rec.ended_at.is_some() {
                return Ok(true);
            }
            rec.ended_at = Some(now_micros());
            if put_if(self.store.as_ref(), &path, &rec, etag).await? {
                return Ok(true);
            }
        }
        Err(BambooError::Unavailable(format!(
            "session `{id}` is being changed concurrently"
        )))
    }

    /// Every stored session.
    pub async fn list(&self) -> Result<Vec<SessionRecord>> {
        let mut out = Vec::new();
        for id in list_names(self.store.as_ref(), SESSION_DIR).await? {
            if let Some(r) = self.get(&id).await? {
                out.push(r);
            }
        }
        Ok(out)
    }

    /// End every active session of `username`; returns their ids.
    pub async fn end_all(&self, username: &str) -> Result<Vec<String>> {
        let now = now_micros();
        let mut ended = Vec::new();
        for r in self.list().await? {
            if r.username == username && r.active_at(now) && self.end(&r.id).await? {
                ended.push(r.id);
            }
        }
        Ok(ended)
    }

    /// Delete sessions that ended or expired before `now`; returns how many.
    pub async fn sweep(&self, now: Micros) -> Result<usize> {
        let mut n = 0;
        for r in self.list().await? {
            if !r.active_at(now) {
                match self.store.delete(&session_path(&r.id)).await {
                    Ok(()) | Err(slatedb::object_store::Error::NotFound { .. }) => n += 1,
                    Err(e) => return Err(map_os_err(e)),
                }
            }
        }
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slatedb::object_store::memory::InMemory;

    const PW: &str = "correct horse battery";

    fn stores() -> (UserStore, SessionStore) {
        let os: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        (UserStore::new(os.clone()), SessionStore::new(os))
    }

    fn ana() -> NewUser {
        NewUser {
            username: "ana".into(),
            display_name: Some("Ana Lima".into()),
            role: Role::Member,
            teams: vec!["sre".into()],
            company: true,
            password: PW.into(),
        }
    }

    #[test]
    fn hashes_are_salted_argon2id_and_verify() {
        let a = hash_password(PW).unwrap();
        let b = hash_password(PW).unwrap();
        assert!(a.starts_with("$argon2id$v=19$"), "{a}");
        assert_ne!(a, b, "each hash has its own salt");
        assert!(verify_password(PW, &a) && verify_password(PW, &b));
        assert!(!verify_password("wrong horse battery", &a));
        assert!(!verify_password(PW, "not a hash"));
        assert!(!verify_password(&"x".repeat(MAX_PASSWORD_BYTES + 1), &a));
        assert!(!a.contains(PW));
    }

    #[test]
    fn names_and_passwords_are_checked() {
        for ok in ["ana", "ana.lima@corp", "a-b_c"] {
            validate_username(ok).unwrap();
        }
        for bad in [
            "",
            "has space",
            "a/b",
            ".hidden",
            "System",
            "anonymous",
            &"x".repeat(MAX_USERNAME_CHARS + 1),
        ] {
            assert!(validate_username(bad).is_err(), "{bad:?}");
        }
        validate_username(&"x".repeat(MAX_USERNAME_CHARS)).unwrap();
        assert!(validate_password("short").is_err());
        assert!(validate_password(&"p".repeat(MAX_PASSWORD_BYTES + 1)).is_err());
        validate_password(PW).unwrap();
    }

    #[tokio::test]
    async fn create_get_list_change() {
        let (u, _) = stores();
        let r = u.create(ana()).await.unwrap();
        assert_eq!(r.display_name, "Ana Lima");
        assert!(matches!(
            u.create(ana()).await,
            Err(BambooError::Constraint(_))
        ));
        u.create(NewUser {
            username: "ben".into(),
            role: Role::Auditor,
            password: PW.into(),
            ..NewUser::default()
        })
        .await
        .unwrap();
        let all = u.list().await.unwrap();
        assert_eq!(
            all.iter().map(|r| r.username.as_str()).collect::<Vec<_>>(),
            ["ana", "ben"]
        );
        assert_eq!(all[1].display_name, "ben");
        // The password is never stored.
        let raw = u
            .store
            .get(&user_path("ana"))
            .await
            .unwrap()
            .bytes()
            .await
            .unwrap();
        assert!(!String::from_utf8_lossy(&raw).contains(PW));
        assert!(!serde_json::to_string(&r.summary())
            .unwrap()
            .contains("argon2"));

        let s = r.scope();
        assert!(s.company && s.teams.contains("sre") && !s.admin && !s.read_only);
        let c = u
            .change(
                "ana",
                &UserChange {
                    role: Some(Role::ReadOnly),
                    teams: Some(vec!["ops".into()]),
                    display_name: Some(" ".into()),
                    company: Some(false),
                    disabled: Some(true),
                },
            )
            .await
            .unwrap();
        assert_eq!(c.display_name, "ana");
        assert!(c.disabled && !c.company && c.scope().read_only);
        assert_eq!(c.teams, vec!["ops"]);
        assert!(u
            .change(
                "ana",
                &UserChange {
                    teams: Some(vec!["bad team".into()]),
                    ..UserChange::default()
                }
            )
            .await
            .is_err());
        assert!(matches!(
            u.change("nobody", &UserChange::default()).await,
            Err(BambooError::NotFound(_))
        ));
        assert!(u.get("../etc").await.unwrap().is_none());
        assert!(u
            .create(NewUser {
                username: "weak".into(),
                password: "123".into(),
                ..NewUser::default()
            })
            .await
            .is_err());
    }

    #[tokio::test]
    async fn sign_in_locks_after_five_failures_for_fifteen_minutes() {
        let (u, _) = stores();
        u.create(ana()).await.unwrap();
        let t0 = now_micros();
        assert!(u.login_at("ana", PW, t0).await.unwrap().is_some());
        // Unknown user and wrong password look the same.
        assert!(u.login_at("nobody", PW, t0).await.unwrap().is_none());
        for _ in 0..4 {
            assert!(u
                .login_at("ana", "wrong password!", t0)
                .await
                .unwrap()
                .is_none());
        }
        assert_eq!(u.get("ana").await.unwrap().unwrap().failed_logins, 4);
        // A success resets the count.
        assert!(u.login_at("ana", PW, t0).await.unwrap().is_some());
        assert_eq!(u.get("ana").await.unwrap().unwrap().failed_logins, 0);
        for _ in 0..MAX_FAILED_LOGINS {
            assert!(u
                .login_at("ana", "wrong password!", t0)
                .await
                .unwrap()
                .is_none());
        }
        let r = u.get("ana").await.unwrap().unwrap();
        assert!(r.locked_at(t0) && r.summary().locked);
        // Locked: even the right password is refused, without extending the lock.
        let minute = 60_000_000;
        assert!(u.login_at("ana", PW, t0 + minute).await.unwrap().is_none());
        assert!(u
            .login_at("ana", "wrong password!", t0 + minute)
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            u.get("ana").await.unwrap().unwrap().locked_until,
            r.locked_until
        );
        assert!(u
            .login_at("ana", PW, t0 + 14 * minute)
            .await
            .unwrap()
            .is_none());
        // After 15 minutes the account opens again.
        assert!(u
            .login_at("ana", PW, t0 + 15 * minute + 1)
            .await
            .unwrap()
            .is_some());
        assert!(u.get("ana").await.unwrap().unwrap().locked_until.is_none());

        // A password reset clears a lockout; disabled people cannot sign in.
        for _ in 0..MAX_FAILED_LOGINS {
            u.login_at("ana", "wrong password!", t0).await.unwrap();
        }
        u.set_password("ana", "a brand new passphrase")
            .await
            .unwrap();
        assert!(u.login_at("ana", PW, t0).await.unwrap().is_none());
        assert!(u
            .login_at("ana", "a brand new passphrase", t0)
            .await
            .unwrap()
            .is_some());
        u.change(
            "ana",
            &UserChange {
                disabled: Some(true),
                ..UserChange::default()
            },
        )
        .await
        .unwrap();
        assert!(u
            .login_at("ana", "a brand new passphrase", t0)
            .await
            .unwrap()
            .is_none());
        assert!(u.set_password("ana", "short").await.is_err());
    }

    #[tokio::test]
    async fn an_attempt_that_read_an_unlocked_record_is_not_checked_after_a_lock() {
        let (u, _) = stores();
        u.create(ana()).await.unwrap();
        let t0 = now_micros();
        // One attempt reads the record while the account is still open…
        let (stale, etag) = get_json::<UserRecord>(u.store.as_ref(), &user_path("ana"))
            .await
            .unwrap()
            .unwrap();
        // …while parallel guesses lock it.
        for _ in 0..MAX_FAILED_LOGINS {
            assert!(u
                .login_at("ana", "wrong password!", t0)
                .await
                .unwrap()
                .is_none());
        }
        assert!(u.get("ana").await.unwrap().unwrap().locked_at(t0));
        // The slow attempt cannot take a try from the old version, so its
        // password is never checked, right or wrong.
        assert!(u.take_try(stale, etag, t0).await.unwrap().is_none());
        assert!(u.login_at("ana", PW, t0).await.unwrap().is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn a_burst_of_parallel_guesses_is_counted() {
        let (u, _) = stores();
        u.create(ana()).await.unwrap();
        let t0 = now_micros();
        let mut tasks = Vec::new();
        for _ in 0..40 {
            let u = u.clone();
            tasks.push(tokio::spawn(async move {
                u.login_at("ana", "wrong password!", t0).await
            }));
        }
        for t in tasks {
            // Conflicting attempts are refused, never an error.
            assert!(t.await.unwrap().unwrap().is_none());
        }
        let r = u.get("ana").await.unwrap().unwrap();
        assert!(r.locked_at(t0) || r.failed_logins > 0, "{r:?}");
    }

    #[tokio::test]
    async fn refusals_do_the_same_bucket_work_as_attempts() {
        let (u, _) = stores();
        // An unknown name writes the decoy, like a real attempt writes the
        // person's record.
        assert!(u
            .login_at("nobody", PW, now_micros())
            .await
            .unwrap()
            .is_none());
        assert!(u
            .login_at("../x", PW, now_micros())
            .await
            .unwrap()
            .is_none());
        assert!(u.store.head(&Path::from(LOGIN_DECOY)).await.is_ok());
        // The decoy is not a person.
        assert!(u.list().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn sessions_expire_and_end() {
        let (_, s) = stores();
        let (tok, rec) = s.create("ana", Duration::from_secs(3600)).await.unwrap();
        assert!(tok.starts_with(SESSION_PREFIX));
        assert!(parse_session(&tok).is_some());
        assert!(parse_session("bmb_x_y").is_none());
        assert_eq!(s.verify(&tok).await.unwrap().unwrap().username, "ana");
        assert!(SessionStore::matches(&rec, &tok, rec.created_at));
        assert!(!SessionStore::matches(&rec, &tok, rec.expires_at));
        let mut wrong = tok.clone();
        let last = wrong.pop().unwrap();
        wrong.push(if last == '0' { '1' } else { '0' });
        assert!(s.verify(&wrong).await.unwrap().is_none());
        assert!(s.verify("nope").await.unwrap().is_none());
        assert!(s.get("zz").await.unwrap().is_none());

        // Sign-out ends it; ending again is fine.
        assert!(s.end(&rec.id).await.unwrap());
        assert!(s.end(&rec.id).await.unwrap());
        assert!(!s.end("0000000000000000").await.unwrap());
        assert!(s.verify(&tok).await.unwrap().is_none());

        // An expired session no longer verifies; sweeping removes both.
        let (old, _) = s.create("ana", Duration::ZERO).await.unwrap();
        assert!(s.verify(&old).await.unwrap().is_none());
        let (t1, _) = s.create("ana", Duration::from_secs(60)).await.unwrap();
        let (t2, _) = s.create("ben", Duration::from_secs(60)).await.unwrap();
        assert_eq!(s.end_all("ana").await.unwrap().len(), 1);
        assert!(s.verify(&t1).await.unwrap().is_none());
        assert!(s.verify(&t2).await.unwrap().is_some());
        assert_eq!(s.sweep(now_micros()).await.unwrap(), 3);
        assert_eq!(s.list().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn refusals_say_why_and_when_an_account_locks() {
        let (users, _) = stores();
        users.create(ana()).await.unwrap();
        let now = now_micros();
        let why = |o: LoginOutcome| match o {
            LoginOutcome::Refused { reason, locked_now } => (reason, locked_now),
            LoginOutcome::SignedIn(_) => panic!("signed in"),
        };
        assert_eq!(
            why(users.login_checked_at("nobody", PW, now).await.unwrap()),
            (LoginRefusal::UnknownUser, false)
        );
        for i in 1..MAX_FAILED_LOGINS {
            assert_eq!(
                why(users.login_checked_at("ana", "wrong", now).await.unwrap()),
                (LoginRefusal::WrongPassword, false),
                "attempt {i}"
            );
        }
        // The fifth failure locks the account; later attempts are refused
        // as locked, even with the right password.
        assert_eq!(
            why(users.login_checked_at("ana", "wrong", now).await.unwrap()),
            (LoginRefusal::WrongPassword, true)
        );
        assert_eq!(
            why(users.login_checked_at("ana", PW, now).await.unwrap()),
            (LoginRefusal::Locked, false)
        );
        let later = now + i64::try_from(LOCKOUT.as_micros()).unwrap() + 1;
        assert!(matches!(
            users.login_checked("ana", PW).await.unwrap(),
            LoginOutcome::Refused { .. }
        ));
        assert!(matches!(
            users.login_checked_at("ana", PW, later).await.unwrap(),
            LoginOutcome::SignedIn(u) if u.username == "ana"
        ));
        users
            .change(
                "ana",
                &UserChange {
                    disabled: Some(true),
                    ..UserChange::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(
            why(users.login_checked_at("ana", PW, later).await.unwrap()),
            (LoginRefusal::Disabled, false)
        );
        for r in [
            LoginRefusal::UnknownUser,
            LoginRefusal::Disabled,
            LoginRefusal::Locked,
            LoginRefusal::WrongPassword,
            LoginRefusal::Busy,
        ] {
            assert!(!r.as_str().is_empty());
        }
    }
}
