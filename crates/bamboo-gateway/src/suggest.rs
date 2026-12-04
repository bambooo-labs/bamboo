// SPDX-License-Identifier: Elastic-2.0
//! Suggested memories over HTTP and MCP: an AI proposes facts, a person
//! approves them. See `bamboo_engine::suggest` for the rules, which the
//! engine enforces.
//!
//! * suggest: `CALL memory.suggest(text, {about, source})` per suggestion
//! * list: `CALL memory.suggestions()`
//! * approve: the [`crate::remember`] statement for the suggestion's text,
//!   created private, plus `memory.approve`, in one atomic write
//! * dismiss: `CALL memory.dismiss(id)`

use crate::remember::{remember, RememberCall, Remembered};
use crate::service::{Caller, CypherCall, QueryService};
use bamboo_core::error::{BambooError, Result};
use bamboo_core::model::{TemporalFilter, Value};
use bamboo_engine::embed::Embedder;
use serde::{Deserialize, Serialize};
use serde_json::Value as J;
use std::collections::BTreeMap;

/// Most suggestions in one request.
pub const MAX_SUGGESTIONS_PER_CALL: usize = 10;

/// One suggested fact.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct SuggestItem {
    pub text: String,
    #[serde(default)]
    pub about: Vec<String>,
    #[serde(default)]
    pub source: Option<String>,
}

/// What happened to one suggestion.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SuggestOutcome {
    pub id: Option<String>,
    /// `held`, `duplicate`, `filtered`, `full`, or `invalid` (the item was
    /// refused, for example text over the size limit; `reason` says why).
    pub status: String,
    pub reason: Option<String>,
    pub expires_at: Option<String>,
}

/// A suggestion waiting for approval.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HeldSuggestion {
    pub id: String,
    pub text: String,
    pub about: Vec<String>,
    pub source: Option<String>,
    /// Who it was suggested for: the only person who can approve it.
    pub owner: String,
    pub created_at: String,
    pub expires_at: String,
}

fn call(query: &str, params: BTreeMap<String, Value>) -> CypherCall {
    CypherCall {
        query: query.into(),
        params,
        partitions: Vec::new(),
        idempotency_key: None,
        temporal: TemporalFilter::All,
        min_seq: 0,
        server_vectors: false,
    }
}

fn opt_str(v: Option<&J>) -> Option<String> {
    v.and_then(J::as_str).map(str::to_string)
}

fn req_str(v: Option<&J>, what: &str) -> Result<String> {
    opt_str(v).ok_or_else(|| BambooError::Internal(format!("{what} missing from the result")))
}

/// Hold each item as a suggestion for `caller`.
pub async fn suggest(
    svc: &dyn QueryService,
    caller: &Caller,
    items: Vec<SuggestItem>,
) -> Result<Vec<SuggestOutcome>> {
    if items.is_empty() || items.len() > MAX_SUGGESTIONS_PER_CALL {
        return Err(BambooError::InvalidArgument(format!(
            "send 1 to {MAX_SUGGESTIONS_PER_CALL} suggestions at a time"
        )));
    }
    let mut out = Vec::with_capacity(items.len());
    for it in items {
        let mut opts = BTreeMap::new();
        opts.insert(
            "about".to_string(),
            Value::List(it.about.into_iter().map(Value::String).collect()),
        );
        if let Some(s) = it.source {
            opts.insert("source".to_string(), Value::String(s));
        }
        let mut p = BTreeMap::new();
        p.insert("text".to_string(), Value::String(it.text));
        p.insert("opts".to_string(), Value::Map(opts));
        let r = svc
            .execute(
                caller,
                call(
                    "CALL memory.suggest($text, $opts) YIELD id, status, reason, expires_at \
                     RETURN id, status, reason, expires_at",
                    p,
                ),
            )
            .await;
        // One bad item must not hide what happened to the others: report it
        // and carry on. Other failures (storage, auth) still stop the call.
        let r = match r {
            Err(BambooError::InvalidArgument(reason) | BambooError::Type(reason)) => {
                out.push(SuggestOutcome {
                    id: None,
                    status: "invalid".into(),
                    reason: Some(reason),
                    expires_at: None,
                });
                continue;
            }
            r => r?,
        };
        let row = r
            .rows
            .first()
            .ok_or_else(|| BambooError::Internal("memory.suggest returned no row".into()))?;
        out.push(SuggestOutcome {
            id: opt_str(row.first()),
            status: req_str(row.get(1), "status")?,
            reason: opt_str(row.get(2)),
            expires_at: opt_str(row.get(3)),
        });
    }
    Ok(out)
}

/// Suggestions held for `caller`, or naming them.
pub async fn list(svc: &dyn QueryService, caller: &Caller) -> Result<Vec<HeldSuggestion>> {
    let r = svc
        .execute(
            caller,
            call(
                "CALL memory.suggestions() \
                 YIELD id, text, about, source, owner, created_at, expires_at \
                 RETURN id, text, about, source, owner, created_at, expires_at",
                BTreeMap::new(),
            ),
        )
        .await?;
    r.rows
        .iter()
        .map(|row| {
            Ok(HeldSuggestion {
                id: req_str(row.first(), "id")?,
                text: req_str(row.get(1), "text")?,
                about: row
                    .get(2)
                    .and_then(J::as_array)
                    .map(|a| a.iter().filter_map(J::as_str).map(str::to_string).collect())
                    .unwrap_or_default(),
                source: opt_str(row.get(3)),
                owner: req_str(row.get(4), "owner")?,
                created_at: req_str(row.get(5), "created_at")?,
                expires_at: req_str(row.get(6), "expires_at")?,
            })
        })
        .collect()
}

/// Store suggestion `id` as a private memory of `caller` (embedded like
/// any other memory) and remove the suggestion, in one write.
pub async fn approve(
    svc: &dyn QueryService,
    caller: &Caller,
    embedder: Option<&dyn Embedder>,
    id: &str,
) -> Result<Remembered> {
    let id = id.trim();
    let s = list(svc, caller)
        .await?
        .into_iter()
        .find(|s| s.id == id && s.owner == caller.scope.principal)
        .ok_or_else(|| BambooError::NotFound(format!("suggestion {id}")))?;
    remember(
        svc,
        caller,
        embedder,
        RememberCall {
            text: s.text,
            about: s.about,
            source: s.source,
            visibility: Some("private".into()),
            suggestion: Some(s.id),
            ..RememberCall::default()
        },
    )
    .await
}

/// Delete suggestion `id` if it is held for `caller` or names them.
pub async fn dismiss(svc: &dyn QueryService, caller: &Caller, id: &str) -> Result<bool> {
    let mut p = BTreeMap::new();
    p.insert("id".to_string(), Value::String(id.trim().to_string()));
    let r = svc
        .execute(
            caller,
            call(
                "CALL memory.dismiss($id) YIELD dismissed RETURN dismissed",
                p,
            ),
        )
        .await?;
    Ok(r.rows
        .first()
        .and_then(|row| row.first())
        .and_then(J::as_bool)
        .unwrap_or(false))
}
