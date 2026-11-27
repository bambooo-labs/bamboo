// SPDX-License-Identifier: Elastic-2.0
//! foyer-backed SlateDB block cache (`DbCache`).
//!
//! * `nvme_capacity == 0` (Tier 1 default) → memory-only [`FoyerCache`]: hot
//!   decompressed SST blocks (including `VEC/` blocks) stay in RAM without
//!   duplicating files that already live on local SSD.
//! * `nvme_capacity > 0` (Tier 2 default) → [`FoyerHybridCache`] with an L1
//!   RAM tier and an L2 `FsDevice` on `nvme_path`.
//!
//! The cache is plugged in exclusively through SlateDB's public `DbCache`
//! interface. It is purely a cache: wiping `nvme_path` loses no data.

use bamboo_core::config::{AdmissionPolicy, FoyerCacheConfig};
use bamboo_core::error::{BambooError, Result};
use slatedb::db_cache::foyer::{FoyerCache, FoyerCacheOptions};
use slatedb::db_cache::foyer_hybrid::FoyerHybridCache;
use slatedb::db_cache::{CachedEntry, DbCache};
use std::sync::Arc;

/// Which tiers a built cache uses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CacheTiers {
    MemoryOnly {
        memory_bytes: u64,
    },
    Hybrid {
        memory_bytes: u64,
        disk_bytes: u64,
        path: String,
    },
}

/// A built cache plus its tier description.
#[derive(Clone)]
pub struct BuiltCache {
    pub cache: Arc<dyn DbCache>,
    pub tiers: CacheTiers,
}

impl std::fmt::Debug for BuiltCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BuiltCache")
            .field("tiers", &self.tiers)
            .finish()
    }
}

const MIB: u64 = 1024 * 1024;
/// foyer block-engine block size for the L2 device.
const L2_BLOCK_SIZE: usize = 4 * 1024 * 1024;

/// Build the `DbCache` described by `[cache.foyer]`.
pub async fn build_db_cache(cfg: &FoyerCacheConfig) -> Result<BuiltCache> {
    let memory_bytes = cfg.memory_capacity_mb.max(1) * MIB;
    let disk_bytes = cfg.nvme_capacity_bytes();
    if disk_bytes == 0 {
        let cache = FoyerCache::new_with_opts(FoyerCacheOptions {
            max_capacity: memory_bytes,
            ..FoyerCacheOptions::default()
        });
        return Ok(BuiltCache {
            cache: Arc::new(cache),
            tiers: CacheTiers::MemoryOnly { memory_bytes },
        });
    }
    let path = cfg
        .nvme_path
        .clone()
        .filter(|p| !p.is_empty())
        .ok_or_else(|| BambooError::Config("cache.foyer.nvme_path is required for L2".into()))?;
    std::fs::create_dir_all(&path)
        .map_err(|e| BambooError::Storage(format!("create foyer dir {path}: {e}")))?;
    let policy = match cfg.admission_policy {
        AdmissionPolicy::WriteOnEviction => foyer::HybridCachePolicy::WriteOnEviction,
        AdmissionPolicy::WriteOnInsertion => foyer::HybridCachePolicy::WriteOnInsertion,
    };
    use foyer::DeviceBuilder;
    let device = foyer::FsDeviceBuilder::new(&path)
        .with_capacity(usize::try_from(disk_bytes).unwrap_or(usize::MAX))
        .build()
        .map_err(|e| BambooError::Storage(format!("foyer device at {path}: {e}")))?;
    let block_size = L2_BLOCK_SIZE.min(usize::try_from(disk_bytes / 4).unwrap_or(L2_BLOCK_SIZE));
    let hybrid = foyer::HybridCacheBuilder::new()
        .with_name("bamboo-foyer")
        .with_policy(policy)
        .memory(usize::try_from(memory_bytes).unwrap_or(usize::MAX))
        .with_weighter(|_, v: &CachedEntry| v.size())
        .storage()
        .with_io_engine_config(foyer::PsyncIoEngineConfig::new())
        .with_engine_config(foyer::BlockEngineConfig::new(device).with_block_size(block_size))
        .build()
        .await
        .map_err(|e| BambooError::Storage(format!("foyer hybrid cache: {e}")))?;
    Ok(BuiltCache {
        cache: Arc::new(FoyerHybridCache::new_with_cache(hybrid)),
        tiers: CacheTiers::Hybrid {
            memory_bytes,
            disk_bytes,
            path,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn memory_only_when_l2_disabled() {
        let c = build_db_cache(&FoyerCacheConfig::default()).await.unwrap();
        assert!(matches!(c.tiers, CacheTiers::MemoryOnly { .. }));
    }

    #[tokio::test]
    async fn hybrid_when_l2_enabled() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = FoyerCacheConfig {
            memory_capacity_mb: 4,
            nvme_path: Some(dir.path().join("foyer").display().to_string()),
            nvme_capacity_mb: 64,
            admission_policy: AdmissionPolicy::WriteOnInsertion,
            ..FoyerCacheConfig::default()
        };
        let c = build_db_cache(&cfg).await.unwrap();
        assert!(matches!(c.tiers, CacheTiers::Hybrid { disk_bytes, .. } if disk_bytes == 64 * MIB));
        c.cache.close().await.unwrap();
    }
}
