// SPDX-License-Identifier: Elastic-2.0
//! The fenced single Partition Writer.
//!
//! * One writer per partition, guarded by a lease (`_catalog/leases/`) and by
//!   SlateDB's own manifest writer epoch.
//! * Statements are serialised through one mutex: each builds a [`GraphTx`]
//!   whose overlay — data, every index and the `TX/` idempotency record — is
//!   committed as **one** SlateDB `WriteBatch`.
//! * A commit is acknowledged only after SlateDB reports the batch durable in
//!   the object store; timeouts surface as [`BambooError::OutcomeUnknown`] so
//!   clients retry with the same idempotency key.
//! * Every committed batch also carries its `AU/` audit entry
//!   ([`crate::audit`]), so the trail and the change land together or not at
//!   all.
//! * Each commit carries an explicit, strictly increasing sequence number, so
//!   the `TX/` record stores the exact `seq` of its own batch and readers can
//!   use it as a read-your-writes barrier.

use crate::audit::{AuditContext, AuditCounts};
use crate::graph::{
    default_schema, fts_version, fulltext_rebuild, load_schema, GraphTx, Schema, WriteStats,
    REBUILD_CHUNK,
};
use crate::kv::KvRead;
use bamboo_core::config::EngineConfig;
use bamboo_core::error::{BambooError, Result};
use bamboo_core::keys::Key;
use bamboo_core::model::{
    decode_record, encode_record, encode_seq, now_micros, Micros, PartitionMeta, TxOutcomeRecord,
    TxStatus, FORMAT_VERSION,
};
use bamboo_core::IdempotencyKey;
use bamboo_storage::cache::BuiltCache;
use bamboo_storage::db::{map_slate_err, open_writer, DbOptions};
use bamboo_storage::lease::{LeaseKeeper, LeaseManager};
use slatedb::config::WriteOptions;
use slatedb::object_store::ObjectStore;
use slatedb::{Db, DbSnapshot, WriteBatch};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, OwnedMutexGuard};

/// How a writer identifies itself.
#[derive(Clone, Debug)]
pub struct WriterIdentity {
    /// Unique per process (e.g. `hostname-pid-uuid`).
    pub holder: String,
    /// gRPC endpoint advertised in the lease for writer discovery.
    pub endpoint: String,
    /// How long to wait for a predecessor's lease to expire.
    pub lease_wait: Duration,
}

impl WriterIdentity {
    pub fn local() -> Self {
        WriterIdentity {
            holder: format!("writer-{}-{}", std::process::id(), uuid::Uuid::now_v7()),
            endpoint: String::new(),
            lease_wait: Duration::from_secs(30),
        }
    }
}

/// Result of a committed (or deduplicated) statement.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CommitOutcome {
    pub partition: String,
    pub seq: u64,
    pub committed_at: Micros,
    /// `true` when an earlier commit with the same idempotency key was replayed.
    pub deduplicated: bool,
    pub result_json: String,
    pub stats: WriteStats,
}

struct WriterState {
    schema: Schema,
    last_seq: u64,
    /// Hash of the newest audit entry, which the next one points back to.
    audit_head: Option<String>,
}

/// An open statement holding the writer mutex.
pub struct WriteTxn {
    _guard: OwnedMutexGuard<WriterState>,
    pub tx: GraphTx,
    idem: Option<IdempotencyKey>,
    /// Who is writing and why, recorded in the batch's `AU/` entry.
    pub audit: AuditContext,
}

impl std::fmt::Debug for WriteTxn {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WriteTxn")
            .field("tx", &self.tx)
            .field("idem", &self.idem)
            .finish()
    }
}

/// Either a fresh transaction or the replayed outcome of an earlier one.
#[derive(Debug)]
pub enum Begin {
    Fresh(Box<WriteTxn>),
    Duplicate(CommitOutcome),
}

/// The fenced partition writer.
pub struct PartitionWriter {
    partition: String,
    db: Arc<Db>,
    keeper: Option<Arc<LeaseKeeper>>,
    state: Arc<Mutex<WriterState>>,
    cfg: EngineConfig,
    epoch: u64,
    /// The `VI/` index, which every write keeps current.
    ivf: crate::ivf::IvfCache,
    /// Vectors committed since this writer opened.
    vectors_written: std::sync::atomic::AtomicU64,
}

impl std::fmt::Debug for PartitionWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PartitionWriter")
            .field("partition", &self.partition)
            .field("epoch", &self.epoch)
            .finish()
    }
}

fn db_options(cfg: &EngineConfig) -> DbOptions {
    DbOptions {
        wal_flush_ms: cfg.wal_flush_ms,
        manifest_poll_ms: cfg.manifest_poll_ms,
        embedded_compactor: cfg.embedded_compactor,
    }
}

impl PartitionWriter {
    /// Acquire the partition lease (waiting for a predecessor to expire), open
    /// SlateDB (fencing any zombie at the manifest layer) and bootstrap
    /// `CAT/meta` plus the default schema.
    pub async fn open(
        store: Arc<dyn ObjectStore>,
        partition: &str,
        cfg: &EngineConfig,
        cache: Option<&BuiltCache>,
        id: WriterIdentity,
    ) -> Result<Arc<Self>> {
        let leases = LeaseManager::new(store.clone(), cfg.lease_ttl_ms);
        let lease = leases
            .acquire_with_wait(partition, &id.holder, &id.endpoint, id.lease_wait)
            .await?;
        let epoch = lease.epoch();
        let keeper = LeaseKeeper::start(leases, lease);
        match Self::open_db(store, partition, cfg, cache, epoch, Some(keeper.clone())).await {
            Ok(w) => Ok(w),
            Err(e) => {
                let _ = keeper.release().await;
                Err(e)
            }
        }
    }

    async fn open_db(
        store: Arc<dyn ObjectStore>,
        partition: &str,
        cfg: &EngineConfig,
        cache: Option<&BuiltCache>,
        epoch: u64,
        keeper: Option<Arc<LeaseKeeper>>,
    ) -> Result<Arc<Self>> {
        let db = Arc::new(open_writer(store, partition, &db_options(cfg), cache).await?);
        let kv: &dyn KvRead = db.as_ref();
        let now = now_micros();
        let meta = match kv.get(&Key::CatalogMeta.encode()?).await? {
            Some(b) => {
                let m: PartitionMeta = decode_record(&b)?;
                if m.format_version > FORMAT_VERSION {
                    return Err(BambooError::Config(format!(
                        "partition `{partition}` has format version {} (this binary supports {FORMAT_VERSION})",
                        m.format_version
                    )));
                }
                if m.writer_epoch > epoch {
                    return Err(BambooError::Fenced(format!(
                        "partition `{partition}` already written at epoch {} > lease epoch {epoch}",
                        m.writer_epoch
                    )));
                }
                m
            }
            None => PartitionMeta {
                format_version: FORMAT_VERSION,
                writer_epoch: 0,
                partition: partition.to_string(),
            },
        };
        let mut schema = load_schema(kv).await?;
        let meta = PartitionMeta {
            writer_epoch: epoch,
            format_version: FORMAT_VERSION,
            ..meta
        };
        // Bring the keyword index up to the current text analysis. Record the
        // current format first, so older writers refuse the partition before
        // any upgraded entry exists; then rebuild in bounded batches (or
        // finish the cleanup of an interrupted rebuild).
        if fts_version(kv).await? < bamboo_index::tokenizer::TOKEN_VERSION {
            let mut first = WriteBatch::new();
            first.put(Key::CatalogMeta.encode()?, encode_record(&meta)?);
            let handle = db.write(first).await.map_err(map_slate_err)?;
            handle.await_durable().await.map_err(map_slate_err)?;
        }
        let started = std::time::Instant::now();
        if let Some(r) = fulltext_rebuild(&db, REBUILD_CHUNK).await? {
            tracing::info!(
                partition,
                from_version = r.from_version,
                documents = r.documents,
                batches = r.batches,
                elapsed_ms = started.elapsed().as_millis() as u64,
                "rebuilt keyword index for the current text analysis"
            );
        }
        let mut batch = WriteBatch::new();
        batch.put(Key::CatalogMeta.encode()?, encode_record(&meta)?);
        if schema.entries.is_empty() {
            for e in default_schema(now, cfg.default_vec_dims) {
                batch.put(
                    Key::Schema {
                        kind: e.kind,
                        name: e.name.clone(),
                    }
                    .encode()?,
                    encode_record(&e)?,
                );
                schema.entries.push(e);
            }
        }
        let handle = db.write(batch).await.map_err(map_slate_err)?;
        handle.await_durable().await.map_err(map_slate_err)?;
        // Record the starting sequence in `CAT/seq` under an explicit seqnum,
        // so every seq this writer ever reports is visible to readers' barrier.
        let start_seq = handle.seqnum() + 1;
        let mut marker = WriteBatch::new();
        marker.put(Key::CatalogSeq.encode()?, encode_seq(start_seq));
        let handle = db
            .write_with_options(marker, &WriteOptions { seqnum: start_seq })
            .await
            .map_err(map_slate_err)?;
        handle.await_durable().await.map_err(map_slate_err)?;
        let audit_head = crate::audit::head(db.as_ref()).await?;
        Ok(Arc::new(PartitionWriter {
            partition: partition.to_string(),
            db,
            keeper,
            state: Arc::new(Mutex::new(WriterState {
                schema,
                last_seq: handle.seqnum(),
                audit_head,
            })),
            cfg: cfg.clone(),
            epoch,
            ivf: crate::ivf::IvfCache::default(),
            vectors_written: std::sync::atomic::AtomicU64::new(0),
        }))
    }

    pub fn partition(&self) -> &str {
        &self.partition
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn config(&self) -> &EngineConfig {
        &self.cfg
    }

    /// The underlying SlateDB handle (latest state, including the memtable).
    pub fn db(&self) -> Arc<Db> {
        self.db.clone()
    }

    /// A consistent point-in-time snapshot for read-only statements.
    pub fn snapshot(&self) -> Result<Arc<DbSnapshot>> {
        self.db.snapshot().map_err(map_slate_err)
    }

    /// Highest sequence number committed by this writer.
    pub async fn last_seq(&self) -> u64 {
        self.state.lock().await.last_seq
    }

    /// Current schema.
    pub async fn schema(&self) -> Schema {
        self.state.lock().await.schema.clone()
    }

    fn check_lease(&self) -> Result<()> {
        match &self.keeper {
            Some(k) => k.check(),
            None => Ok(()),
        }
    }

    /// Start a statement. If `idem` names an unexpired committed transaction,
    /// its recorded outcome is returned instead (after making sure it is
    /// durable) and nothing is re-applied.
    pub async fn begin(&self, idem: Option<IdempotencyKey>) -> Result<Begin> {
        self.check_lease()?;
        let guard = self.state.clone().lock_owned().await;
        self.check_lease()?;
        let now = now_micros();
        if let Some(k) = &idem {
            let kv: &dyn KvRead = self.db.as_ref();
            if let Some(b) = kv.get(&Key::Tx(k.clone()).encode()?).await? {
                let rec: TxOutcomeRecord = decode_record(&b)?;
                if rec.expires_at > now {
                    drop(guard);
                    // The original may still be in flight; only report it once durable.
                    self.db.flush().await.map_err(|e| match map_slate_err(e) {
                        BambooError::Fenced(m) => BambooError::Fenced(m),
                        other => BambooError::OutcomeUnknown(other.to_string()),
                    })?;
                    let stats = serde_json::from_str::<StoredResult>(&rec.result_json)
                        .map(|r| r.stats)
                        .unwrap_or_default();
                    return Ok(Begin::Duplicate(CommitOutcome {
                        partition: self.partition.clone(),
                        seq: rec.seq,
                        committed_at: rec.committed_at,
                        deduplicated: true,
                        result_json: rec.result_json,
                        stats,
                    }));
                }
            }
        }
        let mut tx = GraphTx::new(
            self.db.clone() as Arc<dyn KvRead>,
            guard.schema.clone(),
            self.cfg.default_vec_dims,
            now,
        );
        // Under the write lock, so no build step can change it meanwhile.
        tx.ivf = self.ivf.current(self.db.as_ref()).await?;
        Ok(Begin::Fresh(Box::new(WriteTxn {
            _guard: guard,
            tx,
            idem,
            audit: AuditContext::default(),
        })))
    }

    /// Commit a statement atomically and wait for durability.
    ///
    /// `result_json` is stored in the `TX/` record and replayed verbatim to
    /// retries carrying the same idempotency key.
    pub async fn commit(&self, txn: Box<WriteTxn>, result_json: String) -> Result<CommitOutcome> {
        let WriteTxn {
            _guard: mut guard,
            tx,
            idem,
            audit,
        } = *txn;
        self.check_lease()?;
        let stats = tx.stats;
        let committed_at = tx.now;
        if tx.is_empty() && idem.is_none() {
            return Ok(CommitOutcome {
                partition: self.partition.clone(),
                seq: guard.last_seq,
                committed_at,
                deduplicated: false,
                result_json,
                stats,
            });
        }
        let seq = guard.last_seq + 1;
        let schema = tx.schema.clone();
        let vectors_written = tx.vectors_written;
        let mut batch = WriteBatch::new();
        // Visible-commit marker for readers' `min_seq` barrier (same batch, same seq).
        batch.put(Key::CatalogSeq.encode()?, encode_seq(seq));
        let (pending, objects) = tx.into_parts();
        let mut audit_head = guard.audit_head.clone();
        let audit_entries = crate::audit::entries(
            &pending,
            &objects,
            &audit,
            seq,
            committed_at,
            idem.as_ref().map(|k| k.as_str().to_string()),
            AuditCounts {
                nodes_created: stats.nodes_created,
                nodes_deleted: stats.nodes_deleted,
                relationships_created: stats.relationships_created,
                relationships_deleted: stats.relationships_deleted,
                properties_set: stats.properties_set,
            },
            &mut audit_head,
        )?;
        for (k, v) in &audit_entries {
            batch.put(k, v);
        }
        for (k, v) in pending {
            match v {
                Some(v) => batch.put(&k, &v),
                None => batch.delete(&k),
            }
        }
        if let Some(k) = &idem {
            let rec = TxOutcomeRecord {
                status: TxStatus::Committed,
                seq,
                committed_at,
                expires_at: committed_at
                    + i64::try_from(self.cfg.tx_ttl_secs)
                        .unwrap_or(i64::MAX / 2_000_000)
                        .saturating_mul(1_000_000),
                result_json: result_json.clone(),
            };
            batch.put(Key::Tx(k.clone()).encode()?, encode_record(&rec)?);
        }
        // Explicit, strictly increasing seq so the TX/ record names its own batch.
        let write_opts = WriteOptions { seqnum: seq };
        let handle = self
            .db
            .write_with_options(batch, &write_opts)
            .await
            .map_err(map_slate_err)?;
        guard.last_seq = handle.seqnum();
        guard.schema = schema;
        guard.audit_head = audit_head;
        drop(guard);
        self.vectors_written
            .fetch_add(vectors_written, std::sync::atomic::Ordering::Relaxed);
        let timeout = Duration::from_millis(self.cfg.durability_timeout_ms.max(1));
        match tokio::time::timeout(timeout, handle.await_durable()).await {
            Ok(Ok(())) => Ok(CommitOutcome {
                partition: self.partition.clone(),
                seq: handle.seqnum(),
                committed_at,
                deduplicated: false,
                result_json,
                stats,
            }),
            Ok(Err(e)) => Err(match map_slate_err(e) {
                BambooError::Fenced(m) => BambooError::Fenced(m),
                other => BambooError::OutcomeUnknown(other.to_string()),
            }),
            Err(_) => Err(BambooError::OutcomeUnknown(format!(
                "commit seq {seq} not durable within {} ms",
                timeout.as_millis()
            ))),
        }
    }

    /// Commit a batch that only changes the audit trail: the entries
    /// `build(seq, head)` makes (chained onto the trail's head), deletion
    /// of `deletes` (retention), and a `TX/` record for each of `marks`, so
    /// the same inbox event is never taken in twice. Waits for durability.
    /// Returns the commit's sequence number, or `None` when there was
    /// nothing to write.
    pub async fn commit_audit<F>(
        &self,
        deletes: &[Vec<u8>],
        marks: &[IdempotencyKey],
        build: F,
    ) -> Result<Option<u64>>
    where
        F: FnOnce(u64, Micros, &mut Option<String>) -> Result<Vec<(Vec<u8>, Vec<u8>)>>,
    {
        let mut guard = self.state.clone().lock_owned().await;
        self.check_lease()?;
        let seq = guard.last_seq + 1;
        let now = now_micros();
        let mut head = guard.audit_head.clone();
        let entries = build(seq, now, &mut head)?;
        if entries.is_empty() && deletes.is_empty() && marks.is_empty() {
            return Ok(None);
        }
        for k in deletes {
            if !k.starts_with(bamboo_core::keys::P_AUDIT_TIME)
                && !k.starts_with(bamboo_core::keys::P_AUDIT_ACTOR)
            {
                return Err(BambooError::Internal(
                    "commit_audit may only delete audit entries".into(),
                ));
            }
        }
        let mut batch = WriteBatch::new();
        batch.put(Key::CatalogSeq.encode()?, encode_seq(seq));
        for (k, v) in &entries {
            batch.put(k, v);
        }
        for k in deletes {
            batch.delete(k);
        }
        let expires_at = now.saturating_add(
            i64::try_from(self.cfg.tx_ttl_secs)
                .unwrap_or(i64::MAX / 2_000_000)
                .saturating_mul(1_000_000),
        );
        for k in marks {
            let rec = TxOutcomeRecord {
                status: TxStatus::Committed,
                seq,
                committed_at: now,
                expires_at,
                result_json: "{}".into(),
            };
            batch.put(Key::Tx(k.clone()).encode()?, encode_record(&rec)?);
        }
        let handle = self
            .db
            .write_with_options(batch, &WriteOptions { seqnum: seq })
            .await
            .map_err(map_slate_err)?;
        guard.last_seq = handle.seqnum();
        guard.audit_head = head;
        drop(guard);
        let timeout = Duration::from_millis(self.cfg.durability_timeout_ms.max(1));
        match tokio::time::timeout(timeout, handle.await_durable()).await {
            Ok(Ok(())) => Ok(Some(seq)),
            Ok(Err(e)) => Err(match map_slate_err(e) {
                BambooError::Fenced(m) => BambooError::Fenced(m),
                other => BambooError::OutcomeUnknown(other.to_string()),
            }),
            Err(_) => Err(BambooError::OutcomeUnknown(format!(
                "audit commit seq {seq} not durable within {} ms",
                timeout.as_millis()
            ))),
        }
    }

    /// Vectors committed since this writer opened.
    pub fn vectors_written(&self) -> u64 {
        self.vectors_written
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Flush everything and release the lease (graceful shutdown).
    pub async fn close(&self) -> Result<()> {
        let flush = self.db.flush().await.map_err(map_slate_err);
        let close = self.db.close().await.map_err(map_slate_err);
        if let Some(k) = &self.keeper {
            k.release().await?;
        }
        flush.and(close)
    }

    /// Simulate a crash: stop renewing the lease without releasing it or
    /// flushing anything still buffered.
    pub async fn crash(&self) {
        if let Some(k) = &self.keeper {
            k.abandon().await;
        }
    }
}

/// Shape of `result_json` written by the executor (stats are replayed).
#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct StoredResult {
    #[serde(default)]
    pub columns: Vec<String>,
    #[serde(default)]
    pub rows: Vec<Vec<serde_json::Value>>,
    #[serde(default)]
    pub stats: WriteStats,
    /// Who ran the statement: a replay by anyone else is refused. Absent
    /// in results stored before it was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actor: Option<String>,
    /// Restricted memories the statement read: re-checked and reported
    /// again when the result is replayed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub restricted: Vec<String>,
}

#[cfg(test)]
mod stored_result_tests {
    use super::StoredResult;

    #[test]
    fn results_stored_before_actor_and_restricted_still_decode() {
        let stats = crate::graph::WriteStats {
            nodes_created: 1,
            ..Default::default()
        };
        let old =
            serde_json::json!({"columns": ["id"], "rows": [["x"]], "stats": stats}).to_string();
        let r: StoredResult = serde_json::from_str(&old).unwrap();
        assert_eq!(r.columns, vec!["id".to_string()]);
        assert_eq!(r.stats.nodes_created, 1);
        assert_eq!(r.actor, None);
        assert!(r.restricted.is_empty());
        let j = serde_json::to_string(&r).unwrap();
        assert!(!j.contains("actor") && !j.contains("restricted"), "{j}");
    }
}
