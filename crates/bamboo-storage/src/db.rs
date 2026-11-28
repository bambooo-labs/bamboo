// SPDX-License-Identifier: Elastic-2.0
//! Thin wrappers that open unmodified SlateDB writers, readers, compactors
//! and garbage collectors for one partition.

use crate::cache::BuiltCache;
use bamboo_core::error::{BambooError, Result};
use slatedb::config::{DbReaderOptions, Settings};
use slatedb::object_store::path::Path;
use slatedb::object_store::ObjectStore;
use slatedb::{CloseReason, Db, DbReader, ErrorKind};
use std::sync::Arc;
use std::time::Duration;

/// Options shared by every SlateDB handle of a partition.
#[derive(Clone, Debug)]
pub struct DbOptions {
    /// WAL group-commit interval.
    pub wal_flush_ms: u64,
    /// How often readers poll the manifest for new state.
    pub manifest_poll_ms: u64,
    /// Run the compactor inside the writer process (single-binary mode).
    pub embedded_compactor: bool,
}

impl Default for DbOptions {
    fn default() -> Self {
        DbOptions {
            wal_flush_ms: 10,
            manifest_poll_ms: 250,
            embedded_compactor: true,
        }
    }
}

/// Object-store path of a partition's SlateDB.
pub fn partition_path(partition: &str) -> Path {
    Path::from(partition)
}

/// Stable cache scope id per partition (so a shared cache never mixes blocks).
pub fn cache_scope(partition: &str) -> u64 {
    // FNV-1a
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in partition.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

/// Map SlateDB errors onto [`BambooError`], surfacing fencing explicitly.
pub fn map_slate_err(e: slatedb::Error) -> BambooError {
    match e.kind() {
        ErrorKind::Closed(CloseReason::Fenced) => BambooError::Fenced(e.to_string()),
        ErrorKind::Closed(_) => BambooError::Unavailable(format!("database closed: {e}")),
        ErrorKind::Unavailable => BambooError::Unavailable(e.to_string()),
        ErrorKind::Transaction => BambooError::Constraint(format!("transaction conflict: {e}")),
        ErrorKind::Invalid => BambooError::InvalidArgument(e.to_string()),
        ErrorKind::Data => BambooError::Storage(format!("data error: {e}")),
        _ => BambooError::Internal(e.to_string()),
    }
}

/// Writer-side SlateDB settings derived from [`DbOptions`].
pub fn writer_settings(opts: &DbOptions) -> Settings {
    let defaults = Settings::default();
    Settings {
        flush_interval: Some(Duration::from_millis(opts.wal_flush_ms.max(1))),
        manifest_poll_interval: Duration::from_millis(opts.manifest_poll_ms.max(10)),
        compactor_options: if opts.embedded_compactor {
            defaults.compactor_options.clone()
        } else {
            None
        },
        ..defaults
    }
}

/// Open the single writer `Db` for `partition`. Opening bumps SlateDB's writer
/// epoch in the manifest, which fences any older (zombie) writer.
pub async fn open_writer(
    store: Arc<dyn ObjectStore>,
    partition: &str,
    opts: &DbOptions,
    cache: Option<&BuiltCache>,
) -> Result<Db> {
    let mut b = Db::builder(partition_path(partition), store).with_settings(writer_settings(opts));
    b = match cache {
        Some(c) => b.with_db_cache(c.cache.clone(), cache_scope(partition)),
        None => b.with_db_cache_disabled(),
    };
    b.build().await.map_err(map_slate_err)
}

/// Open a stateless, read-only `DbReader` that follows the writer's manifest.
pub async fn open_reader(
    store: Arc<dyn ObjectStore>,
    partition: &str,
    opts: &DbOptions,
    cache: Option<&BuiltCache>,
) -> Result<DbReader> {
    let mut b = DbReader::builder(partition_path(partition), store).with_options(DbReaderOptions {
        manifest_poll_interval: Duration::from_millis(opts.manifest_poll_ms.max(10)),
        ..DbReaderOptions::default()
    });
    b = match cache {
        Some(c) => b.with_db_cache(c.cache.clone(), cache_scope(partition)),
        None => b.with_db_cache_disabled(),
    };
    b.build().await.map_err(map_slate_err)
}

/// Build a standalone compactor (disaggregated cloud deployments).
pub fn build_compactor(
    store: Arc<dyn ObjectStore>,
    partition: &str,
) -> slatedb::compactor::Compactor {
    slatedb::CompactorBuilder::new(partition_path(partition), store).build()
}

/// Run one standalone garbage-collection pass over `partition`.
pub async fn run_gc_once(store: Arc<dyn ObjectStore>, partition: &str) {
    slatedb::GarbageCollectorBuilder::new(partition_path(partition), store)
        .build()
        .run_gc_once()
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use slatedb::object_store::memory::InMemory;

    #[tokio::test]
    async fn writer_then_reader_sees_durable_data() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let opts = DbOptions {
            manifest_poll_ms: 20,
            ..DbOptions::default()
        };
        let db = open_writer(store.clone(), "part-01", &opts, None)
            .await
            .unwrap();
        db.put(b"V/x", b"1")
            .await
            .unwrap()
            .await_durable()
            .await
            .unwrap();
        db.flush().await.unwrap();
        let r = open_reader(store.clone(), "part-01", &opts, None)
            .await
            .unwrap();
        assert_eq!(r.get(b"V/x").await.unwrap().as_deref(), Some(&b"1"[..]));
        r.close().await.unwrap();
        db.close().await.unwrap();
    }

    #[tokio::test]
    async fn second_writer_fences_the_first() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let opts = DbOptions::default();
        let a = open_writer(store.clone(), "p", &opts, None).await.unwrap();
        a.put(b"k", b"a")
            .await
            .unwrap()
            .await_durable()
            .await
            .unwrap();
        let b = open_writer(store.clone(), "p", &opts, None).await.unwrap();
        // Zombie writer A must not be able to make new writes durable.
        let late = async {
            a.put(b"k", b"zombie").await?.await_durable().await?;
            a.flush().await
        }
        .await;
        assert!(late.is_err(), "zombie write must be fenced");
        assert!(matches!(
            map_slate_err(late.unwrap_err()),
            BambooError::Fenced(_)
        ));
        assert_eq!(b.get(b"k").await.unwrap().as_deref(), Some(&b"a"[..]));
        b.close().await.unwrap();
    }

    #[test]
    fn cache_scope_is_stable_and_distinct() {
        assert_eq!(cache_scope("part-01"), cache_scope("part-01"));
        assert_ne!(cache_scope("part-01"), cache_scope("part-02"));
    }
}
