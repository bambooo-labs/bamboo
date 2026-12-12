// SPDX-License-Identifier: Elastic-2.0
//! Consolidation: find memories that say the same thing, or contradict
//! each other, and record it without losing anything.
//!
//! For each of the newest current `:Fact`s, its nearest neighbours come
//! from the vector search (the `VI/` index on larger stores). A pair is
//! compared only when both are current facts in the same visibility scope
//! (same visibility; same owner when private) and not already linked. Then,
//! from their text:
//!
//! * **supersede**: the same words (ignoring case and punctuation). The
//!   newer fact supersedes the older one exactly as `memory.invalidate`
//!   does: the older one gets `valid_to`, stays stored and is still found
//!   by `as_of` queries.
//! * **same_as**: nearly the same words and nothing that changes the
//!   meaning. `(newer)-[:SAME_AS]->(older)`; both stay current and recall
//!   returns only the better ranked of the two.
//! * **conflict**: a different number, a negation on one side only, or one
//!   word swapped after the subject ("lives in Paris" / "lives in Berlin").
//!   `(newer)-[:CONFLICTS_WITH]->(older)` flags the pair for a person;
//!   nothing is resolved.
//!
//! When two copies are merged (`supersede` or `same_as`), the kept memory
//! gains everyone who confirmed the other ([`crate::confirm`]).
//!
//! [`check_on_write`] runs the same comparison for each new fact as it is
//! written, against its few nearest memories: a conflict is flagged at once
//! and a repeat by someone else counts as a confirmation; merging is left
//! to consolidation.
//!
//! No record is deleted and no id changes. The change list is computed in
//! full before anything is written, so a dry run returns exactly the
//! changes a real run makes.

use crate::confirm;
use crate::embed::VectorModel;
use crate::graph::{get_vertex, hops, label_scan, Direction, GraphTx, NewEdge, NO_LIMIT};
use crate::ivf::IvfSearch;
use crate::kv::{KvRead, ScanBudget};
use crate::procedures::{invalidate, SUPERSEDES};
use crate::recall::{vector_candidates, VectorQuery, FACT_LABEL};
use bamboo_core::error::Result;
use bamboo_core::keys::Key;
use bamboo_core::model::{Micros, Value, VertexRecord, Visibility};
use bamboo_core::{ObjectId, ScopeSet};
use bamboo_index::vector::{encoded_model, QuantizedVec};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashSet};

/// Relationship between two memories that say the same thing.
pub const SAME_AS: &str = "SAME_AS";
/// Relationship flagging two memories that disagree, for a person.
pub const CONFLICTS_WITH: &str = "CONFLICTS_WITH";

/// Content-word overlap (Jaccard) for `same_as`.
const SAME_OVERLAP: f64 = 0.8;
/// Content-word overlap for a number or negation difference to count as a
/// conflict rather than two different facts.
const CONFLICT_OVERLAP: f64 = 0.6;

/// One change a run makes (or, in a dry run, would make).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Change {
    /// `supersede`, `same_as` or `conflict`.
    pub action: &'static str,
    /// The newer memory: it supersedes, or the link starts from it.
    pub kept: ObjectId,
    /// The older memory.
    pub other: ObjectId,
    pub similarity: f64,
    pub reason: String,
}

/// What a run looks at.
#[derive(Clone, Debug)]
pub struct Options {
    /// Cosine similarity from which a pair is compared.
    pub similarity: f64,
    /// Nearest neighbours compared per memory.
    pub neighbours: usize,
    /// Most memories examined (the newest first).
    pub batch: usize,
    /// Only memories created at or after this time.
    pub since: Option<Micros>,
}

/// Compute the changes for the memories visible to `scope`.
pub async fn plan(
    kv: &dyn KvRead,
    scope: &ScopeSet,
    opts: &Options,
    dims: usize,
    model: VectorModel,
    ivf: Option<IvfSearch>,
) -> Result<Vec<Change>> {
    let mut ids = label_scan(kv, FACT_LABEL, usize::MAX).await?;
    // UUIDv7 order is creation order: newest first.
    ids.reverse();
    let mut facts = Vec::new();
    for id in ids {
        if facts.len() >= opts.batch {
            break;
        }
        let Some(v) = current_fact(kv, scope, &id).await? else {
            continue;
        };
        if opts.since.is_some_and(|t| v.created_at < t) {
            continue;
        }
        facts.push(v);
    }

    let budget = ScanBudget::unlimited();
    let mut seen: HashSet<(ObjectId, ObjectId)> = HashSet::new();
    let mut superseded: BTreeSet<ObjectId> = BTreeSet::new();
    let mut changes = Vec::new();
    for a in &facts {
        let Some(bytes) = kv.get(&Key::Vector(a.id).encode()?).await? else {
            continue;
        };
        if !model.accepts(encoded_model(&bytes, dims)?) {
            continue;
        }
        let q = QuantizedVec::from_bytes(&bytes, dims)?.to_f32();
        let query = VectorQuery::new(&q, dims, model)?.with_index(ivf.clone());
        let (near, _) = vector_candidates(kv, &query, &budget).await?;
        // Filter before counting: history versions, entities and facts in
        // another scope must not use up the `neighbours` slots.
        let mut compared = 0;
        for (bid, sim) in near {
            if sim < opts.similarity || compared >= opts.neighbours {
                break; // sorted by similarity
            }
            if bid == a.id {
                continue;
            }
            let Some(b) = current_fact(kv, scope, &bid).await? else {
                continue;
            };
            if !same_scope(a, &b) {
                continue;
            }
            compared += 1;
            let pair = (a.id.min(bid), a.id.max(bid));
            if !seen.insert(pair) || superseded.contains(&a.id) || superseded.contains(&bid) {
                continue;
            }
            if linked(kv, &a.id, &bid).await? {
                continue;
            }
            let (Some(ta), Some(tb)) = (a.text(), b.text()) else {
                continue;
            };
            let Some((action, reason)) = classify(ta, tb) else {
                continue;
            };
            let (newer, older) = if (a.created_at, a.id) >= (b.created_at, b.id) {
                (a.id, bid)
            } else {
                (bid, a.id)
            };
            if action == "supersede" {
                superseded.insert(older);
            }
            changes.push(Change {
                action,
                kept: newer,
                other: older,
                similarity: (sim * 1e4).round() / 1e4,
                reason,
            });
        }
    }
    Ok(changes)
}

/// Write `changes` (from [`plan`] or [`check_on_write`]) into `tx`.
pub async fn apply(tx: &mut GraphTx, scope: &ScopeSet, changes: &[Change]) -> Result<()> {
    for c in changes {
        let (Some(kept), Some(other)) = (
            get_vertex(&*tx, &c.kept).await?,
            get_vertex(&*tx, &c.other).await?,
        ) else {
            continue;
        };
        match c.action {
            "supersede" => {
                invalidate(tx, scope, c.other, c.kept, None).await?;
                confirm::merge(tx, &other, &kept).await?;
                continue;
            }
            "same_as" => {
                confirm::merge(tx, &other, &kept).await?;
                confirm::merge(tx, &kept, &other).await?;
            }
            "confirm" => {
                // A repeat found on write: both copies stay until
                // consolidation merges them; each counts the other's people.
                confirm::merge(tx, &other, &kept).await?;
                confirm::merge(tx, &kept, &other).await?;
                continue;
            }
            _ => {}
        }
        let mut properties = BTreeMap::new();
        properties.insert("similarity".to_string(), Value::Float(c.similarity));
        properties.insert("reason".to_string(), Value::String(c.reason.clone()));
        tx.create_edge(NewEdge {
            src: c.kept,
            dst: c.other,
            rel_type: if c.action == "same_as" {
                SAME_AS
            } else {
                CONFLICTS_WITH
            }
            .into(),
            properties,
            owner: kept.owner,
            valid_from: None,
            valid_to: None,
        })
        .await?;
    }
    Ok(())
}

/// The changes whose two memories are still current, in the same scope and
/// not yet linked: a plan made outside the write transaction is re-checked
/// inside it before anything is applied.
pub async fn still_valid(
    kv: &dyn KvRead,
    scope: &ScopeSet,
    changes: Vec<Change>,
) -> Result<Vec<Change>> {
    let mut out = Vec::with_capacity(changes.len());
    for c in changes {
        let (Some(a), Some(b)) = (
            current_fact(kv, scope, &c.kept).await?,
            current_fact(kv, scope, &c.other).await?,
        ) else {
            continue;
        };
        if same_scope(&a, &b) && !linked(kv, &c.kept, &c.other).await? {
            out.push(c);
        }
    }
    Ok(out)
}

/// How much the check on write may look at.
#[derive(Clone, Debug)]
pub struct WriteCheck {
    /// Cosine similarity from which a pair is compared.
    pub similarity: f64,
    /// Nearest memories compared with each new fact.
    pub neighbours: usize,
    /// Most keys read in all.
    pub max_keys: u64,
}

/// Most new facts of one statement compared on write; the rest wait for
/// consolidation.
pub const MAX_CHECKED_PER_WRITE: usize = 16;

/// Compare the facts `new` (created by the statement in `tx`) with their
/// nearest current memories in the same scope that `scope` can read:
///
/// * `conflict`: `(new)-[:CONFLICTS_WITH]->(old)` for review;
/// * `confirm`: the same fact (same or nearly the same words) is already
///   held, so each copy counts the other's people (`kept` is the older).
///
/// Only reads; [`apply`] writes the result.
pub async fn check_on_write(
    kv: &dyn KvRead,
    scope: &ScopeSet,
    new: &[ObjectId],
    opts: &WriteCheck,
    dims: usize,
    model: VectorModel,
    ivf: Option<IvfSearch>,
) -> Result<Vec<Change>> {
    let budget = ScanBudget::new(opts.max_keys);
    let fresh: HashSet<ObjectId> = new.iter().copied().collect();
    let mut changes = Vec::new();
    let mut checked = 0;
    for id in new {
        if checked >= MAX_CHECKED_PER_WRITE {
            break;
        }
        let Some(a) = current_fact(kv, scope, id).await? else {
            continue;
        };
        let Some(bytes) = kv.get(&Key::Vector(a.id).encode()?).await? else {
            continue;
        };
        if !model.accepts(encoded_model(&bytes, dims)?) {
            continue;
        }
        checked += 1;
        let q = QuantizedVec::from_bytes(&bytes, dims)?.to_f32();
        let query = VectorQuery::new(&q, dims, model)?.with_index(ivf.clone());
        let (near, _) = vector_candidates(kv, &query, &budget).await?;
        let mut compared = 0;
        for (bid, sim) in near {
            if sim < opts.similarity || compared >= opts.neighbours {
                break;
            }
            if fresh.contains(&bid) {
                continue;
            }
            let Some(b) = current_fact(kv, scope, &bid).await? else {
                continue;
            };
            if !same_scope(&a, &b) {
                continue;
            }
            compared += 1;
            if linked(kv, &a.id, &bid).await? {
                continue;
            }
            let (Some(ta), Some(tb)) = (a.text(), b.text()) else {
                continue;
            };
            let similarity = (sim * 1e4).round() / 1e4;
            match classify(ta, tb) {
                Some(("conflict", reason)) => changes.push(Change {
                    action: "conflict",
                    kept: a.id,
                    other: bid,
                    similarity,
                    reason,
                }),
                Some((_, reason)) => changes.push(Change {
                    action: "confirm",
                    kept: bid,
                    other: a.id,
                    similarity,
                    reason,
                }),
                None => {}
            }
        }
    }
    Ok(changes)
}

async fn current_fact(
    kv: &dyn KvRead,
    scope: &ScopeSet,
    id: &ObjectId,
) -> Result<Option<VertexRecord>> {
    Ok(get_vertex(kv, id).await?.filter(|v| {
        v.valid_to.is_none()
            && v.has_label(FACT_LABEL)
            && v.text().is_some()
            && scope.can_read(&v.visibility, &v.owner)
    }))
}

/// Only memories in the same visibility scope are compared.
fn same_scope(a: &VertexRecord, b: &VertexRecord) -> bool {
    a.visibility == b.visibility && (a.visibility != Visibility::Private || a.owner == b.owner)
}

/// Already related by consolidation or by a supersession.
async fn linked(kv: &dyn KvRead, a: &ObjectId, b: &ObjectId) -> Result<bool> {
    let types = [SAME_AS, CONFLICTS_WITH, SUPERSEDES].map(String::from);
    Ok(hops(kv, a, Direction::Both, &types, NO_LIMIT)
        .await?
        .iter()
        .any(|h| h.neighbor == *b))
}

const STOP: &[&str] = &[
    "a", "an", "the", "is", "are", "was", "were", "be", "been", "am", "to", "of", "in", "on", "at",
    "for", "and", "or", "with", "by", "it", "this", "that", "as", "from", "has", "have", "had",
    "do", "does", "did", "will", "would", "should", "can", "could", "i", "we", "you", "he", "she",
    "they", "my", "our", "your", "his", "her", "their", "its", "me", "us", "them", "about", "so",
    "very", "really", "just", "also",
];

const NEGATIONS: &[&str] = &[
    "not", "no", "never", "none", "nobody", "nothing", "neither", "nor", "cannot", "without",
    "longer", "stopped", "quit",
];

/// Lower-case words; apostrophes stay inside words ("doesn't").
fn words(t: &str) -> Vec<String> {
    t.split(|c: char| !(c.is_alphanumeric() || c == '\'' || c == '.' || c == ':'))
        .map(|w| {
            w.trim_matches(|c: char| c == '\'' || c == '.' || c == ':')
                .to_lowercase()
        })
        .filter(|w| !w.is_empty())
        .collect()
}

fn is_number(w: &str) -> bool {
    w.chars().any(|c| c.is_ascii_digit())
}

fn negated(ws: &[String]) -> bool {
    ws.iter()
        .any(|w| NEGATIONS.contains(&w.as_str()) || w.ends_with("n't"))
}

/// What two similar memories are to each other, from their words.
pub fn classify(a: &str, b: &str) -> Option<(&'static str, String)> {
    let (wa, wb) = (words(a), words(b));
    if wa.is_empty() || wb.is_empty() {
        return None;
    }
    if wa == wb {
        return Some(("supersede", "the same words".into()));
    }
    let content = |ws: &[String]| -> Vec<String> {
        ws.iter()
            .filter(|w| {
                !STOP.contains(&w.as_str())
                    && !NEGATIONS.contains(&w.as_str())
                    && !w.ends_with("n't")
            })
            .cloned()
            .collect()
    };
    let (ca, cb) = (content(&wa), content(&wb));
    let plain = |ws: &[String]| -> BTreeSet<String> {
        ws.iter().filter(|w| !is_number(w)).cloned().collect()
    };
    let (pa, pb) = (plain(&ca), plain(&cb));
    let union = pa.union(&pb).count();
    let overlap = if union == 0 {
        1.0
    } else {
        pa.intersection(&pb).count() as f64 / union as f64
    };
    let numbers = |ws: &[String]| -> BTreeSet<String> {
        ws.iter().filter(|w| is_number(w)).cloned().collect()
    };
    let (na, nb) = (numbers(&ca), numbers(&cb));

    if negated(&wa) != negated(&wb) && overlap >= CONFLICT_OVERLAP {
        return Some(("conflict", "one of them is negated".into()));
    }
    if !na.is_empty() && !nb.is_empty() && na != nb && overlap >= CONFLICT_OVERLAP {
        let show = |s: &BTreeSet<String>| s.iter().cloned().collect::<Vec<_>>().join(", ");
        return Some((
            "conflict",
            format!("different numbers: {} / {}", show(&na), show(&nb)),
        ));
    }
    // One word swapped, after the first (the subject stays the same).
    if ca.len() == cb.len() && ca.len() >= 3 {
        let diff: Vec<usize> = (0..ca.len()).filter(|&i| ca[i] != cb[i]).collect();
        if let [i] = diff[..] {
            if i > 0 {
                return Some(("conflict", format!("{} / {}", ca[i], cb[i])));
            }
            return None;
        }
    }
    if overlap >= SAME_OVERLAP && na == nb {
        return Some((
            "same_as",
            format!("{:.0}% of the words in common", overlap * 100.0),
        ));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn action(a: &str, b: &str) -> Option<&'static str> {
        classify(a, b).map(|(x, _)| x)
    }

    #[test]
    fn classifies_by_words() {
        assert_eq!(
            action("Deploys go out on Tuesdays.", "deploys go out on tuesdays"),
            Some("supersede")
        );
        assert_eq!(
            action(
                "The staging database is on port 5433",
                "The staging database is on port 5432"
            ),
            Some("conflict")
        );
        assert_eq!(
            action("Alice likes coffee", "Alice doesn't like coffee"),
            Some("conflict")
        );
        assert_eq!(
            action("Alice lives in Paris", "Alice lives in Berlin"),
            Some("conflict")
        );
        assert_eq!(action("Alice likes tea", "Bob likes tea"), None);
        assert_eq!(
            action(
                "The team prefers dark mode in the editor",
                "The team prefers dark mode in their editor"
            ),
            Some("same_as")
        );
        assert_eq!(
            action("Cats are mammals", "Rust has no garbage collector"),
            None
        );
        assert_eq!(action("", "x"), None);
        assert_eq!(action("!!!", "x"), None);
        let (_, why) = classify("Rent is 1200 a month", "Rent is 1350 a month").unwrap();
        assert_eq!(why, "different numbers: 1200 / 1350");
    }
}
