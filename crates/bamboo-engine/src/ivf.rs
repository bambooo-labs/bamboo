// SPDX-License-Identifier: Elastic-2.0
//! The `VI/` IVF vector index: state, search, and building it.
//!
//! Layout (one version per training run):
//!
//! ```text
//! VI/meta                                  IvfMeta: active and building versions
//! VI/{version}/c/{cluster}                 cluster centre (f32 LE, probe_dims)
//! VI/{version}/l/{cluster}/{uuid}/{piece}  the vector, as stored under VEC/
//! VI/{version}/r/{uuid}/{piece}            its cluster (u32 LE), to remove it
//! ```
//!
//! Writes keep the index current in the same atomic batch as the vector
//! (see `GraphTx`). Building a new version runs in the writer, in batches:
//! the centres and a `building` marker commit first, so every later write
//! also lists its vectors in the new version; then the existing vectors are
//! listed page by page, each re-read inside its batch; then one write makes
//! the new version active; then the old version's keys are deleted. A
//! search uses the active version only, and falls back to the exact scan
//! when there is none or it belongs to another embedding model.

use crate::embed::VectorModel;
use crate::kv::KvRead;
use crate::writer::{Begin, PartitionWriter, WriteTxn};
use bamboo_core::config::VectorIndexConfig;
use bamboo_core::error::{BambooError, Result};
use bamboo_core::keys::{ivf_centroids_prefix, ivf_version_prefix, Key, P_VECTOR};
use bamboo_core::model::{decode_record, encode_record, now_micros, IvfMeta, IvfVersion};
use bamboo_index::ivf::{decode_centre, default_nlist, default_nprobe, encode_centre, Centroids};
use bamboo_index::vector::{encoded_model, QuantizedVec};
use serde::Serialize;
use std::sync::{Arc, Mutex};

/// Keys read or written per batch while building.
const PAGE: usize = 1_000;
/// k-means rounds.
const TRAIN_ITERS: usize = 10;

/// One loaded version: its record and centres.
#[derive(Debug)]
pub struct IvfVersionState {
    pub v: IvfVersion,
    pub centroids: Centroids,
}

/// What writes and searches need to know about the index.
#[derive(Debug, Default)]
pub struct IvfState {
    pub meta: IvfMeta,
    pub active: Option<Arc<IvfVersionState>>,
    pub building: Option<Arc<IvfVersionState>>,
}

impl IvfState {
    /// Versions a new vector must be listed in.
    pub fn versions(&self) -> impl Iterator<Item = &IvfVersionState> {
        self.active
            .iter()
            .chain(self.building.iter())
            .map(|v| v.as_ref())
    }
}

pub async fn read_meta(kv: &dyn KvRead) -> Result<IvfMeta> {
    match kv.get(&Key::IvfMeta.encode()?).await? {
        Some(b) => decode_record(&b),
        None => Ok(IvfMeta::default()),
    }
}

/// Load one version, or `None` if its centres are missing or unreadable
/// (the version is then ignored until the next build replaces it). Read
/// errors are returned.
async fn load_version(kv: &dyn KvRead, v: &IvfVersion) -> Result<Option<IvfVersionState>> {
    let mut centres = vec![Vec::new(); v.nlist as usize];
    for (k, val) in kv
        .scan_prefix(&ivf_centroids_prefix(v.version), usize::MAX)
        .await?
    {
        if let Ok(Key::IvfCentroid { cluster, .. }) = Key::decode(&k) {
            if let Some(slot) = centres.get_mut(cluster as usize) {
                *slot = decode_centre(&val).unwrap_or_default();
            }
        }
    }
    let dims = v.probe_dims as usize;
    if centres.is_empty() || centres.iter().any(|c| c.len() != dims) {
        tracing::warn!(
            "vector index version {:016x} has missing or damaged cluster centres; \
             searches scan every vector until it is rebuilt",
            v.version
        );
        return Ok(None);
    }
    Ok(Some(IvfVersionState {
        v: v.clone(),
        centroids: Centroids {
            probe_dims: dims,
            centres,
        },
    }))
}

/// Load the index state, or `None` when there is no index.
pub async fn load(kv: &dyn KvRead) -> Result<Option<Arc<IvfState>>> {
    let meta = read_meta(kv).await?;
    load_for(kv, meta).await
}

async fn load_for(kv: &dyn KvRead, meta: IvfMeta) -> Result<Option<Arc<IvfState>>> {
    if meta.active.is_none() && meta.building.is_none() {
        return Ok(None);
    }
    let active = match &meta.active {
        Some(v) => load_version(kv, v).await?.map(Arc::new),
        None => None,
    };
    let building = match &meta.building {
        Some(v) => load_version(kv, v).await?.map(Arc::new),
        None => None,
    };
    Ok(Some(Arc::new(IvfState {
        meta,
        active,
        building,
    })))
}

/// The loaded index of one partition, reloaded only when `VI/meta` changes
/// (one point read per statement).
#[derive(Debug, Default)]
pub struct IvfCache {
    cached: Mutex<Option<Arc<IvfState>>>,
}

impl IvfCache {
    pub async fn current(&self, kv: &dyn KvRead) -> Result<Option<Arc<IvfState>>> {
        let meta = read_meta(kv).await?;
        let hit = self
            .cached
            .lock()
            .ok()
            .and_then(|c| c.clone())
            .filter(|s| s.meta == meta);
        if let Some(s) = hit {
            return Ok(Some(s));
        }
        let fresh = load_for(kv, meta).await?;
        if let Ok(mut c) = self.cached.lock() {
            c.clone_from(&fresh);
        }
        Ok(fresh)
    }
}

/// How a search uses the index.
#[derive(Clone, Debug)]
pub struct IvfSearch {
    pub version: Arc<IvfVersionState>,
    pub nprobe: usize,
}

impl PartialEq for IvfSearch {
    fn eq(&self, other: &Self) -> bool {
        self.version.v == other.version.v && self.nprobe == other.nprobe
    }
}

impl IvfSearch {
    /// The search to run for queries of the model tagged `tag`, if the
    /// active version serves it: only that model's writes keep it current.
    pub fn choose(
        state: Option<&IvfState>,
        cfg: &VectorIndexConfig,
        dims: usize,
        tag: u64,
    ) -> Option<IvfSearch> {
        if !cfg.enabled {
            return None;
        }
        let v = state?.active.clone()?;
        if v.v.dims as usize != dims || v.v.model_tag != tag {
            return None;
        }
        let nprobe = if cfg.nprobe == 0 {
            default_nprobe(v.centroids.nlist())
        } else {
            cfg.nprobe
        };
        Some(IvfSearch { version: v, nprobe })
    }
}

/// What a maintenance run did.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct IvfReport {
    pub partition: String,
    /// `built`, `current`, `too-small`, `disabled`, `mixed-models` or `empty`.
    pub action: String,
    pub version: Option<String>,
    pub vectors: u64,
    pub indexed: u64,
    pub nlist: u32,
}

async fn fresh(writer: &PartitionWriter) -> Result<Box<WriteTxn>> {
    match writer.begin(None).await? {
        Begin::Fresh(mut t) => {
            t.audit = crate::audit::AuditContext::system("vector-index");
            Ok(t)
        }
        Begin::Duplicate(_) => Err(BambooError::Internal(
            "a write without an idempotency key was reported as a duplicate".into(),
        )),
    }
}

/// Visit every `VEC/` entry, page by page.
async fn for_each_vector(
    kv: &dyn KvRead,
    mut f: impl FnMut(&[u8], &[u8]) -> Result<()>,
) -> Result<()> {
    let mut after: Option<Vec<u8>> = None;
    loop {
        let page = kv.scan_range(P_VECTOR, after.as_deref(), PAGE).await?;
        for (k, v) in &page {
            f(k, v)?;
        }
        match page.last() {
            Some((k, _)) if page.len() == PAGE => after = Some(k.to_vec()),
            _ => return Ok(()),
        }
    }
}

/// Build a new index version if the store needs one: none yet and at least
/// `min_vectors` vectors, the store has grown by `retrain_growth`, or the
/// embedding model changed. `force` builds whenever there are vectors.
/// `model` is the current embedding model: the index serves only searches
/// with it, and lists the vectors it accepts.
pub async fn maintain(
    writer: &PartitionWriter,
    cfg: &VectorIndexConfig,
    model: VectorModel,
    force: bool,
) -> Result<IvfReport> {
    let tag = model.tag;
    let mut report = IvfReport {
        partition: writer.partition().to_string(),
        ..IvfReport::default()
    };
    if !cfg.enabled {
        report.action = "disabled".into();
        return Ok(report);
    }
    let dims = writer.config().default_vec_dims;
    let probe_dims = match cfg.probe_dims {
        0 => dims.max(1),
        n => n.clamp(1, dims.max(1)),
    };
    let db = writer.db();
    let kv: &dyn KvRead = db.as_ref();

    // Count vectors and sample the ones of this model (heads only).
    let (mut total, mut foreign) = (0u64, 0u64);
    let mut sample: Vec<Vec<f32>> = Vec::new();
    let cap = cfg.train_sample.max(1);
    let mut seen = 0u64;
    let mut rng = 0x2545_F491_4F6C_DD1Du64;
    for_each_vector(kv, |_, v| {
        total += 1;
        if !model.accepts(encoded_model(v, dims)?) {
            foreign += 1;
            return Ok(());
        }
        seen += 1;
        let head: Vec<f32> = QuantizedVec::from_bytes(v, dims)?
            .to_f32()
            .into_iter()
            .take(probe_dims)
            .collect();
        // Reservoir sampling keeps a uniform sample of at most `cap`.
        if sample.len() < cap {
            sample.push(head);
        } else {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            let j = (rng % seen) as usize;
            if j < cap {
                sample[j] = head;
            }
        }
        Ok(())
    })
    .await?;
    report.vectors = total;

    let meta = read_meta(kv).await?;
    let stale = meta.active.as_ref().is_some_and(|a| {
        a.model_tag != tag
            || a.dims as usize != dims
            || total as f64 >= a.trained_on as f64 * cfg.retrain_growth.max(1.0)
    });
    // A `building` marker left at the start means a build was interrupted:
    // finish the job (its keys are dropped once the new version is active).
    // A version with damaged centres is rebuilt too.
    let damaged = match load_for(kv, meta.clone()).await? {
        Some(s) => s.active.is_none() && meta.active.is_some(),
        None => false,
    };
    let needed = force
        || stale
        || damaged
        || meta.building.is_some()
        || (meta.active.is_none() && total >= cfg.min_vectors);
    if total == 0 {
        report.action = "empty".into();
        return Ok(report);
    }
    if foreign > 0 {
        // Indexing only some vectors would make searches miss the rest.
        report.action = "mixed-models".into();
        return Ok(report);
    }
    if !needed {
        report.action = if meta.active.is_some() {
            "current"
        } else {
            "too-small"
        }
        .into();
        return Ok(report);
    }

    // Learn the centres off the async threads.
    let nlist = default_nlist(seen as usize);
    let centroids = tokio::task::spawn_blocking(move || {
        Centroids::train(&sample, nlist, probe_dims, TRAIN_ITERS)
    })
    .await
    .map_err(|e| BambooError::Internal(format!("vector index training failed: {e}")))??;
    let version = IvfVersion {
        version: u64::try_from(now_micros()).unwrap_or(0).max(
            meta.active
                .iter()
                .chain(meta.building.iter())
                .map(|v| v.version + 1)
                .max()
                .unwrap_or(0),
        ),
        model_tag: tag,
        dims: u32::try_from(dims).unwrap_or(u32::MAX),
        probe_dims: u32::try_from(centroids.probe_dims).unwrap_or(u32::MAX),
        nlist: u32::try_from(centroids.nlist()).unwrap_or(u32::MAX),
        trained_on: total,
        trained_at: now_micros(),
    };
    let old: Vec<u64> = meta
        .active
        .iter()
        .chain(meta.building.iter())
        .map(|v| v.version)
        .collect();

    // 1. Centres and the building marker: from now on writes list their
    //    vectors in the new version too.
    let mut txn = fresh(writer).await?;
    for (i, c) in centroids.centres.iter().enumerate() {
        let cluster = u32::try_from(i).unwrap_or(u32::MAX);
        txn.tx.put(
            Key::IvfCentroid {
                version: version.version,
                cluster,
            }
            .encode()?,
            encode_centre(c),
        );
    }
    let building = IvfMeta {
        active: meta.active.clone(),
        building: Some(version.clone()),
    };
    txn.tx
        .put(Key::IvfMeta.encode()?, encode_record(&building)?);
    writer.commit(txn, "{}".into()).await?;

    // 2. List existing vectors, re-reading each inside its batch so a
    //    vector changed or deleted meanwhile is not listed stale.
    let mut after: Option<Vec<u8>> = None;
    loop {
        let page = kv.scan_range(P_VECTOR, after.as_deref(), PAGE).await?;
        let mut txn = fresh(writer).await?;
        for (k, _) in &page {
            let (id, piece) = match Key::decode(k)? {
                Key::Vector(id) => (id, 0),
                Key::VectorPiece { id, piece } => (id, piece),
                _ => continue,
            };
            let Some(v) = txn.tx.get(k).await? else {
                continue;
            };
            if !model.accepts(encoded_model(&v, dims)?) {
                continue;
            }
            let cluster = centroids.assign(&QuantizedVec::from_bytes(&v, dims)?.to_f32());
            // A write during the build may have listed it already: drop that
            // listing if it is in another cluster, so none is left orphaned.
            let owner = Key::IvfOwner {
                version: version.version,
                id,
                piece,
            }
            .encode()?;
            if let Some(old) = txn.tx.get(&owner).await? {
                let old = <[u8; 4]>::try_from(old.as_ref())
                    .ok()
                    .map(u32::from_le_bytes)
                    .filter(|c| *c != cluster);
                if let Some(old) = old {
                    txn.tx.delete(
                        Key::IvfEntry {
                            version: version.version,
                            cluster: old,
                            id,
                            piece,
                        }
                        .encode()?,
                    );
                }
            }
            txn.tx.put(
                Key::IvfEntry {
                    version: version.version,
                    cluster,
                    id,
                    piece,
                }
                .encode()?,
                v.to_vec(),
            );
            txn.tx.put(
                Key::IvfOwner {
                    version: version.version,
                    id,
                    piece,
                }
                .encode()?,
                cluster.to_le_bytes().to_vec(),
            );
            report.indexed += 1;
        }
        writer.commit(txn, "{}".into()).await?;
        match page.last() {
            Some((k, _)) if page.len() == PAGE => after = Some(k.to_vec()),
            _ => break,
        }
    }

    // 3. Switch searches to the new version.
    let mut txn = fresh(writer).await?;
    let done = IvfMeta {
        active: Some(version.clone()),
        building: None,
    };
    txn.tx.put(Key::IvfMeta.encode()?, encode_record(&done)?);
    writer.commit(txn, "{}".into()).await?;

    // 4. Drop the old versions.
    for v in old.into_iter().filter(|v| *v != version.version) {
        drop_version(writer, v).await?;
    }
    report.action = "built".into();
    report.version = Some(format!("{:016x}", version.version));
    report.nlist = version.nlist;
    Ok(report)
}

/// Delete every key of index version `v` (no longer referenced by `VI/meta`).
async fn drop_version(writer: &PartitionWriter, v: u64) -> Result<()> {
    let prefix = ivf_version_prefix(v);
    let db = writer.db();
    let kv: &dyn KvRead = db.as_ref();
    loop {
        let page = kv.scan_prefix(&prefix, PAGE).await?;
        if page.is_empty() {
            return Ok(());
        }
        let mut txn = fresh(writer).await?;
        for (k, _) in &page {
            txn.tx.delete(k.to_vec());
        }
        writer.commit(txn, "{}".into()).await?;
    }
}
