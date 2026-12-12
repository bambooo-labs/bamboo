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
//! Cost is bounded: at most [`MAX_SUBJECTS_SCANNED`] entities are read
//! (in id order, oldest first), at most [`MAX_HOPS_PER_VERTEX`] `ABOUT`
//! links per entity and at most [`MAX_FACTS_SCANNED`] links in all, on top
//! of the statement's own scan budget.

use crate::graph::{get_vertex, hops, label_scan, Direction};
use crate::kv::KvRead;
use crate::recall::{ENTITY_LABEL, FACT_LABEL, MAX_HOPS_PER_VERTEX};
use bamboo_core::error::{BambooError, Result};
use bamboo_core::model::{Micros, TemporalFilter, Value, VertexRecord, Visibility};
use bamboo_core::{ObjectId, ScopeSet};
use std::collections::{BTreeMap, HashMap, HashSet};

/// Relationship from a fact to a subject.
pub const ABOUT: &str = "ABOUT";
/// Most entities read per call.
pub const MAX_SUBJECTS_SCANNED: usize = 5_000;
/// Most fact links examined per call.
pub const MAX_FACTS_SCANNED: usize = 50_000;
/// Default number of rows.
pub const DEFAULT_LIMIT: usize = 100;
/// Most rows per call.
pub const MAX_LIMIT: usize = 1_000;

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
    /// Only subjects whose name contains this (case-insensitive).
    pub subject: Option<String>,
    /// Only memories shared with this team.
    pub team: Option<String>,
    /// Only memories owned by this principal.
    pub person: Option<String>,
    pub limit: usize,
    pub as_of: Option<Micros>,
}

impl Default for WhoKnowsOptions {
    fn default() -> Self {
        WhoKnowsOptions {
            subject: None,
            team: None,
            person: None,
            limit: DEFAULT_LIMIT,
            as_of: None,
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
        const KNOWN: [&str; 5] = ["subject", "team", "person", "limit", "as_of"];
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
            team: text("team")?,
            person: text("person")?,
            limit,
            as_of,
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

/// Aggregate who knows what over what `scope` can see under `temporal`.
pub async fn who_knows(
    kv: &dyn KvRead,
    scope: &ScopeSet,
    temporal: TemporalFilter,
    opts: &WhoKnowsOptions,
) -> Result<Vec<WhoKnowsRow>> {
    let now = bamboo_core::model::now_micros();
    // `can_find`: what a scan may return to this caller. Restricted
    // memories are never found, and memories shared with someone else stay
    // hidden; memories shared with the caller count.
    let visible =
        |v: &VertexRecord| scope.can_find(v) && temporal.admits(v.valid_from, v.valid_to, now);
    let needle = opts.subject.as_deref().map(str::to_lowercase);
    let about = [ABOUT.to_string()];
    let mut facts: HashMap<ObjectId, Option<VertexRecord>> = HashMap::new();
    let mut counted: HashSet<(String, ObjectId)> = HashSet::new();
    let mut agg: HashMap<(String, HolderKind, String), (u64, Micros)> = HashMap::new();
    let mut examined = 0usize;
    'entities: for eid in label_scan(kv, ENTITY_LABEL, MAX_SUBJECTS_SCANNED).await? {
        let Some(e) = get_vertex(kv, &eid).await?.filter(|e| visible(e)) else {
            continue;
        };
        let Some(Value::String(name)) = e.properties.get("name") else {
            continue;
        };
        if needle
            .as_deref()
            .is_some_and(|n| !name.to_lowercase().contains(n))
        {
            continue;
        }
        for h in hops(kv, &eid, Direction::In, &about, MAX_HOPS_PER_VERTEX).await? {
            if examined >= MAX_FACTS_SCANNED {
                break 'entities;
            }
            examined += 1;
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
                || !counted.insert((name.clone(), f.id))
            {
                continue;
            }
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
    Ok(rows)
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
            ("team", Value::String("ops".into())),
            ("person", Value::String("".into())),
            ("limit", Value::Int(5)),
            ("as_of", Value::Int(7)),
        ]))
        .unwrap();
        assert_eq!(o.subject.as_deref(), Some("vault"));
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
