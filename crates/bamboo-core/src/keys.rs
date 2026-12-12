// SPDX-License-Identifier: Elastic-2.0
//! Slash-delimited SlateDB key encoders/decoders for all 18 key prefixes.
//!
//! | Prefix  | Format                                            |
//! |---------|---------------------------------------------------|
//! | `V/`    | `V/{uuid}`                                        |
//! | `E/`    | `E/{edge_uuid}`                                   |
//! | `AO/`   | `AO/{src_uuid}/{type}/{dst_uuid}/{edge_uuid}`     |
//! | `AI/`   | `AI/{dst_uuid}/{type}/{src_uuid}/{edge_uuid}`     |
//! | `LB/`   | `LB/{label}/{uuid}`                               |
//! | `PI/`   | `PI/{index_name}/{sortable_val}/{uuid}`           |
//! | `FT/`   | `FT/{term}/{uuid}`                                |
//! | `FT$/`  | `FT$/{term}`                                      |
//! | `FTS/`  | `FTS/stats`, `FTS/version`                        |
//! | `VEC/`  | `VEC/{uuid}`                                      |
//! | `TX/`   | `TX/{idempotency_key}`                            |
//! | `SC/`   | `SC/{kind}/{name}`                                |
//! | `CAT/`  | `CAT/meta`, `CAT/seq`                             |
//! | `SG/`   | `SG/{uuid}`                                       |
//! | `VI/`   | `VI/meta`, `VI/{version}/…` (see [`Key`])          |
//! | `AU/`   | `AU/t/{!seq}{uuid}`, `AU/a/{len}{actor}{!seq}{uuid}` |
//! | `MB/`   | `MB/t/{team}`, `MB/m/{principal}/{team}`, `MB/r/{team}/{principal}`, `MB/s/{principal}/{uuid}`, `MB/g/{uuid}/{principal}`, `MB/x/{uuid}` |
//! | `CF/`   | `CF/{uuid}/{principal}`                           |
//!
//! Every UUID segment is the fixed 36-byte canonical encoding, so segments that
//! may contain arbitrary bytes (sortable property values, idempotency keys) are
//! always parsed from a fixed-width anchor and never by splitting on `/`.

use crate::error::{BambooError, Result};
use crate::id::{IdempotencyKey, ObjectId, OBJECT_ID_LEN};
use crate::model::{SchemaKind, Value};
use std::fmt;

pub const P_VERTEX: &[u8] = b"V/";
pub const P_EDGE: &[u8] = b"E/";
pub const P_ADJ_OUT: &[u8] = b"AO/";
pub const P_ADJ_IN: &[u8] = b"AI/";
pub const P_LABEL: &[u8] = b"LB/";
pub const P_PROP_INDEX: &[u8] = b"PI/";
pub const P_POSTING: &[u8] = b"FT/";
pub const P_DOC_FREQ: &[u8] = b"FT$/";
pub const P_FTS: &[u8] = b"FTS/";
pub const P_VECTOR: &[u8] = b"VEC/";
pub const P_TX: &[u8] = b"TX/";
pub const P_SCHEMA: &[u8] = b"SC/";
pub const P_CATALOG: &[u8] = b"CAT/";
/// Suggested memories waiting for a person's approval (never searched).
pub const P_SUGGESTION: &[u8] = b"SG/";
/// IVF vector index: cluster centres and per-cluster vector lists.
pub const P_VECTOR_INDEX: &[u8] = b"VI/";
/// Audit trail: one entry per committed write batch, never edited.
pub const P_AUDIT: &[u8] = b"AU/";
/// Audit entries, newest first: `AU/t/{!seq}{uuid}`.
pub const P_AUDIT_TIME: &[u8] = b"AU/t/";
/// Per-principal index of audit entries: `AU/a/{len}{actor}{!seq}{uuid}`.
pub const P_AUDIT_ACTOR: &[u8] = b"AU/a/";

/// Organisation membership, kept apart from memories: teams with their
/// parent (`MB/t/{team}`), and who belongs to which team, both ways
/// (`MB/m/{principal}/{team}`, `MB/r/{team}/{principal}`).
pub const P_MEMBERSHIP: &[u8] = b"MB/";
/// Team records: `MB/t/{team}`.
pub const P_MB_TEAM: &[u8] = b"MB/t/";
/// Memberships by principal: `MB/m/{principal}/{team}`.
pub const P_MB_MEMBER: &[u8] = b"MB/m/";
/// Memberships by team: `MB/r/{team}/{principal}`.
pub const P_MB_ROSTER: &[u8] = b"MB/r/";
/// Memories shared with a principal: `MB/s/{principal}/{uuid}`.
pub const P_MB_SHARED: &[u8] = b"MB/s/";
/// Who a memory is shared with: `MB/g/{uuid}/{principal}`.
pub const P_MB_GRANT: &[u8] = b"MB/g/";
/// Restricted memories: `MB/x/{uuid}`.
pub const P_MB_RESTRICTED: &[u8] = b"MB/x/";

/// Who confirmed a memory: `CF/{uuid}/{principal}`, one entry per person.
pub const P_CONFIRM: &[u8] = b"CF/";

/// `CF/{uuid}/`: everyone who confirmed one memory.
pub fn confirm_prefix(id: &ObjectId) -> Vec<u8> {
    let mut out = Vec::with_capacity(P_CONFIRM.len() + OBJECT_ID_LEN + 1);
    out.extend_from_slice(P_CONFIRM);
    push_id(&mut out, id);
    out.push(b'/');
    out
}

/// `CF/{uuid}/{principal}`. The principal is the rest of the key after the
/// fixed-width id, so any name fits except an empty one.
pub fn confirm_key(id: &ObjectId, principal: &str) -> Result<Vec<u8>> {
    if principal.is_empty() {
        return Err(BambooError::InvalidKey(
            "a confirmation needs a principal".into(),
        ));
    }
    let mut out = confirm_prefix(id);
    out.extend_from_slice(principal.as_bytes());
    Ok(out)
}

/// The memory and principal of a `CF/` key.
pub fn parse_confirm_key(key: &[u8]) -> Result<(ObjectId, String)> {
    let malformed = || BambooError::InvalidKey("malformed confirmation key".into());
    let rest = key.strip_prefix(P_CONFIRM).ok_or_else(malformed)?;
    if rest.len() < OBJECT_ID_LEN + 2 || rest[OBJECT_ID_LEN] != b'/' {
        return Err(malformed());
    }
    let id = ObjectId::parse_bytes(&rest[..OBJECT_ID_LEN])?;
    let who = std::str::from_utf8(&rest[OBJECT_ID_LEN + 1..]).map_err(|_| malformed())?;
    Ok((id, who.to_string()))
}

fn mb_key(prefix: &[u8], parts: &[(&str, &str)]) -> Result<Vec<u8>> {
    let mut out = prefix.to_vec();
    for (i, (kind, s)) in parts.iter().enumerate() {
        validate_token(kind, s)?;
        if i > 0 {
            out.push(b'/');
        }
        out.extend_from_slice(s.as_bytes());
    }
    Ok(out)
}

/// `MB/t/{team}`.
pub fn team_key(team: &str) -> Result<Vec<u8>> {
    mb_key(P_MB_TEAM, &[("team", team)])
}

/// `MB/m/{principal}/{team}`.
pub fn member_key(principal: &str, team: &str) -> Result<Vec<u8>> {
    mb_key(P_MB_MEMBER, &[("principal", principal), ("team", team)])
}

/// `MB/m/{principal}/`: the teams a principal belongs to.
pub fn member_prefix(principal: &str) -> Result<Vec<u8>> {
    let mut k = mb_key(P_MB_MEMBER, &[("principal", principal)])?;
    k.push(b'/');
    Ok(k)
}

/// `MB/r/{team}/{principal}`.
pub fn roster_key(team: &str, principal: &str) -> Result<Vec<u8>> {
    mb_key(P_MB_ROSTER, &[("team", team), ("principal", principal)])
}

/// `MB/r/{team}/`: a team's members.
pub fn roster_prefix(team: &str) -> Result<Vec<u8>> {
    let mut k = mb_key(P_MB_ROSTER, &[("team", team)])?;
    k.push(b'/');
    Ok(k)
}

/// `MB/s/{principal}/{uuid}`.
pub fn shared_key(principal: &str, id: &ObjectId) -> Result<Vec<u8>> {
    let mut k = shared_prefix(principal)?;
    k.extend_from_slice(id.as_string().as_bytes());
    Ok(k)
}

/// `MB/s/{principal}/`: the memories shared with a principal.
pub fn shared_prefix(principal: &str) -> Result<Vec<u8>> {
    let mut k = mb_key(P_MB_SHARED, &[("principal", principal)])?;
    k.push(b'/');
    Ok(k)
}

/// `MB/g/{uuid}/{principal}`.
pub fn grant_key(id: &ObjectId, principal: &str) -> Result<Vec<u8>> {
    let mut k = grant_prefix(id);
    validate_token("principal", principal)?;
    k.extend_from_slice(principal.as_bytes());
    Ok(k)
}

/// `MB/g/{uuid}/`: the people a memory is shared with.
pub fn grant_prefix(id: &ObjectId) -> Vec<u8> {
    let mut k = P_MB_GRANT.to_vec();
    k.extend_from_slice(id.as_string().as_bytes());
    k.push(b'/');
    k
}

/// `MB/x/{uuid}`.
pub fn restricted_key(id: &ObjectId) -> Vec<u8> {
    let mut k = P_MB_RESTRICTED.to_vec();
    k.extend_from_slice(id.as_string().as_bytes());
    k
}

/// The memory id of an `MB/g/` or `MB/x/` key.
pub fn mb_object_id(key: &[u8]) -> Result<ObjectId> {
    let rest = key
        .strip_prefix(P_MB_GRANT)
        .or_else(|| key.strip_prefix(P_MB_RESTRICTED))
        .ok_or_else(|| BambooError::InvalidKey("not a share or restriction key".into()))?;
    let uuid = rest
        .get(..OBJECT_ID_LEN)
        .and_then(|b| std::str::from_utf8(b).ok())
        .ok_or_else(|| BambooError::InvalidKey("malformed share key".into()))?;
    ObjectId::parse(uuid)
}

/// The last `/`-separated segment of an `MB/` key (the team of an
/// `MB/m/` key, the principal of an `MB/r/` key, the team of `MB/t/`).
pub fn mb_last_segment(key: &[u8]) -> Result<String> {
    let s = std::str::from_utf8(key)
        .map_err(|_| BambooError::InvalidKey("membership key is not UTF-8".into()))?;
    s.rsplit('/')
        .next()
        .filter(|x| !x.is_empty())
        .map(str::to_string)
        .ok_or_else(|| BambooError::InvalidKey("malformed membership key".into()))
}

/// Longest principal name kept in an `AU/a/` key.
pub const MAX_AUDIT_ACTOR_LEN: usize = u16::MAX as usize;

/// Prefix of one principal's `AU/a/` entries.
pub fn audit_actor_prefix(actor: &str) -> Result<Vec<u8>> {
    let len = u16::try_from(actor.len())
        .map_err(|_| BambooError::InvalidKey("audit actor is too long".into()))?;
    let mut out = Vec::with_capacity(P_AUDIT_ACTOR.len() + 2 + actor.len());
    out.extend_from_slice(P_AUDIT_ACTOR);
    out.extend_from_slice(&len.to_be_bytes());
    out.extend_from_slice(actor.as_bytes());
    Ok(out)
}

/// All 18 prefixes, in declaration order.
pub const ALL_PREFIXES: [&[u8]; 18] = [
    P_VERTEX,
    P_EDGE,
    P_ADJ_OUT,
    P_ADJ_IN,
    P_LABEL,
    P_PROP_INDEX,
    P_POSTING,
    P_DOC_FREQ,
    P_FTS,
    P_VECTOR,
    P_TX,
    P_SCHEMA,
    P_CATALOG,
    P_SUGGESTION,
    P_VECTOR_INDEX,
    P_AUDIT,
    P_MEMBERSHIP,
    P_CONFIRM,
];

/// Maximum byte length of a label, relationship type, index name or term.
pub const MAX_TOKEN_LEN: usize = 255;

/// Validate a token embedded inside a key (`label`, `rel_type`, `index_name`,
/// `term`, schema name): non-empty, bounded, and free of `/` and NUL.
pub fn validate_token(kind: &str, s: &str) -> Result<()> {
    if s.is_empty() {
        return Err(BambooError::InvalidKey(format!("{kind} must not be empty")));
    }
    if s.len() > MAX_TOKEN_LEN {
        return Err(BambooError::InvalidKey(format!(
            "{kind} `{s}` exceeds {MAX_TOKEN_LEN} bytes"
        )));
    }
    if s.contains('/') || s.contains('\0') {
        return Err(BambooError::InvalidKey(format!(
            "{kind} `{s}` must not contain `/` or NUL"
        )));
    }
    Ok(())
}

/// Order-preserving encoding of indexable property values for `PI/` keys.
#[derive(Clone, Debug, PartialEq)]
pub enum SortableValue {
    Bool(bool),
    Int(i64),
    Float(f64),
    String(String),
}

const TAG_BOOL: u8 = 0x10;
const TAG_INT: u8 = 0x20;
const TAG_FLOAT: u8 = 0x21;
const TAG_STRING: u8 = 0x30;

impl SortableValue {
    /// Convert an indexable property value; `None` for null, NaN, lists, maps.
    pub fn from_value(v: &Value) -> Option<SortableValue> {
        match v {
            Value::Bool(b) => Some(SortableValue::Bool(*b)),
            Value::Int(i) => Some(SortableValue::Int(*i)),
            Value::Float(f) if f.is_nan() => None,
            Value::Float(f) => Some(SortableValue::Float(if *f == 0.0 { 0.0 } else { *f })),
            Value::String(s) => Some(SortableValue::String(s.clone())),
            _ => None,
        }
    }

    pub fn to_value(&self) -> Value {
        match self {
            SortableValue::Bool(b) => Value::Bool(*b),
            SortableValue::Int(i) => Value::Int(*i),
            SortableValue::Float(f) => Value::Float(*f),
            SortableValue::String(s) => Value::String(s.clone()),
        }
    }

    /// Append the order-preserving encoding.
    pub fn encode_into(&self, out: &mut Vec<u8>) {
        match self {
            SortableValue::Bool(b) => {
                out.push(TAG_BOOL);
                out.push(u8::from(*b));
            }
            SortableValue::Int(i) => {
                out.push(TAG_INT);
                out.extend_from_slice(&sortable_i64(*i));
            }
            SortableValue::Float(f) => {
                out.push(TAG_FLOAT);
                out.extend_from_slice(&sortable_f64(*f));
            }
            SortableValue::String(s) => {
                out.push(TAG_STRING);
                for &b in s.as_bytes() {
                    match b {
                        0x00 => out.extend_from_slice(&[0x01, 0x01]),
                        0x01 => out.extend_from_slice(&[0x01, 0x02]),
                        _ => out.push(b),
                    }
                }
                out.push(0x00);
            }
        }
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut v = Vec::new();
        self.encode_into(&mut v);
        v
    }

    /// Decode a full encoded value; the slice must be consumed entirely.
    pub fn decode(b: &[u8]) -> Result<SortableValue> {
        let (tag, rest) = b
            .split_first()
            .ok_or_else(|| BambooError::InvalidKey("empty sortable value".into()))?;
        match *tag {
            TAG_BOOL => match rest {
                [0] => Ok(SortableValue::Bool(false)),
                [1] => Ok(SortableValue::Bool(true)),
                _ => Err(BambooError::InvalidKey("bad bool encoding".into())),
            },
            TAG_INT => Ok(SortableValue::Int(unsortable_i64(fixed8(rest)?))),
            TAG_FLOAT => Ok(SortableValue::Float(unsortable_f64(fixed8(rest)?))),
            TAG_STRING => {
                let (last, body) = rest
                    .split_last()
                    .ok_or_else(|| BambooError::InvalidKey("unterminated string".into()))?;
                if *last != 0x00 {
                    return Err(BambooError::InvalidKey("unterminated string".into()));
                }
                let mut out = Vec::with_capacity(body.len());
                let mut i = 0;
                while i < body.len() {
                    match body[i] {
                        0x00 => return Err(BambooError::InvalidKey("embedded terminator".into())),
                        0x01 => {
                            match body.get(i + 1) {
                                Some(0x01) => out.push(0x00),
                                Some(0x02) => out.push(0x01),
                                _ => return Err(BambooError::InvalidKey("bad escape".into())),
                            }
                            i += 2;
                        }
                        b => {
                            out.push(b);
                            i += 1;
                        }
                    }
                }
                String::from_utf8(out)
                    .map(SortableValue::String)
                    .map_err(|_| BambooError::InvalidKey("string value not UTF-8".into()))
            }
            t => Err(BambooError::InvalidKey(format!(
                "unknown sortable tag {t:#x}"
            ))),
        }
    }
}

fn fixed8(b: &[u8]) -> Result<[u8; 8]> {
    b.try_into()
        .map_err(|_| BambooError::InvalidKey("expected 8-byte numeric encoding".into()))
}

/// Sign-bit-flipped big-endian `i64`.
pub fn sortable_i64(v: i64) -> [u8; 8] {
    ((v as u64) ^ (1u64 << 63)).to_be_bytes()
}

pub fn unsortable_i64(b: [u8; 8]) -> i64 {
    (u64::from_be_bytes(b) ^ (1u64 << 63)) as i64
}

/// IEEE-754 total-order sortable big-endian `f64`.
pub fn sortable_f64(v: f64) -> [u8; 8] {
    let bits = v.to_bits();
    let flipped = if bits >> 63 == 1 {
        !bits
    } else {
        bits ^ (1u64 << 63)
    };
    flipped.to_be_bytes()
}

pub fn unsortable_f64(b: [u8; 8]) -> f64 {
    let u = u64::from_be_bytes(b);
    let bits = if u >> 63 == 1 { u ^ (1u64 << 63) } else { !u };
    f64::from_bits(bits)
}

/// A fully decoded SlateDB key.
#[derive(Clone, Debug, PartialEq)]
pub enum Key {
    Vertex(ObjectId),
    Edge(ObjectId),
    AdjOut {
        src: ObjectId,
        rel_type: String,
        dst: ObjectId,
        edge: ObjectId,
    },
    AdjIn {
        dst: ObjectId,
        rel_type: String,
        src: ObjectId,
        edge: ObjectId,
    },
    Label {
        label: String,
        id: ObjectId,
    },
    PropIndex {
        index: String,
        value: SortableValue,
        id: ObjectId,
    },
    Posting {
        term: String,
        id: ObjectId,
    },
    DocFreq {
        term: String,
    },
    FtsStats,
    /// Version of the text analysis the `FT/` entries were built with.
    FtsVersion,
    /// Present while entries of an older analysis are still being removed
    /// after a keyword index rebuild; holds that older version.
    FtsCleanup,
    /// The vector of a memory, or of its first piece.
    Vector(ObjectId),
    /// The vector of a later piece of a long memory (`piece >= 1`):
    /// `VEC/{uuid}/{piece}`, three decimal digits.
    VectorPiece {
        id: ObjectId,
        piece: u16,
    },
    Tx(IdempotencyKey),
    Schema {
        kind: SchemaKind,
        name: String,
    },
    CatalogMeta,
    /// A suggested memory waiting for approval: `SG/{uuid}`.
    Suggestion(ObjectId),
    /// One audit entry: `AU/t/{!seq}{uuid}`, where `!seq` is the bitwise
    /// complement of the commit sequence (8 bytes, big-endian), so a forward
    /// scan reads the newest entries first.
    Audit {
        seq: u64,
        id: ObjectId,
    },
    /// Index entry (empty value) pointing at the [`Key::Audit`] with the same
    /// `seq` and `id`: `AU/a/{len}{actor}{!seq}{uuid}`, `len` the actor's
    /// byte length (2 bytes, big-endian).
    AuditByActor {
        actor: String,
        seq: u64,
        id: ObjectId,
    },
    /// Which IVF index versions are active or being built: `VI/meta`.
    IvfMeta,
    /// A cluster centre: `VI/{version}/c/{cluster}`.
    IvfCentroid {
        version: u64,
        cluster: u32,
    },
    /// A vector in a cluster's list (the value is the `VEC/` encoding):
    /// `VI/{version}/l/{cluster}/{uuid}/{piece}`.
    IvfEntry {
        version: u64,
        cluster: u32,
        id: ObjectId,
        piece: u16,
    },
    /// Which cluster a vector is listed in (`u32` LE), to remove it again:
    /// `VI/{version}/r/{uuid}/{piece}`.
    IvfOwner {
        version: u64,
        id: ObjectId,
        piece: u16,
    },
    /// Sequence number of the latest commit, written in every commit batch
    /// so readers can tell when a commit is visible (see `PartitionReader`).
    CatalogSeq,
}

fn push_id(out: &mut Vec<u8>, id: &ObjectId) {
    id.write_to(out);
}

impl Key {
    /// Encode, validating embedded tokens.
    pub fn encode(&self) -> Result<Vec<u8>> {
        let mut out = Vec::with_capacity(96);
        match self {
            Key::Vertex(id) => {
                out.extend_from_slice(P_VERTEX);
                push_id(&mut out, id);
            }
            Key::Edge(id) => {
                out.extend_from_slice(P_EDGE);
                push_id(&mut out, id);
            }
            Key::AdjOut {
                src,
                rel_type,
                dst,
                edge,
            } => {
                validate_token("relationship type", rel_type)?;
                out.extend_from_slice(P_ADJ_OUT);
                push_id(&mut out, src);
                out.push(b'/');
                out.extend_from_slice(rel_type.as_bytes());
                out.push(b'/');
                push_id(&mut out, dst);
                out.push(b'/');
                push_id(&mut out, edge);
            }
            Key::AdjIn {
                dst,
                rel_type,
                src,
                edge,
            } => {
                validate_token("relationship type", rel_type)?;
                out.extend_from_slice(P_ADJ_IN);
                push_id(&mut out, dst);
                out.push(b'/');
                out.extend_from_slice(rel_type.as_bytes());
                out.push(b'/');
                push_id(&mut out, src);
                out.push(b'/');
                push_id(&mut out, edge);
            }
            Key::Label { label, id } => {
                validate_token("label", label)?;
                out.extend_from_slice(P_LABEL);
                out.extend_from_slice(label.as_bytes());
                out.push(b'/');
                push_id(&mut out, id);
            }
            Key::PropIndex { index, value, id } => {
                validate_token("index name", index)?;
                out.extend_from_slice(P_PROP_INDEX);
                out.extend_from_slice(index.as_bytes());
                out.push(b'/');
                value.encode_into(&mut out);
                out.push(b'/');
                push_id(&mut out, id);
            }
            Key::Posting { term, id } => {
                validate_token("term", term)?;
                out.extend_from_slice(P_POSTING);
                out.extend_from_slice(term.as_bytes());
                out.push(b'/');
                push_id(&mut out, id);
            }
            Key::DocFreq { term } => {
                validate_token("term", term)?;
                out.extend_from_slice(P_DOC_FREQ);
                out.extend_from_slice(term.as_bytes());
            }
            Key::FtsStats => out.extend_from_slice(b"FTS/stats"),
            Key::FtsVersion => out.extend_from_slice(b"FTS/version"),
            Key::FtsCleanup => out.extend_from_slice(b"FTS/cleanup"),
            Key::Vector(id) => {
                out.extend_from_slice(P_VECTOR);
                push_id(&mut out, id);
            }
            Key::VectorPiece { id, piece } => {
                if *piece == 0 || *piece > MAX_VECTOR_PIECE {
                    return Err(bad(&format!(
                        "vector piece must be 1..={MAX_VECTOR_PIECE}, got {piece}"
                    )));
                }
                out.extend_from_slice(P_VECTOR);
                push_id(&mut out, id);
                out.extend_from_slice(format!("/{piece:03}").as_bytes());
            }
            Key::Tx(k) => {
                out.extend_from_slice(P_TX);
                out.extend_from_slice(k.as_str().as_bytes());
            }
            Key::Schema { kind, name } => {
                validate_token("schema name", name)?;
                out.extend_from_slice(P_SCHEMA);
                out.extend_from_slice(kind.as_str().as_bytes());
                out.push(b'/');
                out.extend_from_slice(name.as_bytes());
            }
            Key::CatalogMeta => out.extend_from_slice(b"CAT/meta"),
            Key::CatalogSeq => out.extend_from_slice(b"CAT/seq"),
            Key::Suggestion(id) => {
                out.extend_from_slice(P_SUGGESTION);
                push_id(&mut out, id);
            }
            Key::Audit { seq, id } => {
                out.extend_from_slice(P_AUDIT_TIME);
                out.extend_from_slice(&(!seq).to_be_bytes());
                push_id(&mut out, id);
            }
            Key::AuditByActor { actor, seq, id } => {
                out = audit_actor_prefix(actor)?;
                out.extend_from_slice(&(!seq).to_be_bytes());
                push_id(&mut out, id);
            }
            Key::IvfMeta => out.extend_from_slice(b"VI/meta"),
            Key::IvfCentroid { version, cluster } => {
                check_cluster(*cluster)?;
                out.extend_from_slice(&ivf_version_prefix(*version));
                out.extend_from_slice(format!("c/{cluster:05}").as_bytes());
            }
            Key::IvfEntry {
                version,
                cluster,
                id,
                piece,
            } => {
                check_cluster(*cluster)?;
                check_ivf_piece(*piece)?;
                out.extend_from_slice(&ivf_list_prefix(*version, *cluster)?);
                push_id(&mut out, id);
                out.extend_from_slice(format!("/{piece:03}").as_bytes());
            }
            Key::IvfOwner { version, id, piece } => {
                check_ivf_piece(*piece)?;
                out.extend_from_slice(&ivf_owner_prefix(*version, id));
                out.extend_from_slice(format!("{piece:03}").as_bytes());
            }
        }
        Ok(out)
    }

    /// Decode any key produced by [`Key::encode`].
    pub fn decode(b: &[u8]) -> Result<Key> {
        if let Some(r) = b.strip_prefix(P_VERTEX) {
            return Ok(Key::Vertex(ObjectId::parse_bytes(r)?));
        }
        if let Some(r) = b.strip_prefix(P_EDGE) {
            return Ok(Key::Edge(ObjectId::parse_bytes(r)?));
        }
        if let Some(r) = b.strip_prefix(P_ADJ_OUT) {
            let (a, t, c, e) = decode_adjacency(r)?;
            return Ok(Key::AdjOut {
                src: a,
                rel_type: t,
                dst: c,
                edge: e,
            });
        }
        if let Some(r) = b.strip_prefix(P_ADJ_IN) {
            let (a, t, c, e) = decode_adjacency(r)?;
            return Ok(Key::AdjIn {
                dst: a,
                rel_type: t,
                src: c,
                edge: e,
            });
        }
        if let Some(r) = b.strip_prefix(P_LABEL) {
            let (label, id) = decode_token_then_id(r, "label")?;
            return Ok(Key::Label { label, id });
        }
        if let Some(r) = b.strip_prefix(P_PROP_INDEX) {
            let slash = r
                .iter()
                .position(|c| *c == b'/')
                .ok_or_else(|| bad("PI/ key missing index separator"))?;
            let index = token(&r[..slash], "index name")?;
            let rest = &r[slash + 1..];
            if rest.len() < OBJECT_ID_LEN + 2 || rest[rest.len() - OBJECT_ID_LEN - 1] != b'/' {
                return Err(bad("PI/ key missing value/uuid"));
            }
            let id = ObjectId::parse_bytes(&rest[rest.len() - OBJECT_ID_LEN..])?;
            let value = SortableValue::decode(&rest[..rest.len() - OBJECT_ID_LEN - 1])?;
            return Ok(Key::PropIndex { index, value, id });
        }
        if let Some(r) = b.strip_prefix(P_POSTING) {
            let (term, id) = decode_token_then_id(r, "term")?;
            return Ok(Key::Posting { term, id });
        }
        if let Some(r) = b.strip_prefix(P_DOC_FREQ) {
            return Ok(Key::DocFreq {
                term: token(r, "term")?,
            });
        }
        if b == b"FTS/stats" {
            return Ok(Key::FtsStats);
        }
        if b == b"FTS/version" {
            return Ok(Key::FtsVersion);
        }
        if b == b"FTS/cleanup" {
            return Ok(Key::FtsCleanup);
        }
        if let Some(r) = b.strip_prefix(P_VECTOR) {
            if r.len() == OBJECT_ID_LEN {
                return Ok(Key::Vector(ObjectId::parse_bytes(r)?));
            }
            let id = ObjectId::parse_bytes(
                r.get(..OBJECT_ID_LEN)
                    .ok_or_else(|| bad("VEC/ key too short"))?,
            )?;
            let piece = match &r[OBJECT_ID_LEN..] {
                [b'/', d @ ..] if d.len() == 3 && d.iter().all(u8::is_ascii_digit) => {
                    d.iter().fold(0u16, |n, c| n * 10 + u16::from(c - b'0'))
                }
                _ => return Err(bad("VEC/ key has a malformed piece number")),
            };
            if piece == 0 || piece > MAX_VECTOR_PIECE {
                return Err(bad("VEC/ key piece out of range"));
            }
            return Ok(Key::VectorPiece { id, piece });
        }
        if let Some(r) = b.strip_prefix(P_TX) {
            let s = std::str::from_utf8(r).map_err(|_| bad("TX/ key not UTF-8"))?;
            return Ok(Key::Tx(IdempotencyKey::new(s)?));
        }
        if let Some(r) = b.strip_prefix(P_SCHEMA) {
            let slash = r
                .iter()
                .position(|c| *c == b'/')
                .ok_or_else(|| bad("SC/ key missing kind separator"))?;
            let kind = SchemaKind::parse(
                std::str::from_utf8(&r[..slash]).map_err(|_| bad("SC/ kind not UTF-8"))?,
            )?;
            let name = token(&r[slash + 1..], "schema name")?;
            return Ok(Key::Schema { kind, name });
        }
        if b == b"CAT/meta" {
            return Ok(Key::CatalogMeta);
        }
        if b == b"CAT/seq" {
            return Ok(Key::CatalogSeq);
        }
        if let Some(r) = b.strip_prefix(P_VECTOR_INDEX) {
            return decode_ivf(r);
        }
        if let Some(r) = b.strip_prefix(P_SUGGESTION) {
            if r.len() != OBJECT_ID_LEN {
                return Err(bad("SG/ key has the wrong length"));
            }
            return Ok(Key::Suggestion(ObjectId::parse_bytes(r)?));
        }
        if let Some(r) = b.strip_prefix(P_AUDIT_TIME) {
            let (seq, id) = audit_tail(r)?;
            return Ok(Key::Audit { seq, id });
        }
        if let Some(r) = b.strip_prefix(P_AUDIT_ACTOR) {
            let (len, rest) = r
                .split_first_chunk::<2>()
                .ok_or_else(|| bad("AU/a/ key too short"))?;
            let len = usize::from(u16::from_be_bytes(*len));
            let actor = rest.get(..len).ok_or_else(|| bad("AU/a/ key too short"))?;
            let actor = std::str::from_utf8(actor)
                .map_err(|_| bad("AU/a/ actor not UTF-8"))?
                .to_string();
            let (seq, id) = audit_tail(&rest[len..])?;
            return Ok(Key::AuditByActor { actor, seq, id });
        }
        Err(bad(&format!("unrecognised key {}", render_key(b))))
    }
}

/// `{!seq}{uuid}`, the end of both kinds of `AU/` key.
fn audit_tail(r: &[u8]) -> Result<(u64, ObjectId)> {
    let (seq, id) = r
        .split_first_chunk::<8>()
        .ok_or_else(|| bad("AU/ key has the wrong length"))?;
    if id.len() != OBJECT_ID_LEN {
        return Err(bad("AU/ key has the wrong length"));
    }
    Ok((!u64::from_be_bytes(*seq), ObjectId::parse_bytes(id)?))
}

fn bad(msg: &str) -> BambooError {
    BambooError::InvalidKey(msg.to_string())
}

fn token(b: &[u8], kind: &str) -> Result<String> {
    let s = std::str::from_utf8(b).map_err(|_| bad(&format!("{kind} not UTF-8")))?;
    validate_token(kind, s)?;
    Ok(s.to_string())
}

fn decode_token_then_id(r: &[u8], kind: &str) -> Result<(String, ObjectId)> {
    if r.len() < OBJECT_ID_LEN + 2 || r[r.len() - OBJECT_ID_LEN - 1] != b'/' {
        return Err(bad(&format!("malformed {kind} key")));
    }
    let tok = token(&r[..r.len() - OBJECT_ID_LEN - 1], kind)?;
    let id = ObjectId::parse_bytes(&r[r.len() - OBJECT_ID_LEN..])?;
    Ok((tok, id))
}

/// `{uuid}/{type}/{uuid}/{uuid}`
fn decode_adjacency(r: &[u8]) -> Result<(ObjectId, String, ObjectId, ObjectId)> {
    let tail = 2 * OBJECT_ID_LEN + 2; // "/{uuid}/{uuid}"
    if r.len() < OBJECT_ID_LEN + 2 + tail || r[OBJECT_ID_LEN] != b'/' {
        return Err(bad("malformed adjacency key"));
    }
    let a = ObjectId::parse_bytes(&r[..OBJECT_ID_LEN])?;
    let rest = &r[OBJECT_ID_LEN + 1..];
    let type_end = rest.len() - tail;
    if rest[type_end] != b'/' || rest[type_end + 1 + OBJECT_ID_LEN] != b'/' {
        return Err(bad("malformed adjacency key"));
    }
    let t = token(&rest[..type_end], "relationship type")?;
    let c = ObjectId::parse_bytes(&rest[type_end + 1..type_end + 1 + OBJECT_ID_LEN])?;
    let e = ObjectId::parse_bytes(&rest[type_end + 2 + OBJECT_ID_LEN..])?;
    Ok((a, t, c, e))
}

/// Render arbitrary key bytes as printable text (`\xNN` escapes).
pub fn render_key(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len());
    for &c in b {
        if (0x20..0x7f).contains(&c) && c != b'\\' {
            s.push(c as char);
        } else {
            s.push_str(&format!("\\x{c:02x}"));
        }
    }
    s
}

impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.encode() {
            Ok(b) => f.write_str(&render_key(&b)),
            Err(e) => write!(f, "<invalid key: {e}>"),
        }
    }
}

// ----- prefix builders used by scans -------------------------------------------------

fn with_prefix(p: &[u8], parts: &[&[u8]]) -> Vec<u8> {
    let mut out = p.to_vec();
    for part in parts {
        out.extend_from_slice(part);
        out.push(b'/');
    }
    out
}

/// Most IVF clusters per index version.
pub const MAX_IVF_CLUSTERS: u32 = 65_536;

fn check_cluster(c: u32) -> Result<()> {
    if c >= MAX_IVF_CLUSTERS {
        return Err(bad(&format!(
            "IVF cluster must be below {MAX_IVF_CLUSTERS}, got {c}"
        )));
    }
    Ok(())
}

fn check_ivf_piece(p: u16) -> Result<()> {
    if p > MAX_VECTOR_PIECE {
        return Err(bad(&format!(
            "vector piece must be 0..={MAX_VECTOR_PIECE}, got {p}"
        )));
    }
    Ok(())
}

/// `VI/{version}/`: everything of one IVF index version.
pub fn ivf_version_prefix(version: u64) -> Vec<u8> {
    format!("VI/{version:016x}/").into_bytes()
}

/// `VI/{version}/c/`: the cluster centres of one version.
pub fn ivf_centroids_prefix(version: u64) -> Vec<u8> {
    format!("VI/{version:016x}/c/").into_bytes()
}

/// `VI/{version}/l/{cluster}/`: the vectors listed in one cluster.
pub fn ivf_list_prefix(version: u64, cluster: u32) -> Result<Vec<u8>> {
    check_cluster(cluster)?;
    Ok(format!("VI/{version:016x}/l/{cluster:05}/").into_bytes())
}

/// `VI/{version}/r/{uuid}/`: which clusters an object's vectors are in.
pub fn ivf_owner_prefix(version: u64, id: &ObjectId) -> Vec<u8> {
    format!("VI/{version:016x}/r/{}/", id.as_string()).into_bytes()
}

fn three_digits(b: &[u8]) -> Result<u16> {
    if b.len() != 3 || !b.iter().all(u8::is_ascii_digit) {
        return Err(bad("VI/ key has a malformed piece number"));
    }
    let p = b.iter().fold(0u16, |n, c| n * 10 + u16::from(c - b'0'));
    check_ivf_piece(p)?;
    Ok(p)
}

fn decode_ivf(r: &[u8]) -> Result<Key> {
    if r == b"meta" {
        return Ok(Key::IvfMeta);
    }
    let text = std::str::from_utf8(r).map_err(|_| bad("VI/ key not UTF-8"))?;
    let (ver, rest) = text
        .split_once('/')
        .ok_or_else(|| bad("VI/ key missing version"))?;
    if ver.len() != 16 {
        return Err(bad("VI/ key version must be 16 hex digits"));
    }
    let version = u64::from_str_radix(ver, 16).map_err(|_| bad("VI/ key version not hex"))?;
    let cluster = |c: &str| -> Result<u32> {
        if c.len() != 5 || !c.bytes().all(|b| b.is_ascii_digit()) {
            return Err(bad("VI/ key has a malformed cluster"));
        }
        let n: u32 = c.parse().map_err(|_| bad("VI/ key cluster"))?;
        check_cluster(n)?;
        Ok(n)
    };
    let uuid_piece = |s: &str| -> Result<(ObjectId, u16)> {
        let b = s.as_bytes();
        if b.len() != OBJECT_ID_LEN + 4 || b[OBJECT_ID_LEN] != b'/' {
            return Err(bad("VI/ key has a malformed object id"));
        }
        Ok((
            ObjectId::parse_bytes(&b[..OBJECT_ID_LEN])?,
            three_digits(&b[OBJECT_ID_LEN + 1..])?,
        ))
    };
    match rest.split_once('/') {
        Some(("c", c)) => Ok(Key::IvfCentroid {
            version,
            cluster: cluster(c)?,
        }),
        Some(("l", tail)) => {
            let (c, rest) = tail
                .split_once('/')
                .ok_or_else(|| bad("VI/ list key missing object"))?;
            let (id, piece) = uuid_piece(rest)?;
            Ok(Key::IvfEntry {
                version,
                cluster: cluster(c)?,
                id,
                piece,
            })
        }
        Some(("r", tail)) => {
            let (id, piece) = uuid_piece(tail)?;
            Ok(Key::IvfOwner { version, id, piece })
        }
        _ => Err(bad("VI/ key of unknown kind")),
    }
}

/// `AO/{src}/`
pub fn adj_out_prefix(src: &ObjectId) -> Vec<u8> {
    with_prefix(P_ADJ_OUT, &[src.as_string().as_bytes()])
}

/// `AO/{src}/{type}/`
pub fn adj_out_type_prefix(src: &ObjectId, rel_type: &str) -> Result<Vec<u8>> {
    validate_token("relationship type", rel_type)?;
    Ok(with_prefix(
        P_ADJ_OUT,
        &[src.as_string().as_bytes(), rel_type.as_bytes()],
    ))
}

/// `AI/{dst}/`
pub fn adj_in_prefix(dst: &ObjectId) -> Vec<u8> {
    with_prefix(P_ADJ_IN, &[dst.as_string().as_bytes()])
}

/// `AI/{dst}/{type}/`
pub fn adj_in_type_prefix(dst: &ObjectId, rel_type: &str) -> Result<Vec<u8>> {
    validate_token("relationship type", rel_type)?;
    Ok(with_prefix(
        P_ADJ_IN,
        &[dst.as_string().as_bytes(), rel_type.as_bytes()],
    ))
}

/// Highest piece number of a long memory's vectors (piece 0 is `VEC/{uuid}`).
pub const MAX_VECTOR_PIECE: u16 = 63;

/// `VEC/{uuid}/`: the later pieces of one memory's vectors.
pub fn vector_pieces_prefix(id: &ObjectId) -> Vec<u8> {
    let mut out = P_VECTOR.to_vec();
    push_id(&mut out, id);
    out.push(b'/');
    out
}

/// `LB/{label}/`
pub fn label_prefix(label: &str) -> Result<Vec<u8>> {
    validate_token("label", label)?;
    Ok(with_prefix(P_LABEL, &[label.as_bytes()]))
}

/// `PI/{index}/`
pub fn prop_index_prefix(index: &str) -> Result<Vec<u8>> {
    validate_token("index name", index)?;
    Ok(with_prefix(P_PROP_INDEX, &[index.as_bytes()]))
}

/// `PI/{index}/{value}/`
pub fn prop_index_value_prefix(index: &str, value: &SortableValue) -> Result<Vec<u8>> {
    let mut out = prop_index_prefix(index)?;
    value.encode_into(&mut out);
    out.push(b'/');
    Ok(out)
}

/// `FT/{term}/`
pub fn posting_prefix(term: &str) -> Result<Vec<u8>> {
    validate_token("term", term)?;
    Ok(with_prefix(P_POSTING, &[term.as_bytes()]))
}

/// `SC/{kind}/`
pub fn schema_prefix(kind: SchemaKind) -> Vec<u8> {
    with_prefix(P_SCHEMA, &[kind.as_str().as_bytes()])
}

/// Smallest key strictly greater than every key starting with `prefix`
/// (`None` when the prefix is all `0xff`).
pub fn prefix_upper_bound(prefix: &[u8]) -> Option<Vec<u8>> {
    let mut v = prefix.to_vec();
    while let Some(last) = v.pop() {
        if last < 0xff {
            v.push(last + 1);
            return Some(v);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    #[test]
    fn confirmation_keys_round_trip() {
        let id = ObjectId::new();
        let k = confirm_key(&id, "team/ops lead").unwrap();
        assert!(k.starts_with(&confirm_prefix(&id)));
        assert_eq!(
            parse_confirm_key(&k).unwrap(),
            (id, "team/ops lead".to_string())
        );
        assert!(confirm_key(&id, "").is_err());
        assert!(parse_confirm_key(&confirm_prefix(&id)).is_err());
        assert!(parse_confirm_key(b"CF/short/x").is_err());
        assert!(parse_confirm_key(b"V/x").is_err());
    }

    use super::*;
    use proptest::prelude::*;

    fn arb_id() -> impl Strategy<Value = ObjectId> {
        (0u64..(1 << 48), any::<u16>(), any::<u64>()).prop_map(|(ms, a, b)| {
            let mut bytes = [0u8; 16];
            bytes[0..6].copy_from_slice(&ms.to_be_bytes()[2..8]);
            bytes[6] = 0x70 | ((a >> 8) as u8 & 0x0f);
            bytes[7] = a as u8;
            bytes[8] = 0x80 | ((b >> 56) as u8 & 0x3f);
            bytes[9..16].copy_from_slice(&b.to_be_bytes()[1..8]);
            ObjectId::from_uuid(uuid::Uuid::from_bytes(bytes)).unwrap()
        })
    }

    fn arb_token() -> impl Strategy<Value = String> {
        "[A-Za-z0-9_\\-\\.$é]{1,24}"
    }

    fn arb_sortable() -> impl Strategy<Value = SortableValue> {
        prop_oneof![
            any::<bool>().prop_map(SortableValue::Bool),
            any::<i64>().prop_map(SortableValue::Int),
            any::<f64>()
                .prop_filter("nan", |f| !f.is_nan())
                .prop_map(|f| SortableValue::Float(if f == 0.0 { 0.0 } else { f })),
            ".{0,20}".prop_map(SortableValue::String),
            proptest::collection::vec(0u8..4, 0..6)
                .prop_map(|v| SortableValue::String(v.into_iter().map(|b| b as char).collect())),
        ]
    }

    fn arb_key() -> impl Strategy<Value = Key> {
        prop_oneof![
            arb_id().prop_map(Key::Vertex),
            arb_id().prop_map(Key::Edge),
            (arb_id(), arb_token(), arb_id(), arb_id()).prop_map(|(src, rel_type, dst, edge)| {
                Key::AdjOut {
                    src,
                    rel_type,
                    dst,
                    edge,
                }
            }),
            (arb_id(), arb_token(), arb_id(), arb_id()).prop_map(|(dst, rel_type, src, edge)| {
                Key::AdjIn {
                    dst,
                    rel_type,
                    src,
                    edge,
                }
            }),
            (arb_token(), arb_id()).prop_map(|(label, id)| Key::Label { label, id }),
            (arb_token(), arb_sortable(), arb_id()).prop_map(|(index, value, id)| Key::PropIndex {
                index,
                value,
                id
            }),
            (arb_token(), arb_id()).prop_map(|(term, id)| Key::Posting { term, id }),
            arb_token().prop_map(|term| Key::DocFreq { term }),
            Just(Key::FtsStats),
            Just(Key::FtsVersion),
            Just(Key::FtsCleanup),
            arb_id().prop_map(Key::Vector),
            (arb_id(), 1..=MAX_VECTOR_PIECE).prop_map(|(id, piece)| Key::VectorPiece { id, piece }),
            "[ -~]{1,64}".prop_map(|s| Key::Tx(IdempotencyKey::new(s).unwrap())),
            (
                prop_oneof![
                    Just(SchemaKind::Property),
                    Just(SchemaKind::Fulltext),
                    Just(SchemaKind::Vector)
                ],
                arb_token()
            )
                .prop_map(|(kind, name)| Key::Schema { kind, name }),
            Just(Key::CatalogMeta),
            Just(Key::CatalogSeq),
            arb_id().prop_map(Key::Suggestion),
            (any::<u64>(), arb_id()).prop_map(|(seq, id)| Key::Audit { seq, id }),
            ("[ -~/\\u{e9}]{0,40}", any::<u64>(), arb_id())
                .prop_map(|(actor, seq, id)| Key::AuditByActor { actor, seq, id }),
            Just(Key::IvfMeta),
            (any::<u64>(), 0..MAX_IVF_CLUSTERS)
                .prop_map(|(version, cluster)| Key::IvfCentroid { version, cluster }),
            (
                any::<u64>(),
                0..MAX_IVF_CLUSTERS,
                arb_id(),
                0..=MAX_VECTOR_PIECE
            )
                .prop_map(|(version, cluster, id, piece)| Key::IvfEntry {
                    version,
                    cluster,
                    id,
                    piece
                }),
            (any::<u64>(), arb_id(), 0..=MAX_VECTOR_PIECE)
                .prop_map(|(version, id, piece)| Key::IvfOwner { version, id, piece }),
        ]
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]

        #[test]
        fn every_key_round_trips(k in arb_key()) {
            let enc = k.encode().unwrap();
            prop_assert_eq!(Key::decode(&enc).unwrap(), k);
        }

        #[test]
        fn sortable_values_round_trip(v in arb_sortable()) {
            prop_assert_eq!(SortableValue::decode(&v.encode()).unwrap(), v);
        }

        #[test]
        fn int_index_keys_sort_numerically(a in any::<i64>(), b in any::<i64>(), ia in arb_id(), ib in arb_id()) {
            let ka = Key::PropIndex { index: "n".into(), value: SortableValue::Int(a), id: ia }.encode().unwrap();
            let kb = Key::PropIndex { index: "n".into(), value: SortableValue::Int(b), id: ib }.encode().unwrap();
            prop_assert_eq!((a, ia).cmp(&(b, ib)), ka.cmp(&kb));
        }

        #[test]
        fn float_index_keys_sort_numerically(a in any::<f64>(), b in any::<f64>()) {
            prop_assume!(!a.is_nan() && !b.is_nan());
            let (a, b) = (if a == 0.0 { 0.0 } else { a }, if b == 0.0 { 0.0 } else { b });
            let ea = SortableValue::Float(a).encode();
            let eb = SortableValue::Float(b).encode();
            prop_assert_eq!(a.partial_cmp(&b).unwrap(), ea.cmp(&eb));
        }

        #[test]
        fn string_index_keys_sort_lexicographically(a in ".{0,12}", b in ".{0,12}", ia in arb_id(), ib in arb_id()) {
            let ka = Key::PropIndex { index: "s".into(), value: SortableValue::String(a.clone()), id: ia }.encode().unwrap();
            let kb = Key::PropIndex { index: "s".into(), value: SortableValue::String(b.clone()), id: ib }.encode().unwrap();
            prop_assert_eq!((a.as_bytes(), ia).cmp(&(b.as_bytes(), ib)), ka.cmp(&kb));
        }

        #[test]
        fn vertex_keys_sort_by_id(a in arb_id(), b in arb_id()) {
            let ka = Key::Vertex(a).encode().unwrap();
            let kb = Key::Vertex(b).encode().unwrap();
            prop_assert_eq!(a.cmp(&b), ka.cmp(&kb));
            let va = Key::Vector(a).encode().unwrap();
            let vb = Key::Vector(b).encode().unwrap();
            prop_assert_eq!(a.cmp(&b), va.cmp(&vb));
        }

        #[test]
        fn adjacency_keys_group_under_source_prefix(src in arb_id(), t in arb_token(), dst in arb_id(), e in arb_id()) {
            let k = Key::AdjOut { src, rel_type: t.clone(), dst, edge: e }.encode().unwrap();
            prop_assert!(k.starts_with(&adj_out_prefix(&src)));
            prop_assert!(k.starts_with(&adj_out_type_prefix(&src, &t).unwrap()));
            let k = Key::AdjIn { dst, rel_type: t.clone(), src, edge: e }.encode().unwrap();
            prop_assert!(k.starts_with(&adj_in_prefix(&dst)));
            prop_assert!(k.starts_with(&adj_in_type_prefix(&dst, &t).unwrap()));
        }

        #[test]
        fn postings_and_labels_group_under_prefix(term in arb_token(), id in arb_id()) {
            let k = Key::Posting { term: term.clone(), id }.encode().unwrap();
            prop_assert!(k.starts_with(&posting_prefix(&term).unwrap()));
            let k = Key::Label { label: term.clone(), id }.encode().unwrap();
            prop_assert!(k.starts_with(&label_prefix(&term).unwrap()));
        }

        #[test]
        fn decode_never_panics(bytes in proptest::collection::vec(any::<u8>(), 0..128)) {
            let _ = Key::decode(&bytes);
        }
    }

    #[test]
    fn rejects_slashes_and_nul_in_tokens() {
        let id = ObjectId::new();
        assert!(Key::Label {
            label: "a/b".into(),
            id
        }
        .encode()
        .is_err());
        assert!(Key::Label {
            label: "a\0b".into(),
            id
        }
        .encode()
        .is_err());
        assert!(Key::Posting {
            term: String::new(),
            id
        }
        .encode()
        .is_err());
        assert!(Key::AdjOut {
            src: id,
            rel_type: "X/Y".into(),
            dst: id,
            edge: id
        }
        .encode()
        .is_err());
    }

    #[test]
    fn sample_keys_match_spec() {
        let f2 = ObjectId::parse("019a0100-0000-7000-8000-000000000006").unwrap();
        let f1 = ObjectId::parse("019a0000-0000-7000-8000-000000000004").unwrap();
        let e = ObjectId::parse("019a0100-0000-7000-8000-000000000106").unwrap();
        let k = Key::AdjOut {
            src: f2,
            rel_type: "SUPERSEDES".into(),
            dst: f1,
            edge: e,
        };
        assert_eq!(
            k.to_string(),
            "AO/019a0100-0000-7000-8000-000000000006/SUPERSEDES/019a0000-0000-7000-8000-000000000004/019a0100-0000-7000-8000-000000000106"
        );
        assert_eq!(
            Key::DocFreq {
                term: "err_504".into()
            }
            .to_string(),
            "FT$/err_504"
        );
        assert_eq!(Key::FtsStats.to_string(), "FTS/stats");
        assert_eq!(Key::FtsVersion.to_string(), "FTS/version");
        assert_eq!(Key::FtsCleanup.to_string(), "FTS/cleanup");
        assert_eq!(Key::CatalogMeta.to_string(), "CAT/meta");
        // FT/, FT$/ and FTS/ namespaces never overlap.
        assert!(!b"FT$/x".starts_with(P_POSTING));
        assert!(!b"FTS/stats".starts_with(P_POSTING));
    }

    #[test]
    fn prefix_upper_bound_works() {
        assert_eq!(prefix_upper_bound(b"V/"), Some(b"V0".to_vec()));
        assert_eq!(prefix_upper_bound(&[0x61, 0xff]), Some(vec![0x62]));
        assert_eq!(prefix_upper_bound(&[0xff]), None);
    }
}
