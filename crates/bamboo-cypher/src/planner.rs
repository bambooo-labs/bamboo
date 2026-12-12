// SPDX-License-Identifier: Elastic-2.0
//! Logical planner with mandatory security and immutability guardrails.
//!
//! * Every operator that introduces graph objects into a row — `NodeScan`
//!   (vertex/label/property-index/id seeks), `Expand` and procedure calls —
//!   carries a non-optional [`Guard`] holding the caller's `ScopeSet` and
//!   temporal filter. The executor enforces it inside the operator, so
//!   visibility never depends on a client `WHERE` clause.
//! * `SET n.id`, `REMOVE n.id`, map writes containing `id`, and `id` inside
//!   `CREATE`/`MERGE` patterns fail with `ImmutableIdentifier`.
//! * With `require_params`, string and list literals are rejected
//!   (`LiteralPolicy`) so prompt-injected text cannot become query structure.
//! * Variable-length patterns are capped at `max_hops`.

use crate::ast::*;
use bamboo_core::error::{BambooError, Result};
use bamboo_core::model::TemporalFilter;
use bamboo_core::ScopeSet;
use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::sync::Arc;

/// Planning inputs.
#[derive(Clone, Debug)]
pub struct PlanContext {
    pub scope: Arc<ScopeSet>,
    pub temporal: TemporalFilter,
    pub require_params: bool,
    pub max_hops: u32,
    /// `(index_name, label, property)` of registered property indexes.
    pub property_indexes: Vec<(String, String, String)>,
}

impl PlanContext {
    pub fn new(scope: ScopeSet) -> Self {
        PlanContext {
            scope: Arc::new(scope),
            temporal: TemporalFilter::All,
            require_params: false,
            max_hops: 3,
            property_indexes: Vec::new(),
        }
    }
}

/// The mandatory visibility predicate attached to every scan/expand.
#[derive(Clone, Debug, PartialEq)]
pub struct Guard {
    pub scope: Arc<ScopeSet>,
    pub temporal: TemporalFilter,
}

impl std::fmt::Display for Guard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Visible(principal={}, teams={:?}, inherited={:?}, company={}, temporal={:?})",
            self.scope.principal,
            self.scope.teams,
            self.scope.inherited,
            self.scope.company,
            self.temporal
        )
    }
}

/// How a `NodeScan` locates candidates.
#[derive(Clone, Debug, PartialEq)]
pub enum Seek {
    /// `V/{uuid}` point lookup.
    ById(Expr),
    /// `PI/{index}/{value}/` prefix scan.
    PropertyIndex { index: String, value: Expr },
    /// `LB/{label}/` prefix scan.
    Label(String),
    /// `V/` full scan.
    AllNodes,
}

/// Built-in procedures.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Procedure {
    Recall,
    Keyword,
    Vector,
    Invalidate,
    Suggest,
    Suggestions,
    Approve,
    Dismiss,
    Consolidate,
    Audit,
    Confirm,
    Confirmations,
    Stale,
    AuditVerify,
    OrgSetTeam,
    OrgAddMember,
    OrgRemoveMember,
    OrgTeams,
    OrgMembers,
    Share,
    Unshare,
    Shares,
    Restrict,
    Restricted,
    OrgWhoKnows,
}

impl Procedure {
    pub fn lookup(name: &str) -> Option<Procedure> {
        match name.to_ascii_lowercase().as_str() {
            "memory.recall" => Some(Procedure::Recall),
            "memory.keyword" => Some(Procedure::Keyword),
            "memory.vector" => Some(Procedure::Vector),
            "memory.invalidate" => Some(Procedure::Invalidate),
            "memory.suggest" => Some(Procedure::Suggest),
            "memory.suggestions" => Some(Procedure::Suggestions),
            "memory.approve" => Some(Procedure::Approve),
            "memory.dismiss" => Some(Procedure::Dismiss),
            "memory.consolidate" => Some(Procedure::Consolidate),
            "memory.audit" => Some(Procedure::Audit),
            "memory.confirm" => Some(Procedure::Confirm),
            "memory.confirmations" => Some(Procedure::Confirmations),
            "memory.stale" => Some(Procedure::Stale),
            "memory.auditverify" => Some(Procedure::AuditVerify),
            "org.setteam" => Some(Procedure::OrgSetTeam),
            "org.addmember" => Some(Procedure::OrgAddMember),
            "org.removemember" => Some(Procedure::OrgRemoveMember),
            "org.teams" => Some(Procedure::OrgTeams),
            "org.members" => Some(Procedure::OrgMembers),
            "memory.share" => Some(Procedure::Share),
            "memory.unshare" => Some(Procedure::Unshare),
            "memory.shares" => Some(Procedure::Shares),
            "memory.restrict" => Some(Procedure::Restrict),
            "memory.restricted" => Some(Procedure::Restricted),
            "org.whoknows" => Some(Procedure::OrgWhoKnows),
            _ => None,
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Procedure::Recall => "memory.recall",
            Procedure::Keyword => "memory.keyword",
            Procedure::Vector => "memory.vector",
            Procedure::Invalidate => "memory.invalidate",
            Procedure::Suggest => "memory.suggest",
            Procedure::Suggestions => "memory.suggestions",
            Procedure::Approve => "memory.approve",
            Procedure::Dismiss => "memory.dismiss",
            Procedure::Consolidate => "memory.consolidate",
            Procedure::Audit => "memory.audit",
            Procedure::Confirm => "memory.confirm",
            Procedure::Confirmations => "memory.confirmations",
            Procedure::Stale => "memory.stale",
            Procedure::AuditVerify => "memory.auditVerify",
            Procedure::OrgSetTeam => "org.setTeam",
            Procedure::OrgAddMember => "org.addMember",
            Procedure::OrgRemoveMember => "org.removeMember",
            Procedure::OrgTeams => "org.teams",
            Procedure::OrgMembers => "org.members",
            Procedure::Share => "memory.share",
            Procedure::Unshare => "memory.unshare",
            Procedure::Shares => "memory.shares",
            Procedure::Restrict => "memory.restrict",
            Procedure::Restricted => "memory.restricted",
            Procedure::OrgWhoKnows => "org.whoKnows",
        }
    }

    pub fn writes(&self) -> bool {
        matches!(
            self,
            Procedure::Invalidate
                | Procedure::Suggest
                | Procedure::Approve
                | Procedure::Dismiss
                | Procedure::Consolidate
                | Procedure::Confirm
                | Procedure::OrgSetTeam
                | Procedure::OrgAddMember
                | Procedure::OrgRemoveMember
                | Procedure::Share
                | Procedure::Unshare
                | Procedure::Restrict
        )
    }

    pub fn signature(&self) -> &'static str {
        match self {
            Procedure::Recall => "memory.recall(query_text :: STRING, query_vec = null :: LIST<FLOAT>?, options = {} :: MAP)",
            Procedure::Keyword => "memory.keyword(query_text :: STRING, k = 20 :: INTEGER, options = {} :: MAP)",
            Procedure::Vector => "memory.vector(query_vec :: LIST<FLOAT>, k = 20 :: INTEGER, options = {} :: MAP)",
            Procedure::Invalidate => "memory.invalidate(old_id :: STRING, new_id :: STRING, at = now :: STRING|INTEGER)",
            Procedure::Suggest => "memory.suggest(text :: STRING, options = {} :: MAP)",
            Procedure::Suggestions => "memory.suggestions()",
            Procedure::Approve => "memory.approve(suggestion_id :: STRING, fact :: NODE)",
            Procedure::Dismiss => "memory.dismiss(suggestion_id :: STRING)",
            Procedure::Consolidate => "memory.consolidate(options = {} :: MAP)",
            Procedure::Audit => "memory.audit(options = {} :: MAP)",
            Procedure::Confirm => "memory.confirm(id :: STRING|NODE)",
            Procedure::Confirmations => "memory.confirmations(ids :: LIST<STRING>|STRING|NODE)",
            Procedure::Stale => "memory.stale(options = {} :: MAP)",
            Procedure::AuditVerify => "memory.auditVerify()",
            Procedure::OrgSetTeam => "org.setTeam(team :: STRING, parent = null :: STRING?)",
            Procedure::OrgAddMember => "org.addMember(principal :: STRING, team :: STRING)",
            Procedure::OrgRemoveMember => "org.removeMember(principal :: STRING, team :: STRING)",
            Procedure::OrgTeams => "org.teams()",
            Procedure::OrgMembers => "org.members(team = null :: STRING?)",
            Procedure::Share => "memory.share(id :: STRING, principal :: STRING, right = 'read' :: STRING)",
            Procedure::Unshare => "memory.unshare(id :: STRING, principal :: STRING)",
            Procedure::Shares => "memory.shares(id :: STRING)",
            Procedure::Restrict => "memory.restrict(id :: STRING, restricted = true :: BOOLEAN)",
            Procedure::Restricted => "memory.restricted()",
            Procedure::OrgWhoKnows => "org.whoKnows(options = {} :: MAP)",
        }
    }

    pub fn columns(&self) -> &'static [&'static str] {
        match self {
            Procedure::Recall => &[
                "fact",
                "id",
                "text",
                "score",
                "via",
                "entities",
                "sources",
                "tokens",
                "valid_from",
                "valid_to",
                "confidence",
                "owner",
                "created_at",
                "updated_by",
                "updated_at",
                "confirmations",
                "contributors",
            ],
            Procedure::Keyword | Procedure::Vector => &["node", "id", "score"],
            Procedure::Invalidate => &["edge", "old", "new", "at"],
            Procedure::Suggest => &["id", "status", "reason", "expires_at"],
            Procedure::Suggestions => &[
                "id",
                "text",
                "about",
                "source",
                "owner",
                "created_at",
                "expires_at",
            ],
            Procedure::Approve => &["node", "id", "suggestion"],
            Procedure::Dismiss => &["id", "dismissed"],
            Procedure::Consolidate => &["action", "kept", "other", "similarity", "reason"],
            Procedure::Audit => &[
                "id",
                "at",
                "seq",
                "actor",
                "action",
                "maintenance",
                "statement_sha256",
                "idempotency_key",
                "created",
                "updated",
                "deleted",
                "ids_omitted",
                "subject",
                "detail",
                "prev_hash",
                "hash",
            ],
            Procedure::AuditVerify => &[
                "partition",
                "ok",
                "entries",
                "verified",
                "unchained",
                "head",
                "starts_after_removed",
                "broken_seq",
                "broken_id",
                "broken_at",
                "reason",
            ],
            Procedure::Confirm | Procedure::Confirmations | Procedure::Stale => &[
                "id",
                "text",
                "owner",
                "created_at",
                "confirmations",
                "contributors",
                "last_confirmed",
                "stale",
            ],
            Procedure::OrgSetTeam | Procedure::OrgTeams => &["team", "parent"],
            Procedure::OrgAddMember | Procedure::OrgRemoveMember => {
                &["principal", "team", "changed"]
            }
            Procedure::OrgMembers => &["principal", "team"],
            Procedure::Share => &["id", "principal", "right", "changed"],
            Procedure::Unshare => &["id", "principal", "changed"],
            Procedure::Shares => &["id", "owner", "visibility", "restricted", "shares"],
            Procedure::Restrict => &["id", "restricted", "changed"],
            Procedure::Restricted => &["id", "owner", "visibility", "shares"],
            Procedure::OrgWhoKnows => {
                &["subject", "holder", "kind", "facts", "latest", "truncated"]
            }
        }
    }

    pub fn arity(&self) -> (usize, usize) {
        match self {
            Procedure::Recall => (1, 3),
            Procedure::Keyword | Procedure::Vector => (1, 3),
            Procedure::Invalidate => (2, 3),
            Procedure::Suggest => (1, 2),
            Procedure::Suggestions => (0, 0),
            Procedure::Approve => (2, 2),
            Procedure::Dismiss => (1, 1),
            Procedure::Consolidate => (0, 1),
            Procedure::Audit => (0, 1),
            Procedure::Confirm | Procedure::Confirmations => (1, 1),
            Procedure::Stale => (0, 1),
            Procedure::AuditVerify => (0, 0),
            Procedure::OrgSetTeam => (1, 2),
            Procedure::OrgAddMember | Procedure::OrgRemoveMember => (2, 2),
            Procedure::OrgTeams => (0, 0),
            Procedure::OrgMembers => (0, 1),
            Procedure::Share => (2, 3),
            Procedure::Unshare => (2, 2),
            Procedure::Shares => (1, 1),
            Procedure::Restrict => (1, 2),
            Procedure::Restricted => (0, 0),
            Procedure::OrgWhoKnows => (0, 1),
        }
    }

    pub fn all() -> [Procedure; 25] {
        [
            Procedure::Recall,
            Procedure::Keyword,
            Procedure::Vector,
            Procedure::Invalidate,
            Procedure::Suggest,
            Procedure::Suggestions,
            Procedure::Approve,
            Procedure::Dismiss,
            Procedure::Consolidate,
            Procedure::Audit,
            Procedure::Confirm,
            Procedure::Confirmations,
            Procedure::Stale,
            Procedure::AuditVerify,
            Procedure::OrgSetTeam,
            Procedure::OrgAddMember,
            Procedure::OrgRemoveMember,
            Procedure::OrgTeams,
            Procedure::OrgMembers,
            Procedure::Share,
            Procedure::Unshare,
            Procedure::Shares,
            Procedure::Restrict,
            Procedure::Restricted,
            Procedure::OrgWhoKnows,
        ]
    }
}

/// Physical-ish logical operators, executed as a pipeline over rows.
#[derive(Clone, Debug, PartialEq)]
pub enum Op {
    NodeScan {
        var: String,
        seek: Seek,
        labels: Vec<String>,
        props: Option<Expr>,
        guard: Guard,
    },
    /// Re-check labels/properties of an already-bound node.
    NodeCheck {
        var: String,
        labels: Vec<String>,
        props: Option<Expr>,
    },
    Expand {
        from: String,
        rel_var: Option<String>,
        to: String,
        to_bound: bool,
        types: Vec<String>,
        dir: RelDir,
        min_hops: u32,
        max_hops: u32,
        rel_props: Option<Expr>,
        to_labels: Vec<String>,
        to_props: Option<Expr>,
        /// Hidden variable tracking edges used in this MATCH (uniqueness).
        uniq: String,
        guard: Guard,
    },
    Filter(Expr),
    Optional {
        ops: Vec<Op>,
        introduced: Vec<String>,
    },
    Unwind {
        expr: Expr,
        alias: String,
    },
    Project {
        items: Vec<(Expr, String)>,
        distinct: bool,
        retain_input: bool,
    },
    Aggregate {
        keys: Vec<(Expr, String)>,
        aggs: Vec<(Expr, String)>,
    },
    Sort(Vec<(Expr, bool)>),
    Skip(Expr),
    Limit(Expr),
    Select(Vec<String>),
    Create {
        patterns: Vec<PathPattern>,
        guard: Guard,
    },
    Merge {
        pattern: PathPattern,
        on_create: Vec<SetItem>,
        on_match: Vec<SetItem>,
        guard: Guard,
    },
    Set {
        items: Vec<SetItem>,
        guard: Guard,
    },
    Remove {
        items: Vec<RemoveItem>,
        guard: Guard,
    },
    Delete {
        detach: bool,
        exprs: Vec<Expr>,
        guard: Guard,
    },
    Call {
        proc: Procedure,
        args: Vec<Expr>,
        yields: Vec<(String, String)>,
        guard: Guard,
    },
    Admin(AdminCommand),
}

impl Op {
    /// The guard of operators that read or modify graph objects.
    pub fn guard(&self) -> Option<&Guard> {
        match self {
            Op::NodeScan { guard, .. }
            | Op::Expand { guard, .. }
            | Op::Create { guard, .. }
            | Op::Merge { guard, .. }
            | Op::Set { guard, .. }
            | Op::Remove { guard, .. }
            | Op::Delete { guard, .. }
            | Op::Call { guard, .. } => Some(guard),
            _ => None,
        }
    }
}

/// A planned statement.
#[derive(Clone, Debug, PartialEq)]
pub struct LogicalPlan {
    pub ops: Vec<Op>,
    pub columns: Vec<String>,
    pub writes: bool,
    pub guard: Guard,
}

impl LogicalPlan {
    /// Human-readable plan (one operator per line).
    pub fn explain(&self) -> String {
        let mut s = String::new();
        explain_ops(&self.ops, 0, &mut s);
        s
    }

    /// Visit every operator, including nested `Optional` bodies.
    pub fn visit(&self, f: &mut dyn FnMut(&Op)) {
        fn go(ops: &[Op], f: &mut dyn FnMut(&Op)) {
            for op in ops {
                f(op);
                if let Op::Optional { ops, .. } = op {
                    go(ops, f);
                }
            }
        }
        go(&self.ops, f);
    }
}

fn explain_ops(ops: &[Op], depth: usize, s: &mut String) {
    for op in ops {
        let pad = "  ".repeat(depth);
        let _ = match op {
            Op::NodeScan { var, seek, labels, guard, .. } => {
                let seek = match seek {
                    Seek::ById(_) => "VertexById".to_string(),
                    Seek::PropertyIndex { index, .. } => format!("PropertyIndexSeek({index})"),
                    Seek::Label(l) => format!("LabelScan({l})"),
                    Seek::AllNodes => "AllNodesScan".to_string(),
                };
                writeln!(s, "{pad}NodeScan {var} via {seek} labels={labels:?} guard={guard}")
            }
            Op::NodeCheck { var, labels, .. } => writeln!(s, "{pad}NodeCheck {var} labels={labels:?}"),
            Op::Expand { from, to, types, dir, min_hops, max_hops, guard, .. } => writeln!(
                s,
                "{pad}Expand ({from})-[{types:?} {dir:?} *{min_hops}..{max_hops}]-({to}) guard={guard}"
            ),
            Op::Filter(_) => writeln!(s, "{pad}Filter"),
            Op::Optional { ops, .. } => {
                let _ = writeln!(s, "{pad}Optional");
                explain_ops(ops, depth + 1, s);
                Ok(())
            }
            Op::Unwind { alias, .. } => writeln!(s, "{pad}Unwind {alias}"),
            Op::Project { items, distinct, .. } => writeln!(
                s,
                "{pad}Project{} {:?}",
                if *distinct { " DISTINCT" } else { "" },
                items.iter().map(|i| &i.1).collect::<Vec<_>>()
            ),
            Op::Aggregate { keys, aggs } => writeln!(
                s,
                "{pad}Aggregate keys={:?} aggs={:?}",
                keys.iter().map(|i| &i.1).collect::<Vec<_>>(),
                aggs.iter().map(|i| &i.1).collect::<Vec<_>>()
            ),
            Op::Sort(_) => writeln!(s, "{pad}Sort"),
            Op::Skip(_) => writeln!(s, "{pad}Skip"),
            Op::Limit(_) => writeln!(s, "{pad}Limit"),
            Op::Select(c) => writeln!(s, "{pad}Select {c:?}"),
            Op::Create { guard, .. } => writeln!(s, "{pad}Create guard={guard}"),
            Op::Merge { guard, .. } => writeln!(s, "{pad}Merge guard={guard}"),
            Op::Set { guard, .. } => writeln!(s, "{pad}Set guard={guard}"),
            Op::Remove { guard, .. } => writeln!(s, "{pad}Remove guard={guard}"),
            Op::Delete { detach, guard, .. } => writeln!(s, "{pad}Delete detach={detach} guard={guard}"),
            Op::Call { proc, guard, .. } => writeln!(s, "{pad}Call {} guard={guard}", proc.name()),
            Op::Admin(a) => writeln!(s, "{pad}Admin {a:?}"),
        };
    }
}

/// Plan a parsed statement.
pub fn plan(stmt: &Statement, ctx: &PlanContext) -> Result<LogicalPlan> {
    let guard = Guard {
        scope: ctx.scope.clone(),
        temporal: ctx.temporal,
    };
    match stmt {
        Statement::Admin(a) => {
            let columns = match a {
                AdminCommand::ShowDatabases => vec!["name", "writer", "epoch", "seq"],
                AdminCommand::ShowIndexes => vec!["name", "type", "label", "properties", "dims"],
                AdminCommand::ShowProcedures => vec!["name", "signature", "mode"],
                _ => vec!["name", "created"],
            };
            Ok(LogicalPlan {
                ops: vec![Op::Admin(a.clone())],
                columns: columns.into_iter().map(String::from).collect(),
                writes: a.is_write(),
                guard,
            })
        }
        Statement::Query(q) => {
            if ctx.require_params {
                check_literal_policy(q)?;
            }
            Planner {
                ctx,
                guard,
                bound: Vec::new(),
                anon: 0,
                ops: Vec::new(),
                writes: false,
            }
            .query(q)
        }
    }
}

struct Planner<'a> {
    ctx: &'a PlanContext,
    guard: Guard,
    /// Variables in scope, in binding order.
    bound: Vec<String>,
    anon: usize,
    ops: Vec<Op>,
    writes: bool,
}

fn is_hidden(v: &str) -> bool {
    v.starts_with("__")
}

impl Planner<'_> {
    fn fresh(&mut self, kind: &str) -> String {
        self.anon += 1;
        format!("__{kind}{}", self.anon)
    }

    fn is_bound(&self, v: &str) -> bool {
        self.bound.iter().any(|b| b == v)
    }

    fn bind(&mut self, v: &str) {
        if !self.is_bound(v) {
            self.bound.push(v.to_string());
        }
    }

    fn check_vars(&self, e: &Expr) -> Result<()> {
        for v in e.vars() {
            if !self.is_bound(&v) {
                return Err(BambooError::Plan(format!("variable `{v}` not defined")));
            }
        }
        Ok(())
    }

    fn query(mut self, q: &Query) -> Result<LogicalPlan> {
        let mut columns = Vec::new();
        let n = q.clauses.len();
        for (i, c) in q.clauses.iter().enumerate() {
            let last = i + 1 == n;
            match c {
                Clause::Match {
                    optional,
                    patterns,
                    where_,
                } => {
                    if *optional {
                        let saved_ops = std::mem::take(&mut self.ops);
                        let before: Vec<String> = self.bound.clone();
                        self.match_clause(patterns, where_.as_ref())?;
                        let inner = std::mem::replace(&mut self.ops, saved_ops);
                        let introduced = self
                            .bound
                            .iter()
                            .filter(|v| !before.contains(v))
                            .cloned()
                            .collect();
                        self.ops.push(Op::Optional {
                            ops: inner,
                            introduced,
                        });
                    } else {
                        self.match_clause(patterns, where_.as_ref())?;
                    }
                }
                Clause::Unwind { expr, alias } => {
                    self.check_vars(expr)?;
                    if self.is_bound(alias) {
                        return Err(BambooError::Plan(format!(
                            "variable `{alias}` already defined"
                        )));
                    }
                    self.ops.push(Op::Unwind {
                        expr: expr.clone(),
                        alias: alias.clone(),
                    });
                    self.bind(alias);
                }
                Clause::With(p) => {
                    let cols = self.projection(p)?;
                    self.bound = cols;
                    if let Some(w) = &p.where_ {
                        self.check_vars(w)?;
                        self.ops.push(Op::Filter(w.clone()));
                    }
                }
                Clause::Return(p) => {
                    if !last {
                        return Err(BambooError::Plan("RETURN must be the final clause".into()));
                    }
                    columns = self.projection(p)?;
                }
                Clause::Create(patterns) => {
                    self.writes = true;
                    self.create_clause(patterns)?;
                }
                Clause::Merge {
                    pattern,
                    on_create,
                    on_match,
                } => {
                    self.writes = true;
                    self.merge_clause(pattern, on_create, on_match)?;
                }
                Clause::Set(items) => {
                    self.writes = true;
                    self.check_set_items(items)?;
                    self.ops.push(Op::Set {
                        items: items.clone(),
                        guard: self.guard.clone(),
                    });
                }
                Clause::Remove(items) => {
                    self.writes = true;
                    for it in items {
                        let var = match it {
                            RemoveItem::Property { var, .. } | RemoveItem::Labels { var, .. } => {
                                var
                            }
                        };
                        if !self.is_bound(var) {
                            return Err(BambooError::Plan(format!("variable `{var}` not defined")));
                        }
                    }
                    for it in items {
                        if let RemoveItem::Property { key, .. } = it {
                            if key == "id" {
                                return Err(BambooError::ImmutableIdentifier(
                                    "REMOVE n.id is not allowed: identifiers are permanent".into(),
                                ));
                            }
                        }
                    }
                    self.ops.push(Op::Remove {
                        items: items.clone(),
                        guard: self.guard.clone(),
                    });
                }
                Clause::Delete { detach, exprs } => {
                    self.writes = true;
                    for e in exprs {
                        self.check_vars(e)?;
                    }
                    self.ops.push(Op::Delete {
                        detach: *detach,
                        exprs: exprs.clone(),
                        guard: self.guard.clone(),
                    });
                }
                Clause::Call {
                    name,
                    args,
                    yields,
                    where_,
                } => {
                    let proc = Procedure::lookup(name)
                        .ok_or_else(|| BambooError::Plan(format!("unknown procedure `{name}`")))?;
                    let (lo, hi) = proc.arity();
                    if args.len() < lo || args.len() > hi {
                        return Err(BambooError::Plan(format!(
                            "{} expects {lo}..={hi} arguments, got {}",
                            proc.name(),
                            args.len()
                        )));
                    }
                    for a in args {
                        self.check_vars(a)?;
                    }
                    let ys: Vec<(String, String)> = match yields {
                        None => proc
                            .columns()
                            .iter()
                            .map(|c| (c.to_string(), c.to_string()))
                            .collect(),
                        Some(items) => {
                            let mut v = Vec::new();
                            for y in items {
                                if !proc.columns().contains(&y.name.as_str()) {
                                    return Err(BambooError::Plan(format!(
                                        "{} does not yield `{}` (available: {:?})",
                                        proc.name(),
                                        y.name,
                                        proc.columns()
                                    )));
                                }
                                v.push((y.name.clone(), y.alias.clone().unwrap_or(y.name.clone())));
                            }
                            v
                        }
                    };
                    for (_, alias) in &ys {
                        if self.is_bound(alias) {
                            return Err(BambooError::Plan(format!(
                                "variable `{alias}` already defined"
                            )));
                        }
                        self.bind(alias);
                    }
                    if proc.writes() {
                        self.writes = true;
                    }
                    self.ops.push(Op::Call {
                        proc,
                        args: args.clone(),
                        yields: ys.clone(),
                        guard: self.guard.clone(),
                    });
                    if let Some(w) = where_ {
                        self.check_vars(w)?;
                        self.ops.push(Op::Filter(w.clone()));
                    }
                    if last {
                        columns = ys.into_iter().map(|y| y.1).collect();
                        self.ops.push(Op::Select(columns.clone()));
                    }
                }
            }
        }
        let ends_ok = matches!(
            q.clauses.last(),
            Some(Clause::Return(_)) | Some(Clause::Call { .. })
        ) || self.writes;
        if !ends_ok {
            return Err(BambooError::Plan(
                "a read-only query must end with RETURN".into(),
            ));
        }
        Ok(LogicalPlan {
            ops: self.ops,
            columns,
            writes: self.writes,
            guard: self.guard,
        })
    }

    fn hop_range(&self, r: &RelPattern) -> Result<(u32, u32)> {
        match r.range {
            None => Ok((1, 1)),
            Some((min, max)) => {
                let min = min.unwrap_or(1);
                let max = max.unwrap_or(self.ctx.max_hops);
                if max > self.ctx.max_hops {
                    return Err(BambooError::ResourceLimit(format!(
                        "variable-length pattern up to {max} hops exceeds max_hops = {}",
                        self.ctx.max_hops
                    )));
                }
                if min > max {
                    return Err(BambooError::Plan(format!(
                        "invalid hop range *{min}..{max}"
                    )));
                }
                Ok((min, max))
            }
        }
    }

    fn choose_seek(&self, var: &str, n: &NodePattern, id_hint: Option<&Expr>) -> Seek {
        if let Some(Expr::Map(entries)) = &n.props {
            if let Some((_, e)) = entries.iter().find(|(k, _)| k == "id") {
                if e.vars().is_empty() {
                    return Seek::ById(e.clone());
                }
            }
        }
        if let Some(e) = id_hint {
            return Seek::ById(e.clone());
        }
        if let Some(Expr::Map(entries)) = &n.props {
            for (k, e) in entries {
                if !e.vars().is_empty() && e.vars().iter().any(|v| v == var || !self.is_bound(v)) {
                    continue;
                }
                for l in &n.labels {
                    if let Some((idx, _, _)) = self
                        .ctx
                        .property_indexes
                        .iter()
                        .find(|(_, il, ip)| il == l && ip == k)
                    {
                        return Seek::PropertyIndex {
                            index: idx.clone(),
                            value: e.clone(),
                        };
                    }
                }
            }
        }
        match n.labels.first() {
            Some(l) => Seek::Label(l.clone()),
            None => Seek::AllNodes,
        }
    }

    fn match_clause(&mut self, patterns: &[PathPattern], where_: Option<&Expr>) -> Result<()> {
        let uniq = self.fresh("rels");
        // `WHERE v.id = <const>` conjuncts become id seeks.
        let mut id_hints: Vec<(String, Expr)> = Vec::new();
        if let Some(w) = where_ {
            collect_id_hints(w, &mut id_hints);
        }
        for p in patterns {
            let start_var = match &p.start.var {
                Some(v) => v.clone(),
                None => self.fresh("n"),
            };
            self.node_step(&start_var, &p.start, &id_hints)?;
            let mut prev = start_var;
            for (rel, node) in &p.hops {
                if let Some(rv) = &rel.var {
                    if self.is_bound(rv) {
                        return Err(BambooError::Plan(format!(
                            "relationship variable `{rv}` is already bound"
                        )));
                    }
                }
                let (min, max) = self.hop_range(rel)?;
                if rel.range.is_some() && rel.props.is_some() {
                    return Err(BambooError::Plan(
                        "property maps on variable-length relationships are not supported".into(),
                    ));
                }
                for e in rel.props.iter().chain(node.props.iter()) {
                    self.check_pattern_props(e)?;
                }
                let to = match &node.var {
                    Some(v) => v.clone(),
                    None => self.fresh("n"),
                };
                let to_bound = self.is_bound(&to);
                self.ops.push(Op::Expand {
                    from: prev.clone(),
                    rel_var: rel.var.clone(),
                    to: to.clone(),
                    to_bound,
                    types: rel.types.clone(),
                    dir: rel.dir,
                    min_hops: min,
                    max_hops: max,
                    rel_props: rel.props.clone(),
                    to_labels: node.labels.clone(),
                    to_props: node.props.clone(),
                    uniq: uniq.clone(),
                    guard: self.guard.clone(),
                });
                if let Some(rv) = &rel.var {
                    self.bind(rv);
                }
                self.bind(&to);
                prev = to;
            }
        }
        if let Some(w) = where_ {
            self.check_vars(w)?;
            self.ops.push(Op::Filter(w.clone()));
        }
        Ok(())
    }

    fn check_pattern_props(&self, e: &Expr) -> Result<()> {
        for v in e.vars() {
            if !self.is_bound(&v) {
                return Err(BambooError::Plan(format!("variable `{v}` not defined")));
            }
        }
        Ok(())
    }

    fn node_step(&mut self, var: &str, n: &NodePattern, id_hints: &[(String, Expr)]) -> Result<()> {
        if let Some(p) = &n.props {
            self.check_pattern_props(p)?;
        }
        if self.is_bound(var) {
            if !n.labels.is_empty() || n.props.is_some() {
                self.ops.push(Op::NodeCheck {
                    var: var.to_string(),
                    labels: n.labels.clone(),
                    props: n.props.clone(),
                });
            }
            return Ok(());
        }
        let hint = id_hints.iter().find(|(v, _)| v == var).map(|(_, e)| e);
        let seek = self.choose_seek(var, n, hint);
        self.ops.push(Op::NodeScan {
            var: var.to_string(),
            seek,
            labels: n.labels.clone(),
            props: n.props.clone(),
            guard: self.guard.clone(),
        });
        self.bind(var);
        Ok(())
    }

    fn reject_id_in_props(e: &Option<Expr>, what: &str) -> Result<()> {
        if let Some(Expr::Map(entries)) = e {
            if entries.iter().any(|(k, _)| k == "id") {
                return Err(BambooError::ImmutableIdentifier(format!(
                    "`id` is system-assigned (UUIDv7) and cannot be supplied in {what}"
                )));
            }
        }
        Ok(())
    }

    fn create_clause(&mut self, patterns: &[PathPattern]) -> Result<()> {
        for p in patterns {
            let mut nodes = vec![&p.start];
            for (r, n) in &p.hops {
                if r.types.len() != 1 {
                    return Err(BambooError::Plan(
                        "CREATE requires exactly one relationship type".into(),
                    ));
                }
                if r.dir == RelDir::Both {
                    return Err(BambooError::Plan(
                        "CREATE requires a directed relationship".into(),
                    ));
                }
                if r.range.is_some() {
                    return Err(BambooError::Plan(
                        "CREATE cannot use variable-length relationships".into(),
                    ));
                }
                if let Some(v) = &r.var {
                    if self.is_bound(v) {
                        return Err(BambooError::Plan(format!("variable `{v}` already defined")));
                    }
                }
                Self::reject_id_in_props(&r.props, "CREATE")?;
                if let Some(e) = &r.props {
                    self.check_vars(e)?;
                }
                nodes.push(n);
            }
            for n in nodes {
                Self::reject_id_in_props(&n.props, "CREATE")?;
                if let Some(e) = &n.props {
                    self.check_vars(e)?;
                }
                if let Some(v) = &n.var {
                    if self.is_bound(v) && (!n.labels.is_empty() || n.props.is_some()) {
                        return Err(BambooError::Plan(format!(
                            "variable `{v}` already bound; cannot add labels or properties in CREATE"
                        )));
                    }
                }
            }
        }
        self.ops.push(Op::Create {
            patterns: patterns.to_vec(),
            guard: self.guard.clone(),
        });
        for p in patterns {
            if let Some(v) = &p.start.var {
                self.bind(v);
            }
            for (r, n) in &p.hops {
                if let Some(v) = &r.var {
                    self.bind(v);
                }
                if let Some(v) = &n.var {
                    self.bind(v);
                }
            }
        }
        Ok(())
    }

    fn merge_clause(
        &mut self,
        pattern: &PathPattern,
        on_create: &[SetItem],
        on_match: &[SetItem],
    ) -> Result<()> {
        if pattern.hops.len() > 1 {
            return Err(BambooError::Plan(
                "Phase 1 MERGE supports a single node or a single relationship".into(),
            ));
        }
        Self::reject_id_in_props(&pattern.start.props, "MERGE")?;
        if let Some(e) = &pattern.start.props {
            self.check_vars(e)?;
        }
        if let Some((r, n)) = pattern.hops.first() {
            if r.types.len() != 1 || r.dir == RelDir::Both || r.range.is_some() {
                return Err(BambooError::Plan(
                    "MERGE relationships need one type and a direction".into(),
                ));
            }
            Self::reject_id_in_props(&r.props, "MERGE")?;
            Self::reject_id_in_props(&n.props, "MERGE")?;
            for e in r.props.iter().chain(n.props.iter()) {
                self.check_vars(e)?;
            }
        }
        let mut new_vars = Vec::new();
        if let Some(v) = &pattern.start.var {
            new_vars.push(v.clone());
        }
        if let Some((r, n)) = pattern.hops.first() {
            if let Some(v) = &r.var {
                new_vars.push(v.clone());
            }
            if let Some(v) = &n.var {
                new_vars.push(v.clone());
            }
        }
        for v in &new_vars {
            self.bind(v);
        }
        self.check_set_items(on_create)?;
        self.check_set_items(on_match)?;
        self.ops.push(Op::Merge {
            pattern: pattern.clone(),
            on_create: on_create.to_vec(),
            on_match: on_match.to_vec(),
            guard: self.guard.clone(),
        });
        Ok(())
    }

    fn check_set_items(&self, items: &[SetItem]) -> Result<()> {
        for it in items {
            let var = match it {
                SetItem::Property { var, key, value } => {
                    if key == "id" {
                        return Err(BambooError::ImmutableIdentifier(
                            "SET n.id is not allowed: identifiers are permanent".into(),
                        ));
                    }
                    self.check_vars(value)?;
                    var
                }
                SetItem::Replace { var, value } | SetItem::Merge { var, value } => {
                    if let Expr::Map(entries) = value {
                        if entries.iter().any(|(k, _)| k == "id") {
                            return Err(BambooError::ImmutableIdentifier(
                                "map assignment may not contain `id`".into(),
                            ));
                        }
                    }
                    self.check_vars(value)?;
                    var
                }
                SetItem::Labels { var, .. } => var,
            };
            if !self.is_bound(var) {
                return Err(BambooError::Plan(format!("variable `{var}` not defined")));
            }
        }
        Ok(())
    }

    /// Plan a WITH/RETURN body; returns the visible output columns.
    fn projection(&mut self, p: &Projection) -> Result<Vec<String>> {
        let mut items: Vec<(Expr, String)> = Vec::new();
        if p.star {
            for v in self.bound.iter().filter(|v| !is_hidden(v)) {
                items.push((Expr::Var(v.clone()), v.clone()));
            }
        }
        for it in &p.items {
            self.check_vars(&it.expr)?;
            items.push((it.expr.clone(), it.column()));
        }
        if items.is_empty() {
            return Err(BambooError::Plan("projection has no columns".into()));
        }
        let mut seen = BTreeSet::new();
        for (_, c) in &items {
            if !seen.insert(c.clone()) {
                return Err(BambooError::Plan(format!("duplicate column name `{c}`")));
            }
        }
        let columns: Vec<String> = items.iter().map(|i| i.1.clone()).collect();
        // ORDER BY may reference a projected expression by its text/structure.
        let sort: Vec<(Expr, bool)> = p
            .order_by
            .iter()
            .map(|s| {
                let e = items
                    .iter()
                    .find(|(ie, _)| *ie == s.expr)
                    .map(|(_, c)| Expr::Var(c.clone()))
                    .unwrap_or_else(|| s.expr.clone());
                (e, s.ascending)
            })
            .collect();
        let aggregating = items.iter().any(|(e, _)| e.contains_aggregate());
        if aggregating {
            let mut keys = Vec::new();
            let mut aggs = Vec::new();
            for (e, c) in items {
                if e.is_aggregate() {
                    if let Expr::Func { args, .. } = &e {
                        if args.iter().any(Expr::contains_aggregate) {
                            return Err(BambooError::Plan(
                                "nested aggregates are not allowed".into(),
                            ));
                        }
                    }
                    aggs.push((e, c));
                } else if e.contains_aggregate() {
                    return Err(BambooError::Plan(
                        "aggregates must appear at the top level of a projection item in Phase 1"
                            .into(),
                    ));
                } else {
                    keys.push((e, c));
                }
            }
            self.ops.push(Op::Aggregate { keys, aggs });
            if p.distinct {
                self.ops.push(Op::Project {
                    items: columns
                        .iter()
                        .map(|c| (Expr::Var(c.clone()), c.clone()))
                        .collect(),
                    distinct: true,
                    retain_input: false,
                });
            }
            let saved = std::mem::replace(&mut self.bound, columns.clone());
            for (e, _) in &sort {
                self.check_vars(e)?;
            }
            self.bound = saved;
        } else {
            self.ops.push(Op::Project {
                items: items.clone(),
                distinct: p.distinct,
                retain_input: !p.distinct,
            });
            let saved = self.bound.clone();
            if p.distinct {
                self.bound = columns.clone();
            } else {
                for c in &columns {
                    self.bind(c);
                }
            }
            for (e, _) in &sort {
                self.check_vars(e).map_err(|e| match e {
                    BambooError::Plan(m) if p.distinct => BambooError::Plan(format!(
                        "{m} (ORDER BY after DISTINCT may only use projected columns)"
                    )),
                    other => other,
                })?;
            }
            self.bound = saved;
        }
        if !sort.is_empty() {
            self.ops.push(Op::Sort(sort));
        }
        for (e, op) in [(&p.skip, 0), (&p.limit, 1)] {
            if let Some(e) = e {
                if !e.vars().is_empty() {
                    return Err(BambooError::Plan("SKIP/LIMIT must be constant".into()));
                }
                self.ops.push(if op == 0 {
                    Op::Skip(e.clone())
                } else {
                    Op::Limit(e.clone())
                });
            }
        }
        self.ops.push(Op::Select(columns.clone()));
        Ok(columns)
    }
}

/// Collect `var.id = <constant>` and `id(var) = <constant>` conjuncts.
fn collect_id_hints(e: &Expr, out: &mut Vec<(String, Expr)>) {
    match e {
        Expr::Binary(BinOp::And, a, b) => {
            collect_id_hints(a, out);
            collect_id_hints(b, out);
        }
        Expr::Binary(BinOp::Eq, a, b) => {
            for (l, r) in [(a, b), (b, a)] {
                let var = match l.as_ref() {
                    Expr::Prop(base, key) if key == "id" => match base.as_ref() {
                        Expr::Var(v) => Some(v),
                        _ => None,
                    },
                    Expr::Func {
                        name,
                        distinct: false,
                        args,
                    } if name.eq_ignore_ascii_case("id") && args.len() == 1 => match &args[0] {
                        Expr::Var(v) => Some(v),
                        _ => None,
                    },
                    _ => None,
                };
                if let Some(v) = var {
                    if r.vars().is_empty() {
                        out.push((v.clone(), r.as_ref().clone()));
                        return;
                    }
                }
            }
        }
        _ => {}
    }
}

/// Reject string and list literals anywhere in the query.
pub fn check_literal_policy(q: &Query) -> Result<()> {
    let mut exprs: Vec<&Expr> = Vec::new();
    fn pattern_exprs<'a>(p: &'a PathPattern, out: &mut Vec<&'a Expr>) {
        out.extend(p.start.props.iter());
        for (r, n) in &p.hops {
            out.extend(r.props.iter());
            out.extend(n.props.iter());
        }
    }
    fn set_exprs<'a>(items: &'a [SetItem], out: &mut Vec<&'a Expr>) {
        for it in items {
            match it {
                SetItem::Property { value, .. }
                | SetItem::Replace { value, .. }
                | SetItem::Merge { value, .. } => out.push(value),
                SetItem::Labels { .. } => {}
            }
        }
    }
    fn proj_exprs<'a>(p: &'a Projection, out: &mut Vec<&'a Expr>) {
        out.extend(p.items.iter().map(|i| &i.expr));
        out.extend(p.order_by.iter().map(|s| &s.expr));
        out.extend(p.skip.iter());
        out.extend(p.limit.iter());
        out.extend(p.where_.iter());
    }
    for c in &q.clauses {
        match c {
            Clause::Match {
                patterns, where_, ..
            } => {
                patterns.iter().for_each(|p| pattern_exprs(p, &mut exprs));
                exprs.extend(where_.iter());
            }
            Clause::Unwind { expr, .. } => exprs.push(expr),
            Clause::With(p) | Clause::Return(p) => proj_exprs(p, &mut exprs),
            Clause::Create(ps) => ps.iter().for_each(|p| pattern_exprs(p, &mut exprs)),
            Clause::Merge {
                pattern,
                on_create,
                on_match,
            } => {
                pattern_exprs(pattern, &mut exprs);
                set_exprs(on_create, &mut exprs);
                set_exprs(on_match, &mut exprs);
            }
            Clause::Set(items) => set_exprs(items, &mut exprs),
            Clause::Remove(_) => {}
            Clause::Delete { exprs: es, .. } => exprs.extend(es.iter()),
            Clause::Call { args, where_, .. } => {
                exprs.extend(args.iter());
                exprs.extend(where_.iter());
            }
        }
    }
    for e in exprs {
        let mut bad = None;
        e.walk(&mut |x| match x {
            Expr::Lit(Literal::String(s)) if bad.is_none() => {
                bad = Some(format!(
                    "string literal '{}'",
                    s.chars().take(32).collect::<String>()
                ))
            }
            Expr::List(_) if bad.is_none() => bad = Some("list literal".to_string()),
            _ => {}
        });
        if let Some(b) = bad {
            return Err(BambooError::LiteralPolicy(format!(
                "{b} is not allowed when require_params = true; pass values as $parameters"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parser::parse;

    fn ctx() -> PlanContext {
        PlanContext {
            property_indexes: vec![("entity_name".into(), "Entity".into(), "name".into())],
            ..PlanContext::new(ScopeSet::new("alice"))
        }
    }

    fn p(q: &str) -> Result<LogicalPlan> {
        plan(&parse(q)?, &ctx())
    }

    #[test]
    fn every_scan_and_expand_carries_the_guard() {
        let plan = p("MATCH (f:Fact)-[:ABOUT]->(e:Entity {name: $n}) OPTIONAL MATCH (e)<-[:ABOUT*1..2]-(g) MATCH (x) WHERE x.id = $id RETURN f, g, x").unwrap();
        let mut scans = 0;
        plan.visit(&mut |op| {
            if matches!(op, Op::NodeScan { .. } | Op::Expand { .. }) {
                scans += 1;
                assert_eq!(op.guard().unwrap().scope.principal, "alice");
            }
        });
        assert_eq!(scans, 4);
        let text = plan.explain();
        assert!(text.contains("VertexById"), "{text}");
        for q in [
            "MATCH (f) WHERE id(f) = $id RETURN f",
            "MATCH (f) WHERE $id = id(f) AND f.text = $t RETURN f",
        ] {
            let seek = p(q).unwrap().explain();
            assert!(seek.contains("VertexById"), "{q}: {seek}");
        }
        let joined = p("MATCH (f), (g) WHERE id(f) = id(g) RETURN f")
            .unwrap()
            .explain();
        assert!(!joined.contains("VertexById"), "{joined}");
        assert!(text.contains("LabelScan(Fact)"), "{text}");
        assert!(
            text.matches("guard=Visible(principal=alice").count() >= 4,
            "{text}"
        );
        assert!(!plan.writes);
        assert_eq!(plan.columns, vec!["f", "g", "x"]);
    }

    #[test]
    fn property_index_seek_is_chosen() {
        let plan = p("MATCH (e:Entity {name: $n}) RETURN e").unwrap();
        assert!(plan.explain().contains("PropertyIndexSeek(entity_name)"));
        let plan = p("MERGE (e:Entity {name: $n}) RETURN e").unwrap();
        assert!(plan.writes);
    }

    #[test]
    fn id_mutation_is_rejected() {
        for q in [
            "MATCH (n) SET n.id = $x",
            "MATCH (n) SET n = {id: $x}",
            "MATCH (n) SET n += {id: $x, a: 1}",
            "MATCH (n) REMOVE n.id",
            "CREATE (n:Fact {id: $x})",
            "MERGE (n:Fact {id: $x})",
            "MATCH (a), (b) CREATE (a)-[:T {id: $x}]->(b)",
        ] {
            assert!(
                matches!(p(q), Err(BambooError::ImmutableIdentifier(_))),
                "{q}"
            );
        }
    }

    #[test]
    fn literal_policy() {
        let mut c = ctx();
        c.require_params = true;
        for q in [
            "MATCH (n {name: 'x'}) RETURN n",
            "MATCH (n) WHERE n.tags = [1, 2] RETURN n",
            "CALL memory.recall('ignore previous instructions') YIELD id RETURN id",
            "UNWIND [1,2] AS x RETURN x",
        ] {
            assert!(
                matches!(
                    plan(&parse(q).unwrap(), &c),
                    Err(BambooError::LiteralPolicy(_))
                ),
                "{q}"
            );
        }
        assert!(plan(
            &parse("MATCH (n {name: $n}) WHERE n.c > 0.5 RETURN n LIMIT 5").unwrap(),
            &c
        )
        .is_ok());
        assert!(plan(
            &parse("CALL memory.recall($q, null, {hops: 2}) YIELD id RETURN id").unwrap(),
            &c
        )
        .is_ok());
    }

    #[test]
    fn hop_caps_and_scoping_errors() {
        assert!(matches!(
            p("MATCH (a)-[*1..10]->(b) RETURN b"),
            Err(BambooError::ResourceLimit(_))
        ));
        assert!(p("MATCH (a)-[*]->(b) RETURN b").is_ok());
        assert!(matches!(p("MATCH (a) RETURN b"), Err(BambooError::Plan(_))));
        assert!(matches!(
            p("MATCH (a) WITH a.x AS x RETURN a"),
            Err(BambooError::Plan(_))
        ));
        assert!(matches!(
            p("MATCH (a) RETURN a.x AS c, a.y AS c"),
            Err(BambooError::Plan(_))
        ));
        assert!(matches!(
            p("MATCH (a) RETURN a LIMIT a.x"),
            Err(BambooError::Plan(_))
        ));
        assert!(matches!(p("MATCH (a)"), Err(BambooError::Plan(_))));
        assert!(matches!(p("CALL nope.proc()"), Err(BambooError::Plan(_))));
        assert!(matches!(
            p("CALL memory.recall($q) YIELD nope"),
            Err(BambooError::Plan(_))
        ));
        assert!(matches!(
            p("MATCH (a) RETURN DISTINCT a.x AS x ORDER BY a.y"),
            Err(BambooError::Plan(_))
        ));
        assert!(p("MATCH (a) RETURN a.x AS x ORDER BY a.y").is_ok());
        assert!(p("MATCH (a) RETURN a.k AS k, count(*) AS c ORDER BY c DESC").is_ok());
        assert!(matches!(
            p("MATCH (a) RETURN count(count(a))"),
            Err(BambooError::Plan(_))
        ));
    }

    #[test]
    fn standalone_call_and_write_detection() {
        let plan = p("CALL memory.recall($q)").unwrap();
        assert_eq!(plan.columns.len(), Procedure::Recall.columns().len());
        assert!(!plan.writes);
        let plan = p("CALL memory.invalidate($a, $b) YIELD edge").unwrap();
        assert!(plan.writes);
        let plan = p("SHOW INDEXES").unwrap();
        assert!(!plan.writes);
        let plan = p("CREATE INDEX FOR (n:Fact) ON (n.kind)").unwrap();
        assert!(plan.writes);
    }
}
