// SPDX-License-Identifier: Elastic-2.0
//! Sharing memories with named people, and restricted memories.
//!
//! A share names one principal and grants `read` or `edit` on one memory
//! (`:Fact`). It is stored twice under `MB/`, like team membership: by
//! principal (`MB/s/{principal}/{uuid}`), which is what a statement reads
//! (one prefix scan per statement, never a lookup per candidate), and by
//! memory (`MB/g/{uuid}/{principal}`), which `memory.shares` lists. Both
//! are written by `memory.share` / `memory.unshare` in the statement's own
//! batch, so a share commits atomically with its audit entry and takes
//! effect from the next statement.
//!
//! A restricted memory carries the reserved property `restricted: true`
//! and an `MB/x/{uuid}` marker (so administrators can list them). It is
//! never found by a scan, traversal, recall, keyword or vector search or
//! expansion, whoever asks; its owner and the people it is shared with
//! read it by id, and every such read is reported in the response
//! (`restricted`) for the gateway to log. Its visibility and
//! administrator rights do not apply: administrators see only that it
//! exists and who can see it (`memory.shares`, `memory.restricted`).
//!
//! The rules themselves are on [`ScopeSet`] (`can_find`, `can_open`,
//! `can_edit`, `can_manage`, `can_share`, `can_unshare`).

use crate::graph::{get_vertex, GraphTx};
use crate::kv::KvRead;
use bamboo_core::error::{BambooError, Result};
use bamboo_core::keys::{
    grant_key, grant_prefix, mb_last_segment, mb_object_id, restricted_key, shared_key,
    shared_prefix, validate_token, P_MB_RESTRICTED,
};
use bamboo_core::model::{
    decode_record, encode_record, Micros, ShareRecord, Value, VertexRecord, RESTRICTED_PROPERTY,
};
use bamboo_core::{ObjectId, ScopeSet, ShareRight};
use std::collections::BTreeMap;

/// Label of the memories that can be shared or restricted.
pub const MEMORY_LABEL: &str = "Fact";
/// Most memories shared with one principal (read for every statement).
pub const MAX_SHARES_PER_PRINCIPAL: usize = 4_096;
/// Most people one memory is shared with.
pub const MAX_SHARES_PER_MEMORY: usize = 1_024;
/// Most rows `memory.restricted` returns.
pub const MAX_RESTRICTED_LISTED: usize = 10_000;

/// The memories shared with `principal`, and the right each share grants.
pub async fn shared_with(
    kv: &dyn KvRead,
    principal: &str,
) -> Result<BTreeMap<ObjectId, ShareRight>> {
    if validate_token("principal", principal).is_err() {
        // Such a name cannot have shares (keys could not hold it).
        return Ok(BTreeMap::new());
    }
    let mut out = BTreeMap::new();
    for (k, v) in kv
        .scan_prefix(&shared_prefix(principal)?, MAX_SHARES_PER_PRINCIPAL)
        .await?
    {
        let id = ObjectId::parse(&mb_last_segment(&k)?)?;
        let rec: ShareRecord = decode_record(&v)?;
        out.insert(id, rec.right);
    }
    Ok(out)
}

/// Who `id` is shared with, by principal.
pub async fn grants(kv: &dyn KvRead, id: &ObjectId) -> Result<Vec<(String, ShareRecord)>> {
    let mut out = Vec::new();
    for (k, v) in kv
        .scan_prefix(&grant_prefix(id), MAX_SHARES_PER_MEMORY)
        .await?
    {
        out.push((mb_last_segment(&k)?, decode_record(&v)?));
    }
    Ok(out)
}

/// The memory `id`, if it exists and the caller may open it (or is an
/// administrator). A caller who may not gets the same `NOT_FOUND` as for
/// a memory that does not exist. With `fact_only` it must be a `:Fact`
/// (to share or restrict it); without, any vertex will do, so a share or
/// marker can always be listed and removed.
pub async fn memory(
    kv: &dyn KvRead,
    scope: &ScopeSet,
    id: &ObjectId,
    fact_only: bool,
) -> Result<VertexRecord> {
    get_vertex(kv, id)
        .await?
        .filter(|v| !fact_only || v.has_label(MEMORY_LABEL))
        .filter(|v| scope.can_open(v) || scope.admin)
        .ok_or_else(|| BambooError::NotFound(format!("memory {id}")))
}

/// Share `id` with `principal` (`memory.share`). Returns `false` when the
/// share already granted exactly `right`.
pub async fn share(
    tx: &mut GraphTx,
    scope: &ScopeSet,
    id: &ObjectId,
    principal: &str,
    right: ShareRight,
    at: Micros,
) -> Result<bool> {
    validate_token("principal", principal)?;
    let v = memory(&*tx, scope, id, true).await?;
    if !scope.can_share(&v) {
        return Err(BambooError::Forbidden(format!(
            "`{}` may not share {id}: only its owner, people it is shared with for editing, or an administrator (not on a restricted memory) may",
            scope.principal
        )));
    }
    if principal == v.owner {
        return Err(BambooError::InvalidArgument(format!(
            "`{principal}` owns {id}; owners need no share"
        )));
    }
    let gk = grant_key(id, principal)?;
    if let Some(old) = tx.get(&gk).await? {
        let old: ShareRecord = decode_record(&old)?;
        if old.right == right {
            return Ok(false);
        }
    } else {
        if grants(&*tx, id).await?.len() >= MAX_SHARES_PER_MEMORY {
            return Err(BambooError::ResourceLimit(format!(
                "{id} is already shared with {MAX_SHARES_PER_MEMORY} people"
            )));
        }
        if shared_with(&*tx, principal).await?.len() >= MAX_SHARES_PER_PRINCIPAL {
            return Err(BambooError::ResourceLimit(format!(
                "`{principal}` already has {MAX_SHARES_PER_PRINCIPAL} memories shared with them"
            )));
        }
    }
    let rec = encode_record(&ShareRecord {
        right,
        by: scope.principal.clone(),
        at,
    })?;
    tx.put(shared_key(principal, id)?, rec.clone());
    tx.put(gk, rec);
    Ok(true)
}

/// Remove `principal`'s share of `id` (`memory.unshare`). Returns `false`
/// when there was none.
pub async fn unshare(
    tx: &mut GraphTx,
    scope: &ScopeSet,
    id: &ObjectId,
    principal: &str,
) -> Result<bool> {
    validate_token("principal", principal)?;
    let v = memory(&*tx, scope, id, false).await?;
    if !scope.can_unshare(&v, principal) {
        return Err(BambooError::Forbidden(format!(
            "`{}` may not remove shares of {id}",
            scope.principal
        )));
    }
    let gk = grant_key(id, principal)?;
    if tx.get(&gk).await?.is_none() {
        return Ok(false);
    }
    tx.delete(gk);
    tx.delete(shared_key(principal, id)?);
    Ok(true)
}

/// Mark `id` restricted, or unmark it (`memory.restrict`). Its owner may
/// do either; an administrator may only mark (restricting removes access,
/// unmarking would give it to them). Returns `false` when nothing changed.
pub async fn restrict(tx: &mut GraphTx, scope: &ScopeSet, id: &ObjectId, on: bool) -> Result<bool> {
    let old = memory(&*tx, scope, id, on).await?;
    let owner = old.owner == scope.principal;
    if !(owner || (on && scope.admin)) {
        return Err(BambooError::Forbidden(format!(
            "`{}` may not {} {id}: only its owner{}",
            scope.principal,
            if on { "restrict" } else { "unrestrict" },
            if on {
                " or an administrator may"
            } else {
                " may"
            }
        )));
    }
    if old.is_restricted() == on {
        return Ok(false);
    }
    let mut new = old.clone();
    if on {
        new.properties
            .insert(RESTRICTED_PROPERTY.into(), Value::Bool(true));
        tx.put(restricted_key(id), Vec::new());
    } else {
        new.properties.remove(RESTRICTED_PROPERTY);
        tx.delete(restricted_key(id));
    }
    tx.update_vertex(&old, &new).await?;
    tx.stats.properties_set += 1;
    Ok(true)
}

/// Restricted memories, by id (`memory.restricted`, administrators only).
pub async fn restricted(kv: &dyn KvRead) -> Result<Vec<ObjectId>> {
    kv.scan_prefix(P_MB_RESTRICTED, MAX_RESTRICTED_LISTED)
        .await?
        .iter()
        .map(|(k, _)| mb_object_id(k))
        .collect()
}

/// Remove every share of `id` and its restricted marker (the memory is
/// being deleted).
pub async fn forget(tx: &mut GraphTx, id: &ObjectId) -> Result<()> {
    for (principal, _) in grants(&*tx, id).await? {
        tx.delete(grant_key(id, &principal)?);
        tx.delete(shared_key(&principal, id)?);
    }
    tx.delete(restricted_key(id));
    Ok(())
}
