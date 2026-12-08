// SPDX-License-Identifier: Elastic-2.0
//! Partition writer leases at `_catalog/leases/{partition}.json`.
//!
//! * A fresh lease is created with `PutMode::Create` (`If-None-Match: *`).
//! * An expired lease is taken over with `PutMode::Update` (`If-Match: <etag>`)
//!   and its `epoch` incremented, so at most one contender wins.
//! * Renewal is another `If-Match` update keeping the epoch; if it fails the
//!   holder has been fenced and must stop writing.
//!
//! The lease protects the *right to open* the SlateDB writer. Opening
//! `slatedb::Db` additionally bumps SlateDB's own writer epoch in the manifest,
//! which fences any zombie writer at the storage layer even if it ignores its
//! lease.

use crate::backend::map_os_err;
use bamboo_core::error::{BambooError, Result};
use serde::{Deserialize, Serialize};
use slatedb::object_store::path::Path;
use slatedb::object_store::{
    ObjectStore, ObjectStoreExt, PutMode, PutOptions, PutPayload, UpdateVersion,
};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;

/// Directory holding one lease object per partition.
pub const LEASE_DIR: &str = "_catalog/leases";
/// Catalog of partitions.
pub const DATABASES_PATH: &str = "_catalog/databases.json";

/// Contents of a lease object.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseRecord {
    pub partition: String,
    /// Unique id of the holding process.
    pub holder: String,
    /// gRPC endpoint the holder serves writes on (writer discovery).
    pub endpoint: String,
    /// Monotonic fencing epoch; incremented on every takeover.
    pub epoch: u64,
    pub acquired_at_ms: i64,
    pub expires_at_ms: i64,
}

/// Millisecond wall clock (injectable for tests).
pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

pub fn system_clock() -> Clock {
    Arc::new(|| chrono::Utc::now().timestamp_millis())
}

/// A held lease plus the ETag needed for the next conditional update.
#[derive(Clone, Debug)]
pub struct Lease {
    pub record: LeaseRecord,
    etag: Option<String>,
}

impl Lease {
    pub fn epoch(&self) -> u64 {
        self.record.epoch
    }
}

/// Acquires, renews and releases partition leases.
#[derive(Clone)]
pub struct LeaseManager {
    store: Arc<dyn ObjectStore>,
    ttl_ms: i64,
    clock: Clock,
}

impl std::fmt::Debug for LeaseManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LeaseManager")
            .field("ttl_ms", &self.ttl_ms)
            .finish()
    }
}

pub fn lease_path(partition: &str) -> Path {
    Path::from(format!("{LEASE_DIR}/{partition}.json"))
}

fn update_opts(etag: &Option<String>) -> PutOptions {
    PutOptions::from(PutMode::Update(UpdateVersion {
        e_tag: etag.clone(),
        version: None,
    }))
}

impl LeaseManager {
    pub fn new(store: Arc<dyn ObjectStore>, ttl_ms: u64) -> Self {
        LeaseManager {
            store,
            ttl_ms: i64::try_from(ttl_ms).unwrap_or(i64::MAX).max(1),
            clock: system_clock(),
        }
    }

    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    pub fn ttl_ms(&self) -> i64 {
        self.ttl_ms
    }

    pub fn now_ms(&self) -> i64 {
        (self.clock)()
    }

    /// Read the current lease object, if any.
    pub async fn read(&self, partition: &str) -> Result<Option<(LeaseRecord, Option<String>)>> {
        match self.store.get(&lease_path(partition)).await {
            Ok(r) => {
                let etag = r.meta.e_tag.clone();
                let bytes = r.bytes().await.map_err(map_os_err)?;
                let rec: LeaseRecord = serde_json::from_slice(&bytes)?;
                Ok(Some((rec, etag)))
            }
            Err(slatedb::object_store::Error::NotFound { .. }) => Ok(None),
            Err(e) => Err(map_os_err(e)),
        }
    }

    /// Acquire the lease for `partition`, taking it over if expired.
    ///
    /// Returns [`BambooError::LeaseHeld`] while another holder's lease is live.
    pub async fn acquire(&self, partition: &str, holder: &str, endpoint: &str) -> Result<Lease> {
        let path = lease_path(partition);
        for _ in 0..8 {
            let now = self.now_ms();
            match self.read(partition).await? {
                None => {
                    let rec = LeaseRecord {
                        partition: partition.into(),
                        holder: holder.into(),
                        endpoint: endpoint.into(),
                        epoch: 1,
                        acquired_at_ms: now,
                        expires_at_ms: now + self.ttl_ms,
                    };
                    let body = PutPayload::from(serde_json::to_vec(&rec)?);
                    match self
                        .store
                        .put_opts(&path, body, PutOptions::from(PutMode::Create))
                        .await
                    {
                        Ok(r) => {
                            return Ok(Lease {
                                record: rec,
                                etag: r.e_tag,
                            })
                        }
                        Err(slatedb::object_store::Error::AlreadyExists { .. }) => continue,
                        Err(e) => return Err(map_os_err(e)),
                    }
                }
                Some((cur, etag)) => {
                    if cur.holder != holder && cur.expires_at_ms > now {
                        return Err(BambooError::LeaseHeld {
                            partition: partition.into(),
                            holder: cur.holder,
                            expires_at_ms: cur.expires_at_ms,
                        });
                    }
                    let rec = LeaseRecord {
                        partition: partition.into(),
                        holder: holder.into(),
                        endpoint: endpoint.into(),
                        epoch: cur.epoch + 1,
                        acquired_at_ms: now,
                        expires_at_ms: now + self.ttl_ms,
                    };
                    let body = PutPayload::from(serde_json::to_vec(&rec)?);
                    match self.store.put_opts(&path, body, update_opts(&etag)).await {
                        Ok(r) => {
                            return Ok(Lease {
                                record: rec,
                                etag: r.e_tag,
                            })
                        }
                        Err(slatedb::object_store::Error::Precondition { .. }) => continue,
                        Err(e) => return Err(map_os_err(e)),
                    }
                }
            }
        }
        Err(BambooError::Unavailable(format!(
            "lease for `{partition}` is heavily contended"
        )))
    }

    /// Wait (polling) until the lease can be acquired or `timeout` elapses.
    pub async fn acquire_with_wait(
        &self,
        partition: &str,
        holder: &str,
        endpoint: &str,
        timeout: Duration,
    ) -> Result<Lease> {
        let started = tokio::time::Instant::now();
        let deadline = started + timeout;
        let mut announced = false;
        loop {
            match self.acquire(partition, holder, endpoint).await {
                Err(BambooError::LeaseHeld {
                    holder: other,
                    expires_at_ms,
                    ..
                }) if tokio::time::Instant::now() < deadline => {
                    // Say so at once: a live holder keeps renewing, and the
                    // wait would otherwise look like a hang.
                    if !announced {
                        announced = true;
                        tracing::warn!(
                            "partition `{partition}` is in use by `{other}`; waiting up to {:.1} s for it \
                             to stop or for its lease to expire (a crashed holder's lease expires within {:.1} s)",
                            timeout.as_secs_f64(),
                            self.ttl_ms as f64 / 1000.0,
                        );
                    }
                    let wait = (expires_at_ms - self.now_ms()).clamp(10, 250);
                    tokio::time::sleep(Duration::from_millis(wait.unsigned_abs())).await;
                }
                Ok(lease) => {
                    if announced {
                        tracing::info!(
                            "took over partition `{partition}` after {:.1} s",
                            started.elapsed().as_secs_f64()
                        );
                    }
                    return Ok(lease);
                }
                other => return other,
            }
        }
    }

    /// Extend the lease, keeping its epoch. Fails with [`BambooError::Fenced`] if
    /// the lease object changed underneath us (someone took over).
    pub async fn renew(&self, lease: &mut Lease) -> Result<()> {
        let mut rec = lease.record.clone();
        rec.expires_at_ms = self.now_ms() + self.ttl_ms;
        let body = PutPayload::from(serde_json::to_vec(&rec)?);
        match self
            .store
            .put_opts(&lease_path(&rec.partition), body, update_opts(&lease.etag))
            .await
        {
            Ok(r) => {
                lease.record = rec;
                lease.etag = r.e_tag;
                Ok(())
            }
            Err(slatedb::object_store::Error::Precondition { .. })
            | Err(slatedb::object_store::Error::NotFound { .. }) => {
                Err(BambooError::Fenced(format!(
                    "lease for `{}` epoch {} was taken over",
                    rec.partition, rec.epoch
                )))
            }
            Err(e) => Err(map_os_err(e)),
        }
    }

    /// Give the lease up immediately (expiry set to now), keeping the epoch so
    /// the next holder increments it.
    pub async fn release(&self, lease: &Lease) -> Result<()> {
        let mut rec = lease.record.clone();
        rec.expires_at_ms = self.now_ms();
        let body = PutPayload::from(serde_json::to_vec(&rec)?);
        match self
            .store
            .put_opts(&lease_path(&rec.partition), body, update_opts(&lease.etag))
            .await
        {
            Ok(_) | Err(slatedb::object_store::Error::Precondition { .. }) => Ok(()),
            Err(e) => Err(map_os_err(e)),
        }
    }
}

/// Holds a lease and renews it in the background.
///
/// [`LeaseKeeper::check`] is consulted before every commit: once renewal fails
/// or the local view of the expiry passes, the holder considers itself fenced.
pub struct LeaseKeeper {
    manager: LeaseManager,
    lease: Arc<Mutex<Lease>>,
    lost: Arc<AtomicBool>,
    expires_at_ms: Arc<AtomicI64>,
    epoch: u64,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl std::fmt::Debug for LeaseKeeper {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LeaseKeeper")
            .field("epoch", &self.epoch)
            .field("lost", &self.lost.load(Ordering::SeqCst))
            .finish()
    }
}

impl LeaseKeeper {
    /// Start renewing `lease` every `ttl / 3`.
    pub fn start(manager: LeaseManager, lease: Lease) -> Arc<LeaseKeeper> {
        let epoch = lease.epoch();
        let expires = Arc::new(AtomicI64::new(lease.record.expires_at_ms));
        let lost = Arc::new(AtomicBool::new(false));
        let lease = Arc::new(Mutex::new(lease));
        let keeper = Arc::new(LeaseKeeper {
            manager: manager.clone(),
            lease: lease.clone(),
            lost: lost.clone(),
            expires_at_ms: expires.clone(),
            epoch,
            task: Mutex::new(None),
        });
        let period = Duration::from_millis((manager.ttl_ms() / 3).max(5).unsigned_abs());
        let handle = tokio::spawn(async move {
            loop {
                tokio::time::sleep(period).await;
                let mut l = lease.lock().await;
                match manager.renew(&mut l).await {
                    Ok(()) => expires.store(l.record.expires_at_ms, Ordering::SeqCst),
                    Err(BambooError::Fenced(msg)) => {
                        tracing::warn!(%msg, "writer lease lost");
                        lost.store(true, Ordering::SeqCst);
                        return;
                    }
                    // Transient storage errors: keep the old expiry and retry;
                    // `check()` fails on its own once that expiry passes.
                    Err(e) => tracing::warn!(error = %e, "lease renewal failed; retrying"),
                }
            }
        });
        if let Ok(mut t) = keeper.task.try_lock() {
            *t = Some(handle);
        }
        keeper
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    /// `Ok` while the lease is held and unexpired.
    pub fn check(&self) -> Result<()> {
        if self.lost.load(Ordering::SeqCst) {
            return Err(BambooError::Fenced(format!(
                "writer lease epoch {} was taken over",
                self.epoch
            )));
        }
        let exp = self.expires_at_ms.load(Ordering::SeqCst);
        if self.manager.now_ms() >= exp {
            return Err(BambooError::Fenced(format!(
                "writer lease epoch {} expired at {exp}",
                self.epoch
            )));
        }
        Ok(())
    }

    /// Simulate a process pause/crash: stop renewing without releasing.
    pub async fn abandon(&self) {
        if let Some(t) = self.task.lock().await.take() {
            t.abort();
        }
    }

    /// Stop renewing and release the lease so a successor need not wait.
    pub async fn release(&self) -> Result<()> {
        self.abandon().await;
        self.lost.store(true, Ordering::SeqCst);
        let l = self.lease.lock().await;
        self.manager.release(&l).await
    }
}

impl Drop for LeaseKeeper {
    fn drop(&mut self) {
        if let Ok(mut t) = self.task.try_lock() {
            if let Some(h) = t.take() {
                h.abort();
            }
        }
    }
}

/// `_catalog/databases.json` contents.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatabasesCatalog {
    pub format_version: u32,
    pub partitions: Vec<String>,
}

/// Create `_catalog/databases.json` if absent, or merge in new partitions.
pub async fn ensure_catalog(
    store: &Arc<dyn ObjectStore>,
    partitions: &[String],
) -> Result<DatabasesCatalog> {
    let path = Path::from(DATABASES_PATH);
    for _ in 0..8 {
        match store.get(&path).await {
            Err(slatedb::object_store::Error::NotFound { .. }) => {
                let mut parts = partitions.to_vec();
                parts.sort();
                parts.dedup();
                let cat = DatabasesCatalog {
                    format_version: bamboo_core::model::FORMAT_VERSION,
                    partitions: parts,
                };
                let body = PutPayload::from(serde_json::to_vec_pretty(&cat)?);
                match store
                    .put_opts(&path, body, PutOptions::from(PutMode::Create))
                    .await
                {
                    Ok(_) => return Ok(cat),
                    Err(slatedb::object_store::Error::AlreadyExists { .. }) => continue,
                    Err(e) => return Err(map_os_err(e)),
                }
            }
            Err(e) => return Err(map_os_err(e)),
            Ok(r) => {
                let etag = r.meta.e_tag.clone();
                let mut cat: DatabasesCatalog =
                    serde_json::from_slice(&r.bytes().await.map_err(map_os_err)?)?;
                let before = cat.partitions.len();
                cat.partitions.extend(partitions.iter().cloned());
                cat.partitions.sort();
                cat.partitions.dedup();
                if cat.partitions.len() == before {
                    return Ok(cat);
                }
                let body = PutPayload::from(serde_json::to_vec_pretty(&cat)?);
                match store.put_opts(&path, body, update_opts(&etag)).await {
                    Ok(_) => return Ok(cat),
                    Err(slatedb::object_store::Error::Precondition { .. }) => continue,
                    Err(e) => return Err(map_os_err(e)),
                }
            }
        }
    }
    Err(BambooError::Unavailable("catalog update contended".into()))
}

/// Read `_catalog/databases.json` (empty when absent).
pub async fn read_catalog(store: &Arc<dyn ObjectStore>) -> Result<DatabasesCatalog> {
    match store.get(&Path::from(DATABASES_PATH)).await {
        Ok(r) => Ok(serde_json::from_slice(
            &r.bytes().await.map_err(map_os_err)?,
        )?),
        Err(slatedb::object_store::Error::NotFound { .. }) => Ok(DatabasesCatalog {
            format_version: bamboo_core::model::FORMAT_VERSION,
            partitions: Vec::new(),
        }),
        Err(e) => Err(map_os_err(e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slatedb::object_store::memory::InMemory;

    fn manual_clock() -> (Clock, Arc<AtomicI64>) {
        let t = Arc::new(AtomicI64::new(1_000));
        let c = t.clone();
        (Arc::new(move || c.load(Ordering::SeqCst)), t)
    }

    #[tokio::test]
    async fn acquire_contend_expire_takeover_fence() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let (clock, t) = manual_clock();
        let m = LeaseManager::new(store.clone(), 1_000).with_clock(clock);
        let mut a = m.acquire("part-01", "A", "http://a").await.unwrap();
        assert_eq!(a.epoch(), 1);
        let held = m.acquire("part-01", "B", "http://b").await;
        assert!(matches!(held, Err(BambooError::LeaseHeld { .. })));
        m.renew(&mut a).await.unwrap();
        t.fetch_add(5_000, Ordering::SeqCst); // A paused past expiry
        let b = m.acquire("part-01", "B", "http://b").await.unwrap();
        assert_eq!(b.epoch(), 2);
        assert!(matches!(m.renew(&mut a).await, Err(BambooError::Fenced(_))));
        let (rec, _) = m.read("part-01").await.unwrap().unwrap();
        assert_eq!(rec.holder, "B");
        assert_eq!(rec.endpoint, "http://b");
        m.release(&b).await.unwrap();
        let c = m.acquire("part-01", "C", "").await.unwrap();
        assert_eq!(c.epoch(), 3);
    }

    #[tokio::test]
    async fn concurrent_acquire_has_single_winner() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let m = LeaseManager::new(store, 60_000);
        let mut tasks = Vec::new();
        for i in 0..16 {
            let m = m.clone();
            tasks.push(tokio::spawn(async move {
                m.acquire("p", &format!("w{i}"), "").await.is_ok()
            }));
        }
        let mut wins = 0;
        for t in tasks {
            if t.await.unwrap() {
                wins += 1;
            }
        }
        assert_eq!(wins, 1);
    }

    #[tokio::test]
    async fn keeper_detects_takeover() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let (clock, t) = manual_clock();
        let m = LeaseManager::new(store, 30).with_clock(clock);
        let a = m.acquire("p", "A", "").await.unwrap();
        let keeper = LeaseKeeper::start(m.clone(), a);
        assert!(keeper.check().is_ok());
        keeper.abandon().await; // A pauses
        t.fetch_add(1_000, Ordering::SeqCst);
        assert!(keeper.check().is_err(), "expired lease must fail check");
        let _b = m.acquire("p", "B", "").await.unwrap();
        assert!(matches!(keeper.check(), Err(BambooError::Fenced(_))));
    }

    #[tokio::test]
    async fn catalog_is_created_and_merged() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        assert!(read_catalog(&store).await.unwrap().partitions.is_empty());
        ensure_catalog(&store, &["part-02".into(), "part-01".into()])
            .await
            .unwrap();
        let c = ensure_catalog(&store, &["part-03".into()]).await.unwrap();
        assert_eq!(c.partitions, vec!["part-01", "part-02", "part-03"]);
        assert_eq!(read_catalog(&store).await.unwrap(), c);
    }
}
