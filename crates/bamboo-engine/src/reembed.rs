// SPDX-License-Identifier: Elastic-2.0
//! `bamboo reembed`: rebuild stored vectors with the configured embedding
//! model, after changing models or prefixes.
//!
//! Only the derived `VEC/` entries change; facts, ids and history do not.
//! Long memories are split into pieces with one vector each.
//! Each batch commits as one atomic write through the partition's fenced
//! writer, and vectors already made by the current model are skipped, so an
//! interrupted run can simply be started again.

use crate::embed::{embed_pieces, Embedder};
use crate::graph::{get_vertex, EmbeddingChange};
use crate::kv::KvRead;
use crate::recall::FACT_LABEL;
use crate::writer::{Begin, PartitionWriter};
use bamboo_core::error::{BambooError, Result};
use bamboo_core::keys::{label_prefix, Key, P_VECTOR};
use bamboo_core::ObjectId;
use bamboo_index::pieces::{split_pieces, PIECE_OVERLAP_TOKENS, PIECE_TOKENS};
use bamboo_index::vector::encoded_model;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};

/// Texts embedded per request and per atomic write.
pub const DEFAULT_REEMBED_BATCH: usize = 64;

/// What one partition's run did.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ReembedReport {
    pub partition: String,
    /// Objects whose vectors were rebuilt with the current model.
    pub reembedded: usize,
    /// Memories that had no vector (stored while embeddings were off or down).
    pub added: usize,
    /// Objects whose vectors are already from the current model.
    pub current: usize,
    /// Vectors on objects with no `text`, which cannot be rebuilt.
    pub without_text: usize,
    /// Of those, how many were removed (`drop_without_text`).
    pub dropped: usize,
}

/// Rebuild every vector in `writer`'s partition that the current model did
/// not make, re-split memories whose stored pieces no longer match their
/// text, and add vectors to memories that have none.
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

    // Every object with vectors: how many pieces, and whether all of them
    // were made by the current model.
    let mut stored: BTreeMap<ObjectId, (usize, bool)> = BTreeMap::new();
    for (k, v) in kv.scan_prefix(P_VECTOR, usize::MAX).await? {
        let id = match Key::decode(&k)? {
            Key::Vector(id) | Key::VectorPiece { id, .. } => id,
            _ => continue,
        };
        let current = tag != 0 && encoded_model(&v, dims)? == Some(tag);
        let e = stored.entry(id).or_insert((0, true));
        e.0 += 1;
        e.1 &= current;
    }
    // Memories with no vector at all.
    let mut missing: BTreeSet<ObjectId> = BTreeSet::new();
    for (k, _) in kv
        .scan_prefix(&label_prefix(FACT_LABEL)?, usize::MAX)
        .await?
    {
        if let Key::Label { id, .. } = Key::decode(&k)? {
            if !stored.contains_key(&id) {
                missing.insert(id);
            }
        }
    }

    let mut todo: Vec<(ObjectId, String, bool)> = Vec::new();
    let mut drop: Vec<ObjectId> = Vec::new();
    let candidates = stored
        .iter()
        .map(|(id, s)| (*id, Some(*s)))
        .chain(missing.iter().map(|id| (*id, None)));
    for (id, had) in candidates {
        let text = get_vertex(kv, &id)
            .await?
            .and_then(|v| v.text().map(str::to_string))
            .filter(|t| !t.trim().is_empty());
        match (text, had) {
            // Current model and split the way the text splits now.
            (Some(t), Some((pieces, true)))
                if pieces == split_pieces(&t, PIECE_TOKENS, PIECE_OVERLAP_TOKENS).len() =>
            {
                report.current += 1;
            }
            (Some(t), had) => todo.push((id, t, had.is_some())),
            (None, Some((_, true))) => report.current += 1,
            (None, Some(_)) => {
                report.without_text += 1;
                if drop_without_text {
                    drop.push(id);
                }
            }
            (None, None) => {}
        }
    }

    for chunk in todo.chunks(batch.max(1)) {
        let texts: Vec<String> = chunk.iter().map(|(_, t, _)| t.trim().to_string()).collect();
        let vectors = embed_pieces(embedder, &texts).await?;
        let mut txn = fresh(writer).await?;
        txn.tx.vector_tag = tag;
        for ((id, _, had), mut pieces) in chunk.iter().zip(vectors) {
            let change = if pieces.len() == 1 {
                EmbeddingChange::Set(pieces.remove(0))
            } else {
                EmbeddingChange::Pieces(pieces)
            };
            txn.tx.apply_embedding(id, &change).await?;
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
            txn.tx.apply_embedding(id, &EmbeddingChange::Remove).await?;
            report.dropped += 1;
        }
        writer.commit(txn, "{}".into()).await?;
    }
    Ok(report)
}

async fn fresh(writer: &PartitionWriter) -> Result<Box<crate::writer::WriteTxn>> {
    match writer.begin(None).await? {
        Begin::Fresh(mut t) => {
            t.audit = crate::audit::AuditContext::system("reembed");
            Ok(t)
        }
        Begin::Duplicate(_) => Err(BambooError::Internal(
            "a write without an idempotency key was reported as a duplicate".into(),
        )),
    }
}
