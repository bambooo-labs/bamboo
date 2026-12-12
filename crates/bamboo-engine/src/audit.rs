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
//! * there is no way to edit an entry: no statement or procedure writes
//!   under `AU/`; only the writer adds entries (with each commit, and for
//!   security events taken in from the audit inbox) and removes them, once
//!   they are older than `[audit] retention_days`, in a commit that itself
//!   records the removal,
//! * entries are chained: each carries a SHA-256 over its contents and the
//!   hash of the entry before it, so `memory.auditVerify()` detects an entry
//!   changed, removed or inserted in the store.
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
    audit_actor_prefix, mb_object_id, Key, P_AUDIT_TIME, P_MB_GRANT, P_MB_RESTRICTED,
};
use bamboo_core::model::{
    decode_audit, encode_audit, encode_record, AuditEvent, AuditRecord, Micros, AUDIT_MAX_IDS,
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

/// Build the `AU/` keys for a batch about to commit: the entry for `ctx`
/// listing which vertices, relationships and suggestions `pending` creates,
/// updates or deletes (from `objects`, without reading the store), its
/// `AU/a/` index key when it was made for a principal, and a `system`
/// entry for objects removed as housekeeping, if any. The entries are
/// chained onto `head`, which then names the last of them.
#[allow(clippy::too_many_arguments)]
pub fn entries(
    pending: &BTreeMap<Vec<u8>, Option<Bytes>>,
    objects: &TxObjects,
    ctx: &AuditContext,
    seq: u64,
    at: Micros,
    idempotency_key: Option<String>,
    counts: AuditCounts,
    head: &mut Option<String>,
) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let (mut mine, mut swept) = (Touched::default(), Touched::default());
    // Vertices whose vectors alone (re-embedding) or shares changed: listed
    // as updated unless the batch also writes the vertex itself.
    let mut listed: BTreeSet<ObjectId> = BTreeSet::new();
    let mut vectors_only: BTreeSet<ObjectId> = BTreeSet::new();
    for k in pending.keys() {
        // A share (`MB/g/`) or restriction (`MB/x/`) changes who can read a
        // memory: the entry lists the memory as updated.
        if k.starts_with(P_MB_GRANT) || k.starts_with(P_MB_RESTRICTED) {
            if let Ok(id) = mb_object_id(k) {
                vectors_only.insert(id);
            }
        }
    }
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
            id: ObjectId::new(),
            seq,
            at,
            actor: ctx.actor.clone(),
            action: ctx.action.clone(),
            maintenance: ctx.maintenance,
            statement_sha256: ctx.statement_sha256.clone(),
            idempotency_key: idem,
            created: t.created,
            updated: t.updated,
            deleted: t.deleted,
            ids_omitted: t.omitted,
            nodes_created: counts.nodes_created,
            nodes_deleted: counts.nodes_deleted,
            relationships_created: counts.relationships_created,
            relationships_deleted: counts.relationships_deleted,
            properties_set: counts.properties_set,
            subject: None,
            detail: None,
            prev_hash: None,
            hash: None,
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
    seal(&mut recs, head)?;
    encode_entries(recs)
}

/// Prefix of the `TX/` records that mark inbox events as taken in;
/// clients may not use it for their own idempotency keys.
pub const INBOX_MARK_PREFIX: &str = "audit-inbox:";

/// Action of an alert entry (bulk delete, repeated failed sign-ins, ...).
pub const ALERT_ACTION: &str = "alert";

/// Chain `recs`, in order, onto `head`, and move `head` to the last one.
fn seal(recs: &mut [AuditRecord], head: &mut Option<String>) -> Result<()> {
    for r in recs {
        r.prev_hash = head.clone();
        r.hash = None;
        let h = chain_hash(r)?;
        r.hash = Some(h.clone());
        *head = Some(h);
    }
    Ok(())
}

/// The hash an entry carries: SHA-256 (hex) over a fixed label and the
/// entry with `hash` left empty, which includes `prev_hash`.
pub fn chain_hash(rec: &AuditRecord) -> Result<String> {
    let mut r = rec.clone();
    r.hash = None;
    let mut ctx = ring::digest::Context::new(&ring::digest::SHA256);
    ctx.update(b"bamboo-audit-chain-v1\n");
    ctx.update(&encode_record(&r)?);
    Ok(hex(ctx.finish().as_ref()))
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

/// `AU/t/` entries and their `AU/a/` index keys.
fn encode_entries(recs: Vec<AuditRecord>) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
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
            encode_audit(&rec)?,
        ));
    }
    Ok(out)
}

/// Entries for security events taken in from the audit inbox, each keeping
/// the id it was given there, chained onto `head` in the order given.
/// Events by `system` (alerts) are maintenance entries; the others are
/// listed under their actor too, so people see their own sign-ins.
pub fn event_entries(
    events: &[(ObjectId, AuditEvent)],
    seq: u64,
    at: Micros,
    head: &mut Option<String>,
) -> Result<Vec<(Vec<u8>, Vec<u8>)>> {
    let mut recs: Vec<AuditRecord> = events
        .iter()
        .map(|(id, e)| {
            let e = e.clone().clipped();
            let detail = reported(e.detail, e.at, at);
            AuditRecord {
                id: *id,
                seq,
                at,
                maintenance: e.actor == SYSTEM_ACTOR,
                actor: e.actor,
                action: e.action,
                statement_sha256: None,
                idempotency_key: None,
                created: Vec::new(),
                updated: Vec::new(),
                deleted: Vec::new(),
                ids_omitted: 0,
                nodes_created: 0,
                nodes_deleted: 0,
                relationships_created: 0,
                relationships_deleted: 0,
                properties_set: 0,
                subject: e.subject,
                detail,
                prev_hash: None,
                hash: None,
            }
        })
        .collect();
    seal(&mut recs, head)?;
    encode_entries(recs)
}

/// How far a recorder's clock may differ from the commit before the time
/// it reported is noted in the detail.
const REPORTED_SLACK: Micros = 60_000_000;

/// An event's entry is dated when it is committed, so the trail's times
/// follow its order whatever the recorder's clock says (retention and the
/// `since`/`until` cut-offs rely on that). A reported time more than a
/// minute away is kept in the detail, clamped to the commit time (an event
/// cannot be reported from the future).
fn reported(detail: Option<String>, reported: Micros, committed: Micros) -> Option<String> {
    if committed.abs_diff(reported) <= REPORTED_SLACK.unsigned_abs() {
        return detail;
    }
    let note = format!(
        "reported at {}",
        bamboo_core::model::format_micros(reported.min(committed))
    );
    Some(match detail {
        Some(d) => format!("{d} ({note})"),
        None => note,
    })
}

/// Order the entries of one commit (all with the same `seq`) along their
/// chain, newest first, starting from the entry whose hash is `want` (or,
/// with no `want`, the one no other entry points back to). Returns the
/// ordered entries and those left over, which are not on that chain.
fn chain_order(
    group: Vec<AuditRecord>,
    want: Option<&str>,
) -> (Vec<AuditRecord>, Vec<AuditRecord>) {
    let mut rest = group;
    let mut out = Vec::with_capacity(rest.len());
    let mut want: Option<String> = match want {
        Some(w) => Some(w.to_string()),
        None => {
            let pointed: BTreeSet<&str> =
                rest.iter().filter_map(|r| r.prev_hash.as_deref()).collect();
            let tops: Vec<&AuditRecord> = rest
                .iter()
                .filter(|r| r.hash.as_deref().is_some_and(|h| !pointed.contains(h)))
                .collect();
            match tops.as_slice() {
                [one] => one.hash.clone(),
                _ => None,
            }
        }
    };
    while let Some(w) = want.take() {
        let Some(i) = rest
            .iter()
            .position(|r| r.hash.as_deref() == Some(w.as_str()))
        else {
            break;
        };
        let r = rest.swap_remove(i);
        want = r.prev_hash.clone();
        out.push(r);
    }
    (out, rest)
}

/// Keys of the newest commit's entries (one `seq`), read from `AU/t/`.
async fn newest_group(kv: &dyn KvRead) -> Result<Vec<AuditRecord>> {
    let mut out: Vec<AuditRecord> = Vec::new();
    let mut after: Option<Bytes> = None;
    loop {
        let page = kv
            .scan_range(P_AUDIT_TIME, after.as_deref(), FIRST_PAGE)
            .await?;
        for (k, v) in &page {
            let rec = decode(k, v)?;
            if out.first().is_some_and(|f| f.seq != rec.seq) {
                return Ok(out);
            }
            out.push(rec);
        }
        match page.last() {
            Some((k, _)) if page.len() == FIRST_PAGE => after = Some(k.clone()),
            _ => return Ok(out),
        }
    }
}

/// The hash of the newest entry in the trail, which the next entry points
/// back to; `None` for an empty trail or one whose newest entry predates
/// chaining.
pub async fn head(kv: &dyn KvRead) -> Result<Option<String>> {
    let (ordered, _) = chain_order(newest_group(kv).await?, None);
    Ok(ordered.first().and_then(|r| r.hash.clone()))
}

/// Where the chain is broken.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct ChainBreak {
    pub seq: u64,
    pub id: Option<ObjectId>,
    pub at: Option<Micros>,
    pub reason: String,
}

/// Result of [`verify`].
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct VerifyReport {
    /// Entries read.
    pub entries: u64,
    /// Entries whose hash matched and that link to the next older entry.
    pub verified: u64,
    /// Entries written before the trail was chained (not checked).
    pub unchained: u64,
    /// Hash of the newest entry: record it elsewhere to detect the newest
    /// entries being removed later.
    pub head: Option<String>,
    /// The oldest verified entry points to an entry that is no longer
    /// there (removed by retention).
    pub starts_after_removed: bool,
    /// The first problem found, newest first; `None` when the chain holds.
    pub broken: Option<ChainBreak>,
}

/// Check the whole trail, newest first: every chained entry's hash must
/// match its contents, and each must point back to the entry committed
/// before it. Stops at the first break.
pub async fn verify(kv: &dyn KvRead) -> Result<VerifyReport> {
    let mut rep = VerifyReport::default();
    // The hash the next (older) entry must have, once known.
    let mut want: Option<String> = None;
    let mut top = true;
    let mut oldest_prev: Option<String> = None;
    let mut group: Vec<AuditRecord> = Vec::new();
    let mut after: Option<Bytes> = None;
    let mut done = false;
    while !done {
        let page = kv.scan_range(P_AUDIT_TIME, after.as_deref(), PAGE).await?;
        done = page.len() < PAGE;
        if let Some((k, _)) = page.last() {
            after = Some(k.clone());
        }
        let mut recs = Vec::with_capacity(page.len() + 1);
        for (k, v) in &page {
            match decode(k, v) {
                Ok(r) => recs.push(r),
                Err(e) => {
                    let seq = match Key::decode(k) {
                        Ok(Key::Audit { seq, .. }) => seq,
                        _ => 0,
                    };
                    rep.broken = Some(ChainBreak {
                        seq,
                        id: None,
                        at: None,
                        reason: format!("unreadable entry: {e}"),
                    });
                    return Ok(rep);
                }
            }
        }
        let mut flush = |group: Vec<AuditRecord>, rep: &mut VerifyReport| -> bool {
            if group.is_empty() {
                return true;
            }
            let seq = group[0].seq;
            rep.entries += group.len() as u64;
            let unchained = group.iter().filter(|r| r.hash.is_none()).count();
            if unchained == group.len() {
                if let Some(w) = &want {
                    rep.broken = Some(ChainBreak {
                        seq,
                        id: None,
                        at: Some(group[0].at),
                        reason: format!(
                            "the next older entry should have hash {w}, but it is unchained"
                        ),
                    });
                    return false;
                }
                rep.unchained += unchained as u64;
                top = false;
                return true;
            }
            let (ordered, rest) = chain_order(group, want.as_deref());
            if top {
                rep.head = ordered.first().and_then(|r| r.hash.clone());
                top = false;
            }
            if let Some(r) = rest.first() {
                rep.broken = Some(ChainBreak {
                    seq,
                    id: Some(r.id),
                    at: Some(r.at),
                    reason: match (&want, ordered.is_empty()) {
                        (Some(w), true) => format!("an entry is missing: none has hash {w}"),
                        _ => "an entry is not on the chain".into(),
                    },
                });
                return false;
            }
            for r in &ordered {
                match chain_hash(r) {
                    Ok(h) if Some(&h) == r.hash.as_ref() => {}
                    _ => {
                        rep.broken = Some(ChainBreak {
                            seq,
                            id: Some(r.id),
                            at: Some(r.at),
                            reason: "the entry was changed: its hash does not match".into(),
                        });
                        return false;
                    }
                }
                rep.verified += 1;
                oldest_prev = r.prev_hash.clone();
            }
            want = oldest_prev.clone();
            true
        };
        for r in recs {
            if group.first().is_some_and(|g| g.seq != r.seq)
                && !flush(std::mem::take(&mut group), &mut rep)
            {
                return Ok(rep);
            }
            group.push(r);
        }
        if done && !flush(std::mem::take(&mut group), &mut rep) {
            return Ok(rep);
        }
    }
    rep.starts_after_removed = want.is_some();
    Ok(rep)
}

/// A scan cursor past every `AU/t/` entry of commits newer than `seq`, so
/// a forward scan from it starts at the newest entry committed at or before
/// `seq`; `None` (scan from the start) when no commit can be newer.
fn after_newer_than(seq: u64) -> Option<Vec<u8>> {
    let newer = seq.checked_add(1)?;
    let mut k = P_AUDIT_TIME.to_vec();
    k.extend_from_slice(&(!newer).to_be_bytes());
    // Past every id of commit `newer` (ids are 16 bytes).
    k.extend_from_slice(&[0xFF; 17]);
    Some(k)
}

/// The newest entry committed at or before `seq`.
async fn at_or_before(kv: &dyn KvRead, seq: u64) -> Result<Option<AuditRecord>> {
    let start = after_newer_than(seq);
    let page = kv.scan_range(P_AUDIT_TIME, start.as_deref(), 1).await?;
    page.first().map(|(k, v)| decode(k, v)).transpose()
}

/// Up to `limit` keys (`AU/t/` and their `AU/a/` index keys) of the oldest
/// entries made before `cutoff`, oldest first, for retention: a run that
/// stops partway leaves the trail shortened from its start, never a gap.
/// A commit expires when its newest entry is older than `cutoff`. The
/// trail is ordered by commit, so the boundary and the oldest entries are
/// found by bisection, without reading the whole trail.
pub async fn expired(
    kv: &dyn KvRead,
    last_seq: u64,
    cutoff: Micros,
    limit: usize,
) -> Result<Vec<Vec<u8>>> {
    // Largest seq whose newest entry at or before it is older than cutoff.
    let (mut lo, mut hi) = (0u64, last_seq);
    if at_or_before(kv, hi).await?.is_some_and(|r| r.at < cutoff) {
        lo = hi;
    } else {
        while lo < hi {
            let mid = lo + (hi - lo).div_ceil(2);
            match at_or_before(kv, mid).await? {
                Some(r) if r.at >= cutoff => hi = mid - 1,
                _ => lo = mid,
            }
        }
    }
    let Some(boundary) = at_or_before(kv, lo).await? else {
        return Ok(Vec::new());
    };
    if boundary.at >= cutoff {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let mut taken = 0usize;
    let mut from = 0u64;
    while taken < limit && from <= boundary.seq {
        let Some(start) = first_seq_where(kv, from, boundary.seq, |r| r.seq >= from).await? else {
            break;
        };
        let hi = start.saturating_add(WINDOW - 1).min(boundary.seq);
        for (k, rec) in window(kv, start, hi).await? {
            if taken >= limit {
                break;
            }
            if !rec.maintenance {
                out.push(
                    Key::AuditByActor {
                        actor: rec.actor,
                        seq: rec.seq,
                        id: rec.id,
                    }
                    .encode()?,
                );
            }
            out.push(k.to_vec());
            taken += 1;
        }
        match hi.checked_add(1) {
            Some(n) => from = n,
            None => break,
        }
    }
    Ok(out)
}

/// The entries of commits `start..=hi`, oldest first (by commit, then id,
/// which is the order they were made in).
async fn window(kv: &dyn KvRead, start: u64, hi: u64) -> Result<Vec<(Bytes, AuditRecord)>> {
    let mut out = Vec::new();
    let mut after = after_newer_than(hi).map(Bytes::from);
    'read: loop {
        let page = kv.scan_range(P_AUDIT_TIME, after.as_deref(), PAGE).await?;
        for (k, v) in &page {
            let rec = decode(k, v)?;
            if rec.seq < start {
                break 'read;
            }
            out.push((k.clone(), rec));
        }
        match page.last() {
            Some((k, _)) if page.len() == PAGE => after = Some(k.clone()),
            _ => break,
        }
    }
    out.sort_by_key(|(_, r)| (r.seq, r.id));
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
    /// Only entries that created, updated or deleted this object.
    pub object: Option<ObjectId>,
    /// Only entries with this action (`statement`, `sign_in`, `alert`, ...).
    pub action: Option<String>,
    /// Newest entries returned.
    pub limit: usize,
}

impl Default for AuditFilter {
    fn default() -> Self {
        AuditFilter {
            since: None,
            until: None,
            actor: None,
            object: None,
            action: None,
            limit: 100,
        }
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
            if f.since.is_some_and(|t| rec.at < t) {
                return Ok(out);
            }
            if !can_read(scope, &rec)
                || f.until.is_some_and(|t| rec.at >= t)
                || f.actor.as_ref().is_some_and(|a| *a != rec.actor)
                || f.action.as_ref().is_some_and(|a| *a != rec.action)
                || f.object.is_some_and(|o| {
                    !(rec.created.contains(&o)
                        || rec.updated.contains(&o)
                        || rec.deleted.contains(&o))
                })
            {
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

/// Commits read per window by [`list_oldest_first`].
const WINDOW: u64 = 256;

/// The smallest `s` in `lo..=hi` for which `pred(newest entry at or before
/// s)` holds, where `pred` turns true once and stays true as `s` grows;
/// `None` when it holds nowhere in the range.
async fn first_seq_where<F>(kv: &dyn KvRead, lo: u64, hi: u64, pred: F) -> Result<Option<u64>>
where
    F: Fn(&AuditRecord) -> bool,
{
    if lo > hi || !at_or_before(kv, hi).await?.is_some_and(|r| pred(&r)) {
        return Ok(None);
    }
    let (mut lo, mut hi) = (lo, hi);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if at_or_before(kv, mid).await?.is_some_and(|r| pred(&r)) {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    Ok(Some(lo))
}

/// Entries visible to `scope` that match `f`, oldest first, from commits
/// after `after_seq`: for exports, which continue from the last `seq` they
/// received. The trail is stored newest first, so it is read in windows of
/// [`WINDOW`] commits, each read newest first and turned around; gaps left
/// by retention are skipped by bisection, and so is everything before
/// `f.since`. Reading stops after `f.limit` matches or at the first entry
/// at or after `f.until`. Not charged to a scan budget: callers must be
/// administrators or auditors.
pub async fn list_oldest_first(
    kv: &dyn KvRead,
    scope: &ScopeSet,
    f: &AuditFilter,
    after_seq: u64,
) -> Result<Vec<AuditRecord>> {
    let mut out = Vec::new();
    let Some(newest) = kv
        .scan_range(P_AUDIT_TIME, None, 1)
        .await?
        .into_iter()
        .next()
    else {
        return Ok(out);
    };
    let last = decode(&newest.0, &newest.1)?.seq;
    let Some(mut lo) = after_seq.checked_add(1) else {
        return Ok(out);
    };
    if let Some(since) = f.since {
        match first_seq_where(kv, lo, last, |r| r.at >= since).await? {
            Some(s) => lo = s,
            None => return Ok(out),
        }
    }
    while lo <= last && out.len() < f.limit {
        // The first commit at or after `lo` that still has entries.
        let Some(start) = first_seq_where(kv, lo, last, |r| r.seq >= lo).await? else {
            break;
        };
        let hi = start.saturating_add(WINDOW - 1).min(last);
        for (_, rec) in window(kv, start, hi).await? {
            if f.until.is_some_and(|t| rec.at >= t) {
                return Ok(out);
            }
            if !can_read(scope, &rec)
                || f.since.is_some_and(|t| rec.at < t)
                || f.actor.as_ref().is_some_and(|a| *a != rec.actor)
                || f.action.as_ref().is_some_and(|a| *a != rec.action)
                || f.object.is_some_and(|o| {
                    !(rec.created.contains(&o)
                        || rec.updated.contains(&o)
                        || rec.deleted.contains(&o))
                })
            {
                continue;
            }
            out.push(rec);
            if out.len() >= f.limit {
                return Ok(out);
            }
        }
        match hi.checked_add(1) {
            Some(n) => lo = n,
            None => break,
        }
    }
    Ok(out)
}

fn decode(k: &[u8], v: &[u8]) -> Result<AuditRecord> {
    decode_audit(v).map_err(|e| {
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
