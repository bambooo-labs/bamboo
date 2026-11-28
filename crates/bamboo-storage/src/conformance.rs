// SPDX-License-Identifier: Elastic-2.0
//! Storage conformance suite (`bamboo conformance --config ...`).
//!
//! Validates that a backend provides the semantics `bamboo` relies on:
//!
//! 1. `put-if-absent`          — `If-None-Match: *` create, second create rejected
//! 2. `put-if-match`           — `If-Match: <etag>` update succeeds
//! 3. `conflicting-put`        — stale `If-Match` returns `Precondition`
//! 4. `read-after-write`       — strong read-after-write consistency
//! 5. `prefix-list`            — listing returns exactly the objects under a prefix
//! 6. `range-get`              — byte-range GET
//! 7. `multipart-upload`       — multipart upload assembles parts in order
//! 8. `two-writer-fencing`     — lease contention, takeover and fencing
//!
//! All objects live under `_conformance/{uuid}/` and are deleted afterwards.

use crate::lease::LeaseManager;
use bamboo_core::error::BambooError;
use futures::TryStreamExt;
use serde::Serialize;
use slatedb::object_store::path::Path;
use slatedb::object_store::{
    ObjectStore, ObjectStoreExt, PutMode, PutOptions, PutPayload, UpdateVersion,
};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Instant;

/// Outcome of one check.
#[derive(Clone, Debug, Serialize)]
pub struct CheckResult {
    pub name: &'static str,
    pub passed: bool,
    pub detail: String,
    pub millis: u128,
}

/// Full report.
#[derive(Clone, Debug, Serialize)]
pub struct ConformanceReport {
    pub checks: Vec<CheckResult>,
}

impl ConformanceReport {
    pub fn passed(&self) -> bool {
        self.checks.len() == CHECKS.len() && self.checks.iter().all(|c| c.passed)
    }

    pub fn render(&self) -> String {
        let mut s = String::new();
        for c in &self.checks {
            s.push_str(&format!(
                "[{}] {:<20} {:>6} ms  {}\n",
                if c.passed { "PASS" } else { "FAIL" },
                c.name,
                c.millis,
                c.detail
            ));
        }
        let n = self.checks.iter().filter(|c| c.passed).count();
        s.push_str(&format!("{n}/{} checks passed\n", self.checks.len()));
        s
    }
}

/// Names of the eight checks, in execution order.
pub const CHECKS: [&str; 8] = [
    "put-if-absent",
    "put-if-match",
    "conflicting-put",
    "read-after-write",
    "prefix-list",
    "range-get",
    "multipart-upload",
    "two-writer-fencing",
];

type CheckOutcome = std::result::Result<String, String>;

fn err<E: std::fmt::Display>(e: E) -> String {
    e.to_string()
}

fn update(etag: Option<String>) -> PutOptions {
    PutOptions::from(PutMode::Update(UpdateVersion {
        e_tag: etag,
        version: None,
    }))
}

/// Size of each multipart part (S3 requires ≥ 5 MiB for all but the last).
const PART_SIZE: usize = 5 * 1024 * 1024;

/// Run all eight checks against `store`.
pub async fn run_conformance(store: Arc<dyn ObjectStore>) -> ConformanceReport {
    let root = format!("_conformance/{}", uuid::Uuid::now_v7());
    let mut checks = Vec::new();
    for name in CHECKS {
        let start = Instant::now();
        let res = run_check(name, &store, &root).await;
        let (passed, detail) = match res {
            Ok(d) => (true, d),
            Err(d) => (false, d),
        };
        checks.push(CheckResult {
            name,
            passed,
            detail,
            millis: start.elapsed().as_millis(),
        });
    }
    // Best-effort cleanup.
    let prefix = Path::from(root.as_str());
    if let Ok(objs) = store.list(Some(&prefix)).try_collect::<Vec<_>>().await {
        for o in objs {
            let _ = store.delete(&o.location).await;
        }
    }
    let _ = store
        .delete(&crate::lease::lease_path(&lease_partition(&root)))
        .await;
    ConformanceReport { checks }
}

fn lease_partition(root: &str) -> String {
    format!("conformance-{}", root.rsplit('/').next().unwrap_or("x"))
}

async fn run_check(name: &str, store: &Arc<dyn ObjectStore>, root: &str) -> CheckOutcome {
    let p = |s: &str| Path::from(format!("{root}/{s}"));
    match name {
        "put-if-absent" => {
            let path = p("absent.bin");
            store
                .put_opts(
                    &path,
                    PutPayload::from_static(b"one"),
                    PutMode::Create.into(),
                )
                .await
                .map_err(err)?;
            match store
                .put_opts(
                    &path,
                    PutPayload::from_static(b"two"),
                    PutMode::Create.into(),
                )
                .await
            {
                Err(slatedb::object_store::Error::AlreadyExists { .. }) => {}
                Err(e) => return Err(format!("second create returned wrong error: {e}")),
                Ok(_) => return Err("second If-None-Match create succeeded".into()),
            }
            let body = store
                .get(&path)
                .await
                .map_err(err)?
                .bytes()
                .await
                .map_err(err)?;
            if &body[..] != b"one" {
                return Err("create-if-absent overwrote existing object".into());
            }
            Ok("second create rejected with AlreadyExists".into())
        }
        "put-if-match" => {
            let path = p("match.bin");
            let r = store
                .put_opts(
                    &path,
                    PutPayload::from_static(b"v1"),
                    PutMode::Create.into(),
                )
                .await
                .map_err(err)?;
            let etag = r
                .e_tag
                .ok_or_else(|| "backend returned no ETag on PUT".to_string())?;
            store
                .put_opts(&path, PutPayload::from_static(b"v2"), update(Some(etag)))
                .await
                .map_err(err)?;
            let body = store
                .get(&path)
                .await
                .map_err(err)?
                .bytes()
                .await
                .map_err(err)?;
            if &body[..] != b"v2" {
                return Err("If-Match update not visible".into());
            }
            Ok("If-Match update applied".into())
        }
        "conflicting-put" => {
            let path = p("conflict.bin");
            let r1 = store
                .put_opts(
                    &path,
                    PutPayload::from_static(b"v1"),
                    PutMode::Create.into(),
                )
                .await
                .map_err(err)?;
            store
                .put_opts(
                    &path,
                    PutPayload::from_static(b"v2"),
                    update(r1.e_tag.clone()),
                )
                .await
                .map_err(err)?;
            match store
                .put_opts(&path, PutPayload::from_static(b"v3"), update(r1.e_tag))
                .await
            {
                Err(slatedb::object_store::Error::Precondition { .. }) => {
                    Ok("stale If-Match rejected with Precondition".into())
                }
                Err(e) => Err(format!("stale If-Match returned wrong error: {e}")),
                Ok(_) => Err("stale If-Match update succeeded".into()),
            }
        }
        "read-after-write" => {
            let path = p("raw.bin");
            for i in 0..5u8 {
                let payload = vec![i; 1024];
                store
                    .put(&path, PutPayload::from(payload.clone()))
                    .await
                    .map_err(err)?;
                let body = store
                    .get(&path)
                    .await
                    .map_err(err)?
                    .bytes()
                    .await
                    .map_err(err)?;
                if body.as_ref() != payload.as_slice() {
                    return Err(format!("stale read on iteration {i}"));
                }
            }
            Ok("5/5 overwrites immediately visible".into())
        }
        "prefix-list" => {
            for n in ["a", "b", "c"] {
                store
                    .put(&p(&format!("list/{n}")), PutPayload::from_static(b"x"))
                    .await
                    .map_err(err)?;
            }
            store
                .put(&p("list-sibling"), PutPayload::from_static(b"x"))
                .await
                .map_err(err)?;
            let mut names: Vec<String> = store
                .list(Some(&p("list")))
                .map_ok(|m| m.location.to_string())
                .try_collect()
                .await
                .map_err(err)?;
            names.sort();
            let expected: Vec<String> = ["a", "b", "c"]
                .iter()
                .map(|n| format!("{root}/list/{n}"))
                .collect();
            if names != expected {
                return Err(format!("listed {names:?}, expected {expected:?}"));
            }
            Ok("listed exactly 3 objects".into())
        }
        "range-get" => {
            let path = p("range.bin");
            let data: Vec<u8> = (0u8..=255).collect();
            store
                .put(&path, PutPayload::from(data))
                .await
                .map_err(err)?;
            let got = store.get_range(&path, 10..20).await.map_err(err)?;
            let expected: Vec<u8> = (10u8..20).collect();
            if got.as_ref() != expected.as_slice() {
                return Err(format!("range returned {got:?}"));
            }
            Ok("bytes 10..20 correct".into())
        }
        "multipart-upload" => {
            let path = p("multipart.bin");
            let mut up = store.put_multipart(&path).await.map_err(err)?;
            let part1 = vec![1u8; PART_SIZE];
            let part2 = vec![2u8; 1024];
            up.put_part(PutPayload::from(part1)).await.map_err(err)?;
            up.put_part(PutPayload::from(part2)).await.map_err(err)?;
            up.complete().await.map_err(err)?;
            let meta = store.head(&path).await.map_err(err)?;
            if meta.size != (PART_SIZE + 1024) as u64 {
                return Err(format!("assembled size {}", meta.size));
            }
            let tail = store
                .get_range(&path, (PART_SIZE as u64 - 1)..(PART_SIZE as u64 + 1))
                .await
                .map_err(err)?;
            if tail.as_ref() != [1u8, 2u8] {
                return Err("parts assembled out of order".into());
            }
            Ok(format!("{} bytes in 2 parts", PART_SIZE + 1024))
        }
        "two-writer-fencing" => {
            let part = lease_partition(root);
            let now = Arc::new(AtomicI64::new(chrono::Utc::now().timestamp_millis()));
            let c = now.clone();
            let m = LeaseManager::new(store.clone(), 60_000)
                .with_clock(Arc::new(move || c.load(Ordering::SeqCst)));
            let mut a = m.acquire(&part, "writer-a", "").await.map_err(err)?;
            match m.acquire(&part, "writer-b", "").await {
                Err(BambooError::LeaseHeld { .. }) => {}
                other => return Err(format!("B acquired a live lease: {other:?}")),
            }
            now.fetch_add(120_000, Ordering::SeqCst); // A pauses past its TTL
            let b = m.acquire(&part, "writer-b", "").await.map_err(err)?;
            if b.epoch() != a.epoch() + 1 {
                return Err(format!(
                    "epoch {} after takeover of {}",
                    b.epoch(),
                    a.epoch()
                ));
            }
            match m.renew(&mut a).await {
                Err(BambooError::Fenced(_)) => {}
                other => return Err(format!("zombie writer A renewed: {other:?}")),
            }
            m.release(&b).await.map_err(err)?;
            Ok(format!("B took over at epoch {}, A fenced", b.epoch()))
        }
        other => Err(format!("unknown check {other}")),
    }
}

/// Quick startup check that a backend supports the conditional writes Bamboo
/// relies on (create-if-absent, If-Match update, stale If-Match rejected).
/// Runs under `_preflight/{uuid}` and cleans up after itself. Three or four
/// requests, so it is cheap enough for every remote start.
pub async fn preflight(store: &Arc<dyn ObjectStore>) -> Result<(), String> {
    let root = format!("_preflight/{}", uuid::Uuid::now_v7());
    let mut failures = Vec::new();
    for name in ["put-if-absent", "put-if-match", "conflicting-put"] {
        if let Err(e) = run_check(name, store, &root).await {
            failures.push(format!("{name}: {e}"));
        }
    }
    let prefix = Path::from(root.as_str());
    if let Ok(objs) = store.list(Some(&prefix)).try_collect::<Vec<_>>().await {
        for o in objs {
            let _ = store.delete(&o.location).await;
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(format!(
            "storage does not support the conditional writes Bamboo needs ({}). \
             Check the endpoint, bucket and credentials; run `bamboo conformance` for details",
            failures.join("; ")
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::LocalConditionalStore;
    use slatedb::object_store::memory::InMemory;

    #[tokio::test]
    async fn in_memory_passes_all_checks() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let r = run_conformance(store.clone()).await;
        assert!(r.passed(), "{}", r.render());
        let left: Vec<_> = store.list(None).try_collect().await.unwrap();
        assert!(left.is_empty(), "conformance must clean up: {left:?}");
    }

    #[tokio::test]
    async fn local_filesystem_passes_all_checks() {
        let dir = tempfile::tempdir().unwrap();
        let store: Arc<dyn ObjectStore> = Arc::new(LocalConditionalStore::new(dir.path()).unwrap());
        let r = run_conformance(store).await;
        assert!(r.passed(), "{}", r.render());
        assert_eq!(r.checks.len(), 8);
    }

    #[tokio::test]
    async fn preflight_passes_on_good_backends_and_cleans_up() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        preflight(&store).await.unwrap();
        let left: Vec<_> = store.list(None).try_collect().await.unwrap();
        assert!(left.is_empty(), "{left:?}");
        let dir = tempfile::tempdir().unwrap();
        let local: Arc<dyn ObjectStore> = Arc::new(LocalConditionalStore::new(dir.path()).unwrap());
        preflight(&local).await.unwrap();
    }

    #[tokio::test]
    async fn preflight_explains_missing_conditional_writes() {
        let dir = tempfile::tempdir().unwrap();
        let raw: Arc<dyn ObjectStore> = Arc::new(
            slatedb::object_store::local::LocalFileSystem::new_with_prefix(dir.path()).unwrap(),
        );
        let e = preflight(&raw).await.unwrap_err();
        assert!(
            e.contains("put-if-match") && e.contains("bamboo conformance"),
            "{e}"
        );
    }

    #[tokio::test]
    async fn raw_local_filesystem_fails_if_match() {
        // Documents why LocalConditionalStore exists.
        let dir = tempfile::tempdir().unwrap();
        let raw =
            slatedb::object_store::local::LocalFileSystem::new_with_prefix(dir.path()).unwrap();
        let r = run_conformance(Arc::new(raw)).await;
        assert!(!r.passed());
        assert!(!r.checks[1].passed, "{}", r.render());
    }
}
