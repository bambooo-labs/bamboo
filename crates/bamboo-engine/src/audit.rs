// SPDX-License-Identifier: Elastic-2.0
//! Audit trail (`AU/t/{!seq}{uuid}`, indexed by principal under `AU/a/`).
//!
//! The partition writer adds one [`AuditRecord`] to every batch it commits,
//! in the same atomic `WriteBatch` as the change itself
//! ([`crate::writer::PartitionWriter::commit`]). So:
//!
//! * a write that fails (or is never committed) leaves no entry,
//! * a write retried with the same idempotency key within the idempotency
//!   window (`tx_ttl_secs`) is answered from `TX/` without a new batch, so
//!   it leaves exactly one entry (a retry after the window runs again),
//! * there is no way to edit or delete an entry: no statement, procedure or
//!   maintenance job writes under `AU/` except the commit itself.
//!
//! Entries live at `AU/t/{!seq}{uuid}`, so a forward scan reads the newest
//! first; entries made for a principal are also listed under
//! `AU/a/{len}{actor}{!seq}{uuid}`. Objects a statement removes as
//! housekeeping (expired suggestions) go into a second entry in the same
//! batch, made by `system`, so the caller's entry names only what they
//! changed.
//!
//! Entries are read with `CALL memory.audit(...)`. Visibility is checked
//! inside the scan ([`list`]): administrators see every entry, anyone else
//! only the entries for writes they made, read from their own `AU/a/` range.
//! Reading pages through the keys and stops once `limit` entries match or
//! an entry is older than `since`.

use crate::graph::TxObjects;
use crate::kv::KvRead;
use bamboo_core::error::{BambooError, Result};
use bamboo_core::keys::{
    audit_actor_prefix, mb_object_id, Key, P_AUDIT_TIME, P_MB_GRANT, P_MB_RESTRICTED,
};
use bamboo_core::model::{decode_record, encode_record, AuditRecord, Micros, AUDIT_MAX_IDS};
use bamboo_core::{ObjectId, ScopeSet};
use bytes::Bytes;
use std::collections::{BTreeMap, BTreeSet};

/// Actor recorded for writes the server makes on its own (consolidation
/// runs, vector-index builds, re-embedding).
pub const SYSTEM_ACTOR: &str = "system";

/// Who is writing and why; set on a [`crate::writer::WriteTxn`] before commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuditContext {
    pub actor: String,
    pub action: String,
    pub statement_sha256: Option<String>,
    /// The server's own maintenance (see [`AuditRecord::maintenance`]).
    pub maintenance: bool,
}

impl Default for AuditContext {
    /// A server-side write with no more specific description.
    fn default() -> Self {
        AuditContext::system("internal")
    }
}

impl AuditContext {
    /// A Cypher statement run by `scope.principal`.
    pub fn statement(scope: &ScopeSet, query: &str) -> Self {
        AuditContext {
            actor: scope.principal.clone(),
            action: "statement".into(),
            statement_sha256: Some(sha256_hex(query)),
            maintenance: false,
        }
    }

    /// An administrative command (`CREATE INDEX`, ...) run by `scope.principal`.
    pub fn admin(scope: &ScopeSet, query: &str) -> Self {
        AuditContext {
            action: "admin".into(),
            ..AuditContext::statement(scope, query)
        }
    }

    /// Maintenance the server does on its own.
    pub fn system(action: &str) -> Self {
        AuditContext {
            actor: SYSTEM_ACTOR.into(),
            action: action.into(),
            statement_sha256: None,
            maintenance: true,
        }
    }
}

/// Lowercase hex SHA-256 of `text`.
pub fn sha256_hex(text: &str) -> String {
    ring::digest::digest(&ring::digest::SHA256, text.as_bytes())
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Counts copied into the record (the statement's `WriteStats`).
#[derive(Clone, Copy, Debug, Default)]
pub struct AuditCounts {
    pub nodes_created: u64,
    pub nodes_deleted: u64,
    pub relationships_created: u64,
    pub relationships_deleted: u64,
    pub properties_set: u64,
}

/// Ids of the objects one entry lists.
#[derive(Default)]
struct Touched {
    created: Vec<ObjectId>,
    updated: Vec<ObjectId>,
    deleted: Vec<ObjectId>,
    omitted: u64,
}

impl Touched {
    fn add(&mut self, id: ObjectId, existed: bool, kept: bool) {
        if self.created.len() + self.updated.len() + self.deleted.len() >= AUDIT_MAX_IDS {
            self.omitted += 1;
            return;
        }
        match (existed, kept) {
            (false, _) => self.created.push(id),
            (true, true) => self.updated.push(id),
            (true, false) => self.deleted.push(id),
        }
    }
}

/// Build the `AU/` keys for a batch about to commit: the entry for `ctx`
/// listing which vertices, relationships and suggestions `pending` creates,
/// updates or deletes (from `objects`, without reading the store), its
/// `AU/a/` index key when it was made for a principal, and a `system`
/// entry for objects removed as housekeeping, if any.
pub fn entries(
    pending: &BTreeMap<Vec<u8>, Option<Bytes>>,
    objects: &TxObjects,
    ctx: &AuditContext,
    seq: u64,
    at: Micros,
    idempotency_key: Option<String>,
    counts: AuditCounts,
) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let (mut mine, mut swept) = (Touched::default(), Touched::default());
    // Vertices whose vectors alone (re-embedding) or shares changed: listed
    // as updated unless the batch also writes the vertex itself.
    let mut listed: BTreeSet<ObjectId> = BTreeSet::new();
    let mut vectors_only: BTreeSet<ObjectId> = BTreeSet::new();
    for (k, _) in pending {
        // A share (`MB/g/`) or restriction (`MB/x/`) changes who can read a
        // memory: the entry lists the memory as updated.
        if k.starts_with(P_MB_GRANT) || k.starts_with(P_MB_RESTRICTED) {
            if let Ok(id) = mb_object_id(k) {
                vectors_only.insert(id);
            }
        }
    }
    for (k, v) in pending {
        let id = match Key::decode(k) {
            Ok(Key::Vertex(id) | Key::Edge(id) | Key::Suggestion(id)) => id,
            Ok(Key::Vector(id) | Key::VectorPiece { id, .. }) => {
                vectors_only.insert(id);
                continue;
            }
            _ => continue,
        };
        listed.insert(id);
        let existed = !objects.created.contains(k);
        if !existed && v.is_none() {
            // Created and deleted within the same statement: no trace left.
            continue;
        }
        if objects.housekeeping.contains(k) {
            swept.add(id, existed, v.is_some());
        } else {
            mine.add(id, existed, v.is_some());
        }
    }
    for id in vectors_only.difference(&listed) {
        mine.add(*id, true, true);
    }
    let record =
        |ctx: &AuditContext, t: Touched, idem: Option<String>, counts: AuditCounts| AuditRecord {
            id: ObjectId::new(),
            seq,
            at,
            actor: ctx.actor.clone(),
            action: ctx.action.clone(),
            maintenance: ctx.maintenance,
            statement_sha256: ctx.statement_sha256.clone(),
            idempotency_key: idem,
            created: t.created,
            updated: t.updated,
            deleted: t.deleted,
            ids_omitted: t.omitted,
            nodes_created: counts.nodes_created,
            nodes_deleted: counts.nodes_deleted,
            relationships_created: counts.relationships_created,
            relationships_deleted: counts.relationships_deleted,
            properties_set: counts.properties_set,
        };
    let mut recs = Vec::with_capacity(2);
    let has_swept = !(swept.created.is_empty()
        && swept.updated.is_empty()
        && swept.deleted.is_empty()
        && swept.omitted == 0);
    recs.push(record(ctx, mine, idempotency_key, counts));
    if has_swept {
        recs.push(record(
            &AuditContext::system("housekeeping"),
            swept,
            None,
            AuditCounts::default(),
        ));
    }
    let mut out = Vec::with_capacity(3);
    for rec in recs {
        if !rec.maintenance {
            out.push((
                Key::AuditByActor {
                    actor: rec.actor.clone(),
                    seq,
                    id: rec.id,
                }
                .encode()?,
                Vec::new(),
            ));
        }
        out.push((
            Key::Audit { seq, id: rec.id }.encode()?,
            encode_record(&rec)?,
        ));
    }
    Ok(out)
}

/// Which entries `memory.audit` returns.
#[derive(Clone, Debug, PartialEq)]
pub struct AuditFilter {
    /// Only entries at or after this time. Entries are read newest first by
    /// commit sequence, and reading stops at the first one older than this.
    pub since: Option<Micros>,
    /// Only entries before this time.
    pub until: Option<Micros>,
    /// Only entries by this principal.
    pub actor: Option<String>,
    /// Only entries that created, updated or deleted this object.
    pub object: Option<ObjectId>,
    /// Newest entries returned.
    pub limit: usize,
}

impl Default for AuditFilter {
    fn default() -> Self {
        AuditFilter {
            since: None,
            until: None,
            actor: None,
            object: None,
            limit: 100,
        }
    }
}

/// Whether `scope` may see `rec`: administrators and auditors see every entry, anyone
/// else only writes made for them (never the server's maintenance, whatever
/// the principal is called).
pub fn can_read(scope: &ScopeSet, rec: &AuditRecord) -> bool {
    scope.admin || scope.auditor || (!rec.maintenance && rec.actor == scope.principal)
}

/// Keys read per page while listing: the first page holds `limit` keys, at
/// most [`FIRST_PAGE`], and each later one twice as many, up to [`PAGE`].
const FIRST_PAGE: usize = 16;
const PAGE: usize = 256;

/// Entries visible to `scope` that match `f`, newest first (by commit
/// sequence). Non-administrators, and administrators filtering by a
/// principal, read that principal's `AU/a/` range; otherwise `AU/t/` is
/// read. Reading stops after `f.limit` matches or at the first entry older
/// than `f.since`, so the cost depends on how far back the answer lies, not
/// on the size of the trail. Scans are charged to `kv`'s budget, if any.
pub async fn list(kv: &dyn KvRead, scope: &ScopeSet, f: &AuditFilter) -> Result<Vec<AuditRecord>> {
    let by_actor = match (&f.actor, scope.admin || scope.auditor) {
        (Some(a), false) if *a != scope.principal => return Ok(Vec::new()),
        (_, false) => Some(scope.principal.as_str()),
        // `system` also names maintenance entries, which have no index.
        (Some(a), true) if a != SYSTEM_ACTOR => Some(a.as_str()),
        (_, true) => None,
    };
    let prefix = match by_actor {
        Some(a) => audit_actor_prefix(a)?,
        None => P_AUDIT_TIME.to_vec(),
    };
    let mut out = Vec::new();
    let mut after: Option<Bytes> = None;
    let mut size = f.limit.clamp(1, FIRST_PAGE);
    while out.len() < f.limit {
        let page = kv.scan_range(&prefix, after.as_deref(), size).await?;
        let records = match by_actor {
            None => page
                .iter()
                .map(|(k, v)| decode(k, v))
                .collect::<Result<Vec<_>>>()?,
            // Index keys name entries: read a page's entries concurrently.
            Some(_) => {
                let mut keys = Vec::with_capacity(page.len());
                for (k, _) in &page {
                    if let Key::AuditByActor { seq, id, .. } = Key::decode(k)? {
                        keys.push(Key::Audit { seq, id }.encode()?);
                    }
                }
                let values = futures::future::try_join_all(keys.iter().map(|k| kv.get(k))).await?;
                let mut recs = Vec::with_capacity(keys.len());
                for (k, v) in keys.iter().zip(values) {
                    if let Some(v) = v {
                        recs.push(decode(k, &v)?);
                    }
                }
                recs
            }
        };
        for rec in records {
            if f.since.is_some_and(|t| rec.at < t) {
                return Ok(out);
            }
            if !can_read(scope, &rec)
                || f.until.is_some_and(|t| rec.at >= t)
                || f.actor.as_ref().is_some_and(|a| *a != rec.actor)
                || f.object.is_some_and(|o| {
                    !(rec.created.contains(&o)
                        || rec.updated.contains(&o)
                        || rec.deleted.contains(&o))
                })
            {
                continue;
            }
            out.push(rec);
            if out.len() >= f.limit {
                return Ok(out);
            }
        }
        match page.last() {
            Some((k, _)) if page.len() == size => after = Some(k.clone()),
            _ => break,
        }
        size = size.saturating_mul(2).min(PAGE);
    }
    Ok(out)
}

fn decode(k: &[u8], v: &[u8]) -> Result<AuditRecord> {
    decode_record(v).map_err(|e| {
        BambooError::Codec(format!(
            "audit entry {}: {e}",
            bamboo_core::keys::render_key(k)
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_known_vector() {
        assert_eq!(
            sha256_hex("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn contexts() {
        let s = ScopeSet::new("alex");
        let c = AuditContext::statement(&s, "CREATE (n)");
        assert_eq!((c.actor.as_str(), c.action.as_str()), ("alex", "statement"));
        assert_eq!(c.statement_sha256, Some(sha256_hex("CREATE (n)")));
        assert_eq!(AuditContext::admin(&s, "CREATE INDEX").action, "admin");
        let d = AuditContext::default();
        assert_eq!(
            (d.actor.as_str(), d.action.as_str()),
            ("system", "internal")
        );
        assert_eq!(d.statement_sha256, None);
    }
}
