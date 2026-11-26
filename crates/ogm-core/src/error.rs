// SPDX-License-Identifier: Elastic-2.0
//! Unified error type for every `ogm` crate.

use thiserror::Error;

/// Result alias used across the workspace.
pub type Result<T, E = OgmError> = std::result::Result<T, E>;

/// Every failure mode surfaced by `ogm`.
///
/// Variants carry human-readable context; [`OgmError::code`] returns a stable
/// machine-readable code used by the gateway wire protocol.
#[derive(Debug, Error, Clone, PartialEq)]
pub enum OgmError {
    #[error("invalid object id: {0}")]
    InvalidId(String),
    #[error("invalid idempotency key: {0}")]
    InvalidIdempotencyKey(String),
    #[error("invalid key: {0}")]
    InvalidKey(String),
    #[error("codec error: {0}")]
    Codec(String),
    #[error("configuration error: {0}")]
    Config(String),
    #[error("storage error: {0}")]
    Storage(String),
    #[error("conditional write precondition failed: {0}")]
    Precondition(String),
    #[error("lease for partition `{partition}` is held by `{holder}` until {expires_at_ms}")]
    LeaseHeld {
        partition: String,
        holder: String,
        expires_at_ms: i64,
    },
    #[error("writer fenced: {0}")]
    Fenced(String),
    #[error("object identifiers are immutable: {0}")]
    ImmutableIdentifier(String),
    #[error("syntax error at {line}:{column}: {message}")]
    Syntax {
        line: usize,
        column: usize,
        message: String,
    },
    #[error("planning error: {0}")]
    Plan(String),
    #[error("literal policy violation: {0}")]
    LiteralPolicy(String),
    #[error("type error: {0}")]
    Type(String),
    #[error("unauthenticated: {0}")]
    Unauthenticated(String),
    #[error("forbidden: {0}")]
    Forbidden(String),
    #[error("resource limit exceeded: {0}")]
    ResourceLimit(String),
    #[error("query timed out after {0} ms")]
    Timeout(u64),
    #[error("commit outcome unknown (retry with the same idempotency key): {0}")]
    OutcomeUnknown(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("constraint violation: {0}")]
    Constraint(String),
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("unavailable: {0}")]
    Unavailable(String),
    #[error("internal error: {0}")]
    Internal(String),
}

impl OgmError {
    /// Stable, machine-readable error code.
    pub fn code(&self) -> &'static str {
        match self {
            OgmError::InvalidId(_) => "INVALID_ID",
            OgmError::InvalidIdempotencyKey(_) => "INVALID_IDEMPOTENCY_KEY",
            OgmError::InvalidKey(_) => "INVALID_KEY",
            OgmError::Codec(_) => "CODEC",
            OgmError::Config(_) => "CONFIG",
            OgmError::Storage(_) => "STORAGE",
            OgmError::Precondition(_) => "PRECONDITION",
            OgmError::LeaseHeld { .. } => "LEASE_HELD",
            OgmError::Fenced(_) => "FENCED",
            OgmError::ImmutableIdentifier(_) => "IMMUTABLE_IDENTIFIER",
            OgmError::Syntax { .. } => "SYNTAX",
            OgmError::Plan(_) => "PLAN",
            OgmError::LiteralPolicy(_) => "LITERAL_POLICY",
            OgmError::Type(_) => "TYPE",
            OgmError::Unauthenticated(_) => "UNAUTHENTICATED",
            OgmError::Forbidden(_) => "FORBIDDEN",
            OgmError::ResourceLimit(_) => "RESOURCE_LIMIT",
            OgmError::Timeout(_) => "TIMEOUT",
            OgmError::OutcomeUnknown(_) => "OUTCOME_UNKNOWN",
            OgmError::NotFound(_) => "NOT_FOUND",
            OgmError::Constraint(_) => "CONSTRAINT",
            OgmError::InvalidArgument(_) => "INVALID_ARGUMENT",
            OgmError::Unavailable(_) => "UNAVAILABLE",
            OgmError::Internal(_) => "INTERNAL",
        }
    }

    /// Whether a client may safely retry the same request (with the same
    /// idempotency key for writes).
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            OgmError::OutcomeUnknown(_)
                | OgmError::Unavailable(_)
                | OgmError::Fenced(_)
                | OgmError::LeaseHeld { .. }
                | OgmError::Timeout(_)
        )
    }

    /// The error's payload without the human-readable prefix added by
    /// `Display`. This is what crosses the gateway ↔ engine boundary next to
    /// [`OgmError::code`], so that [`OgmError::from_code`] can rebuild the
    /// same error (sending `to_string()` instead doubled the prefix on every
    /// hop, e.g. `invalid object id: invalid object id: …`).
    pub fn detail(&self) -> String {
        match self {
            OgmError::InvalidId(m)
            | OgmError::InvalidIdempotencyKey(m)
            | OgmError::InvalidKey(m)
            | OgmError::Codec(m)
            | OgmError::Config(m)
            | OgmError::Storage(m)
            | OgmError::Precondition(m)
            | OgmError::Fenced(m)
            | OgmError::ImmutableIdentifier(m)
            | OgmError::Plan(m)
            | OgmError::LiteralPolicy(m)
            | OgmError::Type(m)
            | OgmError::Unauthenticated(m)
            | OgmError::Forbidden(m)
            | OgmError::ResourceLimit(m)
            | OgmError::OutcomeUnknown(m)
            | OgmError::NotFound(m)
            | OgmError::Constraint(m)
            | OgmError::InvalidArgument(m)
            | OgmError::Unavailable(m)
            | OgmError::Internal(m) => m.clone(),
            OgmError::Syntax {
                line,
                column,
                message,
            } => format!("{line}:{column}: {message}"),
            OgmError::Timeout(ms) => ms.to_string(),
            OgmError::LeaseHeld { .. } => self.to_string(),
        }
    }

    /// Reconstruct an error from its wire code and [`OgmError::detail`]
    /// (used by remote gateway/engine hops so error classes survive the
    /// network boundary). `LEASE_HELD` comes back as `Unavailable`, which is
    /// equally retryable.
    pub fn from_code(code: &str, message: String) -> OgmError {
        match code {
            "INVALID_ID" => OgmError::InvalidId(message),
            "INVALID_IDEMPOTENCY_KEY" => OgmError::InvalidIdempotencyKey(message),
            "INVALID_KEY" => OgmError::InvalidKey(message),
            "CODEC" => OgmError::Codec(message),
            "CONFIG" => OgmError::Config(message),
            "STORAGE" => OgmError::Storage(message),
            "PRECONDITION" => OgmError::Precondition(message),
            "FENCED" => OgmError::Fenced(message),
            "IMMUTABLE_IDENTIFIER" => OgmError::ImmutableIdentifier(message),
            "SYNTAX" => parse_syntax_detail(&message).unwrap_or(OgmError::Syntax {
                line: 0,
                column: 0,
                message,
            }),
            "PLAN" => OgmError::Plan(message),
            "LITERAL_POLICY" => OgmError::LiteralPolicy(message),
            "TYPE" => OgmError::Type(message),
            "UNAUTHENTICATED" => OgmError::Unauthenticated(message),
            "FORBIDDEN" => OgmError::Forbidden(message),
            "RESOURCE_LIMIT" => OgmError::ResourceLimit(message),
            "TIMEOUT" => OgmError::Timeout(message.trim().parse().unwrap_or(0)),
            "OUTCOME_UNKNOWN" => OgmError::OutcomeUnknown(message),
            "NOT_FOUND" => OgmError::NotFound(message),
            "CONSTRAINT" => OgmError::Constraint(message),
            "INVALID_ARGUMENT" => OgmError::InvalidArgument(message),
            "UNAVAILABLE" | "LEASE_HELD" => OgmError::Unavailable(message),
            _ => OgmError::Internal(message),
        }
    }
}

/// Parse the `line:column: message` form produced by [`OgmError::detail`].
fn parse_syntax_detail(s: &str) -> Option<OgmError> {
    let (pos, message) = s.split_once(": ")?;
    let (line, column) = pos.split_once(':')?;
    Some(OgmError::Syntax {
        line: line.parse().ok()?,
        column: column.parse().ok()?,
        message: message.to_string(),
    })
}

impl From<bincode::Error> for OgmError {
    fn from(e: bincode::Error) -> Self {
        OgmError::Codec(e.to_string())
    }
}

impl From<serde_json::Error> for OgmError {
    fn from(e: serde_json::Error) -> Self {
        OgmError::Codec(e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    /// One instance of every variant. The `match` below stops compiling when
    /// a variant is added, forcing this list (and the tests) to be updated.
    fn all() -> Vec<OgmError> {
        let v = vec![
            OgmError::InvalidId("x".into()),
            OgmError::InvalidIdempotencyKey("x".into()),
            OgmError::InvalidKey("x".into()),
            OgmError::Codec("x".into()),
            OgmError::Config("x".into()),
            OgmError::Storage("x".into()),
            OgmError::Precondition("x".into()),
            OgmError::LeaseHeld {
                partition: "p".into(),
                holder: "h".into(),
                expires_at_ms: 5,
            },
            OgmError::Fenced("x".into()),
            OgmError::ImmutableIdentifier("x".into()),
            OgmError::Syntax {
                line: 3,
                column: 14,
                message: "expected `)`: got `]`".into(),
            },
            OgmError::Plan("x".into()),
            OgmError::LiteralPolicy("x".into()),
            OgmError::Type("x".into()),
            OgmError::Unauthenticated("x".into()),
            OgmError::Forbidden("x".into()),
            OgmError::ResourceLimit("x".into()),
            OgmError::Timeout(30_000),
            OgmError::OutcomeUnknown("x".into()),
            OgmError::NotFound("x".into()),
            OgmError::Constraint("x".into()),
            OgmError::InvalidArgument("x".into()),
            OgmError::Unavailable("x".into()),
            OgmError::Internal("x".into()),
        ];
        for e in &v {
            match e {
                OgmError::InvalidId(_)
                | OgmError::InvalidIdempotencyKey(_)
                | OgmError::InvalidKey(_)
                | OgmError::Codec(_)
                | OgmError::Config(_)
                | OgmError::Storage(_)
                | OgmError::Precondition(_)
                | OgmError::LeaseHeld { .. }
                | OgmError::Fenced(_)
                | OgmError::ImmutableIdentifier(_)
                | OgmError::Syntax { .. }
                | OgmError::Plan(_)
                | OgmError::LiteralPolicy(_)
                | OgmError::Type(_)
                | OgmError::Unauthenticated(_)
                | OgmError::Forbidden(_)
                | OgmError::ResourceLimit(_)
                | OgmError::Timeout(_)
                | OgmError::OutcomeUnknown(_)
                | OgmError::NotFound(_)
                | OgmError::Constraint(_)
                | OgmError::InvalidArgument(_)
                | OgmError::Unavailable(_)
                | OgmError::Internal(_) => {}
            }
        }
        v
    }

    #[test]
    fn codes_are_unique_and_screaming_snake_case() {
        let all = all();
        let codes: HashSet<&str> = all.iter().map(OgmError::code).collect();
        assert_eq!(codes.len(), all.len());
        for c in codes {
            assert!(
                !c.is_empty() && c.chars().all(|ch| ch.is_ascii_uppercase() || ch == '_'),
                "{c}"
            );
        }
    }

    #[test]
    fn only_transient_failures_are_retryable() {
        let retryable: HashSet<&str> = all()
            .iter()
            .filter(|e| e.is_retryable())
            .map(OgmError::code)
            .collect();
        assert_eq!(
            retryable,
            HashSet::from([
                "OUTCOME_UNKNOWN",
                "UNAVAILABLE",
                "FENCED",
                "LEASE_HELD",
                "TIMEOUT"
            ])
        );
    }

    #[test]
    fn every_error_round_trips_through_its_wire_form() {
        for e in all() {
            let back = OgmError::from_code(e.code(), e.detail());
            match &e {
                // Deliberately collapsed: clients only need "retry later".
                OgmError::LeaseHeld { .. } => {
                    assert_eq!(back.code(), "UNAVAILABLE");
                    assert_eq!(back.to_string(), format!("unavailable: {e}"));
                }
                _ => assert_eq!(back, e),
            }
            assert_eq!(back.is_retryable(), e.is_retryable(), "{e:?}");
            // And it is stable across further hops (no prefix doubling).
            let again = OgmError::from_code(back.code(), back.detail());
            assert_eq!(again, back, "{e:?}");
        }
    }

    #[test]
    fn detail_omits_the_display_prefix() {
        assert_eq!(OgmError::InvalidId("abc".into()).detail(), "abc");
        assert_eq!(
            OgmError::InvalidId("abc".into()).to_string(),
            "invalid object id: abc"
        );
        assert_eq!(OgmError::Timeout(250).detail(), "250");
        let s = OgmError::Syntax {
            line: 1,
            column: 9,
            message: "boom".into(),
        };
        assert_eq!(s.detail(), "1:9: boom");
        assert_eq!(s.to_string(), "syntax error at 1:9: boom");
    }

    #[test]
    fn from_code_tolerates_foreign_or_malformed_input() {
        assert_eq!(
            OgmError::from_code("SOMETHING_NEW", "m".into()),
            OgmError::Internal("m".into())
        );
        assert_eq!(OgmError::from_code("", "m".into()).code(), "INTERNAL");
        // Lower-case codes are not ours.
        assert_eq!(OgmError::from_code("syntax", "m".into()).code(), "INTERNAL");
        assert_eq!(
            OgmError::from_code("TIMEOUT", "soon".into()),
            OgmError::Timeout(0)
        );
        // A syntax message without a position keeps the whole text.
        assert_eq!(
            OgmError::from_code("SYNTAX", "no position".into()),
            OgmError::Syntax {
                line: 0,
                column: 0,
                message: "no position".into()
            }
        );
        assert_eq!(
            OgmError::from_code("SYNTAX", "a:b: c".into()),
            OgmError::Syntax {
                line: 0,
                column: 0,
                message: "a:b: c".into()
            }
        );
    }

    #[test]
    fn serialization_errors_become_codec_errors() {
        let e: OgmError = serde_json::from_str::<u8>("nope").unwrap_err().into();
        assert_eq!(e.code(), "CODEC");
        let e: OgmError = bincode::deserialize::<String>(&[1]).unwrap_err().into();
        assert_eq!(e.code(), "CODEC");
        assert!(!e.is_retryable());
    }

    #[test]
    fn messages_carry_context() {
        let e = OgmError::LeaseHeld {
            partition: "part-01".into(),
            holder: "writer-0".into(),
            expires_at_ms: 42,
        };
        assert_eq!(
            e.to_string(),
            "lease for partition `part-01` is held by `writer-0` until 42"
        );
        assert!(OgmError::OutcomeUnknown("x".into())
            .to_string()
            .contains("same idempotency key"));
    }
}
