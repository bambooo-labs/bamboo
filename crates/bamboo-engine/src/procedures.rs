// SPDX-License-Identifier: Elastic-2.0
//! Built-in memory procedures.
//!
//! * `memory.invalidate(old_id, new_id, at?)` — bi-temporal supersession
//! * `memory.recall(...)`, `memory.keyword(...)`, `memory.vector(...)` — see [`crate::recall`]

use crate::graph::{get_edge, get_vertex, hops, Direction, GraphTx, NewEdge, NO_LIMIT};
use bamboo_core::error::{BambooError, Result};
use bamboo_core::model::{EdgeRecord, Micros};
use bamboo_core::{ObjectId, ScopeSet};
use std::collections::BTreeMap;

/// Relationship type linking a new fact to the fact it replaces.
pub const SUPERSEDES: &str = "SUPERSEDES";
/// Provenance relationship (`(fact)-[:FROM]->(episode)`), never closed.
pub const FROM: &str = "FROM";

/// Supersede `old` with `new` at time `at` (default: now) in one transaction:
///
/// * sets `old.valid_to = at` (`V/{old}`),
/// * closes `old`'s open outgoing relationships at `at` (both `AO/` and `AI/`
///   hop headers), except lineage (`SUPERSEDES`) and provenance (`FROM`),
/// * creates `(new)-[:SUPERSEDES]->(old)` valid from `at`.
///
/// `FT/` and `VEC/` entries of `old` are left untouched so historical
/// `as_of` queries still find it.
pub async fn invalidate(
    tx: &mut GraphTx,
    scope: &ScopeSet,
    old_id: ObjectId,
    new_id: ObjectId,
    at: Option<Micros>,
) -> Result<EdgeRecord> {
    if old_id == new_id {
        return Err(BambooError::InvalidArgument(
            "a fact cannot supersede itself".into(),
        ));
    }
    let at = at.unwrap_or(tx.now);
    let old = get_vertex(tx, &old_id)
        .await?
        .filter(|v| scope.can_open(v))
        .ok_or_else(|| BambooError::NotFound(format!("vertex {old_id}")))?;
    let new = get_vertex(tx, &new_id)
        .await?
        .filter(|v| scope.can_open(v))
        .ok_or_else(|| BambooError::NotFound(format!("vertex {new_id}")))?;
    // A restricted memory is superseded only by those who may edit it; a
    // shared one also by people it is shared with for editing.
    let allowed = if old.is_restricted() {
        scope.can_edit(&old)
    } else {
        scope.can_supersede(&old.visibility, &old.owner) || scope.can_edit(&old)
    };
    if !allowed {
        return Err(BambooError::Forbidden(format!(
            "`{}` may not invalidate {old_id}",
            scope.principal
        )));
    }
    if let Some(t) = old.valid_to {
        return Err(BambooError::Constraint(format!(
            "{old_id} was already invalidated at {}",
            bamboo_core::model::format_micros(t)
        )));
    }
    if at < old.valid_from {
        return Err(BambooError::InvalidArgument(format!(
            "invalidation time precedes {old_id}.valid_from"
        )));
    }
    let mut closed = old.clone();
    closed.valid_to = Some(at);
    tx.update_vertex_unstamped(&old, &closed).await?;
    tx.stats.properties_set += 1;

    for h in hops(tx, &old_id, Direction::Out, &[], NO_LIMIT).await? {
        if h.header.valid_to.is_some() || h.rel_type == SUPERSEDES || h.rel_type == FROM {
            continue;
        }
        if let Some(e) = get_edge(tx, &h.edge).await? {
            let mut ended = e.clone();
            ended.valid_to = Some(at.max(e.valid_from));
            tx.update_edge(&e, &ended).await?;
        }
    }

    let _ = new;
    tx.create_edge(NewEdge {
        src: new_id,
        dst: old_id,
        rel_type: SUPERSEDES.into(),
        properties: BTreeMap::new(),
        owner: scope.principal.clone(),
        valid_from: Some(at),
        valid_to: None,
    })
    .await
}
