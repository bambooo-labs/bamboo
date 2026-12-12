// SPDX-License-Identifier: Elastic-2.0
//! Query engine facade: parse → plan (with the caller's scope injected) →
//! route to the partition writer (writes) or a snapshot/reader (reads) →
//! execute under resource caps → commit atomically with idempotency.

use crate::executor::{ExecEnv, Executor, Store};
use crate::graph::{load_schema, Schema};
use crate::graph::{GraphTx, WriteStats};
use crate::kv::KvRead;
use crate::reader::PartitionReader;
use crate::value::RtValue;
use crate::writer::{Begin, PartitionWriter, StoredResult, WriterIdentity};
use bamboo_core::config::{BambooConfig, EngineConfig};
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
    /// Restricted memories the statement read by id (see
    /// [`crate::share`]); the gateway logs each read.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub restricted: Vec<String>,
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
    /// `[audit]`: retention and how often security events are taken in.
    audit: bamboo_core::config::AuditConfig,
    partitions: BTreeMap<String, PartitionHandle>,
    embedder: Option<Arc<dyn crate::embed::Embedder>>,
}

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
            "auditors may only read and verify the audit trail (CALL memory.audit ... or memory.auditVerify() ... RETURN ...)".into(),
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
            audit: bamboo_core::config::AuditConfig::default(),
            partitions: BTreeMap::new(),
            embedder: None,
        }
    }

    /// Use `[audit]` settings other than the defaults.
    pub fn set_audit(&mut self, audit: bamboo_core::config::AuditConfig) {
        self.audit = audit;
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
        e.set_audit(cfg.audit.clone());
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
        e.set_audit(cfg.audit.clone());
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
    /// partition (see [`crate::org`]), and the memories shared with the
    /// caller (see [`crate::share`]). Shares are always read here, never
    /// taken from the caller.
    async fn membership_scope(&self, scope: &ScopeSet, h: &PartitionHandle) -> Result<ScopeSet> {
        let kv: Arc<dyn KvRead> = match (&h.writer, &h.reader) {
            (Some(w), _) => w.snapshot()?,
            (None, Some(r)) => r.kv(),
            (None, None) => {
                let mut s = scope.clone();
                s.shared.clear();
                return Ok(s);
            }
        };
        let mut s = crate::org::effective_scope(kv.as_ref(), scope).await?;
        s.shared = crate::share::shared_with(kv.as_ref(), &s.principal).await?;
        Ok(s)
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

    /// Compare the facts a statement created with their nearest memories
    /// (see [`crate::consolidate::check_on_write`]) and record what it
    /// finds in the same write. Bounded by `check_neighbours`, the scan
    /// limit and `left` (what remains of the statement's timeout). All of
    /// its changes are recorded or none: a failure is logged, undone and
    /// never fails the write.
    async fn check_on_write(
        &self,
        tx: &mut GraphTx,
        scope: &ScopeSet,
        env: &ExecEnv,
        left: Duration,
    ) {
        let co = &self.cfg.consolidation;
        if !co.check_on_write || co.check_neighbours == 0 {
            return;
        }
        let created = tx.created_vertices();
        if created.is_empty() || left.is_zero() {
            return;
        }
        let opts = crate::consolidate::WriteCheck {
            similarity: co.similarity,
            neighbours: co.check_neighbours,
            max_keys: self.cfg.limits.max_scanned_keys,
        };
        let found = tokio::time::timeout(
            left,
            crate::consolidate::check_on_write(
                &*tx,
                scope,
                &created,
                &opts,
                env.dims,
                env.vector_model,
                env.ivf_search(),
            ),
        )
        .await;
        let changes = match found {
            Ok(Ok(c)) => c,
            Ok(Err(e)) => {
                tracing::warn!("check on write skipped: {e}");
                return;
            }
            Err(_) => {
                tracing::warn!("check on write skipped: timed out");
                return;
            }
        };
        if changes.is_empty() {
            return;
        }
        let saved = tx.checkpoint();
        if let Err(e) = crate::consolidate::apply(tx, scope, &changes).await {
            tx.rollback(saved);
            tracing::warn!("check on write not recorded: {e}");
        }
    }

    /// Take up to `max` pending security events from `inbox` into the
    /// audit trail of the home partition (the first configured one), when
    /// this process writes it. Each event keeps the id it has in the inbox,
    /// and a `TX/` record per event keeps a retried fold from adding it
    /// twice; inbox objects are deleted only after the commit is durable.
    /// Returns the number of events added.
    pub async fn fold_audit_inbox(
        &self,
        inbox: &bamboo_storage::audit_inbox::AuditInbox,
        max: usize,
    ) -> Result<usize> {
        let Some(w) = self
            .cfg
            .partitions
            .first()
            .and_then(|p| self.partitions.get(p))
            .and_then(|h| h.writer.clone())
        else {
            return Ok(0);
        };
        let items = inbox.pending(max).await?;
        if items.is_empty() {
            return Ok(0);
        }
        let db = w.db();
        let mut events = Vec::with_capacity(items.len());
        let mut marks = Vec::with_capacity(items.len());
        let mut names = Vec::with_capacity(items.len());
        for it in items {
            names.push(it.name.clone());
            let mark = bamboo_core::IdempotencyKey::new(format!(
                "{}{}",
                crate::audit::INBOX_MARK_PREFIX,
                it.id.as_string()
            ))?;
            let key = bamboo_core::keys::Key::Tx(mark.clone()).encode()?;
            if KvRead::get(db.as_ref(), &key).await?.is_some() {
                continue;
            }
            let event = it.event.unwrap_or_else(|| {
                bamboo_core::model::AuditEvent::new(crate::audit::SYSTEM_ACTOR, "inbox_unreadable")
                    .detail(format!("audit inbox object {} could not be read", it.name))
            });
            events.push((it.id, event));
            marks.push(mark);
        }
        if !events.is_empty() {
            w.commit_audit(&[], &marks, |seq, at, head| {
                crate::audit::event_entries(&events, seq, at, head)
            })
            .await?;
        }
        inbox.remove(&names).await?;
        Ok(events.len())
    }

    /// Delete audit entries older than `[audit] retention_days`
    /// (0 keeps everything) in every partition this process writes, in
    /// batches of at most 5,000 entries, each recorded by an
    /// `audit_retention` entry. Returns the number of entries removed.
    pub async fn apply_audit_retention(&self, now: bamboo_core::model::Micros) -> Result<u64> {
        const BATCH: usize = 5_000;
        let days = i64::from(self.audit.retention_days);
        if days == 0 {
            return Ok(0);
        }
        let cutoff = now.saturating_sub(days.saturating_mul(86_400_000_000));
        let mut removed = 0u64;
        for h in self.partitions.values() {
            let Some(w) = &h.writer else { continue };
            loop {
                let db = w.db();
                let keys =
                    crate::audit::expired(db.as_ref(), w.last_seq().await, cutoff, BATCH).await?;
                let n = keys
                    .iter()
                    .filter(|k| k.starts_with(bamboo_core::keys::P_AUDIT_TIME))
                    .count();
                if n == 0 {
                    break;
                }
                let detail = format!(
                    "removed {n} entries older than {} ({days}-day retention)",
                    bamboo_core::model::format_micros(cutoff)
                );
                w.commit_audit(&keys, &[], |seq, at, head| {
                    let mut ev = bamboo_core::model::AuditEvent::new(
                        crate::audit::SYSTEM_ACTOR,
                        "audit_retention",
                    )
                    .detail(detail);
                    ev.at = at;
                    crate::audit::event_entries(
                        &[(bamboo_core::ObjectId::new(), ev)],
                        seq,
                        at,
                        head,
                    )
                })
                .await?;
                removed += n as u64;
                if n < BATCH {
                    break;
                }
            }
        }
        Ok(removed)
    }

    /// Check the hash chain of a partition's audit trail
    /// ([`crate::audit::verify`]).
    pub async fn verify_audit(
        &self,
        partition: Option<&str>,
    ) -> Result<crate::audit::VerifyReport> {
        let (_, h) = self.resolve(partition)?;
        let kv: Arc<dyn KvRead> = match (&h.writer, &h.reader) {
            (Some(w), _) => w.snapshot()?,
            (None, Some(r)) => r.kv(),
            (None, None) => return Err(BambooError::Unavailable("partition has no roles".into())),
        };
        crate::audit::verify(kv.as_ref()).await
    }

    /// Run the audit trail's background work while this process writes:
    /// take in security events from `inbox` every `inbox_poll_ms`, and
    /// apply retention at start and then hourly.
    pub fn spawn_audit(
        self: &Arc<Self>,
        inbox: Option<bamboo_storage::audit_inbox::AuditInbox>,
    ) -> Option<tokio::task::JoinHandle<()>> {
        if self.partitions.values().all(|h| h.writer.is_none()) {
            return None;
        }
        let poll = Duration::from_millis(self.audit.inbox_poll_ms.max(1));
        let engine = Arc::downgrade(self);
        Some(tokio::spawn(async move {
            let mut next_retention = std::time::Instant::now();
            loop {
                let Some(e) = engine.upgrade() else { return };
                if let Some(inbox) = &inbox {
                    loop {
                        match e.fold_audit_inbox(inbox, 256).await {
                            Ok(256) => continue,
                            Ok(_) => break,
                            Err(err) => {
                                tracing::warn!("audit inbox: {err}");
                                break;
                            }
                        }
                    }
                }
                if std::time::Instant::now() >= next_retention {
                    match e.apply_audit_retention(now_micros()).await {
                        Ok(n) if n > 0 => {
                            tracing::info!(entries = n, "audit retention removed old entries")
                        }
                        Ok(_) => {}
                        Err(err) => tracing::warn!("audit retention: {err}"),
                    }
                    next_retention = std::time::Instant::now() + Duration::from_secs(3600);
                }
                drop(e);
                tokio::time::sleep(poll).await;
            }
        }))
    }

    /// Execute one Cypher statement for `scope`.
    pub async fn execute(&self, scope: &ScopeSet, req: QueryRequest) -> Result<QueryResponse> {
        if req
            .idempotency_key
            .as_deref()
            .is_some_and(|k| k.starts_with(crate::audit::INBOX_MARK_PREFIX))
        {
            return Err(BambooError::InvalidIdempotencyKey(format!(
                "idempotency keys starting with `{}` are reserved",
                crate::audit::INBOX_MARK_PREFIX
            )));
        }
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
            organisation_mode: self.cfg.organisation_mode,
            partition: partition.clone(),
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
                Begin::Duplicate(o) => return self.replay(scope, &partition, w, o).await,
                Begin::Fresh(t) => t,
            };
            // Shares read before the writer lock may be stale (an unshare
            // can commit while this statement waits): read them again
            // inside the transaction, and re-plan if they changed.
            let fresh = crate::share::shared_with(&txn.tx, &scope.principal).await?;
            // The scope with the shares read under the lock, for the check
            // on write as well as the plan.
            let mut current = scope.clone();
            let plan = if fresh == scope.shared {
                plan
            } else {
                current.shared = fresh;
                bamboo_cypher::planner::plan(&stmt, &self.plan_context(&current, &req, &schema))?
            };
            txn.audit = crate::audit::AuditContext::statement(scope, &req.query);
            txn.tx.actor.clone_from(&txn.audit.actor);
            // `begin` loaded the index; writes keep it current even while
            // searches are told not to use it.
            env.ivf.clone_from(&txn.tx.ivf);
            let started = std::time::Instant::now();
            let (out, action) = {
                let mut ex = Executor::new(Store::Write(&mut txn.tx), &env);
                let out = tokio::time::timeout(timeout, ex.execute(&plan))
                    .await
                    .map_err(|_| BambooError::Timeout(self.cfg.limits.timeout_ms))??;
                (out, ex.audit_action())
            };
            // The check gets only the time the statement has left.
            self.check_on_write(
                &mut txn.tx,
                &current,
                &env,
                timeout.saturating_sub(started.elapsed()),
            )
            .await;
            if let Some(a) = action {
                // `share`, `unshare`, `restrict`, `unrestrict`.
                txn.audit.action = a.into();
            }
            let stats = txn.tx.stats;
            let rows = to_json_rows(&out.rows);
            let stored = StoredResult {
                columns: out.columns.clone(),
                rows: rows.clone(),
                stats,
                actor: Some(scope.principal.clone()),
                restricted: ids(&out.restricted),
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
                restricted: ids(&out.restricted),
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
            restricted: ids(&out.restricted),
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
            restricted: Vec::new(),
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
                    Begin::Duplicate(o) => return self.replay(scope, partition, w, o).await,
                    Begin::Fresh(t) => t,
                };
                txn.audit = crate::audit::AuditContext::admin(scope, &req.query);
                txn.tx.actor.clone_from(&txn.audit.actor);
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
                    actor: Some(scope.principal.clone()),
                    restricted: Vec::new(),
                };
                let c = w.commit(txn, serde_json::to_string(&stored)?).await?;
                Ok(resp(rows, c.seq, true, stats))
            }
        }
    }
}

fn to_json_rows(rows: &[Vec<RtValue>]) -> Vec<Vec<serde_json::Value>> {
    rows.iter()
        .map(|r| r.iter().map(RtValue::to_json).collect())
        .collect()
}

impl Engine {
    /// The stored result of an idempotent retry. Only the principal who
    /// ran the statement may replay it, and only while they may still
    /// read every restricted memory it read; those reads are reported
    /// again, so the gateway logs them again.
    async fn replay(
        &self,
        scope: &ScopeSet,
        partition: &str,
        w: &PartitionWriter,
        o: crate::writer::CommitOutcome,
    ) -> Result<QueryResponse> {
        let stored: StoredResult = serde_json::from_str(&o.result_json).unwrap_or_default();
        if stored.actor.as_ref().is_some_and(|a| *a != scope.principal) {
            return Err(BambooError::Forbidden(
                "this idempotency key was used by another principal".into(),
            ));
        }
        if !stored.restricted.is_empty() {
            let kv = w.snapshot()?;
            let mut now = scope.clone();
            now.shared = crate::share::shared_with(kv.as_ref(), &scope.principal).await?;
            for id in &stored.restricted {
                let id = bamboo_core::ObjectId::parse(id)?;
                // A memory deleted since cannot be read again either way.
                if let Some(v) = crate::graph::get_vertex(kv.as_ref(), &id).await? {
                    if !now.can_open(&v) {
                        return Err(BambooError::Forbidden(format!(
                            "the stored result holds memory {id}, which `{}` may no longer read",
                            scope.principal
                        )));
                    }
                }
            }
        }
        Ok(QueryResponse {
            partition: partition.to_string(),
            columns: stored.columns,
            rows: stored.rows,
            stats: stored.stats,
            seq: o.seq,
            deduplicated: true,
            writes: true,
            restricted: stored.restricted,
        })
    }
}

fn ids(v: &[bamboo_core::ObjectId]) -> Vec<String> {
    v.iter().map(bamboo_core::ObjectId::as_string).collect()
}
