// SPDX-License-Identifier: Elastic-2.0
//! The audit inbox: security events waiting to enter the audit trail.
//!
//! Gateways, readers and the CLI do not hold a partition's writer lease, so
//! they cannot write `AU/` entries themselves. They drop each
//! [`AuditEvent`] into `_catalog/audit-inbox/` as one small JSON object
//! (create-only, so nothing is ever overwritten), named
//! `{uuidv7}.json`: names sort in the order the events were recorded.
//!
//! The writer of the home partition (the first configured partition) reads
//! pending objects in name order, commits them as audit entries in one
//! atomic batch, and deletes the objects only after that commit is durable.
//! A crash between the two leaves the objects to be folded again; the
//! writer recognises them by the id in their name and skips the ones it
//! already committed (see `bamboo_engine::audit::fold_inbox`).

use crate::backend::map_os_err;
use bamboo_core::error::{BambooError, Result};
pub use bamboo_core::model::AuditEvent;
use bamboo_core::ObjectId;
use futures::TryStreamExt;
use slatedb::object_store::path::Path;
use slatedb::object_store::{ObjectStore, ObjectStoreExt, PutMode, PutOptions, PutPayload};
use std::sync::Arc;

/// Folder of pending events.
pub const AUDIT_INBOX_DIR: &str = "_catalog/audit-inbox";
/// Largest inbox object read; anything bigger is treated as unreadable.
pub const MAX_INBOX_OBJECT: u64 = 16 * 1024;

/// One pending inbox object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InboxItem {
    /// Object name (`{uuidv7}.json`), used to delete it once folded.
    pub name: String,
    /// The id in the name; the audit entry made from it carries this id.
    pub id: ObjectId,
    /// The event, or `None` when the object could not be read as one
    /// (too large or not valid JSON).
    pub event: Option<AuditEvent>,
}

/// Reads and writes `_catalog/audit-inbox/`.
#[derive(Clone, Debug)]
pub struct AuditInbox {
    store: Arc<dyn ObjectStore>,
}

fn path(name: &str) -> Path {
    Path::from(format!("{AUDIT_INBOX_DIR}/{name}"))
}

impl AuditInbox {
    pub fn new(store: Arc<dyn ObjectStore>) -> Self {
        AuditInbox { store }
    }

    /// Put `event` in the inbox (fields cut to their maximum lengths).
    pub async fn record(&self, event: &AuditEvent) -> Result<()> {
        let body = serde_json::to_vec(&event.clone().clipped())?;
        let name = format!("{}.json", ObjectId::new());
        self.store
            .put_opts(
                &path(&name),
                PutPayload::from(body),
                PutOptions::from(PutMode::Create),
            )
            .await
            .map_err(map_os_err)?;
        Ok(())
    }

    /// [`record`](Self::record), logging a warning instead of failing: for
    /// callers whose own work must not fail because the event could not be
    /// stored.
    pub async fn record_or_warn(&self, event: &AuditEvent) {
        if let Err(e) = self.record(event).await {
            tracing::warn!(
                action = %event.action,
                "could not add an event to the audit inbox: {e}"
            );
        }
    }

    /// Up to `limit` pending objects, oldest first. Objects whose name is
    /// not `{uuidv7}.json` are ignored.
    pub async fn pending(&self, limit: usize) -> Result<Vec<InboxItem>> {
        let metas: Vec<_> = self
            .store
            .list(Some(&Path::from(AUDIT_INBOX_DIR)))
            .try_collect()
            .await
            .map_err(map_os_err)?;
        let mut found: Vec<(String, ObjectId, u64)> = metas
            .into_iter()
            .filter_map(|m| {
                let name = m.location.filename()?.to_string();
                let id = ObjectId::parse(name.strip_suffix(".json")?).ok()?;
                Some((name, id, m.size))
            })
            .collect();
        found.sort();
        found.truncate(limit);
        let mut out = Vec::with_capacity(found.len());
        for (name, id, size) in found {
            let event = if size > MAX_INBOX_OBJECT {
                None
            } else {
                match self.store.get(&path(&name)).await {
                    Ok(r) => {
                        let bytes = r.bytes().await.map_err(map_os_err)?;
                        serde_json::from_slice::<AuditEvent>(&bytes)
                            .ok()
                            .map(AuditEvent::clipped)
                    }
                    // Folded and removed by a writer that has since lost
                    // its lease: nothing left to do.
                    Err(slatedb::object_store::Error::NotFound { .. }) => continue,
                    Err(e) => return Err(map_os_err(e)),
                }
            };
            out.push(InboxItem { name, id, event });
        }
        Ok(out)
    }

    /// Delete folded objects. Objects already gone are not an error.
    pub async fn remove(&self, names: &[String]) -> Result<()> {
        for name in names {
            if name.contains('/') {
                return Err(BambooError::InvalidArgument(format!(
                    "`{name}` is not an inbox object name"
                )));
            }
            match self.store.delete(&path(name)).await {
                Ok(()) | Err(slatedb::object_store::Error::NotFound { .. }) => {}
                Err(e) => return Err(map_os_err(e)),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use slatedb::object_store::memory::InMemory;

    #[tokio::test]
    async fn record_list_and_remove_in_order() {
        let store: Arc<dyn ObjectStore> = Arc::new(InMemory::new());
        let inbox = AuditInbox::new(store.clone());
        assert!(inbox.pending(10).await.unwrap().is_empty());
        for i in 0..5 {
            inbox
                .record(
                    &AuditEvent::new("ana", "sign_in")
                        .subject("ana")
                        .detail(format!("n{i}")),
                )
                .await
                .unwrap();
            // Distinct milliseconds, so names sort in recording order.
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
        let all = inbox.pending(10).await.unwrap();
        let details: Vec<_> = all
            .iter()
            .map(|i| i.event.as_ref().unwrap().detail.clone().unwrap())
            .collect();
        assert_eq!(details, ["n0", "n1", "n2", "n3", "n4"]);
        assert_eq!(all[0].name, format!("{}.json", all[0].id));
        let first_two = inbox.pending(2).await.unwrap();
        assert_eq!(first_two, all[..2]);
        inbox
            .remove(&[all[0].name.clone(), all[0].name.clone()])
            .await
            .unwrap();
        assert_eq!(inbox.pending(10).await.unwrap(), all[1..]);
        assert!(inbox.remove(&["../x".into()]).await.is_err());

        // Unreadable objects are listed without an event; stray names are ignored.
        let bad = ObjectId::new();
        store
            .put(&path(&format!("{bad}.json")), PutPayload::from("not json"))
            .await
            .unwrap();
        store
            .put(&path("README"), PutPayload::from("ignored"))
            .await
            .unwrap();
        let big = ObjectId::new();
        store
            .put(
                &path(&format!("{big}.json")),
                PutPayload::from(vec![b' '; MAX_INBOX_OBJECT as usize + 1]),
            )
            .await
            .unwrap();
        let now = inbox.pending(10).await.unwrap();
        assert_eq!(now.len(), 6);
        assert!(now.iter().any(|i| i.id == bad && i.event.is_none()));
        assert!(now.iter().any(|i| i.id == big && i.event.is_none()));
    }

    #[tokio::test]
    async fn long_fields_are_clipped() {
        let inbox = AuditInbox::new(Arc::new(InMemory::new()));
        inbox
            .record(&AuditEvent::new("a".repeat(1000), "x").detail("é".repeat(1000)))
            .await
            .unwrap();
        let ev = inbox.pending(1).await.unwrap().remove(0).event.unwrap();
        assert_eq!(ev.actor.len(), bamboo_core::model::AUDIT_EVENT_MAX_NAME);
        assert!(ev.detail.unwrap().len() <= bamboo_core::model::AUDIT_EVENT_MAX_DETAIL);
        inbox.record_or_warn(&AuditEvent::new("a", "b")).await;
        assert_eq!(inbox.pending(10).await.unwrap().len(), 2);
    }
}
