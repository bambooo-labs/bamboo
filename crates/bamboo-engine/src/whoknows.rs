// SPDX-License-Identifier: Elastic-2.0
//! `org.whoKnows`: which people and teams hold knowledge about which
//! subjects, over the memories the caller can see.
//!
//! A subject is an `:Entity`; a memory is about it through
//! `(:Fact)-[:ABOUT]->(:Entity)`. Each visible fact counts once per subject
//! for its owner (a person) and, when it is shared with a team
//! (`visibility: team:<id>`), once for that team. Facts and entities the
//! caller cannot find (other people's private memories, other teams',
//! restricted memories, memories shared with someone else) and versions the
//! time filter excludes are skipped before anything is counted, so a hidden
//! memory changes no count and adds no row.
//!
//! Subjects are found by exact name through the `entity_name` index
//! (`subject`), or by reading `:Entity` ids newest first (all subjects, or
//! those whose name contains `match`). Cost is bounded by [`Caps`]; when a
//! cap leaves out a subject or memory the caller can find, the result says
//! so (`truncated`). Hidden subjects and memories never count toward a cap
//! or set the flag. Every read counts against the statement's scan budget.

use crate::graph::{get_vertex, hops, pi_seek, Direction};
use crate::kv::KvRead;
use crate::recall::{ENTITY_LABEL, FACT_LABEL};
use bamboo_core::error::{BambooError, Result};
use bamboo_core::keys::{label_prefix, Key};
use bamboo_core::model::{Micros, TemporalFilter, Value, VertexRecord, Visibility};
use bamboo_core::{ObjectId, ScopeSet};
use std::collections::{BTreeMap, HashMap, HashSet};

/// Relationship from a fact to a subject.
pub const ABOUT: &str = "ABOUT";
/// Index of entities by name.
pub const ENTITY_NAME_INDEX: &str = "entity_name";
/// Default number of rows.
pub const DEFAULT_LIMIT: usize = 100;
/// Most rows per call.
pub const MAX_LIMIT: usize = 1_000;

/// How much one call may read.
#[derive(Clone, Copy, Debug, PartialEq)]
///
/// Only `subjects`, `links_per_subject` and `links` set `truncated`, and
/// only when a subject or memory the caller can find was left out. The
/// other two bound reads silently: reporting them would reveal that hidden
/// subjects or memories exist.
pub struct Caps {
    /// Newest `:Entity` ids kept (keys only) when subjects are not named.
    pub ids: usize,
    /// Subjects the caller can find that are examined.
    pub subjects: usize,
    /// Memories the caller can find counted per subject.
    pub links_per_subject: usize,
    /// Memories the caller can find counted in all.
    pub links: usize,
    /// `ABOUT` links read per subject, whoever can see them.
    pub reads_per_subject: usize,
}

impl Default for Caps {
    fn default() -> Self {
        Caps {
            ids: 100_000,
            subjects: 5_000,
            links_per_subject: 4_096,
            links: 50_000,
            reads_per_subject: 16_384,
        }
    }
}

/// Who holds the knowledge.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum HolderKind {
    /// The principal that owns the memories.
    Person,
    /// The team the memories are shared with.
    Team,
}

impl HolderKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            HolderKind::Person => "person",
            HolderKind::Team => "team",
        }
    }
}

/// Filters and limits for [`who_knows`].
#[derive(Clone, Debug, PartialEq)]
pub struct WhoKnowsOptions {
    /// Only the subject with exactly this name (index lookup).
    pub subject: Option<String>,
    /// Only subjects whose name contains this (case-insensitive).
    pub matching: Option<String>,
    /// Only memories shared with this team.
    pub team: Option<String>,
    /// Only memories owned by this principal.
    pub person: Option<String>,
    pub limit: usize,
    pub as_of: Option<Micros>,
    /// Not settable from Cypher.
    pub caps: Caps,
}

impl Default for WhoKnowsOptions {
    fn default() -> Self {
        WhoKnowsOptions {
            subject: None,
            matching: None,
            team: None,
            person: None,
            limit: DEFAULT_LIMIT,
            as_of: None,
            caps: Caps::default(),
        }
    }
}

impl WhoKnowsOptions {
    /// Parse the Cypher options map; unknown keys are rejected.
    pub fn from_value(v: &Value) -> Result<Self> {
        let m = match v {
            Value::Null => return Ok(WhoKnowsOptions::default()),
            Value::Map(m) => m,
            other => {
                return Err(BambooError::InvalidArgument(format!(
                    "org.whoKnows options must be a map, got {}",
                    other.type_name()
                )))
            }
        };
        const KNOWN: [&str; 6] = ["subject", "match", "team", "person", "limit", "as_of"];
        if let Some(bad) = m.keys().find(|k| !KNOWN.contains(&k.as_str())) {
            return Err(BambooError::InvalidArgument(format!(
                "unknown org.whoKnows option `{bad}`"
            )));
        }
        let text = |k: &str| -> Result<Option<String>> {
            match m.get(k) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(s)) => Ok(Some(s.trim().to_string()).filter(|s| !s.is_empty())),
                Some(other) => Err(BambooError::InvalidArgument(format!(
                    "org.whoKnows option `{k}` must be a string, got {}",
                    other.type_name()
                ))),
            }
        };
        let limit = match m.get("limit") {
            None | Some(Value::Null) => DEFAULT_LIMIT,
            Some(Value::Int(i)) if (1..=MAX_LIMIT as i64).contains(i) => {
                usize::try_from(*i).unwrap_or(DEFAULT_LIMIT)
            }
            Some(_) => {
                return Err(BambooError::InvalidArgument(format!(
                    "org.whoKnows option `limit` must be an integer from 1 to {MAX_LIMIT}"
                )))
            }
        };
        let as_of = match m.get("as_of") {
            None | Some(Value::Null) => None,
            Some(v) => Some(crate::graph::value_to_micros(v, "as_of")?),
        };
        Ok(WhoKnowsOptions {
            subject: text("subject")?,
            matching: text("match")?,
            team: text("team")?,
            person: text("person")?,
            limit,
            as_of,
            caps: Caps::default(),
        })
    }
}

/// One aggregated row.
#[derive(Clone, Debug, PartialEq)]
pub struct WhoKnowsRow {
    pub subject: String,
    pub holder: String,
    pub kind: HolderKind,
    /// Visible memories about the subject.
    pub facts: u64,
    /// Newest `valid_from` among them.
    pub latest: Micros,
}

/// The rows, and whether a cap stopped the reading early (the counts may
/// then be low, and some subjects missing).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct WhoKnows {
    pub rows: Vec<WhoKnowsRow>,
    pub truncated: bool,
}

/// Keys listed per page when looking for the newest entities.
const PAGE: usize = 1_024;

/// The newest `cap` `:Entity` ids, newest first, and whether there were
/// more. UUIDv7 ids sort oldest first and the store reads forwards only, so
/// every id is listed (keys only, counted against the scan budget) and the
/// last `cap` are kept.
async fn newest_entities(kv: &dyn KvRead, cap: usize) -> Result<(Vec<ObjectId>, bool)> {
    let prefix = label_prefix(ENTITY_LABEL)?;
    let mut keep: std::collections::VecDeque<ObjectId> = std::collections::VecDeque::new();
    let mut more = false;
    let mut after: Option<Vec<u8>> = None;
    loop {
        let page = kv.scan_range(&prefix, after.as_deref(), PAGE).await?;
        for (k, _) in &page {
            if let Key::Label { id, .. } = Key::decode(k)? {
                keep.push_back(id);
                if keep.len() > cap {
                    keep.pop_front();
                    more = true;
                }
            }
        }
        if page.len() < PAGE {
            break;
        }
        after = page.last().map(|(k, _)| k.to_vec());
    }
    Ok((keep.into_iter().rev().collect(), more))
}

/// Aggregate who knows what over what `scope` can find under `temporal`.
pub async fn who_knows(
    kv: &dyn KvRead,
    scope: &ScopeSet,
    temporal: TemporalFilter,
    opts: &WhoKnowsOptions,
) -> Result<WhoKnows> {
    let now = bamboo_core::model::now_micros();
    let caps = opts.caps;
    // `can_find`: what a scan may return to this caller. Restricted
    // memories are never found, and memories shared with someone else stay
    // hidden; memories shared with the caller count.
    let visible =
        |v: &VertexRecord| scope.can_find(v) && temporal.admits(v.valid_from, v.valid_to, now);
    let mut truncated = false;
    let ids: Vec<ObjectId> = match &opts.subject {
        Some(name) => {
            pi_seek(
                kv,
                ENTITY_NAME_INDEX,
                &Value::String(name.clone()),
                caps.ids,
            )
            .await?
        }
        None => {
            // Whether older ids were dropped is not reported: they include
            // subjects the caller cannot see.
            let (ids, _) = newest_entities(kv, caps.ids).await?;
            ids
        }
    };
    let needle = opts.matching.as_deref().map(str::to_lowercase);
    let about = [ABOUT.to_string()];
    let mut facts: HashMap<ObjectId, Option<VertexRecord>> = HashMap::new();
    let mut counted: HashSet<(String, ObjectId)> = HashSet::new();
    let mut agg: HashMap<(String, HolderKind, String), (u64, Micros)> = HashMap::new();
    let (mut subjects, mut credited) = (0usize, 0usize);
    'entities: for eid in ids {
        let Some(e) = get_vertex(kv, &eid).await?.filter(|e| visible(e)) else {
            continue;
        };
        let Some(Value::String(name)) = e.properties.get("name") else {
            continue;
        };
        if opts.subject.as_deref().is_some_and(|s| s != name)
            || needle
                .as_deref()
                .is_some_and(|n| !name.to_lowercase().contains(n))
        {
            continue;
        }
        if subjects >= caps.subjects {
            truncated = true;
            break;
        }
        subjects += 1;
        let adj = hops(kv, &eid, Direction::In, &about, caps.reads_per_subject).await?;
        let mut here = 0usize;
        for h in adj {
            if !temporal.admits(h.header.valid_from, h.header.valid_to, now) {
                continue;
            }
            let fact = match facts.get(&h.neighbor) {
                Some(f) => f.clone(),
                None => {
                    let f = get_vertex(kv, &h.neighbor)
                        .await?
                        .filter(|f| f.has_label(FACT_LABEL) && visible(f));
                    facts.insert(h.neighbor, f.clone());
                    f
                }
            };
            let Some(f) = fact else {
                continue;
            };
            let team = match &f.visibility {
                Visibility::Team(t) => Some(t.as_str()),
                _ => None,
            };
            if opts.team.as_deref().is_some_and(|t| team != Some(t))
                || opts.person.as_deref().is_some_and(|p| f.owner != p)
                || counted.contains(&(name.clone(), f.id))
            {
                continue;
            }
            // Only a memory the caller can find, and would have counted,
            // makes the result partial.
            if credited >= caps.links {
                truncated = true;
                break 'entities;
            }
            if here >= caps.links_per_subject {
                truncated = true;
                break;
            }
            counted.insert((name.clone(), f.id));
            here += 1;
            credited += 1;
            let mut credit = |kind: HolderKind, holder: &str| {
                let slot = agg
                    .entry((name.clone(), kind, holder.to_string()))
                    .or_insert((0, f.valid_from));
                slot.0 += 1;
                slot.1 = slot.1.max(f.valid_from);
            };
            credit(HolderKind::Person, &f.owner);
            if let Some(t) = team {
                credit(HolderKind::Team, t);
            }
        }
    }
    let mut rows: Vec<WhoKnowsRow> = agg
        .into_iter()
        .map(|((subject, kind, holder), (facts, latest))| WhoKnowsRow {
            subject,
            holder,
            kind,
            facts,
            latest,
        })
        .collect();
    rows.sort_by(|a, b| {
        b.facts
            .cmp(&a.facts)
            .then(b.latest.cmp(&a.latest))
            .then(a.subject.cmp(&b.subject))
            .then(a.kind.cmp(&b.kind))
            .then(a.holder.cmp(&b.holder))
    });
    rows.truncate(opts.limit);
    Ok(WhoKnows { rows, truncated })
}

/// Map form of a row (for tests and JSON).
impl WhoKnowsRow {
    pub fn to_value(&self) -> Value {
        let mut m = BTreeMap::new();
        m.insert("subject".into(), Value::String(self.subject.clone()));
        m.insert("holder".into(), Value::String(self.holder.clone()));
        m.insert("kind".into(), Value::String(self.kind.as_str().into()));
        m.insert("facts".into(), Value::Int(self.facts as i64));
        m.insert(
            "latest".into(),
            Value::String(bamboo_core::model::format_micros(self.latest)),
        );
        Value::Map(m)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, Value)]) -> Value {
        Value::Map(
            pairs
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
        )
    }

    #[test]
    fn options_parse_and_reject() {
        assert_eq!(
            WhoKnowsOptions::from_value(&Value::Null).unwrap(),
            WhoKnowsOptions::default()
        );
        let o = WhoKnowsOptions::from_value(&map(&[
            ("subject", Value::String(" vault ".into())),
            ("match", Value::String("VA".into())),
            ("team", Value::String("ops".into())),
            ("person", Value::String("".into())),
            ("limit", Value::Int(5)),
            ("as_of", Value::Int(7)),
        ]))
        .unwrap();
        assert_eq!(o.subject.as_deref(), Some("vault"));
        assert_eq!(o.matching.as_deref(), Some("VA"));
        assert_eq!(o.team.as_deref(), Some("ops"));
        assert_eq!(o.person, None);
        assert_eq!((o.limit, o.as_of), (5, Some(7)));
        for (bad, want) in [
            (Value::Int(1), "must be a map"),
            (map(&[("nope", Value::Null)]), "unknown"),
            (map(&[("limit", Value::Int(0))]), "limit"),
            (map(&[("limit", Value::Int(MAX_LIMIT as i64 + 1))]), "limit"),
            (map(&[("limit", Value::String("x".into()))]), "limit"),
            (map(&[("team", Value::Int(1))]), "must be a string"),
        ] {
            let e = WhoKnowsOptions::from_value(&bad).unwrap_err().to_string();
            assert!(e.contains(want), "{want}: {e}");
        }
    }

    #[test]
    fn rows_have_a_map_form() {
        let r = WhoKnowsRow {
            subject: "vault".into(),
            holder: "ops".into(),
            kind: HolderKind::Team,
            facts: 2,
            latest: 0,
        };
        let Value::Map(m) = r.to_value() else {
            panic!("not a map")
        };
        assert_eq!(m["kind"], Value::String("team".into()));
        assert_eq!(m["facts"], Value::Int(2));
        assert_eq!(HolderKind::Person.as_str(), "person");
    }
}
