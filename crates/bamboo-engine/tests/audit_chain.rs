// SPDX-License-Identifier: Elastic-2.0
//! The audit trail's hash chain, security events taken in from the audit
//! inbox, retention, and reading the trail oldest first (exports).

use bamboo_core::config::BambooConfig;
use bamboo_core::error::BambooError;
use bamboo_core::keys::{Key, P_AUDIT_TIME};
use bamboo_core::model::{decode_audit, encode_audit, AuditEvent, AuditRecord, Micros, Value};
use bamboo_core::{ObjectId, ScopeSet};
use bamboo_engine::audit::chain_hash;
use bamboo_engine::kv::KvRead;
use bamboo_engine::writer::{PartitionWriter, WriterIdentity};
use bamboo_engine::{Engine, QueryRequest};
use bamboo_storage::audit_inbox::{AuditInbox, AUDIT_INBOX_DIR};
use bytes::Bytes;
use futures::TryStreamExt;
use serde_json::Value as J;
use slatedb::object_store::memory::InMemory;
use slatedb::object_store::path::Path;
use slatedb::object_store::{ObjectStore, ObjectStoreExt, PutPayload};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

const DAY: Micros = 86_400_000_000;

async fn open(store: Arc<dyn ObjectStore>) -> Engine {
    let cfg = BambooConfig::in_memory();
    Engine::open_writers(
        store,
        &cfg,
        None,
        WriterIdentity {
            holder: "w".into(),
            endpoint: String::new(),
            lease_wait: Duration::from_secs(10),
        },
        &cfg.engine.partitions,
    )
    .await
    .unwrap()
}

fn writer(e: &Engine) -> Arc<PartitionWriter> {
    let p = e.partitions()[0].clone();
    e.handle(&p).unwrap().writer.clone().unwrap()
}

fn admin() -> ScopeSet {
    ScopeSet::admin("root")
}

async fn write(e: &Engine, who: &str, text: &str) {
    e.execute(
        &ScopeSet::new(who),
        QueryRequest {
            query: "CREATE (:Fact {text: $t})".into(),
            params: [("t".to_string(), Value::String(text.into()))]
                .into_iter()
                .collect(),
            ..QueryRequest::default()
        },
    )
    .await
    .unwrap();
}

/// Every `AU/t/` entry with its key, oldest first.
async fn trail(e: &Engine) -> Vec<(Bytes, AuditRecord)> {
    let db = writer(e).db();
    let kv: &dyn KvRead = db.as_ref();
    let mut v: Vec<(Bytes, AuditRecord)> = kv
        .scan_prefix(P_AUDIT_TIME, usize::MAX)
        .await
        .unwrap()
        .into_iter()
        .map(|(k, v)| (k, decode_audit(&v).unwrap()))
        .collect();
    v.sort_by_key(|(_, r)| (r.seq, r.id));
    v
}

async fn inbox_objects(store: &Arc<dyn ObjectStore>) -> Vec<(Path, Bytes)> {
    let metas: Vec<_> = store
        .list(Some(&Path::from(AUDIT_INBOX_DIR)))
        .try_collect()
        .await
        .unwrap();
    let mut out = Vec::new();
    for m in metas {
        let b = store.get(&m.location).await.unwrap().bytes().await.unwrap();
        out.push((m.location, b));
    }
    out
}

async fn audit_rows(
    e: &Engine,
    who: &ScopeSet,
    o: &[(&str, Value)],
) -> Result<Vec<J>, BambooError> {
    let o: BTreeMap<String, Value> = o.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
    let r = e
        .execute(
            who,
            QueryRequest {
                query: "CALL memory.audit($o)".into(),
                params: [("o".to_string(), Value::Map(o))].into_iter().collect(),
                ..QueryRequest::default()
            },
        )
        .await?;
    Ok(r.rows
        .into_iter()
        .map(|row| J::Object(r.columns.iter().cloned().zip(row).collect()))
        .collect())
}

async fn verify(e: &Engine) -> J {
    let r = e
        .execute(
            &admin(),
            QueryRequest {
                query: "CALL memory.auditVerify()".into(),
                ..QueryRequest::default()
            },
        )
        .await
        .unwrap();
    J::Object(r.columns.iter().cloned().zip(r.rows[0].clone()).collect())
}

/// Security events dropped in the inbox are folded into the trail once,
/// even when the inbox objects survive the commit (a crash before they
/// were deleted); unreadable objects become `inbox_unreadable` entries.
#[tokio::test]
async fn inbox_events_are_folded_exactly_once() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let e = open(store.clone()).await;
    let inbox = AuditInbox::new(store.clone());
    for (who, action) in [
        ("ana", "sign_in"),
        ("ana", "sign_out"),
        ("bo", "sign_in_failed"),
    ] {
        inbox
            .record(&AuditEvent::new(who, action).subject(who).detail("console"))
            .await
            .unwrap();
    }
    let before = trail(&e).await.len();
    let saved = inbox_objects(&store).await;
    assert_eq!(saved.len(), 3);
    assert_eq!(e.fold_audit_inbox(&inbox, 256).await.unwrap(), 3);
    assert!(inbox_objects(&store).await.is_empty());
    let after = trail(&e).await;
    assert_eq!(after.len(), before + 3);
    // As if the writer crashed after its commit but before deleting.
    for (p, b) in &saved {
        store.put(p, PutPayload::from(b.clone())).await.unwrap();
    }
    assert_eq!(e.fold_audit_inbox(&inbox, 256).await.unwrap(), 0);
    assert!(inbox_objects(&store).await.is_empty());
    assert_eq!(trail(&e).await.len(), after.len());

    let events: Vec<&AuditRecord> = after[before..].iter().map(|(_, r)| r).collect();
    let actions: Vec<&str> = events.iter().map(|r| r.action.as_str()).collect();
    assert_eq!(actions, ["sign_in", "sign_out", "sign_in_failed"]);
    assert!(events.iter().all(|r| !r.maintenance && r.hash.is_some()));
    assert_eq!(events[2].subject.as_deref(), Some("bo"));
    // A person sees their own security events.
    let mine = audit_rows(&e, &ScopeSet::new("ana"), &[]).await.unwrap();
    assert_eq!(mine.len(), 2);

    // An object that is not an event is recorded, not lost or retried.
    let bad = ObjectId::new();
    store
        .put(
            &Path::from(format!("{AUDIT_INBOX_DIR}/{bad}.json")),
            PutPayload::from("{not json"),
        )
        .await
        .unwrap();
    assert_eq!(e.fold_audit_inbox(&inbox, 256).await.unwrap(), 1);
    let (_, last) = trail(&e).await.pop().unwrap();
    assert_eq!(
        (last.id, last.actor.as_str(), last.action.as_str()),
        (bad, "system", "inbox_unreadable")
    );
    assert!(last.maintenance);
    assert!(last.detail.unwrap().contains(&bad.as_string()));
    assert_eq!(verify(&e).await["ok"], J::Bool(true));
    e.close().await.unwrap();
}

/// Builds a trail of single-entry commits and returns it oldest first.
async fn chained_trail(e: &Engine) -> Vec<(Bytes, AuditRecord)> {
    for i in 0..6 {
        write(
            e,
            if i % 2 == 0 { "ana" } else { "bo" },
            &format!("fact {i}"),
        )
        .await;
    }
    let t = trail(e).await;
    assert!(t.len() >= 6);
    t
}

#[tokio::test]
async fn an_untouched_trail_verifies() {
    let e = open(Arc::new(InMemory::new())).await;
    assert_eq!(verify(&e).await["ok"], J::Bool(true));
    let t = chained_trail(&e).await;
    let v = verify(&e).await;
    assert_eq!(v["ok"], J::Bool(true), "{v}");
    assert_eq!(v["entries"], J::from(t.len()));
    assert_eq!(v["verified"], J::from(t.len()));
    assert_eq!(v["unchained"], J::from(0));
    assert_eq!(v["starts_after_removed"], J::Bool(false));
    assert_eq!(
        v["head"],
        J::from(t.last().unwrap().1.hash.clone().unwrap())
    );
    assert_eq!(v["partition"], J::from(e.partitions()[0].clone()));
    // Each entry points back to the one before it.
    for w in t.windows(2) {
        assert_eq!(w[1].1.prev_hash, w[0].1.hash);
    }
    // Auditors may verify; members may not.
    let auditor = ScopeSet {
        auditor: true,
        ..ScopeSet::new("eve")
    };
    for (who, ok) in [(auditor, true), (ScopeSet::new("ana"), false)] {
        let r = e
            .execute(
                &who,
                QueryRequest {
                    query: "CALL memory.auditVerify() YIELD ok RETURN ok".into(),
                    ..QueryRequest::default()
                },
            )
            .await;
        assert_eq!(r.is_ok(), ok, "{r:?}");
    }
    e.close().await.unwrap();
}

async fn tampered(
    change: impl FnOnce(&[(Bytes, AuditRecord)]) -> Vec<(Bytes, Option<Vec<u8>>)>,
) -> J {
    let e = open(Arc::new(InMemory::new())).await;
    let t = chained_trail(&e).await;
    let db = writer(&e).db();
    for (k, v) in change(&t) {
        match v {
            Some(v) => db.put(k.to_vec(), v).await.unwrap(),
            None => db.delete(k.to_vec()).await.unwrap(),
        };
    }
    let v = verify(&e).await;
    e.close().await.unwrap();
    v
}

#[tokio::test]
async fn a_changed_entry_is_detected() {
    let mut target = None;
    let v = tampered(|t| {
        let (k, r) = &t[t.len() - 3];
        let mut r = r.clone();
        r.actor = "mallory".into();
        target = Some(r.id);
        vec![(k.clone(), Some(encode_audit(&r).unwrap()))]
    })
    .await;
    assert_eq!(v["ok"], J::Bool(false), "{v}");
    assert_eq!(v["broken_id"], J::from(target.unwrap().as_string()));
    assert!(v["reason"].as_str().unwrap().contains("changed"), "{v}");
}

#[tokio::test]
async fn a_removed_entry_is_detected() {
    let v = tampered(|t| vec![(t[t.len() - 3].0.clone(), None)]).await;
    assert_eq!(v["ok"], J::Bool(false), "{v}");
    assert!(v["reason"].as_str().unwrap().contains("missing"), "{v}");
}

#[tokio::test]
async fn an_inserted_entry_is_detected() {
    let v = tampered(|t| {
        // A well-formed entry in an existing commit, pointing back to the
        // entry before it: it is still not on the chain.
        let (_, r) = &t[t.len() - 3];
        let prev = t[t.len() - 4].1.hash.clone();
        let mut x = r.clone();
        x.id = ObjectId::new();
        x.actor = "mallory".into();
        x.prev_hash = prev;
        x.hash = None;
        x.hash = Some(chain_hash(&x).unwrap());
        let k = Key::Audit {
            seq: x.seq,
            id: x.id,
        }
        .encode()
        .unwrap();
        vec![(Bytes::from(k), Some(encode_audit(&x).unwrap()))]
    })
    .await;
    assert_eq!(v["ok"], J::Bool(false), "{v}");
    assert!(
        v["reason"].as_str().unwrap().contains("not on the chain"),
        "{v}"
    );
}

#[tokio::test]
async fn an_entry_replaced_with_an_unchained_one_is_detected() {
    let v = tampered(|t| {
        let (k, r) = &t[t.len() - 3];
        let mut r = r.clone();
        r.prev_hash = None;
        r.hash = None;
        vec![(k.clone(), Some(encode_audit(&r).unwrap()))]
    })
    .await;
    assert_eq!(v["ok"], J::Bool(false), "{v}");
    assert!(v["reason"].as_str().unwrap().contains("unchained"), "{v}");
}

/// The layout of entries written before the chain.
#[derive(serde::Serialize)]
struct OldEntry {
    id: ObjectId,
    seq: u64,
    at: Micros,
    actor: String,
    action: String,
    maintenance: bool,
    statement_sha256: Option<String>,
    idempotency_key: Option<String>,
    created: Vec<ObjectId>,
    updated: Vec<ObjectId>,
    deleted: Vec<ObjectId>,
    ids_omitted: u64,
    nodes_created: u64,
    nodes_deleted: u64,
    relationships_created: u64,
    relationships_deleted: u64,
    properties_set: u64,
}

/// A trail written before chaining, continued by a chained one, verifies:
/// the old entries are counted as unchained.
#[tokio::test]
async fn old_unchained_entries_and_new_chained_ones_verify() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let e = open(store.clone()).await;
    let db = writer(&e).db();
    let kv: &dyn KvRead = db.as_ref();
    // Start from a store holding only old-layout entries.
    for (k, _) in kv.scan_prefix(P_AUDIT_TIME, usize::MAX).await.unwrap() {
        db.delete(k.to_vec()).await.unwrap();
    }
    for seq in 1..=3u64 {
        let id = ObjectId::new();
        let old = OldEntry {
            id,
            seq,
            at: bamboo_core::model::now_micros(),
            actor: "ana".into(),
            action: "statement".into(),
            maintenance: false,
            statement_sha256: None,
            idempotency_key: None,
            created: vec![],
            updated: vec![],
            deleted: vec![],
            ids_omitted: 0,
            nodes_created: 1,
            nodes_deleted: 0,
            relationships_created: 0,
            relationships_deleted: 0,
            properties_set: 1,
        };
        db.put(
            Key::Audit { seq, id }.encode().unwrap(),
            bincode::serialize(&old).unwrap(),
        )
        .await
        .unwrap();
    }
    drop(db);
    e.close().await.unwrap();
    let e = open(store).await;
    let v = verify(&e).await;
    assert_eq!(
        (v["ok"].clone(), v["unchained"].clone()),
        (J::Bool(true), J::from(3))
    );
    assert_eq!(v["head"], J::Null);
    write(&e, "ana", "after the upgrade").await;
    write(&e, "bo", "and another").await;
    let v = verify(&e).await;
    assert_eq!(v["ok"], J::Bool(true), "{v}");
    assert_eq!(v["unchained"], J::from(3));
    assert_eq!(v["verified"], J::from(2));
    assert_eq!(v["starts_after_removed"], J::Bool(false));
    let t = trail(&e).await;
    assert_eq!(
        t[3].1.prev_hash, None,
        "the first chained entry starts the chain"
    );
    // Old entries still read through memory.audit.
    let rows = audit_rows(&e, &admin(), &[("limit", Value::Int(10))])
        .await
        .unwrap();
    assert_eq!(rows.len(), 5);
    assert_eq!(rows[4]["hash"], J::Null);
    e.close().await.unwrap();
}

/// Retention deletes whole commits older than the cut-off, oldest first,
/// keeps the rest, records what it removed, and the remaining trail still
/// verifies.
#[tokio::test]
async fn retention_keeps_recent_entries_and_the_chain_verifies() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let e = open(store.clone()).await;
    let inbox = AuditInbox::new(store);
    // Old: three commits of two security events each.
    for _ in 0..3 {
        for _ in 0..2 {
            inbox
                .record(&AuditEvent::new("ana", "sign_in"))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        assert_eq!(e.fold_audit_inbox(&inbox, 256).await.unwrap(), 2);
    }
    tokio::time::sleep(Duration::from_millis(5)).await;
    let mid = bamboo_core::model::now_micros();
    tokio::time::sleep(Duration::from_millis(5)).await;
    for i in 0..3 {
        write(&e, "bo", &format!("recent {i}")).await;
    }
    let before = trail(&e).await;
    let old: Vec<&AuditRecord> = before
        .iter()
        .map(|(_, r)| r)
        .filter(|r| r.at < mid)
        .collect();
    assert!(old.len() >= 6);
    // A run stopped after two entries removes the two oldest: no gap.
    let db = writer(&e).db();
    let w = writer(&e);
    let first_two: Vec<Vec<u8>> =
        bamboo_engine::audit::expired(db.as_ref(), w.last_seq().await, mid, 2)
            .await
            .unwrap()
            .into_iter()
            .filter(|k| k.starts_with(P_AUDIT_TIME))
            .collect();
    let oldest: Vec<Vec<u8>> = before[..2].iter().map(|(k, _)| k.to_vec()).collect();
    assert_eq!(first_two, oldest);
    // As if now were a year after `mid`: everything before it goes.
    let now = mid + 365 * DAY;
    let n = e.apply_audit_retention(now).await.unwrap();
    assert_eq!(n, old.len() as u64);
    let after = trail(&e).await;
    assert!(after.iter().all(|(_, r)| r.at >= mid));
    assert_eq!(after.len(), before.len() - old.len() + 1);
    let ret = &after.last().unwrap().1;
    assert_eq!(
        (ret.actor.as_str(), ret.action.as_str()),
        ("system", "audit_retention")
    );
    assert!(ret
        .detail
        .as_deref()
        .unwrap()
        .starts_with(&format!("removed {n} entries")));
    // Their actor index keys are gone too: ana's own view is empty.
    assert!(audit_rows(&e, &ScopeSet::new("ana"), &[])
        .await
        .unwrap()
        .is_empty());
    let v = verify(&e).await;
    assert_eq!(v["ok"], J::Bool(true), "{v}");
    assert_eq!(v["starts_after_removed"], J::Bool(true));
    // Nothing more is old enough; 0 days keeps everything.
    assert_eq!(e.apply_audit_retention(now).await.unwrap(), 0);
    let mut keep = Engine::new(BambooConfig::in_memory().engine);
    keep.set_audit(bamboo_core::config::AuditConfig {
        retention_days: 0,
        ..Default::default()
    });
    assert_eq!(
        keep.apply_audit_retention(now + 1000 * DAY).await.unwrap(),
        0
    );
    e.close().await.unwrap();
}

/// An event is dated when it is committed, whatever the recorder's clock
/// said: a time far off is kept in the detail, and never in the future.
#[tokio::test]
async fn events_are_dated_by_the_commit() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let e = open(store.clone()).await;
    let inbox = AuditInbox::new(store);
    let now = bamboo_core::model::now_micros();
    for (at, detail) in [
        (now - 400 * DAY, Some("console")),
        (now + 30 * DAY, None),
        (now, Some("on time")),
        (i64::MIN, Some("extreme")),
    ] {
        let mut ev = AuditEvent::new("ana", "sign_in");
        ev.detail = detail.map(str::to_string);
        ev.at = at;
        inbox.record(&ev).await.unwrap();
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    e.fold_audit_inbox(&inbox, 256).await.unwrap();
    let t = trail(&e).await;
    let ev: Vec<&AuditRecord> = t
        .iter()
        .map(|(_, r)| r)
        .filter(|r| r.action == "sign_in")
        .collect();
    assert_eq!(ev.len(), 4);
    assert!(ev.iter().all(|r| r.at >= now && r.at == ev[0].at));
    let d: Vec<&str> = ev.iter().map(|r| r.detail.as_deref().unwrap()).collect();
    assert!(d[0].starts_with("console (reported at "), "{}", d[0]);
    // From the future: clamped to the commit time.
    assert_eq!(
        d[1],
        format!(
            "reported at {}",
            bamboo_core::model::format_micros(ev[1].at)
        )
    );
    assert_eq!(d[2], "on time");
    assert!(d[3].starts_with("extreme (reported at "), "{}", d[3]);
    // Clients cannot use the inbox's idempotency marks.
    let r = e
        .execute(
            &ScopeSet::new("ana"),
            QueryRequest {
                query: "CREATE (:Fact {text: 'x'})".into(),
                idempotency_key: Some(format!("audit-inbox:{}", ev[0].id)),
                ..QueryRequest::default()
            },
        )
        .await;
    assert!(
        matches!(r, Err(BambooError::InvalidIdempotencyKey(_))),
        "{r:?}"
    );
    e.close().await.unwrap();
}

fn seqs(rows: &[J]) -> Vec<u64> {
    rows.iter().map(|r| r["seq"].as_u64().unwrap()).collect()
}

/// `after_seq` reads the trail oldest first, continuing after a commit,
/// across windows and gaps, with the same filters; only administrators
/// and auditors may.
#[tokio::test]
async fn the_trail_reads_oldest_first_for_exports() {
    let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
    let e = open(store.clone()).await;
    let inbox = AuditInbox::new(store);
    // More than one 256-commit window.
    for i in 0..300 {
        inbox
            .record(&AuditEvent::new(
                if i % 3 == 0 { "ana" } else { "bo" },
                "sign_in",
            ))
            .await
            .unwrap();
        e.fold_audit_inbox(&inbox, 256).await.unwrap();
    }
    write(&e, "ana", "a statement").await;
    let all = trail(&e).await;
    let rows = audit_rows(
        &e,
        &admin(),
        &[("after_seq", Value::Int(0)), ("limit", Value::Int(10_000))],
    )
    .await
    .unwrap();
    assert_eq!(rows.len(), all.len());
    let ids: Vec<String> = rows
        .iter()
        .map(|r| r["id"].as_str().unwrap().to_string())
        .collect();
    let want: Vec<String> = all.iter().map(|(_, r)| r.id.as_string()).collect();
    assert_eq!(ids, want, "oldest first, in commit order");
    // Pages continue after the last commit received.
    let mut got = Vec::new();
    let mut after = 0i64;
    loop {
        let page = audit_rows(
            &e,
            &admin(),
            &[("after_seq", Value::Int(after)), ("limit", Value::Int(70))],
        )
        .await
        .unwrap();
        if page.is_empty() {
            break;
        }
        after = i64::try_from(*seqs(&page).last().unwrap()).unwrap();
        got.extend(page);
    }
    assert_eq!(seqs(&got), seqs(&rows));
    // Filters.
    let s = |v: &str| Value::String(v.into());
    let ana = audit_rows(
        &e,
        &admin(),
        &[
            ("after_seq", Value::Int(0)),
            ("actor", s("ana")),
            ("limit", Value::Int(10_000)),
        ],
    )
    .await
    .unwrap();
    assert_eq!(ana.len(), 101);
    assert!(ana.iter().all(|r| r["actor"] == "ana"));
    let stmts = audit_rows(
        &e,
        &admin(),
        &[("after_seq", Value::Int(0)), ("action", s("statement"))],
    )
    .await
    .unwrap();
    assert_eq!(stmts.len(), 1);
    let mid = &rows[150];
    let since = audit_rows(
        &e,
        &admin(),
        &[
            ("after_seq", Value::Int(0)),
            ("since", mid["at"].clone().as_str().map(s).unwrap()),
            ("limit", Value::Int(10_000)),
        ],
    )
    .await
    .unwrap();
    let mid_at = mid["at"].as_str().unwrap();
    assert!(since.iter().all(|r| r["at"].as_str().unwrap() >= mid_at));
    assert!(since.len() >= rows.len() - 150 && since.len() < rows.len());
    let until = audit_rows(
        &e,
        &admin(),
        &[
            ("after_seq", Value::Int(0)),
            ("until", s(mid_at)),
            ("limit", Value::Int(10_000)),
        ],
    )
    .await
    .unwrap();
    assert!(until.iter().all(|r| r["at"].as_str().unwrap() < mid_at));
    assert_eq!(since.len() + until.len(), rows.len());
    // Past the end, nothing.
    let last = i64::try_from(all.last().unwrap().1.seq).unwrap();
    assert!(audit_rows(&e, &admin(), &[("after_seq", Value::Int(last))])
        .await
        .unwrap()
        .is_empty());
    // Roles.
    let auditor = ScopeSet {
        auditor: true,
        ..ScopeSet::new("eve")
    };
    assert_eq!(
        audit_rows(
            &e,
            &auditor,
            &[("after_seq", Value::Int(0)), ("limit", Value::Int(5))]
        )
        .await
        .unwrap()
        .len(),
        5
    );
    assert!(matches!(
        audit_rows(&e, &ScopeSet::new("ana"), &[("after_seq", Value::Int(0))]).await,
        Err(BambooError::Forbidden(_))
    ));
    assert!(audit_rows(&e, &admin(), &[("after_seq", Value::Int(-1))])
        .await
        .is_err());
    // After retention removed the oldest commits, reading skips the gap.
    let cut = all[100].1.seq;
    let db = writer(&e).db();
    for (k, _) in all.iter().filter(|(_, r)| r.seq <= cut) {
        db.delete(k.to_vec()).await.unwrap();
    }
    let rest = audit_rows(
        &e,
        &admin(),
        &[("after_seq", Value::Int(0)), ("limit", Value::Int(10_000))],
    )
    .await
    .unwrap();
    let kept: Vec<u64> = seqs(&rows).into_iter().filter(|s| *s > cut).collect();
    assert_eq!(seqs(&rest), kept);
    e.close().await.unwrap();
}
