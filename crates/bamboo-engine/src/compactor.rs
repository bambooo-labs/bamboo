// SPDX-License-Identifier: Elastic-2.0
//! Standalone Compactor/GC role for disaggregated deployments.
//!
//! In single-binary mode (`bamboo serve`) the writer runs SlateDB's embedded
//! compactor instead (`engine.embedded_compactor = true`).

use bamboo_core::error::Result;
use bamboo_storage::db::{build_compactor, map_slate_err, run_gc_once};
use slatedb::object_store::ObjectStore;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

/// Run the compactor and periodic garbage collection for `partition` until
/// `shutdown` resolves.
pub async fn run_compactor_until(
    store: Arc<dyn ObjectStore>,
    partition: &str,
    gc_interval: Duration,
    shutdown: impl Future<Output = ()>,
) -> Result<()> {
    let compactor = Arc::new(build_compactor(store.clone(), partition));
    let runner = {
        let c = compactor.clone();
        tokio::spawn(async move { c.run().await })
    };
    let gc = {
        let store = store.clone();
        let partition = partition.to_string();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(gc_interval).await;
                run_gc_once(store.clone(), &partition).await;
            }
        })
    };
    shutdown.await;
    gc.abort();
    let stop = compactor.stop().await.map_err(map_slate_err);
    runner.abort();
    stop
}
