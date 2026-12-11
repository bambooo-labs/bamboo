// SPDX-License-Identifier: Elastic-2.0
//! The audit chain, security events and retention: every entry records
//! the hash of the one before it and `memory.auditVerify` finds edits and
//! removals; inbox events are folded once, even after a crash; retention
//! removes old entries and the chain still verifies; exports read the
//! trail oldest first, page by page.

use bamboo_core::config::BambooConfig;
use bamboo_core::error::{BambooError, Result};
use bamboo_core::keys::{Key, K_AUDIT_ANCHOR, K_AUDIT_HEAD, P_AUDIT_TIME};
use bamboo_core::model::{encode_record, AuditEvent, AuditRecord, Micros};
use bamboo_core::ScopeSet;
use bamboo_engine::audit::{entry_hash, verify, GENESIS};
use bamboo_engine::kv::KvRead;
use bamboo_engine::writer::{PartitionWriter, WriterIdentity};
use bamboo_engine::{Engine, QueryRequest, QueryResponse};
use bamboo_storage::audit_inbox::AuditInbox;
use serde_json::Value as J;
use slatedb::object_store::memory::InMemory;
use slatedb::object_store::{ObjectStore, ObjectStoreExt};
use std::sync::Arc;
use std::time::Duration;

const DAY: Micros = 86_400 * 1_000_000;

fn id() -> WriterIdentity {
    WriterIdentity {
        holder: "w".into(),
        endpoint: String::new(),
        lease_wait: Duration::from_secs(5),
    }
}

async fn open(store: Arc<dyn ObjectStore>, tune: impl FnOnce(&mut BambooConfig)) -> Engine {
    let mut cfg = BambooConfig::in_memory();
    cfg.engine.default_vec_dims = 4;
    cfg.engine.suggestions.enabled = true;
    tune(&mut cfg);
    Engine::open_writers(store, &cfg, None, id(), &cfg.engine.partitions)
        .await
        .unwrap()
}

async fn engine() -> (Engine, Arc<dyn ObjectStore>) {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    (open(store.clone(), |_| {}).await, store)
}

fn admin() -> ScopeSet {
    ScopeSet {
        admin: true,
        ..ScopeSet::new("admin")
    }
}

fn auditor() -> ScopeSet {
    ScopeSet {
        auditor: true,
        ..ScopeSet::new("audra")
    }
}

async fn run(e: &Engine, scope: &ScopeSet, q: &str) -> Result<QueryResponse> {
    e.execute(
        scope,
        QueryRequest {
            query: q.into(),
            ..QueryRequest::default()
        },
    )
    .await
}

async fn write(e: &Engine, who: &str, n: usize) {
    for i in 0..n {
        run(
            e,
            &ScopeSet::new(who),
            &format!("CREATE (:Fact {{text: 'fact {who} {i}'}})"),
        )
        .await
        .unwrap();
    }
}

fn writer(e: &Engine) -> Arc<PartitionWriter> {
    e.home_writer().unwrap().clone()
}

/// Every entry with its key, oldest first in chain order.
async fn entries(e: &Engine) -> Vec<(Vec<u8>, AuditRecord)> {
    let db = writer(e).db();
    let kv: &dyn KvRead = db.as_ref();
    let mut v: Vec<(Vec<u8>, AuditRecord)> = kv
        .scan_prefix(P_AUDIT_TIME, usize::MAX)
        .await
        .unwrap()
        .into_iter()
        .map(|(k, v)| (k.to_vec(), AuditRecord::decode(&v).unwrap()))
        .collect();
    v.sort_by_key(|(_, r)| (r.seq, r.id));
    v
}

async fn check(e: &Engine) -> bamboo_engine::audit::VerifyReport {
    let db = writer(e).db();
    verify(db.as_ref()).await.unwrap()
}

async fn put_raw(e: &Engine, k: &[u8], v: Vec<u8>) {
    writer(e).db().put(k, v).await.unwrap();
}

async fn delete_raw(e: &Engine, k: &[u8]) {
    writer(e).db().delete(k).await.unwrap();
}

#[tokio::test]
async fn every_entry_is_chained_and_verifies() {
    let (e, _) = engine().await;
    write(&e, "ana", 3).await;
    write(&e, "ben", 2).await;
    let all = entries(&e).await;
    assert_eq!(all.len(), 5);
    assert_eq!(all[0].1.prev_hash.as_deref(), Some(GENESIS));
    for pair in all.windows(2) {
        assert_eq!(
            pair[1].1.prev_hash.as_deref(),
            Some(entry_hash(&pair[0].1).unwrap().as_str())
        );
    }
    let r = check(&e).await;
    assert!(r.ok, "{r:?}");
    assert_eq!(r.checked, 5);
    assert_eq!(r.head, Some(entry_hash(&all[4].1).unwrap()));

    // Through Cypher: administrators and auditors, not members.
    for who in [admin(), auditor()] {
        let rows = run(&e, &who, "CALL memory.auditVerify()").await.unwrap();
        assert_eq!(rows.columns[0], "partition");
        assert_eq!(rows.rows.len(), 1);
        assert_eq!(rows.rows[0][0], J::String("part-01".into()));
        assert_eq!(rows.rows[0][1], J::from(5));
        assert_eq!(rows.rows[0][2], J::Bool(true));
        assert_eq!(rows.rows[0][3], J::Null);
    }
    let yielded = run(
        &e,
        &auditor(),
        "CALL memory.auditVerify() YIELD ok, checked RETURN ok, checked",
    )
    .await
    .unwrap();
    assert_eq!(yielded.rows[0], vec![J::Bool(true), J::from(5)]);
    assert!(matches!(
        run(&e, &ScopeSet::new("ana"), "CALL memory.auditVerify()").await,
        Err(BambooError::Forbidden(_))
    ));

    // The chain carries on after the writer is reopened.
    let w = writer(&e);
    w.close().await.unwrap();
}

#[tokio::test]
async fn the_chain_survives_a_restart() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let e = open(store.clone(), |_| {}).await;
    write(&e, "ana", 2).await;
    e.close().await.unwrap();
    let e = open(store, |_| {}).await;
    write(&e, "ana", 2).await;
    let r = check(&e).await;
    assert!(r.ok, "{r:?}");
    assert_eq!(r.checked, 4);
}

#[tokio::test]
async fn verify_finds_an_edited_entry() {
    let (e, _) = engine().await;
    write(&e, "ana", 4).await;
    let all = entries(&e).await;
    let (k, mut rec) = all[1].clone();
    rec.actor = "mallory".into();
    put_raw(&e, &k, encode_record(&rec).unwrap()).await;
    let r = check(&e).await;
    assert!(!r.ok);
    assert_eq!(r.broken, Some(rec.id));
    assert!(r.reason.unwrap().contains("edited"));
    let rows = run(&e, &admin(), "CALL memory.auditVerify()")
        .await
        .unwrap();
    assert_eq!(rows.rows[0][2], J::Bool(false));
    assert_eq!(rows.rows[0][3], J::String(rec.id.as_string()));
}

#[tokio::test]
async fn verify_finds_removed_entries() {
    // In the middle.
    let (e, _) = engine().await;
    write(&e, "ana", 4).await;
    let all = entries(&e).await;
    delete_raw(&e, &all[2].0).await;
    let r = check(&e).await;
    assert!(!r.ok);
    assert_eq!(r.broken, Some(all[1].1.id));
    assert!(r.reason.unwrap().contains("removed"));

    // The oldest.
    let (e, _) = engine().await;
    write(&e, "ana", 3).await;
    let all = entries(&e).await;
    delete_raw(&e, &all[0].0).await;
    let r = check(&e).await;
    assert!(!r.ok);
    assert_eq!(r.broken, Some(all[1].1.id));

    // The newest, and the newest edited: the chain head no longer matches.
    let (e, _) = engine().await;
    write(&e, "ana", 3).await;
    let all = entries(&e).await;
    delete_raw(&e, &all[2].0).await;
    let r = check(&e).await;
    assert!(!r.ok);
    assert_eq!(r.broken, Some(all[1].1.id));
    let (k, mut rec) = all[1].clone();
    rec.detail = Some("changed".into());
    put_raw(&e, &k, encode_record(&rec).unwrap()).await;
    assert!(!check(&e).await.ok);

    // Every entry gone but the head left behind.
    let (e, _) = engine().await;
    write(&e, "ana", 1).await;
    let all = entries(&e).await;
    delete_raw(&e, &all[0].0).await;
    let r = check(&e).await;
    assert!(!r.ok);
    assert!(r.reason.unwrap().contains("missing"));

    // The head removed.
    let (e, _) = engine().await;
    write(&e, "ana", 2).await;
    delete_raw(&e, K_AUDIT_HEAD).await;
    let r = check(&e).await;
    assert!(!r.ok);
    assert!(r.reason.unwrap().contains("head"));
}

#[tokio::test]
async fn verify_finds_moved_and_unhashed_entries() {
    // An entry copied under another key.
    let (e, _) = engine().await;
    write(&e, "ana", 2).await;
    let all = entries(&e).await;
    let moved = Key::Audit {
        seq: all[1].1.seq + 100,
        id: all[1].1.id,
    }
    .encode()
    .unwrap();
    put_raw(&e, &moved, encode_record(&all[1].1).unwrap()).await;
    let r = check(&e).await;
    assert!(!r.ok);

    // An unhashed entry added inside the chain.
    let (e, _) = engine().await;
    write(&e, "ana", 3).await;
    let all = entries(&e).await;
    let (k, mut rec) = all[1].clone();
    rec.prev_hash = None;
    put_raw(&e, &k, encode_record(&rec).unwrap()).await;
    let r = check(&e).await;
    assert!(!r.ok);
    // ...and at the end.
    let (e, _) = engine().await;
    write(&e, "ana", 2).await;
    let all = entries(&e).await;
    let (k, mut rec) = all[1].clone();
    rec.prev_hash = None;
    put_raw(&e, &k, encode_record(&rec).unwrap()).await;
    assert!(!check(&e).await.ok);
}

/// Entries written before the chain existed (no trailing fields at all)
/// still decode, and the chain starts at the first entry after them.
#[tokio::test]
async fn entries_from_before_the_chain_stay_readable() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let e = open(store.clone(), |_| {}).await;
    write(&e, "ana", 3).await;
    // Rewrite them in the first encoding: no subject, detail or hash.
    for (k, rec) in entries(&e).await {
        let mut bytes = encode_record(&AuditRecord {
            prev_hash: None,
            ..rec.clone()
        })
        .unwrap();
        bytes.truncate(bytes.len() - 3);
        let back = AuditRecord::decode(&bytes).unwrap();
        assert_eq!(back.prev_hash, None);
        assert_eq!(back.subject, None);
        assert_eq!(back.actor, rec.actor);
        put_raw(&e, &k, bytes).await;
    }
    delete_raw(&e, K_AUDIT_HEAD).await;
    e.close().await.unwrap();

    let e = open(store, |_| {}).await;
    let r = check(&e).await;
    assert!(r.ok, "{r:?}");
    assert_eq!(r.checked, 0);
    write(&e, "ben", 2).await;
    let r = check(&e).await;
    assert!(r.ok, "{r:?}");
    assert_eq!(r.checked, 2);
    let all = entries(&e).await;
    assert_eq!(all.len(), 5);
    assert_eq!(all[3].1.prev_hash.as_deref(), Some(GENESIS));
    // memory.audit lists old and new entries alike.
    let rows = run(&e, &admin(), "CALL memory.audit()").await.unwrap();
    assert_eq!(rows.rows.len(), 5);
    // A first hashed entry that does not start the chain is caught.
    let (k, mut rec) = all[3].clone();
    rec.prev_hash = Some("ff".repeat(32));
    put_raw(&e, &k, encode_record(&rec).unwrap()).await;
    assert!(!check(&e).await.ok);
}

fn event(actor: &str, action: &str, subject: &str) -> AuditEvent {
    AuditEvent::new(actor, action)
        .subject(subject)
        .detail("console")
}

#[tokio::test]
async fn inbox_events_are_folded_once_even_after_a_crash() {
    let (e, store) = engine().await;
    write(&e, "ana", 1).await;
    let inbox = AuditInbox::new(store.clone());
    inbox.record(&event("ana", "sign_in", "ana")).await.unwrap();
    tokio::time::sleep(Duration::from_millis(2)).await;
    inbox
        .record(&event("anonymous", "sign_in_failed", "bob"))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(2)).await;
    inbox
        .record(&event("admin", "token_created", "0011223344556677"))
        .await
        .unwrap();
    // A writer that committed the batch and crashed before cleaning up.
    let items = inbox.pending(10).await.unwrap();
    assert_eq!(writer(&e).append_events(&items).await.unwrap(), 3);
    assert_eq!(inbox.pending(10).await.unwrap().len(), 3);
    // The next fold commits nothing again and clears the inbox.
    assert_eq!(e.fold_audit_inbox().await.unwrap(), 0);
    assert!(inbox.pending(10).await.unwrap().is_empty());
    assert_eq!(e.fold_audit_inbox().await.unwrap(), 0);

    let all = entries(&e).await;
    assert_eq!(all.len(), 4);
    let folded: Vec<&AuditRecord> = all.iter().skip(1).map(|(_, r)| r).collect();
    assert!(folded
        .iter()
        .all(|r| r.seq == folded[0].seq && !r.maintenance));
    let ids: Vec<_> = items.iter().map(|i| i.id).collect();
    assert_eq!(folded.iter().map(|r| r.id).collect::<Vec<_>>(), ids);
    assert_eq!(folded[1].action, "sign_in_failed");
    assert_eq!(folded[1].subject.as_deref(), Some("bob"));
    assert_eq!(folded[1].detail.as_deref(), Some("console"));
    assert!(check(&e).await.ok);

    // Events show in memory.audit: everyone sees their own, filtered by action.
    let rows = run(
        &e,
        &ScopeSet::new("ana"),
        "CALL memory.audit({action: 'sign_in'}) YIELD actor, action, subject, detail \
         RETURN actor, action, subject, detail",
    )
    .await
    .unwrap();
    assert_eq!(
        rows.rows,
        vec![vec![
            J::String("ana".into()),
            J::String("sign_in".into()),
            J::String("ana".into()),
            J::String("console".into())
        ]]
    );
    let rows = run(
        &e,
        &auditor(),
        "CALL memory.audit({action: 'sign_in_failed'})",
    )
    .await
    .unwrap();
    assert_eq!(rows.rows.len(), 1);

    // Many events: folded in batches, all of them once.
    for i in 0..3 {
        inbox
            .record(&event("ben", "sign_in", &format!("b{i}")))
            .await
            .unwrap();
    }
    assert_eq!(e.fold_audit_inbox().await.unwrap(), 3);
    assert!(check(&e).await.ok);
}

#[tokio::test]
async fn unreadable_inbox_objects_are_recorded_and_cleared() {
    let (e, store) = engine().await;
    let name = format!(
        "{}/{}.json",
        bamboo_storage::audit_inbox::AUDIT_INBOX_DIR,
        bamboo_core::ObjectId::new()
    );
    store
        .put(
            &slatedb::object_store::path::Path::from(name),
            slatedb::object_store::PutPayload::from("{not json"),
        )
        .await
        .unwrap();
    assert_eq!(e.fold_audit_inbox().await.unwrap(), 1);
    let all = entries(&e).await;
    assert_eq!(all[0].1.action, "inbox_invalid");
    assert!(all[0].1.maintenance);
    assert!(AuditInbox::new(store).pending(10).await.unwrap().is_empty());
}

#[tokio::test]
async fn only_the_home_partition_folds_the_inbox() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let mut cfg = BambooConfig::in_memory();
    cfg.engine.partitions = vec!["home".into(), "other".into()];
    bamboo_storage::lease::ensure_catalog(&store, &cfg.engine.partitions)
        .await
        .unwrap();
    let w = PartitionWriter::open(store.clone(), "other", &cfg.engine, None, id())
        .await
        .unwrap();
    let mut e = Engine::new(cfg.engine.clone());
    e.add_writer(w);
    assert!(e.home_writer().is_none());
    AuditInbox::new(store.clone())
        .record(&event("ana", "sign_in", "ana"))
        .await
        .unwrap();
    assert_eq!(e.fold_audit_inbox().await.unwrap(), 0);
    assert_eq!(AuditInbox::new(store).pending(10).await.unwrap().len(), 1);
}

#[tokio::test]
async fn the_background_job_folds_the_inbox() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let e = Arc::new(
        open(store.clone(), |c| {
            c.audit.fold_secs = 1;
            c.audit.retention_check_secs = 1;
        })
        .await,
    );
    assert_eq!(e.audit_config().fold_secs, 1);
    let job = e.spawn_audit().unwrap();
    AuditInbox::new(store.clone())
        .record(&event("ana", "sign_out", "ana"))
        .await
        .unwrap();
    let mut folded = false;
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if entries(&e)
            .await
            .iter()
            .any(|(_, r)| r.action == "sign_out")
        {
            folded = true;
            break;
        }
    }
    job.abort();
    assert!(folded);
    // An engine without writers runs no job.
    assert!(Arc::new(Engine::new(Default::default()))
        .spawn_audit()
        .is_none());
}

#[tokio::test]
async fn retention_removes_old_entries_and_verify_still_passes() {
    let (e, _) = engine().await;
    write(&e, "ana", 4).await;
    let first = entries(&e).await;
    // Nothing is older than a year yet.
    assert_eq!(e.trim_audit(first[0].1.at + DAY).await.unwrap()[0].1, 0);
    tokio::time::sleep(Duration::from_millis(5)).await;
    write(&e, "ben", 3).await;
    let all = entries(&e).await;
    assert_eq!(all.len(), 7);
    // A year after ana's writes, but before ben's: ana's four go.
    let now = all[4].1.at + 365 * DAY - 1;
    let done = e.trim_audit(now).await.unwrap();
    assert_eq!(done, vec![("part-01".to_string(), 4)]);
    let after = entries(&e).await;
    assert!(after.iter().all(|(_, r)| r.actor != "ana"));
    let trim = &after.last().unwrap().1;
    assert_eq!(trim.action, "retention");
    assert!(trim.maintenance);
    assert!(trim
        .detail
        .as_deref()
        .unwrap()
        .starts_with("removed 4 audit entries"));
    let r = check(&e).await;
    assert!(r.ok, "{r:?}");
    assert_eq!(r.anchor_seq, Some(all[3].1.seq));
    // Index keys of removed entries are gone too: ana reads nothing.
    let rows = run(&e, &ScopeSet::new("ana"), "CALL memory.audit()")
        .await
        .unwrap();
    assert!(rows.rows.is_empty());

    // Later writes keep the chain valid; a second run changes nothing.
    write(&e, "cy", 2).await;
    assert_eq!(e.trim_audit(now).await.unwrap()[0].1, 0);
    assert!(check(&e).await.ok);

    // Far later: everything but the newest commit goes.
    let latest = entries(&e).await.last().unwrap().1.at;
    let n = e.trim_audit(latest + 400 * DAY).await.unwrap()[0].1;
    assert_eq!(n, 5);
    let left = entries(&e).await;
    assert_eq!(left.len(), 2, "{left:?}");
    assert_eq!(left[0].1.actor, "cy");
    assert_eq!(left[1].1.action, "retention");
    let r = check(&e).await;
    assert!(r.ok, "{r:?}");
    // Tampering with the oldest kept entry is still caught.
    let (k, mut rec) = left[0].clone();
    rec.detail = Some("nothing removed".into());
    put_raw(&e, &k, encode_record(&rec).unwrap()).await;
    assert!(!check(&e).await.ok);
}

#[tokio::test]
async fn retention_finishes_an_interrupted_run() {
    let (e, store) = engine().await;
    write(&e, "ana", 3).await;
    tokio::time::sleep(Duration::from_millis(5)).await;
    write(&e, "ben", 2).await;
    let all = entries(&e).await;
    let now = all[3].1.at + 365 * DAY - 1;
    assert_eq!(e.trim_audit(now).await.unwrap()[0].1, 3);
    // An entry left behind below the cut (a crash between batches) is
    // outside the chain: verify passes, and the next run removes it.
    put_raw(&e, &all[0].0, encode_record(&all[0].1).unwrap()).await;
    e.close().await.unwrap();
    let e = open(store, |_| {}).await;
    assert!(check(&e).await.ok);
    let db = writer(&e).db();
    assert!(db.get(K_AUDIT_ANCHOR).await.unwrap().is_some());
    assert_eq!(e.trim_audit(all[0].1.at + DAY).await.unwrap()[0].1, 1);
    assert!(check(&e).await.ok);
    assert!(entries(&e).await.iter().all(|(_, r)| r.actor != "ana"));
}

#[tokio::test]
async fn retention_zero_keeps_everything() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let e = open(store, |c| c.audit.retention_days = 0).await;
    write(&e, "ana", 2).await;
    assert!(e.trim_audit(i64::MAX / 2).await.unwrap().is_empty());
    assert_eq!(entries(&e).await.len(), 2);
    // An empty trail has nothing to trim either.
    let (e, _) = engine().await;
    assert_eq!(e.trim_audit(i64::MAX / 2).await.unwrap()[0].1, 0);
}

async fn oldest_page(e: &Engine, who: &ScopeSet, opts: &str) -> Result<Vec<Vec<J>>> {
    Ok(run(
        e,
        who,
        &format!(
            "CALL memory.audit({{order: 'oldest', {opts}}}) YIELD seq, actor, action, at \
             RETURN seq, actor, action, at"
        ),
    )
    .await?
    .rows)
}

#[tokio::test]
async fn exports_read_oldest_first_page_by_page() {
    let (e, store) = engine().await;
    for i in 0..6 {
        write(&e, if i % 2 == 0 { "ana" } else { "ben" }, 2).await;
    }
    let inbox = AuditInbox::new(store);
    for _ in 0..3 {
        inbox.record(&event("ana", "sign_in", "ana")).await.unwrap();
    }
    e.fold_audit_inbox().await.unwrap();
    write(&e, "ben", 2).await;
    let all = entries(&e).await;
    assert_eq!(all.len(), 17);

    // Pages of 4, following the last entry's seq: every entry once, in order.
    let mut got = Vec::new();
    let mut after: Option<i64> = None;
    loop {
        let cursor = after.map_or(String::new(), |a| format!(", after_seq: {a}"));
        let page = oldest_page(&e, &auditor(), &format!("limit: 4{cursor}"))
            .await
            .unwrap();
        let n = page.len();
        if let Some(last) = page.last() {
            after = last[0].as_i64();
        }
        got.extend(page);
        if n < 4 {
            break;
        }
    }
    let seqs: Vec<i64> = got.iter().map(|r| r[0].as_i64().unwrap()).collect();
    let want: Vec<i64> = all.iter().map(|(_, r)| r.seq as i64).collect();
    assert_eq!(seqs, want);

    // Filters.
    let rows = oldest_page(&e, &admin(), "actor: 'ben', limit: 100")
        .await
        .unwrap();
    assert_eq!(rows.len(), 8);
    assert!(rows.iter().all(|r| r[1] == J::String("ben".into())));
    let rows = oldest_page(&e, &admin(), "action: 'sign_in', limit: 100")
        .await
        .unwrap();
    assert_eq!(rows.len(), 3);
    let mid = &all[8].1;
    let since = bamboo_core::model::format_micros(mid.at);
    let rows = oldest_page(&e, &admin(), &format!("since: '{since}', limit: 100"))
        .await
        .unwrap();
    assert!(rows.len() >= 9 && rows.len() < 17, "{}", rows.len());
    assert!(rows
        .iter()
        .all(|r| r[3].as_str().unwrap() >= since.as_str()));
    let rows = oldest_page(&e, &admin(), &format!("until: '{since}', limit: 100"))
        .await
        .unwrap();
    assert!(rows.len() <= 8 && !rows.is_empty());
    let rows = oldest_page(&e, &admin(), "until: '1999-01-01T00:00:00Z'")
        .await
        .unwrap();
    assert!(rows.is_empty());

    // Oldest first is for administrators and auditors.
    assert!(matches!(
        oldest_page(&e, &ScopeSet::new("ana"), "limit: 5").await,
        Err(BambooError::Forbidden(_))
    ));
    // Bad options.
    for bad in ["order: 'sideways'", "after_seq: -1", "action: 3"] {
        assert!(run(&e, &admin(), &format!("CALL memory.audit({{{bad}}})"))
            .await
            .is_err());
    }
    assert!(run(&e, &admin(), "CALL memory.audit({after_seq: 3})")
        .await
        .is_err());
    // An empty trail.
    let (empty, _) = engine().await;
    assert!(oldest_page(&empty, &admin(), "limit: 5")
        .await
        .unwrap()
        .is_empty());
    let r = run(&empty, &admin(), "CALL memory.auditVerify()")
        .await
        .unwrap();
    assert_eq!(r.rows[0][2], J::Bool(true));
    assert_eq!(r.rows[0][5], J::Null);
}

/// Old entries cannot be hidden from verification by rewriting the anchor
/// past entries that are still there: they are simply not checked, and
/// the oldest checked entry must match the anchor.
#[tokio::test]
async fn a_forged_anchor_is_caught() {
    let (e, _) = engine().await;
    write(&e, "ana", 4).await;
    let all = entries(&e).await;
    let forged = bamboo_core::model::AuditChainPoint {
        seq: all[1].1.seq,
        id: all[1].1.id,
        hash: GENESIS.into(),
    };
    put_raw(&e, K_AUDIT_ANCHOR, encode_record(&forged).unwrap()).await;
    let r = check(&e).await;
    assert!(!r.ok);
    assert_eq!(r.broken, Some(all[2].1.id));
}
