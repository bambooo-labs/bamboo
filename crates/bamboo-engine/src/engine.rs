// SPDX-License-Identifier: Elastic-2.0
//! Query engine facade: parse → plan (with the caller's scope injected) →
//! route to the partition writer (writes) or a snapshot/reader (reads) →
//! execute under resource caps → commit atomically with idempotency.

use crate::executor::{ExecEnv, Executor, Store};
use crate::graph::WriteStats;
use crate::graph::{load_schema, Schema};
use crate::kv::KvRead;
use crate::reader::PartitionReader;
use crate::value::RtValue;
use crate::writer::{Begin, PartitionWriter, StoredResult, WriterIdentity};
use bamboo_core::config::{AuditConfig, BambooConfig, EngineConfig};
use bamboo_core::error::{BambooError, Result};
use bamboo_core::model::{now_micros, SchemaEntry, SchemaKind, TemporalFilter, Value};
use bamboo_core::{IdempotencyKey, ScopeSet};
use bamboo_cypher::ast::{AdminCommand, Statement};
use bamboo_cypher::planner::{plan, LogicalPlan, PlanContext, Procedure};
use bamboo_storage::cache::BuiltCache;
use serde::{Deserialize, Serialize};
use slatedb::object_store::ObjectStore;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

/// A Cypher request against one partition.
#[derive(Clone, Debug, Default)]
pub struct QueryRequest {
    pub query: String,
    pub params: BTreeMap<String, Value>,
    /// Target partition (`None` = the engine's only/first partition).
    pub partition: Option<String>,
    pub idempotency_key: Option<String>,
    pub temporal: TemporalFilter,
    /// Read-your-writes barrier for reads served by stateless readers.
    pub min_seq: u64,
    /// The vectors in `params` were made by this engine's embedder: tag
    /// them with its model. Otherwise written vectors are untagged.
    pub server_vectors: bool,
}

/// Result of a Cypher request.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QueryResponse {
    pub partition: String,
    pub columns: Vec<String>,
    pub rows: Vec<Vec<serde_json::Value>>,
    #[serde(default)]
    pub stats: WriteStats,
    /// Commit sequence (writes) or observed sequence (reads).
    pub seq: u64,
    #[serde(default)]
    pub deduplicated: bool,
    #[serde(default)]
    pub writes: bool,
}

/// Roles hosted for one partition in this process.
#[derive(Clone, Default)]
pub struct PartitionHandle {
    pub writer: Option<Arc<PartitionWriter>>,
    pub reader: Option<Arc<PartitionReader>>,
    /// The partition's `VI/` vector index for reads, loaded once per change.
    pub ivf: Arc<crate::ivf::IvfCache>,
}

/// Executes Cypher against the partitions hosted in this process.
#[derive(Clone)]
pub struct Engine {
    cfg: EngineConfig,
    partitions: BTreeMap<String, PartitionHandle>,
    embedder: Option<Arc<dyn crate::embed::Embedder>>,
    /// `[audit]`: retention and how often the inbox is folded.
    audit: AuditConfig,
}

/// Audit inbox objects folded per batch.
const FOLD_BATCH: usize = 500;
/// Audit entries removed per retention batch.
const RETENTION_CHUNK: usize = 2_000;

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("partitions", &self.partitions.keys().collect::<Vec<_>>())
            .finish()
    }
}

/// Parse + plan once to decide routing (used by the gateway).
pub fn classify(query: &str) -> Result<bool> {
    let stmt = bamboo_cypher::parse(query)?;
    Ok(match &stmt {
        Statement::Admin(a) => a.is_write(),
        Statement::Query(q) => q.clauses.iter().any(|c| {
            c.is_write()
                || matches!(c, bamboo_cypher::ast::Clause::Call { name, .. }
                    if Procedure::lookup(name).is_some_and(|p| p.writes()))
        }),
    })
}

/// Roles the engine enforces itself, whoever routed the statement here:
/// read-only callers never write, and auditors may only read the audit
/// trail (`CALL memory.audit ... RETURN ...`).
pub fn check_role(scope: &ScopeSet, stmt: &Statement, writes: bool) -> Result<()> {
    let writes = writes || matches!(stmt, Statement::Admin(a) if a.is_write());
    if scope.read_only && writes {
        return Err(BambooError::Forbidden(
            "this account is read-only: writes are refused".into(),
        ));
    }
    if scope.auditor && !audit_only(stmt) {
        return Err(BambooError::Forbidden(
            "auditors may only read the audit trail (CALL memory.audit ... RETURN ..., \
             CALL memory.auditVerify())"
                .into(),
        ));
    }
    Ok(())
}

/// Is `stmt` nothing but `CALL memory.audit(...) [YIELD ...] [RETURN ...]`?
fn audit_only(stmt: &Statement) -> bool {
    use bamboo_cypher::ast::Clause;
    let Statement::Query(q) = stmt else {
        return false;
    };
    let is_audit = |c: &Clause| {
        matches!(c, Clause::Call { name, .. }
            if matches!(Procedure::lookup(name), Some(Procedure::Audit | Procedure::AuditVerify)))
    };
    match q.clauses.as_slice() {
        [c] => is_audit(c),
        [c, Clause::Return(_)] => is_audit(c),
        _ => false,
    }
}

impl Engine {
    pub fn new(cfg: EngineConfig) -> Self {
        Engine {
            cfg,
            partitions: BTreeMap::new(),
            embedder: None,
            audit: AuditConfig::default(),
        }
    }

    /// Use `[audit]` settings other than the defaults.
    pub fn set_audit_config(&mut self, audit: AuditConfig) {
        self.audit = audit;
    }

    pub fn audit_config(&self) -> &AuditConfig {
        &self.audit
    }

    /// Embed `memory.recall` query text when no query vector is given.
    pub fn set_embedder(&mut self, e: Arc<dyn crate::embed::Embedder>) {
        self.embedder = Some(e);
    }

    pub fn embedder(&self) -> Option<&Arc<dyn crate::embed::Embedder>> {
        self.embedder.as_ref()
    }

    pub fn config(&self) -> &EngineConfig {
        &self.cfg
    }

    pub fn add_writer(&mut self, w: Arc<PartitionWriter>) {
        let name = w.partition().to_string();
        self.partitions.entry(name).or_default().writer = Some(w);
    }

    pub fn add_reader(&mut self, r: Arc<PartitionReader>) {
        let name = r.partition().to_string();
        self.partitions.entry(name).or_default().reader = Some(r);
    }

    pub fn partitions(&self) -> Vec<String> {
        self.partitions.keys().cloned().collect()
    }

    pub fn handle(&self, partition: &str) -> Option<&PartitionHandle> {
        self.partitions.get(partition)
    }

    /// Single-binary mode: one fenced writer per configured partition.
    pub async fn open_writers(
        store: Arc<dyn ObjectStore>,
        cfg: &BambooConfig,
        cache: Option<&BuiltCache>,
        id: WriterIdentity,
        partitions: &[String],
    ) -> Result<Engine> {
        bamboo_storage::lease::ensure_catalog(&store, &cfg.engine.partitions).await?;
        let mut e = Engine::new(cfg.engine.clone());
        e.set_audit_config(cfg.audit.clone());
        for p in partitions {
            let w = PartitionWriter::open(store.clone(), p, &cfg.engine, cache, id.clone()).await?;
            e.add_writer(w);
        }
        Ok(e)
    }

    /// Stateless reader mode for the given partitions.
    pub async fn open_readers(
        store: Arc<dyn ObjectStore>,
        cfg: &BambooConfig,
        cache: Option<&BuiltCache>,
        partitions: &[String],
        wait: Duration,
    ) -> Result<Engine> {
        let mut e = Engine::new(cfg.engine.clone());
        for p in partitions {
            e.add_reader(PartitionReader::open(store.clone(), p, &cfg.engine, cache, wait).await?);
        }
        Ok(e)
    }

    /// Gracefully close every writer and reader.
    pub async fn close(&self) -> Result<()> {
        let mut first_err = None;
        for h in self.partitions.values() {
            if let Some(w) = &h.writer {
                if let Err(e) = w.close().await {
                    first_err.get_or_insert(e);
                }
            }
            if let Some(r) = &h.reader {
                if let Err(e) = r.close().await {
                    first_err.get_or_insert(e);
                }
            }
        }
        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    fn resolve(&self, partition: Option<&str>) -> Result<(String, &PartitionHandle)> {
        let name = match partition {
            Some(p) => p.to_string(),
            None => self
                .partitions
                .keys()
                .next()
                .cloned()
                .ok_or_else(|| BambooError::Unavailable("engine hosts no partitions".into()))?,
        };
        let h = self.partitions.get(&name).ok_or_else(|| {
            BambooError::NotFound(format!("partition `{name}` is not hosted here"))
        })?;
        Ok((name, h))
    }

    /// `scope` with the memberships and inherited teams recorded in the
    /// partition (see [`crate::org`]).
    async fn membership_scope(&self, scope: &ScopeSet, h: &PartitionHandle) -> Result<ScopeSet> {
        if scope.admin {
            return Ok(scope.clone());
        }
        let kv: Arc<dyn KvRead> = match (&h.writer, &h.reader) {
            (Some(w), _) => w.snapshot()?,
            (None, Some(r)) => r.kv(),
            (None, None) => return Ok(scope.clone()),
        };
        crate::org::effective_scope(kv.as_ref(), scope).await
    }

    async fn schema(&self, h: &PartitionHandle) -> Result<Schema> {
        if let Some(w) = &h.writer {
            return Ok(w.schema().await);
        }
        if let Some(r) = &h.reader {
            return load_schema(r.kv().as_ref()).await;
        }
        Err(BambooError::Unavailable("partition has no roles".into()))
    }

    /// Plan `req` for `scope` (exposed for EXPLAIN and tests).
    pub async fn plan(&self, scope: &ScopeSet, req: &QueryRequest) -> Result<LogicalPlan> {
        let (_, h) = self.resolve(req.partition.as_deref())?;
        let scope = &self.membership_scope(scope, h).await?;
        let schema = self.schema(h).await?;
        let stmt = bamboo_cypher::parse(&req.query)?;
        plan(&stmt, &self.plan_context(scope, req, &schema))
    }

    fn plan_context(&self, scope: &ScopeSet, req: &QueryRequest, schema: &Schema) -> PlanContext {
        PlanContext {
            scope: Arc::new(scope.clone()),
            temporal: req.temporal,
            require_params: self.cfg.require_params,
            max_hops: self.cfg.limits.max_hops,
            property_indexes: schema
                .property_indexes()
                .filter_map(|e| {
                    e.properties
                        .first()
                        .map(|p| (e.name.clone(), e.label.clone(), p.clone()))
                })
                .collect(),
        }
    }

    /// Build or retrain the `VI/` vector index of every partition this
    /// process writes, where needed (`force`: wherever there are vectors).
    pub async fn maintain_vector_index(&self, force: bool) -> Result<Vec<crate::ivf::IvfReport>> {
        let model = crate::embed::VectorModel::of(self.embedder.as_deref());
        let mut out = Vec::new();
        for h in self.partitions.values() {
            if let Some(w) = &h.writer {
                out.push(crate::ivf::maintain(w, &self.cfg.vector_index, model, force).await?);
            }
        }
        Ok(out)
    }

    /// Keep the vector index current in the background: check each written
    /// partition at start, then every `check_secs` once enough vectors have
    /// been written since the last check to matter (a tenth of the store,
    /// at least 1,000), so an idle store is never rescanned.
    pub fn spawn_vector_index(self: &Arc<Self>) -> Option<tokio::task::JoinHandle<()>> {
        let cfg = self.cfg.vector_index.clone();
        if !cfg.enabled || self.partitions.values().all(|h| h.writer.is_none()) {
            return None;
        }
        let engine = Arc::downgrade(self);
        Some(tokio::spawn(async move {
            // Per partition: vectors in the store and the write count then.
            let mut last: BTreeMap<String, (u64, u64)> = BTreeMap::new();
            loop {
                let Some(e) = engine.upgrade() else { return };
                let model = crate::embed::VectorModel::of(e.embedder.as_deref());
                for (name, h) in &e.partitions {
                    let Some(w) = &h.writer else { continue };
                    let written = w.vectors_written();
                    if let Some((total, at)) = last.get(name) {
                        if written.saturating_sub(*at) < (total / 10).max(1_000) {
                            continue;
                        }
                    }
                    match crate::ivf::maintain(w, &cfg, model, false).await {
                        Ok(r) => {
                            if r.action == "built" {
                                tracing::info!(
                                    partition = %r.partition,
                                    vectors = r.vectors,
                                    nlist = r.nlist,
                                    "vector index built"
                                );
                            }
                            last.insert(name.clone(), (r.vectors, written));
                        }
                        Err(err) => tracing::warn!(partition = %name, "vector index: {err}"),
                    }
                }
                drop(e);
                tokio::time::sleep(Duration::from_secs(cfg.check_secs.max(1))).await;
            }
        }))
    }

    /// Run consolidation in every partition this process writes, one atomic
    /// write per partition, over memories created since `since`. Returns
    /// the changes per partition (made unless `dry_run`).
    pub async fn consolidate(
        &self,
        since: Option<bamboo_core::model::Micros>,
        dry_run: bool,
    ) -> Result<Vec<(String, Vec<crate::consolidate::Change>)>> {
        let co = &self.cfg.consolidation;
        if !dry_run && !co.enabled {
            return Err(BambooError::Config(
                "consolidation is off ([engine.consolidation] enabled = false)".into(),
            ));
        }
        let model = crate::embed::VectorModel::of(self.embedder.as_deref());
        let mut scope = ScopeSet::new("bamboo");
        scope.admin = true;
        let opts = crate::consolidate::Options {
            similarity: co.similarity,
            neighbours: co.neighbours,
            batch: co.batch,
            since,
        };
        let mut out = Vec::new();
        for (name, h) in &self.partitions {
            let Some(w) = &h.writer else { continue };
            // Plan against committed data, without the write lock: planning
            // scans every fact and searches its neighbours, which can take
            // minutes on a large store. Writes carry on meanwhile.
            let db = w.db();
            let ivf = crate::ivf::IvfSearch::choose(
                h.ivf.current(db.as_ref()).await?.as_deref(),
                &self.cfg.vector_index,
                self.cfg.default_vec_dims,
                model.tag,
            );
            let mut changes = crate::consolidate::plan(
                db.as_ref(),
                &scope,
                &opts,
                self.cfg.default_vec_dims,
                model,
                ivf,
            )
            .await?;
            if !dry_run && !changes.is_empty() {
                // A short transaction: re-check each pair, then apply.
                let mut txn = match w.begin(None).await? {
                    Begin::Fresh(t) => t,
                    Begin::Duplicate(_) => {
                        return Err(BambooError::Internal(
                            "a write without an idempotency key was reported as a duplicate".into(),
                        ))
                    }
                };
                txn.audit = crate::audit::AuditContext::system("consolidate");
                changes = crate::consolidate::still_valid(&txn.tx, &scope, changes).await?;
                crate::consolidate::apply(&mut txn.tx, &scope, &changes).await?;
                w.commit(txn, "{}".into()).await?;
            }
            out.push((name.clone(), changes));
        }
        Ok(out)
    }

    /// While consolidation is enabled, run it every `interval_secs` over
    /// the memories created since the previous run (the newest `batch` at
    /// the first run).
    pub fn spawn_consolidation(self: &Arc<Self>) -> Option<tokio::task::JoinHandle<()>> {
        let co = self.cfg.consolidation.clone();
        if !co.enabled
            || co.interval_secs == 0
            || self.partitions.values().all(|h| h.writer.is_none())
        {
            return None;
        }
        let engine = Arc::downgrade(self);
        Some(tokio::spawn(async move {
            let mut since = None;
            loop {
                tokio::time::sleep(Duration::from_secs(co.interval_secs)).await;
                let Some(e) = engine.upgrade() else { return };
                let started = now_micros();
                match e.consolidate(since, false).await {
                    Ok(done) => {
                        for (partition, changes) in done.iter().filter(|(_, c)| !c.is_empty()) {
                            tracing::info!(%partition, changes = changes.len(), "consolidated memories");
                        }
                        since = Some(started);
                    }
                    Err(err) => tracing::warn!("consolidation: {err}"),
                }
            }
        }))
    }

    /// The writer of the home partition (the first configured partition),
    /// if this process holds it.
    pub fn home_writer(&self) -> Option<&Arc<PartitionWriter>> {
        let home = self.cfg.partitions.first()?;
        self.partitions.get(home)?.writer.as_ref()
    }

    /// Fold the bucket's audit inbox into the home partition's trail: read
    /// pending objects oldest first, commit them as entries in one atomic
    /// batch per [`FOLD_BATCH`], then delete them. A crash after the commit
    /// leaves them in the inbox, and the next fold skips them by id. Does
    /// nothing unless this process writes the home partition. Returns the
    /// number of entries committed.
    pub async fn fold_audit_inbox(&self) -> Result<usize> {
        let Some(w) = self.home_writer() else {
            return Ok(0);
        };
        let inbox = bamboo_storage::audit_inbox::AuditInbox::new(w.store());
        let mut total = 0;
        loop {
            let items = inbox.pending(FOLD_BATCH).await?;
            if items.is_empty() {
                return Ok(total);
            }
            total += w.append_events(&items).await?;
            let names: Vec<String> = items.iter().map(|i| i.name.clone()).collect();
            inbox.remove(&names).await?;
            if items.len() < FOLD_BATCH {
                return Ok(total);
            }
        }
    }

    /// Remove audit entries older than `[audit] retention_days` (none when
    /// it is 0) from every partition this process writes, and their index
    /// keys, in batches of [`RETENTION_CHUNK`] through the fenced writer.
    /// Each batch carries its own `system` entry (`retention`) saying how
    /// many entries it removed, and the first one records where the chain
    /// now starts (`AU/anchor`), so verification still passes. The newest
    /// commit's entries are always kept. Returns the entries removed per
    /// partition.
    pub async fn trim_audit(&self, now: bamboo_core::model::Micros) -> Result<Vec<(String, u64)>> {
        let mut out = Vec::new();
        if self.audit.retention_days == 0 {
            return Ok(out);
        }
        let cutoff = now.saturating_sub(
            i64::from(self.audit.retention_days).saturating_mul(86_400 * 1_000_000),
        );
        for (name, h) in &self.partitions {
            let Some(w) = &h.writer else { continue };
            out.push((name.clone(), trim_partition(w, cutoff).await?));
        }
        Ok(out)
    }

    /// Fold the audit inbox every `[audit] fold_secs` (when this process
    /// writes the home partition) and apply retention every
    /// `retention_check_secs`, starting soon after start-up.
    pub fn spawn_audit(self: &Arc<Self>) -> Option<tokio::task::JoinHandle<()>> {
        if self.partitions.values().all(|h| h.writer.is_none()) {
            return None;
        }
        let engine = Arc::downgrade(self);
        let fold = Duration::from_secs(self.audit.fold_secs.max(1));
        let check = Duration::from_secs(self.audit.retention_check_secs.max(1));
        Some(tokio::spawn(async move {
            let mut next_trim = tokio::time::Instant::now() + fold;
            loop {
                tokio::time::sleep(fold).await;
                let Some(e) = engine.upgrade() else { return };
                match e.fold_audit_inbox().await {
                    Ok(0) => {}
                    Ok(n) => tracing::debug!(events = n, "audit inbox folded"),
                    Err(err) => tracing::warn!("audit inbox: {err}"),
                }
                if tokio::time::Instant::now() >= next_trim {
                    next_trim = tokio::time::Instant::now() + check;
                    match e.trim_audit(now_micros()).await {
                        Ok(done) => {
                            for (partition, n) in done.iter().filter(|(_, n)| *n > 0) {
                                tracing::info!(%partition, removed = n, "audit retention");
                            }
                        }
                        Err(err) => tracing::warn!("audit retention: {err}"),
                    }
                }
            }
        }))
    }

    /// Execute one Cypher statement for `scope`.
    pub async fn execute(&self, scope: &ScopeSet, req: QueryRequest) -> Result<QueryResponse> {
        let (partition, h) = self.resolve(req.partition.as_deref())?;
        // Teams come from the token and from the partition's `MB/` records,
        // read now, so a move between teams applies to the next statement.
        let scope = &self.membership_scope(scope, h).await?;
        let schema = self.schema(h).await?;
        let stmt = bamboo_cypher::parse(&req.query)?;
        let plan = plan(&stmt, &self.plan_context(scope, &req, &schema))?;
        check_role(scope, &stmt, plan.writes)?;
        let mut env = ExecEnv {
            params: req.params.clone(),
            limits: self.cfg.limits.clone(),
            dims: self.cfg.default_vec_dims,
            now: now_micros(),
            embedder: self.embedder.clone(),
            vector_model: crate::embed::VectorModel::of(self.embedder.as_deref()),
            suggestions: self.cfg.suggestions.clone(),
            ivf: None,
            vector_index: self.cfg.vector_index.clone(),
            consolidation: self.cfg.consolidation.clone(),
            server_vectors: req.server_vectors,
        };
        let timeout = Duration::from_millis(self.cfg.limits.timeout_ms.max(1));
        if let Statement::Admin(cmd) = &stmt {
            return self
                .admin(scope, &partition, h, cmd, &schema, &plan, &req)
                .await;
        }
        if plan.writes {
            let w = h.writer.as_ref().ok_or_else(|| {
                BambooError::Unavailable(format!(
                    "this process holds no writer for `{partition}`; route writes to the partition writer"
                ))
            })?;
            let idem = req
                .idempotency_key
                .clone()
                .map(IdempotencyKey::new)
                .transpose()?;
            let mut txn = match w.begin(idem).await? {
                Begin::Duplicate(o) => return Ok(replay(&partition, o)),
                Begin::Fresh(t) => t,
            };
            txn.audit = crate::audit::AuditContext::statement(scope, &req.query);
            // `begin` loaded the index; writes keep it current even while
            // searches are told not to use it.
            env.ivf.clone_from(&txn.tx.ivf);
            let out = {
                let mut ex = Executor::new(Store::Write(&mut txn.tx), &env);
                tokio::time::timeout(timeout, ex.execute(&plan))
                    .await
                    .map_err(|_| BambooError::Timeout(self.cfg.limits.timeout_ms))??
            };
            let stats = txn.tx.stats;
            let rows = to_json_rows(&out.rows);
            let stored = StoredResult {
                columns: out.columns.clone(),
                rows: rows.clone(),
                stats,
            };
            let committed = w.commit(txn, serde_json::to_string(&stored)?).await?;
            return Ok(QueryResponse {
                partition,
                columns: out.columns,
                rows,
                stats,
                seq: committed.seq,
                deduplicated: false,
                writes: true,
            });
        }
        // Read path: one pinned snapshot on the writer, or a stateless reader.
        let (kv, seq): (Arc<dyn KvRead>, u64) = match (&h.writer, &h.reader) {
            (Some(w), _) => (w.snapshot()? as Arc<dyn KvRead>, w.last_seq().await),
            (None, Some(r)) => {
                r.wait_for_seq(req.min_seq, timeout).await?;
                (r.kv(), r.seen_seq())
            }
            (None, None) => return Err(BambooError::Unavailable("partition has no roles".into())),
        };
        if self.cfg.vector_index.enabled {
            // A reader can catch a version switch half-way; scan instead.
            env.ivf = match h.ivf.current(kv.as_ref()).await {
                Ok(s) => s,
                Err(e) => {
                    tracing::warn!(%partition, "vector index unavailable, scanning: {e}");
                    None
                }
            };
        }
        let mut ex = Executor::new(Store::Read(kv.as_ref()), &env);
        let out = tokio::time::timeout(timeout, ex.execute(&plan))
            .await
            .map_err(|_| BambooError::Timeout(self.cfg.limits.timeout_ms))??;
        Ok(QueryResponse {
            partition,
            columns: out.columns,
            rows: to_json_rows(&out.rows),
            stats: WriteStats::default(),
            seq,
            deduplicated: false,
            writes: false,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn admin(
        &self,
        scope: &ScopeSet,
        partition: &str,
        h: &PartitionHandle,
        cmd: &AdminCommand,
        schema: &Schema,
        plan: &LogicalPlan,
        req: &QueryRequest,
    ) -> Result<QueryResponse> {
        let s = |x: &str| serde_json::Value::String(x.to_string());
        let resp = |rows: Vec<Vec<serde_json::Value>>,
                    seq: u64,
                    writes: bool,
                    stats: WriteStats| QueryResponse {
            partition: partition.to_string(),
            columns: plan.columns.clone(),
            rows,
            stats,
            seq,
            deduplicated: false,
            writes,
        };
        match cmd {
            AdminCommand::ShowDatabases => {
                let mut rows = Vec::new();
                for (name, ph) in &self.partitions {
                    let (writer, epoch, seq) = match &ph.writer {
                        Some(w) => (true, w.epoch(), w.last_seq().await),
                        None => (
                            false,
                            0,
                            ph.reader.as_ref().map(|r| r.seen_seq()).unwrap_or(0),
                        ),
                    };
                    rows.push(vec![
                        s(name),
                        serde_json::Value::Bool(writer),
                        epoch.into(),
                        seq.into(),
                    ]);
                }
                Ok(resp(rows, 0, false, WriteStats::default()))
            }
            AdminCommand::ShowIndexes => Ok(resp(
                schema
                    .entries
                    .iter()
                    .map(|e| {
                        vec![
                            s(&e.name),
                            s(e.kind.as_str()),
                            s(&e.label),
                            serde_json::Value::Array(e.properties.iter().map(|p| s(p)).collect()),
                            e.dims
                                .map(serde_json::Value::from)
                                .unwrap_or(serde_json::Value::Null),
                        ]
                    })
                    .collect(),
                0,
                false,
                WriteStats::default(),
            )),
            AdminCommand::ShowProcedures => Ok(resp(
                Procedure::all()
                    .iter()
                    .map(|p| {
                        vec![
                            s(p.name()),
                            s(p.signature()),
                            s(if p.writes() { "WRITE" } else { "READ" }),
                        ]
                    })
                    .collect(),
                0,
                false,
                WriteStats::default(),
            )),
            _ => {
                if !scope.admin {
                    return Err(BambooError::Forbidden(format!(
                        "`{}` may not manage indexes (administrator required)",
                        scope.principal
                    )));
                }
                let w = h.writer.as_ref().ok_or_else(|| {
                    BambooError::Unavailable(format!("no writer for `{partition}` in this process"))
                })?;
                let idem = req
                    .idempotency_key
                    .clone()
                    .map(IdempotencyKey::new)
                    .transpose()?;
                let mut txn = match w.begin(idem).await? {
                    Begin::Duplicate(o) => return Ok(replay(partition, o)),
                    Begin::Fresh(t) => t,
                };
                txn.audit = crate::audit::AuditContext::admin(scope, &req.query);
                let now = txn.tx.now;
                let (name, changed) = match cmd {
                    AdminCommand::CreateIndex {
                        name,
                        if_not_exists,
                        label,
                        property,
                    } => {
                        let name = name.clone().unwrap_or_else(|| {
                            format!("{}_{}", label.to_lowercase(), property.to_lowercase())
                        });
                        let e = SchemaEntry {
                            kind: SchemaKind::Property,
                            name: name.clone(),
                            label: label.clone(),
                            properties: vec![property.clone()],
                            dims: None,
                            created_at: now,
                        };
                        (name, txn.tx.create_index(e, *if_not_exists).await?)
                    }
                    AdminCommand::CreateFulltextIndex {
                        name,
                        if_not_exists,
                        labels,
                        properties,
                    } => {
                        let e = SchemaEntry {
                            kind: SchemaKind::Fulltext,
                            name: name.clone(),
                            label: labels.join("|"),
                            properties: properties.clone(),
                            dims: None,
                            created_at: now,
                        };
                        (name.clone(), txn.tx.create_index(e, *if_not_exists).await?)
                    }
                    AdminCommand::CreateVectorIndex {
                        name,
                        if_not_exists,
                        label,
                        property,
                        dims,
                    } => {
                        let e = SchemaEntry {
                            kind: SchemaKind::Vector,
                            name: name.clone(),
                            label: label.clone(),
                            properties: vec![property.clone()],
                            dims: *dims,
                            created_at: now,
                        };
                        (name.clone(), txn.tx.create_index(e, *if_not_exists).await?)
                    }
                    AdminCommand::DropIndex { name, if_exists } => {
                        let dropped = txn.tx.drop_index(name).await?;
                        if !dropped && !*if_exists {
                            return Err(BambooError::NotFound(format!("index `{name}`")));
                        }
                        (name.clone(), dropped)
                    }
                    _ => return Err(BambooError::Internal("unexpected admin command".into())),
                };
                let stats = txn.tx.stats;
                let rows = vec![vec![s(&name), serde_json::Value::Bool(changed)]];
                let stored = StoredResult {
                    columns: plan.columns.clone(),
                    rows: rows.clone(),
                    stats,
                };
                let c = w.commit(txn, serde_json::to_string(&stored)?).await?;
                Ok(resp(rows, c.seq, true, stats))
            }
        }
    }
}

/// Remove a partition's audit entries older than `cutoff` (see
/// [`Engine::trim_audit`]), finishing any removal a crash interrupted.
async fn trim_partition(w: &PartitionWriter, cutoff: bamboo_core::model::Micros) -> Result<u64> {
    use bamboo_core::keys::K_AUDIT_ANCHOR;
    use bamboo_core::model::{decode_record, encode_record, format_micros, AuditChainPoint};
    let db = w.db();
    let kv: &dyn KvRead = db.as_ref();
    let cut = crate::audit::retention_cut(kv, cutoff).await?;
    let anchor: Option<AuditChainPoint> = match kv.get(K_AUDIT_ANCHOR).await? {
        Some(b) => Some(decode_record(&b)?),
        None => None,
    };
    // Remove up to the newer of the two; record a new anchor only when the
    // cut moves past the old one.
    let (upto, new_anchor) = match (cut, &anchor) {
        (Some(c), Some(a)) if c.seq <= a.seq => (a.seq, None),
        (Some(c), _) => (c.seq, Some(c)),
        (None, Some(a)) => (a.seq, None),
        (None, None) => return Ok(0),
    };
    let mut removed = 0u64;
    let mut new_anchor = new_anchor;
    loop {
        let recs = crate::audit::retention_chunk(kv, upto, RETENTION_CHUNK).await?;
        if recs.is_empty() {
            return Ok(removed);
        }
        let mut txn = match w.begin(None).await? {
            Begin::Fresh(t) => t,
            Begin::Duplicate(_) => {
                return Err(BambooError::Internal(
                    "a write without an idempotency key was reported as a duplicate".into(),
                ))
            }
        };
        txn.audit = crate::audit::AuditContext {
            detail: Some(format!(
                "removed {} audit entries older than {} (commit sequence {upto} and below)",
                recs.len(),
                format_micros(cutoff)
            )),
            ..crate::audit::AuditContext::system("retention")
        };
        for rec in &recs {
            for k in crate::audit::removal_keys(rec)? {
                txn.tx.delete(k);
            }
        }
        if let Some(a) = new_anchor.take() {
            txn.tx.put(K_AUDIT_ANCHOR.to_vec(), encode_record(&a)?);
        }
        w.commit(txn, "{}".into()).await?;
        removed += recs.len() as u64;
    }
}

fn to_json_rows(rows: &[Vec<RtValue>]) -> Vec<Vec<serde_json::Value>> {
    rows.iter()
        .map(|r| r.iter().map(RtValue::to_json).collect())
        .collect()
}

fn replay(partition: &str, o: crate::writer::CommitOutcome) -> QueryResponse {
    let stored: StoredResult = serde_json::from_str(&o.result_json).unwrap_or_default();
    QueryResponse {
        partition: partition.to_string(),
        columns: stored.columns,
        rows: stored.rows,
        stats: stored.stats,
        seq: o.seq,
        deduplicated: true,
        writes: true,
    }
}
