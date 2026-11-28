// SPDX-License-Identifier: Elastic-2.0
//! Object store construction for every tier.
//!
//! * `memory://`          → `InMemory` (unit tests)
//! * `file:///abs/path`   → `LocalFileSystem` wrapped in [`LocalConditionalStore`] (Tier 1)
//! * `s3://bucket/prefix` → `AmazonS3` with ETag conditional puts (Tier 2: AWS S3,
//!   Cloudflare R2, SeaweedFS, RustFS)
//!
//! All object store types come from `slatedb::object_store`, so the workspace
//! compiles against exactly one `object_store` version.

use async_trait::async_trait;
use bamboo_core::config::StorageConfig;
use bamboo_core::error::{BambooError, Result};
use bamboo_core::storage_url::{S3Location, StorageLocation};
use futures::stream::BoxStream;
use slatedb::object_store::aws::{AmazonS3Builder, S3ConditionalPut};
use slatedb::object_store::local::LocalFileSystem;
use slatedb::object_store::memory::InMemory;
use slatedb::object_store::path::Path;
use slatedb::object_store::prefix::PrefixStore;
use slatedb::object_store::{
    CopyOptions, GetOptions, GetResult, ListResult, MultipartUpload, ObjectMeta, ObjectStore,
    ObjectStoreExt, PutMode, PutMultipartOptions, PutOptions, PutPayload, PutResult, RenameOptions,
};
use std::fmt;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;

/// Which backend a URL resolved to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BackendKind {
    Memory,
    Local { root: PathBuf },
    S3 { bucket: String, prefix: String },
}

/// A constructed object store plus a description of where it points.
#[derive(Clone, Debug)]
pub struct StorageBackend {
    pub store: Arc<dyn ObjectStore>,
    pub kind: BackendKind,
}

impl StorageBackend {
    /// `true` for `file://` and `memory://` (no network round-trips), which
    /// is when the foyer L2 tier is redundant.
    pub fn is_local(&self) -> bool {
        !matches!(self.kind, BackendKind::S3 { .. })
    }
}

/// Map an `object_store` error to [`BambooError`], preserving precondition semantics.
pub fn map_os_err(e: slatedb::object_store::Error) -> BambooError {
    use slatedb::object_store::Error as E;
    match e {
        E::Precondition { .. } | E::AlreadyExists { .. } => {
            BambooError::Precondition(e.to_string())
        }
        E::NotFound { .. } => BambooError::NotFound(e.to_string()),
        other => BambooError::Storage(other.to_string()),
    }
}

/// Build the object store described by `[storage]` (see
/// [`bamboo_core::storage_url`] for the connection-string forms).
pub fn build_object_store(cfg: &StorageConfig) -> Result<StorageBackend> {
    match cfg.resolve()? {
        StorageLocation::Memory => Ok(StorageBackend {
            store: Arc::new(InMemory::new()),
            kind: BackendKind::Memory,
        }),
        StorageLocation::Local { root } => Ok(StorageBackend {
            store: Arc::new(LocalConditionalStore::new(&root)?),
            kind: BackendKind::Local { root },
        }),
        StorageLocation::S3(loc) => build_s3(loc),
    }
}

fn build_s3(loc: S3Location) -> Result<StorageBackend> {
    let mut b = AmazonS3Builder::from_env()
        .with_bucket_name(&loc.bucket)
        .with_region(&loc.region)
        .with_conditional_put(S3ConditionalPut::ETagMatch)
        .with_virtual_hosted_style_request(!loc.path_style)
        .with_allow_http(loc.allow_http);
    if let Some(ep) = &loc.endpoint {
        b = b.with_endpoint(ep);
    }
    if let Some(c) = &loc.credentials {
        b = b
            .with_access_key_id(&c.access_key_id)
            .with_secret_access_key(&c.secret_access_key);
    }
    let s3 = b.build().map_err(map_os_err)?;
    let store: Arc<dyn ObjectStore> = if loc.prefix.is_empty() {
        Arc::new(s3)
    } else {
        Arc::new(PrefixStore::new(s3, loc.prefix.as_str()))
    };
    Ok(StorageBackend {
        store,
        kind: BackendKind::S3 {
            bucket: loc.bucket,
            prefix: loc.prefix,
        },
    })
}

/// `LocalFileSystem` with `PutMode::Update` (If-Match) support.
///
/// `object_store`'s `LocalFileSystem` rejects conditional updates. This wrapper
/// serialises them through an OS advisory lock on `<root>/.bamboo-locks/cas.lock`
/// (held across processes on the same host), compares the current ETag and
/// then atomically replaces the file. `PutMode::Create` is delegated untouched
/// (it is already atomic via hard-link), as is every other operation.
#[derive(Debug)]
pub struct LocalConditionalStore {
    inner: LocalFileSystem,
    lock_path: PathBuf,
    root: PathBuf,
}

impl LocalConditionalStore {
    pub fn new(root: &std::path::Path) -> Result<Self> {
        std::fs::create_dir_all(root)
            .map_err(|e| BambooError::Storage(format!("create {}: {e}", root.display())))?;
        let lock_dir = root.join(".bamboo-locks");
        std::fs::create_dir_all(&lock_dir)
            .map_err(|e| BambooError::Storage(format!("create {}: {e}", lock_dir.display())))?;
        let inner = LocalFileSystem::new_with_prefix(root).map_err(map_os_err)?;
        Ok(LocalConditionalStore {
            inner,
            lock_path: lock_dir.join("cas.lock"),
            root: root.to_path_buf(),
        })
    }

    async fn lock(&self) -> slatedb::object_store::Result<std::fs::File> {
        let p = self.lock_path.clone();
        let res = tokio::task::spawn_blocking(move || -> std::io::Result<std::fs::File> {
            let f = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&p)?;
            f.lock()?;
            Ok(f)
        })
        .await;
        match res {
            Ok(Ok(f)) => Ok(f),
            Ok(Err(e)) => Err(generic_err(e.to_string())),
            Err(e) => Err(generic_err(e.to_string())),
        }
    }
}

fn generic_err(msg: String) -> slatedb::object_store::Error {
    slatedb::object_store::Error::Generic {
        store: "LocalConditionalStore",
        source: msg.into(),
    }
}

impl fmt::Display for LocalConditionalStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "LocalConditionalStore({})", self.root.display())
    }
}

#[async_trait]
impl ObjectStore for LocalConditionalStore {
    async fn put_opts(
        &self,
        location: &Path,
        payload: PutPayload,
        opts: PutOptions,
    ) -> slatedb::object_store::Result<PutResult> {
        let PutMode::Update(expected) = &opts.mode else {
            return self.inner.put_opts(location, payload, opts).await;
        };
        let expected = expected.clone();
        let guard = self.lock().await?;
        let result = async {
            let meta = match self.inner.head(location).await {
                Ok(m) => m,
                Err(slatedb::object_store::Error::NotFound { path, .. }) => {
                    return Err(slatedb::object_store::Error::Precondition {
                        path,
                        source: "object does not exist".into(),
                    })
                }
                Err(e) => return Err(e),
            };
            if expected.e_tag.is_some() && meta.e_tag != expected.e_tag {
                return Err(slatedb::object_store::Error::Precondition {
                    path: location.to_string(),
                    source: format!(
                        "etag mismatch: expected {:?}, found {:?}",
                        expected.e_tag, meta.e_tag
                    )
                    .into(),
                });
            }
            let overwrite = PutOptions {
                mode: PutMode::Overwrite,
                ..opts
            };
            self.inner.put_opts(location, payload, overwrite).await
        }
        .await;
        drop(guard);
        result
    }

    async fn put_multipart_opts(
        &self,
        location: &Path,
        opts: PutMultipartOptions,
    ) -> slatedb::object_store::Result<Box<dyn MultipartUpload>> {
        self.inner.put_multipart_opts(location, opts).await
    }

    async fn get_opts(
        &self,
        location: &Path,
        options: GetOptions,
    ) -> slatedb::object_store::Result<GetResult> {
        self.inner.get_opts(location, options).await
    }

    async fn get_ranges(
        &self,
        location: &Path,
        ranges: &[Range<u64>],
    ) -> slatedb::object_store::Result<Vec<bytes::Bytes>> {
        self.inner.get_ranges(location, ranges).await
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, slatedb::object_store::Result<Path>>,
    ) -> BoxStream<'static, slatedb::object_store::Result<Path>> {
        self.inner.delete_stream(locations)
    }

    fn list(
        &self,
        prefix: Option<&Path>,
    ) -> BoxStream<'static, slatedb::object_store::Result<ObjectMeta>> {
        self.inner.list(prefix)
    }

    fn list_with_offset(
        &self,
        prefix: Option<&Path>,
        offset: &Path,
    ) -> BoxStream<'static, slatedb::object_store::Result<ObjectMeta>> {
        self.inner.list_with_offset(prefix, offset)
    }

    async fn list_with_delimiter(
        &self,
        prefix: Option<&Path>,
    ) -> slatedb::object_store::Result<ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }

    async fn copy_opts(
        &self,
        from: &Path,
        to: &Path,
        options: CopyOptions,
    ) -> slatedb::object_store::Result<()> {
        self.inner.copy_opts(from, to, options).await
    }

    async fn rename_opts(
        &self,
        from: &Path,
        to: &Path,
        options: RenameOptions,
    ) -> slatedb::object_store::Result<()> {
        self.inner.rename_opts(from, to, options).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slatedb::object_store::UpdateVersion;

    #[tokio::test]
    async fn builds_memory_and_local_and_rejects_garbage() {
        let m = build_object_store(&StorageConfig::default()).unwrap();
        assert_eq!(m.kind, BackendKind::Memory);
        assert!(m.is_local());
        let dir = tempfile::tempdir().unwrap();
        let cfg = StorageConfig {
            url: format!("file://{}", dir.path().join("nested/root").display()),
            ..StorageConfig::default()
        };
        let l = build_object_store(&cfg).unwrap();
        assert!(matches!(l.kind, BackendKind::Local { .. }));
        assert!(dir.path().join("nested/root").is_dir());
        for bad in ["ftp://x", "file://relative/path", "s3://"] {
            let cfg = StorageConfig {
                url: bad.into(),
                ..StorageConfig::default()
            };
            assert!(build_object_store(&cfg).is_err(), "{bad}");
        }
    }

    #[tokio::test]
    async fn connection_strings_build_without_network() {
        for (url, bucket, prefix) in [
            ("r2://0123abcd/bamboo-memory/prod", "bamboo-memory", "prod"),
            (
                "s3://AKID:se%2Fcret@team-bucket?region=eu-west-1",
                "team-bucket",
                "",
            ),
            (
                "s3://local/p?endpoint=http://127.0.0.1:8333&path_style=true",
                "local",
                "p",
            ),
        ] {
            let b = build_object_store(&StorageConfig {
                url: url.into(),
                ..StorageConfig::default()
            })
            .unwrap();
            assert_eq!(
                b.kind,
                BackendKind::S3 {
                    bucket: bucket.into(),
                    prefix: prefix.into()
                },
                "{url}"
            );
        }
        let dir = tempfile::tempdir().unwrap();
        let bare = build_object_store(&StorageConfig {
            url: dir.path().join("bare").display().to_string(),
            ..StorageConfig::default()
        })
        .unwrap();
        assert!(matches!(bare.kind, BackendKind::Local { .. }));
    }

    #[tokio::test]
    async fn s3_builder_accepts_r2_style_config() {
        let cfg = StorageConfig {
            url: "s3://bamboo-memory/prod".into(),
            endpoint: "https://example.r2.cloudflarestorage.com".into(),
            region: "auto".into(),
            ..StorageConfig::default()
        };
        let b = build_object_store(&cfg).unwrap();
        assert_eq!(
            b.kind,
            BackendKind::S3 {
                bucket: "bamboo-memory".into(),
                prefix: "prod".into()
            }
        );
        assert!(!b.is_local());
        let bad = StorageConfig {
            conditional_put: "disabled".into(),
            ..cfg
        };
        assert!(build_object_store(&bad).is_err());
    }

    #[tokio::test]
    async fn local_store_supports_if_match() {
        let dir = tempfile::tempdir().unwrap();
        let s = LocalConditionalStore::new(dir.path()).unwrap();
        let p = Path::from("a/b.json");
        let r1 = s
            .put_opts(&p, PutPayload::from_static(b"v1"), PutMode::Create.into())
            .await
            .unwrap();
        let upd = |tag: Option<String>| {
            PutOptions::from(PutMode::Update(UpdateVersion {
                e_tag: tag,
                version: None,
            }))
        };
        let r2 = s
            .put_opts(&p, PutPayload::from_static(b"v2"), upd(r1.e_tag.clone()))
            .await
            .unwrap();
        assert_ne!(r1.e_tag, r2.e_tag);
        let stale = s
            .put_opts(&p, PutPayload::from_static(b"v3"), upd(r1.e_tag.clone()))
            .await;
        assert!(matches!(
            stale,
            Err(slatedb::object_store::Error::Precondition { .. })
        ));
        let body = s.get(&p).await.unwrap().bytes().await.unwrap();
        assert_eq!(&body[..], b"v2");
        let missing = s
            .put_opts(
                &Path::from("nope"),
                PutPayload::from_static(b"x"),
                upd(Some("x".into())),
            )
            .await;
        assert!(matches!(
            missing,
            Err(slatedb::object_store::Error::Precondition { .. })
        ));
    }
}
