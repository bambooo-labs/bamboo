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
//! What a caller is shown is scoped to them: a confirmation that came from
//! a copy of the fact is shown only while the caller can find that copy
//! (so a copy made private, moved to another team or restricted is not
//! revealed). Restricted memories take no part: they are never compared,
//! confirmed or listed.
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
///
/// With `reader`, only what that caller may learn: a confirmation that
/// came from a copy of the fact (`via`) is kept only while the reader can
/// find that copy, so a copy made private, moved to another team, shared
/// with someone else or restricted is not revealed through `v`. Without a
/// reader, every entry (for merging, never for showing).
pub async fn contributors(
    kv: &dyn KvRead,
    v: &VertexRecord,
    reader: Option<&ScopeSet>,
) -> Result<Vec<Contributor>> {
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
        if let (Some(reader), Some(via)) = (reader, r.via) {
            match get_vertex(kv, &via).await? {
                Some(c) if reader.can_find(&c) => {}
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
            // Dates are folded only from the same source: a later copy of
            // the person's (which a reader may not be allowed to find)
            // must not move the dates shown for the copy they can find.
            // A direct confirmation replaces one that came from a copy.
            let rec = match (old.via, via) {
                (a, b) if a == b => ConfirmationRecord {
                    first_at: old.first_at.min(first),
                    last_at: old.last_at.max(last),
                    via: old.via,
                },
                (Some(_), None) => ConfirmationRecord {
                    first_at: first,
                    last_at: last,
                    via: None,
                },
                _ => return Ok(false),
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
    for c in contributors(&*tx, from, None).await? {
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
    let contributors = contributors(kv, &v, Some(scope)).await?;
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
        let contributors = contributors(kv, &v, Some(scope)).await?;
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
    use crate::graph::{default_schema, NewVertex, Schema};
    use crate::kv::MemKv;
    use bamboo_core::model::{Value, Visibility};
    use std::sync::Arc;

    const DAY: i64 = MICROS_PER_DAY;

    fn tx(now: Micros) -> GraphTx {
        let schema = Schema {
            entries: default_schema(0, 4),
        };
        GraphTx::new(Arc::new(MemKv::default()), schema, 4, now)
    }

    async fn fact(tx: &mut GraphTx, owner: &str, text: &str) -> VertexRecord {
        tx.create_vertex(
            NewVertex::new(owner)
                .label(FACT_LABEL)
                .prop("text", Value::String(text.into()))
                .visibility(Visibility::Company),
        )
        .await
        .unwrap()
    }

    fn reader(name: &str) -> ScopeSet {
        ScopeSet {
            company: true,
            ..ScopeSet::new(name)
        }
    }

    #[test]
    fn staleness_by_age() {
        assert!(!is_stale(0, 100 * DAY, 0), "0 turns it off");
        assert!(is_stale(0, 31 * DAY, 30));
        assert!(!is_stale(0, 30 * DAY, 30));
        assert!(!is_stale(10 * DAY, 31 * DAY, 30));
        assert!(!is_stale(i64::MIN, i64::MAX, 0));
    }

    #[tokio::test]
    async fn counted_once_per_person_and_clears_staleness() {
        let mut tx = tx(0);
        let f = fact(&mut tx, "alice", "Deploys go out on Tuesdays").await;
        let old = fact(&mut tx, "carol", "Old fact nobody repeats").await;
        tx.now = 40 * DAY;
        let fresh = fact(&mut tx, "dave", "A fact written today").await;
        let scope = reader("eve");
        let now = 40 * DAY;

        // Old data: no `CF/` entries, the author alone, stale by age.
        let c = of(&tx, &scope, &f.id).await.unwrap().unwrap();
        assert_eq!(c.contributors.len(), 1);
        assert_eq!(c.contributors[0].principal, "alice");
        let ids = |v: Vec<Confirmed>| v.into_iter().map(|c| c.fact.id).collect::<Vec<_>>();
        assert_eq!(
            ids(stale(&tx, &scope, now, 30, 10).await.unwrap()),
            vec![f.id, old.id],
            "oldest first; the new fact is not stale"
        );
        assert!(stale(&tx, &scope, now, 0, 10).await.unwrap().is_empty());
        assert_eq!(stale(&tx, &scope, now, 30, 1).await.unwrap().len(), 1);

        // Bob confirms twice: one contributor, first and last kept.
        assert!(record(&mut tx, &f.id, "bob", 20 * DAY, None).await.unwrap());
        assert!(!record(&mut tx, &f.id, "bob", 35 * DAY, None).await.unwrap());
        assert!(!record(&mut tx, &f.id, "bob", 35 * DAY, None).await.unwrap());
        let c = of(&tx, &scope, &f.id).await.unwrap().unwrap();
        let names: Vec<_> = c
            .contributors
            .iter()
            .map(|p| p.principal.as_str())
            .collect();
        assert_eq!(names, ["alice", "bob"]);
        assert_eq!(
            (c.contributors[1].first_at, c.contributors[1].last_at),
            (20 * DAY, 35 * DAY)
        );
        assert_eq!(c.last_confirmed, 35 * DAY);
        assert_eq!(
            ids(stale(&tx, &scope, now, 30, 10).await.unwrap()),
            vec![old.id],
            "a confirmation clears the flag"
        );

        // An edit keeps them (same id); merging carries them to another copy.
        let mut edited = f.clone();
        edited
            .properties
            .insert("confidence".into(), Value::Float(0.5));
        tx.update_vertex(&f, &edited).await.unwrap();
        assert_eq!(contributors(&tx, &edited, None).await.unwrap().len(), 2);
        merge(&mut tx, &f, &fresh).await.unwrap();
        let names: Vec<_> = contributors(&tx, &fresh, None)
            .await
            .unwrap()
            .into_iter()
            .map(|p| p.principal)
            .collect();
        assert_eq!(names, ["dave", "alice", "bob"]);
        // Merging again adds nothing new.
        merge(&mut tx, &f, &fresh).await.unwrap();
        assert_eq!(contributors(&tx, &fresh, None).await.unwrap().len(), 3);

        // Superseded facts are never stale; unreadable ones are not listed.
        let mut closed = old.clone();
        closed.valid_to = Some(now);
        tx.update_vertex(&old, &closed).await.unwrap();
        assert!(stale(&tx, &scope, now, 30, 10).await.unwrap().is_empty());
        assert!(of(&tx, &ScopeSet::new("outsider"), &f.id)
            .await
            .unwrap()
            .is_none());

        // Deleting a memory deletes its confirmations.
        tx.delete_vertex(&fresh.id, true).await.unwrap();
        assert!(tx
            .scan_prefix(&confirm_prefix(&fresh.id), 10)
            .await
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn dates_come_only_from_the_copy_the_reader_can_find() {
        let mut tx = tx(0);
        let f = fact(&mut tx, "alice", "Standups start at half past nine").await;
        tx.now = DAY;
        let shared = fact(&mut tx, "bob", "Standups start at half past nine").await;
        tx.now = 9 * DAY;
        let mut hidden = fact(&mut tx, "bob", "Standups start at half past nine").await;
        let open = hidden.clone();
        hidden.visibility = Visibility::Private;
        tx.update_vertex(&open, &hidden).await.unwrap();
        merge(&mut tx, &shared, &f).await.unwrap();
        merge(&mut tx, &hidden, &f).await.unwrap();
        let bob = |c: Vec<Contributor>| c.into_iter().find(|c| c.principal == "bob");
        let seen = bob(contributors(&tx, &f, Some(&reader("eve"))).await.unwrap()).unwrap();
        assert_eq!(
            (seen.first_at, seen.last_at, seen.via),
            (DAY, DAY, Some(shared.id))
        );
        // A direct confirmation replaces the copy-derived entry.
        record(&mut tx, &f.id, "bob", 10 * DAY, None).await.unwrap();
        let seen = bob(contributors(&tx, &f, Some(&reader("eve"))).await.unwrap()).unwrap();
        assert_eq!(
            (seen.first_at, seen.last_at, seen.via),
            (10 * DAY, 10 * DAY, None)
        );
    }

    #[tokio::test]
    async fn rollback_undoes_confirmations() {
        let mut tx = tx(0);
        let f = fact(&mut tx, "alice", "Lunch is at noon").await;
        let saved = tx.checkpoint();
        record(&mut tx, &f.id, "bob", 1, None).await.unwrap();
        assert_eq!(contributors(&tx, &f, None).await.unwrap().len(), 2);
        tx.rollback(saved);
        assert_eq!(contributors(&tx, &f, None).await.unwrap().len(), 1);
        assert!(tx
            .get(&confirm_key(&f.id, "bob").unwrap())
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn restricted_copies_are_not_shown() {
        let mut tx = tx(0);
        let f = fact(&mut tx, "alice", "The VPN is at vpn.example.com").await;
        let copy = fact(&mut tx, "bob", "The VPN is at vpn.example.com").await;
        record(&mut tx, &f.id, "bob", 1, Some(copy.id))
            .await
            .unwrap();
        let scope = reader("eve");
        assert_eq!(
            of(&tx, &scope, &f.id)
                .await
                .unwrap()
                .unwrap()
                .contributors
                .len(),
            2
        );

        let mut hidden = copy.clone();
        hidden.properties.insert(
            bamboo_core::model::RESTRICTED_PROPERTY.into(),
            Value::Bool(true),
        );
        tx.update_vertex(&copy, &hidden).await.unwrap();
        let c = of(&tx, &scope, &f.id).await.unwrap().unwrap();
        assert_eq!(
            c.contributors.len(),
            1,
            "bob's restricted copy is not revealed"
        );
        // Merged entries carry the copy they came from, and are shown only
        // while the reader can find it.
        let kept = fact(&mut tx, "carol", "The VPN is at vpn.example.com").await;
        merge(&mut tx, &f, &kept).await.unwrap();
        assert_eq!(contributors(&tx, &kept, None).await.unwrap().len(), 3);
        let mut private = f.clone();
        private.visibility = Visibility::Private;
        tx.update_vertex(&f, &private).await.unwrap();
        let shown: Vec<_> = contributors(&tx, &kept, Some(&scope))
            .await
            .unwrap()
            .into_iter()
            .map(|c| c.principal)
            .collect();
        assert_eq!(shown, ["carol"], "alice's copy is private now");
        assert_eq!(
            contributors(&tx, &kept, Some(&reader("alice")))
                .await
                .unwrap()
                .len(),
            2
        );
        // A restricted memory itself is not found, not even by its owner.
        assert!(of(&tx, &reader("bob"), &copy.id).await.unwrap().is_none());
    }
}
