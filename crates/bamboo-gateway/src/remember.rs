// SPDX-License-Identifier: Elastic-2.0
//! Text-only writes: `POST /v1/remember` and gRPC `Remember`.
//!
//! The caller sends a sentence and, optionally, what it is about, where it
//! came from and which older memory it replaces. The gateway embeds the text
//! (when `[embedding]` is set) and writes, in one statement:
//!
//! ```text
//! (:Fact {text, embedding, visibility, confidence, valid_from})
//!   -[:ABOUT]->(:Entity {name})        one per `about` entry (merged by name)
//!   -[:FROM]->(:Episode {source_uri})  when `source` is given (merged)
//! (new)-[:SUPERSEDES]->(old)           when `supersedes` is given
//! ```

use crate::service::{Caller, CypherCall, QueryService};
use bamboo_core::error::{BambooError, Result};
use bamboo_core::model::{parse_rfc3339, TemporalFilter, Value, Visibility};
use bamboo_engine::embed::{embed_pieces, Embedder};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Most `about` entities per memory.
pub const MAX_ABOUT: usize = 16;
/// Longest memory text, in bytes.
pub const MAX_TEXT_BYTES: usize = 32 * 1024;

/// A text-only write.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RememberCall {
    pub text: String,
    /// Entity names the memory is about (e.g. `checkout-api`, `Alex`).
    pub about: Vec<String>,
    /// Where it came from (e.g. `jira://OPS-482`).
    pub source: Option<String>,
    /// `private`, `team:<id>` or `company`. Unset: the server's default
    /// (`private`, or `company` in organisation mode).
    pub visibility: Option<String>,
    /// 0..=1 (default 1).
    pub confidence: Option<f64>,
    /// RFC 3339; when the fact became true (default now).
    pub valid_from: Option<String>,
    /// Id of a memory this one replaces (`memory.invalidate`).
    pub supersedes: Option<String>,
    pub partition: Option<String>,
    pub idempotency_key: Option<String>,
    /// Id of the suggested memory this write approves (`memory.approve`):
    /// the fact is created private, and the suggestion is removed in the
    /// same atomic write.
    pub suggestion: Option<String>,
}

/// What was written.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Remembered {
    pub id: String,
    pub partition: String,
    pub seq: u64,
    /// A retry with the same idempotency key: nothing new was written.
    pub deduplicated: bool,
    /// Whether a vector was stored (false when embeddings are off or failed).
    pub embedded: bool,
}

fn invalid(msg: impl Into<String>) -> BambooError {
    BambooError::InvalidArgument(msg.into())
}

/// Build the statement and its parameters (no I/O; `embedding` already
/// computed: one vector per piece of the text).
pub fn statement(
    call: &RememberCall,
    embedding: Option<Vec<Vec<f32>>>,
) -> Result<(String, BTreeMap<String, Value>)> {
    let text = call.text.trim();
    if text.is_empty() {
        return Err(invalid("memory text must not be empty"));
    }
    if text.len() > MAX_TEXT_BYTES {
        return Err(invalid(format!(
            "memory text is {} bytes; the limit is {MAX_TEXT_BYTES}",
            text.len()
        )));
    }
    if call.about.len() > MAX_ABOUT {
        return Err(invalid(format!("at most {MAX_ABOUT} `about` entries")));
    }
    let mut p = BTreeMap::new();
    let mut clauses = Vec::new();
    let mut rels = Vec::new();
    let vis = call
        .visibility
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty());
    if let Some(v) = vis {
        Visibility::parse(v)?;
        p.insert("vis".to_string(), Value::String(v.to_string()));
    }
    let on_create = |var: &str| match vis {
        Some(_) => format!(" ON CREATE SET {var}.visibility = $vis"),
        None => String::new(),
    };
    let mut seen = Vec::new();
    for name in &call.about {
        let name = name.trim();
        if name.is_empty() {
            return Err(invalid("`about` entries must not be empty"));
        }
        if seen.contains(&name) {
            continue;
        }
        seen.push(name);
        let var = format!("a{}", seen.len() - 1);
        clauses.push(format!(
            "MERGE ({var}:Entity {{name: ${var}}}){}",
            on_create(&var)
        ));
        rels.push(format!("(f)-[:ABOUT]->({var})"));
        p.insert(var, Value::String(name.to_string()));
    }
    if let Some(src) = call
        .source
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        clauses.push(format!(
            "MERGE (s:Episode {{source_uri: $src}}){}",
            on_create("s")
        ));
        rels.push("(f)-[:FROM]->(s)".into());
        p.insert("src".into(), Value::String(src.to_string()));
    }
    let mut props = vec!["text: $text".to_string()];
    p.insert("text".into(), Value::String(text.to_string()));
    if vis.is_some() {
        props.push("visibility: $vis".into());
    }
    if let Some(c) = call.confidence {
        if !(0.0..=1.0).contains(&c) {
            return Err(invalid("confidence must be between 0 and 1"));
        }
        props.push("confidence: $conf".into());
        p.insert("conf".into(), Value::Float(c));
    }
    if let Some(t) = call.valid_from.as_deref().filter(|t| !t.trim().is_empty()) {
        p.insert("vf".into(), Value::Int(parse_rfc3339(t.trim())?));
        props.push("valid_from: $vf".into());
    }
    if let Some(mut pieces) = embedding.filter(|p| !p.is_empty()) {
        let list =
            |v: Vec<f32>| Value::List(v.into_iter().map(|x| Value::Float(f64::from(x))).collect());
        // One piece is stored as a plain vector, several as a list of them.
        let value = if pieces.len() == 1 {
            list(pieces.remove(0))
        } else {
            Value::List(pieces.into_iter().map(list).collect())
        };
        p.insert("emb".into(), value);
        props.push("embedding: $emb".into());
    }
    let mut create = format!("CREATE (f:Fact {{{}}})", props.join(", "));
    for r in rels {
        create.push_str(", ");
        create.push_str(&r);
    }
    clauses.push(create);
    if let Some(old) = call
        .supersedes
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        bamboo_core::ObjectId::parse(old)?;
        p.insert("old".into(), Value::String(old.to_string()));
        // The old fact ends when the new one starts: at its `valid_from` when
        // given, otherwise now (the statement's time).
        clauses.push(if p.contains_key("vf") {
            "WITH f CALL memory.invalidate($old, f, $vf) YIELD edge".into()
        } else {
            "WITH f CALL memory.invalidate($old, f) YIELD edge".into()
        });
    }
    if let Some(sg) = call
        .suggestion
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        bamboo_core::ObjectId::parse(sg)?;
        p.insert("sg".into(), Value::String(sg.to_string()));
        clauses.push("WITH f CALL memory.approve($sg, f) YIELD suggestion".into());
    }
    clauses.push("RETURN id(f) AS id".into());
    Ok((clauses.join(" "), p))
}

/// Embed (if configured) and write one memory for `caller`.
pub async fn remember(
    svc: &dyn QueryService,
    caller: &Caller,
    embedder: Option<&dyn Embedder>,
    call: RememberCall,
) -> Result<Remembered> {
    // Validate before spending an embedding call.
    statement(&call, None)?;
    let embedding = match embedder {
        Some(e) => match embed_pieces(e, &[call.text.trim().to_string()]).await {
            Ok(mut v) => v.pop(),
            Err(err) => {
                // Keep the memory: keyword and graph recall still find it.
                tracing::warn!("storing memory without a vector: {err}");
                None
            }
        },
        None => None,
    };
    let embedded = embedding.is_some();
    let (query, params) = statement(&call, embedding)?;
    let resp = svc
        .execute(
            caller,
            CypherCall {
                query,
                params,
                partitions: call.partition.into_iter().collect(),
                idempotency_key: call.idempotency_key,
                temporal: TemporalFilter::All,
                min_seq: 0,
                server_vectors: embedded,
            },
        )
        .await?;
    let id = resp
        .rows
        .first()
        .and_then(|r| r.first())
        .and_then(|v| v.as_str())
        .ok_or_else(|| BambooError::Internal("remember returned no id".into()))?
        .to_string();
    let (partition, seq) = resp
        .partitions
        .first()
        .map(|p| (p.partition.clone(), p.seq))
        .unwrap_or_default();
    Ok(Remembered {
        id,
        partition,
        seq,
        deduplicated: resp.deduplicated,
        embedded,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(text: &str) -> RememberCall {
        RememberCall {
            text: text.into(),
            ..RememberCall::default()
        }
    }

    #[test]
    fn builds_one_statement() {
        let (q, p) = statement(&call("  plain  "), None).unwrap();
        assert_eq!(q, "CREATE (f:Fact {text: $text}) RETURN id(f) AS id");
        assert_eq!(p["text"], Value::String("plain".into()));

        let full = RememberCall {
            text: "Alex raised the timeout".into(),
            about: vec!["checkout-api".into(), "Alex".into(), "checkout-api".into()],
            source: Some("jira://OPS-482".into()),
            visibility: Some("team:ops".into()),
            confidence: Some(0.9),
            valid_from: Some("2026-11-19T14:30:00Z".into()),
            supersedes: Some("01a22151-612d-772d-be29-759a24a63df5".into()),
            ..RememberCall::default()
        };
        let (q, p) = statement(&full, Some(vec![vec![0.5, 0.5]])).unwrap();
        assert_eq!(
            q,
            "MERGE (a0:Entity {name: $a0}) ON CREATE SET a0.visibility = $vis \
             MERGE (a1:Entity {name: $a1}) ON CREATE SET a1.visibility = $vis \
             MERGE (s:Episode {source_uri: $src}) ON CREATE SET s.visibility = $vis \
             CREATE (f:Fact {text: $text, visibility: $vis, confidence: $conf, valid_from: $vf, embedding: $emb}), \
             (f)-[:ABOUT]->(a0), (f)-[:ABOUT]->(a1), (f)-[:FROM]->(s) \
             WITH f CALL memory.invalidate($old, f, $vf) YIELD edge RETURN id(f) AS id"
        );
        assert_eq!(p.len(), 9);
        bamboo_cypher::parse(&q).unwrap();

        // Without valid_from, the old fact ends now.
        let now = RememberCall {
            text: "t".into(),
            supersedes: Some("01a22151-612d-772d-be29-759a24a63df5".into()),
            ..RememberCall::default()
        };
        let (q, _) = statement(&now, None).unwrap();
        assert_eq!(
            q,
            "CREATE (f:Fact {text: $text}) WITH f CALL memory.invalidate($old, f) YIELD edge RETURN id(f) AS id"
        );
        bamboo_cypher::parse(&q).unwrap();

        // A long memory's pieces go in as a list of vectors.
        let (_, p) = statement(&call("t"), Some(vec![vec![1.0], vec![0.0]])).unwrap();
        assert!(
            matches!(&p["emb"], Value::List(l) if l.len() == 2 && matches!(l[0], Value::List(_))),
            "{:?}",
            p["emb"]
        );
        let (_, p) = statement(&call("t"), Some(Vec::new())).unwrap();
        assert!(!p.contains_key("emb"));
    }

    #[test]
    fn rejects_bad_input() {
        for (c, want) in [
            (call(" "), "empty"),
            (call(&"x".repeat(MAX_TEXT_BYTES + 1)), "limit"),
            (
                RememberCall {
                    about: vec!["".into()],
                    ..call("t")
                },
                "about",
            ),
            (
                RememberCall {
                    about: (0..=MAX_ABOUT).map(|i| i.to_string()).collect(),
                    ..call("t")
                },
                "at most",
            ),
            (
                RememberCall {
                    confidence: Some(1.5),
                    ..call("t")
                },
                "confidence",
            ),
            (
                RememberCall {
                    visibility: Some("public".into()),
                    ..call("t")
                },
                "visibility",
            ),
            (
                RememberCall {
                    valid_from: Some("yesterday".into()),
                    ..call("t")
                },
                "RFC 3339",
            ),
            (
                RememberCall {
                    supersedes: Some("nope".into()),
                    ..call("t")
                },
                "",
            ),
        ] {
            let e = statement(&c, None).unwrap_err().to_string();
            assert!(e.contains(want), "{want}: {e}");
        }
    }
}
