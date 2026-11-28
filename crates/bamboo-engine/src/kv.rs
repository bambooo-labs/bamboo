// SPDX-License-Identifier: Elastic-2.0
//! Read abstraction over SlateDB handles (`Db`, `DbSnapshot`, `DbReader`) and
//! over in-flight write transactions, plus a scan budget for resource caps.

use async_trait::async_trait;
use bamboo_core::error::{BambooError, Result};
use bamboo_core::keys::prefix_upper_bound;
use bamboo_storage::db::map_slate_err;
use bytes::Bytes;
use slatedb::{Db, DbReadOps, DbReader, DbSnapshot};
use std::ops::Bound;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// Ordered key/value read access.
#[async_trait]
pub trait KvRead: Send + Sync {
    async fn get(&self, key: &[u8]) -> Result<Option<Bytes>>;

    /// All entries whose key starts with `prefix`, in key order, at most `limit`.
    async fn scan_prefix(&self, prefix: &[u8], limit: usize) -> Result<Vec<(Bytes, Bytes)>>;
}

fn prefix_bounds(prefix: &[u8]) -> (Bound<Vec<u8>>, Bound<Vec<u8>>) {
    let upper = match prefix_upper_bound(prefix) {
        Some(u) => Bound::Excluded(u),
        None => Bound::Unbounded,
    };
    (Bound::Included(prefix.to_vec()), upper)
}

async fn drain(mut it: slatedb::DbIterator, limit: usize) -> Result<Vec<(Bytes, Bytes)>> {
    let mut out = Vec::new();
    while out.len() < limit {
        match it.next().await.map_err(map_slate_err)? {
            Some(kv) => out.push((kv.key, kv.value)),
            None => break,
        }
    }
    Ok(out)
}

#[async_trait]
impl KvRead for Db {
    async fn get(&self, key: &[u8]) -> Result<Option<Bytes>> {
        DbReadOps::get(self, key).await.map_err(map_slate_err)
    }
    async fn scan_prefix(&self, prefix: &[u8], limit: usize) -> Result<Vec<(Bytes, Bytes)>> {
        let it = DbReadOps::scan(self, prefix_bounds(prefix))
            .await
            .map_err(map_slate_err)?;
        drain(it, limit).await
    }
}

#[async_trait]
impl KvRead for DbSnapshot {
    async fn get(&self, key: &[u8]) -> Result<Option<Bytes>> {
        DbReadOps::get(self, key).await.map_err(map_slate_err)
    }
    async fn scan_prefix(&self, prefix: &[u8], limit: usize) -> Result<Vec<(Bytes, Bytes)>> {
        let it = DbReadOps::scan(self, prefix_bounds(prefix))
            .await
            .map_err(map_slate_err)?;
        drain(it, limit).await
    }
}

#[async_trait]
impl KvRead for DbReader {
    async fn get(&self, key: &[u8]) -> Result<Option<Bytes>> {
        DbReader::get(self, key).await.map_err(map_slate_err)
    }
    async fn scan_prefix(&self, prefix: &[u8], limit: usize) -> Result<Vec<(Bytes, Bytes)>> {
        let it = DbReader::scan(self, prefix_bounds(prefix))
            .await
            .map_err(map_slate_err)?;
        drain(it, limit).await
    }
}

#[async_trait]
impl<T: KvRead + ?Sized> KvRead for Arc<T> {
    async fn get(&self, key: &[u8]) -> Result<Option<Bytes>> {
        (**self).get(key).await
    }
    async fn scan_prefix(&self, prefix: &[u8], limit: usize) -> Result<Vec<(Bytes, Bytes)>> {
        (**self).scan_prefix(prefix, limit).await
    }
}

/// Counts keys touched by a query and fails once `max_scanned_keys` is hit.
#[derive(Debug)]
pub struct ScanBudget {
    used: AtomicU64,
    max: u64,
}

impl ScanBudget {
    pub fn new(max: u64) -> Self {
        ScanBudget {
            used: AtomicU64::new(0),
            max,
        }
    }

    pub fn unlimited() -> Self {
        Self::new(u64::MAX)
    }

    pub fn charge(&self, n: u64) -> Result<()> {
        let used = self.used.fetch_add(n, Ordering::Relaxed).saturating_add(n);
        if used > self.max {
            return Err(BambooError::ResourceLimit(format!(
                "query scanned more than max_scanned_keys = {}",
                self.max
            )));
        }
        Ok(())
    }

    pub fn used(&self) -> u64 {
        self.used.load(Ordering::Relaxed)
    }

    /// Remaining keys before the cap (used as a scan limit).
    pub fn remaining(&self) -> usize {
        usize::try_from(self.max.saturating_sub(self.used())).unwrap_or(usize::MAX)
    }
}

/// A [`KvRead`] that charges every key it returns to a [`ScanBudget`].
pub struct Budgeted<'a> {
    pub inner: &'a dyn KvRead,
    pub budget: &'a ScanBudget,
}

#[async_trait]
impl KvRead for Budgeted<'_> {
    async fn get(&self, key: &[u8]) -> Result<Option<Bytes>> {
        self.budget.charge(1)?;
        self.inner.get(key).await
    }
    async fn scan_prefix(&self, prefix: &[u8], limit: usize) -> Result<Vec<(Bytes, Bytes)>> {
        // Ask for one more than the budget allows so overruns are detected.
        let cap = limit.min(self.budget.remaining().saturating_add(1));
        let v = self.inner.scan_prefix(prefix, cap).await?;
        self.budget.charge(v.len() as u64)?;
        Ok(v)
    }
}

/// An in-memory ordered map implementing [`KvRead`] (tests and overlays).
#[derive(Debug, Default, Clone)]
pub struct MemKv {
    pub map: std::collections::BTreeMap<Vec<u8>, Bytes>,
}

#[async_trait]
impl KvRead for MemKv {
    async fn get(&self, key: &[u8]) -> Result<Option<Bytes>> {
        Ok(self.map.get(key).cloned())
    }
    async fn scan_prefix(&self, prefix: &[u8], limit: usize) -> Result<Vec<(Bytes, Bytes)>> {
        Ok(self
            .map
            .range::<Vec<u8>, _>(prefix_bounds(prefix))
            .take(limit)
            .map(|(k, v)| (Bytes::from(k.clone()), v.clone()))
            .collect())
    }
}
