// SPDX-License-Identifier: Elastic-2.0
//! Stateless Reader: a read-only SlateDB `DbReader` that follows the writer's
//! manifest/WAL and offers a `min_seq` read-your-writes barrier.

use crate::kv::KvRead;
use bamboo_core::config::EngineConfig;
use bamboo_core::error::{BambooError, Result};
use bamboo_core::keys::Key;
use bamboo_core::model::decode_seq;
use bamboo_storage::cache::BuiltCache;
use bamboo_storage::db::{open_reader, DbOptions};
use slatedb::object_store::ObjectStore;
use slatedb::DbReader;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// How often the barrier re-reads `CAT/seq` once the status has caught up.
const VISIBILITY_POLL: Duration = Duration::from_millis(2);

/// A stateless, horizontally scalable partition reader.
pub struct PartitionReader {
    partition: String,
    reader: Arc<DbReader>,
    /// Highest seq confirmed readable through `CAT/seq`. Reader state only
    /// moves forward, so later barriers at or below it return at once.
    confirmed_seq: AtomicU64,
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
                    return Ok(Arc::new(PartitionReader {
                        partition: partition.to_string(),
                        reader: Arc::new(r),
                        confirmed_seq: AtomicU64::new(0),
                    }))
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

    /// Sequence of the latest commit this reader can actually read, from the
    /// `CAT/seq` marker the writer puts in every commit batch (`0` if absent).
    pub async fn visible_seq(&self) -> Result<u64> {
        let kv: &dyn KvRead = self.reader.as_ref();
        match kv.get(&Key::CatalogSeq.encode()?).await? {
            Some(b) => decode_seq(&b),
            None => Ok(0),
        }
    }

    /// Block until a read through this reader is guaranteed to see the commit
    /// with sequence `min_seq` (read-your-writes), or fail with
    /// [`BambooError::Unavailable`] after `timeout`.
    ///
    /// SlateDB publishes a reader's new `durable_seq` slightly *before* it
    /// installs the state that holds those writes, so waiting on the status
    /// alone can return while reads still see the old state. The barrier
    /// therefore waits for the status, then confirms by reading `CAT/seq`,
    /// which is written atomically with each commit.
    pub async fn wait_for_seq(&self, min_seq: u64, timeout: Duration) -> Result<()> {
        if min_seq == 0 || self.confirmed_seq.load(Ordering::Acquire) >= min_seq {
            return Ok(());
        }
        let mut rx = self.reader.subscribe();
        let wait = async {
            loop {
                if rx.borrow_and_update().durable_seq >= min_seq {
                    break;
                }
                if rx.changed().await.is_err() {
                    return Err(BambooError::Unavailable("reader closed".into()));
                }
            }
            // The status is ahead of the readable state for a moment; poll.
            loop {
                let visible = self.visible_seq().await?;
                if visible >= min_seq {
                    self.confirmed_seq.fetch_max(visible, Ordering::AcqRel);
                    return Ok(());
                }
                tokio::time::sleep(VISIBILITY_POLL).await;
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
