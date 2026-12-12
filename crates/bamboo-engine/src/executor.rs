// SPDX-License-Identifier: Elastic-2.0
//! Cypher executor: runs a [`LogicalPlan`] as a pipeline of operators over
//! materialised rows.
//!
//! Reads go through a [`Budgeted`] view (enforcing `max_scanned_keys`); writes
//! go through the statement's [`GraphTx`], so the whole statement commits as
//! one batch. Every scan/expand/procedure enforces its plan [`Guard`].

use crate::graph::{
    all_vertex_ids, edge_property, get_edge, get_vertex, hops, label_scan, pi_seek,
    set_edge_property, set_vertex_property, vertex_openable, vertex_property, vertex_visible,
    Direction, EmbeddingChange, GraphTx, NewEdge, NewVertex, EMBEDDING_PROPERTY,
};
use crate::kv::{Budgeted, KvRead, ScanBudget};
use crate::procedures::invalidate;
use crate::recall::{keyword, recall, vector, RecallOptions, VectorQuery};
use crate::value::{cypher_cmp, cypher_eq, order_cmp, RtValue};
use bamboo_core::config::QueryLimits;
use bamboo_core::error::{BambooError, Result};
use bamboo_core::keys::validate_token;
use bamboo_core::model::{
    format_micros, Micros, TemporalFilter, Value, VertexRecord, Visibility, RESTRICTED_PROPERTY,
};
use bamboo_core::{ObjectId, ScopeSet};
use bamboo_cypher::ast::{
    BinOp, Expr, Literal, NodePattern, PathPattern, RelDir, RemoveItem, SetItem, UnOp,
};
use bamboo_cypher::planner::{Guard, LogicalPlan, Op, Procedure, Seek};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

/// A row: variable name → value.
pub type Row = HashMap<String, RtValue>;

/// Storage the executor runs against.
pub enum Store<'a> {
    Read(&'a dyn KvRead),
    Write(&'a mut GraphTx),
}

/// Per-statement environment.
#[derive(Clone, Debug)]
pub struct ExecEnv {
    pub params: BTreeMap<String, Value>,
    pub limits: QueryLimits,
    pub dims: usize,
    pub now: Micros,
    /// Embeds `memory.recall` query text when no vector is passed.
    pub embedder: Option<std::sync::Arc<dyn crate::embed::Embedder>>,
    /// Which stored vectors may be compared, and the tag new vectors get.
    pub vector_model: crate::embed::VectorModel,
    /// Suggested memories (`memory.suggest` and friends).
    pub suggestions: bamboo_core::config::SuggestionsConfig,
    /// The partition's `VI/` index, if it has one.
    pub ivf: Option<Arc<crate::ivf::IvfState>>,
    pub vector_index: bamboo_core::config::VectorIndexConfig,
    /// Merging near-duplicates (`memory.consolidate`).
    pub consolidation: bamboo_core::config::ConsolidationConfig,
    /// Tag written vectors with `vector_model` (they came from the server's
    /// embedder); otherwise they are stored untagged.
    pub server_vectors: bool,
    /// New objects without a visibility are `company` when the writer may
    /// publish there (`[engine] organisation_mode`).
    pub organisation_mode: bool,
    /// The partition the statement runs in.
    pub partition: String,
}

impl ExecEnv {
    /// How vector searches should use the `VI/` index, if at all.
    pub fn ivf_search(&self) -> Option<crate::ivf::IvfSearch> {
        crate::ivf::IvfSearch::choose(
            self.ivf.as_deref(),
            &self.vector_index,
            self.dims,
            self.vector_model.tag,
        )
    }
}

/// Executor output.
#[derive(Clone, Debug)]
pub struct ExecOutput {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<RtValue>>,
    /// Restricted memories the statement read (by id), for the read log.
    pub restricted: Vec<ObjectId>,
}

/// What a write needs to be allowed on a vertex.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Need {
    /// Change its content ([`ScopeSet::can_edit`]).
    Edit,
    /// Delete it ([`ScopeSet::can_manage`]).
    Manage,
}

pub struct Executor<'a> {
    store: Store<'a>,
    env: &'a ExecEnv,
    budget: ScanBudget,
    /// Restricted memories read so far.
    restricted: BTreeSet<ObjectId>,
    /// Audit action for the statement, when a procedure names one.
    audit_action: Option<&'static str>,
}

type BoxFut<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;

fn plan_err(m: impl Into<String>) -> BambooError {
    BambooError::Plan(m.into())
}

fn type_err(m: impl Into<String>) -> BambooError {
    BambooError::Type(m.into())
}

fn restricted_err() -> BambooError {
    BambooError::InvalidArgument(format!(
        "`{RESTRICTED_PROPERTY}` is reserved: use CALL memory.restrict(id, true|false)"
    ))
}

impl<'a> Executor<'a> {
    pub fn new(mut store: Store<'a>, env: &'a ExecEnv) -> Self {
        if let Store::Write(tx) = &mut store {
            tx.vector_tag = if env.server_vectors {
                env.vector_model.tag
            } else {
                0
            };
        }
        Executor {
            store,
            env,
            budget: ScanBudget::new(env.limits.max_scanned_keys),
            restricted: BTreeSet::new(),
            audit_action: None,
        }
    }

    pub fn keys_scanned(&self) -> u64 {
        self.budget.used()
    }

    /// The audit action a procedure of the statement asked for (`share`,
    /// `unshare`, `restrict`, `unrestrict`), if any.
    pub fn audit_action(&self) -> Option<&'static str> {
        self.audit_action
    }

    fn saw(&mut self, v: &VertexRecord) {
        if v.is_restricted() {
            self.restricted.insert(v.id);
        }
    }

    fn raw(&self) -> &dyn KvRead {
        match &self.store {
            Store::Read(k) => *k,
            Store::Write(tx) => &**tx,
        }
    }

    fn kv(&self) -> Budgeted<'_> {
        Budgeted {
            inner: self.raw(),
            budget: &self.budget,
        }
    }

    fn tx(&mut self) -> Result<&mut GraphTx> {
        match &mut self.store {
            Store::Write(tx) => Ok(tx),
            Store::Read(_) => Err(BambooError::Internal(
                "write operator executed in a read-only context".into(),
            )),
        }
    }

    /// Run a whole plan.
    pub async fn execute(&mut self, plan: &LogicalPlan) -> Result<ExecOutput> {
        let rows = self.run_ops(&plan.ops, vec![Row::new()]).await?;
        let out = rows
            .into_iter()
            .map(|r| {
                plan.columns
                    .iter()
                    .map(|c| r.get(c).cloned().unwrap_or(RtValue::Null))
                    .collect()
            })
            .collect();
        Ok(ExecOutput {
            columns: plan.columns.clone(),
            rows: out,
            restricted: self.restricted.iter().copied().collect(),
        })
    }

    fn run_ops<'s>(&'s mut self, ops: &'s [Op], mut rows: Vec<Row>) -> BoxFut<'s, Vec<Row>> {
        Box::pin(async move {
            for op in ops {
                rows = self.run_op(op, rows).await?;
                if rows.len() > self.env.limits.max_rows {
                    return Err(BambooError::ResourceLimit(format!(
                        "intermediate result exceeds max_rows = {}",
                        self.env.limits.max_rows
                    )));
                }
            }
            Ok(rows)
        })
    }

    async fn run_op(&mut self, op: &Op, rows: Vec<Row>) -> Result<Vec<Row>> {
        match op {
            Op::NodeScan {
                var,
                seek,
                labels,
                props,
                guard,
            } => {
                self.node_scan(rows, var, seek, labels, props.as_ref(), guard)
                    .await
            }
            Op::NodeCheck { var, labels, props } => {
                let mut out = Vec::new();
                for r in rows {
                    match r.get(var) {
                        Some(RtValue::Node(v)) => {
                            if self.node_matches(v, labels, props.as_ref(), &r)? {
                                out.push(r);
                            }
                        }
                        Some(RtValue::Null) => {}
                        Some(other) => {
                            return Err(type_err(format!(
                                "`{var}` is a {}, not a node",
                                other.type_name()
                            )))
                        }
                        None => return Err(plan_err(format!("variable `{var}` not bound"))),
                    }
                }
                Ok(out)
            }
            Op::Expand { .. } => self.expand(rows, op).await,
            Op::Filter(e) => {
                let mut out = Vec::new();
                for r in rows {
                    if matches!(self.eval(e, &r)?, RtValue::Bool(true)) {
                        out.push(r);
                    }
                }
                Ok(out)
            }
            Op::Optional { ops, introduced } => {
                let mut out = Vec::new();
                for r in rows {
                    let res = self.run_ops(ops, vec![r.clone()]).await?;
                    if res.is_empty() {
                        let mut r = r;
                        for v in introduced {
                            r.insert(v.clone(), RtValue::Null);
                        }
                        out.push(r);
                    } else {
                        out.extend(res);
                    }
                }
                Ok(out)
            }
            Op::Unwind { expr, alias } => {
                let mut out = Vec::new();
                for r in rows {
                    match self.eval(expr, &r)? {
                        RtValue::Null => {}
                        RtValue::List(items) => {
                            for it in items {
                                let mut nr = r.clone();
                                nr.insert(alias.clone(), it);
                                out.push(nr);
                            }
                        }
                        other => {
                            let mut nr = r.clone();
                            nr.insert(alias.clone(), other);
                            out.push(nr);
                        }
                    }
                }
                Ok(out)
            }
            Op::Project {
                items,
                distinct,
                retain_input,
            } => {
                let mut out = Vec::with_capacity(rows.len());
                let mut seen = HashSet::new();
                for r in rows {
                    let mut nr = if *retain_input { r.clone() } else { Row::new() };
                    let mut key = String::new();
                    for (e, alias) in items {
                        let v = self.eval(e, &r)?;
                        if *distinct {
                            v.group_key(&mut key);
                            key.push('|');
                        }
                        nr.insert(alias.clone(), v);
                    }
                    if !*distinct || seen.insert(key) {
                        out.push(nr);
                    }
                }
                Ok(out)
            }
            Op::Aggregate { keys, aggs } => self.aggregate(rows, keys, aggs),
            Op::Sort(items) => {
                let mut keyed = Vec::with_capacity(rows.len());
                for r in rows {
                    let ks = items
                        .iter()
                        .map(|(e, _)| self.eval(e, &r))
                        .collect::<Result<Vec<_>>>()?;
                    keyed.push((ks, r));
                }
                keyed.sort_by(|a, b| {
                    for (i, (_, asc)) in items.iter().enumerate() {
                        let c = order_cmp(&a.0[i], &b.0[i]);
                        let c = if *asc { c } else { c.reverse() };
                        if c != std::cmp::Ordering::Equal {
                            return c;
                        }
                    }
                    std::cmp::Ordering::Equal
                });
                Ok(keyed.into_iter().map(|x| x.1).collect())
            }
            Op::Skip(e) => {
                let n = self.const_count(e, "SKIP")?;
                Ok(rows.into_iter().skip(n).collect())
            }
            Op::Limit(e) => {
                let n = self.const_count(e, "LIMIT")?;
                Ok(rows.into_iter().take(n).collect())
            }
            Op::Select(cols) => Ok(rows
                .into_iter()
                .map(|mut r| {
                    cols.iter()
                        .map(|c| (c.clone(), r.remove(c).unwrap_or(RtValue::Null)))
                        .collect()
                })
                .collect()),
            Op::Create { patterns, guard } => self.create(rows, patterns, guard).await,
            Op::Merge {
                pattern,
                on_create,
                on_match,
                guard,
            } => self.merge(rows, pattern, on_create, on_match, guard).await,
            Op::Set { items, guard } => {
                let mut out = Vec::with_capacity(rows.len());
                for r in rows {
                    self.apply_set_items(&r, items, guard).await?;
                    out.push(r);
                }
                self.refresh(out).await
            }
            Op::Remove { items, guard } => {
                let mut out = Vec::with_capacity(rows.len());
                for r in rows {
                    for it in items {
                        match it {
                            RemoveItem::Property { var, key } => {
                                self.set_property(&r, var, key, RtValue::Null, guard)
                                    .await?
                            }
                            RemoveItem::Labels { var, labels } => {
                                self.change_labels(&r, var, labels, false, guard).await?
                            }
                        }
                    }
                    out.push(r);
                }
                self.refresh(out).await
            }
            Op::Delete {
                detach,
                exprs,
                guard,
            } => {
                for r in &rows {
                    for e in exprs {
                        let v = self.eval(e, r)?;
                        self.delete_value(v, *detach, guard).await?;
                    }
                }
                Ok(rows)
            }
            Op::Call {
                proc,
                args,
                yields,
                guard,
            } => self.call(rows, *proc, args, yields, guard).await,
            Op::Admin(_) => Err(BambooError::Internal(
                "admin commands are executed by the engine".into(),
            )),
        }
    }

    fn const_count(&self, e: &Expr, what: &str) -> Result<usize> {
        match self.eval(e, &Row::new())? {
            RtValue::Int(i) if i >= 0 => Ok(usize::try_from(i).unwrap_or(usize::MAX)),
            other => Err(BambooError::InvalidArgument(format!(
                "{what} must be a non-negative integer, got {}",
                other.type_name()
            ))),
        }
    }

    // ----- matching -------------------------------------------------------

    fn props_match(
        &self,
        props: Option<&Expr>,
        row: &Row,
        get: &dyn Fn(&str) -> Value,
    ) -> Result<bool> {
        let Some(p) = props else { return Ok(true) };
        let m = match self.eval(p, row)? {
            RtValue::Map(m) => m,
            RtValue::Null => return Ok(false),
            other => {
                return Err(type_err(format!(
                    "property pattern must be a map, got {}",
                    other.type_name()
                )))
            }
        };
        for (k, want) in m {
            let have = RtValue::from_value(&get(&k));
            if cypher_eq(&have, &want) != Some(true) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn node_matches(
        &self,
        v: &VertexRecord,
        labels: &[String],
        props: Option<&Expr>,
        row: &Row,
    ) -> Result<bool> {
        if !labels.iter().all(|l| v.has_label(l)) {
            return Ok(false);
        }
        self.props_match(props, row, &|k| vertex_property(v, k))
    }

    fn visible(&self, v: &VertexRecord, guard: &Guard) -> bool {
        vertex_visible(v, &guard.scope, guard.temporal, self.env.now)
    }

    async fn seek_ids(&self, seek: &Seek, row: &Row) -> Result<Vec<ObjectId>> {
        let kv = self.kv();
        let cap = self.budget.remaining().saturating_add(1);
        match seek {
            Seek::ById(e) => match self.eval(e, row)? {
                RtValue::Str(s) => Ok(ObjectId::parse(&s).map(|id| vec![id]).unwrap_or_default()),
                RtValue::Null => Ok(Vec::new()),
                RtValue::List(items) => Ok(items
                    .iter()
                    .filter_map(|i| match i {
                        RtValue::Str(s) => ObjectId::parse(s).ok(),
                        _ => None,
                    })
                    .collect()),
                other => Err(type_err(format!(
                    "node id must be a string, got {}",
                    other.type_name()
                ))),
            },
            Seek::PropertyIndex { index, value } => {
                let v = self.eval(value, row)?;
                match v.to_value() {
                    Some(Value::Null) | None => Ok(Vec::new()),
                    Some(v) => pi_seek(&kv, index, &v, cap).await,
                }
            }
            Seek::Label(l) => label_scan(&kv, l, cap).await,
            Seek::AllNodes => all_vertex_ids(&kv, cap).await,
        }
    }

    async fn node_scan(
        &mut self,
        rows: Vec<Row>,
        var: &str,
        seek: &Seek,
        labels: &[String],
        props: Option<&Expr>,
        guard: &Guard,
    ) -> Result<Vec<Row>> {
        let row_independent = match seek {
            Seek::ById(e) | Seek::PropertyIndex { value: e, .. } => e.vars().is_empty(),
            _ => true,
        };
        // Only a node named by id may be a restricted memory.
        let by_id = matches!(seek, Seek::ById(_));
        let mut cached: Option<Vec<Arc<VertexRecord>>> = None;
        let mut out = Vec::new();
        for r in rows {
            let cands = match (&cached, row_independent) {
                (Some(c), true) => c.clone(),
                _ => {
                    let ids = self.seek_ids(seek, &r).await?;
                    let mut vs = Vec::with_capacity(ids.len());
                    let kv = self.kv();
                    for id in ids {
                        if let Some(v) = get_vertex(&kv, &id).await? {
                            // Mandatory visibility guard, independent of WHERE.
                            let ok = if by_id {
                                vertex_openable(&v, &guard.scope, guard.temporal, self.env.now)
                            } else {
                                self.visible(&v, guard)
                            };
                            if ok {
                                vs.push(Arc::new(v));
                            }
                        }
                    }
                    if row_independent {
                        cached = Some(vs.clone());
                    }
                    vs
                }
            };
            for v in cands {
                if self.node_matches(&v, labels, props, &r)? {
                    self.saw(&v);
                    let mut nr = r.clone();
                    nr.insert(var.to_string(), RtValue::Node(v));
                    out.push(nr);
                    if out.len() > self.env.limits.max_rows {
                        return Err(BambooError::ResourceLimit(format!(
                            "result exceeds max_rows = {}",
                            self.env.limits.max_rows
                        )));
                    }
                }
            }
        }
        Ok(out)
    }

    async fn expand(&mut self, rows: Vec<Row>, op: &Op) -> Result<Vec<Row>> {
        let Op::Expand {
            from,
            rel_var,
            to,
            to_bound,
            types,
            dir,
            min_hops,
            max_hops,
            rel_props,
            to_labels,
            to_props,
            uniq,
            guard,
        } = op
        else {
            return Err(BambooError::Internal(
                "expand called with non-expand op".into(),
            ));
        };
        let direction = match dir {
            RelDir::Out => Direction::Out,
            RelDir::In => Direction::In,
            RelDir::Both => Direction::Both,
        };
        let var_length = *min_hops != 1 || *max_hops != 1;
        let mut out = Vec::new();
        for r in rows {
            let start = match r.get(from) {
                Some(RtValue::Node(v)) => v.clone(),
                Some(RtValue::Null) => continue,
                _ => return Err(plan_err(format!("`{from}` is not a bound node"))),
            };
            let used: HashSet<String> = match r.get(uniq) {
                Some(RtValue::List(l)) => l
                    .iter()
                    .filter_map(|x| match x {
                        RtValue::Str(s) => Some(s.clone()),
                        _ => None,
                    })
                    .collect(),
                _ => HashSet::new(),
            };
            let target = if *to_bound {
                match r.get(to) {
                    Some(RtValue::Node(v)) => Some(v.id),
                    _ => continue,
                }
            } else {
                None
            };
            // DFS over (vertex, path-edges).
            let mut stack: Vec<(Arc<VertexRecord>, Vec<Arc<bamboo_core::model::EdgeRecord>>)> =
                vec![(start.clone(), Vec::new())];
            while let Some((node, path)) = stack.pop() {
                let depth = path.len() as u32;
                if depth >= *min_hops && (depth > 0 || *min_hops == 0) {
                    let ok_target = target.is_none_or(|t| t == node.id);
                    if ok_target && self.node_matches(&node, to_labels, to_props.as_ref(), &r)? {
                        let mut nr = r.clone();
                        nr.insert(to.clone(), RtValue::Node(node.clone()));
                        if let Some(rv) = rel_var {
                            let val = if var_length {
                                RtValue::List(path.iter().cloned().map(RtValue::Rel).collect())
                            } else {
                                path.first()
                                    .cloned()
                                    .map(RtValue::Rel)
                                    .unwrap_or(RtValue::Null)
                            };
                            nr.insert(rv.clone(), val);
                        }
                        let mut u: Vec<RtValue> = used.iter().cloned().map(RtValue::Str).collect();
                        u.extend(path.iter().map(|e| RtValue::Str(e.id.as_string())));
                        nr.insert(uniq.clone(), RtValue::List(u));
                        out.push(nr);
                        if out.len() > self.env.limits.max_rows {
                            return Err(BambooError::ResourceLimit(format!(
                                "result exceeds max_rows = {}",
                                self.env.limits.max_rows
                            )));
                        }
                    }
                }
                if depth >= *max_hops {
                    continue;
                }
                let kv = self.kv();
                let adj = hops(
                    &kv,
                    &node.id,
                    direction,
                    types,
                    self.budget.remaining().saturating_add(1),
                )
                .await?;
                for h in adj {
                    // Temporal filter straight from the 17-byte hop header.
                    if !guard
                        .temporal
                        .admits(h.header.valid_from, h.header.valid_to, self.env.now)
                    {
                        continue;
                    }
                    let eid = h.edge.as_string();
                    if used.contains(&eid) || path.iter().any(|e| e.id == h.edge) {
                        continue;
                    }
                    let Some(n) = get_vertex(&kv, &h.neighbor).await? else {
                        continue;
                    };
                    if !self.visible(&n, guard) {
                        continue;
                    }
                    let Some(e) = get_edge(&kv, &h.edge).await? else {
                        continue;
                    };
                    if !self.props_match(rel_props.as_ref(), &r, &|k| edge_property(&e, k))? {
                        continue;
                    }
                    let mut p = path.clone();
                    p.push(Arc::new(e));
                    stack.push((Arc::new(n), p));
                }
            }
        }
        Ok(out)
    }

    // ----- aggregation ----------------------------------------------------

    fn aggregate(
        &self,
        rows: Vec<Row>,
        keys: &[(Expr, String)],
        aggs: &[(Expr, String)],
    ) -> Result<Vec<Row>> {
        let mut groups: Vec<(Vec<RtValue>, Vec<Row>)> = Vec::new();
        let mut index: HashMap<String, usize> = HashMap::new();
        for r in rows {
            let kv = keys
                .iter()
                .map(|(e, _)| self.eval(e, &r))
                .collect::<Result<Vec<_>>>()?;
            let mut k = String::new();
            for v in &kv {
                v.group_key(&mut k);
                k.push('|');
            }
            match index.get(&k) {
                Some(i) => groups[*i].1.push(r),
                None => {
                    index.insert(k, groups.len());
                    groups.push((kv, vec![r]));
                }
            }
        }
        if groups.is_empty() && keys.is_empty() {
            groups.push((Vec::new(), Vec::new()));
        }
        let mut out = Vec::with_capacity(groups.len());
        for (kv, members) in groups {
            let mut nr = Row::new();
            for ((_, name), v) in keys.iter().zip(kv) {
                nr.insert(name.clone(), v);
            }
            for (e, name) in aggs {
                nr.insert(name.clone(), self.agg(e, &members)?);
            }
            out.push(nr);
        }
        Ok(out)
    }

    fn agg(&self, e: &Expr, rows: &[Row]) -> Result<RtValue> {
        if let Expr::CountStar = e {
            return Ok(RtValue::Int(rows.len() as i64));
        }
        let Expr::Func {
            name,
            distinct,
            args,
        } = e
        else {
            return Err(BambooError::Internal("not an aggregate".into()));
        };
        let arg = args
            .first()
            .ok_or_else(|| plan_err(format!("{name}() needs an argument")))?;
        let mut vals = Vec::new();
        let mut seen = HashSet::new();
        for r in rows {
            let v = self.eval(arg, r)?;
            if v.is_null() {
                continue;
            }
            if *distinct {
                let mut k = String::new();
                v.group_key(&mut k);
                if !seen.insert(k) {
                    continue;
                }
            }
            vals.push(v);
        }
        let lname = name.to_ascii_lowercase();
        Ok(match lname.as_str() {
            "count" => RtValue::Int(vals.len() as i64),
            "collect" => RtValue::List(vals),
            "sum" => {
                if vals.iter().all(|v| matches!(v, RtValue::Int(_))) {
                    let mut s: i64 = 0;
                    for v in &vals {
                        if let RtValue::Int(i) = v {
                            s = s.checked_add(*i).ok_or_else(|| {
                                BambooError::InvalidArgument("integer overflow in sum()".into())
                            })?;
                        }
                    }
                    RtValue::Int(s)
                } else {
                    let mut s = 0.0;
                    for v in &vals {
                        s += v.as_f64().ok_or_else(|| type_err("sum() needs numbers"))?;
                    }
                    RtValue::Float(s)
                }
            }
            "avg" => {
                if vals.is_empty() {
                    RtValue::Null
                } else {
                    let mut s = 0.0;
                    for v in &vals {
                        s += v.as_f64().ok_or_else(|| type_err("avg() needs numbers"))?;
                    }
                    RtValue::Float(s / vals.len() as f64)
                }
            }
            "min" => vals.into_iter().min_by(order_cmp).unwrap_or(RtValue::Null),
            "max" => vals.into_iter().max_by(order_cmp).unwrap_or(RtValue::Null),
            other => return Err(plan_err(format!("unknown aggregate {other}"))),
        })
    }

    // ----- writes ---------------------------------------------------------

    fn props_map(&self, e: Option<&Expr>, row: &Row) -> Result<BTreeMap<String, Value>> {
        let Some(e) = e else {
            return Ok(BTreeMap::new());
        };
        match self.eval(e, row)? {
            RtValue::Map(m) => m
                .into_iter()
                .map(|(k, v)| {
                    v.to_value().map(|v| (k.clone(), v)).ok_or_else(|| {
                        type_err(format!("property `{k}` cannot hold a node or relationship"))
                    })
                })
                .collect(),
            RtValue::Null => Ok(BTreeMap::new()),
            other => Err(type_err(format!(
                "properties must be a map, got {}",
                other.type_name()
            ))),
        }
    }

    fn check_owner_and_visibility(guard: &Guard, rec: &VertexRecord) -> Result<()> {
        let s = &guard.scope;
        if rec.owner != s.principal && !s.admin {
            return Err(BambooError::Forbidden(format!(
                "`{}` may not create or reassign objects owned by `{}`",
                s.principal, rec.owner
            )));
        }
        if !s.can_publish(&rec.visibility) {
            return Err(BambooError::Forbidden(format!(
                "`{}` may not publish at visibility `{}`",
                s.principal, rec.visibility
            )));
        }
        Ok(())
    }

    async fn create_node(
        &mut self,
        n: &NodePattern,
        row: &Row,
        guard: &Guard,
    ) -> Result<Arc<VertexRecord>> {
        let props = self.props_map(n.props.as_ref(), row)?;
        if props.contains_key("id") {
            return Err(BambooError::ImmutableIdentifier(
                "`id` is system-assigned (UUIDv7) and cannot be supplied".into(),
            ));
        }
        // A `visibility` property, when given, replaces this default.
        let visibility =
            if self.env.organisation_mode && guard.scope.can_publish(&Visibility::Company) {
                Visibility::Company
            } else {
                Visibility::Private
            };
        if props.contains_key(RESTRICTED_PROPERTY) {
            return Err(restricted_err());
        }
        let nv = NewVertex {
            labels: n.labels.clone(),
            properties: props,
            visibility,
            owner: guard.scope.principal.clone(),
            confidence: 1.0,
            valid_from: None,
            valid_to: None,
        };
        let rec = self.tx()?.create_vertex(nv).await?;
        Self::check_owner_and_visibility(guard, &rec)?;
        Ok(Arc::new(rec))
    }

    fn bound_node(row: &Row, var: &Option<String>) -> Result<Option<Arc<VertexRecord>>> {
        let Some(v) = var else { return Ok(None) };
        match row.get(v) {
            Some(RtValue::Node(n)) => Ok(Some(n.clone())),
            Some(RtValue::Null) => Err(BambooError::InvalidArgument(format!(
                "cannot create a relationship to null `{v}`"
            ))),
            Some(other) => Err(type_err(format!(
                "`{v}` is a {}, not a node",
                other.type_name()
            ))),
            None => Ok(None),
        }
    }

    async fn create(
        &mut self,
        rows: Vec<Row>,
        patterns: &[PathPattern],
        guard: &Guard,
    ) -> Result<Vec<Row>> {
        let mut out = Vec::with_capacity(rows.len());
        for mut r in rows {
            for p in patterns {
                let mut prev = match Self::bound_node(&r, &p.start.var)? {
                    Some(n) => n,
                    None => {
                        let n = self.create_node(&p.start, &r, guard).await?;
                        if let Some(v) = &p.start.var {
                            r.insert(v.clone(), RtValue::Node(n.clone()));
                        }
                        n
                    }
                };
                for (rel, node) in &p.hops {
                    let next = match Self::bound_node(&r, &node.var)? {
                        Some(n) => n,
                        None => {
                            let n = self.create_node(node, &r, guard).await?;
                            if let Some(v) = &node.var {
                                r.insert(v.clone(), RtValue::Node(n.clone()));
                            }
                            n
                        }
                    };
                    let e = self.create_rel(rel, &prev, &next, &r, guard).await?;
                    if let Some(v) = &rel.var {
                        r.insert(v.clone(), RtValue::Rel(Arc::new(e)));
                    }
                    prev = next;
                }
            }
            out.push(r);
        }
        Ok(out)
    }

    async fn create_rel(
        &mut self,
        rel: &bamboo_cypher::ast::RelPattern,
        left: &VertexRecord,
        right: &VertexRecord,
        row: &Row,
        guard: &Guard,
    ) -> Result<bamboo_core::model::EdgeRecord> {
        let props = self.props_map(rel.props.as_ref(), row)?;
        let (src, dst) = match rel.dir {
            RelDir::In => (right.id, left.id),
            _ => (left.id, right.id),
        };
        let rel_type = rel
            .types
            .first()
            .cloned()
            .ok_or_else(|| plan_err("relationship type required"))?;
        self.tx()?
            .create_edge(NewEdge {
                src,
                dst,
                rel_type,
                properties: props,
                owner: guard.scope.principal.clone(),
                valid_from: None,
                valid_to: None,
            })
            .await
    }

    /// Find visible nodes matching labels + props (used by MERGE).
    async fn find_nodes(
        &mut self,
        n: &NodePattern,
        row: &Row,
        guard: &Guard,
    ) -> Result<Vec<Arc<VertexRecord>>> {
        let props = self.props_map(n.props.as_ref(), row)?;
        let tx = self.tx()?;
        let seek = n.labels.iter().find_map(|l| {
            props.iter().find_map(|(k, v)| {
                tx.schema
                    .find_property_index(l, k)
                    .map(|idx| (idx.name.clone(), v.clone()))
            })
        });
        let kv = self.kv();
        let ids = match (&seek, n.labels.first()) {
            (Some((idx, v)), _) => pi_seek(&kv, idx, v, usize::MAX).await?,
            (None, Some(l)) => label_scan(&kv, l, usize::MAX).await?,
            (None, None) => all_vertex_ids(&kv, usize::MAX).await?,
        };
        let mut out = Vec::new();
        for id in ids {
            if let Some(v) = get_vertex(&kv, &id).await? {
                if !self.visible(&v, guard) || !n.labels.iter().all(|l| v.has_label(l)) {
                    continue;
                }
                if props.iter().all(|(k, want)| {
                    cypher_eq(
                        &RtValue::from_value(&vertex_property(&v, k)),
                        &RtValue::from_value(want),
                    ) == Some(true)
                }) {
                    out.push(Arc::new(v));
                }
            }
        }
        Ok(out)
    }

    async fn merge(
        &mut self,
        rows: Vec<Row>,
        pattern: &PathPattern,
        on_create: &[SetItem],
        on_match: &[SetItem],
        guard: &Guard,
    ) -> Result<Vec<Row>> {
        let mut out = Vec::new();
        for r in rows {
            if pattern.hops.is_empty() {
                let n = &pattern.start;
                let found = match Self::bound_node(&r, &n.var)? {
                    Some(b) => vec![b],
                    None => self.find_nodes(n, &r, guard).await?,
                };
                if found.is_empty() {
                    let created = self.create_node(n, &r, guard).await?;
                    let mut nr = r.clone();
                    if let Some(v) = &n.var {
                        nr.insert(v.clone(), RtValue::Node(created));
                    }
                    self.apply_set_items(&nr, on_create, guard).await?;
                    out.push(nr);
                } else {
                    for f in found {
                        let mut nr = r.clone();
                        if let Some(v) = &n.var {
                            nr.insert(v.clone(), RtValue::Node(f));
                        }
                        self.apply_set_items(&nr, on_match, guard).await?;
                        out.push(nr);
                    }
                }
                continue;
            }
            // Single relationship: endpoints are bound or merged as nodes first.
            let (rel, end) = &pattern.hops[0];
            let mut nr = r.clone();
            let mut ends = Vec::new();
            for np in [&pattern.start, end] {
                let node = match Self::bound_node(&nr, &np.var)? {
                    Some(b) => b,
                    None => {
                        let found = self.find_nodes(np, &nr, guard).await?;
                        match found.into_iter().next() {
                            Some(f) => f,
                            None => self.create_node(np, &nr, guard).await?,
                        }
                    }
                };
                if let Some(v) = &np.var {
                    nr.insert(v.clone(), RtValue::Node(node.clone()));
                }
                ends.push(node);
            }
            let (left, right) = (ends[0].clone(), ends[1].clone());
            let (src, dst) = match rel.dir {
                RelDir::In => (right.id, left.id),
                _ => (left.id, right.id),
            };
            let types = rel.types.clone();
            let kv = self.kv();
            let mut existing = None;
            for h in hops(&kv, &src, Direction::Out, &types, usize::MAX).await? {
                if h.neighbor != dst
                    || !guard
                        .temporal
                        .admits(h.header.valid_from, h.header.valid_to, self.env.now)
                {
                    continue;
                }
                if let Some(e) = get_edge(&kv, &h.edge).await? {
                    if self.props_match(rel.props.as_ref(), &nr, &|k| edge_property(&e, k))? {
                        existing = Some(e);
                        break;
                    }
                }
            }
            let (edge, created) = match existing {
                Some(e) => (e, false),
                None => (self.create_rel(rel, &left, &right, &nr, guard).await?, true),
            };
            if let Some(v) = &rel.var {
                nr.insert(v.clone(), RtValue::Rel(Arc::new(edge)));
            }
            self.apply_set_items(&nr, if created { on_create } else { on_match }, guard)
                .await?;
            out.push(nr);
        }
        self.refresh(out).await
    }

    async fn apply_set_items(&mut self, row: &Row, items: &[SetItem], guard: &Guard) -> Result<()> {
        for it in items {
            match it {
                SetItem::Property { var, key, value } => {
                    let v = self.eval(value, row)?;
                    self.set_property(row, var, key, v, guard).await?;
                }
                SetItem::Replace { var, value } | SetItem::Merge { var, value } => {
                    let replace = matches!(it, SetItem::Replace { .. });
                    let m = match self.eval(value, row)? {
                        RtValue::Map(m) => m,
                        RtValue::Node(n) => n
                            .properties
                            .iter()
                            .filter(|(k, _)| k.as_str() != RESTRICTED_PROPERTY)
                            .map(|(k, v)| (k.clone(), RtValue::from_value(v)))
                            .collect(),
                        RtValue::Null if replace => BTreeMap::new(),
                        other => {
                            return Err(type_err(format!(
                                "SET {var} = needs a map, got {}",
                                other.type_name()
                            )))
                        }
                    };
                    if m.contains_key("id") {
                        return Err(BambooError::ImmutableIdentifier(
                            "map assignment may not contain `id`".into(),
                        ));
                    }
                    if replace {
                        self.clear_properties(row, var, !m.contains_key(EMBEDDING_PROPERTY), guard)
                            .await?;
                    }
                    for (k, v) in m {
                        self.set_property(row, var, &k, v, guard).await?;
                    }
                }
                SetItem::Labels { var, labels } => {
                    self.change_labels(row, var, labels, true, guard).await?
                }
            }
        }
        Ok(())
    }

    fn target_id(row: &Row, var: &str) -> Result<Option<(bool, ObjectId)>> {
        match row.get(var) {
            Some(RtValue::Node(n)) => Ok(Some((true, n.id))),
            Some(RtValue::Rel(e)) => Ok(Some((false, e.id))),
            Some(RtValue::Null) => Ok(None),
            Some(other) => Err(type_err(format!("cannot SET on a {}", other.type_name()))),
            None => Err(plan_err(format!("variable `{var}` not bound"))),
        }
    }

    async fn load_modifiable_vertex(
        &mut self,
        id: &ObjectId,
        guard: &Guard,
        need: Need,
    ) -> Result<Option<VertexRecord>> {
        let tx = self.tx()?;
        let Some(v) = get_vertex(&*tx, id).await? else {
            return Ok(None);
        };
        let allowed = match need {
            Need::Edit => guard.scope.can_edit(&v),
            Need::Manage => guard.scope.can_manage(&v),
        };
        if !allowed {
            return Err(BambooError::Forbidden(format!(
                "`{}` may not modify {id}",
                guard.scope.principal
            )));
        }
        Ok(Some(v))
    }

    async fn set_property(
        &mut self,
        row: &Row,
        var: &str,
        key: &str,
        value: RtValue,
        guard: &Guard,
    ) -> Result<()> {
        if key == "id" {
            return Err(BambooError::ImmutableIdentifier(
                "SET n.id is not allowed: identifiers are permanent".into(),
            ));
        }
        let Some((is_node, id)) = Self::target_id(row, var)? else {
            return Ok(());
        };
        let value = value.to_value().ok_or_else(|| {
            type_err(format!(
                "property `{key}` cannot hold a node or relationship"
            ))
        })?;
        if is_node {
            if key == RESTRICTED_PROPERTY {
                return Err(restricted_err());
            }
            let Some(old) = self.load_modifiable_vertex(&id, guard, Need::Edit).await? else {
                return Ok(());
            };
            let mut new = old.clone();
            let change = set_vertex_property(&mut new, key, value)?;
            if (new.owner != old.owner || new.visibility != old.visibility)
                && !guard.scope.can_manage(&old)
            {
                return Err(BambooError::Forbidden(format!(
                    "`{}` may not change who can read {id}",
                    guard.scope.principal
                )));
            }
            if new.owner != old.owner && !guard.scope.admin {
                return Err(BambooError::Forbidden(
                    "only administrators may change `owner`".into(),
                ));
            }
            if new.visibility != old.visibility && !guard.scope.can_publish(&new.visibility) {
                return Err(BambooError::Forbidden(format!(
                    "`{}` may not publish at visibility `{}`",
                    guard.scope.principal, new.visibility
                )));
            }
            let tx = self.tx()?;
            tx.update_vertex(&old, &new).await?;
            if let Some(c) = change {
                tx.apply_embedding(&id, &c).await?;
            }
            tx.stats.properties_set += 1;
        } else {
            let tx = self.tx()?;
            let Some(old) = get_edge(&*tx, &id).await? else {
                return Ok(());
            };
            let src = get_vertex(&*tx, &old.src).await?;
            let allowed = guard.scope.admin
                || old.owner == guard.scope.principal
                || src.is_some_and(|s| guard.scope.can_modify(&s.visibility, &s.owner));
            if !allowed {
                return Err(BambooError::Forbidden(format!(
                    "`{}` may not modify relationship {id}",
                    guard.scope.principal
                )));
            }
            let mut new = old.clone();
            set_edge_property(&mut new, key, value)?;
            tx.update_edge(&old, &new).await?;
            tx.stats.properties_set += 1;
        }
        Ok(())
    }

    async fn clear_properties(
        &mut self,
        row: &Row,
        var: &str,
        drop_embedding: bool,
        guard: &Guard,
    ) -> Result<()> {
        let Some((is_node, id)) = Self::target_id(row, var)? else {
            return Ok(());
        };
        if is_node {
            let Some(old) = self.load_modifiable_vertex(&id, guard, Need::Edit).await? else {
                return Ok(());
            };
            let mut new = old.clone();
            // The restricted marker is not a property a statement may drop.
            new.properties.retain(|k, _| k == RESTRICTED_PROPERTY);
            let tx = self.tx()?;
            tx.update_vertex(&old, &new).await?;
            if drop_embedding {
                tx.apply_embedding(&id, &EmbeddingChange::Remove).await?;
            }
        } else {
            let tx = self.tx()?;
            let Some(old) = get_edge(&*tx, &id).await? else {
                return Ok(());
            };
            let mut new = old.clone();
            new.properties.clear();
            tx.update_edge(&old, &new).await?;
        }
        Ok(())
    }

    async fn change_labels(
        &mut self,
        row: &Row,
        var: &str,
        labels: &[String],
        add: bool,
        guard: &Guard,
    ) -> Result<()> {
        let Some((is_node, id)) = Self::target_id(row, var)? else {
            return Ok(());
        };
        if !is_node {
            return Err(type_err("labels can only be set on nodes"));
        }
        // Removing `:Fact` takes a memory out of sharing: only those who
        // may delete it may do that.
        let need = if !add && labels.iter().any(|l| l == crate::share::MEMORY_LABEL) {
            Need::Manage
        } else {
            Need::Edit
        };
        let Some(old) = self.load_modifiable_vertex(&id, guard, need).await? else {
            return Ok(());
        };
        let mut new = old.clone();
        for l in labels {
            validate_token("label", l)?;
            if add && !new.labels.contains(l) {
                new.labels.push(l.clone());
            }
            if !add {
                new.labels.retain(|x| x != l);
            }
        }
        let tx = self.tx()?;
        let (before, after) = (old.labels.len() as i64, new.labels.len() as i64);
        tx.update_vertex(&old, &new).await?;
        if after > before {
            tx.stats.labels_added += (after - before) as u64;
        } else {
            tx.stats.labels_removed += (before - after) as u64;
        }
        Ok(())
    }

    fn delete_value<'s>(
        &'s mut self,
        v: RtValue,
        detach: bool,
        guard: &'s Guard,
    ) -> BoxFut<'s, ()> {
        Box::pin(async move {
            match v {
                RtValue::Null => Ok(()),
                RtValue::Node(n) => {
                    if self
                        .load_modifiable_vertex(&n.id, guard, Need::Manage)
                        .await?
                        .is_some()
                    {
                        self.tx()?
                            .delete_vertex_for(&n.id, detach, Some(&guard.scope))
                            .await?;
                    }
                    Ok(())
                }
                RtValue::Rel(e) => {
                    let tx = self.tx()?;
                    let Some(old) = get_edge(&*tx, &e.id).await? else {
                        return Ok(());
                    };
                    let src = get_vertex(&*tx, &old.src).await?;
                    let allowed = guard.scope.admin
                        || old.owner == guard.scope.principal
                        || src.is_some_and(|s| guard.scope.can_modify(&s.visibility, &s.owner));
                    if !allowed {
                        return Err(BambooError::Forbidden(format!(
                            "`{}` may not delete relationship {}",
                            guard.scope.principal, e.id
                        )));
                    }
                    tx.delete_edge(&e.id).await?;
                    Ok(())
                }
                RtValue::List(items) => {
                    for it in items {
                        self.delete_value(it, detach, guard).await?;
                    }
                    Ok(())
                }
                other => Err(type_err(format!("cannot DELETE a {}", other.type_name()))),
            }
        })
    }

    /// Re-read every node/relationship in `rows` from the transaction so later
    /// clauses observe this statement's writes.
    async fn refresh(&mut self, rows: Vec<Row>) -> Result<Vec<Row>> {
        let tx = self.tx()?;
        let mut vcache: HashMap<ObjectId, Option<Arc<VertexRecord>>> = HashMap::new();
        let mut ecache: HashMap<ObjectId, Option<Arc<bamboo_core::model::EdgeRecord>>> =
            HashMap::new();
        let mut out = Vec::with_capacity(rows.len());
        for mut r in rows {
            for v in r.values_mut() {
                match v {
                    RtValue::Node(n) => {
                        let id = n.id;
                        let fresh = match vcache.get(&id) {
                            Some(c) => c.clone(),
                            None => {
                                let f = get_vertex(&*tx, &id).await?.map(Arc::new);
                                vcache.insert(id, f.clone());
                                f
                            }
                        };
                        if let Some(f) = fresh {
                            *v = RtValue::Node(f);
                        }
                    }
                    RtValue::Rel(e) => {
                        let id = e.id;
                        let fresh = match ecache.get(&id) {
                            Some(c) => c.clone(),
                            None => {
                                let f = get_edge(&*tx, &id).await?.map(Arc::new);
                                ecache.insert(id, f.clone());
                                f
                            }
                        };
                        if let Some(f) = fresh {
                            *v = RtValue::Rel(f);
                        }
                    }
                    _ => {}
                }
            }
            out.push(r);
        }
        Ok(out)
    }

    // ----- procedures -----------------------------------------------------

    fn temporal_for(&self, guard: &Guard, opts_as_of: Option<Micros>) -> TemporalFilter {
        match (opts_as_of, guard.temporal) {
            (Some(t), _) => TemporalFilter::AsOf(t),
            (None, TemporalFilter::All) => TemporalFilter::Current,
            (None, t) => t,
        }
    }

    async fn call(
        &mut self,
        rows: Vec<Row>,
        proc: Procedure,
        args: &[Expr],
        yields: &[(String, String)],
        guard: &Guard,
    ) -> Result<Vec<Row>> {
        let mut out = Vec::new();
        for r in rows {
            let a = args
                .iter()
                .map(|e| self.eval(e, &r))
                .collect::<Result<Vec<_>>>()?;
            let results: Vec<BTreeMap<&'static str, RtValue>> = match proc {
                Procedure::Recall => {
                    // Confirmations cost a scan per fact: only when asked for.
                    let people = yields
                        .iter()
                        .any(|(c, _)| c == "confirmations" || c == "contributors");
                    self.call_recall(&a, guard, people).await?
                }
                Procedure::Keyword | Procedure::Vector => self.call_single(proc, &a, guard).await?,
                Procedure::Invalidate => self.call_invalidate(&a, guard).await?,
                Procedure::Suggest
                | Procedure::Suggestions
                | Procedure::Approve
                | Procedure::Dismiss => self.call_suggestion(proc, &a, guard).await?,
                Procedure::Consolidate => self.call_consolidate(&a, guard).await?,
                Procedure::Audit => self.call_audit(&a, guard).await?,
                Procedure::Confirm | Procedure::Confirmations | Procedure::Stale => {
                    self.call_confirm(proc, &a, guard).await?
                }
                Procedure::AuditVerify => self.call_audit_verify(guard).await?,
                Procedure::OrgSetTeam
                | Procedure::OrgAddMember
                | Procedure::OrgRemoveMember
                | Procedure::OrgTeams
                | Procedure::OrgMembers => self.call_org(proc, &a, guard).await?,
                Procedure::Share
                | Procedure::Unshare
                | Procedure::Shares
                | Procedure::Restrict
                | Procedure::Restricted => self.call_share(proc, &a, guard).await?,
                Procedure::OrgWhoKnows => self.call_who_knows(&a, guard).await?,
            };
            for res in results {
                let mut nr = r.clone();
                for (col, alias) in yields {
                    nr.insert(
                        alias.clone(),
                        res.get(col.as_str()).cloned().unwrap_or(RtValue::Null),
                    );
                }
                out.push(nr);
            }
        }
        if matches!(proc, Procedure::Invalidate | Procedure::Approve) {
            return self.refresh(out).await;
        }
        Ok(out)
    }

    fn arg_vec(v: Option<&RtValue>) -> Result<Option<Vec<f32>>> {
        match v {
            None | Some(RtValue::Null) => Ok(None),
            Some(RtValue::List(items)) => items
                .iter()
                .map(|x| {
                    x.as_f64()
                        .map(|f| f as f32)
                        .ok_or_else(|| type_err("query vector must be a list of numbers"))
                })
                .collect::<Result<Vec<_>>>()
                .map(Some),
            Some(other) => Err(type_err(format!(
                "query vector must be a list, got {}",
                other.type_name()
            ))),
        }
    }

    fn arg_opts(&self, v: Option<&RtValue>) -> Result<RecallOptions> {
        let val = match v {
            None => Value::Null,
            Some(x) => x
                .to_value()
                .ok_or_else(|| type_err("options must be a map"))?,
        };
        RecallOptions::from_value(&val, self.env.limits.max_postings_per_term)
    }

    async fn call_recall(
        &mut self,
        a: &[RtValue],
        guard: &Guard,
        people: bool,
    ) -> Result<Vec<BTreeMap<&'static str, RtValue>>> {
        let text = match a.first() {
            Some(RtValue::Str(s)) => s.clone(),
            Some(RtValue::Null) | None => String::new(),
            Some(other) => {
                return Err(type_err(format!(
                    "recall query text must be a string, got {}",
                    other.type_name()
                )))
            }
        };
        let mut qv = Self::arg_vec(a.get(1))?;
        if let (None, Some(e)) = (&qv, &self.env.embedder) {
            if !text.trim().is_empty() {
                // Recall still works on keywords and the graph if the
                // embedding service is down.
                match crate::embed::embed_query(e.as_ref(), &text).await {
                    Ok(v) => qv = Some(v),
                    Err(err) => {
                        tracing::warn!("recall without vectors: embedding the query failed: {err}")
                    }
                }
            }
        }
        let mut opts = self.arg_opts(a.get(2))?;
        opts.vector_model = self.env.vector_model;
        opts.ivf = self.env.ivf_search();
        if opts.as_of.is_none() {
            if let TemporalFilter::AsOf(t) = guard.temporal {
                opts.as_of = Some(t);
            }
        }
        let kv = self.kv();
        let res = recall(
            &kv,
            &guard.scope,
            &text,
            qv.as_deref(),
            self.env.dims,
            &opts,
            &self.budget,
        )
        .await?;
        let mut rows = Vec::with_capacity(res.hits.len());
        for h in res.hits {
            // Who stated or confirmed it, as far as this reader may learn.
            // Reads go through `kv`, so they count against the scan budget.
            let people = match people {
                true => {
                    Some(crate::confirm::contributors(&kv, &h.record, Some(&guard.scope)).await?)
                }
                false => None,
            };
            rows.push({
                let via = RtValue::List(
                    h.via()
                        .into_iter()
                        .map(|s| RtValue::Str(s.into()))
                        .collect(),
                );
                let mut m = BTreeMap::new();
                m.insert("id", RtValue::Str(h.record.id.as_string()));
                m.insert("text", RtValue::Str(h.text().to_string()));
                m.insert("score", RtValue::Float(h.score));
                m.insert("via", via);
                m.insert(
                    "entities",
                    RtValue::List(h.entities.iter().cloned().map(RtValue::Str).collect()),
                );
                m.insert(
                    "sources",
                    RtValue::List(h.sources.iter().cloned().map(RtValue::Str).collect()),
                );
                m.insert("tokens", RtValue::Int(h.tokens as i64));
                m.insert(
                    "valid_from",
                    RtValue::Str(format_micros(h.record.valid_from)),
                );
                m.insert(
                    "valid_to",
                    h.record
                        .valid_to
                        .map(|t| RtValue::Str(format_micros(t)))
                        .unwrap_or(RtValue::Null),
                );
                m.insert("confidence", RtValue::Float(h.record.confidence));
                m.insert("owner", RtValue::Str(h.record.owner.clone()));
                m.insert(
                    "created_at",
                    RtValue::Str(format_micros(h.record.created_at)),
                );
                let stamp = |k: &str| match h.record.properties.get(k) {
                    Some(Value::String(v)) => Some(v.clone()),
                    _ => None,
                };
                m.insert(
                    "updated_by",
                    RtValue::Str(
                        stamp(crate::graph::UPDATED_BY).unwrap_or_else(|| h.record.owner.clone()),
                    ),
                );
                m.insert(
                    "updated_at",
                    RtValue::Str(
                        stamp(crate::graph::UPDATED_AT)
                            .unwrap_or_else(|| format_micros(h.record.created_at)),
                    ),
                );
                if let Some(people) = people {
                    m.insert(
                        "confirmations",
                        RtValue::Int(i64::try_from(people.len()).unwrap_or(i64::MAX)),
                    );
                    m.insert(
                        "contributors",
                        RtValue::List(
                            people
                                .into_iter()
                                .map(|c| RtValue::Str(c.principal))
                                .collect(),
                        ),
                    );
                }
                m.insert("fact", RtValue::Node(Arc::new(h.record)));
                m
            });
        }
        Ok(rows)
    }

    async fn call_single(
        &mut self,
        proc: Procedure,
        a: &[RtValue],
        guard: &Guard,
    ) -> Result<Vec<BTreeMap<&'static str, RtValue>>> {
        let k = match a.get(1) {
            None | Some(RtValue::Null) => 20,
            Some(RtValue::Int(i)) if *i >= 0 => usize::try_from(*i).unwrap_or(usize::MAX),
            Some(other) => {
                return Err(type_err(format!(
                    "k must be a non-negative integer, got {}",
                    other.type_name()
                )))
            }
        };
        let opts = self.arg_opts(a.get(2))?;
        let temporal = self.temporal_for(guard, opts.as_of);
        let kv = self.kv();
        let hits = if proc == Procedure::Keyword {
            let text = match a.first() {
                Some(RtValue::Str(s)) => s.clone(),
                _ => return Err(type_err("memory.keyword needs a query string")),
            };
            keyword(
                &kv,
                &guard.scope,
                &text,
                k,
                temporal,
                opts.max_postings_per_term,
                &self.budget,
            )
            .await?
        } else {
            let v = Self::arg_vec(a.first())?
                .ok_or_else(|| type_err("memory.vector needs a query vector"))?;
            vector(
                &kv,
                &guard.scope,
                &VectorQuery::new(&v, self.env.dims, self.env.vector_model)?
                    .with_index(self.env.ivf_search()),
                k,
                temporal,
                &self.budget,
            )
            .await?
        };
        Ok(hits
            .into_iter()
            .map(|(rec, score)| {
                let mut m = BTreeMap::new();
                m.insert("id", RtValue::Str(rec.id.as_string()));
                m.insert("score", RtValue::Float(score));
                m.insert("node", RtValue::Node(Arc::new(rec)));
                m
            })
            .collect())
    }

    async fn call_invalidate(
        &mut self,
        a: &[RtValue],
        guard: &Guard,
    ) -> Result<Vec<BTreeMap<&'static str, RtValue>>> {
        let id_arg = |v: Option<&RtValue>, what: &str| -> Result<ObjectId> {
            match v {
                Some(RtValue::Str(s)) => ObjectId::parse(s),
                Some(RtValue::Node(n)) => Ok(n.id),
                _ => Err(type_err(format!(
                    "memory.invalidate {what} must be an id string or node"
                ))),
            }
        };
        let old = id_arg(a.first(), "old_id")?;
        let new = id_arg(a.get(1), "new_id")?;
        let at = match a.get(2) {
            None | Some(RtValue::Null) => None,
            Some(v) => Some(crate::graph::value_to_micros(
                &v.to_value()
                    .ok_or_else(|| type_err("at must be a timestamp"))?,
                "at",
            )?),
        };
        let scope: ScopeSet = (*guard.scope).clone();
        let tx = self.tx()?;
        let edge = invalidate(tx, &scope, old, new, at).await?;
        let old_v = get_vertex(&*tx, &old).await?;
        let new_v = get_vertex(&*tx, &new).await?;
        for v in old_v.iter().chain(new_v.iter()) {
            self.saw(v);
        }
        let mut m = BTreeMap::new();
        m.insert("at", RtValue::Str(format_micros(edge.valid_from)));
        m.insert("edge", RtValue::Rel(Arc::new(edge)));
        m.insert(
            "old",
            old_v
                .map(|v| RtValue::Node(Arc::new(v)))
                .unwrap_or(RtValue::Null),
        );
        m.insert(
            "new",
            new_v
                .map(|v| RtValue::Node(Arc::new(v)))
                .unwrap_or(RtValue::Null),
        );
        Ok(vec![m])
    }

    async fn call_consolidate(
        &mut self,
        a: &[RtValue],
        guard: &Guard,
    ) -> Result<Vec<BTreeMap<&'static str, RtValue>>> {
        use crate::consolidate;
        let scope: ScopeSet = (*guard.scope).clone();
        if !scope.admin {
            return Err(BambooError::Forbidden(format!(
                "`{}` may not consolidate memories (administrator required)",
                scope.principal
            )));
        }
        let cfg = self.env.consolidation.clone();
        let m = match a.first() {
            None | Some(RtValue::Null) => BTreeMap::new(),
            Some(v) => match v.to_value() {
                Some(Value::Map(m)) => m,
                _ => return Err(type_err("memory.consolidate options must be a map")),
            },
        };
        const KNOWN: [&str; 5] = ["dry_run", "similarity", "neighbours", "batch", "since"];
        if let Some(bad) = m.keys().find(|k| !KNOWN.contains(&k.as_str())) {
            return Err(BambooError::InvalidArgument(format!(
                "unknown memory.consolidate option `{bad}`"
            )));
        }
        let dry_run = match m.get("dry_run") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(b)) => *b,
            Some(_) => return Err(type_err("dry_run must be a boolean")),
        };
        if !dry_run && !cfg.enabled {
            return Err(BambooError::Config(
                "consolidation is off; set [engine.consolidation] enabled = true, \
                 or pass {dry_run: true} to see what it would change"
                    .into(),
            ));
        }
        let count = |k: &str, d: usize| -> Result<usize> {
            match m.get(k) {
                None | Some(Value::Null) => Ok(d),
                Some(Value::Int(i)) if *i > 0 => Ok(usize::try_from(*i).unwrap_or(usize::MAX)),
                Some(_) => Err(type_err(format!("{k} must be a positive integer"))),
            }
        };
        let similarity = match m.get("similarity") {
            None | Some(Value::Null) => cfg.similarity,
            Some(Value::Float(f)) if *f > 0.0 && *f <= 1.0 => *f,
            Some(Value::Int(1)) => 1.0,
            Some(_) => return Err(type_err("similarity must be a number in (0, 1]")),
        };
        let since = match m.get("since") {
            None | Some(Value::Null) => None,
            Some(v) => Some(crate::graph::value_to_micros(v, "since")?),
        };
        let opts = consolidate::Options {
            similarity,
            neighbours: count("neighbours", cfg.neighbours)?,
            batch: count("batch", cfg.batch)?,
            since,
        };
        let ivf = self.env.ivf_search();
        let (dims, model) = (self.env.dims, self.env.vector_model);
        let tx = self.tx()?;
        let changes = consolidate::plan(&*tx, &scope, &opts, dims, model, ivf).await?;
        if !dry_run {
            consolidate::apply(tx, &scope, &changes).await?;
        }
        Ok(changes
            .into_iter()
            .map(|c| {
                let mut m = BTreeMap::new();
                m.insert("action", RtValue::Str(c.action.into()));
                m.insert("kept", RtValue::Str(c.kept.as_string()));
                m.insert("other", RtValue::Str(c.other.as_string()));
                m.insert("similarity", RtValue::Float(c.similarity));
                m.insert("reason", RtValue::Str(c.reason));
                m
            })
            .collect())
    }

    /// `memory.confirm`, `memory.confirmations` and `memory.stale`.
    async fn call_confirm(
        &mut self,
        proc: Procedure,
        a: &[RtValue],
        guard: &Guard,
    ) -> Result<Vec<BTreeMap<&'static str, RtValue>>> {
        use crate::confirm;
        let name = proc.name();
        let scope: ScopeSet = (*guard.scope).clone();
        let now = self.env.now;
        let days = self.env.consolidation.stale_after_days;
        let one_id = |v: &RtValue| -> Result<ObjectId> {
            match v {
                RtValue::Str(s) => ObjectId::parse(s),
                RtValue::Node(n) => Ok(n.id),
                _ => Err(type_err(format!("{name} needs memory ids or nodes"))),
            }
        };
        let row = |c: confirm::Confirmed, days: u32| {
            let mut m = BTreeMap::new();
            m.insert("id", RtValue::Str(c.fact.id.as_string()));
            m.insert(
                "text",
                c.fact
                    .text()
                    .map_or(RtValue::Null, |t| RtValue::Str(t.to_string())),
            );
            m.insert("owner", RtValue::Str(c.fact.owner.clone()));
            m.insert("created_at", RtValue::Str(format_micros(c.fact.created_at)));
            m.insert(
                "confirmations",
                RtValue::Int(i64::try_from(c.contributors.len()).unwrap_or(i64::MAX)),
            );
            m.insert(
                "contributors",
                RtValue::List(
                    c.contributors
                        .iter()
                        .map(|p| {
                            let mut e = BTreeMap::new();
                            e.insert("principal".to_string(), RtValue::Str(p.principal.clone()));
                            e.insert(
                                "first_at".to_string(),
                                RtValue::Str(format_micros(p.first_at)),
                            );
                            e.insert(
                                "last_at".to_string(),
                                RtValue::Str(format_micros(p.last_at)),
                            );
                            e.insert(
                                "via".to_string(),
                                p.via.map_or(RtValue::Null, |v| RtValue::Str(v.as_string())),
                            );
                            RtValue::Map(e)
                        })
                        .collect(),
                ),
            );
            m.insert(
                "last_confirmed",
                RtValue::Str(format_micros(c.last_confirmed)),
            );
            m.insert(
                "stale",
                RtValue::Bool(
                    c.fact.valid_to.is_none() && confirm::is_stale(c.last_confirmed, now, days),
                ),
            );
            m
        };
        match proc {
            Procedure::Confirm => {
                let id = one_id(a.first().unwrap_or(&RtValue::Null))?;
                // Reads count against the statement's scan budget.
                let found = confirm::of(&self.kv(), &scope, &id).await?;
                if !found.is_some_and(|c| c.fact.valid_to.is_none()) {
                    return Err(BambooError::NotFound(format!("current memory {id}")));
                }
                let tx = self.tx()?;
                confirm::record(tx, &id, &scope.principal, now, None).await?;
                tx.stats.properties_set += 1;
                let c = confirm::of(&self.kv(), &scope, &id)
                    .await?
                    .ok_or_else(|| BambooError::NotFound(format!("memory {id}")))?;
                Ok(vec![row(c, days)])
            }
            Procedure::Confirmations => {
                let ids = match a.first() {
                    Some(RtValue::List(items)) => {
                        items.iter().map(one_id).collect::<Result<Vec<_>>>()?
                    }
                    Some(v) => vec![one_id(v)?],
                    None => Vec::new(),
                };
                if ids.len() > crate::confirm::MAX_CONFIRMATIONS {
                    return Err(BambooError::InvalidArgument(format!(
                        "{name} takes at most {} ids",
                        crate::confirm::MAX_CONFIRMATIONS
                    )));
                }
                let kv = self.kv();
                let mut out = Vec::new();
                for id in ids {
                    if let Some(c) = confirm::of(&kv, &scope, &id).await? {
                        out.push(row(c, days));
                    }
                }
                Ok(out)
            }
            _ => {
                let m = match a.first() {
                    None | Some(RtValue::Null) => BTreeMap::new(),
                    Some(v) => match v.to_value() {
                        Some(Value::Map(m)) => m,
                        _ => return Err(type_err("memory.stale options must be a map")),
                    },
                };
                if let Some(bad) = m.keys().find(|k| !["days", "limit"].contains(&k.as_str())) {
                    return Err(BambooError::InvalidArgument(format!(
                        "unknown memory.stale option `{bad}`"
                    )));
                }
                let days = match m.get("days") {
                    None | Some(Value::Null) => days,
                    Some(Value::Int(d)) if *d > 0 => u32::try_from(*d).unwrap_or(u32::MAX),
                    Some(_) => return Err(type_err("days must be a positive integer")),
                };
                if days == 0 {
                    return Err(BambooError::Config(
                        "stale memories are not flagged; set [engine.consolidation] \
                         stale_after_days (or BAMBOO_STALE_AFTER_DAYS), or pass {days: N}"
                            .into(),
                    ));
                }
                let limit = match m.get("limit") {
                    None | Some(Value::Null) => self.env.limits.max_rows,
                    Some(Value::Int(l)) if *l > 0 => usize::try_from(*l).unwrap_or(usize::MAX),
                    Some(_) => return Err(type_err("limit must be a positive integer")),
                };
                let kv = self.kv();
                Ok(confirm::stale(&kv, &scope, now, days, limit)
                    .await?
                    .into_iter()
                    .map(|c| row(c, days))
                    .collect())
            }
        }
    }

    /// `memory.share`, `memory.unshare`, `memory.shares`, `memory.restrict`
    /// and `memory.restricted` (see [`crate::share`]).
    async fn call_share(
        &mut self,
        proc: Procedure,
        a: &[RtValue],
        guard: &Guard,
    ) -> Result<Vec<BTreeMap<&'static str, RtValue>>> {
        use crate::share;
        use bamboo_core::ShareRight;
        let name = proc.name();
        let id = || -> Result<ObjectId> {
            match a.first() {
                Some(RtValue::Str(s)) => ObjectId::parse(s),
                Some(RtValue::Node(n)) => Ok(n.id),
                _ => Err(type_err(format!("{name} needs a memory id or node"))),
            }
        };
        let principal = || -> Result<String> {
            match a.get(1) {
                Some(RtValue::Str(s)) => Ok(s.clone()),
                _ => Err(type_err(format!("{name} needs a principal name"))),
            }
        };
        let scope: ScopeSet = (*guard.scope).clone();
        let now = self.env.now;
        let mut rows = Vec::new();
        match proc {
            Procedure::Share => {
                let (id, who) = (id()?, principal()?);
                let right = match a.get(2) {
                    None | Some(RtValue::Null) => ShareRight::Read,
                    Some(RtValue::Str(s)) => ShareRight::parse(s)?,
                    Some(_) => return Err(type_err("memory.share right must be a string")),
                };
                let changed = share::share(self.tx()?, &scope, &id, &who, right, now).await?;
                self.audit_action = Some("share");
                rows.push(BTreeMap::from([
                    ("id", RtValue::Str(id.as_string())),
                    ("principal", RtValue::Str(who)),
                    ("right", RtValue::Str(right.as_str().into())),
                    ("changed", RtValue::Bool(changed)),
                ]));
            }
            Procedure::Unshare => {
                let (id, who) = (id()?, principal()?);
                let changed = share::unshare(self.tx()?, &scope, &id, &who).await?;
                self.audit_action = Some("unshare");
                rows.push(BTreeMap::from([
                    ("id", RtValue::Str(id.as_string())),
                    ("principal", RtValue::Str(who)),
                    ("changed", RtValue::Bool(changed)),
                ]));
            }
            Procedure::Restrict => {
                let id = id()?;
                let on = match a.get(1) {
                    None | Some(RtValue::Null) => true,
                    Some(RtValue::Bool(b)) => *b,
                    Some(_) => return Err(type_err("memory.restrict flag must be a boolean")),
                };
                let changed = share::restrict(self.tx()?, &scope, &id, on).await?;
                self.audit_action = Some(if on { "restrict" } else { "unrestrict" });
                rows.push(BTreeMap::from([
                    ("id", RtValue::Str(id.as_string())),
                    ("restricted", RtValue::Bool(on)),
                    ("changed", RtValue::Bool(changed)),
                ]));
            }
            Procedure::Shares => {
                let id = id()?;
                let kv = self.kv();
                let v = share::memory(&kv, &scope, &id, false).await?;
                // The full list is for the owner, editors and administrators;
                // anyone else it is shared with sees their own share.
                let all = scope.admin
                    || v.owner == scope.principal
                    || scope.share_right(&v.id) == Some(ShareRight::Edit);
                let people = share::grants(&kv, &id).await?;
                let list = people
                    .into_iter()
                    .filter(|(p, _)| all || *p == scope.principal)
                    .map(|(p, rec)| {
                        RtValue::Map(BTreeMap::from([
                            ("principal".to_string(), RtValue::Str(p)),
                            ("right".to_string(), RtValue::Str(rec.right.as_str().into())),
                            ("by".to_string(), RtValue::Str(rec.by)),
                            ("at".to_string(), RtValue::Str(format_micros(rec.at))),
                        ]))
                    })
                    .collect();
                rows.push(BTreeMap::from([
                    ("id", RtValue::Str(id.as_string())),
                    ("owner", RtValue::Str(v.owner.clone())),
                    ("visibility", RtValue::Str(v.visibility.to_string())),
                    ("restricted", RtValue::Bool(v.is_restricted())),
                    ("shares", RtValue::List(list)),
                ]));
            }
            _ => {
                if !scope.admin {
                    return Err(BambooError::Forbidden(format!(
                        "{name} needs an administrator"
                    )));
                }
                let kv = self.kv();
                for id in share::restricted(&kv).await? {
                    let Some(v) = get_vertex(&kv, &id).await? else {
                        continue;
                    };
                    let shares = share::grants(&kv, &id).await?.len();
                    rows.push(BTreeMap::from([
                        ("id", RtValue::Str(id.as_string())),
                        ("owner", RtValue::Str(v.owner)),
                        ("visibility", RtValue::Str(v.visibility.to_string())),
                        (
                            "shares",
                            RtValue::Int(i64::try_from(shares).unwrap_or(i64::MAX)),
                        ),
                    ]));
                }
            }
        }
        Ok(rows)
    }

    /// `org.*`: the team tree and memberships under `MB/` (administrators only).
    async fn call_org(
        &mut self,
        proc: Procedure,
        a: &[RtValue],
        guard: &Guard,
    ) -> Result<Vec<BTreeMap<&'static str, RtValue>>> {
        use crate::org;
        let name = proc.name();
        if !guard.scope.admin {
            return Err(BambooError::Forbidden(format!(
                "{name} needs an administrator"
            )));
        }
        let text = |i: usize, what: &str| -> Result<Option<String>> {
            match a.get(i) {
                None | Some(RtValue::Null) => Ok(None),
                Some(RtValue::Str(s)) => Ok(Some(s.clone())),
                Some(_) => Err(type_err(format!("{name} {what} must be a string"))),
            }
        };
        let need = |v: Option<String>, what: &str| {
            v.ok_or_else(|| type_err(format!("{name} needs the {what}")))
        };
        let opt = |v: Option<String>| v.map_or(RtValue::Null, RtValue::Str);
        let mut rows = Vec::new();
        match proc {
            Procedure::OrgSetTeam => {
                let team = need(text(0, "team")?, "team")?;
                let parent = text(1, "parent")?;
                org::set_team(self.tx()?, &team, parent.as_deref()).await?;
                rows.push(BTreeMap::from([
                    ("team", RtValue::Str(team)),
                    ("parent", opt(parent)),
                ]));
            }
            Procedure::OrgAddMember | Procedure::OrgRemoveMember => {
                let principal = need(text(0, "principal")?, "principal")?;
                let team = need(text(1, "team")?, "team")?;
                let changed = if proc == Procedure::OrgAddMember {
                    org::add_member(self.tx()?, &principal, &team).await?
                } else {
                    org::remove_member(self.tx()?, &principal, &team).await?
                };
                rows.push(BTreeMap::from([
                    ("principal", RtValue::Str(principal)),
                    ("team", RtValue::Str(team)),
                    ("changed", RtValue::Bool(changed)),
                ]));
            }
            Procedure::OrgTeams => {
                let kv = self.kv();
                for (team, parent) in org::teams(&kv).await? {
                    rows.push(BTreeMap::from([
                        ("team", RtValue::Str(team)),
                        ("parent", opt(parent)),
                    ]));
                }
            }
            _ => {
                let team = text(0, "team")?;
                let kv = self.kv();
                for (principal, team) in org::members(&kv, team.as_deref()).await? {
                    rows.push(BTreeMap::from([
                        ("principal", RtValue::Str(principal)),
                        ("team", RtValue::Str(team)),
                    ]));
                }
            }
        }
        Ok(rows)
    }

    /// `memory.audit(options)`: committed writes visible to the caller
    /// (every write for an administrator, otherwise their own), newest first.
    /// `org.whoKnows`: people and teams against subjects, over what the
    /// caller can see (see [`crate::whoknows`]).
    async fn call_who_knows(
        &mut self,
        a: &[RtValue],
        guard: &Guard,
    ) -> Result<Vec<BTreeMap<&'static str, RtValue>>> {
        use crate::whoknows::{who_knows, WhoKnowsOptions};
        let val = match a.first() {
            None => Value::Null,
            Some(v) => v
                .to_value()
                .ok_or_else(|| type_err("org.whoKnows options must be a map"))?,
        };
        let opts = WhoKnowsOptions::from_value(&val)?;
        let temporal = self.temporal_for(guard, opts.as_of);
        let kv = self.kv();
        let found = who_knows(&kv, &guard.scope, temporal, &opts).await?;
        let truncated = found.truncated;
        Ok(found
            .rows
            .into_iter()
            .map(|r| {
                BTreeMap::from([
                    ("subject", RtValue::Str(r.subject)),
                    ("holder", RtValue::Str(r.holder)),
                    ("kind", RtValue::Str(r.kind.as_str().into())),
                    (
                        "facts",
                        RtValue::Int(i64::try_from(r.facts).unwrap_or(i64::MAX)),
                    ),
                    ("latest", RtValue::Str(format_micros(r.latest))),
                    ("truncated", RtValue::Bool(truncated)),
                ])
            })
            .collect())
    }

    async fn call_audit(
        &mut self,
        a: &[RtValue],
        guard: &Guard,
    ) -> Result<Vec<BTreeMap<&'static str, RtValue>>> {
        use crate::audit::{list, list_oldest_first, AuditFilter};
        let m = match a.first() {
            None | Some(RtValue::Null) => BTreeMap::new(),
            Some(v) => match v.to_value() {
                Some(Value::Map(m)) => m,
                _ => return Err(type_err("memory.audit options must be a map")),
            },
        };
        const KNOWN: [&str; 7] = [
            "since",
            "until",
            "actor",
            "object",
            "action",
            "limit",
            "after_seq",
        ];
        if let Some(bad) = m.keys().find(|k| !KNOWN.contains(&k.as_str())) {
            return Err(BambooError::InvalidArgument(format!(
                "unknown memory.audit option `{bad}`"
            )));
        }
        let time = |k: &str| -> Result<Option<Micros>> {
            match m.get(k) {
                None | Some(Value::Null) => Ok(None),
                Some(v) => crate::graph::value_to_micros(v, k).map(Some),
            }
        };
        let mut f = AuditFilter {
            since: time("since")?,
            until: time("until")?,
            ..AuditFilter::default()
        };
        match m.get("actor") {
            None | Some(Value::Null) => {}
            Some(Value::String(s)) => f.actor = Some(s.clone()),
            Some(_) => return Err(type_err("memory.audit actor must be a string")),
        }
        match m.get("action") {
            None | Some(Value::Null) => {}
            Some(Value::String(s)) => f.action = Some(s.clone()),
            Some(_) => return Err(type_err("memory.audit action must be a string")),
        }
        match m.get("object") {
            None | Some(Value::Null) => {}
            Some(Value::String(s)) => f.object = Some(ObjectId::parse(s)?),
            Some(_) => return Err(type_err("memory.audit object must be an id string")),
        }
        match m.get("limit") {
            None | Some(Value::Null) => {}
            Some(Value::Int(i)) if *i > 0 => f.limit = usize::try_from(*i).unwrap_or(usize::MAX),
            Some(_) => return Err(type_err("memory.audit limit must be a positive integer")),
        }
        // `after_seq`: oldest first, continuing after a commit (exports).
        let after_seq = match m.get("after_seq") {
            None | Some(Value::Null) => None,
            Some(Value::Int(i)) if *i >= 0 => Some(u64::try_from(*i).unwrap_or(0)),
            Some(_) => {
                return Err(type_err(
                    "memory.audit after_seq must be a non-negative integer",
                ))
            }
        };
        let ids = |v: Vec<ObjectId>| {
            RtValue::List(v.iter().map(|i| RtValue::Str(i.as_string())).collect())
        };
        let found = match after_seq {
            None => list(&self.kv(), &guard.scope, &f).await?,
            Some(_) if !(guard.scope.admin || guard.scope.auditor) => {
                return Err(BambooError::Forbidden(
                    "reading the audit trail oldest first (after_seq) is for administrators and auditors"
                        .into(),
                ))
            }
            Some(s) => list_oldest_first(self.raw(), &guard.scope, &f, s).await?,
        };
        Ok(found
            .into_iter()
            .map(|r| {
                let mut m = BTreeMap::new();
                m.insert("id", RtValue::Str(r.id.as_string()));
                m.insert("at", RtValue::Str(format_micros(r.at)));
                m.insert(
                    "seq",
                    RtValue::Int(i64::try_from(r.seq).unwrap_or(i64::MAX)),
                );
                m.insert("actor", RtValue::Str(r.actor));
                m.insert("action", RtValue::Str(r.action));
                m.insert("maintenance", RtValue::Bool(r.maintenance));
                m.insert(
                    "statement_sha256",
                    r.statement_sha256.map_or(RtValue::Null, RtValue::Str),
                );
                m.insert(
                    "idempotency_key",
                    r.idempotency_key.map_or(RtValue::Null, RtValue::Str),
                );
                m.insert("created", ids(r.created));
                m.insert("updated", ids(r.updated));
                m.insert("deleted", ids(r.deleted));
                m.insert(
                    "ids_omitted",
                    RtValue::Int(i64::try_from(r.ids_omitted).unwrap_or(i64::MAX)),
                );
                let opt = |v: Option<String>| v.map_or(RtValue::Null, RtValue::Str);
                m.insert("subject", opt(r.subject));
                m.insert("detail", opt(r.detail));
                m.insert("prev_hash", opt(r.prev_hash));
                m.insert("hash", opt(r.hash));
                m
            })
            .collect())
    }

    /// `memory.auditVerify()`: check the hash chain of the whole trail
    /// (administrators and auditors only). It reads every entry, so it is
    /// not charged to the statement's scan budget.
    async fn call_audit_verify(
        &mut self,
        guard: &Guard,
    ) -> Result<Vec<BTreeMap<&'static str, RtValue>>> {
        if !(guard.scope.admin || guard.scope.auditor) {
            return Err(BambooError::Forbidden(
                "memory.auditVerify is for administrators and auditors".into(),
            ));
        }
        let r = crate::audit::verify(self.raw()).await?;
        let int = |n: u64| RtValue::Int(i64::try_from(n).unwrap_or(i64::MAX));
        let mut m = BTreeMap::new();
        m.insert("partition", RtValue::Str(self.env.partition.clone()));
        m.insert("ok", RtValue::Bool(r.broken.is_none()));
        m.insert("entries", int(r.entries));
        m.insert("verified", int(r.verified));
        m.insert("unchained", int(r.unchained));
        m.insert("head", r.head.map_or(RtValue::Null, RtValue::Str));
        m.insert(
            "starts_after_removed",
            RtValue::Bool(r.starts_after_removed),
        );
        let b = r.broken;
        m.insert(
            "broken_seq",
            b.as_ref().map_or(RtValue::Null, |b| int(b.seq)),
        );
        m.insert(
            "broken_id",
            b.as_ref()
                .and_then(|b| b.id)
                .map_or(RtValue::Null, |i| RtValue::Str(i.as_string())),
        );
        m.insert(
            "broken_at",
            b.as_ref()
                .and_then(|b| b.at)
                .map_or(RtValue::Null, |t| RtValue::Str(format_micros(t))),
        );
        m.insert(
            "reason",
            b.map_or(RtValue::Null, |b| RtValue::Str(b.reason)),
        );
        Ok(vec![m])
    }

    async fn call_suggestion(
        &mut self,
        proc: Procedure,
        a: &[RtValue],
        guard: &Guard,
    ) -> Result<Vec<BTreeMap<&'static str, RtValue>>> {
        use crate::suggest;
        let name = proc.name();
        let id_arg = |v: Option<&RtValue>, what: &str| -> Result<ObjectId> {
            match v {
                Some(RtValue::Str(s)) => ObjectId::parse(s),
                Some(RtValue::Node(n)) if what == "fact" => Ok(n.id),
                _ => Err(type_err(format!("{name} {what} must be an id string"))),
            }
        };
        let scope: ScopeSet = (*guard.scope).clone();
        let cfg = self.env.suggestions.clone();
        let micros = |m: Micros| RtValue::Str(format_micros(m));
        let mut m = BTreeMap::new();
        match proc {
            Procedure::Suggest => {
                let text = match a.first() {
                    Some(RtValue::Str(s)) => s.clone(),
                    _ => return Err(type_err("memory.suggest needs the suggested text")),
                };
                let opts = match a.get(1) {
                    None | Some(RtValue::Null) => BTreeMap::new(),
                    Some(v) => match v.to_value() {
                        Some(Value::Map(m)) => m,
                        _ => return Err(type_err("memory.suggest options must be a map")),
                    },
                };
                let mut about = Vec::new();
                let mut source = None;
                for (k, v) in opts {
                    match (k.as_str(), v) {
                        ("about", Value::List(items)) => {
                            for i in items {
                                match i {
                                    Value::String(s) => about.push(s),
                                    _ => return Err(type_err("`about` must be a list of strings")),
                                }
                            }
                        }
                        ("about", Value::Null) | ("source", Value::Null) => {}
                        ("source", Value::String(s)) => source = Some(s),
                        (k, _) => {
                            return Err(BambooError::InvalidArgument(format!(
                                "memory.suggest option `{k}` is unknown or has the wrong type \
                                 (expected `about` list, `source` string)"
                            )))
                        }
                    }
                }
                let r = suggest::suggest(self.tx()?, &cfg, &scope, &text, about, source).await?;
                m.insert(
                    "id",
                    r.id.map_or(RtValue::Null, |i| RtValue::Str(i.as_string())),
                );
                m.insert("status", RtValue::Str(r.status.into()));
                m.insert("reason", r.reason.map_or(RtValue::Null, RtValue::Str));
                m.insert("expires_at", r.expires_at.map_or(RtValue::Null, micros));
                Ok(vec![m])
            }
            Procedure::Suggestions => {
                let kv = self.kv();
                let held = suggest::list(&kv, &scope, self.env.now).await?;
                Ok(held
                    .into_iter()
                    .map(|s| {
                        let mut m = BTreeMap::new();
                        m.insert("id", RtValue::Str(s.id.as_string()));
                        m.insert("text", RtValue::Str(s.text));
                        m.insert(
                            "about",
                            RtValue::List(s.about.into_iter().map(RtValue::Str).collect()),
                        );
                        m.insert("source", s.source.map_or(RtValue::Null, RtValue::Str));
                        m.insert("owner", RtValue::Str(s.owner));
                        m.insert("created_at", micros(s.created_at));
                        m.insert("expires_at", micros(s.expires_at));
                        m
                    })
                    .collect())
            }
            Procedure::Approve => {
                let sid = id_arg(a.first(), "suggestion_id")?;
                let fact = id_arg(a.get(1), "fact")?;
                let v = suggest::approve(self.tx()?, &cfg, &scope, &sid, &fact).await?;
                m.insert("id", RtValue::Str(v.id.as_string()));
                m.insert("suggestion", RtValue::Str(sid.as_string()));
                m.insert("node", RtValue::Node(Arc::new(v)));
                Ok(vec![m])
            }
            _ => {
                let sid = id_arg(a.first(), "suggestion_id")?;
                let gone = suggest::dismiss(self.tx()?, &scope, &sid).await?;
                m.insert("id", RtValue::Str(sid.as_string()));
                m.insert("dismissed", RtValue::Bool(gone));
                Ok(vec![m])
            }
        }
    }

    // ----- expressions ----------------------------------------------------

    pub fn eval(&self, e: &Expr, row: &Row) -> Result<RtValue> {
        eval(e, row, &self.env.params, self.env.now)
    }
}

/// Evaluate an expression against a row.
pub fn eval(e: &Expr, row: &Row, params: &BTreeMap<String, Value>, now: Micros) -> Result<RtValue> {
    let ev = |x: &Expr| eval(x, row, params, now);
    Ok(match e {
        Expr::Lit(l) => match l {
            Literal::Null => RtValue::Null,
            Literal::Bool(b) => RtValue::Bool(*b),
            Literal::Int(i) => RtValue::Int(*i),
            Literal::Float(f) => RtValue::Float(*f),
            Literal::String(s) => RtValue::Str(s.clone()),
        },
        Expr::Param(p) => RtValue::from_value(
            params
                .get(p)
                .ok_or_else(|| BambooError::InvalidArgument(format!("missing parameter ${p}")))?,
        ),
        Expr::Var(v) => row
            .get(v)
            .cloned()
            .ok_or_else(|| plan_err(format!("variable `{v}` not bound")))?,
        Expr::Prop(base, key) => match ev(base)? {
            RtValue::Node(n) => RtValue::from_value(&vertex_property(&n, key)),
            RtValue::Rel(r) => RtValue::from_value(&edge_property(&r, key)),
            RtValue::Map(m) => m.get(key).cloned().unwrap_or(RtValue::Null),
            RtValue::Null => RtValue::Null,
            other => {
                return Err(type_err(format!(
                    "cannot access `.{key}` on {}",
                    other.type_name()
                )))
            }
        },
        Expr::List(items) => RtValue::List(items.iter().map(ev).collect::<Result<_>>()?),
        Expr::Map(entries) => RtValue::Map(
            entries
                .iter()
                .map(|(k, v)| ev(v).map(|v| (k.clone(), v)))
                .collect::<Result<_>>()?,
        ),
        Expr::Unary(UnOp::Not, x) => match ev(x)? {
            RtValue::Bool(b) => RtValue::Bool(!b),
            RtValue::Null => RtValue::Null,
            other => {
                return Err(type_err(format!(
                    "NOT needs a boolean, got {}",
                    other.type_name()
                )))
            }
        },
        Expr::Unary(UnOp::Neg, x) => match ev(x)? {
            RtValue::Int(i) => RtValue::Int(
                i.checked_neg()
                    .ok_or_else(|| BambooError::InvalidArgument("integer overflow".into()))?,
            ),
            RtValue::Float(f) => RtValue::Float(-f),
            RtValue::Null => RtValue::Null,
            other => return Err(type_err(format!("cannot negate {}", other.type_name()))),
        },
        Expr::IsNull(x, negated) => RtValue::Bool(ev(x)?.is_null() != *negated),
        Expr::Binary(op, a, b) => binary(*op, a, b, &ev)?,
        Expr::Index(base, idx) => match (ev(base)?, ev(idx)?) {
            (RtValue::List(l), RtValue::Int(i)) => {
                let n = l.len() as i64;
                let i = if i < 0 { n + i } else { i };
                if i < 0 || i >= n {
                    RtValue::Null
                } else {
                    l[usize::try_from(i).unwrap_or(0)].clone()
                }
            }
            (RtValue::Map(m), RtValue::Str(k)) => m.get(&k).cloned().unwrap_or(RtValue::Null),
            (RtValue::Node(n), RtValue::Str(k)) => RtValue::from_value(&vertex_property(&n, &k)),
            (RtValue::Null, _) | (_, RtValue::Null) => RtValue::Null,
            (b, i) => {
                return Err(type_err(format!(
                    "cannot index {} with {}",
                    b.type_name(),
                    i.type_name()
                )))
            }
        },
        Expr::Case {
            operand,
            whens,
            else_,
        } => {
            let op = operand.as_ref().map(|o| ev(o)).transpose()?;
            for (w, t) in whens {
                let hit = match &op {
                    Some(o) => cypher_eq(o, &ev(w)?) == Some(true),
                    None => matches!(ev(w)?, RtValue::Bool(true)),
                };
                if hit {
                    return ev(t);
                }
            }
            match else_ {
                Some(x) => ev(x)?,
                None => RtValue::Null,
            }
        }
        Expr::CountStar => {
            return Err(plan_err(
                "count(*) is only valid in RETURN/WITH projections",
            ))
        }
        Expr::Func { name, args, .. } => {
            let vals = args.iter().map(ev).collect::<Result<Vec<_>>>()?;
            func(name, vals, now)?
        }
    })
}

fn binary(op: BinOp, a: &Expr, b: &Expr, ev: &dyn Fn(&Expr) -> Result<RtValue>) -> Result<RtValue> {
    let truth = |v: RtValue| -> Result<Option<bool>> {
        match v {
            RtValue::Bool(b) => Ok(Some(b)),
            RtValue::Null => Ok(None),
            other => Err(type_err(format!(
                "expected boolean, got {}",
                other.type_name()
            ))),
        }
    };
    let from_opt = |o: Option<bool>| o.map(RtValue::Bool).unwrap_or(RtValue::Null);
    match op {
        BinOp::And => {
            let l = truth(ev(a)?)?;
            if l == Some(false) {
                return Ok(RtValue::Bool(false));
            }
            let r = truth(ev(b)?)?;
            return Ok(match (l, r) {
                (_, Some(false)) => RtValue::Bool(false),
                (Some(true), Some(true)) => RtValue::Bool(true),
                _ => RtValue::Null,
            });
        }
        BinOp::Or => {
            let l = truth(ev(a)?)?;
            if l == Some(true) {
                return Ok(RtValue::Bool(true));
            }
            let r = truth(ev(b)?)?;
            return Ok(match (l, r) {
                (_, Some(true)) => RtValue::Bool(true),
                (Some(false), Some(false)) => RtValue::Bool(false),
                _ => RtValue::Null,
            });
        }
        BinOp::Xor => {
            let (l, r) = (truth(ev(a)?)?, truth(ev(b)?)?);
            return Ok(match (l, r) {
                (Some(x), Some(y)) => RtValue::Bool(x != y),
                _ => RtValue::Null,
            });
        }
        _ => {}
    }
    let (l, r) = (ev(a)?, ev(b)?);
    Ok(match op {
        BinOp::Eq => from_opt(cypher_eq(&l, &r)),
        BinOp::Neq => from_opt(cypher_eq(&l, &r).map(|x| !x)),
        BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge => {
            if l.is_null() || r.is_null() {
                RtValue::Null
            } else {
                match cypher_cmp(&l, &r) {
                    // Numbers are always comparable; NaN compares false
                    // with everything (openCypher), not null.
                    None if l.as_f64().is_some() && r.as_f64().is_some() => RtValue::Bool(false),
                    None => RtValue::Null,
                    Some(o) => RtValue::Bool(match op {
                        BinOp::Lt => o.is_lt(),
                        BinOp::Le => o.is_le(),
                        BinOp::Gt => o.is_gt(),
                        _ => o.is_ge(),
                    }),
                }
            }
        }
        BinOp::In => match r {
            RtValue::Null => RtValue::Null,
            RtValue::List(items) => {
                let mut unknown = false;
                for it in &items {
                    match cypher_eq(&l, it) {
                        Some(true) => return Ok(RtValue::Bool(true)),
                        None => unknown = true,
                        Some(false) => {}
                    }
                }
                if unknown {
                    RtValue::Null
                } else {
                    RtValue::Bool(false)
                }
            }
            other => {
                return Err(type_err(format!(
                    "IN needs a list, got {}",
                    other.type_name()
                )))
            }
        },
        BinOp::StartsWith | BinOp::EndsWith | BinOp::Contains => match (&l, &r) {
            (RtValue::Str(x), RtValue::Str(y)) => RtValue::Bool(match op {
                BinOp::StartsWith => x.starts_with(y.as_str()),
                BinOp::EndsWith => x.ends_with(y.as_str()),
                _ => x.contains(y.as_str()),
            }),
            _ => RtValue::Null,
        },
        BinOp::Add => match (l, r) {
            (RtValue::Null, _) | (_, RtValue::Null) => RtValue::Null,
            (RtValue::Int(x), RtValue::Int(y)) => RtValue::Int(
                x.checked_add(y)
                    .ok_or_else(|| BambooError::InvalidArgument("integer overflow".into()))?,
            ),
            (RtValue::Str(x), RtValue::Str(y)) => RtValue::Str(x + &y),
            (RtValue::List(mut x), RtValue::List(y)) => {
                x.extend(y);
                RtValue::List(x)
            }
            (RtValue::List(mut x), y) => {
                x.push(y);
                RtValue::List(x)
            }
            (x, y) => match (x.as_f64(), y.as_f64()) {
                (Some(p), Some(q)) => RtValue::Float(p + q),
                _ => {
                    return Err(type_err(format!(
                        "cannot add {} and {}",
                        x.type_name(),
                        y.type_name()
                    )))
                }
            },
        },
        BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod | BinOp::Pow => {
            if l.is_null() || r.is_null() {
                return Ok(RtValue::Null);
            }
            if let (RtValue::Int(x), RtValue::Int(y), false) = (&l, &r, op == BinOp::Pow) {
                let ovf =
                    || BambooError::InvalidArgument("integer overflow or division by zero".into());
                return Ok(RtValue::Int(match op {
                    BinOp::Sub => x.checked_sub(*y).ok_or_else(ovf)?,
                    BinOp::Mul => x.checked_mul(*y).ok_or_else(ovf)?,
                    BinOp::Div => x.checked_div(*y).ok_or_else(ovf)?,
                    _ => x.checked_rem(*y).ok_or_else(ovf)?,
                }));
            }
            match (l.as_f64(), r.as_f64()) {
                (Some(x), Some(y)) => RtValue::Float(match op {
                    BinOp::Sub => x - y,
                    BinOp::Mul => x * y,
                    BinOp::Div => x / y,
                    BinOp::Mod => x % y,
                    _ => x.powf(y),
                }),
                _ => {
                    return Err(type_err(format!(
                        "arithmetic on {} and {}",
                        l.type_name(),
                        r.type_name()
                    )))
                }
            }
        }
        BinOp::And | BinOp::Or | BinOp::Xor => RtValue::Null,
    })
}

/// `toString()` of a float. `f64`'s `Display` drops the fraction of integral
/// values (`1.0` → `"1"`, indistinguishable from the integer) and never uses
/// an exponent (`1e300` → 301 digits); `Debug` is the shortest round-trip form.
fn float_to_string(f: f64) -> String {
    if f.is_nan() {
        "NaN".into()
    } else if f.is_infinite() {
        if f > 0.0 { "Infinity" } else { "-Infinity" }.into()
    } else {
        format!("{f:?}")
    }
}

fn func(name: &str, a: Vec<RtValue>, now: Micros) -> Result<RtValue> {
    let lname = name.to_ascii_lowercase();
    if bamboo_cypher::ast::AGGREGATES.contains(&lname.as_str()) {
        return Err(plan_err(format!(
            "aggregate {name}() is only valid at the top level of RETURN/WITH"
        )));
    }
    let arg = |i: usize| a.get(i).cloned().unwrap_or(RtValue::Null);
    let need = |n: usize| -> Result<()> {
        if a.len() < n {
            Err(plan_err(format!("{name}() expects {n} argument(s)")))
        } else {
            Ok(())
        }
    };
    Ok(match lname.as_str() {
        "id" | "elementid" => {
            need(1)?;
            match arg(0) {
                RtValue::Node(n) => RtValue::Str(n.id.as_string()),
                RtValue::Rel(r) => RtValue::Str(r.id.as_string()),
                RtValue::Null => RtValue::Null,
                o => {
                    return Err(type_err(format!(
                        "id() needs a node or relationship, got {}",
                        o.type_name()
                    )))
                }
            }
        }
        "labels" => match arg(0) {
            RtValue::Node(n) => RtValue::List(n.labels.iter().cloned().map(RtValue::Str).collect()),
            RtValue::Null => RtValue::Null,
            o => {
                return Err(type_err(format!(
                    "labels() needs a node, got {}",
                    o.type_name()
                )))
            }
        },
        "type" => match arg(0) {
            RtValue::Rel(r) => RtValue::Str(r.rel_type.clone()),
            RtValue::Null => RtValue::Null,
            o => {
                return Err(type_err(format!(
                    "type() needs a relationship, got {}",
                    o.type_name()
                )))
            }
        },
        "properties" => match arg(0) {
            RtValue::Node(n) => RtValue::from_value(&Value::Map(n.properties.clone())),
            RtValue::Rel(r) => RtValue::from_value(&Value::Map(r.properties.clone())),
            RtValue::Map(m) => RtValue::Map(m),
            RtValue::Null => RtValue::Null,
            o => return Err(type_err(format!("properties() got {}", o.type_name()))),
        },
        "keys" => match arg(0) {
            RtValue::Node(n) => {
                RtValue::List(n.properties.keys().cloned().map(RtValue::Str).collect())
            }
            RtValue::Rel(r) => {
                RtValue::List(r.properties.keys().cloned().map(RtValue::Str).collect())
            }
            RtValue::Map(m) => RtValue::List(m.keys().cloned().map(RtValue::Str).collect()),
            RtValue::Null => RtValue::Null,
            o => return Err(type_err(format!("keys() got {}", o.type_name()))),
        },
        "size" | "length" => match arg(0) {
            RtValue::List(l) => RtValue::Int(l.len() as i64),
            RtValue::Str(s) => RtValue::Int(s.chars().count() as i64),
            RtValue::Map(m) => RtValue::Int(m.len() as i64),
            RtValue::Null => RtValue::Null,
            o => return Err(type_err(format!("size() got {}", o.type_name()))),
        },
        "head" => match arg(0) {
            RtValue::List(l) => l.into_iter().next().unwrap_or(RtValue::Null),
            _ => RtValue::Null,
        },
        "last" => match arg(0) {
            RtValue::List(l) => l.into_iter().last().unwrap_or(RtValue::Null),
            _ => RtValue::Null,
        },
        "coalesce" => a
            .into_iter()
            .find(|v| !v.is_null())
            .unwrap_or(RtValue::Null),
        "tolower" | "lower" => match arg(0) {
            RtValue::Str(s) => RtValue::Str(s.to_lowercase()),
            _ => RtValue::Null,
        },
        "toupper" | "upper" => match arg(0) {
            RtValue::Str(s) => RtValue::Str(s.to_uppercase()),
            _ => RtValue::Null,
        },
        "trim" => match arg(0) {
            RtValue::Str(s) => RtValue::Str(s.trim().to_string()),
            _ => RtValue::Null,
        },
        "tostring" => match arg(0) {
            RtValue::Null => RtValue::Null,
            RtValue::Str(s) => RtValue::Str(s),
            RtValue::Int(i) => RtValue::Str(i.to_string()),
            RtValue::Float(f) => RtValue::Str(float_to_string(f)),
            RtValue::Bool(b) => RtValue::Str(b.to_string()),
            o => return Err(type_err(format!("toString() got {}", o.type_name()))),
        },
        "tointeger" => match arg(0) {
            RtValue::Int(i) => RtValue::Int(i),
            // `as i64` would silently saturate (1e30 → i64::MAX).
            RtValue::Float(f) if f.is_finite() => RtValue::Int(
                crate::value::float_as_exact_int(f.trunc())
                    .ok_or_else(|| BambooError::InvalidArgument("integer overflow".into()))?,
            ),
            RtValue::Str(s) => s
                .trim()
                .parse::<i64>()
                .map(RtValue::Int)
                .unwrap_or(RtValue::Null),
            _ => RtValue::Null,
        },
        "tofloat" => match arg(0) {
            RtValue::Int(i) => RtValue::Float(i as f64),
            RtValue::Float(f) => RtValue::Float(f),
            RtValue::Str(s) => s
                .trim()
                .parse::<f64>()
                .map(RtValue::Float)
                .unwrap_or(RtValue::Null),
            _ => RtValue::Null,
        },
        "abs" => match arg(0) {
            RtValue::Int(i) => RtValue::Int(
                i.checked_abs()
                    .ok_or_else(|| BambooError::InvalidArgument("integer overflow".into()))?,
            ),
            RtValue::Float(f) => RtValue::Float(f.abs()),
            _ => RtValue::Null,
        },
        "round" => match arg(0) {
            RtValue::Int(i) => RtValue::Int(i),
            RtValue::Float(f) => RtValue::Float(f.round()),
            _ => RtValue::Null,
        },
        "timestamp" => RtValue::Int(now / 1_000),
        "datetime" => RtValue::Str(format_micros(now)),
        "exists" => RtValue::Bool(!arg(0).is_null()),
        other => return Err(plan_err(format!("unknown function {other}()"))),
    })
}
