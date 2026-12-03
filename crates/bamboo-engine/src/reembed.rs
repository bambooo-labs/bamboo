// SPDX-License-Identifier: Elastic-2.0
//! `bamboo reembed`: rebuild stored vectors with the configured embedding
//! model, after changing models or prefixes.
//!
//! Only the derived `VEC/` entries change; facts, ids and history do not.
//! Each batch commits as one atomic write through the partition's fenced
//! writer, and vectors already made by the current model are skipped, so an
//! interrupted run can simply be started again.

use crate::embed::{embed_documents, Embedder};
use crate::graph::get_vertex;
use crate::kv::KvRead;
use crate::recall::FACT_LABEL;
use crate::writer::{Begin, PartitionWriter};
use bamboo_core::error::{BambooError, Result};
use bamboo_core::keys::{label_prefix, Key, P_VECTOR};
use bamboo_core::ObjectId;
use bamboo_index::vector::encoded_model;
use serde::Serialize;
use std::collections::BTreeSet;

/// Texts embedded per request and per atomic write.
pub const DEFAULT_REEMBED_BATCH: usize = 64;

/// What one partition's run did.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ReembedReport {
    pub partition: String,
    /// Vectors rebuilt with the current model.
    pub reembedded: usize,
    /// Memories that had no vector (stored while embeddings were off or down).
    pub added: usize,
    /// Vectors already made by the current model.
    pub current: usize,
    /// Vectors on objects with no `text`, which cannot be rebuilt.
    pub without_text: usize,
    /// Of those, how many were removed (`drop_without_text`).
    pub dropped: usize,
}

/// Rebuild every vector in `writer`'s partition that the current model did
/// not make, and add vectors to memories that have none.
pub async fn reembed(
    writer: &PartitionWriter,
    embedder: &dyn Embedder,
    batch: usize,
    drop_without_text: bool,
) -> Result<ReembedReport> {
    let dims = writer.config().default_vec_dims;
    if embedder.dims() != dims {
        return Err(BambooError::Config(format!(
            "the embedding model returns {} dimensions but the partition stores {dims}",
            embedder.dims()
        )));
    }
    let tag = embedder.model_tag();
    let db = writer.db();
    let kv: &dyn KvRead = db.as_ref();
    let mut report = ReembedReport {
        partition: writer.partition().to_string(),
        ..ReembedReport::default()
    };

    // Vectors to rebuild, and every object that already has one.
    let mut stale: BTreeSet<ObjectId> = BTreeSet::new();
    let mut has_vector: BTreeSet<ObjectId> = BTreeSet::new();
    for (k, v) in kv.scan_prefix(P_VECTOR, usize::MAX).await? {
        if let Key::Vector(id) = Key::decode(&k)? {
            has_vector.insert(id);
            if tag != 0 && encoded_model(&v, dims)? == Some(tag) {
                report.current += 1;
            } else {
                stale.insert(id);
            }
        }
    }
    // Memories with no vector at all.
    let mut missing: BTreeSet<ObjectId> = BTreeSet::new();
    for (k, _) in kv
        .scan_prefix(&label_prefix(FACT_LABEL)?, usize::MAX)
        .await?
    {
        if let Key::Label { id, .. } = Key::decode(&k)? {
            if !has_vector.contains(&id) {
                missing.insert(id);
            }
        }
    }

    let mut todo: Vec<(ObjectId, String, bool)> = Vec::new();
    let mut drop: Vec<ObjectId> = Vec::new();
    for (id, had) in stale
        .iter()
        .map(|id| (*id, true))
        .chain(missing.iter().map(|id| (*id, false)))
    {
        let text = get_vertex(kv, &id)
            .await?
            .and_then(|v| v.text().map(str::to_string))
            .filter(|t| !t.trim().is_empty());
        match text {
            Some(t) => todo.push((id, t, had)),
            None if had => {
                report.without_text += 1;
                if drop_without_text {
                    drop.push(id);
                }
            }
            None => {}
        }
    }

    for chunk in todo.chunks(batch.max(1)) {
        let texts: Vec<String> = chunk.iter().map(|(_, t, _)| t.trim().to_string()).collect();
        let vectors = embed_documents(embedder, &texts).await?;
        let mut txn = fresh(writer).await?;
        txn.tx.vector_tag = tag;
        for ((id, _, had), v) in chunk.iter().zip(&vectors) {
            txn.tx.set_vector(id, Some(v))?;
            if *had {
                report.reembedded += 1;
            } else {
                report.added += 1;
            }
        }
        writer.commit(txn, "{}".into()).await?;
    }
    for chunk in drop.chunks(batch.max(1)) {
        let mut txn = fresh(writer).await?;
        for id in chunk {
            txn.tx.set_vector(id, None)?;
            report.dropped += 1;
        }
        writer.commit(txn, "{}".into()).await?;
    }
    Ok(report)
}

async fn fresh(writer: &PartitionWriter) -> Result<Box<crate::writer::WriteTxn>> {
    match writer.begin(None).await? {
        Begin::Fresh(t) => Ok(t),
        Begin::Duplicate(_) => Err(BambooError::Internal(
            "a write without an idempotency key was reported as a duplicate".into(),
        )),
    }
}
