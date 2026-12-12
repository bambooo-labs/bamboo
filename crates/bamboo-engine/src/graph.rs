// SPDX-License-Identifier: Elastic-2.0
//! Graph-level reads over any [`KvRead`] and [`GraphTx`], the write
//! transaction that keeps every secondary index consistent with `V/` and `E/`.
//!
//! A single `GraphTx` accumulates all mutations of one statement in an
//! ordered overlay (reads see the transaction's own writes) and is turned into
//! exactly one SlateDB `WriteBatch` at commit.

use crate::kv::KvRead;
use async_trait::async_trait;
use bamboo_core::error::{BambooError, Result};
use bamboo_core::keys::{
    adj_in_prefix, adj_in_type_prefix, adj_out_prefix, adj_out_type_prefix, ivf_owner_prefix,
    label_prefix, posting_prefix, prop_index_prefix, prop_index_value_prefix, schema_prefix,
    validate_token, vector_pieces_prefix, Key, SortableValue, P_DOC_FREQ, P_FTS, P_POSTING,
    P_SCHEMA, P_VERTEX,
};
use bamboo_core::model::{
    decode_doc_freq, decode_record, decode_token_version, encode_doc_freq, encode_record,
    encode_token_version, parse_rfc3339, EdgeHopHeader, EdgeRecord, FtPosting, FtsStats, Micros,
    SchemaEntry, SchemaKind, TemporalFilter, Value, VertexRecord, Visibility,
};
use bamboo_core::{ObjectId, ScopeSet};
use bamboo_index::bm25::{diff as text_diff, DocTerms};
use bamboo_index::pieces::MAX_PIECES;
use bamboo_index::tokenizer::TOKEN_VERSION;
use bamboo_index::vector::QuantizedVec;
use bamboo_storage::db::map_slate_err;
use bytes::Bytes;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// Property holding indexed full text.
pub const TEXT_PROPERTY: &str = "text";
/// Property holding the raw embedding (moved to `VEC/` on write).
pub const EMBEDDING_PROPERTY: &str = "embedding";
/// Built-in fulltext index name.
pub const FULLTEXT_INDEX: &str = "memory_text";
/// Built-in vector index name.
pub const VECTOR_INDEX: &str = "memory_embedding";

/// Scan limit used when "everything" is wanted (callers enforce budgets).
pub const NO_LIMIT: usize = usize::MAX;

// ----------------------------------------------------------------------------
// Schema
// ----------------------------------------------------------------------------

/// Registered indexes (`SC/`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Schema {
    pub entries: Vec<SchemaEntry>,
}

impl Schema {
    pub fn property_indexes(&self) -> impl Iterator<Item = &SchemaEntry> {
        self.entries
            .iter()
            .filter(|e| e.kind == SchemaKind::Property)
    }

    /// Property index covering `label.property`, if any.
    pub fn find_property_index(&self, label: &str, property: &str) -> Option<&SchemaEntry> {
        self.property_indexes().find(|e| {
            e.label == label && e.properties.first().map(String::as_str) == Some(property)
        })
    }

    pub fn get(&self, name: &str) -> Option<&SchemaEntry> {
        self.entries.iter().find(|e| e.name == name)
    }
}

/// Indexes every partition starts with.
pub fn default_schema(now: Micros, dims: usize) -> Vec<SchemaEntry> {
    vec![
        SchemaEntry {
            kind: SchemaKind::Property,
            name: "entity_name".into(),
            label: "Entity".into(),
            properties: vec!["name".into()],
            dims: None,
            created_at: now,
        },
        SchemaEntry {
            kind: SchemaKind::Property,
            name: "episode_source_uri".into(),
            label: "Episode".into(),
            properties: vec!["source_uri".into()],
            dims: None,
            created_at: now,
        },
        SchemaEntry {
            kind: SchemaKind::Fulltext,
            name: FULLTEXT_INDEX.into(),
            label: "*".into(),
            properties: vec![TEXT_PROPERTY.into()],
            dims: None,
            created_at: now,
        },
        SchemaEntry {
            kind: SchemaKind::Vector,
            name: VECTOR_INDEX.into(),
            label: "*".into(),
            properties: vec![EMBEDDING_PROPERTY.into()],
            dims: u32::try_from(dims).ok(),
            created_at: now,
        },
    ]
}

pub async fn load_schema(kv: &dyn KvRead) -> Result<Schema> {
    let mut entries = Vec::new();
    for (_, v) in kv.scan_prefix(P_SCHEMA, NO_LIMIT).await? {
        entries.push(decode_record::<SchemaEntry>(&v)?);
    }
    Ok(Schema { entries })
}

// ----------------------------------------------------------------------------
// Read helpers
// ----------------------------------------------------------------------------

fn enc(k: Key) -> Result<Vec<u8>> {
    k.encode()
}

pub async fn get_vertex(kv: &dyn KvRead, id: &ObjectId) -> Result<Option<VertexRecord>> {
    match kv.get(&enc(Key::Vertex(*id))?).await? {
        Some(b) => Ok(Some(decode_record(&b)?)),
        None => Ok(None),
    }
}

pub async fn get_edge(kv: &dyn KvRead, id: &ObjectId) -> Result<Option<EdgeRecord>> {
    match kv.get(&enc(Key::Edge(*id))?).await? {
        Some(b) => Ok(Some(decode_record(&b)?)),
        None => Ok(None),
    }
}

pub async fn get_vector(
    kv: &dyn KvRead,
    id: &ObjectId,
    dims: usize,
) -> Result<Option<QuantizedVec>> {
    match kv.get(&enc(Key::Vector(*id))?).await? {
        Some(b) => Ok(Some(QuantizedVec::from_bytes(&b, dims)?)),
        None => Ok(None),
    }
}

pub async fn fts_stats(kv: &dyn KvRead) -> Result<FtsStats> {
    match kv.get(&enc(Key::FtsStats)?).await? {
        Some(b) => FtsStats::decode(&b),
        None => Ok(FtsStats::default()),
    }
}

/// Text-analysis version of the `FT/` entries; 1 when `FTS/version` is absent
/// (stores written before the key existed).
pub async fn fts_version(kv: &dyn KvRead) -> Result<u32> {
    match kv.get(&enc(Key::FtsVersion)?).await? {
        Some(b) => decode_token_version(&b),
        None => Ok(1),
    }
}

/// The text-analysis version and corpus statistics of the keyword index,
/// read together in one scan of `FTS/`. Fails when the index was built by a
/// newer analysis than this binary knows: querying or extending it with an
/// older analysis would silently mix the two.
pub async fn fts_header(kv: &dyn KvRead) -> Result<(u32, FtsStats)> {
    let mut version = 1;
    let mut stats = FtsStats::default();
    for (k, v) in kv.scan_prefix(P_FTS, 8).await? {
        match Key::decode(&k) {
            Ok(Key::FtsVersion) => version = decode_token_version(&v)?,
            Ok(Key::FtsStats) => stats = FtsStats::decode(&v)?,
            _ => {}
        }
    }
    check_token_version(version)?;
    Ok((version, stats))
}

/// Refuse a keyword index built with a newer analysis than [`TOKEN_VERSION`].
pub fn check_token_version(version: u32) -> Result<()> {
    if version > TOKEN_VERSION {
        return Err(BambooError::Config(format!(
            "the keyword index was built with text analysis version {version}; this binary supports {TOKEN_VERSION}: upgrade it"
        )));
    }
    Ok(())
}

/// Vertices (or index keys) per batch when [`fulltext_rebuild`] runs.
pub const REBUILD_CHUNK: usize = 2_048;

/// A progress line is logged every this many rebuild batches.
const REBUILD_PROGRESS_EVERY: u64 = 256;

/// What [`fulltext_rebuild`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FulltextRebuild {
    /// Version the existing entries were built with.
    pub from_version: u32,
    /// Vertices with indexed text after the rebuild.
    pub documents: u64,
    /// Batches written.
    pub batches: u64,
}

/// When `FTS/version` is older than [`TOKEN_VERSION`], bring `FT/`, `FT$/`
/// and `FTS/stats` to exactly what statement writes produce with the
/// current analysis, in durable batches of at most `chunk` operations, so
/// memory stays bounded by one page of `chunk` vertices, one batch and the
/// vocabulary:
///
/// 1. every vertex's postings under the new analysis are written; nothing is
///    deleted yet, so readers still on the old version find every term they
///    found before;
/// 2. `FT$/` is written for every term the new analysis produces;
/// 3. `FTS/stats`, `FTS/version` and the `FTS/cleanup` marker are written in
///    one batch: readers switch to the new analysis, whose entries are all
///    in place;
/// 4. [`fulltext_cleanup`] removes the old analysis's entries.
///
/// A crash before step 3 leaves the old version, and the next writer runs the
/// whole rebuild again (steps 1 and 2 only overwrite). A crash in step 4
/// leaves the marker, and the next writer finishes the cleanup. Also
/// finishes an interrupted cleanup when the index is already current. `None`
/// when there was nothing to do.
pub async fn fulltext_rebuild(db: &slatedb::Db, chunk: usize) -> Result<Option<FulltextRebuild>> {
    let kv: &dyn KvRead = db;
    let from_version = fts_version(kv).await?;
    check_token_version(from_version)?;
    let chunk = chunk.max(1);
    let mut report = FulltextRebuild {
        from_version,
        ..FulltextRebuild::default()
    };
    if from_version >= TOKEN_VERSION {
        return Ok(fulltext_cleanup(db, chunk, &mut report)
            .await?
            .then_some(report));
    }
    tracing::info!(
        from_version,
        to_version = TOKEN_VERSION,
        "rebuilding the keyword index for the current text analysis"
    );
    let mut doc_freq: BTreeMap<String, u32> = BTreeMap::new();
    let mut stats = FtsStats::default();

    // 1. New postings, one page of vertices at a time.
    let mut batch = RebuildBatch::default();
    let mut after: Option<Bytes> = None;
    loop {
        let page = kv.scan_range(P_VERTEX, after.as_deref(), chunk).await?;
        for (_, v) in &page {
            let rec: VertexRecord = decode_record(v)?;
            let Some(doc) = rec.text().and_then(DocTerms::analyze) else {
                continue;
            };
            stats.doc_count += 1;
            stats.total_tokens += u64::from(doc.len);
            for (term, tf) in &doc.terms {
                let p = FtPosting {
                    tf: *tf,
                    field_len: doc.len,
                };
                batch.put(
                    enc(Key::Posting {
                        term: term.clone(),
                        id: rec.id,
                    })?,
                    p.encode().to_vec(),
                );
                batch.flush_if_full(db, chunk, &mut report).await?;
                *doc_freq.entry(term.clone()).or_insert(0) += 1;
            }
        }
        match page.last() {
            Some((k, _)) if page.len() == chunk => after = Some(k.clone()),
            _ => break,
        }
    }

    // 2. Document frequencies of the new terms.
    for (term, n) in &doc_freq {
        batch.put(
            enc(Key::DocFreq { term: term.clone() })?,
            encode_doc_freq(*n).to_vec(),
        );
        batch.flush_if_full(db, chunk, &mut report).await?;
    }
    batch.write(db, &mut report).await?;
    drop(doc_freq);

    // 3. Switch readers over, and mark the old entries for removal.
    let mut batch = RebuildBatch::default();
    batch.put(enc(Key::FtsStats)?, stats.encode().to_vec());
    batch.put(
        enc(Key::FtsVersion)?,
        encode_token_version(TOKEN_VERSION).to_vec(),
    );
    batch.put(
        enc(Key::FtsCleanup)?,
        encode_token_version(from_version).to_vec(),
    );
    batch.write(db, &mut report).await?;

    // 4. Old entries.
    fulltext_cleanup(db, chunk, &mut report).await?;
    report.documents = stats.doc_count;
    Ok(Some(report))
}

/// Step 4 of [`fulltext_rebuild`]: while `FTS/cleanup` names an older
/// analysis, delete each vertex's postings that the current analysis does not
/// produce but that analysis or any later one before the current did (an
/// earlier rebuild to an intermediate version may have been interrupted
/// after writing some of its postings), then document frequencies and
/// postings of terms the current analysis never produces, and finally the
/// marker. Every step is idempotent. `false` when there is no marker.
async fn fulltext_cleanup(
    db: &slatedb::Db,
    chunk: usize,
    report: &mut FulltextRebuild,
) -> Result<bool> {
    let kv: &dyn KvRead = db;
    let Some(marker) = kv.get(&enc(Key::FtsCleanup)?).await? else {
        return Ok(false);
    };
    let old_version = decode_token_version(&marker)?;
    report.from_version = old_version;
    let mut vocabulary: BTreeSet<String> = BTreeSet::new();
    let mut batch = RebuildBatch::default();
    let mut after: Option<Bytes> = None;
    loop {
        let page = kv.scan_range(P_VERTEX, after.as_deref(), chunk).await?;
        for (_, v) in &page {
            let rec: VertexRecord = decode_record(v)?;
            let Some(text) = rec.text() else {
                continue;
            };
            let new = DocTerms::analyze(text);
            let mut gone = BTreeSet::new();
            for version in old_version..TOKEN_VERSION {
                if let Some(old) = DocTerms::analyze_version(text, version) {
                    gone.extend(
                        old.terms
                            .into_keys()
                            .filter(|t| !new.as_ref().is_some_and(|n| n.terms.contains_key(t))),
                    );
                }
            }
            for term in gone {
                batch.delete(enc(Key::Posting { term, id: rec.id })?);
                batch.flush_if_full(db, chunk, report).await?;
            }
            if let Some(new) = new {
                vocabulary.extend(new.terms.into_keys());
            }
        }
        match page.last() {
            Some((k, _)) if page.len() == chunk => after = Some(k.clone()),
            _ => break,
        }
    }
    batch.write(db, report).await?;
    sweep(
        db,
        P_DOC_FREQ,
        chunk,
        report,
        |k| matches!(Key::decode(k), Ok(Key::DocFreq { term }) if !vocabulary.contains(&term)),
    )
    .await?;
    sweep(
        db,
        P_POSTING,
        chunk,
        report,
        |k| matches!(Key::decode(k), Ok(Key::Posting { term, .. }) if !vocabulary.contains(&term)),
    )
    .await?;
    let mut batch = RebuildBatch::default();
    batch.delete(enc(Key::FtsCleanup)?);
    batch.write(db, report).await?;
    Ok(true)
}

/// A write batch that counts its operations.
#[derive(Default)]
struct RebuildBatch {
    batch: slatedb::WriteBatch,
    len: usize,
}

impl RebuildBatch {
    fn put(&mut self, k: Vec<u8>, v: Vec<u8>) {
        self.batch.put(k, v);
        self.len += 1;
    }

    fn delete(&mut self, k: Vec<u8>) {
        self.batch.delete(k);
        self.len += 1;
    }

    /// Write the batch once it holds `chunk` operations, and start a new one.
    async fn flush_if_full(
        &mut self,
        db: &slatedb::Db,
        chunk: usize,
        report: &mut FulltextRebuild,
    ) -> Result<()> {
        if self.len >= chunk {
            std::mem::take(self).write(db, report).await?;
        }
        Ok(())
    }

    /// Write and wait until durable (nothing to do when empty).
    async fn write(self, db: &slatedb::Db, report: &mut FulltextRebuild) -> Result<()> {
        if self.len == 0 {
            return Ok(());
        }
        let handle = db.write(self.batch).await.map_err(map_slate_err)?;
        handle.await_durable().await.map_err(map_slate_err)?;
        report.batches += 1;
        if report.batches.is_multiple_of(REBUILD_PROGRESS_EVERY) {
            tracing::info!(
                batches = report.batches,
                "keyword index rebuild in progress"
            );
        }
        Ok(())
    }
}

/// Delete, page by page, the keys under `prefix` that `stale` selects.
async fn sweep(
    db: &slatedb::Db,
    prefix: &[u8],
    chunk: usize,
    report: &mut FulltextRebuild,
    stale: impl Fn(&[u8]) -> bool,
) -> Result<()> {
    let kv: &dyn KvRead = db;
    let mut after: Option<Bytes> = None;
    loop {
        let page = kv.scan_range(prefix, after.as_deref(), chunk).await?;
        let mut batch = RebuildBatch::default();
        for (k, _) in &page {
            if stale(k) {
                batch.delete(k.to_vec());
            }
        }
        batch.write(db, report).await?;
        match page.last() {
            Some((k, _)) if page.len() == chunk => after = Some(k.clone()),
            _ => return Ok(()),
        }
    }
}

pub async fn doc_freq(kv: &dyn KvRead, term: &str) -> Result<u32> {
    match kv
        .get(&enc(Key::DocFreq {
            term: term.to_string(),
        })?)
        .await?
    {
        Some(b) => decode_doc_freq(&b),
        None => Ok(0),
    }
}

/// Postings of `term`, at most `limit`.
pub async fn postings(
    kv: &dyn KvRead,
    term: &str,
    limit: usize,
) -> Result<Vec<(ObjectId, FtPosting)>> {
    let mut out = Vec::new();
    for (k, v) in kv.scan_prefix(&posting_prefix(term)?, limit).await? {
        if let Key::Posting { id, .. } = Key::decode(&k)? {
            out.push((id, FtPosting::decode(&v)?));
        }
    }
    Ok(out)
}

/// Traversal direction relative to the anchor vertex.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Out,
    In,
    Both,
}

/// One adjacency entry.
#[derive(Clone, Debug, PartialEq)]
pub struct Hop {
    pub rel_type: String,
    pub neighbor: ObjectId,
    pub edge: ObjectId,
    pub header: EdgeHopHeader,
    /// `true` when the anchor is the edge's source.
    pub outgoing: bool,
}

async fn scan_hops(
    kv: &dyn KvRead,
    prefix: &[u8],
    outgoing: bool,
    limit: usize,
) -> Result<Vec<Hop>> {
    let mut out = Vec::new();
    for (k, v) in kv.scan_prefix(prefix, limit).await? {
        let header = EdgeHopHeader::decode(&v)?;
        match Key::decode(&k)? {
            Key::AdjOut {
                rel_type,
                dst,
                edge,
                ..
            } => out.push(Hop {
                rel_type,
                neighbor: dst,
                edge,
                header,
                outgoing,
            }),
            Key::AdjIn {
                rel_type,
                src,
                edge,
                ..
            } => out.push(Hop {
                rel_type,
                neighbor: src,
                edge,
                header,
                outgoing,
            }),
            other => {
                return Err(BambooError::Internal(format!(
                    "unexpected key {other} in hop scan"
                )))
            }
        }
    }
    Ok(out)
}

/// Adjacent edges of `id` (optionally restricted to `types`).
pub async fn hops(
    kv: &dyn KvRead,
    id: &ObjectId,
    dir: Direction,
    types: &[String],
    limit: usize,
) -> Result<Vec<Hop>> {
    let mut out = Vec::new();
    let dirs: &[bool] = match dir {
        Direction::Out => &[true],
        Direction::In => &[false],
        Direction::Both => &[true, false],
    };
    for &outgoing in dirs {
        if types.is_empty() {
            let p = if outgoing {
                adj_out_prefix(id)
            } else {
                adj_in_prefix(id)
            };
            out.extend(scan_hops(kv, &p, outgoing, limit.saturating_sub(out.len())).await?);
        } else {
            for t in types {
                let p = if outgoing {
                    adj_out_type_prefix(id, t)?
                } else {
                    adj_in_type_prefix(id, t)?
                };
                out.extend(scan_hops(kv, &p, outgoing, limit.saturating_sub(out.len())).await?);
            }
        }
    }
    Ok(out)
}

/// Vertex ids carrying `label`.
pub async fn label_scan(kv: &dyn KvRead, label: &str, limit: usize) -> Result<Vec<ObjectId>> {
    let mut out = Vec::new();
    for (k, _) in kv.scan_prefix(&label_prefix(label)?, limit).await? {
        if let Key::Label { id, .. } = Key::decode(&k)? {
            out.push(id);
        }
    }
    Ok(out)
}

/// Every vertex id.
pub async fn all_vertex_ids(kv: &dyn KvRead, limit: usize) -> Result<Vec<ObjectId>> {
    let mut out = Vec::new();
    for (k, _) in kv.scan_prefix(P_VERTEX, limit).await? {
        if let Key::Vertex(id) = Key::decode(&k)? {
            out.push(id);
        }
    }
    Ok(out)
}

/// Equality seek on a property index. Integral numbers are looked up under
/// both their `Int` and `Float` encodings so `3 = 3.0` matches.
pub async fn pi_seek(
    kv: &dyn KvRead,
    index: &str,
    value: &Value,
    limit: usize,
) -> Result<Vec<ObjectId>> {
    let mut probes = Vec::new();
    if let Some(sv) = SortableValue::from_value(value) {
        probes.push(sv);
    }
    // The other numeric encoding, only when it is exactly equal: `=` is exact
    // across the whole i64 range, so the seek must be too.
    match value {
        Value::Int(i) => {
            let f = *i as f64;
            if crate::value::float_as_exact_int(f) == Some(*i) {
                probes.push(SortableValue::Float(f));
            }
        }
        Value::Float(f) => {
            if let Some(i) = crate::value::float_as_exact_int(*f) {
                probes.push(SortableValue::Int(i));
            }
        }
        _ => {}
    }
    let mut out = Vec::new();
    for p in probes {
        for (k, _) in kv
            .scan_prefix(
                &prop_index_value_prefix(index, &p)?,
                limit.saturating_sub(out.len()),
            )
            .await?
        {
            if let Key::PropIndex { id, .. } = Key::decode(&k)? {
                out.push(id);
            }
        }
    }
    Ok(out)
}

/// Can `scope` find `v` (scans and traversals), and does `temporal` admit
/// it? Restricted memories are never found (see [`crate::share`]).
pub fn vertex_visible(
    v: &VertexRecord,
    scope: &ScopeSet,
    temporal: TemporalFilter,
    now: Micros,
) -> bool {
    scope.can_find(v) && temporal.admits(v.valid_from, v.valid_to, now)
}

/// Can `scope` read `v` when it names it by id, and does `temporal` admit
/// it? Like [`vertex_visible`], plus the restricted memories `scope` may
/// open.
pub fn vertex_openable(
    v: &VertexRecord,
    scope: &ScopeSet,
    temporal: TemporalFilter,
    now: Micros,
) -> bool {
    scope.can_open(v) && temporal.admits(v.valid_from, v.valid_to, now)
}

// ----------------------------------------------------------------------------
// Property mapping
// ----------------------------------------------------------------------------

/// Names that map onto record fields instead of the free property map.
pub const SYSTEM_PROPERTIES: [&str; 7] = [
    "id",
    "visibility",
    "owner",
    "confidence",
    "valid_from",
    "valid_to",
    "created_at",
];

/// Label of a memory. Memories carry the system-managed change stamps below.
pub const FACT: &str = "Fact";
/// Who last created or changed a memory (the principal of the write).
/// Set by the engine on every write to a `Fact` vertex; callers cannot set it.
pub const UPDATED_BY: &str = "updated_by";
/// When a memory was last created or changed (RFC 3339), set with [`UPDATED_BY`].
pub const UPDATED_AT: &str = "updated_at";

/// Is `key` a change stamp the engine manages on memories?
pub fn is_change_stamp(key: &str) -> bool {
    key == UPDATED_BY || key == UPDATED_AT
}

/// Record that `actor` changed memory `v` at `now`. Vertices that are not
/// memories are left alone.
pub fn stamp_change(v: &mut VertexRecord, actor: &str, now: Micros) {
    if !v.has_label(FACT) {
        return;
    }
    v.properties
        .insert(UPDATED_BY.to_string(), Value::String(actor.to_string()));
    v.properties.insert(
        UPDATED_AT.to_string(),
        Value::String(bamboo_core::model::format_micros(now)),
    );
}

/// Interpret a timestamp value (`Int` micros or RFC 3339 string).
pub fn value_to_micros(v: &Value, what: &str) -> Result<Micros> {
    match v {
        Value::Int(i) => Ok(*i),
        Value::String(s) => parse_rfc3339(s),
        other => Err(BambooError::Type(format!(
            "{what} must be an RFC 3339 string or integer microseconds, got {}",
            other.type_name()
        ))),
    }
}

/// Interpret an embedding value.
pub fn value_to_embedding(v: &Value) -> Result<Vec<f32>> {
    match v {
        Value::List(items) => items
            .iter()
            .map(|x| {
                x.as_f64()
                    .map(|f| f as f32)
                    .ok_or_else(|| BambooError::Type("embedding must be a list of numbers".into()))
            })
            .collect(),
        other => Err(BambooError::Type(format!(
            "embedding must be a list of numbers, got {}",
            other.type_name()
        ))),
    }
}

/// Interpret an `embedding` value: a list of numbers is one vector, a list
/// of lists is one vector per piece of a long memory (see
/// [`bamboo_index::pieces`]).
pub fn value_to_embedding_change(v: &Value) -> Result<EmbeddingChange> {
    match v {
        Value::Null => Ok(EmbeddingChange::Remove),
        Value::List(items) if matches!(items.first(), Some(Value::List(_))) => {
            if items.len() > MAX_PIECES {
                return Err(BambooError::InvalidArgument(format!(
                    "embedding has {} pieces; at most {MAX_PIECES} are stored",
                    items.len()
                )));
            }
            let mut pieces = items
                .iter()
                .map(value_to_embedding)
                .collect::<Result<Vec<_>>>()?;
            if pieces.iter().any(Vec::is_empty) {
                return Err(BambooError::Type(
                    "each embedding piece must be a non-empty list of numbers".into(),
                ));
            }
            if pieces.len() == 1 {
                Ok(EmbeddingChange::Set(pieces.remove(0)))
            } else {
                Ok(EmbeddingChange::Pieces(pieces))
            }
        }
        other => Ok(EmbeddingChange::Set(value_to_embedding(other)?)),
    }
}

/// Pending change to a vertex's `VEC/` entries.
#[derive(Clone, Debug, PartialEq)]
pub enum EmbeddingChange {
    /// One vector for the whole object.
    Set(Vec<f32>),
    /// One vector per piece of a long memory, in text order (two or more).
    Pieces(Vec<Vec<f32>>),
    Remove,
}

/// Apply `key = value` to a vertex record (system fields included).
/// Returns an embedding change when `key` is `embedding`.
pub fn set_vertex_property(
    v: &mut VertexRecord,
    key: &str,
    value: Value,
) -> Result<Option<EmbeddingChange>> {
    match key {
        "id" => Err(BambooError::ImmutableIdentifier(
            "vertex `id` is system-assigned and can never change".into(),
        )),
        "created_at" => Err(BambooError::Constraint("`created_at` is read-only".into())),
        k if is_change_stamp(k) && v.has_label(FACT) => Err(BambooError::Constraint(format!(
            "`{k}` is set by the server on every change to a memory and is read-only"
        ))),
        "visibility" => {
            let s = value
                .as_str()
                .ok_or_else(|| BambooError::Type("visibility must be a string".into()))?;
            v.visibility = Visibility::parse(s)?;
            Ok(None)
        }
        "owner" => {
            let s = value
                .as_str()
                .ok_or_else(|| BambooError::Type("owner must be a string".into()))?;
            v.owner = s.to_string();
            Ok(None)
        }
        "confidence" => {
            let c = value
                .as_f64()
                .ok_or_else(|| BambooError::Type("confidence must be a number".into()))?;
            if !(0.0..=1.0).contains(&c) {
                return Err(BambooError::InvalidArgument(
                    "confidence must be within [0, 1]".into(),
                ));
            }
            v.confidence = c;
            Ok(None)
        }
        "valid_from" => {
            v.valid_from = value_to_micros(&value, "valid_from")?;
            Ok(None)
        }
        "valid_to" => {
            v.valid_to = if value.is_null() {
                None
            } else {
                Some(value_to_micros(&value, "valid_to")?)
            };
            Ok(None)
        }
        EMBEDDING_PROPERTY => Ok(Some(value_to_embedding_change(&value)?)),
        _ => {
            if value.is_null() {
                v.properties.remove(key);
            } else {
                v.properties.insert(key.to_string(), value);
            }
            Ok(None)
        }
    }
}

/// Apply `key = value` to an edge record.
pub fn set_edge_property(e: &mut EdgeRecord, key: &str, value: Value) -> Result<()> {
    match key {
        "id" => Err(BambooError::ImmutableIdentifier(
            "relationship `id` is system-assigned and can never change".into(),
        )),
        "created_at" | "owner" => Err(BambooError::Constraint(format!("`{key}` is read-only"))),
        "valid_from" => {
            e.valid_from = value_to_micros(&value, "valid_from")?;
            Ok(())
        }
        "valid_to" => {
            e.valid_to = if value.is_null() {
                None
            } else {
                Some(value_to_micros(&value, "valid_to")?)
            };
            Ok(())
        }
        _ => {
            if value.is_null() {
                e.properties.remove(key);
            } else {
                e.properties.insert(key.to_string(), value);
            }
            Ok(())
        }
    }
}

/// Read a property (system fields included) from a vertex.
pub fn vertex_property(v: &VertexRecord, key: &str) -> Value {
    match key {
        "id" => Value::String(v.id.as_string()),
        "visibility" => Value::String(v.visibility.to_string()),
        "owner" => Value::String(v.owner.clone()),
        "confidence" => Value::Float(v.confidence),
        "valid_from" => Value::String(bamboo_core::model::format_micros(v.valid_from)),
        "valid_to" => v
            .valid_to
            .map(|t| Value::String(bamboo_core::model::format_micros(t)))
            .unwrap_or(Value::Null),
        "created_at" => Value::String(bamboo_core::model::format_micros(v.created_at)),
        _ => v.properties.get(key).cloned().unwrap_or(Value::Null),
    }
}

/// Read a property (system fields included) from an edge.
pub fn edge_property(e: &EdgeRecord, key: &str) -> Value {
    match key {
        "id" => Value::String(e.id.as_string()),
        "owner" => Value::String(e.owner.clone()),
        "valid_from" => Value::String(bamboo_core::model::format_micros(e.valid_from)),
        "valid_to" => e
            .valid_to
            .map(|t| Value::String(bamboo_core::model::format_micros(t)))
            .unwrap_or(Value::Null),
        "created_at" => Value::String(bamboo_core::model::format_micros(e.created_at)),
        _ => e.properties.get(key).cloned().unwrap_or(Value::Null),
    }
}

// ----------------------------------------------------------------------------
// GraphTx
// ----------------------------------------------------------------------------

/// Counters reported back to clients.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WriteStats {
    pub nodes_created: u64,
    pub nodes_deleted: u64,
    pub relationships_created: u64,
    pub relationships_deleted: u64,
    pub properties_set: u64,
    pub labels_added: u64,
    pub labels_removed: u64,
    pub indexes_added: u64,
}

impl WriteStats {
    pub fn is_empty(&self) -> bool {
        *self == WriteStats::default()
    }
}

/// Inputs for a new vertex.
#[derive(Clone, Debug)]
pub struct NewVertex {
    pub labels: Vec<String>,
    pub properties: BTreeMap<String, Value>,
    pub visibility: Visibility,
    pub owner: String,
    pub confidence: f64,
    pub valid_from: Option<Micros>,
    pub valid_to: Option<Micros>,
}

impl NewVertex {
    pub fn new(owner: impl Into<String>) -> Self {
        NewVertex {
            labels: Vec::new(),
            properties: BTreeMap::new(),
            visibility: Visibility::Private,
            owner: owner.into(),
            confidence: 1.0,
            valid_from: None,
            valid_to: None,
        }
    }

    pub fn label(mut self, l: &str) -> Self {
        self.labels.push(l.to_string());
        self
    }

    pub fn prop(mut self, k: &str, v: Value) -> Self {
        self.properties.insert(k.to_string(), v);
        self
    }

    pub fn visibility(mut self, v: Visibility) -> Self {
        self.visibility = v;
        self
    }
}

/// Inputs for a new edge.
#[derive(Clone, Debug)]
pub struct NewEdge {
    pub src: ObjectId,
    pub dst: ObjectId,
    pub rel_type: String,
    pub properties: BTreeMap<String, Value>,
    pub owner: String,
    pub valid_from: Option<Micros>,
    pub valid_to: Option<Micros>,
}

/// A write transaction: an ordered overlay of puts/deletes over a base view.
pub struct GraphTx {
    base: Arc<dyn KvRead>,
    overlay: BTreeMap<Vec<u8>, Option<Bytes>>,
    pub schema: Schema,
    pub dims: usize,
    pub now: Micros,
    pub stats: WriteStats,
    /// Model tag stored with every vector this transaction writes (`0` = none).
    pub vector_tag: u64,
    /// The `VI/` index versions new vectors are listed in, if any.
    pub ivf: Option<Arc<crate::ivf::IvfState>>,
    /// Vectors written (each piece counts), so the writer knows when the
    /// index may need retraining.
    pub vectors_written: u64,
    /// Which object keys were created, and which removed as housekeeping,
    /// so the audit entry needs no reads at commit.
    objects: TxObjects,
    /// Principal recorded as `updated_by` on memories this transaction
    /// creates or changes (the audit actor; `system` for maintenance).
    pub actor: String,
}

/// Object keys (`V/`, `E/`, `SG/`) a [`GraphTx`] created with a fresh id, and
/// those it deleted as housekeeping rather than on the caller's behalf (such
/// as expired suggestions). Every other object key it writes existed before.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TxObjects {
    pub created: BTreeSet<Vec<u8>>,
    pub housekeeping: BTreeSet<Vec<u8>>,
}

/// A saved [`GraphTx`] state ([`GraphTx::checkpoint`]).
#[derive(Clone, Debug)]
pub struct TxCheckpoint {
    overlay: BTreeMap<Vec<u8>, Option<Bytes>>,
    stats: WriteStats,
    vectors_written: u64,
    objects: TxObjects,
}

impl std::fmt::Debug for GraphTx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GraphTx")
            .field("pending", &self.overlay.len())
            .field("stats", &self.stats)
            .finish()
    }
}

#[async_trait]
impl KvRead for GraphTx {
    async fn get(&self, key: &[u8]) -> Result<Option<Bytes>> {
        match self.overlay.get(key) {
            Some(v) => Ok(v.clone()),
            None => self.base.get(key).await,
        }
    }

    async fn scan_range(
        &self,
        prefix: &[u8],
        after: Option<&[u8]>,
        limit: usize,
    ) -> Result<Vec<(Bytes, Bytes)>> {
        let Some(range) = crate::kv::range_bounds(prefix, after) else {
            return Ok(Vec::new());
        };
        let pending: Vec<(&Vec<u8>, &Option<Bytes>)> =
            self.overlay.range::<Vec<u8>, _>(range).collect();
        let deletes = pending.iter().filter(|(_, v)| v.is_none()).count();
        let base = self
            .base
            .scan_range(prefix, after, limit.saturating_add(deletes))
            .await?;
        let mut merged: BTreeMap<Bytes, Bytes> = base.into_iter().collect();
        for (k, v) in pending {
            match v {
                Some(v) => {
                    merged.insert(Bytes::from(k.clone()), v.clone());
                }
                None => {
                    merged.remove(k.as_slice());
                }
            }
        }
        Ok(merged.into_iter().take(limit).collect())
    }
}

impl GraphTx {
    pub fn new(base: Arc<dyn KvRead>, schema: Schema, dims: usize, now: Micros) -> Self {
        GraphTx {
            base,
            overlay: BTreeMap::new(),
            schema,
            dims,
            now,
            stats: WriteStats::default(),
            vector_tag: 0,
            ivf: None,
            vectors_written: 0,
            objects: TxObjects::default(),
            actor: crate::audit::SYSTEM_ACTOR.to_string(),
        }
    }

    pub fn put(&mut self, key: Vec<u8>, value: impl Into<Bytes>) {
        self.overlay.insert(key, Some(value.into()));
    }

    pub fn delete(&mut self, key: Vec<u8>) {
        self.overlay.insert(key, None);
    }

    /// Write the record of an object with a fresh id (it did not exist).
    pub fn put_new(&mut self, key: Vec<u8>, value: impl Into<Bytes>) {
        self.objects.created.insert(key.clone());
        self.put(key, value);
    }

    /// Delete an object as housekeeping: the audit trail records it under
    /// `system`, not under the caller.
    pub fn delete_housekeeping(&mut self, key: Vec<u8>) {
        self.objects.housekeeping.insert(key.clone());
        self.delete(key);
    }

    pub fn is_empty(&self) -> bool {
        self.overlay.is_empty()
    }

    /// The transaction's state, to [`Self::rollback`] to if a later step
    /// fails. Values are reference-counted, so this copies only the index.
    pub fn checkpoint(&self) -> TxCheckpoint {
        TxCheckpoint {
            overlay: self.overlay.clone(),
            stats: self.stats,
            vectors_written: self.vectors_written,
            objects: self.objects.clone(),
        }
    }

    /// Undo everything written since `cp` was taken.
    pub fn rollback(&mut self, cp: TxCheckpoint) {
        self.overlay = cp.overlay;
        self.stats = cp.stats;
        self.vectors_written = cp.vectors_written;
        self.objects = cp.objects;
    }

    /// Ids of the vertices this transaction created, oldest first.
    pub fn created_vertices(&self) -> Vec<ObjectId> {
        self.objects
            .created
            .iter()
            .filter_map(|k| match Key::decode(k) {
                Ok(Key::Vertex(id)) => Some(id),
                _ => None,
            })
            .collect()
    }

    /// Pending mutations in key order (`None` = delete).
    pub fn pending(&self) -> impl Iterator<Item = (&Vec<u8>, &Option<Bytes>)> {
        self.overlay.iter()
    }

    pub fn into_pending(self) -> BTreeMap<Vec<u8>, Option<Bytes>> {
        self.overlay
    }

    /// Pending mutations, with which object keys were created or removed as
    /// housekeeping.
    pub fn into_parts(self) -> (BTreeMap<Vec<u8>, Option<Bytes>>, TxObjects) {
        (self.overlay, self.objects)
    }

    // ----- vertices --------------------------------------------------------

    /// Create a vertex with a fresh UUIDv7, writing `V/`, `LB/`, `PI/`, `FT/`.
    pub async fn create_vertex(&mut self, nv: NewVertex) -> Result<VertexRecord> {
        let mut rec = VertexRecord {
            id: ObjectId::new(),
            labels: Vec::new(),
            visibility: nv.visibility,
            owner: nv.owner,
            confidence: 1.0,
            valid_from: nv.valid_from.unwrap_or(self.now),
            valid_to: nv.valid_to,
            created_at: self.now,
            properties: BTreeMap::new(),
        };
        for l in nv.labels {
            validate_token("label", &l)?;
            if !rec.labels.contains(&l) {
                rec.labels.push(l);
            }
        }
        set_vertex_property(&mut rec, "confidence", Value::Float(nv.confidence))?;
        let mut embedding = None;
        for (k, v) in nv.properties {
            if let Some(change) = set_vertex_property(&mut rec, &k, v)? {
                embedding = Some(change);
            }
        }
        stamp_change(&mut rec, &self.actor, self.now);
        self.write_vertex(None, &rec).await?;
        match embedding {
            Some(EmbeddingChange::Set(e)) => self.write_vectors(&rec.id, &[e])?,
            Some(EmbeddingChange::Pieces(p)) => self.write_vectors(&rec.id, &p)?,
            Some(EmbeddingChange::Remove) | None => {}
        }
        self.stats.nodes_created += 1;
        self.stats.labels_added += rec.labels.len() as u64;
        Ok(rec)
    }

    /// Persist `new` replacing `old` without touching the change stamps:
    /// for closing a version (`memory.invalidate`), which history keeps as
    /// it was last written.
    pub async fn update_vertex_unstamped(
        &mut self,
        old: &VertexRecord,
        new: &VertexRecord,
    ) -> Result<()> {
        if old.id != new.id {
            return Err(BambooError::ImmutableIdentifier(format!(
                "cannot change vertex id {} to {}",
                old.id, new.id
            )));
        }
        self.write_vertex(Some(old), new).await
    }

    /// Persist `new` replacing `old`, diffing every index.
    pub async fn update_vertex(&mut self, old: &VertexRecord, new: &VertexRecord) -> Result<()> {
        if old.id != new.id {
            return Err(BambooError::ImmutableIdentifier(format!(
                "cannot change vertex id {} to {}",
                old.id, new.id
            )));
        }
        for l in &new.labels {
            validate_token("label", l)?;
        }
        if new == old || !new.has_label(FACT) {
            return self.write_vertex(Some(old), new).await;
        }
        let mut stamped = new.clone();
        stamp_change(&mut stamped, &self.actor, self.now);
        self.write_vertex(Some(old), &stamped).await
    }

    async fn write_vertex(&mut self, old: Option<&VertexRecord>, new: &VertexRecord) -> Result<()> {
        let id = new.id;
        // Labels
        let old_labels: BTreeSet<Vec<u8>> = match old {
            Some(o) => label_keys(o)?,
            None => BTreeSet::new(),
        };
        let new_labels = label_keys(new)?;
        for k in old_labels.difference(&new_labels) {
            self.delete(k.clone());
        }
        for k in new_labels.difference(&old_labels) {
            self.put(k.clone(), Bytes::new());
        }
        // Property indexes
        let old_pi = match old {
            Some(o) => pi_keys(&self.schema, o)?,
            None => BTreeSet::new(),
        };
        let new_pi = pi_keys(&self.schema, new)?;
        for k in old_pi.difference(&new_pi) {
            self.delete(k.clone());
        }
        for k in new_pi.difference(&old_pi) {
            self.put(k.clone(), Bytes::new());
        }
        // Full text
        let old_text = old.and_then(|o| o.text());
        self.apply_text(&id, old_text, new.text()).await?;
        // Record
        let key = enc(Key::Vertex(id))?;
        if old.is_none() {
            self.put_new(key, encode_record(new)?);
        } else {
            self.put(key, encode_record(new)?);
        }
        Ok(())
    }

    async fn apply_text(
        &mut self,
        id: &ObjectId,
        old: Option<&str>,
        new: Option<&str>,
    ) -> Result<()> {
        if old == new {
            return Ok(());
        }
        let od = old.and_then(DocTerms::analyze);
        let nd = new.and_then(DocTerms::analyze);
        let delta = text_diff(od.as_ref(), nd.as_ref());
        if delta.is_empty() {
            return Ok(());
        }
        for term in &delta.removed_terms {
            self.delete(enc(Key::Posting {
                term: term.clone(),
                id: *id,
            })?);
            self.bump_doc_freq(term, -1).await?;
        }
        for (term, p) in &delta.added {
            self.put(
                enc(Key::Posting {
                    term: term.clone(),
                    id: *id,
                })?,
                p.encode().to_vec(),
            );
            self.bump_doc_freq(term, 1).await?;
        }
        for (term, p) in &delta.updated {
            self.put(
                enc(Key::Posting {
                    term: term.clone(),
                    id: *id,
                })?,
                p.encode().to_vec(),
            );
        }
        if delta.doc_count_delta != 0 || delta.total_tokens_delta != 0 {
            let stats = fts_stats(self).await?;
            self.put(
                enc(Key::FtsStats)?,
                delta.apply_stats(stats).encode().to_vec(),
            );
        }
        Ok(())
    }

    async fn bump_doc_freq(&mut self, term: &str, delta: i64) -> Result<()> {
        let cur = i64::from(doc_freq(self, term).await?);
        let next = (cur + delta).max(0);
        let key = enc(Key::DocFreq {
            term: term.to_string(),
        })?;
        if next == 0 {
            self.delete(key);
        } else {
            self.put(
                key,
                encode_doc_freq(u32::try_from(next).unwrap_or(u32::MAX)).to_vec(),
            );
        }
        Ok(())
    }

    fn quantize(&self, e: &[f32]) -> Result<Vec<u8>> {
        if e.len() != self.dims {
            return Err(BambooError::InvalidArgument(format!(
                "embedding has {} dimensions, partition expects {}",
                e.len(),
                self.dims
            )));
        }
        Ok(QuantizedVec::quantize_normalized(e)?.to_bytes_tagged(self.vector_tag))
    }

    /// Write an object's vectors (L2-normalized, int8-quantized): the first
    /// at `VEC/{id}`, later pieces at `VEC/{id}/{nnn}`, each also listed in
    /// the `VI/` index versions of its model. The object must have none yet
    /// (see [`Self::clear_vectors`]).
    fn write_vectors(&mut self, id: &ObjectId, pieces: &[Vec<f32>]) -> Result<()> {
        if pieces.len() > MAX_PIECES {
            return Err(BambooError::InvalidArgument(format!(
                "embedding has {} pieces; at most {MAX_PIECES} are stored",
                pieces.len()
            )));
        }
        for (i, e) in pieces.iter().enumerate() {
            let piece = u16::try_from(i)
                .map_err(|_| BambooError::InvalidArgument("too many embedding pieces".into()))?;
            let bytes = self.quantize(e)?;
            let key = if piece == 0 {
                Key::Vector(*id)
            } else {
                Key::VectorPiece { id: *id, piece }
            };
            self.put(enc(key)?, bytes.clone());
            self.list_in_index(id, piece, e, &bytes)?;
            self.vectors_written += 1;
        }
        Ok(())
    }

    /// List one vector in every index version of its model.
    fn list_in_index(&mut self, id: &ObjectId, piece: u16, e: &[f32], bytes: &[u8]) -> Result<()> {
        let Some(state) = self.ivf.clone() else {
            return Ok(());
        };
        // Assign from the stored (int8) vector, exactly as a build does, so a
        // vector written during a build always lands in the same cluster.
        let stored = QuantizedVec::from_bytes(bytes, e.len())?.to_f32();
        for v in state.versions() {
            if v.v.model_tag != self.vector_tag || v.v.dims as usize != e.len() {
                continue;
            }
            let cluster = v.centroids.assign(&stored);
            let version = v.v.version;
            self.put(
                enc(Key::IvfEntry {
                    version,
                    cluster,
                    id: *id,
                    piece,
                })?,
                bytes.to_vec(),
            );
            self.put(
                enc(Key::IvfOwner {
                    version,
                    id: *id,
                    piece,
                })?,
                cluster.to_le_bytes().to_vec(),
            );
        }
        Ok(())
    }

    /// Remove all of an object's vectors and their `VI/` listings.
    async fn clear_vectors(&mut self, id: &ObjectId) -> Result<()> {
        self.delete(enc(Key::Vector(*id))?);
        let old = self
            .scan_prefix(&vector_pieces_prefix(id), usize::MAX)
            .await?;
        for (k, _) in old {
            self.delete(k.to_vec());
        }
        let Some(state) = self.ivf.clone() else {
            return Ok(());
        };
        for v in state.versions() {
            let version = v.v.version;
            let owners = self
                .scan_prefix(&ivf_owner_prefix(version, id), usize::MAX)
                .await?;
            for (k, val) in owners {
                if let (Key::IvfOwner { piece, .. }, Ok(c)) =
                    (Key::decode(&k)?, <[u8; 4]>::try_from(val.as_ref()))
                {
                    self.delete(enc(Key::IvfEntry {
                        version,
                        cluster: u32::from_le_bytes(c),
                        id: *id,
                        piece,
                    })?);
                }
                self.delete(k.to_vec());
            }
        }
        Ok(())
    }

    /// Apply an embedding change produced by [`set_vertex_property`],
    /// replacing all of the object's vectors.
    pub async fn apply_embedding(&mut self, id: &ObjectId, change: &EmbeddingChange) -> Result<()> {
        self.clear_vectors(id).await?;
        match change {
            EmbeddingChange::Set(e) => self.write_vectors(id, std::slice::from_ref(e)),
            EmbeddingChange::Pieces(p) => self.write_vectors(id, p),
            EmbeddingChange::Remove => Ok(()),
        }
    }

    /// Delete a vertex and all of its index entries. Without `detach`, fails
    /// if the vertex still has relationships.
    pub async fn delete_vertex(&mut self, id: &ObjectId, detach: bool) -> Result<bool> {
        self.delete_vertex_for(id, detach, None).await
    }

    /// [`Self::delete_vertex`] on behalf of `scope`: relationships a detach
    /// removes whose other end `scope` cannot read are recorded as
    /// housekeeping, so the caller's audit entry names only objects the
    /// caller can see.
    pub async fn delete_vertex_for(
        &mut self,
        id: &ObjectId,
        detach: bool,
        scope: Option<&ScopeSet>,
    ) -> Result<bool> {
        let Some(v) = get_vertex(self, id).await? else {
            return Ok(false);
        };
        let adj = hops(self, id, Direction::Both, &[], NO_LIMIT).await?;
        if !adj.is_empty() && !detach {
            return Err(BambooError::Constraint(format!(
                "cannot delete vertex {id} with {} relationship(s); use DETACH DELETE",
                adj.len()
            )));
        }
        let mut edges: BTreeSet<ObjectId> = BTreeSet::new();
        for h in adj {
            edges.insert(h.edge);
        }
        for e in edges {
            let hidden = match (scope, get_edge(self, &e).await?) {
                (Some(scope), Some(rec)) if !scope.admin => {
                    let other = if rec.src == *id { rec.dst } else { rec.src };
                    !get_vertex(self, &other)
                        .await?
                        .is_some_and(|o| scope.can_open(&o))
                }
                _ => false,
            };
            if self.delete_edge(&e).await? && hidden {
                self.objects.housekeeping.insert(enc(Key::Edge(e))?);
            }
        }
        for k in label_keys(&v)? {
            self.delete(k);
        }
        for k in pi_keys(&self.schema, &v)? {
            self.delete(k);
        }
        self.apply_text(id, v.text(), None).await?;
        self.clear_vectors(id).await?;
        crate::confirm::clear(self, id).await?;
        crate::share::forget(self, id).await?;
        self.delete(enc(Key::Vertex(*id))?);
        self.stats.nodes_deleted += 1;
        Ok(true)
    }

    // ----- edges -----------------------------------------------------------

    pub async fn create_edge(&mut self, ne: NewEdge) -> Result<EdgeRecord> {
        validate_token("relationship type", &ne.rel_type)?;
        for end in [&ne.src, &ne.dst] {
            if get_vertex(self, end).await?.is_none() {
                return Err(BambooError::NotFound(format!(
                    "vertex {end} does not exist"
                )));
            }
        }
        let mut rec = EdgeRecord {
            id: ObjectId::new(),
            src: ne.src,
            dst: ne.dst,
            rel_type: ne.rel_type,
            owner: ne.owner,
            valid_from: ne.valid_from.unwrap_or(self.now),
            valid_to: ne.valid_to,
            created_at: self.now,
            properties: BTreeMap::new(),
        };
        for (k, v) in ne.properties {
            set_edge_property(&mut rec, &k, v)?;
        }
        self.write_edge(&rec, true)?;
        self.stats.relationships_created += 1;
        Ok(rec)
    }

    fn write_edge(&mut self, e: &EdgeRecord, fresh: bool) -> Result<()> {
        let h = e.hop_header().encode().to_vec();
        self.put(
            enc(Key::AdjOut {
                src: e.src,
                rel_type: e.rel_type.clone(),
                dst: e.dst,
                edge: e.id,
            })?,
            h.clone(),
        );
        self.put(
            enc(Key::AdjIn {
                dst: e.dst,
                rel_type: e.rel_type.clone(),
                src: e.src,
                edge: e.id,
            })?,
            h,
        );
        let key = enc(Key::Edge(e.id))?;
        if fresh {
            self.put_new(key, encode_record(e)?);
        } else {
            self.put(key, encode_record(e)?);
        }
        Ok(())
    }

    /// Persist an edge update (endpoints and type are immutable).
    pub async fn update_edge(&mut self, old: &EdgeRecord, new: &EdgeRecord) -> Result<()> {
        if old.id != new.id {
            return Err(BambooError::ImmutableIdentifier(
                "cannot change relationship id".into(),
            ));
        }
        if old.src != new.src || old.dst != new.dst || old.rel_type != new.rel_type {
            return Err(BambooError::Constraint(
                "relationship endpoints and type are immutable".into(),
            ));
        }
        self.write_edge(new, false)
    }

    pub async fn delete_edge(&mut self, id: &ObjectId) -> Result<bool> {
        let Some(e) = get_edge(self, id).await? else {
            return Ok(false);
        };
        self.delete(enc(Key::AdjOut {
            src: e.src,
            rel_type: e.rel_type.clone(),
            dst: e.dst,
            edge: e.id,
        })?);
        self.delete(enc(Key::AdjIn {
            dst: e.dst,
            rel_type: e.rel_type.clone(),
            src: e.src,
            edge: e.id,
        })?);
        self.delete(enc(Key::Edge(e.id))?);
        self.stats.relationships_deleted += 1;
        Ok(true)
    }

    // ----- schema ----------------------------------------------------------

    /// Register an index and backfill it from existing data.
    pub async fn create_index(&mut self, entry: SchemaEntry, if_not_exists: bool) -> Result<bool> {
        validate_token("index name", &entry.name)?;
        if let Some(existing) = self.schema.get(&entry.name) {
            if if_not_exists {
                return Ok(false);
            }
            return Err(BambooError::Constraint(format!(
                "index `{}` already exists ({} on {})",
                existing.name,
                existing.kind.as_str(),
                existing.label
            )));
        }
        match entry.kind {
            SchemaKind::Property => {
                validate_token("label", &entry.label)?;
                let prop = entry
                    .properties
                    .first()
                    .ok_or_else(|| BambooError::InvalidArgument("index needs a property".into()))?
                    .clone();
                if self
                    .schema
                    .find_property_index(&entry.label, &prop)
                    .is_some()
                {
                    if if_not_exists {
                        return Ok(false);
                    }
                    return Err(BambooError::Constraint(format!(
                        "{}.{} is already indexed",
                        entry.label, prop
                    )));
                }
                for id in label_scan(self, &entry.label, NO_LIMIT).await? {
                    if let Some(v) = get_vertex(self, &id).await? {
                        if let Some(sv) =
                            v.properties.get(&prop).and_then(SortableValue::from_value)
                        {
                            self.put(
                                enc(Key::PropIndex {
                                    index: entry.name.clone(),
                                    value: sv,
                                    id,
                                })?,
                                Bytes::new(),
                            );
                        }
                    }
                }
            }
            SchemaKind::Fulltext => {
                if entry.properties != [TEXT_PROPERTY.to_string()] {
                    return Err(BambooError::InvalidArgument(format!(
                        "Phase 1 fulltext indexing covers the `{TEXT_PROPERTY}` property only"
                    )));
                }
            }
            SchemaKind::Vector => {
                if entry.properties != [EMBEDDING_PROPERTY.to_string()] {
                    return Err(BambooError::InvalidArgument(format!(
                        "Phase 1 vector indexing covers the `{EMBEDDING_PROPERTY}` property only"
                    )));
                }
                if let Some(d) = entry.dims {
                    if d as usize != self.dims {
                        return Err(BambooError::InvalidArgument(format!(
                            "vector index dimensions {d} differ from partition dimensions {}",
                            self.dims
                        )));
                    }
                }
            }
        }
        self.put(
            enc(Key::Schema {
                kind: entry.kind,
                name: entry.name.clone(),
            })?,
            encode_record(&entry)?,
        );
        self.schema.entries.push(entry);
        self.stats.indexes_added += 1;
        Ok(true)
    }

    /// Drop a property index and its entries.
    pub async fn drop_index(&mut self, name: &str) -> Result<bool> {
        let Some(entry) = self.schema.get(name).cloned() else {
            return Ok(false);
        };
        if entry.kind != SchemaKind::Property {
            return Err(BambooError::Constraint(format!(
                "built-in {} index `{name}` cannot be dropped",
                entry.kind.as_str()
            )));
        }
        for (k, _) in self
            .scan_prefix(&prop_index_prefix(name)?, NO_LIMIT)
            .await?
        {
            self.delete(k.to_vec());
        }
        self.delete(enc(Key::Schema {
            kind: entry.kind,
            name: name.to_string(),
        })?);
        self.schema.entries.retain(|e| e.name != name);
        Ok(true)
    }
}

/// Load the schema entries from a key-value view via the `SC/` prefix.
pub async fn schema_entries_of_kind(kv: &dyn KvRead, kind: SchemaKind) -> Result<Vec<SchemaEntry>> {
    let mut out = Vec::new();
    for (_, v) in kv.scan_prefix(&schema_prefix(kind), NO_LIMIT).await? {
        out.push(decode_record(&v)?);
    }
    Ok(out)
}

fn label_keys(v: &VertexRecord) -> Result<BTreeSet<Vec<u8>>> {
    v.labels
        .iter()
        .map(|l| {
            enc(Key::Label {
                label: l.clone(),
                id: v.id,
            })
        })
        .collect()
}

fn pi_keys(schema: &Schema, v: &VertexRecord) -> Result<BTreeSet<Vec<u8>>> {
    let mut out = BTreeSet::new();
    for idx in schema.property_indexes() {
        if !v.has_label(&idx.label) {
            continue;
        }
        let Some(prop) = idx.properties.first() else {
            continue;
        };
        if let Some(sv) = v.properties.get(prop).and_then(SortableValue::from_value) {
            out.insert(enc(Key::PropIndex {
                index: idx.name.clone(),
                value: sv,
                id: v.id,
            })?);
        }
    }
    Ok(out)
}
