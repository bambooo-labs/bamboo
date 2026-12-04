// SPDX-License-Identifier: Elastic-2.0
//! Audit trail (`AU/{uuid}`).
//!
//! The partition writer adds one [`AuditRecord`] to every batch it commits,
//! in the same atomic `WriteBatch` as the change itself
//! ([`crate::writer::PartitionWriter::commit`]). So:
//!
//! * a write that fails (or is never committed) leaves no entry,
//! * a write retried with the same idempotency key is answered from `TX/`
//!   without a new batch, so it leaves exactly one entry,
//! * there is no way to edit or delete an entry: no statement, procedure or
//!   maintenance job writes under `AU/` except the commit itself.
//!
//! Entries are read with `CALL memory.audit(...)`. Visibility is checked
//! inside the scan ([`list`]): administrators see every entry, anyone else
//! only the entries for writes they made.

use crate::kv::{KvRead, ScanBudget};
use bamboo_core::error::{BambooError, Result};
use bamboo_core::keys::{Key, P_AUDIT};
use bamboo_core::model::{decode_record, encode_record, AuditRecord, Micros, AUDIT_MAX_IDS};
use bamboo_core::{ObjectId, ScopeSet};
use bytes::Bytes;
use std::collections::BTreeMap;

/// Actor recorded for writes the server makes on its own (consolidation
/// runs, vector-index builds, re-embedding).
pub const SYSTEM_ACTOR: &str = "system";

/// Who is writing and why; set on a [`crate::writer::WriteTxn`] before commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuditContext {
    pub actor: String,
    pub action: String,
    pub statement_sha256: Option<String>,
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

/// Build the `AU/` entry for a batch about to commit: which vertices,
/// relationships and suggestions `pending` creates, updates or deletes,
/// compared with `base` (the committed state the batch applies to).
#[allow(clippy::too_many_arguments)]
pub async fn entry(
    base: &dyn KvRead,
    pending: &BTreeMap<Vec<u8>, Option<Bytes>>,
    ctx: &AuditContext,
    seq: u64,
    at: Micros,
    idempotency_key: Option<String>,
    counts: AuditCounts,
) -> Result<(Vec<u8>, Vec<u8>)> {
    let (mut created, mut updated, mut deleted) = (Vec::new(), Vec::new(), Vec::new());
    let mut omitted = 0u64;
    for (k, v) in pending {
        let id = match Key::decode(k) {
            Ok(Key::Vertex(id) | Key::Edge(id) | Key::Suggestion(id)) => id,
            _ => continue,
        };
        let existed = base.get(k).await?.is_some();
        if !existed && v.is_none() {
            // Created and deleted within the same statement: no trace left.
            continue;
        }
        if created.len() + updated.len() + deleted.len() >= AUDIT_MAX_IDS {
            omitted += 1;
            continue;
        }
        match (existed, v.is_some()) {
            (false, _) => created.push(id),
            (true, true) => updated.push(id),
            (true, false) => deleted.push(id),
        }
    }
    let rec = AuditRecord {
        id: ObjectId::new(),
        seq,
        at,
        actor: ctx.actor.clone(),
        action: ctx.action.clone(),
        statement_sha256: ctx.statement_sha256.clone(),
        idempotency_key,
        created,
        updated,
        deleted,
        ids_omitted: omitted,
        nodes_created: counts.nodes_created,
        nodes_deleted: counts.nodes_deleted,
        relationships_created: counts.relationships_created,
        relationships_deleted: counts.relationships_deleted,
        properties_set: counts.properties_set,
    };
    Ok((Key::Audit(rec.id).encode()?, encode_record(&rec)?))
}

/// Which entries `memory.audit` returns.
#[derive(Clone, Debug, PartialEq)]
pub struct AuditFilter {
    /// Only entries at or after this time.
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

/// Whether `scope` may see `rec`: administrators see every entry, anyone
/// else only their own writes.
pub fn can_read(scope: &ScopeSet, rec: &AuditRecord) -> bool {
    scope.admin || rec.actor == scope.principal
}

/// Entries visible to `scope` that match `f`, newest first (by commit
/// sequence). Every entry read is charged to `budget`.
pub async fn list(
    kv: &dyn KvRead,
    scope: &ScopeSet,
    f: &AuditFilter,
    budget: &ScanBudget,
) -> Result<Vec<AuditRecord>> {
    let entries = kv
        .scan_prefix(P_AUDIT, budget.remaining().saturating_add(1))
        .await?;
    budget.charge(entries.len() as u64)?;
    let mut out = Vec::new();
    for (k, v) in entries {
        let rec: AuditRecord = decode_record(&v).map_err(|e| {
            BambooError::Codec(format!(
                "audit entry {}: {e}",
                bamboo_core::keys::render_key(&k)
            ))
        })?;
        if !can_read(scope, &rec)
            || f.since.is_some_and(|t| rec.at < t)
            || f.until.is_some_and(|t| rec.at >= t)
            || f.actor.as_ref().is_some_and(|a| *a != rec.actor)
            || f.object.is_some_and(|o| {
                !(rec.created.contains(&o) || rec.updated.contains(&o) || rec.deleted.contains(&o))
            })
        {
            continue;
        }
        out.push(rec);
    }
    out.sort_by(|a, b| b.seq.cmp(&a.seq).then(b.id.cmp(&a.id)));
    out.truncate(f.limit);
    Ok(out)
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
