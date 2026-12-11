// SPDX-License-Identifier: Elastic-2.0
//! Audit trail (`AU/t/{!seq}{uuid}`, indexed by principal under `AU/a/`).
//!
//! The partition writer adds one [`AuditRecord`] to every batch it commits,
//! in the same atomic `WriteBatch` as the change itself
//! ([`crate::writer::PartitionWriter::commit`]). So:
//!
//! * a write that fails (or is never committed) leaves no entry,
//! * a write retried with the same idempotency key within the idempotency
//!   window (`tx_ttl_secs`) is answered from `TX/` without a new batch, so
//!   it leaves exactly one entry (a retry after the window runs again),
//! * no statement or procedure writes under `AU/`: only commits add
//!   entries, and only the retention job ([`retention_cut`],
//!   [`retention_chunk`]) removes them, oldest first, recording where it
//!   cut at `AU/anchor`.
//!
//! Each partition's entries form a hash chain in commit order (sequence,
//! then id): an entry records the hash of the one before it
//! (`prev_hash`), and `AU/head` names the newest. [`verify`] walks the
//! chain and reports the oldest break. Security events from the bucket's
//! audit inbox are folded into the home partition's trail as entries too
//! ([`inbox_entry`]).
//!
//! Entries live at `AU/t/{!seq}{uuid}`, so a forward scan reads the newest
//! first; entries made for a principal are also listed under
//! `AU/a/{len}{actor}{!seq}{uuid}`. Objects a statement removes as
//! housekeeping (expired suggestions) go into a second entry in the same
//! batch, made by `system`, so the caller's entry names only what they
//! changed.
//!
//! Entries are read with `CALL memory.audit(...)`. Visibility is checked
//! inside the scan ([`list`]): administrators see every entry, anyone else
//! only the entries for writes they made, read from their own `AU/a/` range.
//! Reading pages through the keys and stops once `limit` entries match or
//! an entry is older than `since`.

use crate::graph::TxObjects;
use crate::kv::KvRead;
use bamboo_core::error::{BambooError, Result};
use bamboo_core::keys::{
    audit_actor_prefix, audit_seq_floor, Key, K_AUDIT_ANCHOR, K_AUDIT_HEAD, P_AUDIT_TIME,
};
use bamboo_core::model::{
    decode_record, encode_record, AuditChainPoint, AuditRecord, Micros, AUDIT_MAX_IDS,
};
use bamboo_core::{ObjectId, ScopeSet};
use bytes::Bytes;
use std::collections::{BTreeMap, BTreeSet};

/// Actor recorded for writes the server makes on its own (consolidation
/// runs, vector-index builds, re-embedding).
pub const SYSTEM_ACTOR: &str = "system";

/// Who is writing and why; set on a [`crate::writer::WriteTxn`] before commit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuditContext {
    pub actor: String,
    pub action: String,
    pub statement_sha256: Option<String>,
    /// The server's own maintenance (see [`AuditRecord::maintenance`]).
    pub maintenance: bool,
    /// Who or what the write is about, when that is not the objects.
    pub subject: Option<String>,
    /// A short description (maintenance jobs say what they did).
    pub detail: Option<String>,
}

impl Default for AuditContext {
    /// A server-side write with no more specific description.
    fn default() -> Self {
        AuditContext::system("internal")
    }
}

impl AuditContext {
    /// A Cypher statement run by `scope.principal`.
    pub fn statement(scope: &ScopeSet, query: &str) -> Self {
        AuditContext {
            actor: scope.principal.clone(),
            action: "statement".into(),
            statement_sha256: Some(sha256_hex(query)),
            maintenance: false,
            subject: None,
            detail: None,
        }
    }

    /// An administrative command (`CREATE INDEX`, ...) run by `scope.principal`.
    pub fn admin(scope: &ScopeSet, query: &str) -> Self {
        AuditContext {
            action: "admin".into(),
            ..AuditContext::statement(scope, query)
        }
    }

    /// Maintenance the server does on its own.
    pub fn system(action: &str) -> Self {
        AuditContext {
            actor: SYSTEM_ACTOR.into(),
            action: action.into(),
            statement_sha256: None,
            maintenance: true,
            subject: None,
            detail: None,
        }
    }
}

/// Lowercase hex SHA-256 of `text`.
pub fn sha256_hex(text: &str) -> String {
    ring::digest::digest(&ring::digest::SHA256, text.as_bytes())
        .as_ref()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Counts copied into the record (the statement's `WriteStats`).
#[derive(Clone, Copy, Debug, Default)]
pub struct AuditCounts {
    pub nodes_created: u64,
    pub nodes_deleted: u64,
    pub relationships_created: u64,
    pub relationships_deleted: u64,
    pub properties_set: u64,
}

/// Ids of the objects one entry lists.
#[derive(Default)]
struct Touched {
    created: Vec<ObjectId>,
    updated: Vec<ObjectId>,
    deleted: Vec<ObjectId>,
    omitted: u64,
}

impl Touched {
    fn add(&mut self, id: ObjectId, existed: bool, kept: bool) {
        if self.created.len() + self.updated.len() + self.deleted.len() >= AUDIT_MAX_IDS {
            self.omitted += 1;
            return;
        }
        match (existed, kept) {
            (false, _) => self.created.push(id),
            (true, true) => self.updated.push(id),
            (true, false) => self.deleted.push(id),
        }
    }
}

/// Build the audit entries for a batch about to commit: the entry for
/// `ctx` listing which vertices, relationships and suggestions `pending`
/// creates, updates or deletes (from `objects`, without reading the store),
/// and a `system` entry for objects removed as housekeeping, if any. They
/// are not chained yet ([`chain`]).
pub fn entries(
    pending: &BTreeMap<Vec<u8>, Option<Bytes>>,
    objects: &TxObjects,
    ctx: &AuditContext,
    seq: u64,
    at: Micros,
    idempotency_key: Option<String>,
    counts: AuditCounts,
) -> Result<Vec<AuditRecord>> {
    let (mut mine, mut swept) = (Touched::default(), Touched::default());
    // Vertices whose vectors alone changed (re-embedding): listed as updated
    // unless the batch also writes the vertex itself.
    let mut listed: BTreeSet<ObjectId> = BTreeSet::new();
    let mut vectors_only: BTreeSet<ObjectId> = BTreeSet::new();
    for (k, v) in pending {
        let id = match Key::decode(k) {
            Ok(Key::Vertex(id) | Key::Edge(id) | Key::Suggestion(id)) => id,
            Ok(Key::Vector(id) | Key::VectorPiece { id, .. }) => {
                vectors_only.insert(id);
                continue;
            }
            _ => continue,
        };
        listed.insert(id);
        let existed = !objects.created.contains(k);
        if !existed && v.is_none() {
            // Created and deleted within the same statement: no trace left.
            continue;
        }
        if objects.housekeeping.contains(k) {
            swept.add(id, existed, v.is_some());
        } else {
            mine.add(id, existed, v.is_some());
        }
    }
    for id in vectors_only.difference(&listed) {
        mine.add(*id, true, true);
    }
    let record =
        |ctx: &AuditContext, t: Touched, idem: Option<String>, counts: AuditCounts| AuditRecord {
            created: t.created,
            updated: t.updated,
            deleted: t.deleted,
            ids_omitted: t.omitted,
            maintenance: ctx.maintenance,
            statement_sha256: ctx.statement_sha256.clone(),
            idempotency_key: idem,
            nodes_created: counts.nodes_created,
            nodes_deleted: counts.nodes_deleted,
            relationships_created: counts.relationships_created,
            relationships_deleted: counts.relationships_deleted,
            properties_set: counts.properties_set,
            subject: ctx.subject.clone(),
            detail: ctx.detail.clone(),
            ..AuditRecord::empty(ObjectId::new(), seq, at, &ctx.actor, &ctx.action)
        };
    let mut recs = Vec::with_capacity(2);
    let has_swept = !(swept.created.is_empty()
        && swept.updated.is_empty()
        && swept.deleted.is_empty()
        && swept.omitted == 0);
    recs.push(record(ctx, mine, idempotency_key, counts));
    if has_swept {
        recs.push(record(
            &AuditContext::system("housekeeping"),
            swept,
            None,
            AuditCounts::default(),
        ));
    }
    Ok(recs)
}

/// The `AU/t/` key and value of each entry, and the `AU/a/` index key of
/// each one made for a principal.
pub fn encode_entries(recs: &[AuditRecord]) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let mut out = Vec::with_capacity(recs.len() * 2);
    for rec in recs {
        if !rec.maintenance {
            out.push((
                Key::AuditByActor {
                    actor: rec.actor.clone(),
                    seq: rec.seq,
                    id: rec.id,
                }
                .encode()?,
                Vec::new(),
            ));
        }
        out.push((
            Key::Audit {
                seq: rec.seq,
                id: rec.id,
            }
            .encode()?,
            encode_record(rec)?,
        ));
    }
    Ok(out)
}

// ------------------------------------------------------------------ chain

/// The previous hash of the first entry of a chain.
pub const GENESIS: &str = "0000000000000000000000000000000000000000000000000000000000000000";

/// Hash of a chained entry: SHA-256 over its previous hash (64 hex
/// characters) followed by the bincode encoding of the entry with
/// `prev_hash` left out (`None`).
pub fn entry_hash(rec: &AuditRecord) -> Result<String> {
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(rec.prev_hash.as_deref().unwrap_or(GENESIS).as_bytes());
    let body = AuditRecord {
        prev_hash: None,
        ..rec.clone()
    };
    ctx.update(&encode_record(&body)?);
    Ok(hex(ctx.finish().as_ref()))
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Link `recs` (one batch, all with the same `seq`) into the chain after
/// `tip`, in chain order (by id), and return the new tip. The chain runs
/// by commit sequence, then by entry id within a sequence.
pub fn chain(
    recs: &mut [AuditRecord],
    tip: Option<&AuditChainPoint>,
) -> Result<Option<AuditChainPoint>> {
    recs.sort_by_key(|r| r.id);
    let mut prev = tip.map_or_else(|| GENESIS.to_string(), |t| t.hash.clone());
    let mut last = tip.cloned();
    for r in recs.iter_mut() {
        r.prev_hash = Some(prev);
        let h = entry_hash(r)?;
        last = Some(AuditChainPoint {
            seq: r.seq,
            id: r.id,
            hash: h.clone(),
        });
        prev = h;
    }
    Ok(last)
}

/// The newest chained entry of the trail in `kv` as a chain point, or
/// `None` when the newest entry has no hash (no chained entry yet).
pub async fn read_tip(kv: &dyn KvRead) -> Result<Option<AuditChainPoint>> {
    let Some(newest) = newest_group(kv).await? else {
        return Ok(None);
    };
    match newest.iter().max_by_key(|r| r.id) {
        Some(r) if r.prev_hash.is_some() => Ok(Some(AuditChainPoint {
            seq: r.seq,
            id: r.id,
            hash: entry_hash(r)?,
        })),
        _ => Ok(None),
    }
}

/// Every entry with the highest commit sequence.
async fn newest_group(kv: &dyn KvRead) -> Result<Option<Vec<AuditRecord>>> {
    let first = kv.scan_prefix(P_AUDIT_TIME, 1).await?;
    let Some((k, v)) = first.first() else {
        return Ok(None);
    };
    let top = decode(k, v)?;
    Ok(Some(group(kv, top.seq).await?))
}

/// Every entry with commit sequence `seq`.
async fn group(kv: &dyn KvRead, seq: u64) -> Result<Vec<AuditRecord>> {
    let floor = audit_seq_floor(seq);
    let mut out = Vec::new();
    let mut after = floor.clone();
    loop {
        let page = kv.scan_range(P_AUDIT_TIME, Some(&after), PAGE).await?;
        let n = page.len();
        for (k, v) in &page {
            match Key::decode(k)? {
                Key::Audit { seq: s, .. } if s == seq => out.push(decode(k, v)?),
                _ => return Ok(out),
            }
        }
        match page.last() {
            Some((k, _)) if n == PAGE => after = k.to_vec(),
            _ => return Ok(out),
        }
    }
}

/// The newest entry with a commit sequence at or below `seq`.
async fn at_or_below(kv: &dyn KvRead, seq: u64) -> Result<Option<AuditRecord>> {
    let page = kv
        .scan_range(P_AUDIT_TIME, Some(&audit_seq_floor(seq)), 1)
        .await?;
    page.first().map(|(k, v)| decode(k, v)).transpose()
}

/// The smallest sequence in `lo..=hi` whose newest entry at or below it is
/// at or after `t` (`hi + 1` when none is). Commit times follow the
/// sequence closely, so this is a binary search.
async fn first_seq_from(kv: &dyn KvRead, t: Micros, mut lo: u64, mut hi: u64) -> Result<u64> {
    let end = hi;
    if at_or_below(kv, hi).await?.is_none_or(|r| r.at < t) {
        return Ok(end.saturating_add(1));
    }
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if at_or_below(kv, mid).await?.is_some_and(|r| r.at >= t) {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    Ok(lo)
}

/// Result of [`verify`] for one partition.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VerifyReport {
    /// Hashed entries checked.
    pub checked: u64,
    pub ok: bool,
    /// The oldest entry where the chain breaks.
    pub broken: Option<ObjectId>,
    /// Why it breaks there.
    pub reason: Option<String>,
    /// Hash of the newest entry (`AU/head`), to keep elsewhere: comparing
    /// it later shows whether the trail was rewritten from the start.
    pub head: Option<String>,
    /// Sequence below which retention removed entries.
    pub anchor_seq: Option<u64>,
}

/// Walk the partition's trail and check every link of the chain: each
/// hashed entry records the hash of the entry before it, the newest one
/// matches `AU/head`, and the oldest one starts the chain (or matches the
/// retention anchor). Entries written before the chain existed are not
/// checked. Reads the trail newest first, one page at a time.
pub async fn verify(kv: &dyn KvRead) -> Result<VerifyReport> {
    let head: Option<AuditChainPoint> = match kv.get(K_AUDIT_HEAD).await? {
        Some(b) => Some(decode_record(&b)?),
        None => None,
    };
    let anchor: Option<AuditChainPoint> = match kv.get(K_AUDIT_ANCHOR).await? {
        Some(b) => Some(decode_record(&b)?),
        None => None,
    };
    let mut v = Verifier {
        head: head.clone(),
        newer: None,
        report: VerifyReport {
            ok: true,
            head: head.as_ref().map(|h| h.hash.clone()),
            anchor_seq: anchor.as_ref().map(|a| a.seq),
            ..VerifyReport::default()
        },
    };
    let mut after: Option<Bytes> = None;
    let mut pending: Vec<AuditRecord> = Vec::new();
    'pages: loop {
        let page = kv.scan_range(P_AUDIT_TIME, after.as_deref(), PAGE).await?;
        let n = page.len();
        for (k, val) in &page {
            let Key::Audit { seq, id } = Key::decode(k)? else {
                continue;
            };
            if anchor.as_ref().is_some_and(|a| seq <= a.seq) {
                break 'pages;
            }
            let rec = decode(k, val)?;
            if rec.seq != seq || rec.id != id {
                v.broken(id, "the entry is stored under another entry's key");
            }
            if pending.first().is_some_and(|p| p.seq != rec.seq) {
                v.group(std::mem::take(&mut pending))?;
            }
            pending.push(rec);
        }
        match page.last() {
            Some((k, _)) if n == PAGE => after = Some(k.clone()),
            _ => break,
        }
    }
    v.group(pending)?;
    // The oldest entry visited must start the chain where it now begins.
    if let Some(n) = v.newer.take() {
        if let Some(prev) = &n.prev_hash {
            let want = anchor.as_ref().map_or(GENESIS, |a| a.hash.as_str());
            if prev != want {
                v.broken(
                    n.id,
                    if anchor.is_some() {
                        "the oldest kept entry does not match where retention cut the trail: \
                         older entries were removed or edited"
                    } else {
                        "the oldest hashed entry does not start the chain: \
                         older entries were removed or edited"
                    },
                );
            }
        }
    } else if let Some(h) = &head {
        v.broken(h.id, "the newest entry named by the chain head is missing");
    }
    Ok(v.report)
}

struct Verifier {
    head: Option<AuditChainPoint>,
    /// The entry after the one being checked (newer in the chain).
    newer: Option<AuditRecord>,
    report: VerifyReport,
}

impl Verifier {
    fn broken(&mut self, id: ObjectId, why: &str) {
        // Reading goes from newest to oldest: keep the oldest break.
        self.report.ok = false;
        self.report.broken = Some(id);
        self.report.reason = Some(why.to_string());
    }

    /// One commit sequence's entries, checked from the newest in the chain.
    fn group(&mut self, mut recs: Vec<AuditRecord>) -> Result<()> {
        recs.sort_by_key(|r| std::cmp::Reverse(r.id));
        for rec in recs {
            self.one(rec)?;
        }
        Ok(())
    }

    fn one(&mut self, rec: AuditRecord) -> Result<()> {
        let chained = rec.prev_hash.is_some();
        match self.newer.take() {
            None => match (&self.head, chained) {
                (None, true) => self.broken(rec.id, "the chain head (AU/head) is missing"),
                (Some(h), true) => {
                    if h.seq != rec.seq || h.id != rec.id || h.hash != entry_hash(&rec)? {
                        self.broken(
                            rec.id,
                            "the newest entry does not match the chain head: \
                             entries were added, edited or removed at the end",
                        );
                    }
                }
                (Some(_), false) => self.broken(
                    rec.id,
                    "the newest entry has no hash, but the trail is chained",
                ),
                (None, false) => {}
            },
            Some(n) => match (&n.prev_hash, chained) {
                (Some(p), true) => {
                    if *p != entry_hash(&rec)? {
                        self.broken(
                            rec.id,
                            &format!(
                                "its hash does not match the one recorded by the next entry {}: \
                                 it was edited, or entries between them were removed",
                                n.id
                            ),
                        );
                    }
                }
                (Some(p), false) => {
                    if p != GENESIS {
                        self.broken(
                            rec.id,
                            "it has no hash, but the next entry expects a hashed one: \
                             entries were removed or replaced",
                        );
                    }
                }
                (None, true) => self.broken(
                    n.id,
                    "it has no hash, but older entries are hashed: it was added or replaced",
                ),
                (None, false) => {}
            },
        }
        if chained {
            self.report.checked += 1;
        }
        self.newer = Some(rec);
        Ok(())
    }
}

/// Where retention cuts the trail now: every entry with a commit sequence
/// at or below the returned anchor's `seq` goes. `None` when nothing is
/// older than `cutoff`. The newest commit's entries are always kept, so
/// the chain keeps its head.
pub async fn retention_cut(kv: &dyn KvRead, cutoff: Micros) -> Result<Option<AuditChainPoint>> {
    let Some(newest) = kv.scan_prefix(P_AUDIT_TIME, 1).await?.into_iter().next() else {
        return Ok(None);
    };
    let top = decode(&newest.0, &newest.1)?.seq;
    if top == 0 {
        return Ok(None);
    }
    // First sequence to keep; everything below it is older than the cutoff.
    let keep = first_seq_from(kv, cutoff, 0, top - 1).await?;
    if keep == 0 {
        return Ok(None);
    }
    let Some(last) = at_or_below(kv, keep - 1).await? else {
        return Ok(None);
    };
    let removed = group(kv, last.seq).await?;
    let Some(r) = removed.iter().max_by_key(|r| r.id) else {
        return Ok(None);
    };
    Ok(Some(AuditChainPoint {
        seq: r.seq,
        id: r.id,
        // The hash the oldest kept entry records: this entry's, or the
        // start of the chain when it predates the chain.
        hash: if r.prev_hash.is_some() {
            entry_hash(r)?
        } else {
            GENESIS.to_string()
        },
    }))
}

/// Up to `limit` entries with a commit sequence at or below `seq`, newest
/// first: the next chunk retention removes.
pub async fn retention_chunk(kv: &dyn KvRead, seq: u64, limit: usize) -> Result<Vec<AuditRecord>> {
    kv.scan_range(P_AUDIT_TIME, Some(&audit_seq_floor(seq)), limit)
        .await?
        .iter()
        .map(|(k, v)| decode(k, v))
        .collect()
}

/// The keys to delete with `rec`: its entry, its `AU/a/` index key and its
/// folded-inbox marker.
pub fn removal_keys(rec: &AuditRecord) -> Result<Vec<Vec<u8>>> {
    let mut out = vec![
        Key::Audit {
            seq: rec.seq,
            id: rec.id,
        }
        .encode()?,
        Key::AuditFolded(rec.id).encode()?,
    ];
    if !rec.maintenance {
        out.push(
            Key::AuditByActor {
                actor: rec.actor.clone(),
                seq: rec.seq,
                id: rec.id,
            }
            .encode()?,
        );
    }
    Ok(out)
}

/// Which entries `memory.audit` returns.
#[derive(Clone, Debug, PartialEq)]
pub struct AuditFilter {
    /// Only entries at or after this time. Entries are read newest first by
    /// commit sequence, and reading stops at the first one older than this.
    pub since: Option<Micros>,
    /// Only entries before this time.
    pub until: Option<Micros>,
    /// Only entries by this principal.
    pub actor: Option<String>,
    /// Only entries with this action (`statement`, `sign_in`, ...).
    pub action: Option<String>,
    /// Only entries that created, updated or deleted this object.
    pub object: Option<ObjectId>,
    /// Newest entries returned.
    pub limit: usize,
}

impl Default for AuditFilter {
    fn default() -> Self {
        AuditFilter {
            since: None,
            until: None,
            actor: None,
            action: None,
            object: None,
            limit: 100,
        }
    }
}

/// Security events carry the time they happened, so they can be a little
/// older than the entries committed just before them. Reading newest first
/// stops this far past `since`, and time bounds found by sequence are
/// widened by it.
const TIME_SLACK: Micros = 5 * 60 * 1_000_000;

impl AuditFilter {
    /// Does `rec` pass every filter (not visibility)?
    pub fn matches(&self, rec: &AuditRecord) -> bool {
        !(self.since.is_some_and(|t| rec.at < t)
            || self.until.is_some_and(|t| rec.at >= t)
            || self.actor.as_ref().is_some_and(|a| *a != rec.actor)
            || self.action.as_ref().is_some_and(|a| *a != rec.action)
            || self.object.is_some_and(|o| {
                !(rec.created.contains(&o) || rec.updated.contains(&o) || rec.deleted.contains(&o))
            }))
    }
}

/// Whether `scope` may see `rec`: administrators and auditors see every entry, anyone
/// else only writes made for them (never the server's maintenance, whatever
/// the principal is called).
pub fn can_read(scope: &ScopeSet, rec: &AuditRecord) -> bool {
    scope.admin || scope.auditor || (!rec.maintenance && rec.actor == scope.principal)
}

/// Keys read per page while listing: the first page holds `limit` keys, at
/// most [`FIRST_PAGE`], and each later one twice as many, up to [`PAGE`].
const FIRST_PAGE: usize = 16;
const PAGE: usize = 256;

/// Entries visible to `scope` that match `f`, newest first (by commit
/// sequence). Non-administrators, and administrators filtering by a
/// principal, read that principal's `AU/a/` range; otherwise `AU/t/` is
/// read. Reading stops after `f.limit` matches or at the first entry older
/// than `f.since`, so the cost depends on how far back the answer lies, not
/// on the size of the trail. Scans are charged to `kv`'s budget, if any.
pub async fn list(kv: &dyn KvRead, scope: &ScopeSet, f: &AuditFilter) -> Result<Vec<AuditRecord>> {
    let by_actor = match (&f.actor, scope.admin || scope.auditor) {
        (Some(a), false) if *a != scope.principal => return Ok(Vec::new()),
        (_, false) => Some(scope.principal.as_str()),
        // `system` also names maintenance entries, which have no index.
        (Some(a), true) if a != SYSTEM_ACTOR => Some(a.as_str()),
        (_, true) => None,
    };
    let prefix = match by_actor {
        Some(a) => audit_actor_prefix(a)?,
        None => P_AUDIT_TIME.to_vec(),
    };
    let mut out = Vec::new();
    let mut after: Option<Bytes> = None;
    let mut size = f.limit.clamp(1, FIRST_PAGE);
    while out.len() < f.limit {
        let page = kv.scan_range(&prefix, after.as_deref(), size).await?;
        let records = match by_actor {
            None => page
                .iter()
                .map(|(k, v)| decode(k, v))
                .collect::<Result<Vec<_>>>()?,
            // Index keys name entries: read a page's entries concurrently.
            Some(_) => {
                let mut keys = Vec::with_capacity(page.len());
                for (k, _) in &page {
                    if let Key::AuditByActor { seq, id, .. } = Key::decode(k)? {
                        keys.push(Key::Audit { seq, id }.encode()?);
                    }
                }
                let values = futures::future::try_join_all(keys.iter().map(|k| kv.get(k))).await?;
                let mut recs = Vec::with_capacity(keys.len());
                for (k, v) in keys.iter().zip(values) {
                    if let Some(v) = v {
                        recs.push(decode(k, &v)?);
                    }
                }
                recs
            }
        };
        for rec in records {
            if f.since
                .is_some_and(|t| rec.at < t.saturating_sub(TIME_SLACK))
            {
                return Ok(out);
            }
            if !can_read(scope, &rec) || !f.matches(&rec) {
                continue;
            }
            out.push(rec);
            if out.len() >= f.limit {
                return Ok(out);
            }
        }
        match page.last() {
            Some((k, _)) if page.len() == size => after = Some(k.clone()),
            _ => break,
        }
        size = size.saturating_mul(2).min(PAGE);
    }
    Ok(out)
}

/// One page of entries, oldest first (by commit sequence, then entry id),
/// for exports: entries after commit sequence `after_seq` that match `f`.
/// A page ends at a commit-sequence boundary once `f.limit` entries
/// matched, so a page with fewer entries than `f.limit` is the last, and
/// the next page starts after the last entry's `seq`. Reads the trail in
/// windows of commit sequences, so memory stays bounded however large the
/// trail is. Administrators and auditors only.
pub async fn list_oldest(
    kv: &dyn KvRead,
    scope: &ScopeSet,
    f: &AuditFilter,
    after_seq: Option<u64>,
) -> Result<Vec<AuditRecord>> {
    if !(scope.admin || scope.auditor) {
        return Err(BambooError::Forbidden(
            "reading the whole audit trail oldest first needs an administrator or auditor".into(),
        ));
    }
    let mut out = Vec::new();
    let Some((k, v)) = kv.scan_prefix(P_AUDIT_TIME, 1).await?.into_iter().next() else {
        return Ok(out);
    };
    let top = decode(&k, &v)?.seq;
    let mut a = match (after_seq, f.since) {
        (Some(s), _) => s.saturating_add(1),
        (None, Some(t)) => first_seq_from(kv, t.saturating_sub(TIME_SLACK), 0, top).await?,
        (None, None) => oldest_seq(kv, top).await?,
    };
    let end = match f.until {
        Some(t) => match first_seq_from(kv, t.saturating_add(TIME_SLACK), 0, top).await? {
            0 => return Ok(out),
            s => s - 1,
        },
        None => top,
    };
    let limit = f.limit.max(1);
    let cap = limit.saturating_mul(4).saturating_add(PAGE);
    let mut width = u64::try_from(limit.clamp(16, 4096)).unwrap_or(4096);
    let mut current: Option<u64> = None;
    while a <= end {
        let hi = a.saturating_add(width - 1).min(end);
        let Some(window) = read_window(kv, a, hi, cap).await? else {
            // Too many entries in this window to hold at once: narrow it.
            width = (width / 4).max(1);
            continue;
        };
        if window.is_empty() {
            width = width.saturating_mul(4).min(1 << 32);
        }
        for rec in window {
            if out.len() >= limit && current != Some(rec.seq) {
                return Ok(out);
            }
            current = Some(rec.seq);
            if can_read(scope, &rec) && f.matches(&rec) {
                out.push(rec);
            }
        }
        if hi == u64::MAX {
            break;
        }
        a = hi + 1;
    }
    Ok(out)
}

/// The lowest commit sequence that has an entry (`top` at most).
async fn oldest_seq(kv: &dyn KvRead, top: u64) -> Result<u64> {
    let (mut lo, mut hi) = (0, top);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if at_or_below(kv, mid).await?.is_some() {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    Ok(lo)
}

/// Entries with a commit sequence in `lo..=hi`, oldest first; `None` when
/// there are more than `cap`.
async fn read_window(
    kv: &dyn KvRead,
    lo: u64,
    hi: u64,
    cap: usize,
) -> Result<Option<Vec<AuditRecord>>> {
    let mut out = Vec::new();
    let mut after: Bytes = Bytes::from(audit_seq_floor(hi));
    'pages: loop {
        let page = kv.scan_range(P_AUDIT_TIME, Some(&after), PAGE).await?;
        let n = page.len();
        for (k, v) in &page {
            if let Key::Audit { seq, .. } = Key::decode(k)? {
                if seq < lo {
                    break 'pages;
                }
            }
            if out.len() >= cap {
                return Ok(None);
            }
            out.push(decode(k, v)?);
        }
        match page.last() {
            Some((k, _)) if n == PAGE => after = k.clone(),
            _ => break,
        }
    }
    out.sort_by_key(|r| (r.seq, r.id));
    Ok(Some(out))
}

/// The entry an audit inbox object becomes, committed at `seq`. Objects
/// that could not be read are recorded as such, by `system`.
pub fn inbox_entry(item: &bamboo_storage::audit_inbox::InboxItem, seq: u64) -> AuditRecord {
    match &item.event {
        Some(e) => AuditRecord {
            subject: e.subject.clone(),
            detail: e.detail.clone(),
            ..AuditRecord::empty(item.id, seq, e.at, &e.actor, &e.action)
        },
        None => AuditRecord {
            maintenance: true,
            detail: Some(format!(
                "audit inbox object {} could not be read as an event",
                item.name
            )),
            ..AuditRecord::empty(
                item.id,
                seq,
                bamboo_core::model::now_micros(),
                SYSTEM_ACTOR,
                "inbox_invalid",
            )
        },
    }
}

fn decode(k: &[u8], v: &[u8]) -> Result<AuditRecord> {
    AuditRecord::decode(v).map_err(|e| {
        BambooError::Codec(format!(
            "audit entry {}: {e}",
            bamboo_core::keys::render_key(k)
        ))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_known_vector() {
        assert_eq!(
            sha256_hex("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn contexts() {
        let s = ScopeSet::new("alex");
        let c = AuditContext::statement(&s, "CREATE (n)");
        assert_eq!((c.actor.as_str(), c.action.as_str()), ("alex", "statement"));
        assert_eq!(c.statement_sha256, Some(sha256_hex("CREATE (n)")));
        assert_eq!(AuditContext::admin(&s, "CREATE INDEX").action, "admin");
        let d = AuditContext::default();
        assert_eq!(
            (d.actor.as_str(), d.action.as_str()),
            ("system", "internal")
        );
        assert_eq!(d.statement_sha256, None);
    }
}
