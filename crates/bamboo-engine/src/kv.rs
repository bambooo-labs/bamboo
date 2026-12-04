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

    /// Entries whose key starts with `prefix` and sorts after `after` (all
    /// of them when `None`), in key order, at most `limit`. Lets long scans
    /// go page by page.
    async fn scan_range(
        &self,
        prefix: &[u8],
        after: Option<&[u8]>,
        limit: usize,
    ) -> Result<Vec<(Bytes, Bytes)>>;

    /// All entries whose key starts with `prefix`, in key order, at most `limit`.
    async fn scan_prefix(&self, prefix: &[u8], limit: usize) -> Result<Vec<(Bytes, Bytes)>> {
        self.scan_range(prefix, None, limit).await
    }
}

/// A key range: lower and upper bound.
pub type KeyRange = (Bound<Vec<u8>>, Bound<Vec<u8>>);

/// Bounds of the keys starting with `prefix`, after `after` if given;
/// `None` when no such key can exist (`after` is past the prefix).
pub fn range_bounds(prefix: &[u8], after: Option<&[u8]>) -> Option<KeyRange> {
    let upper = prefix_upper_bound(prefix);
    let lower = match after {
        Some(a) if a >= prefix => {
            if upper.as_deref().is_some_and(|u| a >= u) {
                return None;
            }
            Bound::Excluded(a.to_vec())
        }
        _ => Bound::Included(prefix.to_vec()),
    };
    Some((lower, upper.map_or(Bound::Unbounded, Bound::Excluded)))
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
    async fn scan_range(
        &self,
        prefix: &[u8],
        after: Option<&[u8]>,
        limit: usize,
    ) -> Result<Vec<(Bytes, Bytes)>> {
        let Some(range) = range_bounds(prefix, after) else {
            return Ok(Vec::new());
        };
        let it = DbReadOps::scan(self, range).await.map_err(map_slate_err)?;
        drain(it, limit).await
    }
}

#[async_trait]
impl KvRead for DbSnapshot {
    async fn get(&self, key: &[u8]) -> Result<Option<Bytes>> {
        DbReadOps::get(self, key).await.map_err(map_slate_err)
    }
    async fn scan_range(
        &self,
        prefix: &[u8],
        after: Option<&[u8]>,
        limit: usize,
    ) -> Result<Vec<(Bytes, Bytes)>> {
        let Some(range) = range_bounds(prefix, after) else {
            return Ok(Vec::new());
        };
        let it = DbReadOps::scan(self, range).await.map_err(map_slate_err)?;
        drain(it, limit).await
    }
}

#[async_trait]
impl KvRead for DbReader {
    async fn get(&self, key: &[u8]) -> Result<Option<Bytes>> {
        DbReader::get(self, key).await.map_err(map_slate_err)
    }
    async fn scan_range(
        &self,
        prefix: &[u8],
        after: Option<&[u8]>,
        limit: usize,
    ) -> Result<Vec<(Bytes, Bytes)>> {
        let Some(range) = range_bounds(prefix, after) else {
            return Ok(Vec::new());
        };
        let it = DbReader::scan(self, range).await.map_err(map_slate_err)?;
        drain(it, limit).await
    }
}

#[async_trait]
impl<T: KvRead + ?Sized> KvRead for Arc<T> {
    async fn get(&self, key: &[u8]) -> Result<Option<Bytes>> {
        (**self).get(key).await
    }
    async fn scan_range(
        &self,
        prefix: &[u8],
        after: Option<&[u8]>,
        limit: usize,
    ) -> Result<Vec<(Bytes, Bytes)>> {
        (**self).scan_range(prefix, after, limit).await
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

    /// Give back every key charged since [`Self::used`] returned `mark`, for
    /// optional work that is abandoned (nothing else may charge meanwhile).
    pub fn rewind(&self, mark: u64) {
        self.used.fetch_min(mark, Ordering::Relaxed);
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
    async fn scan_range(
        &self,
        prefix: &[u8],
        after: Option<&[u8]>,
        limit: usize,
    ) -> Result<Vec<(Bytes, Bytes)>> {
        // Ask for one more than the budget allows so overruns are detected.
        let cap = limit.min(self.budget.remaining().saturating_add(1));
        let v = self.inner.scan_range(prefix, after, cap).await?;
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
    async fn scan_range(
        &self,
        prefix: &[u8],
        after: Option<&[u8]>,
        limit: usize,
    ) -> Result<Vec<(Bytes, Bytes)>> {
        let Some(range) = range_bounds(prefix, after) else {
            return Ok(Vec::new());
        };
        Ok(self
            .map
            .range::<Vec<u8>, _>(range)
            .take(limit)
            .map(|(k, v)| (Bytes::from(k.clone()), v.clone()))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mem(keys: &[&str]) -> MemKv {
        MemKv {
            map: keys
                .iter()
                .map(|k| (k.as_bytes().to_vec(), Bytes::from_static(b"v")))
                .collect(),
        }
    }

    async fn keys(kv: &dyn KvRead, prefix: &str, after: Option<&str>, limit: usize) -> Vec<String> {
        kv.scan_range(prefix.as_bytes(), after.map(str::as_bytes), limit)
            .await
            .unwrap()
            .into_iter()
            .map(|(k, _)| String::from_utf8(k.to_vec()).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn scan_range_pages_through_a_prefix() {
        let kv = mem(&["A/1", "B/1", "B/2", "B/3", "C/1"]);
        assert_eq!(keys(&kv, "B/", None, 10).await, ["B/1", "B/2", "B/3"]);
        assert_eq!(keys(&kv, "B/", None, 2).await, ["B/1", "B/2"]);
        assert_eq!(keys(&kv, "B/", Some("B/2"), 10).await, ["B/3"]);
        assert_eq!(keys(&kv, "B/", Some("B/3"), 10).await, Vec::<String>::new());
        // `after` before the prefix starts at the prefix; past it, nothing.
        assert_eq!(keys(&kv, "B/", Some("A/9"), 1).await, ["B/1"]);
        assert_eq!(keys(&kv, "B/", Some("C/0"), 10).await, Vec::<String>::new());
        assert_eq!(keys(&kv, "B/", Some("B0"), 10).await, Vec::<String>::new());
        assert_eq!(kv.scan_prefix(b"B/", 10).await.unwrap().len(), 3);
        // Budgeted views charge what they return and stop at the limit.
        let budget = ScanBudget::new(2);
        let b = Budgeted {
            inner: &kv,
            budget: &budget,
        };
        assert_eq!(keys(&b, "B/", Some("B/1"), 10).await, ["B/2", "B/3"]);
        assert!(b.scan_range(b"B/", None, 10).await.is_err());
    }

    #[test]
    fn bounds_of_an_all_ff_prefix_are_open_above() {
        let (lo, hi) = range_bounds(&[0xFF, 0xFF], None).unwrap();
        assert_eq!(lo, Bound::Included(vec![0xFF, 0xFF]));
        assert_eq!(hi, Bound::Unbounded);
        assert!(range_bounds(&[0xFF], Some(&[0xFF, 1])).is_some());
    }
}
