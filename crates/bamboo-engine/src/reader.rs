// SPDX-License-Identifier: Elastic-2.0
//! Stateless Reader: a read-only SlateDB `DbReader` that follows the writer's
//! manifest/WAL and offers a `min_seq` read-your-writes barrier.

use crate::kv::KvRead;
use bamboo_core::config::EngineConfig;
use bamboo_core::error::{BambooError, Result};
use bamboo_storage::cache::BuiltCache;
use bamboo_storage::db::{open_reader, DbOptions};
use slatedb::object_store::ObjectStore;
use slatedb::DbReader;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// SlateDB's `DbReader` publishes a new `durable_seq` a moment *before* it
/// installs the replayed state (`advance_durable_seq`, then the state swap), so
/// a reader woken by the status change can still read the old state. Waiting
/// this long after the barrier first passes lets the install finish.
const INSTALL_SETTLE: Duration = Duration::from_millis(5);

/// A stateless, horizontally scalable partition reader.
pub struct PartitionReader {
    partition: String,
    reader: Arc<DbReader>,
    /// Highest seq known to be installed (readable), not just announced.
    settled_seq: AtomicU64,
}

impl std::fmt::Debug for PartitionReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PartitionReader")
            .field("partition", &self.partition)
            .finish()
    }
}

impl PartitionReader {
    /// Open a reader, retrying until the writer has created the partition or
    /// `wait` elapses.
    pub async fn open(
        store: Arc<dyn ObjectStore>,
        partition: &str,
        cfg: &EngineConfig,
        cache: Option<&BuiltCache>,
        wait: Duration,
    ) -> Result<Arc<Self>> {
        let opts = DbOptions {
            wal_flush_ms: cfg.wal_flush_ms,
            manifest_poll_ms: cfg.manifest_poll_ms,
            embedded_compactor: false,
        };
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            match open_reader(store.clone(), partition, &opts, cache).await {
                Ok(r) => {
                    let settled = r.status().durable_seq;
                    return Ok(Arc::new(PartitionReader {
                        partition: partition.to_string(),
                        reader: Arc::new(r),
                        settled_seq: AtomicU64::new(settled),
                    }));
                }
                Err(e) if tokio::time::Instant::now() < deadline => {
                    tracing::debug!(partition, error = %e, "reader waiting for partition");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                Err(e) => return Err(e),
            }
        }
    }

    pub fn partition(&self) -> &str {
        &self.partition
    }

    /// Key-value view for query execution.
    pub fn kv(&self) -> Arc<dyn KvRead> {
        self.reader.clone() as Arc<dyn KvRead>
    }

    /// Highest sequence number this reader has observed.
    pub fn seen_seq(&self) -> u64 {
        self.reader.status().durable_seq
    }

    /// Block until reads see every write up to `min_seq` (read-your-writes),
    /// or fail with [`BambooError::Unavailable`] after `timeout`.
    pub async fn wait_for_seq(&self, min_seq: u64, timeout: Duration) -> Result<()> {
        if min_seq == 0 || self.settled_seq.load(Ordering::Acquire) >= min_seq {
            return Ok(());
        }
        self.wait_announced(min_seq, timeout).await?;
        // Announced is not yet installed: give SlateDB's state swap time to
        // finish, then remember the seq so later reads skip the wait.
        let announced = self.seen_seq();
        tokio::time::sleep(INSTALL_SETTLE).await;
        self.settled_seq.fetch_max(announced, Ordering::AcqRel);
        Ok(())
    }

    /// Block until the reader's status reports `durable_seq >= min_seq`.
    async fn wait_announced(&self, min_seq: u64, timeout: Duration) -> Result<()> {
        if self.seen_seq() >= min_seq {
            return Ok(());
        }
        let mut rx = self.reader.subscribe();
        let wait = async {
            loop {
                if rx.borrow_and_update().durable_seq >= min_seq {
                    return Ok(());
                }
                if rx.changed().await.is_err() {
                    return Err(BambooError::Unavailable("reader closed".into()));
                }
            }
        };
        match tokio::time::timeout(timeout, wait).await {
            Ok(r) => r,
            Err(_) => Err(BambooError::Unavailable(format!(
                "reader for `{}` has seen seq {} < min_seq {min_seq} after {} ms",
                self.partition,
                self.seen_seq(),
                timeout.as_millis()
            ))),
        }
    }

    pub async fn close(&self) -> Result<()> {
        self.reader
            .close()
            .await
            .map_err(bamboo_storage::db::map_slate_err)
    }
}
