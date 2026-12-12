// SPDX-License-Identifier: Elastic-2.0
//! Confirmations: who has said a memory is true, and when.
//!
//! A memory's author confirms it by writing it (its `owner` at its
//! `created_at`). Everyone else who confirms it gets one `CF/{uuid}/{principal}`
//! entry, written only by the engine:
//!
//! * when a write repeats a fact another person already holds in the same
//!   scope (the check on write, [`crate::consolidate::check_on_write`]);
//! * when consolidation merges two copies (`supersede` or `same_as`): the
//!   kept memory gains everyone who confirmed the other, so one memory
//!   carries every contributor and the other stays in history unchanged;
//! * when a person calls `memory.confirm`.
//!
//! Each person counts once: a repeat moves their `last_at` and keeps their
//! `first_at`. Entries live under the memory's id, so a property edit keeps
//! them; deleting the memory deletes them.
//!
//! Restricted memories take no part: they are never compared, confirmed
//! or listed, and a confirmation that came from a copy which has since been
//! restricted is left out of the contributors.
//!
//! A memory is **stale** when nobody has written or confirmed it within
//! `[engine.consolidation] stale_after_days`.

use crate::graph::{get_vertex, label_scan, GraphTx};
use crate::kv::KvRead;
use crate::recall::FACT_LABEL;
use bamboo_core::error::Result;
use bamboo_core::keys::{confirm_key, confirm_prefix, parse_confirm_key};
use bamboo_core::model::{decode_record, encode_record, ConfirmationRecord, Micros, VertexRecord};
use bamboo_core::{ObjectId, ScopeSet};
use std::collections::BTreeMap;

/// Most confirmations read for one memory.
pub const MAX_CONFIRMATIONS: usize = 1_024;
/// Microseconds in a day.
pub const MICROS_PER_DAY: i64 = 86_400 * 1_000_000;

/// One person who confirmed a memory.
#[derive(Clone, Debug, PartialEq)]
pub struct Contributor {
    pub principal: String,
    pub first_at: Micros,
    pub last_at: Micros,
    /// Their own copy of the fact, if the confirmation came from one.
    pub via: Option<ObjectId>,
}

/// Everyone who confirmed `v`: its author first, then the others in the
/// order they first confirmed it.
pub async fn contributors(kv: &dyn KvRead, v: &VertexRecord) -> Result<Vec<Contributor>> {
    let mut by: BTreeMap<String, Contributor> = BTreeMap::new();
    by.insert(
        v.owner.clone(),
        Contributor {
            principal: v.owner.clone(),
            first_at: v.created_at,
            last_at: v.created_at,
            via: None,
        },
    );
    for (k, val) in kv
        .scan_prefix(&confirm_prefix(&v.id), MAX_CONFIRMATIONS)
        .await?
    {
        let (_, who) = parse_confirm_key(&k)?;
        let r: ConfirmationRecord = decode_record(&val)?;
        // A confirmation that came from a copy which is now restricted (or
        // gone) is not shown: it would reveal that the copy exists.
        if let Some(via) = r.via {
            match get_vertex(kv, &via).await? {
                Some(c) if !c.is_restricted() => {}
                _ => continue,
            }
        }
        by.entry(who.clone())
            .and_modify(|c| {
                c.first_at = c.first_at.min(r.first_at);
                c.last_at = c.last_at.max(r.last_at);
                c.via = c.via.or(r.via);
            })
            .or_insert(Contributor {
                principal: who,
                first_at: r.first_at,
                last_at: r.last_at,
                via: r.via,
            });
    }
    let mut out: Vec<Contributor> = by.into_values().collect();
    out.sort_by(|a, b| {
        (a.principal != v.owner, a.first_at, &a.principal).cmp(&(
            b.principal != v.owner,
            b.first_at,
            &b.principal,
        ))
    });
    Ok(out)
}

/// When `v` was last written or confirmed by anyone.
pub fn last_confirmed(v: &VertexRecord, contributors: &[Contributor]) -> Micros {
    contributors
        .iter()
        .map(|c| c.last_at)
        .fold(v.created_at, Micros::max)
}

/// Is a memory last confirmed at `last` stale at `now`? Never when
/// `days` is 0.
pub fn is_stale(last: Micros, now: Micros, days: u32) -> bool {
    days > 0 && now.saturating_sub(last) > i64::from(days).saturating_mul(MICROS_PER_DAY)
}

/// Record that `principal` confirmed memory `id` at `at`. Returns whether
/// they are a new contributor (their first confirmation of it).
pub async fn record(
    tx: &mut GraphTx,
    id: &ObjectId,
    principal: &str,
    at: Micros,
    via: Option<ObjectId>,
) -> Result<bool> {
    record_span(tx, id, principal, (at, at), via).await
}

async fn record_span(
    tx: &mut GraphTx,
    id: &ObjectId,
    principal: &str,
    (first, last): (Micros, Micros),
    via: Option<ObjectId>,
) -> Result<bool> {
    let key = confirm_key(id, principal)?;
    let (rec, new) = match tx.get(&key).await? {
        Some(b) => {
            let old: ConfirmationRecord = decode_record(&b)?;
            let rec = ConfirmationRecord {
                first_at: old.first_at.min(first),
                last_at: old.last_at.max(last),
                via: old.via.or(via),
            };
            if rec == old {
                return Ok(false);
            }
            (rec, false)
        }
        None => (
            ConfirmationRecord {
                first_at: first,
                last_at: last,
                via,
            },
            true,
        ),
    };
    tx.put(key, encode_record(&rec)?);
    Ok(new)
}

/// Give `into` every contributor of `from` (its author through its own copy).
pub async fn merge(tx: &mut GraphTx, from: &VertexRecord, into: &VertexRecord) -> Result<()> {
    for c in contributors(&*tx, from).await? {
        // The author of `into` already counts; only a later repeat by them
        // matters, which moves their `last_at`.
        if c.principal == into.owner && c.last_at <= into.created_at {
            continue;
        }
        let via = c.via.or(Some(from.id));
        record_span(tx, &into.id, &c.principal, (c.first_at, c.last_at), via).await?;
    }
    Ok(())
}

/// Delete every confirmation of `id` (the memory is being deleted).
pub async fn clear(tx: &mut GraphTx, id: &ObjectId) -> Result<()> {
    for (k, _) in tx.scan_prefix(&confirm_prefix(id), usize::MAX).await? {
        tx.delete(k.to_vec());
    }
    Ok(())
}

/// A current fact `scope` can read, with its contributors.
pub struct Confirmed {
    pub fact: VertexRecord,
    pub contributors: Vec<Contributor>,
    pub last_confirmed: Micros,
}

/// The current fact `id` if `scope` can read it, with who confirmed it.
pub async fn of(kv: &dyn KvRead, scope: &ScopeSet, id: &ObjectId) -> Result<Option<Confirmed>> {
    // Restricted memories are never found this way, whoever asks.
    let Some(v) = get_vertex(kv, id).await?.filter(|v| scope.can_find(v)) else {
        return Ok(None);
    };
    let contributors = contributors(kv, &v).await?;
    let last_confirmed = last_confirmed(&v, &contributors);
    Ok(Some(Confirmed {
        fact: v,
        contributors,
        last_confirmed,
    }))
}

/// Current facts `scope` can read that nobody has written or confirmed for
/// more than `days` days at `now`, oldest first, at most `limit`.
pub async fn stale(
    kv: &dyn KvRead,
    scope: &ScopeSet,
    now: Micros,
    days: u32,
    limit: usize,
) -> Result<Vec<Confirmed>> {
    let mut out = Vec::new();
    if days == 0 {
        return Ok(out);
    }
    let cutoff = now.saturating_sub(i64::from(days).saturating_mul(MICROS_PER_DAY));
    // UUIDv7 order is creation order: oldest first, and nothing created
    // after the cut-off can be stale.
    for id in label_scan(kv, FACT_LABEL, usize::MAX).await? {
        if out.len() >= limit {
            break;
        }
        let Some(v) = get_vertex(kv, &id).await? else {
            continue;
        };
        if v.created_at >= cutoff {
            break;
        }
        if v.valid_to.is_some() || !scope.can_find(&v) {
            continue;
        }
        let contributors = contributors(kv, &v).await?;
        let last = last_confirmed(&v, &contributors);
        if is_stale(last, now, days) {
            out.push(Confirmed {
                fact: v,
                contributors,
                last_confirmed: last,
            });
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staleness_by_age() {
        let day = MICROS_PER_DAY;
        assert!(!is_stale(0, 100 * day, 0), "0 turns it off");
        assert!(is_stale(0, 31 * day, 30));
        assert!(!is_stale(0, 30 * day, 30));
        assert!(!is_stale(10 * day, 31 * day, 30));
        assert!(!is_stale(i64::MIN, i64::MAX, 0));
    }
}
