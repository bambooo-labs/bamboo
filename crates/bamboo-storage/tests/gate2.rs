// SPDX-License-Identifier: Elastic-2.0
//! Gate 2 exit criteria:
//! * killing/pausing writer A lets writer B take over cleanly while late
//!   writes from A are fenced;
//! * wiping the foyer `nvme_path` recovers 100% of state from object storage.

use bamboo_core::config::{AdmissionPolicy, FoyerCacheConfig, StorageConfig};
use bamboo_core::BambooError;
use bamboo_storage::backend::build_object_store;
use bamboo_storage::cache::{build_db_cache, CacheTiers};
use bamboo_storage::db::{map_slate_err, open_reader, open_writer, DbOptions};
use bamboo_storage::lease::{LeaseKeeper, LeaseManager};
use slatedb::config::{FlushOptions, FlushType};
use std::time::Duration;

fn local_cfg(dir: &std::path::Path) -> StorageConfig {
    StorageConfig {
        url: format!("file://{}", dir.join("bucket").display()),
        ..StorageConfig::default()
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn paused_writer_is_fenced_and_successor_takes_over() {
    let dir = tempfile::tempdir().unwrap();
    let backend = build_object_store(&local_cfg(dir.path())).unwrap();
    let store = backend.store.clone();
    let opts = DbOptions::default();
    let leases = LeaseManager::new(store.clone(), 300);

    // Writer A acquires the lease and commits durable data.
    let lease_a = leases
        .acquire("part-01", "writer-a", "http://a")
        .await
        .unwrap();
    let keeper_a = LeaseKeeper::start(leases.clone(), lease_a);
    let db_a = open_writer(store.clone(), "part-01", &opts, None)
        .await
        .unwrap();
    for i in 0..10 {
        keeper_a.check().unwrap();
        db_a.put(format!("V/{i:04}"), b"from-a")
            .await
            .unwrap()
            .await_durable()
            .await
            .unwrap();
    }

    // A pauses (stops renewing). B must wait for expiry, then take over.
    // A's lease is deliberately short (300 ms) so it expires quickly; B gets
    // a normal TTL so a loaded machine (e.g. CI under coverage) cannot
    // expire B's lease while it opens its database, which made this flaky.
    keeper_a.abandon().await;
    let leases_b = LeaseManager::new(store.clone(), 10_000);
    let early = leases_b.acquire("part-01", "writer-b", "http://b").await;
    assert!(matches!(early, Err(BambooError::LeaseHeld { .. })));
    let lease_b = leases_b
        .acquire_with_wait("part-01", "writer-b", "http://b", Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(lease_b.epoch(), 2);
    let keeper_b = LeaseKeeper::start(leases_b.clone(), lease_b);
    let db_b = open_writer(store.clone(), "part-01", &opts, None)
        .await
        .unwrap();

    // A wakes up: both its lease check and SlateDB fence it.
    assert!(matches!(keeper_a.check(), Err(BambooError::Fenced(_))));
    let late = async {
        db_a.put(b"V/zombie", b"late")
            .await?
            .await_durable()
            .await?;
        db_a.flush().await
    }
    .await;
    let late = late.expect_err("late write from fenced writer A must fail");
    assert!(matches!(map_slate_err(late), BambooError::Fenced(_)));

    // B sees all of A's durable writes and continues.
    keeper_b.check().unwrap();
    for i in 0..10 {
        assert_eq!(
            db_b.get(format!("V/{i:04}")).await.unwrap().as_deref(),
            Some(&b"from-a"[..])
        );
    }
    db_b.put(b"V/from-b", b"b")
        .await
        .unwrap()
        .await_durable()
        .await
        .unwrap();
    db_b.flush().await.unwrap();

    // A fresh reader reconstructs the same state and never sees the zombie write.
    let reader = open_reader(store.clone(), "part-01", &opts, None)
        .await
        .unwrap();
    assert!(reader.get(b"V/zombie").await.unwrap().is_none());
    assert_eq!(
        reader.get(b"V/from-b").await.unwrap().as_deref(),
        Some(&b"b"[..])
    );
    reader.close().await.unwrap();
    db_b.close().await.unwrap();
    keeper_b.release().await.unwrap();
    let (rec, _) = leases.read("part-01").await.unwrap().unwrap();
    assert_eq!(rec.holder, "writer-b");
    assert_eq!(rec.endpoint, "http://b");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wiping_foyer_l2_loses_no_data() {
    let dir = tempfile::tempdir().unwrap();
    let backend = build_object_store(&local_cfg(dir.path())).unwrap();
    let store = backend.store.clone();
    let opts = DbOptions {
        manifest_poll_ms: 20,
        ..DbOptions::default()
    };
    let nvme = dir.path().join("nvme");
    let cache_cfg = FoyerCacheConfig {
        memory_capacity_mb: 1,
        nvme_path: Some(nvme.display().to_string()),
        nvme_capacity_mb: 64,
        admission_policy: AdmissionPolicy::WriteOnInsertion,
        ..FoyerCacheConfig::default()
    };

    // Write enough data to produce real SSTs, then flush memtables to L0.
    let db = open_writer(store.clone(), "part-01", &opts, None)
        .await
        .unwrap();
    let value = vec![7u8; 772];
    for i in 0..2_000 {
        db.put(format!("VEC/{i:06}"), &value).await.unwrap();
    }
    db.flush_with_options(FlushOptions {
        flush_type: FlushType::MemTable,
    })
    .await
    .unwrap();
    db.close().await.unwrap();

    let read_all = |reader: slatedb::DbReader| async move {
        let mut n = 0;
        for i in 0..2_000 {
            let v = reader.get(format!("VEC/{i:06}")).await.unwrap().unwrap();
            assert_eq!(v.len(), 772);
            n += 1;
        }
        reader.close().await.unwrap();
        n
    };

    // Cold read through the hybrid cache populates L2 on disk.
    let cache = build_db_cache(&cache_cfg).await.unwrap();
    assert!(matches!(cache.tiers, CacheTiers::Hybrid { .. }));
    let reader = open_reader(store.clone(), "part-01", &opts, Some(&cache))
        .await
        .unwrap();
    assert_eq!(read_all(reader).await, 2_000);
    cache.cache.close().await.unwrap();
    let l2_bytes: u64 = walk_size(&nvme);
    assert!(l2_bytes > 0, "L2 device should hold cached blocks");

    // Wipe the NVMe directory entirely and recover from object storage.
    std::fs::remove_dir_all(&nvme).unwrap();
    let cache = build_db_cache(&cache_cfg).await.unwrap();
    let reader = open_reader(store.clone(), "part-01", &opts, Some(&cache))
        .await
        .unwrap();
    assert_eq!(read_all(reader).await, 2_000);
    cache.cache.close().await.unwrap();
}

fn walk_size(p: &std::path::Path) -> u64 {
    let mut total = 0;
    if let Ok(rd) = std::fs::read_dir(p) {
        for e in rd.flatten() {
            let path = e.path();
            if path.is_dir() {
                total += walk_size(&path);
            } else if let Ok(m) = e.metadata() {
                total += m.len();
            }
        }
    }
    total
}
