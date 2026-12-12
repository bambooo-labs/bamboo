// SPDX-License-Identifier: Elastic-2.0
//! Domain records persisted in SlateDB plus fixed-width value codecs.

use crate::error::{BambooError, Result};
use crate::id::ObjectId;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

/// Microseconds since the Unix epoch (UTC).
pub type Micros = i64;

/// Current wall-clock time in microseconds.
pub fn now_micros() -> Micros {
    chrono::Utc::now().timestamp_micros()
}

/// Parse an RFC 3339 timestamp into microseconds.
pub fn parse_rfc3339(s: &str) -> Result<Micros> {
    chrono::DateTime::parse_from_rfc3339(s)
        .map(|d| d.timestamp_micros())
        .map_err(|e| BambooError::InvalidArgument(format!("invalid RFC 3339 timestamp `{s}`: {e}")))
}

/// Format microseconds as an RFC 3339 UTC timestamp.
pub fn format_micros(m: Micros) -> String {
    match chrono::DateTime::from_timestamp_micros(m) {
        Some(d) => d.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true),
        None => m.to_string(),
    }
}

/// Dynamically typed property value.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub enum Value {
    #[default]
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    String(String),
    List(Vec<Value>),
    Map(BTreeMap<String, Value>),
}

impl Value {
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::String(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Int(i) => Some(*i as f64),
            Value::Float(f) => Some(*f),
            _ => None,
        }
    }

    pub fn type_name(&self) -> &'static str {
        match self {
            Value::Null => "NULL",
            Value::Bool(_) => "BOOLEAN",
            Value::Int(_) => "INTEGER",
            Value::Float(_) => "FLOAT",
            Value::String(_) => "STRING",
            Value::List(_) => "LIST",
            Value::Map(_) => "MAP",
        }
    }

    /// Convert to JSON for wire output.
    pub fn to_json(&self) -> serde_json::Value {
        match self {
            Value::Null => serde_json::Value::Null,
            Value::Bool(b) => serde_json::Value::Bool(*b),
            Value::Int(i) => serde_json::Value::from(*i),
            Value::Float(f) => serde_json::Number::from_f64(*f)
                .map(serde_json::Value::Number)
                .unwrap_or(serde_json::Value::Null),
            Value::String(s) => serde_json::Value::String(s.clone()),
            Value::List(l) => serde_json::Value::Array(l.iter().map(Value::to_json).collect()),
            Value::Map(m) => {
                serde_json::Value::Object(m.iter().map(|(k, v)| (k.clone(), v.to_json())).collect())
            }
        }
    }

    /// Convert from JSON (used for `$parameters`).
    pub fn from_json(j: &serde_json::Value) -> Value {
        match j {
            serde_json::Value::Null => Value::Null,
            serde_json::Value::Bool(b) => Value::Bool(*b),
            serde_json::Value::Number(n) => match n.as_i64() {
                Some(i) => Value::Int(i),
                None => Value::Float(n.as_f64().unwrap_or(f64::NAN)),
            },
            serde_json::Value::String(s) => Value::String(s.clone()),
            serde_json::Value::Array(a) => Value::List(a.iter().map(Value::from_json).collect()),
            serde_json::Value::Object(o) => Value::Map(
                o.iter()
                    .map(|(k, v)| (k.clone(), Value::from_json(v)))
                    .collect(),
            ),
        }
    }
}

/// Who may read an object.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub enum Visibility {
    /// Only the owning principal.
    #[default]
    Private,
    /// Members of `team:<id>` (and the owner).
    Team(String),
    /// Everyone with company scope (and the owner).
    Company,
}

impl Visibility {
    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "private" => Ok(Visibility::Private),
            "company" => Ok(Visibility::Company),
            _ => match s.strip_prefix("team:") {
                Some(t) if !t.is_empty() && !t.contains('/') => Ok(Visibility::Team(t.to_string())),
                _ => Err(BambooError::InvalidArgument(format!(
                    "invalid visibility `{s}` (expected private | team:<id> | company)"
                ))),
            },
        }
    }
}

impl fmt::Display for Visibility {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Visibility::Private => f.write_str("private"),
            Visibility::Team(t) => write!(f, "team:{t}"),
            Visibility::Company => f.write_str("company"),
        }
    }
}

impl Serialize for Visibility {
    fn serialize<S: Serializer>(&self, s: S) -> std::result::Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Visibility {
    fn deserialize<D: Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Visibility::parse(&s).map_err(serde::de::Error::custom)
    }
}

/// The authenticated caller's read/write scopes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScopeSet {
    pub principal: String,
    pub teams: BTreeSet<String>,
    pub company: bool,
    /// Administrative callers bypass visibility (used by `bamboo inspect`).
    pub admin: bool,
    /// Parent teams of `teams`, from the organisation's team tree: their
    /// memories are readable, but publishing to them needs membership.
    #[serde(default)]
    pub inherited: BTreeSet<String>,
    /// Read-only callers may read, but the engine refuses every write.
    #[serde(default)]
    pub read_only: bool,
    /// Auditors may read the audit trail (every entry) and nothing else.
    #[serde(default)]
    pub auditor: bool,
    /// Memories shared with this principal by name, and the right each
    /// share grants. Loaded from the partition for every statement (see
    /// `bamboo_engine::share`); never taken from a token or a request.
    #[serde(skip)]
    pub shared: BTreeMap<ObjectId, ShareRight>,
}

impl ScopeSet {
    pub fn new(principal: impl Into<String>) -> Self {
        ScopeSet {
            principal: principal.into(),
            teams: BTreeSet::new(),
            company: false,
            admin: false,
            inherited: BTreeSet::new(),
            read_only: false,
            auditor: false,
            shared: BTreeMap::new(),
        }
    }

    pub fn with_team(mut self, t: impl Into<String>) -> Self {
        self.teams.insert(t.into());
        self
    }

    pub fn with_company(mut self) -> Self {
        self.company = true;
        self
    }

    pub fn admin(principal: impl Into<String>) -> Self {
        ScopeSet {
            principal: principal.into(),
            teams: BTreeSet::new(),
            company: true,
            admin: true,
            inherited: BTreeSet::new(),
            read_only: false,
            auditor: false,
            shared: BTreeMap::new(),
        }
    }

    /// May this caller read an object with `visibility` owned by `owner`?
    pub fn can_read(&self, visibility: &Visibility, owner: &str) -> bool {
        if self.admin || owner == self.principal {
            return true;
        }
        match visibility {
            Visibility::Private => false,
            Visibility::Team(t) => self.teams.contains(t) || self.inherited.contains(t),
            Visibility::Company => self.company,
        }
    }

    /// May this caller create/publish objects at `visibility`?
    pub fn can_publish(&self, visibility: &Visibility) -> bool {
        if self.admin {
            return true;
        }
        match visibility {
            Visibility::Private => true,
            Visibility::Team(t) => self.teams.contains(t),
            Visibility::Company => self.company,
        }
    }

    /// May this caller modify or delete (SET / REMOVE / DELETE) an object?
    /// Only its owner or an administrator may.
    pub fn can_modify(&self, _visibility: &Visibility, owner: &str) -> bool {
        self.admin || owner == self.principal
    }

    /// May this caller supersede (`memory.invalidate`) an object? This is
    /// non-destructive (history is preserved), so any member of the object's
    /// visibility scope may do it.
    pub fn can_supersede(&self, visibility: &Visibility, owner: &str) -> bool {
        self.can_modify(visibility, owner)
            || (self.can_read(visibility, owner) && self.can_publish(visibility))
    }

    /// The right a share gives this caller on `id`, if it is shared with them.
    pub fn share_right(&self, id: &ObjectId) -> Option<ShareRight> {
        self.shared.get(id).copied()
    }

    /// May this caller *find* `v` (scans, traversals, recall, keyword and
    /// vector search, expansion)? Restricted memories are never found,
    /// whoever asks: they are read only by id ([`Self::can_open`]).
    pub fn can_find(&self, v: &VertexRecord) -> bool {
        !v.is_restricted()
            && (self.can_read(&v.visibility, &v.owner) || self.shared.contains_key(&v.id))
    }

    /// May this caller read `v` when they name it by id? A restricted
    /// memory is readable only by its owner and the people it is shared
    /// with; its visibility and administrator rights do not apply.
    pub fn can_open(&self, v: &VertexRecord) -> bool {
        if v.is_restricted() {
            v.owner == self.principal || self.shared.contains_key(&v.id)
        } else {
            self.can_find(v)
        }
    }

    /// May this caller change `v`'s content (SET / REMOVE properties and
    /// labels, `memory.invalidate`)? Its owner, an administrator (not on a
    /// restricted memory), or someone it is shared with for editing.
    pub fn can_edit(&self, v: &VertexRecord) -> bool {
        let edit_share = self.share_right(&v.id) == Some(ShareRight::Edit);
        if v.is_restricted() {
            v.owner == self.principal || edit_share
        } else {
            self.can_modify(&v.visibility, &v.owner) || edit_share
        }
    }

    /// May this caller delete `v` or change its owner or visibility? Its
    /// owner, or an administrator unless it is restricted.
    pub fn can_manage(&self, v: &VertexRecord) -> bool {
        if v.is_restricted() {
            v.owner == self.principal
        } else {
            self.can_modify(&v.visibility, &v.owner)
        }
    }

    /// May this caller share `v` with someone? Its owner, someone it is
    /// shared with for editing, or an administrator unless it is
    /// restricted (an administrator could otherwise grant themselves a
    /// restricted memory).
    pub fn can_share(&self, v: &VertexRecord) -> bool {
        v.owner == self.principal
            || self.share_right(&v.id) == Some(ShareRight::Edit)
            || (self.admin && !v.is_restricted())
    }

    /// May this caller remove `principal`'s share of `v`? Removing access
    /// never reveals anything, so administrators may on any memory, and
    /// anyone may give up their own share.
    pub fn can_unshare(&self, v: &VertexRecord, principal: &str) -> bool {
        self.admin
            || principal == self.principal
            || v.owner == self.principal
            || self.share_right(&v.id) == Some(ShareRight::Edit)
    }
}

/// What a share lets its named person do with a memory.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShareRight {
    /// Read it (wherever the caller could read a memory of their own).
    Read,
    /// Read it, change its content, and share it on.
    Edit,
}

impl ShareRight {
    /// `read` or `edit`.
    pub fn as_str(self) -> &'static str {
        match self {
            ShareRight::Read => "read",
            ShareRight::Edit => "edit",
        }
    }

    /// Parse `read` / `edit` (case-insensitive).
    pub fn parse(s: &str) -> Result<ShareRight> {
        match s.trim().to_ascii_lowercase().as_str() {
            "read" => Ok(ShareRight::Read),
            "edit" => Ok(ShareRight::Edit),
            _ => Err(BambooError::InvalidArgument(format!(
                "share right must be `read` or `edit`, got `{s}`"
            ))),
        }
    }
}

/// Value stored for a share (`MB/s/{principal}/{uuid}` and
/// `MB/g/{uuid}/{principal}`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareRecord {
    pub right: ShareRight,
    /// Who shared it.
    pub by: String,
    pub at: Micros,
}

/// Reserved property marking a restricted memory (`true`). Set only by
/// `memory.restrict`; Cypher writes to it are refused. The `:` keeps it
/// apart from ordinary property names (it is not a bare identifier), so
/// data written before restriction existed never carries it.
pub const RESTRICTED_PROPERTY: &str = "bamboo:restricted";

/// A person's role, mapped onto a [`ScopeSet`] by [`Role::apply`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Role {
    /// Everything, including other people's memory and `/v1/admin`.
    Admin,
    /// Reads and writes within their own scopes.
    #[default]
    Member,
    /// Reads within their own scopes; the engine refuses every write.
    ReadOnly,
    /// Reads the audit trail and nothing else.
    Auditor,
}

impl Role {
    /// Every role, in the order the console lists them.
    pub const ALL: [Role; 4] = [Role::Admin, Role::Member, Role::ReadOnly, Role::Auditor];

    /// `admin`, `member`, `read-only` or `auditor`.
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Admin => "admin",
            Role::Member => "member",
            Role::ReadOnly => "read-only",
            Role::Auditor => "auditor",
        }
    }

    /// Parse a role name (case-insensitive; `readonly` and `read_only` too).
    pub fn parse(s: &str) -> Option<Role> {
        match s.trim().to_ascii_lowercase().replace('_', "-").as_str() {
            "admin" => Some(Role::Admin),
            "member" => Some(Role::Member),
            "read-only" | "readonly" => Some(Role::ReadOnly),
            "auditor" => Some(Role::Auditor),
            _ => None,
        }
    }

    /// Set the scope flags this role grants or withholds.
    pub fn apply(self, scope: &mut ScopeSet) {
        scope.admin = self == Role::Admin;
        scope.read_only = self == Role::ReadOnly;
        scope.auditor = self == Role::Auditor;
    }
}

impl std::fmt::Display for Role {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Temporal filter applied to vertices and edges.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TemporalFilter {
    /// Every version, including superseded ones.
    #[default]
    All,
    /// Valid right now.
    Current,
    /// Valid at the given instant.
    AsOf(Micros),
}

impl TemporalFilter {
    /// Is the interval `[valid_from, valid_to)` visible under this filter?
    pub fn admits(&self, valid_from: Micros, valid_to: Option<Micros>, now: Micros) -> bool {
        match self {
            TemporalFilter::All => true,
            TemporalFilter::Current => valid_to.is_none_or(|t| now < t),
            TemporalFilter::AsOf(t) => valid_from <= *t && valid_to.is_none_or(|v| *t < v),
        }
    }
}

/// Value stored at `V/{uuid}`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VertexRecord {
    pub id: ObjectId,
    pub labels: Vec<String>,
    pub visibility: Visibility,
    pub owner: String,
    pub confidence: f64,
    pub valid_from: Micros,
    pub valid_to: Option<Micros>,
    pub created_at: Micros,
    /// Free-form properties (never contains `embedding`).
    pub properties: BTreeMap<String, Value>,
}

impl VertexRecord {
    pub fn has_label(&self, l: &str) -> bool {
        self.labels.iter().any(|x| x == l)
    }

    pub fn text(&self) -> Option<&str> {
        self.properties.get("text").and_then(Value::as_str)
    }

    /// Is this a restricted memory (readable only by id, by its owner and
    /// the people it is shared with)?
    pub fn is_restricted(&self) -> bool {
        matches!(
            self.properties.get(RESTRICTED_PROPERTY),
            Some(Value::Bool(true))
        )
    }
}

/// Value stored at `E/{edge_uuid}`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct EdgeRecord {
    pub id: ObjectId,
    pub src: ObjectId,
    pub dst: ObjectId,
    pub rel_type: String,
    pub owner: String,
    pub valid_from: Micros,
    pub valid_to: Option<Micros>,
    pub created_at: Micros,
    pub properties: BTreeMap<String, Value>,
}

impl EdgeRecord {
    pub fn hop_header(&self) -> EdgeHopHeader {
        EdgeHopHeader {
            valid_from: self.valid_from,
            valid_to: self.valid_to,
        }
    }
}

/// Fixed 17-byte value of `AO/` and `AI/` adjacency entries, letting traversals
/// filter expired edges without fetching `E/` or `V/`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EdgeHopHeader {
    pub valid_from: Micros,
    pub valid_to: Option<Micros>,
}

/// Encoded size of [`EdgeHopHeader`].
pub const EDGE_HOP_HEADER_LEN: usize = 17;

impl EdgeHopHeader {
    pub fn encode(&self) -> [u8; EDGE_HOP_HEADER_LEN] {
        let mut out = [0u8; EDGE_HOP_HEADER_LEN];
        out[0..8].copy_from_slice(&self.valid_from.to_le_bytes());
        if let Some(t) = self.valid_to {
            out[8] = 1;
            out[9..17].copy_from_slice(&t.to_le_bytes());
        }
        out
    }

    pub fn decode(b: &[u8]) -> Result<Self> {
        if b.len() != EDGE_HOP_HEADER_LEN {
            return Err(BambooError::Codec(format!(
                "EdgeHopHeader must be {EDGE_HOP_HEADER_LEN} bytes, got {}",
                b.len()
            )));
        }
        let valid_from = i64::from_le_bytes(arr8(&b[0..8])?);
        let valid_to = match b[8] {
            0 => None,
            1 => Some(i64::from_le_bytes(arr8(&b[9..17])?)),
            x => return Err(BambooError::Codec(format!("bad has_valid_to flag {x}"))),
        };
        Ok(EdgeHopHeader {
            valid_from,
            valid_to,
        })
    }
}

fn arr8(b: &[u8]) -> Result<[u8; 8]> {
    b.try_into()
        .map_err(|_| BambooError::Codec("expected 8 bytes".into()))
}

fn arr4(b: &[u8]) -> Result<[u8; 4]> {
    b.try_into()
        .map_err(|_| BambooError::Codec("expected 4 bytes".into()))
}

/// Value of `FT/{term}/{uuid}`: term frequency and field length (8 bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FtPosting {
    pub tf: u32,
    pub field_len: u32,
}

impl FtPosting {
    pub fn encode(&self) -> [u8; 8] {
        let mut out = [0u8; 8];
        out[0..4].copy_from_slice(&self.tf.to_le_bytes());
        out[4..8].copy_from_slice(&self.field_len.to_le_bytes());
        out
    }

    pub fn decode(b: &[u8]) -> Result<Self> {
        if b.len() != 8 {
            return Err(BambooError::Codec("FtPosting must be 8 bytes".into()));
        }
        Ok(FtPosting {
            tf: u32::from_le_bytes(arr4(&b[0..4])?),
            field_len: u32::from_le_bytes(arr4(&b[4..8])?),
        })
    }
}

/// Value of `FT$/{term}`: document frequency (4 bytes).
pub fn encode_doc_freq(df: u32) -> [u8; 4] {
    df.to_le_bytes()
}

pub fn decode_doc_freq(b: &[u8]) -> Result<u32> {
    if b.len() != 4 {
        return Err(BambooError::Codec("doc_freq must be 4 bytes".into()));
    }
    Ok(u32::from_le_bytes(arr4(b)?))
}

/// Value of `FTS/version`: the text-analysis version (4 bytes, little endian).
/// A store without the key was written with version 1.
pub fn encode_token_version(v: u32) -> [u8; 4] {
    v.to_le_bytes()
}

pub fn decode_token_version(b: &[u8]) -> Result<u32> {
    if b.len() != 4 {
        return Err(BambooError::Codec("FTS/version must be 4 bytes".into()));
    }
    Ok(u32::from_le_bytes(arr4(b)?))
}

/// Value of `CAT/seq`: the commit sequence number (8 bytes, little endian).
pub fn encode_seq(seq: u64) -> [u8; 8] {
    seq.to_le_bytes()
}

pub fn decode_seq(b: &[u8]) -> Result<u64> {
    if b.len() != 8 {
        return Err(BambooError::Codec("CAT/seq must be 8 bytes".into()));
    }
    Ok(u64::from_le_bytes(arr8(b)?))
}

/// Value of `FTS/stats` (16 bytes).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct FtsStats {
    pub doc_count: u64,
    pub total_tokens: u64,
}

impl FtsStats {
    pub fn encode(&self) -> [u8; 16] {
        let mut out = [0u8; 16];
        out[0..8].copy_from_slice(&self.doc_count.to_le_bytes());
        out[8..16].copy_from_slice(&self.total_tokens.to_le_bytes());
        out
    }

    pub fn decode(b: &[u8]) -> Result<Self> {
        if b.len() != 16 {
            return Err(BambooError::Codec("FtsStats must be 16 bytes".into()));
        }
        Ok(FtsStats {
            doc_count: u64::from_le_bytes(arr8(&b[0..8])?),
            total_tokens: u64::from_le_bytes(arr8(&b[8..16])?),
        })
    }

    /// Average document length (`avgdl`), 0 when empty.
    pub fn avgdl(&self) -> f64 {
        if self.doc_count == 0 {
            0.0
        } else {
            self.total_tokens as f64 / self.doc_count as f64
        }
    }
}

/// Status of an idempotent transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TxStatus {
    Committed,
}

/// Value of `TX/{idempotency_key}`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TxOutcomeRecord {
    pub status: TxStatus,
    /// SlateDB sequence number of the committing write.
    pub seq: u64,
    pub committed_at: Micros,
    pub expires_at: Micros,
    /// Serialized result (JSON) returned verbatim to retried requests.
    pub result_json: String,
}

/// A suggested memory waiting for a person's approval (`SG/{uuid}`). Not a
/// graph object: it is never searched, recalled or matched.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SuggestionRecord {
    pub id: crate::ObjectId,
    /// The person who may approve it (the caller it was suggested for).
    pub owner: String,
    pub text: String,
    /// People, services or topics it concerns.
    pub about: Vec<String>,
    pub source: Option<String>,
    pub created_at: Micros,
    /// Dropped, unapproved, after this time.
    pub expires_at: Micros,
}

/// One person's confirmation of a memory (`CF/{uuid}/{principal}`): they
/// wrote the same fact, or confirmed it. Kept once per person; written only
/// by the engine.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ConfirmationRecord {
    /// When this person first said or confirmed it.
    pub first_at: Micros,
    /// When they most recently did.
    pub last_at: Micros,
    /// Their own copy of the fact, when the confirmation came from one.
    pub via: Option<crate::ObjectId>,
}

/// What one committed write changed (`AU/t/{!seq}{uuid}`, listed for its
/// principal under `AU/a/{len}{actor}{!seq}{uuid}`). Written by the partition
/// writer in the same atomic batch as the change, so a write that fails
/// leaves no entry and a write retried with the same idempotency key within
/// the idempotency window (`tx_ttl_secs`) leaves one.
/// Never edited or deleted by any API.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AuditRecord {
    pub id: crate::ObjectId,
    /// Commit sequence number of the batch.
    pub seq: u64,
    pub at: Micros,
    /// Principal that made the change, or `system` for maintenance.
    pub actor: String,
    /// `statement`, `admin`, `consolidate`, `vector-index`, `reembed`,
    /// `housekeeping`, or `internal` for any other write the server makes on
    /// its own.
    pub action: String,
    /// Written by the server itself rather than for a principal. Only
    /// administrators read these, whatever a principal is called.
    pub maintenance: bool,
    /// SHA-256 (hex) of the Cypher text, when the write came from one. The
    /// text is not stored, but the hash is unsalted and parameters are not
    /// hashed, so a guessed statement with inline literals can be confirmed
    /// against it.
    pub statement_sha256: Option<String>,
    pub idempotency_key: Option<String>,
    /// Vertices, relationships and suggestions created, updated and deleted
    /// (at most [`AUDIT_MAX_IDS`] in all; the rest are counted in `ids_omitted`).
    pub created: Vec<crate::ObjectId>,
    pub updated: Vec<crate::ObjectId>,
    pub deleted: Vec<crate::ObjectId>,
    pub ids_omitted: u64,
    pub nodes_created: u64,
    pub nodes_deleted: u64,
    pub relationships_created: u64,
    pub relationships_deleted: u64,
    pub properties_set: u64,
    /// Who or what a security event is about (a username, a token id).
    #[serde(default)]
    pub subject: Option<String>,
    /// A short description of a security event or alert. Never a secret.
    #[serde(default)]
    pub detail: Option<String>,
    /// [`hash`](Self::hash) of the entry before this one in the partition's
    /// trail (`None` for the first entry, and for entries written before
    /// the trail was chained).
    #[serde(default)]
    pub prev_hash: Option<String>,
    /// SHA-256 (hex) of `prev_hash` and this entry, so changing, removing
    /// or inserting an entry breaks the chain (`memory.audit_verify`).
    /// `None` for entries written before the trail was chained.
    #[serde(default)]
    pub hash: Option<String>,
}

/// Marker byte in front of an [`AuditRecord`] stored with the chain fields.
/// Older entries start with the length of their id string (36), so the two
/// encodings cannot be confused.
pub const AUDIT_FORMAT_CHAINED: u8 = 0xA2;

/// The [`AuditRecord`] layout before security events and the hash chain.
#[derive(Deserialize)]
struct AuditRecordV1 {
    id: crate::ObjectId,
    seq: u64,
    at: Micros,
    actor: String,
    action: String,
    maintenance: bool,
    statement_sha256: Option<String>,
    idempotency_key: Option<String>,
    created: Vec<crate::ObjectId>,
    updated: Vec<crate::ObjectId>,
    deleted: Vec<crate::ObjectId>,
    ids_omitted: u64,
    nodes_created: u64,
    nodes_deleted: u64,
    relationships_created: u64,
    relationships_deleted: u64,
    properties_set: u64,
}

/// Encode an [`AuditRecord`] for `AU/t/` (current layout, with its marker).
pub fn encode_audit(r: &AuditRecord) -> Result<Vec<u8>> {
    let mut out = vec![AUDIT_FORMAT_CHAINED];
    out.extend(bincode::serialize(r)?);
    Ok(out)
}

/// Decode an `AU/t/` value in either layout.
pub fn decode_audit(b: &[u8]) -> Result<AuditRecord> {
    if let Some((&AUDIT_FORMAT_CHAINED, rest)) = b.split_first() {
        return Ok(bincode::deserialize(rest)?);
    }
    let v: AuditRecordV1 = bincode::deserialize(b)?;
    Ok(AuditRecord {
        id: v.id,
        seq: v.seq,
        at: v.at,
        actor: v.actor,
        action: v.action,
        maintenance: v.maintenance,
        statement_sha256: v.statement_sha256,
        idempotency_key: v.idempotency_key,
        created: v.created,
        updated: v.updated,
        deleted: v.deleted,
        ids_omitted: v.ids_omitted,
        nodes_created: v.nodes_created,
        nodes_deleted: v.nodes_deleted,
        relationships_created: v.relationships_created,
        relationships_deleted: v.relationships_deleted,
        properties_set: v.properties_set,
        subject: None,
        detail: None,
        prev_hash: None,
        hash: None,
    })
}

/// Most object ids listed in one [`AuditRecord`].
pub const AUDIT_MAX_IDS: usize = 10_000;

/// A security event (sign-in, account or token change, alert) reported by
/// a gateway, reader or the CLI. Events are dropped into the bucket's audit
/// inbox (`_catalog/audit-inbox/`) without the writer lease, and the writer
/// of the home partition folds them into its audit trail as ordinary
/// entries (`maintenance` false).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEvent {
    /// Who did it: a username, a token's principal, or `system`.
    pub actor: String,
    /// What happened: `sign_in`, `sign_in_failed`, `lockout`, `user_added`,
    /// `token_created`, `alert`, ...
    pub action: String,
    /// Who or what it is about: a username, a token id, an address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    /// A short, human-readable description. Never a secret.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// When it happened.
    pub at: Micros,
}

/// Longest `actor`, `action` and `subject` kept in an [`AuditEvent`].
pub const AUDIT_EVENT_MAX_NAME: usize = 256;
/// Longest `detail` kept in an [`AuditEvent`].
pub const AUDIT_EVENT_MAX_DETAIL: usize = 1024;

fn clip(s: &mut String, max: usize) {
    if s.len() > max {
        let mut end = max;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
    }
}

impl AuditEvent {
    /// An event that happened now.
    pub fn new(actor: impl Into<String>, action: impl Into<String>) -> Self {
        AuditEvent {
            actor: actor.into(),
            action: action.into(),
            subject: None,
            detail: None,
            at: now_micros(),
        }
    }

    /// Set the subject.
    pub fn subject(mut self, s: impl Into<String>) -> Self {
        self.subject = Some(s.into());
        self
    }

    /// Set the detail.
    pub fn detail(mut self, d: impl Into<String>) -> Self {
        self.detail = Some(d.into());
        self
    }

    /// Cut over-long fields to [`AUDIT_EVENT_MAX_NAME`] and
    /// [`AUDIT_EVENT_MAX_DETAIL`] bytes (at a character boundary).
    pub fn clipped(mut self) -> Self {
        clip(&mut self.actor, AUDIT_EVENT_MAX_NAME);
        clip(&mut self.action, AUDIT_EVENT_MAX_NAME);
        if let Some(s) = &mut self.subject {
            clip(s, AUDIT_EVENT_MAX_NAME);
        }
        if let Some(d) = &mut self.detail {
            clip(d, AUDIT_EVENT_MAX_DETAIL);
        }
        self
    }
}

/// One trained version of the IVF vector index.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IvfVersion {
    /// Names the version's `VI/{version}/` keys.
    pub version: u64,
    /// Model tag of the vectors it indexes (0 = untagged).
    pub model_tag: u64,
    pub dims: u32,
    pub probe_dims: u32,
    pub nlist: u32,
    /// Vectors in the store when it was trained.
    pub trained_on: u64,
    pub trained_at: Micros,
}

/// `VI/meta`: the version searches use, and one being built.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IvfMeta {
    pub active: Option<IvfVersion>,
    pub building: Option<IvfVersion>,
}

/// Kind of registered index (`SC/{kind}/{name}`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SchemaKind {
    Property,
    Fulltext,
    Vector,
}

impl SchemaKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            SchemaKind::Property => "property",
            SchemaKind::Fulltext => "fulltext",
            SchemaKind::Vector => "vector",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "property" => Ok(SchemaKind::Property),
            "fulltext" => Ok(SchemaKind::Fulltext),
            "vector" => Ok(SchemaKind::Vector),
            _ => Err(BambooError::InvalidKey(format!(
                "unknown schema kind `{s}`"
            ))),
        }
    }
}

/// Value of `SC/{kind}/{name}`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SchemaEntry {
    pub kind: SchemaKind,
    pub name: String,
    pub label: String,
    pub properties: Vec<String>,
    pub dims: Option<u32>,
    pub created_at: Micros,
}

/// Value of `CAT/meta`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartitionMeta {
    pub format_version: u32,
    pub writer_epoch: u64,
    pub partition: String,
}

/// Current on-disk format version, recorded in `CAT/meta` by every writer
/// that opens a partition. A binary refuses to write a partition whose
/// version is newer than its own.
///
/// 1: the original format. 2: the keyword index uses stemmed terms
/// (`FTS/version` 2), so a writer without stemming must not add to it.
pub const FORMAT_VERSION: u32 = 2;

/// Serialize a record with bincode.
pub fn encode_record<T: Serialize>(v: &T) -> Result<Vec<u8>> {
    Ok(bincode::serialize(v)?)
}

/// Deserialize a bincode record.
pub fn decode_record<T: for<'de> Deserialize<'de>>(b: &[u8]) -> Result<T> {
    Ok(bincode::deserialize(b)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_vertex() -> VertexRecord {
        let mut props = BTreeMap::new();
        props.insert(
            "text".to_string(),
            Value::String("Alex increased checkout-api timeout to 30 seconds after ERR_504".into()),
        );
        props.insert(
            "tags".into(),
            Value::List(vec![Value::Int(1), Value::Float(2.5), Value::Null]),
        );
        VertexRecord {
            id: ObjectId::parse("019a0100-0000-7000-8000-000000000006").unwrap(),
            labels: vec!["Fact".into()],
            visibility: Visibility::Company,
            owner: "ticket-agent".into(),
            confidence: 0.98,
            valid_from: parse_rfc3339("2026-11-19T14:30:00Z").unwrap(),
            valid_to: None,
            created_at: 1,
            properties: props,
        }
    }

    #[test]
    fn vertex_record_bincode_round_trip() {
        let v = sample_vertex();
        let b = encode_record(&v).unwrap();
        let back: VertexRecord = decode_record(&b).unwrap();
        assert_eq!(v, back);
    }

    #[test]
    fn hop_header_is_17_bytes_and_round_trips() {
        for h in [
            EdgeHopHeader {
                valid_from: 5,
                valid_to: None,
            },
            EdgeHopHeader {
                valid_from: -5,
                valid_to: Some(i64::MAX),
            },
        ] {
            let e = h.encode();
            assert_eq!(e.len(), 17);
            assert_eq!(EdgeHopHeader::decode(&e).unwrap(), h);
        }
        assert!(EdgeHopHeader::decode(&[0u8; 16]).is_err());
    }

    #[test]
    fn fixed_width_codecs() {
        let p = FtPosting {
            tf: 3,
            field_len: 8,
        };
        assert_eq!(FtPosting::decode(&p.encode()).unwrap(), p);
        assert_eq!(decode_doc_freq(&encode_doc_freq(42)).unwrap(), 42);
        assert_eq!(decode_token_version(&encode_token_version(2)).unwrap(), 2);
        assert!(decode_token_version(&[1, 2]).is_err());
        let s = FtsStats {
            doc_count: 2,
            total_tokens: 13,
        };
        assert_eq!(FtsStats::decode(&s.encode()).unwrap(), s);
        assert!((s.avgdl() - 6.5).abs() < 1e-12);
    }

    #[test]
    fn visibility_and_scopes() {
        assert_eq!(
            Visibility::parse("team:sre").unwrap(),
            Visibility::Team("sre".into())
        );
        assert!(Visibility::parse("public").is_err());
        let s = ScopeSet::new("alice").with_team("sre");
        assert!(s.can_read(&Visibility::Private, "alice"));
        assert!(!s.can_read(&Visibility::Private, "bob"));
        assert!(s.can_read(&Visibility::Team("sre".into()), "bob"));
        assert!(!s.can_read(&Visibility::Team("dev".into()), "bob"));
        assert!(!s.can_read(&Visibility::Company, "bob"));
        assert!(s
            .clone()
            .with_company()
            .can_read(&Visibility::Company, "bob"));
        assert!(!s.can_publish(&Visibility::Company));
        assert!(!s.can_modify(&Visibility::Team("sre".into()), "bob"));
        assert!(s.can_supersede(&Visibility::Team("sre".into()), "bob"));
        assert!(!s.can_supersede(&Visibility::Company, "bob"));
        assert!(ScopeSet::admin("root").can_modify(&Visibility::Private, "bob"));
    }

    #[test]
    fn temporal_filter() {
        let f = TemporalFilter::AsOf(10);
        assert!(f.admits(5, None, 0));
        assert!(f.admits(5, Some(11), 0));
        assert!(!f.admits(5, Some(10), 0));
        assert!(!f.admits(11, None, 0));
        assert!(TemporalFilter::Current.admits(0, Some(100), 50));
        assert!(!TemporalFilter::Current.admits(0, Some(100), 100));
        assert!(TemporalFilter::All.admits(0, Some(1), 100));
    }

    #[test]
    fn rfc3339_round_trip() {
        let m = parse_rfc3339("2026-11-19T14:30:00Z").unwrap();
        assert_eq!(format_micros(m), "2026-11-19T14:30:00Z");
    }

    #[test]
    fn audit_records_old_and_new_layouts() {
        #[derive(Serialize)]
        struct V1<'a> {
            id: crate::ObjectId,
            seq: u64,
            at: Micros,
            actor: &'a str,
            action: &'a str,
            maintenance: bool,
            statement_sha256: Option<String>,
            idempotency_key: Option<String>,
            created: Vec<crate::ObjectId>,
            updated: Vec<crate::ObjectId>,
            deleted: Vec<crate::ObjectId>,
            ids_omitted: u64,
            nodes_created: u64,
            nodes_deleted: u64,
            relationships_created: u64,
            relationships_deleted: u64,
            properties_set: u64,
        }
        let id = crate::ObjectId::new();
        let old = bincode::serialize(&V1 {
            id,
            seq: 7,
            at: 5,
            actor: "ana",
            action: "statement",
            maintenance: false,
            statement_sha256: None,
            idempotency_key: Some("k".into()),
            created: vec![id],
            updated: vec![],
            deleted: vec![],
            ids_omitted: 0,
            nodes_created: 1,
            nodes_deleted: 0,
            relationships_created: 0,
            relationships_deleted: 0,
            properties_set: 2,
        })
        .unwrap();
        assert_ne!(old[0], AUDIT_FORMAT_CHAINED);
        let r = decode_audit(&old).unwrap();
        assert_eq!(
            (r.seq, r.actor.as_str(), r.created.clone()),
            (7, "ana", vec![id])
        );
        assert_eq!((r.hash.clone(), r.subject.clone()), (None, None));
        let mut n = r.clone();
        n.subject = Some("ben".into());
        n.hash = Some("ab".into());
        let enc = encode_audit(&n).unwrap();
        assert_eq!(enc[0], AUDIT_FORMAT_CHAINED);
        assert_eq!(decode_audit(&enc).unwrap(), n);
        assert!(decode_audit(&[AUDIT_FORMAT_CHAINED, 1]).is_err());
    }

    #[test]
    fn audit_events_as_json() {
        let e = AuditEvent::new("ana", "sign_in");
        let j = serde_json::to_value(&e).unwrap();
        assert!(j.get("subject").is_none() && j.get("detail").is_none());
        let e = e.subject("ana").detail("console");
        let back: AuditEvent = serde_json::from_str(&serde_json::to_string(&e).unwrap()).unwrap();
        assert_eq!(back, e);
        let c = AuditEvent::new("x", "y").subject("ü".repeat(200)).clipped();
        assert!(c.subject.unwrap().len() <= AUDIT_EVENT_MAX_NAME);
    }
}
